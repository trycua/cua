// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared cursor-overlay render state, animation tick, and pixel pipeline.
//!
//! Lifts the platform-agnostic render state out of the three per-OS
//! `overlay.rs` files (macOS / Windows / Linux). Before the 2026-05 dedup
//! audit each platform owned a ~600-line copy of the same animation logic
//! that differed only in a few constants and feature flags.
//!
//! ## What lives here
//!
//! - [`RenderStateCore`] — the platform-agnostic animation and semantic state.
//! - [`RenderStateCore::tick_motion`] — advances the planned
//!   [`Trajectory`](crate::trajectory::Trajectory), click effects and the
//!   idle fade on every platform.
//! - [`RenderStateCore::apply_command_base`] — the OverlayCommand match arms
//!   that all three platforms implement identically (MoveTo / ClickPulse /
//!   SetEnabled / SetMotion / SetTheme / semantic action events / PinAbove /
//!   Unpin).
//!   Returns `false` for variants the core doesn't handle so platforms can
//!   layer their own behaviour on top (e.g. macOS ShowFocusRect).
//! - [`render_frame`] — the tiny-skia paint of the selected cursor theme.
//!   Parametrised by pixmap dimensions and an origin offset so Windows can
//!   pass `(virt_x, virt_y)` while macOS / Linux pass `(0, 0)`.
//!
//! ## What stays per-platform
//!
//! - The OS window / surface (NSWindow / HWND / X11 Window) and its message
//!   loop or run-loop.
//! - The paint dispatch: `dispatch_set_layer_contents` (CGImage),
//!   `UpdateLayeredWindow` (BGRA DIB), `XPutImage` (BGRA ZPixmap).
//! - Origin/coordinate translation (Windows uses virtual-screen offset;
//!   macOS uses NSScreen coordinates; Linux uses display coordinates).
//! - Retired extras: the cursor draws no action marks, so the optional
//!   `focus_rect` argument of [`render_frame`] is ignored.

use crate::cursor_pose::FloatOffset;
use crate::trajectory::{plan_move, MoveRequest, Pt, Trajectory};
use crate::{
    BadgeMode, CompiledTheme, CursorAction, CursorConfig, CursorOptions, CursorVisualState,
    DeliveryModifier, MotionConfig, OverlayCommand, ScreenFrame, SessionBadgeInput, TargetModifier,
};
use cua_driver_core::agent_cursor::{AgentCursorVisibility, AGENT_CURSOR_HIDDEN_ALPHA};
use std::sync::Arc;

/// Cursor art and click effects fit within this many points of the anchor.
pub const CURSOR_PAINT_MARGIN: f64 = 64.0;
/// The session badge's glow reaches this far past its pill.
const BADGE_GLOW_PAD: f64 = crate::session_badge_extents().above as f64;

pub const SESSION_BADGE_HOLD_SECS: f64 = 2.0;
pub const SESSION_BADGE_FADE_SECS: f64 = 0.4;

/// Key-combo chip timeline (verbose badge), in seconds of the cursor at rest: a short
/// delay (so a cue that is about to move the cursor does not flash first), a
/// quick fade in, a hold, and a fade out. About one second in all.
pub const KEY_CHIP_DELAY_SECS: f64 = 0.12;
pub const KEY_CHIP_FADE_IN_SECS: f64 = 0.08;
pub const KEY_CHIP_HOLD_SECS: f64 = 0.5;
pub const KEY_CHIP_FADE_OUT_SECS: f64 = 0.3;
pub const KEY_CHIP_SECS: f64 =
    KEY_CHIP_DELAY_SECS + KEY_CHIP_FADE_IN_SECS + KEY_CHIP_HOLD_SECS + KEY_CHIP_FADE_OUT_SECS;
/// How fast the minimal badge's session name fades in or out when another
/// agent cursor appears or leaves.
pub const MINIMAL_NAME_FADE_SECS: f64 = 0.2;
/// An unarmed chip plays anyway after this long, in case its action's end
/// never arrives.
pub const KEY_CHIP_ARM_TIMEOUT_SECS: f64 = 10.0;

/// The brief key-combo chip (such as `⌘C`) the verbose badge shows for one
/// hotkey. The minimal badge shows only the session name.
#[derive(Debug, Clone, PartialEq)]
pub struct KeyChip {
    /// Formatted combo such as `⌘C`.
    pub key_combo: String,
    /// Seconds played. The clock only runs once the action has ended and
    /// the cursor is at rest.
    pub secs: f64,
    /// The action has ended. A real foreground click can hide the overlay
    /// while it is delivered, so the chip plays after the action instead.
    pub armed: bool,
    /// Seconds waited unarmed, so a lost `EndAction` cannot pin the chip.
    pub waiting_secs: f64,
}

impl KeyChip {
    pub fn alpha(&self) -> f32 {
        let smooth = |t: f64| {
            let t = t.clamp(0.0, 1.0);
            t * t * (3.0 - 2.0 * t)
        };
        let t = self.secs;
        let fade_in_end = KEY_CHIP_DELAY_SECS + KEY_CHIP_FADE_IN_SECS;
        let hold_end = fade_in_end + KEY_CHIP_HOLD_SECS;
        let alpha = if t < KEY_CHIP_DELAY_SECS {
            0.0
        } else if t < fade_in_end {
            smooth((t - KEY_CHIP_DELAY_SECS) / KEY_CHIP_FADE_IN_SECS)
        } else if t < hold_end {
            1.0
        } else {
            1.0 - smooth((t - hold_end) / KEY_CHIP_FADE_OUT_SECS)
        };
        alpha as f32
    }
}

/// Platform-agnostic render state shared by macOS / Windows / Linux overlays.
///
/// Each platform wraps this in its own struct that adds OS-specific fields
/// (e.g. `virt_x/y/w/h` on Windows).
pub struct RenderStateCore {
    /// Frozen copy of the launch-time CursorConfig.
    pub cfg: CursorConfig,
    /// Current motion / timing config (mutable via [`OverlayCommand::SetMotion`]).
    pub motion: MotionConfig,
    /// Current rendered position in screen / overlay-window coordinates.
    pub pos: (f64, f64),
    /// Whether a positioning command or seed has established a position.
    pub placed: bool,
    /// Visual heading in radians (tip direction = motion_dir + π).
    pub heading: f64,
    /// Planned move being played; `None` at rest. It stays a little past
    /// its last sample while a trail or magnet glow fades out.
    pub trajectory: Option<Trajectory>,
    /// Seconds since the current trajectory started.
    pub motion_t: f64,
    /// Whether the current trajectory still owes its arrival signal.
    pub arrival_pending: bool,
    /// Seconds into the current trajectory at which the arrival signal
    /// fires; see [`release_time`].
    pub release_t: f64,
    /// Seconds into the float loop. Owned by the cursor, not the action,
    /// and never reset, so the phase carries on across every move, click
    /// and cue. Only the amplitude settles to 0 for precise actions.
    pub float_secs: f64,
    /// Seconds since the float last settled (an arrival, or a click, press
    /// or semantic cue at rest); see [`crate::cursor_pose::rest_amplitude`].
    pub float_hold_secs: f64,
    /// Float amplitude when it last settled, eased out from there.
    pub float_from: f64,
    /// Float amplitude when the current move began, eased out during the
    /// move so the float never jumps.
    pub float_start_amp: f64,
    /// Seconds since the previous `MoveTo` command, used to adapt cursor
    /// glide duration to rapid interaction cadences without stalling input.
    since_move_secs: Option<f64>,
    /// Smoothed inter-move interval (seconds) while consecutive moves arrive
    /// rapidly; cleared after an idle pause so single moves keep natural timing.
    cadence_ema_secs: Option<f64>,
    /// Moves planned so far; seeds each trajectory.
    pub move_seq: u64,
    /// Seconds since the last click, while click effects play.
    pub click_age: Option<f64>,
    /// Hotspot of the last click, for the ripple.
    pub click_point: (f64, f64),
    /// Click-pulse phase 0..1; `None` = no pulse in flight.
    pub click_t: Option<f64>,
    /// Whether a button is currently being held for this cursor.
    pub pressed: bool,
    /// Semantic action and animation playback state.
    pub visual: CursorVisualState,
    /// The current visual action came from a semantic `BeginAction` cue
    /// (not the display action a move, snap or click plays after itself).
    /// Only such a cue holds the idle clock while it lasts.
    semantic_cue: bool,
    /// Decoded installed or embedded theme.
    pub theme: Option<Arc<CompiledTheme>>,
    /// Non-fatal launch-time fallback reason, if an installed theme failed.
    pub theme_fallback: Option<String>,
    /// User-controlled visibility.
    pub visible: bool,
    /// The pinned target window is on another workspace (macOS Space), so the
    /// cursor must not paint over the user's current workspace at that
    /// window's coordinates. Platform adapters set it when handling
    /// `PinAbove`; `false` when membership is unknown.
    pub pinned_target_off_workspace: bool,
    /// Idle-hide: elapsed seconds since last activity.
    pub idle_secs: f64,
    /// Idle-hide fade: 1.0 = fully visible, 0.0 = fully hidden.
    pub idle_alpha: f64,
    /// Window id the overlay should be pinned above (for z-ordering).
    pub pinned_wid: Option<u64>,
    /// Sanitized caller-facing label painted below the cursor.
    pub session_label: Option<String>,
    /// Whether the badge may paint [`Self::session_label`]. Hiding it keeps
    /// the label itself, the cursor and the delivery/target chips.
    pub show_session_label: bool,
    /// Elapsed time since the session label was revealed with the cursor.
    pub session_badge_secs: f64,
    /// Whether the user's hardware pointer is currently over this synthetic
    /// cursor. Hover temporarily reveals an already-faded session badge
    /// without changing its one-shot reveal timer.
    pub session_badge_hovered: bool,
    /// Last action-scoped delivery and target context shown in the badge.
    /// This is latched briefly after the semantic action ends so the chips
    /// can fade without keeping modifier artwork inside the Lottie theme.
    pub badge_modifiers: Option<(Option<DeliveryModifier>, Option<TargetModifier>)>,
    /// Elapsed chip fade time after the active semantic action clears.
    pub badge_modifier_fade_secs: Option<f64>,
    /// Badge mode for this cursor; `None` follows the live `cursor.badges`
    /// setting ([`crate::badge_mode::active`]).
    pub badge_mode_override: Option<BadgeMode>,
    /// Opt-in extras for this cursor; `None` follows the live
    /// `cursor.float` / `cursor.rotate` / `cursor.halo` settings
    /// ([`crate::cursor_options::active`]).
    pub options_override: Option<CursorOptions>,
    /// Another agent cursor is revealed on this overlay too, so the minimal
    /// badge names this one. The render map refreshes it on every tick.
    pub peer_cursors_visible: bool,
    /// Minimal badge: eased 0..1 presence of the session name while other
    /// agent cursors are on screen.
    pub minimal_name_presence: f32,
    /// Verbose badge: the brief chip for a key combo.
    pub key_chip: Option<KeyChip>,
    /// Whether this surface can alpha-blend translucent effects (glow,
    /// trail). Platforms clear it where they cannot, such as X11 without a
    /// compositing manager.
    pub effects_capable: bool,
}

impl RenderStateCore {
    /// Build the core from a launch-time CursorConfig.
    pub fn new(cfg: CursorConfig) -> Self {
        let motion = cfg.motion.clone();
        let visual = CursorVisualState {
            reduced_motion: cfg.reduced_motion,
            ..CursorVisualState::default()
        };
        let (theme, theme_fallback) = match crate::load_installed_theme(&cfg.theme_id) {
            Ok(theme) => (theme, None),
            Err(error) => (
                Some(crate::embedded_default_theme()),
                Some(format!(
                    "theme `{}` could not be loaded; using {}: {error}",
                    cfg.theme_id,
                    crate::DEFAULT_THEME_ID
                )),
            ),
        };
        Self {
            cfg,
            motion,
            visual,
            semantic_cue: false,
            theme,
            theme_fallback,
            pos: (0.0, 0.0),
            placed: false,
            heading: std::f64::consts::FRAC_PI_4,
            trajectory: None,
            motion_t: 0.0,
            arrival_pending: false,
            release_t: 0.0,
            float_secs: 0.0,
            // A fresh cursor floats fully at rest.
            float_hold_secs: crate::cursor_pose::FLOAT_HOLD_SECS
                + crate::cursor_pose::FLOAT_EASE_IN_SECS,
            float_from: 0.0,
            float_start_amp: 1.0,
            since_move_secs: None,
            cadence_ema_secs: None,
            move_seq: 0,
            click_age: None,
            click_point: (0.0, 0.0),
            click_t: None,
            pressed: false,
            visible: true,
            idle_secs: 0.0,
            idle_alpha: 1.0,
            pinned_wid: None,
            pinned_target_off_workspace: false,
            session_label: None,
            show_session_label: true,
            session_badge_secs: SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS,
            session_badge_hovered: false,
            badge_modifiers: None,
            badge_modifier_fade_secs: None,
            badge_mode_override: None,
            options_override: None,
            peer_cursors_visible: false,
            minimal_name_presence: 0.0,
            key_chip: None,
            effects_capable: true,
        }
    }

    /// Screen-space bounds `[x, y, width, height]` (logical points, same
    /// origin as `pos`) of the theme artwork painted this frame, including
    /// stroke caps/joins and antialiasing slack. `None` when the cursor is not
    /// revealed, off-workspace, or its active frame has no visible draw
    /// commands.
    pub fn theme_bounds(&self) -> Option<[f64; 4]> {
        self.theme_bounds_with_scale(1.0)
    }

    /// Like [`Self::theme_bounds`], scaling the artwork footprint by
    /// `visual_scale` relative to `self.pos`'s coordinate space.
    pub fn theme_bounds_with_scale(&self, visual_scale: f32) -> Option<[f64; 4]> {
        if !self.is_revealed()
            || self.pinned_target_off_workspace
            || !self.pos.0.is_finite()
            || !self.pos.1.is_finite()
            || !self.heading.is_finite()
        {
            return None;
        }
        let vs = sanitize_scale(visual_scale);
        let (tip_x, tip_y) = crate::pointer_for_anchor(self.pos.0, self.pos.1, self.heading);
        let heading = crate::trajectory::REST_HEADING + self.painted_rotation();
        let float = self.float_offset();
        let art_scale = vs * (1.0 - self.effect_frame().squish as f32);
        let action = self.painted_action();
        let idle_visual;
        let visual = if action == self.visual.resolved_action {
            &self.visual
        } else {
            idle_visual = CursorVisualState {
                requested_action: action,
                resolved_action: action,
                ..self.visual.clone()
            };
            &idle_visual
        };
        let fallback;
        let theme = match self.theme.as_deref() {
            Some(theme) => theme,
            None => {
                fallback = crate::embedded_default_theme();
                &*fallback
            }
        };
        let [x0, y0, x1, y1] = crate::theme_artifact::compiled_theme_bounds(
            theme,
            visual,
            tip_x,
            tip_y,
            heading as f32,
            art_scale,
            self.idle_alpha as f32,
            float.dx,
            float.dy,
        )?;
        Some([x0, y0, (x1 - x0).max(0.0), (y1 - y0).max(0.0)])
    }

    /// Screen-space bounds `[x, y, width, height]` (logical points, same
    /// origin as `pos`) of the motion effects painted this frame: trail,
    /// glow, magnet and click ripple. `None` when no effect is visible.
    /// Platforms that repaint only a tile or dirty rect around the cursor
    /// must union this in so effects are not clipped or left behind.
    pub fn effect_bounds(&self) -> Option<[f64; 4]> {
        self.effect_bounds_with_scale(1.0)
    }

    /// Like [`Self::effect_bounds`], with effect radii, stroke widths, and
    /// magnet inflation scaled by `visual_scale` relative to `self.pos`'s
    /// coordinate space. Use this when caller coordinates are already in
    /// physical pixels while artwork is rendered at a display's DPI scale via
    /// [`paint_cursor_with_scales`].
    pub fn effect_bounds_with_scale(&self, visual_scale: f32) -> Option<[f64; 4]> {
        if !self.is_revealed() || self.pinned_target_off_workspace {
            return None;
        }
        let s = f64::from(sanitize_scale(visual_scale));
        let frame = self.effect_frame();
        let mut bounds: Option<[f64; 4]> = None;
        let mut add = |x0: f64, y0: f64, x1: f64, y1: f64| {
            bounds = Some(match bounds {
                None => [x0, y0, x1, y1],
                Some([a, b, c, d]) => [a.min(x0), b.min(y0), c.max(x1), d.max(y1)],
            });
        };
        if let Some(glow) = frame.glow {
            let r = glow.r * s;
            add(glow.x - r, glow.y - r, glow.x + r, glow.y + r);
        }
        for seg in &frame.trail {
            let pad = seg.width * s / 2.0 + 1.0;
            add(
                seg.a.0.min(seg.b.0) - pad,
                seg.a.1.min(seg.b.1) - pad,
                seg.a.0.max(seg.b.0) + pad,
                seg.a.1.max(seg.b.1) + pad,
            );
        }
        if let Some(magnet) = frame.magnet {
            let [x, y, w, h] = magnet.rect;
            let pad = (MAGNET_INFLATE + 8.0) * s;
            add(x - pad, y - pad, x + w + pad, y + h + pad);
        }
        if let Some(ripple) = frame.ripple {
            let r = (ripple.r + ripple.width) * s;
            add(ripple.x - r, ripple.y - r, ripple.x + r, ripple.y + r);
        }
        bounds.map(|[x0, y0, x1, y1]| [x0, y0, x1 - x0, y1 - y0])
    }

    /// Global logical bounds of everything painted this frame on the surface
    /// covering `frame`, neither rounded nor clipped to it. `None` when the
    /// cursor paints nothing. The badge is clamped into `frame`, so near an
    /// edge it shifts away from the cursor.
    pub fn paint_bounds(
        &self,
        frame: ScreenFrame,
        scale: f64,
        show_badge: bool,
    ) -> Option<ScreenFrame> {
        let (x, y) = self.pos;
        if !x.is_finite()
            || !y.is_finite()
            || !self.is_revealed()
            || self.pinned_target_off_workspace
        {
            return None;
        }
        let scale = scale.max(1.0);
        let badge = show_badge
            .then(|| {
                crate::session_badge_layout(self.session_badge_input(
                    (
                        ((x - frame.x) * scale) as f32,
                        ((y - frame.y) * scale) as f32,
                    ),
                    scale as f32,
                    Some(((frame.width * scale) as f32, (frame.height * scale) as f32)),
                ))
            })
            .flatten()
            .map(|layout| {
                let rect = layout.rect;
                [
                    frame.x + f64::from(rect.left()) / scale - BADGE_GLOW_PAD,
                    frame.y + f64::from(rect.top()) / scale - BADGE_GLOW_PAD,
                    f64::from(rect.width()) / scale + 2.0 * BADGE_GLOW_PAD,
                    f64::from(rect.height()) / scale + 2.0 * BADGE_GLOW_PAD,
                ]
            });
        let around = [
            x - CURSOR_PAINT_MARGIN,
            y - CURSOR_PAINT_MARGIN,
            2.0 * CURSOR_PAINT_MARGIN,
            2.0 * CURSOR_PAINT_MARGIN,
        ];
        ScreenFrame::union(
            [
                Some(around),
                badge,
                self.theme_bounds(),
                self.effect_bounds(),
            ]
            .into_iter()
            .flatten()
            .filter(|rect| rect.iter().all(|v| v.is_finite()))
            .map(|[x, y, w, h]| ScreenFrame::new(x, y, w, h)),
        )
    }

    /// Whether a planned move is still travelling (not just fading effects).
    pub fn is_moving(&self) -> bool {
        self.trajectory
            .as_ref()
            .is_some_and(|traj| self.motion_t < traj.duration())
    }

    /// Drop any in-flight move and its effects, leaving the cursor where it
    /// is. A pending arrival is dropped with it.
    pub fn cancel_motion(&mut self) {
        self.trajectory = None;
        self.motion_t = 0.0;
        self.arrival_pending = false;
    }

    fn reduced_motion(&self) -> bool {
        self.visual.reduced_motion == crate::ReducedMotion::On
    }

    /// Geometry of the motion effects to paint this frame.
    fn effect_frame(&self) -> EffectFrame {
        if self.reduced_motion() {
            return EffectFrame::default();
        }
        let mut frame = match self.trajectory.as_ref() {
            Some(traj) => {
                effects::motion_frame(traj, self.motion_t, self.pos, self.effects_capable)
            }
            None => EffectFrame::default(),
        };
        if let Some(age) = self.click_age {
            effects::add_click(
                &mut frame,
                self.motion.resolved_effects(),
                age,
                self.click_point,
            );
        }
        frame
    }

    /// Whether the cursor currently paints pixels: user-visible, placed,
    /// and not fully idle-faded.
    pub fn is_revealed(&self) -> bool {
        self.visible && self.placed && self.idle_alpha >= AGENT_CURSOR_HIDDEN_ALPHA
    }

    /// Whether these pixels are on a screen the person is looking at: the
    /// cursor is on at launch too, its target is on their Space, and its
    /// position is a real one.
    pub fn is_shown(&self) -> bool {
        self.cfg.enabled
            && self.is_revealed()
            && !self.pinned_target_off_workspace
            && self.pos.0.is_finite()
            && self.pos.1.is_finite()
    }

    /// Whether an action should glide this cursor: enabled at launch, not
    /// turned off at runtime, and placed (#4276).
    pub fn animates(&self) -> bool {
        self.cfg.enabled && self.visible && self.placed
    }

    /// Whether a revealed cursor keeps changing pixels while it rests.
    ///
    /// Two extras animate at rest: the resting float of the built-in theme
    /// (`cursor.float`, on by default), and a theme's multi-frame animation
    /// for its idle state (a custom theme whose idle animation loops). With both off the cursor rests still, so the overlay
    /// stops rendering once activity settles.
    ///
    /// Resting motion is bounded by idle hide: it runs while the idle-hide
    /// countdown runs and stops when the fade hides the cursor. A cursor
    /// configured never to hide (`idle_hide_ms == 0`) rests still, so a
    /// full-output redraw per frame on Wayland, or a layered-window upload on
    /// Windows, never runs for as long as the cursor stays on screen. Reduced
    /// motion freezes both (no float, still frame), and a hidden, unplaced,
    /// faded, or off-workspace cursor paints nothing.
    pub fn has_resting_motion(&self) -> bool {
        if !self.is_revealed()
            || self.motion.idle_hide_ms <= 0.0
            || self.pinned_target_off_workspace
            || self.visual.reduced_motion == crate::ReducedMotion::On
        {
            return false;
        }
        let options = self.options();
        let default_theme = self
            .theme
            .as_deref()
            .is_none_or(|theme| theme.id == crate::DEFAULT_THEME_ID);
        if options.float && default_theme {
            return true;
        }
        let action = self.painted_action();
        match self.theme.as_deref() {
            Some(theme) => theme
                .animation_for_action(action)
                .is_some_and(|animation| animation.frames.len() > 1),
            None => crate::embedded_default_theme()
                .animation_for_action(action)
                .is_some_and(|animation| animation.frames.len() > 1),
        }
    }

    /// Float offset painted this frame: the historical 4 s sway, bob and
    /// tilt ([`crate::cursor_pose::float_at`]) at the current amplitude.
    /// Exactly 0 at every arrival and while a click, press, drop, scroll or
    /// typing cue holds it; [`FloatOffset::ZERO`] with `cursor.float` off,
    /// reduced motion or a custom theme.
    pub fn float_offset(&self) -> FloatOffset {
        self.float_offset_at(
            self.motion_t,
            self.float_secs,
            self.float_hold_secs,
            self.float_from,
        )
    }

    /// Float amplitude (0..1) painted this frame.
    pub fn float_amplitude(&self) -> f64 {
        self.float_amplitude_at(self.motion_t, self.float_hold_secs, self.float_from)
    }

    pub(crate) fn float_amplitude_at(&self, motion_t: f64, hold: f64, from: f64) -> f64 {
        if !self.floats() {
            return 0.0;
        }
        match self.trajectory.as_ref() {
            Some(traj) if crate::cursor_pose::travelling(traj, motion_t) => {
                crate::cursor_pose::travel_amplitude(traj, motion_t, self.float_start_amp)
            }
            _ => crate::cursor_pose::rest_amplitude(hold, from),
        }
    }

    /// [`Self::float_offset`] with the move `motion_t` seconds in, the float
    /// clock at `float_secs`, `hold` seconds since it settled from `from`.
    pub(crate) fn float_offset_at(
        &self,
        motion_t: f64,
        float_secs: f64,
        hold: f64,
        from: f64,
    ) -> FloatOffset {
        crate::cursor_pose::float_at(float_secs)
            .scaled(self.float_amplitude_at(motion_t, hold, from))
    }

    /// Settle the float for a precise action at rest: the amplitude eases
    /// out from where it is, holds at 0, then eases back in. The phase runs
    /// on. While travelling the arrival settles it instead.
    fn settle_float(&mut self) {
        let travelling = self
            .trajectory
            .as_ref()
            .is_some_and(|traj| crate::cursor_pose::travelling(traj, self.motion_t));
        if !travelling {
            self.float_from = self.float_amplitude();
            self.float_hold_secs = 0.0;
        }
    }

    /// Whether this cursor floats at all: `cursor.float` on, the built-in
    /// theme, and no reduced motion.
    pub fn floats(&self) -> bool {
        let default_theme = self
            .theme
            .as_deref()
            .is_none_or(|theme| theme.id == crate::DEFAULT_THEME_ID);
        self.options().float && default_theme && !self.reduced_motion()
    }

    /// Rotation from upright (radians) painted this frame: the heading
    /// rotation (`cursor.rotate`) plus the float tilt. Upright at every
    /// arrival and while a click, press, scroll or typing cue holds the
    /// float.
    pub fn painted_rotation(&self) -> f64 {
        self.heading_rotation_at(self.motion_t) + self.float_offset().tilt
    }

    /// The `cursor.rotate` part of [`Self::painted_rotation`] with the move
    /// `motion_t` seconds in: only while travelling, upright at arrival.
    pub(crate) fn heading_rotation_at(&self, motion_t: f64) -> f64 {
        let mode = self.options().rotate;
        match self.trajectory.as_ref() {
            Some(traj) if !self.reduced_motion() => {
                crate::cursor_pose::travel_rotation(traj, motion_t, mode, self.pressed)
            }
            _ => 0.0,
        }
    }

    /// The opt-in extras this cursor paints with now.
    pub fn options(&self) -> CursorOptions {
        self.options_override
            .unwrap_or_else(crate::cursor_options::active)
    }

    /// The action whose theme animation is painted. Always the idle frame: the
    /// cursor draws no action marks, whatever the agent does, so it stays the
    /// plain arrow for clicks, typing, keys, scrolling and every other action.
    pub fn painted_action(&self) -> CursorAction {
        CursorAction::Idle
    }

    /// Whether the idle-hide fade (the 180 ms alpha ramp after
    /// `motion.idle_hide_ms` of inactivity) is currently animating.
    pub fn idle_fade_in_progress(&self) -> bool {
        self.motion.idle_hide_ms > 0.0
            && self.is_revealed()
            && self.idle_secs >= self.motion.idle_hide_ms / 1000.0
    }

    /// The shared frame-tick predicate: true while the next tick can change
    /// this cursor's pixels, so the platform render loop must run at frame
    /// cadence. It covers an in-flight glide, spring settle, click pulse,
    /// session-badge or semantic-action animation, resting motion
    /// ([`Self::has_resting_motion`]), and the idle fade. A brand-new sentinel
    /// cursor, a fully faded cursor, and a reduced-motion cursor waiting out
    /// its opaque idle-hide delay are quiescent; platforms advance that
    /// countdown with [`Self::idle_fade_wait`] or their own slow heartbeat.
    pub fn needs_frame_tick(&self) -> bool {
        self.trajectory.is_some()
            || self.click_t.is_some()
            || self.click_age.is_some()
            || self.session_badge_needs_frame_tick()
            || self.has_resting_motion()
            || self.idle_fade_in_progress()
    }

    /// Time until a resting, non-floating multi-frame theme animation switches
    /// to a frame with different draw commands, or `None` when none is active
    /// (single-frame themes, animations whose frames are all identical, reduced
    /// motion, never-hiding cursors, floating default cursors, or hidden/off-
    /// workspace cursors).
    pub fn next_theme_frame_wait(&self) -> Option<std::time::Duration> {
        if !self.has_resting_motion()
            || self.floats()
            || self.visual.elapsed_secs >= crate::theme::MAX_VISUAL_ELAPSED_SECS
        {
            return None;
        }
        let action = self.painted_action();
        let fallback;
        let theme = match self.theme.as_deref() {
            Some(theme) => theme,
            None => {
                fallback = crate::embedded_default_theme();
                &*fallback
            }
        };
        theme
            .animation_for_action(action)?
            .next_distinct_frame_wait(self.visual.elapsed_secs)
    }

    /// Time until the idle fade starts for a placed, visible, settled cursor,
    /// so a parked render loop can wake exactly when pixels begin to change.
    /// `None` when idle hide is off, the cursor is moving or not shown, or
    /// the fade has already started.
    pub fn idle_fade_wait(&self) -> Option<std::time::Duration> {
        if !self.visible
            || !self.placed
            || self.motion.idle_hide_ms <= 0.0
            || self.trajectory.is_some()
            || self.click_t.is_some()
            || self.click_age.is_some()
        {
            return None;
        }
        let remaining = self.motion.idle_hide_ms / 1000.0 - self.idle_secs;
        (remaining.is_finite() && remaining > 0.0)
            .then(|| std::time::Duration::from_secs_f64(remaining))
    }

    fn reveal_session_badge(&mut self) {
        if self.session_label.is_some() {
            self.session_badge_secs = 0.0;
        }
    }

    /// The session label the badge may paint: `None` while it is hidden.
    fn shown_session_label(&self) -> Option<&str> {
        self.session_label
            .as_deref()
            .filter(|_| self.show_session_label)
    }

    /// The badge mode this cursor paints with now.
    pub fn badge_mode(&self) -> BadgeMode {
        self.badge_mode_override
            .unwrap_or_else(crate::badge_mode::active)
    }

    /// Opacity of the session name.
    pub fn session_badge_alpha(&self) -> f32 {
        if self.shown_session_label().is_none() {
            return 0.0;
        }
        match self.badge_mode() {
            BadgeMode::Off => return 0.0,
            BadgeMode::Minimal => {
                // Text never shows while the cursor moves.
                if self.is_moving() {
                    return 0.0;
                }
                if self.session_badge_hovered {
                    return 1.0;
                }
                return self.minimal_name_presence;
            }
            BadgeMode::Verbose => {}
        }
        if self.session_badge_hovered {
            return 1.0;
        }
        if self.session_badge_secs <= SESSION_BADGE_HOLD_SECS {
            return 1.0;
        }
        let fade = ((self.session_badge_secs - SESSION_BADGE_HOLD_SECS) / SESSION_BADGE_FADE_SECS)
            .clamp(0.0, 1.0);
        let smooth = fade * fade * (3.0 - 2.0 * fade);
        (1.0 - smooth) as f32
    }

    /// Opacity of the badge chips.
    pub fn session_badge_chip_alpha(&self) -> f32 {
        match self.badge_mode() {
            BadgeMode::Off => return 0.0,
            // The minimal badge never shows chips, only the session name.
            BadgeMode::Minimal => return 0.0,
            BadgeMode::Verbose => {}
        }
        if self.badge_modifiers.is_none() {
            return 0.0;
        }
        let Some(elapsed) = self.badge_modifier_fade_secs else {
            return 1.0;
        };
        let fade = (elapsed / SESSION_BADGE_FADE_SECS).clamp(0.0, 1.0);
        let smooth = fade * fade * (3.0 - 2.0 * fade);
        (1.0 - smooth) as f32
    }

    /// Opacity of the key-combo chip (verbose badge only, never in motion).
    pub fn key_chip_alpha(&self) -> f32 {
        if self.badge_mode() != BadgeMode::Verbose || self.is_moving() {
            return 0.0;
        }
        self.key_chip.as_ref().map_or(0.0, KeyChip::alpha)
    }

    pub fn session_badge_is_visible(&self) -> bool {
        self.is_revealed()
            && (self.session_badge_alpha() > 0.001
                || self.session_badge_chip_alpha() > 0.001
                || self.key_chip_alpha() > 0.001)
    }

    pub fn session_badge_needs_frame_tick(&self) -> bool {
        if !self.is_revealed() {
            return false;
        }
        let acting = self.visual.resolved_action != CursorAction::Idle;
        match self.badge_mode() {
            BadgeMode::Verbose => {
                (self.shown_session_label().is_some()
                    && self.session_badge_secs < SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS)
                    || self.badge_modifier_fade_secs.is_some()
                    || self.key_chip.is_some()
                    || acting
            }
            BadgeMode::Minimal => {
                self.minimal_name_presence != self.minimal_name_target() || acting
            }
            BadgeMode::Off => acting,
        }
    }

    /// Where the minimal badge's session name is heading: shown at rest while
    /// another agent cursor is on screen, hidden otherwise.
    fn minimal_name_target(&self) -> f32 {
        if self.shown_session_label().is_some() && self.peer_cursors_visible && !self.is_moving() {
            1.0
        } else {
            0.0
        }
    }

    /// What the badge paints this frame, for both painting and hover
    /// hit-testing. `cursor` is the badge anchor in the caller's pixels.
    pub fn session_badge_input(
        &self,
        cursor: (f32, f32),
        backing_scale: f32,
        clip: Option<(f32, f32)>,
    ) -> SessionBadgeInput<'_> {
        let mut input = SessionBadgeInput {
            label: None,
            delivery: None,
            target: None,
            cursor,
            backing_scale,
            label_alpha: 0.0,
            chip_alpha: 0.0,
            clip,
        };
        match self.badge_mode() {
            BadgeMode::Off => {}
            BadgeMode::Verbose => {
                let key_alpha = self.key_chip_alpha();
                match self.key_chip.as_ref().filter(|_| key_alpha > 0.001) {
                    // The key chip briefly takes the badge over, then the
                    // name and its chips come back.
                    Some(chip) => {
                        input.label = Some(chip.key_combo.as_str());
                        input.label_alpha = key_alpha;
                    }
                    None => {
                        let (delivery, target) = self.badge_modifiers.unwrap_or((None, None));
                        input.label = self.shown_session_label();
                        input.delivery = delivery;
                        input.target = target;
                        input.label_alpha = self.session_badge_alpha();
                        input.chip_alpha = self.session_badge_chip_alpha();
                    }
                }
            }
            BadgeMode::Minimal => {
                input.label = self.shown_session_label();
                input.label_alpha = self.session_badge_alpha();
            }
        }
        input
    }

    /// Whether the platform overlay should keep a low-frequency hardware
    /// pointer poll alive for hover-to-reveal. This is deliberately separate
    /// from [`Self::session_badge_needs_frame_tick`]: a faded badge needs hover
    /// hit-testing, not continuous 60 fps repainting.
    pub fn session_badge_needs_hover_poll(&self) -> bool {
        self.badge_mode() != BadgeMode::Off
            && self.shown_session_label().is_some()
            && self.is_revealed()
    }

    /// Visual anchor `(x, y)` in `self.pos`'s coordinate space when cursor
    /// artwork is scaled by `visual_scale` relative to `self.pos`.
    ///
    /// At `1.0` (where coordinates are logical points), this returns `self.pos`
    /// unchanged. When `self.pos` is in physical pixels and `visual_scale > 1.0`
    /// (for example on HiDPI Windows monitors under Per-Monitor V2), extending
    /// the tip-to-anchor offset along `self.heading` by `visual_scale` keeps the
    /// session badge and hover target aligned with the scaled pointer artwork.
    pub fn visual_anchor(&self, visual_scale: f32) -> (f64, f64) {
        let scale = f64::from(sanitize_scale(visual_scale));
        if (scale - 1.0).abs() <= f64::from(f32::EPSILON) {
            return self.pos;
        }
        let (tip_x, tip_y) = crate::pointer_for_anchor(self.pos.0, self.pos.1, self.heading);
        let (sin_h, cos_h) = self.heading.sin_cos();
        (
            tip_x + cos_h * crate::POINTER_ANCHOR_OFFSET * scale,
            tip_y + sin_h * crate::POINTER_ANCHOR_OFFSET * scale,
        )
    }

    /// Update hover state from a platform-native hardware pointer sample.
    ///
    /// `self.pos` is the centre of the cursor artwork. The hit radius is a
    /// little larger than the 42 point production artwork so the interaction
    /// remains comfortable around the white outline and glow.
    pub fn update_session_badge_hover(&mut self, pointer: Option<(f64, f64)>) -> bool {
        self.update_session_badge_hover_scaled(pointer, 1.0)
    }

    /// Like [`Self::update_session_badge_hover`], scaling the hit radius, anchor
    /// offset, and badge layout by `visual_scale` relative to `pointer` and
    /// `self.pos` (used when coordinates are already physical pixels while the
    /// cursor renders at a monitor's DPI scale).
    pub fn update_session_badge_hover_scaled(
        &mut self,
        pointer: Option<(f64, f64)>,
        visual_scale: f32,
    ) -> bool {
        self.update_session_badge_hover_in_frame(pointer, visual_scale, None)
    }

    /// Like [`Self::update_session_badge_hover_scaled`], clipping the badge
    /// layout to `frame` in the same coordinate space as `pointer` and
    /// `self.pos`. When `frame` is `None` (or non-positive), badge layout is
    /// unclamped and uses `(0.0, 0.0)` as its origin.
    pub fn update_session_badge_hover_in_frame(
        &mut self,
        pointer: Option<(f64, f64)>,
        visual_scale: f32,
        frame: Option<crate::ScreenFrame>,
    ) -> bool {
        let scale = sanitize_scale(visual_scale);
        let hover_radius = crate::theme::DISPLAY_SIZE as f64 * 0.82 * f64::from(scale);
        let (ax, ay) = self.visual_anchor(scale);
        let (origin_x, origin_y, clip) = match frame {
            Some(frame)
                if frame.x.is_finite()
                    && frame.y.is_finite()
                    && frame.width.is_finite()
                    && frame.height.is_finite()
                    && frame.width > 0.0
                    && frame.height > 0.0 =>
            {
                (
                    frame.x,
                    frame.y,
                    Some((frame.width as f32, frame.height as f32)),
                )
            }
            _ => (0.0, 0.0, None),
        };
        let hovered = self.session_badge_needs_hover_poll()
            && pointer.is_some_and(|(x, y)| {
                let dx = x - ax;
                let dy = y - ay;
                if dx * dx + dy * dy <= hover_radius * hover_radius {
                    return true;
                }
                let local_x = x - origin_x;
                let local_y = y - origin_y;
                crate::session_badge_layout(self.session_badge_input(
                    ((ax - origin_x) as f32, (ay - origin_y) as f32),
                    scale,
                    clip,
                ))
                .is_some_and(|layout| {
                    let rect = layout.rect;
                    local_x >= rect.x() as f64
                        && local_x <= (rect.x() + rect.width()) as f64
                        && local_y >= rect.y() as f64
                        && local_y <= (rect.y() + rect.height()) as f64
                })
            });
        let changed = hovered != self.session_badge_hovered;
        self.session_badge_hovered = hovered;
        changed
    }

    /// Return the theme that is actually being painted, including any
    /// non-fatal fallback from an unavailable launch-time selection.
    pub fn active_theme_metadata(&self) -> (String, String, String, Option<String>) {
        match self.theme.as_deref() {
            Some(theme) => (
                theme.id.clone(),
                theme.version.clone(),
                theme.profile.clone(),
                self.theme_fallback.clone(),
            ),
            None => (
                crate::DEFAULT_THEME_ID.into(),
                crate::DEFAULT_THEME_VERSION.into(),
                crate::THEME_PROFILE.into(),
                self.theme_fallback.clone(),
            ),
        }
    }

    /// Advance only the inter-move cadence clock without stepping trajectory
    /// physics. Used when a parked render loop wakes after an idle gap before
    /// applying the newly arrived command so stale burst cadence resets.
    pub fn advance_cadence_clock(&mut self, dt: f64) {
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        if let Some(since) = &mut self.since_move_secs {
            *since = (*since + dt).min(3_600.0);
        }
    }

    /// Advance the animation by `dt` seconds on every platform: play the
    /// planned trajectory, age click effects, and run the idle fade.
    ///
    /// Returns `true` on the tick the cursor arrives (the hotspot first
    /// reaches the target). Any follow-through or settle keeps playing after
    /// that, during the click.
    pub fn tick_motion(&mut self, dt: f64) -> bool {
        let dt = if dt.is_finite() { dt.max(0.0) } else { 0.0 };
        let mut fire_arrival = false;
        self.advance_cadence_clock(dt);
        self.float_secs = (self.float_secs + dt) % (86_400.0 * crate::cursor_pose::FLOAT_SECS);
        self.float_hold_secs = (self.float_hold_secs + dt).min(3_600.0);
        if let Some(traj) = self.trajectory.as_ref() {
            let was_travelling = crate::cursor_pose::travelling(traj, self.motion_t);
            self.motion_t += dt;
            if was_travelling && !crate::cursor_pose::travelling(traj, self.motion_t) {
                // The travel float is exactly 0 at arrival: it holds there
                // for the click, drop or typing that follows. The phase
                // runs on.
                self.float_hold_secs = self.motion_t - traj.arrival_t;
                self.float_from = 0.0;
            }
            let s = traj.sample_at(self.motion_t);
            self.pos = crate::anchor_for_pointer(s.x, s.y, s.heading);
            self.heading = s.heading;
            if self.arrival_pending && self.motion_t >= self.release_t {
                self.arrival_pending = false;
                fire_arrival = true;
            }
            if self.motion_t >= effects::linger(traj) {
                if self.arrival_pending {
                    self.arrival_pending = false;
                    fire_arrival = true;
                }
                self.trajectory = None;
                self.motion_t = 0.0;
            }
        }

        if let Some(t) = self.click_t {
            let next = t + dt * 4.0; // full pulse over 0.25s
            self.click_t = if next >= 1.0 { None } else { Some(next) };
        }
        if let Some(age) = self.click_age {
            let next = age + dt;
            self.click_age = (next < CLICK_FX_SECS).then_some(next);
        }

        self.tick_idle(dt);

        fire_arrival
    }

    /// Shared idle-hide / fade logic — accumulate idle time when nothing is
    /// moving, then fade `idle_alpha` from 1→0 over 180ms once
    /// `motion.idle_hide_ms` has elapsed.  Identical across all platforms.
    fn tick_idle(&mut self, dt: f64) {
        let modifiers_before_tick = (self.visual.delivery, self.visual.target);
        self.visual.tick(dt);
        let modifiers_after_tick = (self.visual.delivery, self.visual.target);
        if modifiers_after_tick.0.is_some() || modifiers_after_tick.1.is_some() {
            self.badge_modifiers = Some(modifiers_after_tick);
            self.badge_modifier_fade_secs = None;
        } else if (modifiers_before_tick.0.is_some() || modifiers_before_tick.1.is_some())
            && self.badge_modifiers.is_some()
            && self.badge_modifier_fade_secs.is_none()
        {
            self.badge_modifier_fade_secs = Some(0.0);
        }
        if let Some(elapsed) = self.badge_modifier_fade_secs {
            let next = elapsed + dt.max(0.0);
            if next >= SESSION_BADGE_FADE_SECS {
                self.badge_modifiers = None;
                self.badge_modifier_fade_secs = None;
            } else {
                self.badge_modifier_fade_secs = Some(next);
            }
        }
        if self.session_label.is_some() {
            self.session_badge_secs = (self.session_badge_secs + dt)
                .min(SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS);
        }
        self.tick_minimal_badge(dt);
        // The idle clock and fade curve are the shared agent cursor contract
        // (`cua_driver_core::agent_cursor`); this only feeds it frame deltas.
        let idle_hide_ms = self.motion.idle_hide_ms;
        if idle_hide_ms > 0.0 {
            // An active semantic cue (a keyboard-first press shows the
            // cursor before any motion) and a held button keep it visible
            // like motion does. The display action a move, snap or click
            // plays after itself does not: that motion already restarted
            // the clock, and the timeout counts from it.
            let moving = self.is_moving()
                || self.click_t.is_some()
                || self.pressed
                || (self.semantic_cue && self.visual.resolved_action != CursorAction::Idle);
            let mut idle = AgentCursorVisibility::new();
            idle.set_idle_secs(self.idle_secs);
            idle.tick(dt, moving);
            self.idle_secs = idle.idle_secs();
            self.idle_alpha = idle.alpha(idle_hide_ms);
        } else {
            self.idle_alpha = 1.0;
        }
    }

    /// Advance the badge timers: the key chip clock runs only at rest, and the
    /// minimal badge's session name eases toward its target and drops at once
    /// on motion.
    fn tick_minimal_badge(&mut self, dt: f64) {
        let moving = self.is_moving();
        if let Some(chip) = self.key_chip.as_mut() {
            if !chip.armed {
                // The tick that arms the chip does not play it.
                chip.waiting_secs += dt.max(0.0);
                chip.armed = chip.waiting_secs >= KEY_CHIP_ARM_TIMEOUT_SECS;
            } else if !moving {
                chip.secs += dt.max(0.0);
                if chip.secs >= KEY_CHIP_SECS {
                    self.key_chip = None;
                }
            }
        }
        let target = self.minimal_name_target();
        self.minimal_name_presence = if moving {
            0.0
        } else {
            let step = (dt.max(0.0) / MINIMAL_NAME_FADE_SECS) as f32;
            if self.minimal_name_presence < target {
                (self.minimal_name_presence + step).min(target)
            } else {
                (self.minimal_name_presence - step).max(target)
            }
        };
    }

    /// Handle the OverlayCommand variants that are identical across all
    /// three platforms.  Returns `true` if the command was consumed; `false`
    /// for variants the platform must handle itself (e.g. macOS's
    /// `ShowFocusRect`).
    ///
    /// `move_to_snap_sentinel` controls macOS-only behaviour: when `true`,
    /// `MoveTo` snaps `self.pos` to the offset target if the cursor is
    /// not yet placed.  Windows/Linux
    /// pass `false` here.
    ///
    /// `click_pulse_sentinel_only` likewise controls macOS-only behaviour:
    /// when `true`, `ClickPulse` only updates `self.pos` if the cursor is
    /// not yet placed (the animation already landed it there
    /// otherwise).  Windows/Linux pass `false`, which always snaps
    /// `self.pos` to the click point.
    pub fn apply_command_base(
        &mut self,
        cmd: OverlayCommand,
        move_to_snap_sentinel: bool,
        click_pulse_sentinel_only: bool,
    ) -> bool {
        match cmd {
            OverlayCommand::MoveTo {
                x,
                y,
                end_heading_radians,
                target,
            } => {
                let reveal_badge = !self.is_revealed();
                // macOS-only: if the cursor has never been placed, put it on
                // the target so the move starts on-screen.
                if move_to_snap_sentinel && !self.placed {
                    self.pos = crate::anchor_for_pointer(x, y, end_heading_radians);
                    self.heading = end_heading_radians;
                }
                // Plan the hotspot so it lands on `(x, y)`; the anchor follows
                // from the heading at every sample.
                let (fx, fy) = crate::pointer_for_anchor(self.pos.0, self.pos.1, self.heading);
                self.float_start_amp = self.float_amplitude();
                self.move_seq += 1;
                let request = MoveRequest {
                    from: Pt::new(fx, fy),
                    from_heading: self.heading,
                    to: Pt::new(x, y),
                    end_heading: end_heading_radians,
                    target,
                    seed: format!("{}|{}", self.cfg.cursor_id, self.move_seq),
                    reduced_motion: self.reduced_motion(),
                };
                let mut trajectory = plan_move(&self.motion, &request);
                let fixed_override = self.motion.glide_duration_ms > 0.0
                    || matches!(self.motion.timing, crate::MotionTiming::Fixed);
                if !fixed_override {
                    if let Some(elapsed) = self.since_move_secs {
                        if elapsed < CADENCE_RESET_SECS {
                            let ema = self
                                .cadence_ema_secs
                                .map_or(elapsed, |prev| 0.45 * elapsed + 0.55 * prev);
                            self.cadence_ema_secs = Some(ema);
                            trajectory.fit_arrival(ema.max(MIN_ADAPTIVE_ARRIVAL_SECS));
                        } else {
                            self.cadence_ema_secs = None;
                        }
                    }
                } else {
                    self.cadence_ema_secs = None;
                }
                self.since_move_secs = Some(0.0);
                self.release_t = release_time(&self.motion, &request, &trajectory);
                self.trajectory = Some(trajectory);
                self.motion_t = 0.0;
                self.arrival_pending = true;
                self.placed = true;
                self.idle_secs = 0.0;
                self.idle_alpha = 1.0;
                if reveal_badge {
                    self.reveal_session_badge();
                }
                true
            }
            OverlayCommand::SnapTo {
                x,
                y,
                heading_radians,
            } => {
                let reveal_badge = !self.is_revealed();
                self.pos = (x, y);
                if let Some(heading) = heading_radians {
                    self.heading = heading;
                }
                // A snap mid-move settles the float from where it was; at
                // rest it carries on.
                let travelling = self
                    .trajectory
                    .as_ref()
                    .is_some_and(|traj| crate::cursor_pose::travelling(traj, self.motion_t));
                let amplitude = self.float_amplitude();
                self.cancel_motion();
                if travelling {
                    self.float_from = amplitude;
                    self.float_hold_secs = 0.0;
                }
                self.placed = true;
                self.idle_secs = 0.0;
                self.idle_alpha = 1.0;
                if reveal_badge {
                    self.reveal_session_badge();
                }
                true
            }
            OverlayCommand::ClickPulse { x, y } => {
                let reveal_badge = !self.is_revealed();
                // A move still playing (whether heading to this click point or
                // retargeted toward the next step) finishes on its curve; never
                // yank or teleport the cursor off an active trajectory.
                let active_move = self
                    .trajectory
                    .as_ref()
                    .is_some_and(|traj| self.motion_t < traj.duration());
                if (!click_pulse_sentinel_only || !self.placed) && !active_move {
                    self.pos = crate::anchor_for_pointer(x, y, self.heading);
                }
                self.click_t = Some(0.0);
                self.click_age = Some(0.0);
                self.click_point = (x, y);
                // The move here already settled the float to 0; keep it
                // there through the click (and a double click's second).
                self.settle_float();
                self.placed = true;
                self.idle_secs = 0.0;
                self.idle_alpha = 1.0;
                if reveal_badge {
                    self.reveal_session_badge();
                }
                true
            }
            OverlayCommand::SetPressed(v) => {
                self.pressed = v;
                // Drag start and drop land on the hotspot.
                self.settle_float();
                if v {
                    let delivery = self.visual.delivery;
                    let target = self.visual.target;
                    self.visual.begin(CursorAction::Drag, delivery, target);
                    self.semantic_cue = false;
                } else {
                    self.visual.end(CursorAction::Drag);
                }
                self.idle_secs = 0.0;
                self.idle_alpha = 1.0;
                true
            }
            OverlayCommand::SetEnabled(v) => {
                let reveal_badge = v && !self.visible;
                self.visible = v;
                if reveal_badge {
                    self.reveal_session_badge();
                }
                true
            }
            OverlayCommand::SetMotion(m) => {
                self.motion = m;
                true
            }
            OverlayCommand::ApplyMotion(args) => {
                if let Ok(motion) = self.motion.with_motion_args(&args) {
                    self.motion = motion;
                }
                true
            }
            OverlayCommand::PinAbove(wid) => {
                self.pinned_wid = Some(wid);
                true
            }
            OverlayCommand::Unpin => {
                self.pinned_wid = None;
                self.pinned_target_off_workspace = false;
                true
            }
            OverlayCommand::BeginAction {
                action,
                delivery,
                target,
            } => {
                self.visual.begin(action, delivery, target);
                self.semantic_cue = true;
                // Typing focus, scrolls and keys hold the float at 0 too.
                self.settle_float();
                // A semantic cue re-reveals an idle-faded cursor that already
                // has a position; `tick_idle` keeps it visible until the cue ends.
                self.idle_secs = 0.0;
                self.idle_alpha = 1.0;
                self.badge_modifiers = if delivery.is_some() || target.is_some() {
                    Some((delivery, target))
                } else {
                    None
                };
                self.badge_modifier_fade_secs = None;
                // A new action replaces any key chip still playing.
                self.key_chip = None;
                true
            }
            OverlayCommand::ShowKeyCombo(keys) => {
                let Some(combo) = crate::badge_mode::format_key_combo(&keys) else {
                    return false;
                };
                // Plays once its own action (started just before) ends.
                self.key_chip = Some(KeyChip {
                    key_combo: combo,
                    secs: 0.0,
                    armed: false,
                    waiting_secs: 0.0,
                });
                true
            }
            OverlayCommand::EndAction(action) => {
                // The action is over: its chip plays from now.
                if let Some(chip) = self.key_chip.as_mut().filter(|chip| !chip.armed) {
                    chip.armed = true;
                    chip.secs = 0.0;
                }
                self.visual.end(action);
                true
            }
            OverlayCommand::SetTheme {
                theme_id,
                reduced_motion,
            } => {
                match crate::resolve_theme_selection(&theme_id) {
                    Ok(theme) => {
                        self.theme = theme;
                        self.theme_fallback = None;
                        self.cfg.theme_id = theme_id;
                        self.cfg.reduced_motion = reduced_motion;
                        self.visual.reduced_motion = reduced_motion;
                    }
                    Err(error) => {
                        tracing::warn!(
                            theme_id,
                            error = %error,
                            "keeping the active cursor theme after selection failed"
                        );
                    }
                }
                true
            }
            OverlayCommand::SetSessionLabel(label) => {
                let session_label = crate::sanitize_session_label(&label);
                if session_label != self.session_label {
                    self.session_label = session_label;
                    self.session_badge_secs = 0.0;
                }
                true
            }
            OverlayCommand::SetSessionLabelVisible(show) => {
                if show != self.show_session_label {
                    self.show_session_label = show;
                    // Showing it again replays the initial reveal.
                    self.session_badge_secs = 0.0;
                    if !show {
                        self.session_badge_hovered = false;
                    }
                }
                true
            }
            OverlayCommand::ShowFocusRect(_) => false, // caller-specific
        }
    }
}

// ── Motion effects ───────────────────────────────────────────────────────
//
// The effect geometry (trail, glow, magnet, ripple, squish) comes from
// `cua_cursor_motion::effects`; this module only paints it.

use cua_cursor_motion::effects::{self, EffectFrame, CLICK_FX_SECS, MAGNET_INFLATE};

/// Idle gap after which the adaptive cadence EMA resets so isolated moves
/// play at their full planned duration.
const CADENCE_RESET_SECS: f64 = 1.5;

/// Shortest adapted arrival time (60 ms, ~3–4 frames at 60 Hz) so rapid
/// consecutive moves keep smooth visible motion without snapping.
const MIN_ADAPTIVE_ARRIVAL_SECS: f64 = 0.06;

/// When a move releases an arrival signal, in seconds into `planned`
/// (retained for trajectory introspection; platform overlays no longer stall
/// interactions waiting for arrival).
///
/// A floor timing (`relaxed`, `steady`, `calm`) stretches a short hop so a
/// person watching can follow it; `release_time` keeps the unstretched native
/// arrival for callers that inspect it.
fn release_time(motion: &MotionConfig, request: &MoveRequest, planned: &Trajectory) -> f64 {
    let Some(floor_ms) = motion.timing.floor_ms() else {
        return planned.arrival_t;
    };
    let native = MotionConfig {
        timing: crate::MotionTiming::Native,
        ..motion.clone()
    };
    let native_arrival = plan_move(&native, request).arrival_t;
    if native_arrival * 1000.0 >= floor_ms {
        planned.arrival_t
    } else {
        native_arrival.min(planned.arrival_t)
    }
}

/// Effect colour: the session tint lifted toward white.
fn effect_rgb(tint: [u8; 4]) -> (u8, u8, u8) {
    let [r, g, b] = effects::effect_rgb([tint[0], tint[1], tint[2]]);
    (r, g, b)
}

fn effect_paint(rgb: (u8, u8, u8), alpha: f64) -> tiny_skia::Paint<'static> {
    tiny_skia::Paint {
        shader: tiny_skia::Shader::SolidColor(tiny_skia::Color::from_rgba8(
            rgb.0,
            rgb.1,
            rgb.2,
            (alpha.clamp(0.0, 1.0) * 255.0).round() as u8,
        )),
        anti_alias: true,
        ..Default::default()
    }
}

/// Paint the motion effects that sit under the cursor artwork. Coordinates
/// are logical; `to_px` maps them into the pixmap.
fn paint_effects_under(
    pm: &mut tiny_skia::Pixmap,
    frame: &EffectFrame,
    rgb: (u8, u8, u8),
    alpha_scale: f64,
    to_px: &dyn Fn(f64, f64) -> (f32, f32),
    s: f32,
) {
    use tiny_skia::{
        GradientStop, PathBuilder, Point, RadialGradient, SpreadMode, Stroke, Transform,
    };
    if let Some(glow) = frame.glow {
        let (gx, gy) = to_px(glow.x, glow.y);
        let r = glow.r as f32 * s;
        let a = glow.alpha * alpha_scale;
        let color = |a: f64| {
            tiny_skia::Color::from_rgba8(rgb.0, rgb.1, rgb.2, (a.clamp(0.0, 1.0) * 255.0) as u8)
        };
        if let Some(shader) = RadialGradient::new(
            Point::from_xy(gx, gy),
            Point::from_xy(gx, gy),
            r,
            vec![
                GradientStop::new(0.0, color(a)),
                GradientStop::new(1.0, color(0.0)),
            ],
            SpreadMode::Pad,
            Transform::identity(),
        ) {
            let paint = tiny_skia::Paint {
                shader,
                anti_alias: true,
                ..Default::default()
            };
            if let Some(circle) = PathBuilder::from_circle(gx, gy, r) {
                pm.fill_path(
                    &circle,
                    &paint,
                    tiny_skia::FillRule::Winding,
                    Transform::identity(),
                    None,
                );
            }
        }
    }
    for seg in &frame.trail {
        let mut pb = PathBuilder::new();
        let (ax, ay) = to_px(seg.a.0, seg.a.1);
        let (bx, by) = to_px(seg.b.0, seg.b.1);
        pb.move_to(ax, ay);
        pb.line_to(bx, by);
        if let Some(path) = pb.finish() {
            let stroke = Stroke {
                width: seg.width as f32 * s,
                line_cap: tiny_skia::LineCap::Round,
                ..Default::default()
            };
            pm.stroke_path(
                &path,
                &effect_paint(rgb, seg.alpha * alpha_scale),
                &stroke,
                Transform::identity(),
                None,
            );
        }
    }
    if let Some(magnet) = frame.magnet {
        let [x, y, w, h] = magnet.rect;
        let inflate = MAGNET_INFLATE as f32 * s;
        let (rx0, ry0) = to_px(x, y);
        let (rx1, ry1) = to_px(x + w, y + h);
        let (x0, y0) = (rx0 - inflate, ry0 - inflate);
        let (x1, y1) = (rx1 + inflate, ry1 + inflate);
        let radius = (8.0 * s).min((x1 - x0) / 2.0).min((y1 - y0) / 2.0);
        if let Some(path) = rounded_rect(x0, y0, x1 - x0, y1 - y0, radius) {
            // Wide faint strokes stand in for a blur.
            for (width, a) in [(14.0, 0.10), (8.0, 0.22), (3.0, 0.9)] {
                let stroke = Stroke {
                    width: width * s,
                    ..Default::default()
                };
                pm.stroke_path(
                    &path,
                    &effect_paint(rgb, a * magnet.glow * alpha_scale),
                    &stroke,
                    Transform::identity(),
                    None,
                );
            }
        }
    }
}

/// Paint the click ripple, which sits over the cursor artwork.
fn paint_effects_over(
    pm: &mut tiny_skia::Pixmap,
    frame: &EffectFrame,
    rgb: (u8, u8, u8),
    alpha_scale: f64,
    to_px: &dyn Fn(f64, f64) -> (f32, f32),
    s: f32,
) {
    if let Some(ripple) = frame.ripple {
        let (cx, cy) = to_px(ripple.x, ripple.y);
        if let Some(circle) = tiny_skia::PathBuilder::from_circle(cx, cy, ripple.r as f32 * s) {
            let stroke = tiny_skia::Stroke {
                width: ripple.width as f32 * s,
                ..Default::default()
            };
            pm.stroke_path(
                &circle,
                &effect_paint(rgb, ripple.alpha * alpha_scale),
                &stroke,
                tiny_skia::Transform::identity(),
                None,
            );
        }
    }
}

fn rounded_rect(x: f32, y: f32, w: f32, h: f32, r: f32) -> Option<tiny_skia::Path> {
    if !(w > 0.0 && h > 0.0) {
        return None;
    }
    let r = r.max(0.0);
    let k = 0.552_284_8 * r;
    let mut pb = tiny_skia::PathBuilder::new();
    pb.move_to(x + r, y);
    pb.line_to(x + w - r, y);
    pb.cubic_to(x + w - r + k, y, x + w, y + r - k, x + w, y + r);
    pb.line_to(x + w, y + h - r);
    pb.cubic_to(x + w, y + h - r + k, x + w - r + k, y + h, x + w - r, y + h);
    pb.line_to(x + r, y + h);
    pb.cubic_to(x + r - k, y + h, x, y + h - r + k, x, y + h - r);
    pb.line_to(x, y + r);
    pb.cubic_to(x, y + r - k, x + r - k, y, x + r, y);
    pb.close();
    pb.finish()
}

// ── tiny-skia rendering ──────────────────────────────────────────────────

/// Retired focus-rect highlight. The cursor draws no action marks, so a
/// focus rect passed to the paint functions is ignored; the type and the
/// parameter stay so every platform's call keeps compiling.
#[derive(Clone, Copy)]
pub struct FocusRect {
    /// Rectangle `[x, y, w, h]` in screen coordinates (top-left origin),
    /// relative to the same origin the cursor `pos` uses.
    pub rect: [f64; 4],
    /// Fade progress 0.0 = fully visible, 1.0 = gone.
    pub t: f64,
}

/// Render the cursor + bloom + click-pulse + (optional) focus-rect into a
/// fresh tiny-skia [`tiny_skia::Pixmap`] of `(width, height)`.
///
/// `origin_x`, `origin_y` are subtracted from the cursor `core.pos` before
/// drawing — Windows passes the virtual-screen `(virt_x, virt_y)` so the
/// pixmap is laid out in window-local coordinates; macOS and Linux pass the
/// origin of the tile they paint.
///
/// `backing_scale` is the destination-pixmap-pixels per logical-point ratio
/// (e.g. 2.0 on a retina display where the pixmap is sized at physical
/// pixels). Pass `1.0` when the pixmap is sized at logical pixels.
pub fn render_frame(
    core: &RenderStateCore,
    width: u32,
    height: u32,
    origin_x: f64,
    origin_y: f64,
    focus_rect: Option<FocusRect>,
    backing_scale: f32,
) -> tiny_skia::Pixmap {
    let w = width.max(1);
    let h = height.max(1);
    let mut pm =
        tiny_skia::Pixmap::new(w, h).unwrap_or_else(|| tiny_skia::Pixmap::new(1, 1).unwrap());
    paint_cursor(&mut pm, core, origin_x, origin_y, focus_rect, backing_scale);
    pm
}

/// Paint a single cursor (bloom + click-pulse + optional focus-rect + arrow)
/// into a caller-owned [`tiny_skia::Pixmap`]. tiny-skia's `fill_*` / `stroke_*`
/// are alpha-over, so painting several cursors into the same pixmap composites
/// them with later calls drawn on top — this is what lets the macOS overlay
/// render N owned cursors into one buffer / one NSWindow.
///
/// `origin_x` / `origin_y` are subtracted from `core.pos` before drawing
/// (Windows passes the virtual-screen origin; macOS and Linux pass their tile's).
/// Both are in **logical** screen points, just like `core.pos`.
///
/// `backing_scale` is the destination-pixmap-pixels per logical-point ratio.
/// On a 2× retina macOS display the caller sizes the pixmap at the screen's
/// PHYSICAL pixel dimensions (logical × backing_scale) and passes `2.0` so
/// the cursor renders at native resolution instead of being upsampled by
/// Core Animation. When the pixmap is sized at LOGICAL pixels, pass `1.0`.
///
/// Everything that operates in pixmap-pixel space (the cursor anchor `px/py`,
/// bloom radius, click-pulse ring radius, stroke widths, focus-rect coords,
/// arrow `display_size`) is multiplied by `backing_scale` so the cursor still
/// occupies the same on-screen logical footprint but at higher pixel fidelity.
///
/// Quiescent / hidden cursors early-return before touching the pixmap, so an
/// idle session costs essentially nothing in the per-frame composite loop.
pub fn paint_cursor(
    pm: &mut tiny_skia::Pixmap,
    core: &RenderStateCore,
    origin_x: f64,
    origin_y: f64,
    focus_rect: Option<FocusRect>,
    backing_scale: f32,
) {
    paint_cursor_with_badge(
        pm,
        core,
        origin_x,
        origin_y,
        focus_rect,
        backing_scale,
        true,
    );
}

/// Clamp a caller-supplied render scale to `>= 1.0`, substituting `1.0` for
/// non-finite values so degenerate inputs cannot produce NaN transforms.
fn sanitize_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.max(1.0)
    } else {
        1.0
    }
}

/// Paint cursor art across a display seam, keeping its badge on the anchor display.
#[allow(clippy::too_many_arguments)]
pub fn paint_cursor_with_badge(
    pm: &mut tiny_skia::Pixmap,
    core: &RenderStateCore,
    origin_x: f64,
    origin_y: f64,
    focus_rect: Option<FocusRect>,
    backing_scale: f32,
    show_badge: bool,
) {
    paint_cursor_with_scales(
        pm,
        core,
        origin_x,
        origin_y,
        focus_rect,
        backing_scale,
        backing_scale,
        show_badge,
    );
}

/// Paint a single cursor using separate coordinate and visual scales.
///
/// `coord_scale` converts caller coordinates (`core.pos`, `origin_x`/`origin_y`,
/// and motion-effect positions) into destination pixmap pixels. `visual_scale`
/// scales the cursor artwork, halo, float offset, tip-to-badge anchor offset,
/// session badge, and motion-effect dimensions (radii, stroke widths, and
/// magnet inflation) in pixmap pixels.
///
/// When `coord_scale == visual_scale` (for example on macOS, where coordinates
/// are logical points and the pixmap is sized at `logical * backing_scale`),
/// this matches [`paint_cursor_with_badge`]. When `coord_scale == 1.0` and
/// `visual_scale` is a monitor's DPI scale (for example on Windows under
/// Per-Monitor V2 DPI awareness, where coordinates and the layered surface are
/// already in physical pixels), the hotspot stays pinned to its physical
/// coordinate while the pointer, click ripple, and session badge scale cleanly
/// to match logical-point HiDPI proportions.
#[allow(clippy::too_many_arguments)]
pub fn paint_cursor_with_scales(
    pm: &mut tiny_skia::Pixmap,
    core: &RenderStateCore,
    origin_x: f64,
    origin_y: f64,
    _focus_rect: Option<FocusRect>,
    coord_scale: f32,
    visual_scale: f32,
    show_badge: bool,
) {
    if !core.is_revealed() || core.pinned_target_off_workspace {
        return;
    }

    let cs = sanitize_scale(coord_scale);
    let vs = sanitize_scale(visual_scale);
    let cs64 = f64::from(cs);
    let vs64 = f64::from(vs);

    let options = core.options();
    // Themes pivot on their hotspot, which is drawn at the pointer point.
    let (tip_x, tip_y) = crate::pointer_for_anchor(core.pos.0, core.pos.1, core.heading);
    // The arrow is upright (the rest heading) unless `cursor.rotate` turns
    // it while it travels. The hotspot above still follows the planned
    // heading, so it lands on the target either way.
    let rotation = core.painted_rotation();
    let heading = crate::trajectory::REST_HEADING + rotation;
    let float = core.float_offset();
    let (tip_px_x, tip_px_y) = ((tip_x - origin_x) * cs64, (tip_y - origin_y) * cs64);
    // Cursor anchor in pixmap-pixel space for the session badge. When
    // `coord_scale == visual_scale`, preserve the exact `(pos - origin) * scale`
    // calculation; otherwise extend the tip-to-anchor offset by `visual_scale`
    // so the badge keeps the same clearance below the scaled pointer artwork.
    let (px, py) = if (cs64 - vs64).abs() <= f64::from(f32::EPSILON) {
        (
            (core.pos.0 - origin_x) * cs64,
            (core.pos.1 - origin_y) * cs64,
        )
    } else {
        let (sin_h, cos_h) = core.heading.sin_cos();
        (
            tip_px_x + cos_h * crate::POINTER_ANCHOR_OFFSET * vs64,
            tip_px_y + sin_h * crate::POINTER_ANCHOR_OFFSET * vs64,
        )
    };
    let alpha_scale = core.idle_alpha as f32;

    let effects = core.effect_frame();
    let effect_rgb = effect_rgb(crate::session_fill_rgba(&core.cfg.cursor_id));
    let to_px = |x: f64, y: f64| {
        (
            ((x - origin_x) * cs64) as f32,
            ((y - origin_y) * cs64) as f32,
        )
    };
    // The halo (`cursor.halo`) sits behind the arrow body and moves, floats
    // and turns with it. Translucent, so not on surfaces that cannot blend.
    if options.halo && core.effects_capable {
        let (bx, by) = crate::cursor_pose::BODY_OFFSET_PT;
        let (sin, cos) = rotation.sin_cos();
        let cx = tip_px_x + (bx * cos - by * sin + float.dx) * vs64;
        let cy = tip_px_y + (bx * sin + by * cos + float.dy) * vs64;
        crate::cursor_pose::paint_halo(
            pm,
            cx as f32,
            cy as f32,
            crate::cursor_pose::HALO_RADIUS_PT * vs,
            crate::cursor_pose::halo_rgb(core.theme.as_deref(), &core.cfg.cursor_id),
            crate::cursor_pose::HALO_PEAK_ALPHA * alpha_scale,
        );
    }
    paint_effects_under(pm, &effects, effect_rgb, f64::from(alpha_scale), &to_px, vs);
    // Click squish scales the artwork about its hotspot.
    let art_scale = vs * (1.0 - effects.squish as f32);

    // Every theme paints its idle frame: the cursor draws no action marks.
    let idle_visual;
    let visual = if core.painted_action() == core.visual.resolved_action {
        &core.visual
    } else {
        idle_visual = CursorVisualState {
            requested_action: CursorAction::Idle,
            resolved_action: CursorAction::Idle,
            ..core.visual.clone()
        };
        &idle_visual
    };
    if let Some(theme) = core.theme.as_deref() {
        let tint = (theme.id == crate::DEFAULT_THEME_ID)
            .then(|| crate::session_fill_rgba(&core.cfg.cursor_id));
        crate::paint_compiled_theme_with_float(
            pm,
            theme,
            visual,
            tip_px_x as f32,
            tip_px_y as f32,
            heading as f32,
            art_scale,
            alpha_scale,
            tint,
            float.dx as f32,
            float.dy as f32,
        );
    } else {
        // Defensive fallback for a manually constructed RenderStateCore. The
        // normal constructor always resolves either the requested theme or the
        // embedded default.
        crate::theme::paint_default_theme_with_fill(
            pm,
            visual,
            tip_px_x as f32,
            tip_px_y as f32,
            heading as f32,
            art_scale,
            alpha_scale,
            crate::session_fill_rgba(&core.cfg.cursor_id),
        );
    }
    paint_effects_over(pm, &effects, effect_rgb, f64::from(alpha_scale), &to_px, vs);

    if !show_badge {
        return;
    }
    if let Some(layout) = crate::session_badge_layout(core.session_badge_input(
        (px as f32, py as f32),
        vs,
        Some((pm.width() as f32, pm.height() as f32)),
    )) {
        crate::paint_session_badge(
            pm,
            &layout,
            crate::session_fill_rgba(&core.cfg.cursor_id),
            alpha_scale,
        );
    }
}

#[cfg(test)]
mod glide_duration_tests {
    use super::*;
    use crate::{CursorConfig, MotionStyle, MotionTiming};

    /// A click pins the cursor to its target window; a later move with no
    /// target must drop that pin, or the overlay stays ordered under every
    /// window covering the old target and the moved cursor is hidden (#2993).
    #[test]
    fn unpin_drops_the_window_an_earlier_action_pinned() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.apply_command_base(OverlayCommand::PinAbove(42), true, true);
        core.pinned_target_off_workspace = true;
        core.apply_command_base(OverlayCommand::Unpin, true, true);
        assert_eq!(core.pinned_wid, None);
        assert!(!core.pinned_target_off_workspace);
    }

    #[test]
    fn unplaced_coordinates_do_not_reveal_or_schedule_idle_fade() {
        for pos in [(0.0, 0.0), (-200.0, -200.0), (-1.0e9, -1.0e9)] {
            let mut core = RenderStateCore::new(CursorConfig::default());
            core.pos = pos;
            assert!(!core.is_revealed());
            assert!(core.idle_fade_wait().is_none());
        }
    }

    #[test]
    fn a_cursor_turned_off_at_runtime_does_not_animate() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        assert!(!core.animates(), "an unplaced cursor has nothing to glide");
        core.apply_command_base(OverlayCommand::ClickPulse { x: 40.0, y: 40.0 }, true, true);
        assert!(core.animates());
        core.apply_command_base(OverlayCommand::SetEnabled(false), true, true);
        assert!(!core.animates(), "turned off after it was shown");
        core.apply_command_base(OverlayCommand::SetEnabled(true), true, true);
        assert!(core.animates());
        core.cfg.enabled = false;
        assert!(!core.animates(), "disabled at launch");
    }

    #[test]
    fn positioning_establishes_placement_independent_of_coordinates() {
        for macos in [false, true] {
            for pos in [(-200.0, -200.0), (-1.0e9, -1.0e9)] {
                for command in [
                    OverlayCommand::SnapTo {
                        x: pos.0,
                        y: pos.1,
                        heading_radians: None,
                    },
                    OverlayCommand::MoveTo {
                        x: pos.0,
                        y: pos.1,
                        end_heading_radians: 0.0,
                        target: None,
                    },
                    OverlayCommand::ClickPulse { x: pos.0, y: pos.1 },
                ] {
                    let mut core = RenderStateCore::new(CursorConfig::default());
                    core.apply_command_base(command, macos, macos);
                    assert!(core.placed);
                    assert!(core.is_revealed());
                    core.apply_command_base(
                        OverlayCommand::SnapTo {
                            x: pos.0,
                            y: pos.1,
                            heading_radians: None,
                        },
                        macos,
                        macos,
                    );
                    core.apply_command_base(
                        OverlayCommand::MoveTo {
                            x: 50.0,
                            y: 50.0,
                            end_heading_radians: 0.0,
                            target: None,
                        },
                        macos,
                        macos,
                    );
                    assert_eq!(core.pos, pos);
                    assert!(core.trajectory.is_some());
                    core.apply_command_base(OverlayCommand::SetEnabled(false), macos, macos);
                    assert!(core.placed);
                }
            }
        }
    }

    /// Run a move of `dist_pts` until it arrives and return how many seconds
    /// it took.
    fn arrival_secs(style: MotionStyle, glide_ms: f64, dist_pts: f64) -> f64 {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.motion.style = style;
        core.motion.glide_duration_ms = glide_ms;
        core.motion.idle_hide_ms = 0.0;
        // Heading pi: the classic glide leaves and arrives heading +x, an
        // effectively straight path of length ~dist_pts.
        core.heading = std::f64::consts::PI;
        core.pos = crate::anchor_for_pointer(0.0, 0.0, core.heading);
        core.placed = true;
        core.apply_command_base(
            OverlayCommand::MoveTo {
                x: dist_pts,
                y: 0.0,
                end_heading_radians: std::f64::consts::PI,
                target: None,
            },
            false,
            false,
        );
        let dt = 1.0 / 240.0;
        let mut t = 0.0;
        for _ in 0..200_000 {
            let arrived = core.tick_motion(dt);
            t += dt;
            if arrived {
                break;
            }
        }
        t
    }

    /// Seconds until a `dist_pts` move under `timing` releases its action,
    /// and the trajectory's own duration.
    fn release_and_duration(timing: MotionTiming, dist_pts: f64) -> (f64, f64) {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.motion.timing = timing;
        core.motion.idle_hide_ms = 0.0;
        core.pos = crate::anchor_for_pointer(0.0, 0.0, core.heading);
        core.placed = true;
        core.apply_command_base(
            OverlayCommand::MoveTo {
                x: dist_pts,
                y: 0.0,
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target: None,
            },
            false,
            false,
        );
        let duration = core.trajectory.as_ref().unwrap().arrival_t;
        let dt = 1.0 / 240.0;
        let mut t = 0.0;
        while !core.tick_motion(dt) {
            t += dt;
            assert!(t < 10.0, "the move never released its action");
        }
        (t + dt, duration)
    }

    /// The floor timings slow a short hop for the person watching, not for
    /// the action: it is released when the native move would have arrived,
    /// while the cursor glides on. A long move, which the floor does not
    /// stretch, and the native timing release at their own arrival.
    #[test]
    fn a_floor_timing_releases_the_action_at_the_native_arrival() {
        let dt = 1.0 / 240.0;
        for timing in [
            MotionTiming::Relaxed,
            MotionTiming::Steady,
            MotionTiming::Calm,
        ] {
            let floor = timing.floor_ms().unwrap() / 1000.0;
            let (native_release, _) = release_and_duration(MotionTiming::Native, 20.0);
            let (release, arrival) = release_and_duration(timing, 20.0);
            assert!(
                arrival >= 0.8 * floor,
                "{timing:?}: the hop is still slowed"
            );
            assert!(
                (release - native_release).abs() <= 2.0 * dt,
                "{timing:?}: released at {release}, native arrives at {native_release}"
            );
            assert!(
                release + 0.1 < arrival,
                "{timing:?}: {release} vs {arrival}"
            );
        }
        let (native_release, native_arrival) = release_and_duration(MotionTiming::Native, 20.0);
        assert!((native_release - native_arrival).abs() <= 2.0 * dt);
        let (long_release, long_arrival) = release_and_duration(MotionTiming::Steady, 1400.0);
        assert!((long_release - long_arrival).abs() <= 2.0 * dt);
    }

    #[test]
    fn fixed_duration_is_distance_independent() {
        for style in [MotionStyle::Classic, MotionStyle::SignatureArc] {
            let short = arrival_secs(style, 300.0, 120.0);
            let long = arrival_secs(style, 300.0, 1400.0);
            assert!((short - 0.3).abs() < 0.06, "{style:?} short={short}");
            assert!((long - 0.3).abs() < 0.06, "{style:?} long={long}");
        }
    }

    #[test]
    fn zero_keeps_distance_aware_timing() {
        for style in MotionStyle::ALL {
            let short = arrival_secs(style, 0.0, 120.0);
            let long = arrival_secs(style, 0.0, 1400.0);
            assert!(long > short + 0.1, "{style:?} short={short} long={long}");
        }
    }

    #[test]
    fn arrival_lets_the_settle_play_during_the_click() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.motion.style = MotionStyle::SpringSettle;
        core.pos = (100.0, 100.0);
        core.placed = true;
        core.apply_command_base(
            OverlayCommand::MoveTo {
                x: 700.0,
                y: 400.0,
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target: None,
            },
            false,
            false,
        );
        let dt = 1.0 / 120.0;
        while !core.tick_motion(dt) {}
        assert!(core.is_moving(), "the bounce is still playing at arrival");
        // Windows/Linux snap on ClickPulse; a settling move must not be cut.
        core.apply_command_base(
            OverlayCommand::ClickPulse { x: 700.0, y: 400.0 },
            false,
            false,
        );
        assert!(core.is_moving());
        for _ in 0..600 {
            core.tick_motion(dt);
        }
        assert!(core.trajectory.is_none());
        let (px, py) = crate::pointer_for_anchor(core.pos.0, core.pos.1, core.heading);
        assert!((px - 700.0).abs() < 1e-6 && (py - 400.0).abs() < 1e-6);
    }

    /// The comet trail starts at the arrow's body, under the artwork, not at
    /// the tip: the head sits `POINTER_ANCHOR_OFFSET` behind the hotspot along
    /// the arrow's axis, so the tip stays clean.
    #[test]
    fn the_comet_trail_starts_behind_the_tip() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.motion.style = MotionStyle::CometSwoop;
        core.pos = (100.0, 100.0);
        core.placed = true;
        core.apply_command_base(
            OverlayCommand::MoveTo {
                x: 900.0,
                y: 500.0,
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target: None,
            },
            false,
            false,
        );
        let mut checked = 0;
        for _ in 0..240 {
            core.tick_motion(1.0 / 120.0);
            let frame = core.effect_frame();
            // The head segment (full width) is the one that ends at the cursor;
            // a slow last step leaves it out.
            let Some(head) = frame.trail.last().filter(|seg| seg.width > 11.99) else {
                continue;
            };
            let tip = crate::pointer_for_anchor(core.pos.0, core.pos.1, core.heading);
            let to_tip = (head.b.0 - tip.0).hypot(head.b.1 - tip.1);
            assert!(
                (to_tip - crate::POINTER_ANCHOR_OFFSET).abs() < 1e-6,
                "trail head {:?} is {to_tip} from the tip {tip:?}",
                head.b
            );
            assert!(
                (head.b.0 - core.pos.0).hypot(head.b.1 - core.pos.1) < 1e-6,
                "the head is the cursor's anchor"
            );
            checked += 1;
        }
        assert!(checked > 20, "the trail was only drawn {checked} times");
    }

    /// A very short trail (the first frames of a move) fades out instead of
    /// showing a stub.
    #[test]
    fn a_very_short_comet_trail_is_faint() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.motion.style = MotionStyle::CometSwoop;
        core.pos = (100.0, 100.0);
        core.placed = true;
        core.apply_command_base(
            OverlayCommand::MoveTo {
                x: 900.0,
                y: 500.0,
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target: None,
            },
            false,
            false,
        );
        let mut strongest_early = 0.0_f64;
        let mut strongest_cruise = 0.0_f64;
        for frame_no in 0..240 {
            core.tick_motion(1.0 / 120.0);
            let alpha = core
                .effect_frame()
                .trail
                .iter()
                .map(|seg| seg.alpha)
                .fold(0.0_f64, f64::max);
            if frame_no < 4 {
                strongest_early = strongest_early.max(alpha);
            } else if frame_no > 40 {
                strongest_cruise = strongest_cruise.max(alpha);
            }
        }
        assert!(
            strongest_early < strongest_cruise * 0.5,
            "early {strongest_early} vs cruising {strongest_cruise}"
        );
    }

    #[test]
    fn effects_report_bounds_while_they_play() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.motion.style = MotionStyle::CometSwoop;
        core.pos = (100.0, 100.0);
        core.placed = true;
        core.apply_command_base(
            OverlayCommand::MoveTo {
                x: 900.0,
                y: 500.0,
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target: None,
            },
            false,
            false,
        );
        for _ in 0..30 {
            core.tick_motion(1.0 / 120.0);
        }
        let bounds = core.effect_bounds().expect("trail bounds while moving");
        assert!(bounds[2] > 10.0 && bounds[3] > 5.0);
        core.effects_capable = false;
        assert!(
            core.effect_bounds().is_none(),
            "no trail without alpha blending"
        );
        core.effects_capable = true;
        for _ in 0..600 {
            core.tick_motion(1.0 / 120.0);
        }
        assert!(core.effect_bounds().is_none());
        assert!(!core.needs_frame_tick() || core.has_resting_motion());
    }
}

#[cfg(test)]
mod session_badge_and_action_tests {
    use super::*;
    use crate::{CursorConfig, DeliveryModifier, TargetModifier};

    /// The earlier badge, kept as `cursor.badges = verbose`.
    fn verbose_core() -> RenderStateCore {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.badge_mode_override = Some(BadgeMode::Verbose);
        core
    }

    fn minimal_core() -> RenderStateCore {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.badge_mode_override = Some(BadgeMode::Minimal);
        core.motion.idle_hide_ms = 0.0;
        core.apply_command_base(
            OverlayCommand::SetSessionLabel("Research run".into()),
            false,
            false,
        );
        core
    }

    const FRAME: f64 = 1.0 / 60.0;

    fn move_to(core: &mut RenderStateCore, x: f64, y: f64) {
        core.apply_command_base(
            OverlayCommand::MoveTo {
                x,
                y,
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target: None,
            },
            true,
            true,
        );
    }

    /// Tick until the move ends, checking the badge stays empty throughout.
    fn settle_without_text(core: &mut RenderStateCore) {
        for _ in 0..600 {
            if !core.is_moving() {
                return;
            }
            assert_eq!(core.session_badge_alpha(), 0.0, "no name while moving");
            assert_eq!(core.session_badge_chip_alpha(), 0.0, "no chip while moving");
            core.tick_motion(FRAME);
        }
        panic!("the move never ended");
    }

    fn shown(core: &RenderStateCore) -> Option<crate::SessionBadgeLayout> {
        crate::session_badge_layout(core.session_badge_input(
            (core.pos.0 as f32, core.pos.1 as f32),
            1.0,
            None,
        ))
    }

    #[test]
    fn minimal_badge_shows_nothing_for_routine_actions() {
        let mut core = minimal_core();
        move_to(&mut core, 300.0, 240.0);
        settle_without_text(&mut core);
        for _ in 0..30 {
            core.tick_motion(FRAME);
        }
        assert!(core.is_revealed());
        assert!(shown(&core).is_none(), "no session name at rest when alone");

        for delivery in [None, Some(DeliveryModifier::Background)] {
            core.apply_command_base(
                OverlayCommand::BeginAction {
                    action: CursorAction::Click,
                    delivery,
                    target: Some(TargetModifier::Ax),
                },
                false,
                false,
            );
            for _ in 0..30 {
                core.tick_motion(FRAME);
                assert!(shown(&core).is_none(), "{delivery:?} earns no chip");
            }
            core.apply_command_base(OverlayCommand::EndAction(CursorAction::Click), false, false);
        }
        // A bare key press has no combo to show.
        core.apply_command_base(
            OverlayCommand::ShowKeyCombo(vec!["return".into()]),
            false,
            false,
        );
        core.tick_motion(0.3);
        assert!(shown(&core).is_none());
    }

    #[test]
    fn minimal_badge_shows_no_foreground_or_key_combo_chip() {
        let mut core = minimal_core();
        move_to(&mut core, 300.0, 240.0);
        settle_without_text(&mut core);
        core.apply_command_base(
            OverlayCommand::BeginAction {
                action: CursorAction::Key,
                delivery: Some(DeliveryModifier::Foreground),
                target: None,
            },
            false,
            false,
        );
        core.apply_command_base(
            OverlayCommand::ShowKeyCombo(vec!["cmd".into(), "c".into()]),
            false,
            false,
        );
        core.apply_command_base(OverlayCommand::EndAction(CursorAction::Key), false, false);
        let mut rest_secs = 0.0;
        while rest_secs < KEY_CHIP_SECS + 0.5 {
            core.tick_motion(FRAME);
            rest_secs += FRAME;
            assert!(shown(&core).is_none(), "minimal shows only the name");
            assert_eq!(core.key_chip_alpha(), 0.0);
        }
    }

    #[test]
    fn verbose_key_combo_chip_waits_for_rest_then_fades_within_a_second() {
        let mut core = minimal_core();
        core.badge_mode_override = Some(BadgeMode::Verbose);
        move_to(&mut core, 300.0, 240.0);
        for _ in 0..600 {
            if !core.is_moving() {
                break;
            }
            core.tick_motion(FRAME);
        }
        // Let the reveal name fade first so only the chip is on screen.
        core.tick_motion(SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS);
        core.apply_command_base(
            OverlayCommand::BeginAction {
                action: CursorAction::Key,
                delivery: Some(DeliveryModifier::Foreground),
                target: None,
            },
            false,
            false,
        );
        assert!(core.apply_command_base(
            OverlayCommand::ShowKeyCombo(vec!["cmd".into(), "c".into()]),
            false,
            false,
        ));
        // Nothing plays until the action ends.
        for _ in 0..30 {
            core.tick_motion(FRAME);
            assert_eq!(core.key_chip_alpha(), 0.0, "waits for the action to end");
        }
        core.apply_command_base(OverlayCommand::EndAction(CursorAction::Key), false, false);

        let expected = crate::badge_mode::format_key_combo(&["cmd".into(), "c".into()]);
        let mut peak: f32 = 0.0;
        let mut visible_secs = 0.0;
        let mut rest_secs = 0.0;
        while core.key_chip.is_some() {
            core.tick_motion(FRAME);
            rest_secs += FRAME;
            let alpha = core.key_chip_alpha();
            peak = peak.max(alpha);
            if alpha > 0.001 {
                visible_secs += FRAME;
                let layout = shown(&core).expect("the chip paints");
                assert_eq!(
                    layout.label.as_ref().map(|label| label.text.clone()),
                    expected
                );
            }
            if core.key_chip.is_some() {
                assert!(
                    core.session_badge_needs_frame_tick(),
                    "the chip keeps frames coming"
                );
            }
            assert!(rest_secs < 2.0, "the chip must end");
        }
        assert_eq!(peak, 1.0);
        assert!(
            (KEY_CHIP_SECS - 0.05..=KEY_CHIP_SECS + 0.05).contains(&rest_secs),
            "{rest_secs}"
        );
        assert!(visible_secs <= 1.0, "{visible_secs}");
    }

    #[test]
    fn minimal_name_shows_on_hover_and_with_peers_but_never_while_moving() {
        let mut core = minimal_core();
        move_to(&mut core, 300.0, 240.0);
        settle_without_text(&mut core);
        assert_eq!(core.session_badge_alpha(), 0.0);

        // Hover reveals the name at once.
        assert!(core.update_session_badge_hover(Some((core.pos.0, core.pos.1))));
        assert_eq!(core.session_badge_alpha(), 1.0);
        assert!(core.update_session_badge_hover(Some((900.0, 900.0))));
        assert_eq!(core.session_badge_alpha(), 0.0);

        // A second agent cursor on screen fades the name in quickly.
        core.peer_cursors_visible = true;
        assert!(core.session_badge_needs_frame_tick());
        core.tick_motion(MINIMAL_NAME_FADE_SECS + FRAME);
        assert_eq!(core.session_badge_alpha(), 1.0);
        let layout = shown(&core).expect("the name paints");
        assert_eq!(
            layout.label.map(|label| label.text),
            Some("Research run".to_owned())
        );

        // It drops the moment the cursor moves, and comes back at rest.
        move_to(&mut core, 600.0, 400.0);
        core.tick_motion(FRAME);
        settle_without_text(&mut core);
        core.tick_motion(MINIMAL_NAME_FADE_SECS + FRAME);
        assert_eq!(core.session_badge_alpha(), 1.0);

        core.peer_cursors_visible = false;
        core.tick_motion(MINIMAL_NAME_FADE_SECS + FRAME);
        assert_eq!(core.session_badge_alpha(), 0.0);
    }

    #[test]
    fn key_chip_plays_even_if_its_action_never_ends() {
        let mut core = minimal_core();
        move_to(&mut core, 300.0, 240.0);
        settle_without_text(&mut core);
        core.badge_mode_override = Some(BadgeMode::Verbose);
        core.apply_command_base(
            OverlayCommand::BeginAction {
                action: CursorAction::Key,
                delivery: Some(DeliveryModifier::Foreground),
                target: None,
            },
            false,
            false,
        );
        core.apply_command_base(
            OverlayCommand::ShowKeyCombo(vec!["cmd".into(), "c".into()]),
            false,
            false,
        );
        core.tick_motion(KEY_CHIP_ARM_TIMEOUT_SECS);
        assert_eq!(core.key_chip_alpha(), 0.0);
        core.tick_motion(0.3);
        assert!(core.key_chip_alpha() > 0.0);
        core.tick_motion(KEY_CHIP_SECS);
        assert!(core.key_chip.is_none());
    }

    #[test]
    fn off_mode_paints_no_badge_at_all() {
        let mut core = minimal_core();
        core.badge_mode_override = Some(BadgeMode::Off);
        move_to(&mut core, 300.0, 240.0);
        settle_without_text(&mut core);
        core.peer_cursors_visible = true;
        core.apply_command_base(
            OverlayCommand::BeginAction {
                action: CursorAction::Key,
                delivery: Some(DeliveryModifier::Foreground),
                target: Some(TargetModifier::Desktop),
            },
            false,
            false,
        );
        core.apply_command_base(
            OverlayCommand::ShowKeyCombo(vec!["cmd".into(), "v".into()]),
            false,
            false,
        );
        assert!(!core.session_badge_needs_hover_poll());
        for _ in 0..90 {
            core.tick_motion(FRAME);
            assert!(shown(&core).is_none());
            assert!(!core.session_badge_is_visible());
        }
    }

    #[test]
    fn switching_modes_applies_to_a_cursor_already_on_screen() {
        let mut core = minimal_core();
        core.badge_mode_override = Some(BadgeMode::Verbose);
        move_to(&mut core, 300.0, 240.0);
        core.tick_motion(FRAME);
        assert_eq!(core.session_badge_alpha(), 1.0, "verbose names on reveal");
        core.badge_mode_override = Some(BadgeMode::Minimal);
        assert_eq!(core.session_badge_alpha(), 0.0, "minimal drops it at once");
    }

    #[test]
    fn idle_hide_zero_keeps_a_positioned_session_cursor_visible() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.motion.idle_hide_ms = 0.0;
        assert!(core.apply_command_base(
            OverlayCommand::ClickPulse { x: 40.0, y: 60.0 },
            false,
            false,
        ));

        core.tick_motion(2.0);

        assert!(core.is_revealed());
        assert_eq!(
            core.pos,
            crate::anchor_for_pointer(40.0, 60.0, core.heading)
        );
        assert_eq!(core.idle_alpha, 1.0);
    }

    #[test]
    fn semantic_cue_re_reveals_an_idle_hidden_cursor_until_it_ends() {
        let frame = 1.0 / 60.0;
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.motion.idle_hide_ms = 200.0;
        core.apply_command_base(
            OverlayCommand::ClickPulse { x: 40.0, y: 60.0 },
            false,
            false,
        );
        for _ in 0..120 {
            core.tick_motion(frame);
        }
        assert_eq!(core.idle_alpha, 0.0, "the positioned cursor idles out");

        core.apply_command_base(
            OverlayCommand::BeginAction {
                action: CursorAction::Text,
                delivery: None,
                target: None,
            },
            false,
            false,
        );
        assert_eq!(core.idle_alpha, 1.0, "a keyboard cue re-reveals it");
        for _ in 0..120 {
            core.tick_motion(frame);
        }
        assert_eq!(core.idle_alpha, 1.0, "it stays visible while the cue runs");

        core.apply_command_base(OverlayCommand::EndAction(CursorAction::Text), false, false);
        for _ in 0..120 {
            core.tick_motion(frame);
        }
        assert_eq!(core.idle_alpha, 0.0, "it idles out again after the cue");
    }

    #[test]
    fn session_badge_holds_then_fades_once() {
        let mut core = verbose_core();
        assert_eq!(core.session_badge_alpha(), 0.0);
        assert!(core.apply_command_base(
            OverlayCommand::SetSessionLabel("Research".into()),
            false,
            false,
        ));
        assert_eq!(core.session_badge_alpha(), 1.0);

        core.tick_motion(SESSION_BADGE_HOLD_SECS - 0.05);
        assert_eq!(core.session_badge_alpha(), 1.0);
        core.tick_motion(SESSION_BADGE_FADE_SECS * 0.5 + 0.05);
        assert!(core.session_badge_alpha() > 0.0);
        assert!(core.session_badge_alpha() < 1.0);
        core.tick_motion(SESSION_BADGE_FADE_SECS);
        assert_eq!(core.session_badge_alpha(), 0.0);
    }

    #[test]
    fn repeated_session_label_metadata_does_not_restart_badge_timer() {
        let mut core = verbose_core();
        core.apply_command_base(
            OverlayCommand::SetSessionLabel("Research".into()),
            false,
            false,
        );
        core.tick_motion(SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS);
        assert_eq!(core.session_badge_alpha(), 0.0);

        core.apply_command_base(
            OverlayCommand::SetSessionLabel("Research".into()),
            false,
            false,
        );
        assert_eq!(core.session_badge_alpha(), 0.0);

        core.apply_command_base(
            OverlayCommand::SetSessionLabel("Writing".into()),
            false,
            false,
        );
        assert_eq!(core.session_badge_alpha(), 1.0);
    }

    #[test]
    fn revealing_hidden_cursor_restarts_badge_without_restarting_on_every_move() {
        let mut core = verbose_core();
        core.apply_command_base(
            OverlayCommand::SetSessionLabel("Research".into()),
            false,
            false,
        );
        core.tick_motion(SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS);
        assert_eq!(core.session_badge_alpha(), 0.0);

        core.apply_command_base(
            OverlayCommand::SnapTo {
                x: 100.0,
                y: 100.0,
                heading_radians: None,
            },
            false,
            false,
        );
        assert_eq!(core.session_badge_alpha(), 1.0);
        assert!(core.session_badge_needs_frame_tick());
        core.tick_motion(0.5);
        let elapsed = core.session_badge_secs;
        core.apply_command_base(
            OverlayCommand::SnapTo {
                x: 120.0,
                y: 120.0,
                heading_radians: None,
            },
            false,
            false,
        );
        assert_eq!(core.session_badge_secs, elapsed);
        core.tick_motion(SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS);
        assert!(!core.session_badge_needs_frame_tick());
    }

    #[test]
    fn hidden_session_label_keeps_the_cursor_and_its_chips() {
        let mut core = verbose_core();
        core.motion.idle_hide_ms = 0.0;
        // Applied before the label or the first reveal, as start_session does.
        core.apply_command_base(OverlayCommand::SetSessionLabelVisible(false), false, false);
        core.apply_command_base(
            OverlayCommand::SetSessionLabel("Research".into()),
            false,
            false,
        );
        move_to(&mut core, 300.0, 240.0);
        // A verbose badge would name the cursor from the moment it is revealed.
        settle_without_text(&mut core);
        assert!(core.is_revealed(), "the cursor still shows");
        assert_eq!(core.session_badge_alpha(), 0.0, "no initial reveal");
        assert!(shown(&core).is_none(), "no empty pill");
        core.tick_motion(SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS);
        assert!(!core.session_badge_needs_frame_tick());
        assert!(!core.session_badge_needs_hover_poll());
        assert!(!core.update_session_badge_hover(Some(core.pos)));
        assert_eq!(core.session_badge_alpha(), 0.0, "no hover reveal");

        // Delivery and target chips paint on their own pill.
        core.apply_command_base(
            OverlayCommand::BeginAction {
                action: CursorAction::Text,
                delivery: Some(DeliveryModifier::Background),
                target: Some(TargetModifier::Ax),
            },
            false,
            false,
        );
        core.tick_motion(FRAME);
        let layout = shown(&core).expect("the chips paint");
        assert!(layout.label.is_none());
        assert!(layout.delivery_chip.is_some() && layout.target_chip.is_some());
        assert!(layout.pill_alpha > 0.0);

        // Peers, metadata refreshes and theme changes keep it hidden.
        core.peer_cursors_visible = true;
        core.badge_mode_override = Some(BadgeMode::Minimal);
        core.tick_motion(MINIMAL_NAME_FADE_SECS + FRAME);
        assert_eq!(core.session_badge_alpha(), 0.0);
        core.badge_mode_override = Some(BadgeMode::Verbose);
        core.apply_command_base(
            OverlayCommand::SetSessionLabel("Writing".into()),
            false,
            false,
        );
        core.apply_command_base(
            OverlayCommand::SetTheme {
                theme_id: crate::DEFAULT_THEME_ID.into(),
                reduced_motion: crate::ReducedMotion::Auto,
            },
            false,
            false,
        );
        assert!(!core.show_session_label);
        assert_eq!(core.session_badge_alpha(), 0.0);
        assert_eq!(core.session_label.as_deref(), Some("Writing"), "label kept");

        // Showing it again replays the initial reveal.
        core.apply_command_base(OverlayCommand::SetSessionLabelVisible(true), false, false);
        assert_eq!(core.session_badge_alpha(), 1.0);
        assert!(core.session_badge_needs_hover_poll());
    }

    #[test]
    fn hardware_pointer_hover_reveals_only_while_over_cursor() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.pos = (300.0, 240.0);
        core.placed = true;
        core.apply_command_base(
            OverlayCommand::SetSessionLabel("Research".into()),
            false,
            false,
        );
        core.tick_motion(SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS);
        assert_eq!(core.session_badge_alpha(), 0.0);
        assert!(core.session_badge_needs_hover_poll());

        assert!(core.update_session_badge_hover(Some((302.0, 238.0))));
        assert_eq!(core.session_badge_alpha(), 1.0);
        assert!(!core.update_session_badge_hover(Some((304.0, 241.0))));
        assert_eq!(core.session_badge_alpha(), 1.0);

        assert!(core.update_session_badge_hover(Some((500.0, 500.0))));
        assert_eq!(core.session_badge_alpha(), 0.0);
    }

    #[test]
    fn movement_and_click_pulse_preserve_the_active_semantic_context() {
        // Text keeps its action through a pulse; Click re-begins itself and
        // must carry the declared delivery and target across that restart.
        for action in [CursorAction::Text, CursorAction::Click] {
            let mut core = RenderStateCore::new(CursorConfig::default());
            core.pos = (20.0, 20.0);
            core.placed = true;
            core.apply_command_base(
                OverlayCommand::BeginAction {
                    action,
                    delivery: Some(DeliveryModifier::Background),
                    target: Some(TargetModifier::Ax),
                },
                false,
                false,
            );
            core.apply_command_base(
                OverlayCommand::MoveTo {
                    x: 200.0,
                    y: 100.0,
                    end_heading_radians: 0.0,
                    target: None,
                },
                false,
                false,
            );
            assert_eq!(core.visual.resolved_action, action);
            assert_eq!(
                (core.visual.delivery, core.visual.target),
                (Some(DeliveryModifier::Background), Some(TargetModifier::Ax)),
                "{action:?} after move"
            );
            core.apply_command_base(
                OverlayCommand::ClickPulse { x: 200.0, y: 100.0 },
                false,
                false,
            );
            assert_eq!(core.visual.resolved_action, action);
            assert_eq!(
                (core.visual.delivery, core.visual.target),
                (Some(DeliveryModifier::Background), Some(TargetModifier::Ax)),
                "{action:?} after click pulse"
            );
            assert_eq!(
                core.badge_modifiers,
                Some((Some(DeliveryModifier::Background), Some(TargetModifier::Ax))),
                "{action:?} badge context"
            );
        }
    }

    #[test]
    fn modifiers_live_in_the_badge_then_fade_after_action_completion() {
        let mut core = verbose_core();
        core.pos = (200.0, 200.0);
        core.placed = true;
        core.apply_command_base(
            OverlayCommand::BeginAction {
                action: CursorAction::Click,
                delivery: Some(DeliveryModifier::Foreground),
                target: Some(TargetModifier::Pixel),
            },
            false,
            false,
        );
        assert_eq!(
            core.badge_modifiers,
            Some((
                Some(DeliveryModifier::Foreground),
                Some(TargetModifier::Pixel)
            ))
        );
        assert_eq!(core.session_badge_chip_alpha(), 1.0);
        assert!(core.session_badge_is_visible());

        let frame = 1.0 / 60.0;
        for _ in 0..=((CursorAction::Click.duration_secs() / frame).ceil() as usize) {
            core.tick_motion(frame);
        }
        assert!(core.session_badge_chip_alpha() > 0.0);
        assert!(core.session_badge_chip_alpha() < 1.0);
        assert!(core.session_badge_needs_frame_tick());

        core.tick_motion(SESSION_BADGE_FADE_SECS);
        assert_eq!(core.badge_modifiers, None);
        assert_eq!(core.session_badge_chip_alpha(), 0.0);
    }

    #[test]
    fn modifier_preemption_replaces_the_badge_context_without_cross_fading() {
        let mut core = verbose_core();
        core.apply_command_base(
            OverlayCommand::BeginAction {
                action: CursorAction::Observe,
                delivery: Some(DeliveryModifier::Background),
                target: Some(TargetModifier::Ax),
            },
            false,
            false,
        );
        core.apply_command_base(
            OverlayCommand::BeginAction {
                action: CursorAction::Text,
                delivery: Some(DeliveryModifier::Foreground),
                target: Some(TargetModifier::Browser),
            },
            false,
            false,
        );
        assert_eq!(
            core.badge_modifiers,
            Some((
                Some(DeliveryModifier::Foreground),
                Some(TargetModifier::Browser)
            ))
        );
        assert_eq!(core.badge_modifier_fade_secs, None);
        assert_eq!(core.session_badge_chip_alpha(), 1.0);
    }
}

#[cfg(test)]
mod backing_scale_tests {
    use super::*;
    use crate::CursorConfig;

    fn visible_pixel_count(pm: &tiny_skia::Pixmap) -> u32 {
        // Count strongly visible coverage, not the halo's feather pixels.
        // Low-alpha gradient coverage is quantized differently across scales
        // and is not useful evidence for the backing-scale regression.
        pm.data().chunks_exact(4).filter(|px| px[3] > 96).count() as u32
    }

    fn visible_bounds(pm: &tiny_skia::Pixmap) -> (u32, u32) {
        let mut min_x = u32::MAX;
        let mut min_y = u32::MAX;
        let mut max_x = 0;
        let mut max_y = 0;
        for (index, pixel) in pm.data().chunks_exact(4).enumerate() {
            if pixel[3] <= 96 {
                continue;
            }
            let x = index as u32 % pm.width();
            let y = index as u32 / pm.width();
            min_x = min_x.min(x);
            min_y = min_y.min(y);
            max_x = max_x.max(x);
            max_y = max_y.max(y);
        }
        assert_ne!(min_x, u32::MAX, "render should have visible pixels");
        (max_x - min_x + 1, max_y - min_y + 1)
    }

    fn render_at(backing_scale: f32, logical_size: u32) -> tiny_skia::Pixmap {
        let mut core = RenderStateCore::new(CursorConfig::default());
        // Place the cursor at the centre of the logical area and disable
        // idle-fade so the arrow paints at full alpha regardless of timing.
        let centre = logical_size as f64 / 2.0;
        core.pos = (centre, centre);
        core.placed = true;
        core.idle_alpha = 1.0;
        core.visible = true;

        // The pixmap is sized in *pixmap* pixels (logical × backing_scale)
        // — that's the macOS retina pipeline: allocate at physical pixels,
        // then let paint_cursor scale into them.
        let pm_size = (logical_size as f32 * backing_scale) as u32;
        let mut pm = tiny_skia::Pixmap::new(pm_size, pm_size).unwrap();
        paint_cursor(&mut pm, &core, 0.0, 0.0, None, backing_scale);
        pm
    }

    #[test]
    fn cursor_pinned_to_an_off_workspace_window_paints_nothing() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.pos = (32.0, 32.0);
        core.placed = true;
        core.idle_alpha = 1.0;
        core.visible = true;
        core.pinned_target_off_workspace = true;
        let mut pm = tiny_skia::Pixmap::new(64, 64).unwrap();
        paint_cursor(&mut pm, &core, 0.0, 0.0, None, 1.0);
        assert_eq!(visible_pixel_count(&pm), 0);

        core.pinned_target_off_workspace = false;
        paint_cursor(&mut pm, &core, 0.0, 0.0, None, 1.0);
        assert!(visible_pixel_count(&pm) > 0);
    }

    /// The compiled artifact contains vector geometry. Skia must rasterize it
    /// at the destination backing scale, so linear dimensions grow 1:2:3 and
    /// strongly visible coverage grows approximately with the square.
    #[test]
    fn compiled_vectors_render_at_one_two_and_three_x() {
        let pm_1x = render_at(1.0, 200);
        let pm_2x = render_at(2.0, 200);
        let pm_3x = render_at(3.0, 200);

        let n_1x = visible_pixel_count(&pm_1x);
        let n_2x = visible_pixel_count(&pm_2x);
        let n_3x = visible_pixel_count(&pm_3x);

        assert!(n_1x > 0, "1× render should paint SOMETHING (got {n_1x})");
        assert!(n_2x > 0, "2× render should paint SOMETHING (got {n_2x})");
        assert!(n_3x > 0, "3× render should paint SOMETHING (got {n_3x})");

        let ratio_2x = n_2x as f64 / n_1x as f64;
        let ratio_3x = n_3x as f64 / n_1x as f64;
        assert!(
            ratio_2x > 3.0 && ratio_2x < 5.0,
            "2× backing_scale should produce ~4× more visible pixels: \
             got n_1x={n_1x}, n_2x={n_2x}, ratio={ratio_2x:.2}"
        );
        assert!(
            ratio_3x > 7.0 && ratio_3x < 11.0,
            "3× backing_scale should produce ~9× more visible pixels: \
             got n_1x={n_1x}, n_3x={n_3x}, ratio={ratio_3x:.2}"
        );

        let bounds_1x = visible_bounds(&pm_1x);
        let bounds_2x = visible_bounds(&pm_2x);
        let bounds_3x = visible_bounds(&pm_3x);
        for (one, two, three) in [
            (bounds_1x.0, bounds_2x.0, bounds_3x.0),
            (bounds_1x.1, bounds_2x.1, bounds_3x.1),
        ] {
            assert!(
                (two as f64 / one as f64 - 2.0).abs() < 0.15,
                "2× visible bounds should double: {one}, {two}"
            );
            assert!(
                (three as f64 / one as f64 - 3.0).abs() < 0.20,
                "3× visible bounds should triple: {one}, {three}"
            );
        }
    }

    fn max_channel_diff(a: &tiny_skia::Pixmap, b: &tiny_skia::Pixmap) -> u8 {
        assert_eq!(a.width(), b.width());
        assert_eq!(a.height(), b.height());
        a.data()
            .iter()
            .zip(b.data().iter())
            .map(|(x, y)| x.abs_diff(*y))
            .max()
            .unwrap_or(0)
    }

    #[test]
    fn physical_coords_with_visual_scale_matches_logical_hidpi_render() {
        for scale in [1.25_f32, 1.5, 2.0, 3.0] {
            let s = f64::from(scale);
            let width = (400.0 * scale) as u32;
            let height = (300.0 * scale) as u32;

            let make_core = |tip_x: f64, tip_y: f64| {
                let mut core = RenderStateCore::new(CursorConfig::default());
                core.badge_mode_override = Some(BadgeMode::Verbose);
                core.options_override = Some(CursorOptions {
                    halo: true,
                    float: false,
                    rotate: crate::RotateMode::Off,
                });
                core.motion.effects = crate::MotionEffects {
                    ripple: Some(true),
                    squish: Some(true),
                    ..Default::default()
                };
                core.motion.idle_hide_ms = 0.0;
                core.apply_command_base(
                    OverlayCommand::SetSessionLabel("Research run".into()),
                    false,
                    false,
                );
                core.apply_command_base(
                    OverlayCommand::ClickPulse { x: tip_x, y: tip_y },
                    false,
                    false,
                );
                core.tick_motion(0.1);
                core
            };

            let logical = make_core(200.0, 140.0);
            let physical = make_core(200.0 * s, 140.0 * s);

            let mut pm_logical = tiny_skia::Pixmap::new(width, height).unwrap();
            let mut pm_physical = tiny_skia::Pixmap::new(width, height).unwrap();
            paint_cursor(&mut pm_logical, &logical, 0.0, 0.0, None, scale);
            paint_cursor_with_scales(
                &mut pm_physical,
                &physical,
                0.0,
                0.0,
                None,
                1.0,
                scale,
                true,
            );

            let diff = max_channel_diff(&pm_logical, &pm_physical);
            assert!(
                diff <= 1,
                "physical (coord=1.0, visual={scale}) drifted from logical HiDPI render by {diff} LSB"
            );
            assert!(visible_pixel_count(&pm_physical) > 0);
        }
    }

    #[test]
    fn visual_scale_grows_arrow_ripple_bounds_and_clears_badge_gap() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.badge_mode_override = Some(BadgeMode::Verbose);
        core.options_override = Some(CursorOptions::NONE);
        core.motion.idle_hide_ms = 0.0;
        core.motion.effects = crate::MotionEffects {
            ripple: Some(true),
            squish: Some(false),
            ..Default::default()
        };
        core.apply_command_base(
            OverlayCommand::SetSessionLabel("Agent".into()),
            false,
            false,
        );
        core.apply_command_base(
            OverlayCommand::ClickPulse { x: 400.0, y: 300.0 },
            false,
            false,
        );
        core.tick_motion(0.12);

        let bounds_1x = core.effect_bounds_with_scale(1.0).unwrap();
        assert_eq!(Some(bounds_1x), core.effect_bounds());

        let mut prev_w = 0;
        let mut prev_h = 0;
        for scale in [1.0_f32, 1.25, 1.5, 2.0, 3.0] {
            let mut arrow_pm = tiny_skia::Pixmap::new(900, 900).unwrap();
            let mut arrow_only = RenderStateCore::new(CursorConfig::default());
            arrow_only.options_override = Some(CursorOptions::NONE);
            arrow_only.motion.idle_hide_ms = 0.0;
            arrow_only.apply_command_base(
                OverlayCommand::ClickPulse { x: 400.0, y: 300.0 },
                false,
                false,
            );
            arrow_only.click_age = None;
            paint_cursor_with_scales(
                &mut arrow_pm,
                &arrow_only,
                0.0,
                0.0,
                None,
                1.0,
                scale,
                false,
            );
            let (aw, ah) = visible_bounds(&arrow_pm);
            assert!(
                aw > prev_w && ah > prev_h,
                "arrow bounds should grow at {scale}x: ({aw}, {ah}) vs ({prev_w}, {prev_h})"
            );
            prev_w = aw;
            prev_h = ah;

            // The scaled visual anchor shifts along heading so badge clearance
            // stays strictly proportional to `scale`.
            let (ax, ay) = core.visual_anchor(scale);
            let expected_ax =
                400.0 + core.heading.cos() * crate::POINTER_ANCHOR_OFFSET * f64::from(scale);
            let expected_ay =
                300.0 + core.heading.sin() * crate::POINTER_ANCHOR_OFFSET * f64::from(scale);
            assert!((ax - expected_ax).abs() < 1e-6);
            assert!((ay - expected_ay).abs() < 1e-6);

            let badge = crate::session_badge_layout(core.session_badge_input(
                (ax as f32, ay as f32),
                scale,
                None,
            ))
            .unwrap();
            let expected_badge_top = ay as f32 + crate::BADGE_CURSOR_GAP * scale;
            assert!((badge.rect.top() - expected_badge_top).abs() < 0.01);
            assert!((badge.rect.height() - crate::BADGE_HEIGHT * scale).abs() < 0.01);

            // Ripple bounds remain centered at (400, 300) and scale linearly.
            let fx = core.effect_bounds_with_scale(scale).unwrap();
            let cx = fx[0] + fx[2] * 0.5;
            let cy = fx[1] + fx[3] * 0.5;
            assert!(
                (cx - 400.0).abs() < 1e-6,
                "ripple x center drifted at {scale}x"
            );
            assert!(
                (cy - 300.0).abs() < 1e-6,
                "ripple y center drifted at {scale}x"
            );
            assert!(
                (fx[2] - bounds_1x[2] * f64::from(scale)).abs() < 1e-6,
                "ripple width at {scale}x"
            );
        }

        // Degenerate scales clamp safely to 1.0.
        for bad in [
            0.0_f32,
            -2.0,
            0.5,
            f32::NAN,
            f32::INFINITY,
            f32::NEG_INFINITY,
        ] {
            assert_eq!(core.visual_anchor(bad), core.pos);
            assert_eq!(core.effect_bounds_with_scale(bad), Some(bounds_1x));
        }
    }

    #[test]
    fn hover_hit_area_scales_with_visual_scale_in_physical_pixels() {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.badge_mode_override = Some(BadgeMode::Verbose);
        core.motion.idle_hide_ms = 0.0;
        core.apply_command_base(
            OverlayCommand::SetSessionLabel("Research".into()),
            false,
            false,
        );
        core.apply_command_base(
            OverlayCommand::ClickPulse { x: 400.0, y: 300.0 },
            false,
            false,
        );
        core.tick_motion(SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS);
        assert_eq!(core.session_badge_alpha(), 0.0);

        let scale = 2.0_f32;
        let (ax, ay) = core.visual_anchor(scale);
        // 55 px right of the 2x anchor is outside the 1x hit radius (~34.4 px)
        // but comfortably inside the 2x hit radius (~68.9 px).
        let outer_2x = (ax + 55.0, ay);
        assert!(!core.update_session_badge_hover_scaled(Some(outer_2x), 1.0));
        assert!(core.update_session_badge_hover_scaled(Some(outer_2x), scale));
        assert_eq!(core.session_badge_alpha(), 1.0);

        // Moving onto the revealed 2x badge pill keeps hover active.
        let badge = crate::session_badge_layout(core.session_badge_input(
            (ax as f32, ay as f32),
            scale,
            None,
        ))
        .unwrap();
        let inside_badge = (
            f64::from(badge.rect.left() + badge.rect.width() * 0.5),
            f64::from(badge.rect.top() + badge.rect.height() * 0.5),
        );
        assert!(!core.update_session_badge_hover_scaled(Some(inside_badge), scale));
        assert_eq!(core.session_badge_alpha(), 1.0);

        assert!(core.update_session_badge_hover_scaled(Some((900.0, 900.0)), scale));
        assert_eq!(core.session_badge_alpha(), 0.0);
    }

    #[test]
    fn hover_on_edge_clamped_session_badge_keeps_badge_visible() {
        let scale = 2.0_f32;
        let (w, h) = (500u32, 400u32);
        let hover_radius = crate::theme::DISPLAY_SIZE as f64 * 0.82 * f64::from(scale);

        for (origin_x, origin_y) in [(0.0, 0.0), (-500.0, -400.0)] {
            let frame = crate::ScreenFrame::new(origin_x, origin_y, f64::from(w), f64::from(h));
            for (local_x, local_y, pick_right_side) in [
                (5.0, 150.0, true),
                (495.0, 150.0, false),
                (250.0, 390.0, true),
                (250.0, 150.0, true),
            ] {
                let mut core = RenderStateCore::new(CursorConfig::default());
                core.badge_mode_override = Some(BadgeMode::Verbose);
                core.motion.idle_hide_ms = 0.0;
                core.apply_command_base(
                    OverlayCommand::SetSessionLabel("Very Long Session Label Name".into()),
                    false,
                    false,
                );
                core.apply_command_base(
                    OverlayCommand::ClickPulse {
                        x: origin_x + local_x,
                        y: origin_y + local_y,
                    },
                    false,
                    false,
                );

                let (ax, ay) = core.visual_anchor(scale);
                let rendered = crate::session_badge_layout(core.session_badge_input(
                    ((ax - origin_x) as f32, (ay - origin_y) as f32),
                    scale,
                    Some((w as f32, h as f32)),
                ))
                .unwrap();

                let mut pixmap = tiny_skia::Pixmap::new(w, h).unwrap();
                paint_cursor_with_scales(
                    &mut pixmap,
                    &core,
                    origin_x,
                    origin_y,
                    None,
                    1.0,
                    scale,
                    true,
                );

                let local_px = if pick_right_side {
                    f64::from(rendered.rect.right() - 20.0)
                } else {
                    f64::from(rendered.rect.left() + 20.0)
                };
                let local_py = f64::from(rendered.rect.top() + rendered.rect.height() * 0.5);
                let px = origin_x + local_px;
                let py = origin_y + local_py;

                assert!(
                    (px - ax).hypot(py - ay) > hover_radius,
                    "test point must be outside cursor hover radius"
                );
                assert!(
                    pixmap
                        .pixel(local_px.round() as u32, local_py.round() as u32)
                        .unwrap()
                        .alpha()
                        > 0,
                    "test point must land on visibly rendered badge pixels"
                );

                assert!(core.update_session_badge_hover_in_frame(
                    Some((px, py)),
                    scale,
                    Some(frame)
                ));
                core.tick_motion(SESSION_BADGE_HOLD_SECS + SESSION_BADGE_FADE_SECS);
                assert_eq!(core.session_badge_alpha(), 1.0);

                assert!(core.update_session_badge_hover_in_frame(
                    Some((origin_x + 250.0, origin_y + 10.0)),
                    scale,
                    Some(frame),
                ));
                assert_eq!(core.session_badge_alpha(), 0.0);
            }
        }
    }
}

#[cfg(test)]
mod agent_idle_tests {
    use super::*;
    use crate::CursorConfig;
    use cua_driver_core::agent_cursor::{AGENT_CURSOR_FADE, AGENT_CURSOR_IDLE_TIMEOUT};

    fn placed() -> RenderStateCore {
        let mut core = RenderStateCore::new(CursorConfig::default());
        assert!(core.apply_command_base(
            OverlayCommand::SnapTo {
                x: 40.0,
                y: 60.0,
                heading_radians: None,
            },
            false,
            false,
        ));
        core
    }

    /// Every platform renderer ticks this core, so this is the overlay side of
    /// the shared idle contract: visible for the presence agent timeout, then
    /// gone within one fade.
    #[test]
    fn default_cursor_fades_at_the_shared_agent_idle_timeout() {
        let mut core = placed();
        assert_eq!(
            core.motion.idle_hide_ms,
            AGENT_CURSOR_IDLE_TIMEOUT.as_millis() as f64
        );
        let idle = AGENT_CURSOR_IDLE_TIMEOUT.as_secs_f64();
        let step = 0.05;
        let mut t = 0.0;
        while t + step < idle - 0.1 {
            core.tick_motion(step);
            t += step;
        }
        assert!(core.is_revealed(), "still visible at {t}s");
        while t < idle + AGENT_CURSOR_FADE.as_secs_f64() + step {
            core.tick_motion(step);
            t += step;
        }
        assert!(!core.is_revealed(), "hidden after the fade at {t}s");
    }

    /// A held button is activity for as long as it is held; the timeout
    /// then counts from the release, like any other motion.
    #[test]
    fn a_held_button_keeps_the_cursor_until_release() {
        let mut core = placed();
        core.apply_command_base(OverlayCommand::SetPressed(true), false, false);
        let idle = AGENT_CURSOR_IDLE_TIMEOUT.as_secs_f64();
        let step = 0.05;
        let mut t = 0.0;
        while t < 2.0 * idle {
            core.tick_motion(step);
            t += step;
        }
        assert!(core.is_revealed(), "held for {t}s and still visible");
        core.apply_command_base(OverlayCommand::SetPressed(false), false, false);
        let mut since = 0.0;
        while since + step < idle - 0.1 {
            core.tick_motion(step);
            since += step;
        }
        assert!(core.is_revealed(), "visible {since}s after the release");
        while since < idle + AGENT_CURSOR_FADE.as_secs_f64() + step {
            core.tick_motion(step);
            since += step;
        }
        assert!(!core.is_revealed(), "hidden {since}s after the release");
    }

    #[test]
    fn one_cursor_idling_out_leaves_an_active_one_visible() {
        let mut idle = placed();
        let mut active = placed();
        // 20 Hz for the idle timeout plus a second; the active cursor acts
        // every 5 s.
        let ticks = (AGENT_CURSOR_IDLE_TIMEOUT.as_secs() + 1) * 20;
        for tick in 0..ticks {
            idle.tick_motion(0.05);
            active.tick_motion(0.05);
            if tick % 100 == 0 {
                active.apply_command_base(
                    OverlayCommand::SnapTo {
                        x: 50.0 + tick as f64,
                        y: 60.0,
                        heading_radians: None,
                    },
                    false,
                    false,
                );
            }
        }
        assert!(!idle.is_revealed());
        assert!(active.is_revealed());
    }
}

#[cfg(test)]
mod pointer_anchor_tests {
    use super::*;
    use crate::{
        track_pointer_command, CompiledAnimation, CompiledDrawCommand, CompiledFrame,
        CompiledGeometry, CompiledTheme, CompiledTransform, CursorAction, CursorConfig,
    };
    use std::f64::consts::{FRAC_PI_2, FRAC_PI_4};

    /// A theme whose only artwork is a small disc centred on a non-central
    /// hotspot, so the disc centroid is the painted hotspot.
    fn hotspot_marker_theme() -> Arc<CompiledTheme> {
        let animation = CompiledAnimation {
            still_frame: 0,
            frames: vec![CompiledFrame {
                commands: vec![CompiledDrawCommand {
                    geometries: vec![CompiledGeometry::Ellipse {
                        center: [55.0, 30.0],
                        size: [8.0, 8.0],
                    }],
                    transform: CompiledTransform::default(),
                    opacity: 1.0,
                    fill: Some([255, 0, 0, 255]),
                    stroke: None,
                }],
            }],
        };
        Arc::new(CompiledTheme {
            id: "com.example.hotspot".into(),
            name: "Hotspot".into(),
            version: "1.0.0".into(),
            author: "Example Author".into(),
            license: "MIT".into(),
            profile: crate::THEME_PROFILE.into(),
            source_hash: [0; 32],
            hotspot: [55, 30],
            actions: CursorAction::ALL
                .into_iter()
                .map(|action| (action.as_str().to_owned(), animation.clone()))
                .collect(),
        })
    }

    fn cursor() -> RenderStateCore {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.theme = Some(hotspot_marker_theme());
        // The halo would pull the measured centroid off the marker.
        core.options_override = Some(crate::CursorOptions {
            halo: false,
            ..crate::CursorOptions::DEFAULT
        });
        core.motion.idle_hide_ms = 0.0;
        core
    }

    /// Painted hotspot in logical points.
    fn painted_hotspot(core: &RenderStateCore, backing_scale: f32) -> (f64, f64) {
        let (width, height) = (
            (400.0 * backing_scale) as u32,
            (300.0 * backing_scale) as u32,
        );
        let pm = render_frame(core, width, height, 0.0, 0.0, None, backing_scale);
        let (weight, x_sum, y_sum) = pm.data().chunks_exact(4).enumerate().fold(
            (0.0, 0.0, 0.0),
            |(weight, x_sum, y_sum), (index, pixel)| {
                let alpha = f64::from(pixel[3]);
                let x = (index % pm.width() as usize) as f64 + 0.5;
                let y = (index / pm.width() as usize) as f64 + 0.5;
                (weight + alpha, x_sum + x * alpha, y_sum + y * alpha)
            },
        );
        assert!(weight > 0.0, "hotspot marker was not painted");
        let scale = f64::from(backing_scale);
        (x_sum / weight / scale, y_sum / weight / scale)
    }

    fn assert_hotspot_at(core: &RenderStateCore, backing_scale: f32, x: f64, y: f64, when: &str) {
        let (hx, hy) = painted_hotspot(core, backing_scale);
        assert!(
            (hx - x).abs() <= 0.5 && (hy - y).abs() <= 0.5,
            "{when}: hotspot painted at ({hx:.2}, {hy:.2}), expected ({x}, {y}) \
             at heading {:.3} and {backing_scale}x",
            core.heading
        );
    }

    fn settle(core: &mut RenderStateCore, _macos: bool) {
        for _ in 0..1200 {
            core.tick_motion(1.0 / 60.0);
            if core.trajectory.is_none() && core.click_age.is_none() {
                return;
            }
        }
        panic!("cursor did not settle");
    }

    /// Every pointer-producing command anchors the cursor so the theme hotspot
    /// is painted on the requested coordinate, on both the macOS
    /// (sentinel-only click snap, Swift constants) and Windows/Linux paths.
    #[test]
    fn hotspot_lands_on_requested_pointer_for_move_click_and_drag() {
        for macos in [false, true] {
            for backing_scale in [1.0_f32, 2.0] {
                // First placement from the off-screen sentinel.
                let mut core = cursor();
                core.apply_command_base(
                    OverlayCommand::ClickPulse { x: 90.0, y: 70.0 },
                    macos,
                    macos,
                );
                assert_hotspot_at(&core, backing_scale, 90.0, 70.0, "sentinel click");

                for heading in [FRAC_PI_4, 0.0, FRAC_PI_2, 3.0 * FRAC_PI_4] {
                    core.apply_command_base(
                        OverlayCommand::MoveTo {
                            x: 220.0,
                            y: 160.0,
                            end_heading_radians: heading,
                            target: None,
                        },
                        macos,
                        macos,
                    );
                    settle(&mut core, macos);
                    assert_hotspot_at(&core, backing_scale, 220.0, 160.0, "settled move");

                    core.apply_command_base(
                        OverlayCommand::ClickPulse { x: 220.0, y: 160.0 },
                        macos,
                        macos,
                    );
                    assert_hotspot_at(&core, backing_scale, 220.0, 160.0, "click pulse");

                    core.apply_command_base(
                        OverlayCommand::MoveTo {
                            x: 90.0,
                            y: 70.0,
                            end_heading_radians: heading,
                            target: None,
                        },
                        macos,
                        macos,
                    );
                    settle(&mut core, macos);
                }

                core.apply_command_base(track_pointer_command(150.0, 110.0), macos, macos);
                assert_hotspot_at(&core, backing_scale, 150.0, 110.0, "tracked drag");
            }
        }
    }

    #[test]
    fn hotspot_stays_pinned_to_physical_target_when_only_visual_scale_changes() {
        for visual_scale in [1.0_f32, 1.25, 1.5, 2.0, 3.0] {
            for (origin, target) in [
                ((0.0, 0.0), (400.0, 300.0)),
                ((-1920.0, -120.0), (-1520.0, 180.0)),
            ] {
                let mut core = cursor();
                core.options_override = Some(crate::CursorOptions::NONE);
                for heading in [FRAC_PI_4, 0.0, FRAC_PI_2, 3.0 * FRAC_PI_4] {
                    core.pos = crate::anchor_for_pointer(target.0, target.1, heading);
                    core.heading = heading;
                    core.placed = true;
                    let mut pm = tiny_skia::Pixmap::new(800, 600).unwrap();
                    paint_cursor_with_scales(
                        &mut pm,
                        &core,
                        origin.0,
                        origin.1,
                        None,
                        1.0,
                        visual_scale,
                        false,
                    );
                    let (weight, x_sum, y_sum) = pm.data().chunks_exact(4).enumerate().fold(
                        (0.0, 0.0, 0.0),
                        |(weight, x_sum, y_sum), (index, pixel)| {
                            let alpha = f64::from(pixel[3]);
                            let x = (index % pm.width() as usize) as f64 + 0.5;
                            let y = (index / pm.width() as usize) as f64 + 0.5;
                            (weight + alpha, x_sum + x * alpha, y_sum + y * alpha)
                        },
                    );
                    assert!(weight > 0.0);
                    let hx = x_sum / weight + origin.0;
                    let hy = y_sum / weight + origin.1;
                    assert!(
                        (hx - target.0).abs() <= 0.5 && (hy - target.1).abs() <= 0.5,
                        "scale={visual_scale} heading={heading:.2} origin={origin:?}: \
                         hotspot at ({hx:.2}, {hy:.2}), expected {target:?}"
                    );
                }
            }
        }
    }
}

/// Proof that moving the motion math into the `cua-cursor-motion` crate changed no
/// behaviour. `tests/fixtures/motion_equivalence.json` was captured from the
/// driver before the move (origin/main 79a4a4635) by this module's
/// `capture()`: a SHA-256 over the bits of every sample of 1650 planned
/// trajectories (6 styles x 3 timings x 8 knob sets x 11 moves, plus reduced
/// motion) and of every effect frame of 24 scripted move-and-click runs, with
/// a few readable spot samples, counts and per-case sums. On the capture
/// platform it must stay bit-identical; elsewhere, within 1e-12 relative.
#[cfg(test)]
mod motion_equivalence_tests {
    use super::*;
    use crate::trajectory::{plan_move, MoveRequest, Pt};
    use crate::{CursorConfig, MotionConfig, MotionEffects, MotionStyle, MotionTiming};
    use serde_json::{json, Value};
    use sha2::{Digest, Sha256};
    use std::f64::consts::{FRAC_PI_4, PI};

    /// Effects as each style resolved them when the fixture was captured.
    /// `signature_arc` has since turned glow, ripple and squish off by
    /// default; pinning them keeps this a test of the motion math alone.
    fn fixture_effects(style: MotionStyle) -> MotionEffects {
        match style {
            MotionStyle::SignatureArc => MotionEffects {
                glow: Some(true),
                ripple: Some(true),
                squish: Some(true),
                ..MotionEffects::default()
            },
            _ => MotionEffects::default(),
        }
    }

    /// A SHA-256 over the exact bits of every value, plus a count and two
    /// sums (plain and position-weighted) that survive the last-bit
    /// differences between platforms' math libraries.
    struct Bits {
        sha: Sha256,
        n: u64,
        s0: f64,
        s1: f64,
    }

    impl Bits {
        fn new() -> Self {
            Self {
                sha: Sha256::new(),
                n: 0,
                s0: 0.0,
                s1: 0.0,
            }
        }
        fn add(&mut self, v: f64) {
            self.n += 1;
            self.s0 += v;
            self.s1 += v * (self.n % 1000) as f64;
        }
        fn f(&mut self, v: f64) {
            self.sha.update(v.to_bits().to_le_bytes());
            self.add(v);
        }
        fn opt(&mut self, v: Option<f64>) {
            match v {
                Some(v) => {
                    self.sha.update([1]);
                    self.add(1.0);
                    self.f(v);
                }
                None => {
                    self.sha.update([0]);
                    self.add(0.0);
                }
            }
        }
        fn flag(&mut self, v: bool) {
            self.sha.update([u8::from(v)]);
            self.add(f64::from(u8::from(v)));
        }
        fn done(self) -> (String, Value) {
            let sha = self
                .sha
                .finalize()
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect();
            (sha, json!([self.n, self.s0, self.s1]))
        }
    }

    type Move = ((f64, f64), f64, (f64, f64), f64, Option<[f64; 4]>);

    fn moves() -> Vec<Move> {
        vec![
            (
                (100.0, 100.0),
                FRAC_PI_4,
                (600.0, 420.0),
                FRAC_PI_4,
                Some([560.0, 400.0, 80.0, 40.0]),
            ),
            (
                (600.0, 420.0),
                FRAC_PI_4,
                (120.0, 80.0),
                FRAC_PI_4,
                Some([100.0, 70.0, 40.0, 20.0]),
            ),
            (
                (50.0, 700.0),
                0.0,
                (1240.0, 60.0),
                FRAC_PI_4,
                Some([1220.0, 50.0, 40.0, 20.0]),
            ),
            (
                (300.0, 300.0),
                FRAC_PI_4,
                (310.0, 304.0),
                FRAC_PI_4,
                Some([305.0, 300.0, 10.0, 8.0]),
            ),
            ((800.0, 200.0), -PI / 2.0, (800.0, 640.0), FRAC_PI_4, None),
            (
                (10.0, 10.0),
                FRAC_PI_4,
                (10.0, 10.0),
                FRAC_PI_4,
                Some([0.0, 0.0, 20.0, 20.0]),
            ),
            ((0.0, 0.0), 3.0, (2400.0, 1300.0), 0.0, None),
            ((900.0, 500.0), FRAC_PI_4, (897.0, 501.0), FRAC_PI_4, None),
            (
                (1400.0, 90.0),
                2.2,
                (40.0, 880.0),
                -1.0,
                Some([20.0, 860.0, 300.0, 200.0]),
            ),
            (
                (200.0, 600.0),
                FRAC_PI_4,
                (700.0, 600.0),
                FRAC_PI_4,
                Some([f64::NAN, 0.0, 10.0, 10.0]),
            ),
            (
                (640.0, 360.0),
                FRAC_PI_4,
                (660.0, 900.0),
                FRAC_PI_4,
                Some([655.0, 895.0, 12.0, 12.0]),
            ),
        ]
    }

    fn knobs() -> Vec<(&'static str, MotionConfig)> {
        let d = MotionConfig::default();
        vec![
            ("default", d.clone()),
            (
                "straight",
                MotionConfig {
                    arc_size: 0.0,
                    ..d.clone()
                },
            ),
            (
                "wide",
                MotionConfig {
                    arc_size: 0.6,
                    arc_flow: -0.7,
                    ..d.clone()
                },
            ),
            (
                "handles",
                MotionConfig {
                    start_handle: 0.1,
                    end_handle: 0.8,
                    arc_flow: 0.9,
                    ..d.clone()
                },
            ),
            (
                "springy",
                MotionConfig {
                    spring: 0.35,
                    turn_radius: 30.0,
                    ..d.clone()
                },
            ),
            (
                "legacy_glide",
                MotionConfig {
                    glide_duration_ms: 300.0,
                    ..d.clone()
                },
            ),
            (
                "long_glide",
                MotionConfig {
                    glide_duration_ms: 2500.0,
                    ..d.clone()
                },
            ),
            (
                "speeds",
                MotionConfig {
                    peak_speed: 1500.0,
                    min_start_speed: 100.0,
                    min_end_speed: 50.0,
                    ..d
                },
            ),
        ]
    }

    fn trajectories() -> Value {
        let mut cases = Vec::new();
        for style in MotionStyle::ALL {
            for timing in [
                MotionTiming::Native,
                MotionTiming::Fitts,
                MotionTiming::Fixed,
            ] {
                for (knob, base) in knobs() {
                    for (i, (from, fh, to, eh, target)) in moves().into_iter().enumerate() {
                        for reduced in [false, true] {
                            if reduced && (knob != "default" || timing != MotionTiming::Native) {
                                continue;
                            }
                            let m = MotionConfig {
                                style,
                                timing,
                                effects: fixture_effects(style),
                                ..base.clone()
                            };
                            let req = MoveRequest {
                                from: Pt::new(from.0, from.1),
                                from_heading: fh,
                                to: Pt::new(to.0, to.1),
                                end_heading: eh,
                                target,
                                seed: format!("eq|{i}"),
                                reduced_motion: reduced,
                            };
                            let traj = plan_move(&m, &req);
                            let mut h = Bits::new();
                            for s in &traj.samples {
                                h.f(s.t);
                                h.f(s.x);
                                h.f(s.y);
                                h.f(s.heading);
                            }
                            h.f(traj.arrival_t);
                            h.opt(traj.snap_t);
                            for v in traj.target {
                                h.f(v);
                            }
                            h.flag(traj.target_known);
                            let fx = traj.effects;
                            for v in [fx.trail, fx.glow, fx.magnet, fx.ripple, fx.squish] {
                                h.flag(v);
                            }
                            let spots: Vec<Value> = (0..=2)
                                .map(|k| {
                                    let s = traj.sample_at(traj.duration() * k as f64 / 2.0);
                                    json!([s.t, s.x, s.y, s.heading])
                                })
                                .collect();
                            let (sha, agg) = h.done();
                            cases.push(json!({
                                "style": style.as_str(),
                                "timing": timing.as_str(),
                                "knobs": knob,
                                "move": i,
                                "reduced": reduced,
                                "samples": traj.samples.len(),
                                "arrival_t": traj.arrival_t,
                                "snap_t": traj.snap_t,
                                "spots": spots,
                                "sha256": sha,
                                "agg": agg,
                            }));
                        }
                    }
                }
            }
        }
        Value::Array(cases)
    }

    fn hash_frame(h: &mut Bits, core: &RenderStateCore) {
        h.f(core.pos.0);
        h.f(core.pos.1);
        h.f(core.heading);
        let frame = core.effect_frame();
        h.flag(frame.glow.is_some());
        if let Some(g) = frame.glow {
            for v in [g.x, g.y, g.r, g.alpha] {
                h.f(v);
            }
        }
        h.f(frame.trail.len() as f64);
        for seg in &frame.trail {
            for v in [seg.a.0, seg.a.1, seg.b.0, seg.b.1, seg.width, seg.alpha] {
                h.f(v);
            }
        }
        h.flag(frame.magnet.is_some());
        if let Some(m) = frame.magnet {
            for v in m.rect {
                h.f(v);
            }
            h.f(m.glow);
        }
        h.flag(frame.ripple.is_some());
        if let Some(r) = frame.ripple {
            for v in [r.x, r.y, r.r, r.width, r.alpha] {
                h.f(v);
            }
        }
        h.f(frame.squish);
        h.opt(
            core.effect_bounds()
                .map(|b| b[0] + b[1] * 3.0 + b[2] * 7.0 + b[3] * 11.0),
        );
    }

    fn effect_runs() -> Value {
        let all_on = MotionEffects {
            trail: Some(true),
            glow: Some(true),
            magnet: Some(true),
            ripple: Some(true),
            squish: Some(true),
        };
        let mut runs = Vec::new();
        for style in MotionStyle::ALL {
            for (fx_name, effects) in [("default", fixture_effects(style)), ("all_on", all_on)] {
                for capable in [true, false] {
                    let mut core = RenderStateCore::new(CursorConfig::default());
                    // The fixture pins the pre-crate driver, which had native timing.
                    core.motion = MotionConfig {
                        style,
                        effects,
                        timing: MotionTiming::Native,
                        ..MotionConfig::default()
                    };
                    core.effects_capable = capable;
                    core.pos = (100.0, 100.0);
                    core.placed = true;
                    let mut h = Bits::new();
                    let mut arrivals = 0;
                    let script: [(usize, OverlayCommand); 4] = [
                        (
                            0,
                            OverlayCommand::MoveTo {
                                x: 900.0,
                                y: 500.0,
                                end_heading_radians: FRAC_PI_4,
                                target: Some([860.0, 480.0, 80.0, 40.0]),
                            },
                        ),
                        (150, OverlayCommand::ClickPulse { x: 900.0, y: 500.0 }),
                        (
                            200,
                            OverlayCommand::MoveTo {
                                x: 140.0,
                                y: 620.0,
                                end_heading_radians: FRAC_PI_4,
                                target: None,
                            },
                        ),
                        (260, OverlayCommand::ClickPulse { x: 140.0, y: 620.0 }),
                    ];
                    let mut script = script.into_iter().peekable();
                    for frame_no in 0..420 {
                        while script.peek().is_some_and(|(at, _)| *at == frame_no) {
                            let (_, cmd) = script.next().unwrap();
                            core.apply_command_base(cmd, false, false);
                        }
                        if core.tick_motion(1.0 / 120.0) {
                            arrivals += 1;
                            h.f(frame_no as f64);
                        }
                        hash_frame(&mut h, &core);
                    }
                    let (sha, agg) = h.done();
                    runs.push(json!({
                        "style": style.as_str(),
                        "effects": fx_name,
                        "capable": capable,
                        "arrivals": arrivals,
                        "sha256": sha,
                                "agg": agg,
                    }));
                }
            }
        }
        Value::Array(runs)
    }

    fn capture() -> Value {
        json!({ "trajectories": trajectories(), "effect_runs": effect_runs() })
    }

    /// Numbers within 1e-12 relative plus 1e-9 absolute (last-bit rounding
    /// differences stay far below that; any real change does not); strings,
    /// booleans and nulls exactly.
    fn close(path: &str, was: &Value, is: &Value) {
        match (was, is) {
            (Value::Number(a), Value::Number(b)) => {
                let (a, b) = (a.as_f64().unwrap(), b.as_f64().unwrap());
                let tol = 1e-12 * a.abs().max(b.abs()) + 1e-9;
                assert!((a - b).abs() <= tol, "{path}: {a} vs {b}");
            }
            (Value::Array(a), Value::Array(b)) => {
                assert_eq!(a.len(), b.len(), "{path}: length");
                for (i, (a, b)) in a.iter().zip(b).enumerate() {
                    close(&format!("{path}[{i}]"), a, b);
                }
            }
            (Value::Object(a), Value::Object(b)) => {
                assert_eq!(a.len(), b.len(), "{path}: keys");
                for (k, v) in a {
                    if k != "sha256" {
                        close(&format!("{path}.{k}"), v, &b[k]);
                    }
                }
            }
            _ => assert_eq!(was, is, "{path}"),
        }
    }

    /// The motion did not change when its math moved into
    /// `cua-cursor-motion`. On macOS arm64, where the fixture was captured,
    /// every sample is bit-identical (the SHA-256s match). Other platforms'
    /// math libraries round the last bit of `sin`, `exp` and friends
    /// differently, so there the sample counts must match exactly and every
    /// spot sample, timing and per-case sum within 1e-12 relative.
    #[test]
    fn motion_is_unchanged_from_the_pre_cua_cursor_motion_driver() {
        let fixture: Value =
            serde_json::from_str(include_str!("../tests/fixtures/motion_equivalence.json"))
                .expect("fixture json");
        // Parse both through the same JSON reader: serde_json's default float
        // parsing is not round-trip exact.
        let now: Value = serde_json::from_str(&capture().to_string()).unwrap();
        let bit_exact = cfg!(all(target_os = "macos", target_arch = "aarch64"));
        for kind in ["trajectories", "effect_runs"] {
            let (was, is) = (
                fixture[kind].as_array().unwrap(),
                now[kind].as_array().unwrap(),
            );
            assert_eq!(was.len(), is.len(), "{kind} count");
            for (i, (was, is)) in was.iter().zip(is).enumerate() {
                close(&format!("{kind}[{i}]"), was, is);
                if bit_exact {
                    assert_eq!(was["sha256"], is["sha256"], "{kind}[{i}] bits changed");
                }
            }
        }
        assert_eq!(fixture["trajectories"].as_array().unwrap().len(), 1650);
        assert_eq!(fixture["effect_runs"].as_array().unwrap().len(), 24);
    }
}

#[cfg(test)]
mod plain_cursor_tests {
    use super::*;
    use crate::{CursorConfig, CursorOptions, MotionStyle, RotateMode};
    use std::f64::consts::FRAC_PI_4;

    fn core(options: CursorOptions) -> RenderStateCore {
        let mut core = RenderStateCore::new(CursorConfig::default());
        core.options_override = Some(options);
        core.motion.idle_hide_ms = 0.0;
        core.pos = crate::anchor_for_pointer(100.0, 100.0, FRAC_PI_4);
        core.placed = true;
        core
    }

    fn paint(core: &RenderStateCore, focus: Option<FocusRect>) -> Vec<u8> {
        let mut pixmap = tiny_skia::Pixmap::new(240, 240).unwrap();
        paint_cursor(&mut pixmap, core, 0.0, 0.0, focus, 1.0);
        pixmap.data().to_vec()
    }

    #[test]
    fn moves_and_clicks_start_no_mark() {
        for options in [CursorOptions::NONE, CursorOptions::ALL_ON] {
            let mut plain = core(options);
            plain.apply_command_base(
                OverlayCommand::MoveTo {
                    x: 160.0,
                    y: 140.0,
                    end_heading_radians: FRAC_PI_4,
                    target: None,
                },
                true,
                true,
            );
            assert_eq!(plain.visual.resolved_action, CursorAction::Idle);
            plain.apply_command_base(
                OverlayCommand::ClickPulse { x: 160.0, y: 140.0 },
                true,
                true,
            );
            assert_eq!(plain.visual.resolved_action, CursorAction::Idle);
        }
    }

    #[test]
    fn every_action_paints_the_plain_arrow() {
        let idle = paint(&core(CursorOptions::NONE), None);
        for action in CursorAction::ALL {
            let mut plain = core(CursorOptions::NONE);
            plain.apply_command_base(
                OverlayCommand::BeginAction {
                    action,
                    delivery: None,
                    target: None,
                },
                false,
                false,
            );
            for fraction in [0.0, 0.4, 0.9] {
                plain.visual.elapsed_secs = action.duration_secs() * fraction;
                assert_eq!(
                    paint(&plain, None),
                    idle,
                    "{} painted a mark at {fraction}",
                    action.as_str()
                );
            }
            assert_eq!(plain.painted_action(), CursorAction::Idle);
        }
    }

    #[test]
    fn the_arrow_stays_upright_unless_rotation_is_on() {
        let options = |rotate| CursorOptions {
            rotate,
            ..CursorOptions::NONE
        };
        let mut upright = core(options(RotateMode::Off));
        move_to(&mut upright, 200.0, 190.0);
        let mut lean = core(options(RotateMode::Lean));
        move_to(&mut lean, 200.0, 190.0);
        let mut heading = core(options(RotateMode::Heading));
        move_to(&mut heading, 200.0, 190.0);
        for cursor in [&mut upright, &mut lean, &mut heading] {
            let t = cursor.trajectory.as_ref().unwrap().arrival_t * 0.5;
            cursor.tick_motion(t);
        }
        assert_eq!(upright.painted_rotation(), 0.0);
        assert!(lean.painted_rotation().abs() > 0.1);
        assert!(lean.painted_rotation().abs() <= crate::cursor_pose::LEAN_MAX_RADIANS);
        assert!(heading.painted_rotation().abs() > lean.painted_rotation().abs());
        // Paint the same pose with and without the turn.
        heading.pos = upright.pos;
        heading.heading = upright.heading;
        assert_ne!(
            paint(&heading, None),
            paint(&upright, None),
            "heading turns it"
        );
        // A turned planner heading at rest never turns the art.
        let mut resting = core(options(RotateMode::Heading));
        let still = paint(&resting, None);
        resting.heading = FRAC_PI_4 + 0.6;
        resting.pos = crate::anchor_for_pointer(100.0, 100.0, resting.heading);
        assert_eq!(paint(&resting, None), still);
    }

    #[test]
    fn the_resting_cursor_floats_unless_float_is_off() {
        let mut still = core(CursorOptions::NONE);
        still.motion.idle_hide_ms = 20_000.0;
        let before = paint(&still, None);
        still.float_secs = 1.3;
        assert_eq!(paint(&still, None), before);
        assert!(!still.has_resting_motion());

        let mut floating = core(CursorOptions::default());
        floating.motion.idle_hide_ms = 20_000.0;
        let before = paint(&floating, None);
        floating.float_secs = 1.3;
        assert_ne!(paint(&floating, None), before);
        assert!(floating.has_resting_motion());
    }

    #[test]
    fn a_new_action_keeps_the_phase_and_settles_the_float_upright() {
        use crate::cursor_pose::{
            float_at, FLOAT_EASE_IN_SECS, FLOAT_EASE_OUT_SECS, FLOAT_HOLD_SECS,
        };
        for action in [CursorAction::Scroll, CursorAction::Text, CursorAction::Key] {
            let mut cursor = core(CursorOptions::default());
            cursor.tick_motion(1.3);
            let before = cursor.float_offset();
            assert!(before.dy < -1.0 && before.dx.abs() > 1.0, "{before:?}");
            let phase = cursor.float_secs;
            cursor.apply_command_base(
                OverlayCommand::BeginAction {
                    action,
                    delivery: None,
                    target: None,
                },
                false,
                false,
            );
            let label = action.as_str();
            assert_eq!(cursor.float_secs, phase, "{label}: the phase runs on");
            assert_eq!(cursor.float_offset(), before, "{label}: no jump");
            cursor.tick_motion(FLOAT_EASE_OUT_SECS);
            assert_eq!(cursor.float_offset(), FloatOffset::ZERO, "{label}: settled");
            assert_eq!(cursor.painted_rotation(), 0.0, "{label}: upright");
            cursor.tick_motion(FLOAT_HOLD_SECS + FLOAT_EASE_IN_SECS);
            assert_eq!(
                cursor.float_offset(),
                float_at(cursor.float_secs),
                "{label}: eases back in on the same clock"
            );
            assert!((cursor.float_secs - (phase + 1.5)).abs() < 1e-9);
        }
    }

    fn move_to(cursor: &mut RenderStateCore, x: f64, y: f64) {
        cursor.apply_command_base(
            OverlayCommand::MoveTo {
                x,
                y,
                end_heading_radians: FRAC_PI_4,
                target: None,
            },
            true,
            true,
        );
    }

    /// Play the current move at 120 Hz to the hotspot's arrival, where the
    /// click, press or drop shows. Returns the float and rotation on the
    /// arrival tick, plus the peak lift and peak rotation. The float phase
    /// runs on at exactly the tick rate throughout.
    fn play(cursor: &mut RenderStateCore) -> (FloatOffset, f64, f64, f64) {
        let mut at_arrival = None;
        let (mut peak_lift, mut peak_turn) = (0.0f64, 0.0f64);
        let mut last = (cursor.float_offset(), cursor.float_secs);
        let arrival_t = cursor
            .trajectory
            .as_ref()
            .map_or(0.0, |traj| traj.arrival_t);
        while cursor.trajectory.is_some() {
            cursor.tick_motion(1.0 / 120.0);
            let arrived = cursor.motion_t >= arrival_t;
            let float = cursor.float_offset();
            peak_lift = peak_lift.min(float.dy);
            peak_turn = peak_turn.max(cursor.painted_rotation().abs());
            assert!(
                (float.dx - last.0.dx).abs() < 0.2 && (float.dy - last.0.dy).abs() < 0.2,
                "the float jumped: {:?} -> {float:?}",
                last.0
            );
            assert!(
                (cursor.float_secs - last.1 - 1.0 / 120.0).abs() < 1e-9,
                "phase reset"
            );
            last = (float, cursor.float_secs);
            if arrived {
                at_arrival = Some((float, cursor.painted_rotation()));
                break;
            }
        }
        let (float, rot) = at_arrival.expect("the move arrives");
        (float, rot, peak_lift, peak_turn)
    }

    #[test]
    fn every_motion_style_floats_while_travelling_and_settles_on_arrival() {
        for style in MotionStyle::ALL {
            for rotate in [RotateMode::Off, RotateMode::Lean, RotateMode::Heading] {
                let mut cursor = core(CursorOptions {
                    rotate,
                    ..CursorOptions::DEFAULT
                });
                cursor.motion.style = style;
                cursor.tick_motion(1.3); // mid resting bob
                move_to(&mut cursor, 700.0, 420.0);
                let (float, rot, lift, turn) = play(&mut cursor);
                let label = format!("{style:?} {rotate:?}");
                assert_eq!(float, FloatOffset::ZERO, "{label}: float at arrival");
                assert_eq!(rot, 0.0, "{label}: upright at arrival");
                assert!(lift < -1.5, "{label}: floats while travelling ({lift})");
                match rotate {
                    RotateMode::Off => assert!(
                        turn <= crate::cursor_pose::FLOAT_TILT_RADIANS + 1e-9,
                        "{label}: only the float tilt ({turn})"
                    ),
                    RotateMode::Lean => assert!(
                        turn > 0.1 && turn <= crate::cursor_pose::LEAN_MAX_RADIANS + 1e-9,
                        "{label}: {turn}"
                    ),
                    RotateMode::Heading => assert!(turn > 0.1, "{label}: {turn}"),
                }
                // The click that follows, and a double click's second, land
                // on the hotspot: float exactly 0 and upright.
                for _ in 0..2 {
                    cursor.apply_command_base(
                        OverlayCommand::ClickPulse { x: 700.0, y: 420.0 },
                        true,
                        true,
                    );
                    assert_eq!(cursor.float_offset(), FloatOffset::ZERO, "{label}: click");
                    assert_eq!(cursor.painted_rotation(), 0.0, "{label}: click upright");
                    cursor.tick_motion(0.12);
                    assert_eq!(cursor.float_offset(), FloatOffset::ZERO, "{label}: held");
                }
                // Then it eases back in on the same clock.
                cursor.tick_motion(1.4);
                assert!(cursor.float_amplitude() > 0.99, "{label}: back in");
            }
        }
    }

    #[test]
    fn drags_float_and_lean_less_and_the_drop_lands_settled() {
        let mut cursor = core(CursorOptions {
            rotate: RotateMode::Lean,
            ..CursorOptions::DEFAULT
        });
        cursor.tick_motion(1.3);
        move_to(&mut cursor, 160.0, 300.0);
        play(&mut cursor);
        // Drag start: on the hotspot.
        cursor.apply_command_base(OverlayCommand::SetPressed(true), false, false);
        assert_eq!(cursor.float_offset(), FloatOffset::ZERO, "press settled");
        move_to(&mut cursor, 600.0, 380.0);
        let (float, rot, lift, turn) = play(&mut cursor);
        assert!(
            float == FloatOffset::ZERO && rot == 0.0,
            "drop settled: {float:?} {rot}"
        );
        assert!(lift < -1.5, "floats during the drag: {lift}");
        assert!(
            turn > 0.05
                && turn
                    <= crate::cursor_pose::LEAN_MAX_DRAG_RADIANS
                        + crate::cursor_pose::FLOAT_TILT_RADIANS
                        + 1e-9,
            "{turn}"
        );
        cursor.apply_command_base(OverlayCommand::SetPressed(false), false, false);
        assert_eq!(cursor.float_offset(), FloatOffset::ZERO, "drop settled");
        assert_eq!(cursor.painted_rotation(), 0.0);
    }

    #[test]
    fn short_hops_and_snaps_stay_upright() {
        let mut cursor = core(CursorOptions {
            rotate: RotateMode::Heading,
            ..CursorOptions::DEFAULT
        });
        move_to(&mut cursor, 125.0, 110.0);
        let (float, _, lift, turn) = play(&mut cursor);
        assert!(
            turn <= crate::cursor_pose::FLOAT_TILT_RADIANS + 1e-9,
            "no heading turn on a short hop: {turn}"
        );
        assert!(
            lift > -0.5 && float == FloatOffset::ZERO,
            "no travel float on a short hop: {lift}"
        );
        cursor.apply_command_base(
            OverlayCommand::SnapTo {
                x: 400.0,
                y: 300.0,
                heading_radians: None,
            },
            false,
            false,
        );
        assert_eq!(cursor.painted_rotation(), 0.0);
    }

    /// How much alpha the halo adds 9 pt from the body centre: the pixel
    /// painted as is, minus the same frame with `cursor.halo` off.
    fn halo_probe(cursor: &mut RenderStateCore) -> u8 {
        let alpha_at = |cursor: &RenderStateCore| {
            let mut pixmap = tiny_skia::Pixmap::new(240, 240).unwrap();
            paint_cursor(&mut pixmap, cursor, 0.0, 0.0, None, 1.0);
            let (tx, ty) = crate::pointer_for_anchor(cursor.pos.0, cursor.pos.1, cursor.heading);
            let (bx, by) = crate::cursor_pose::BODY_OFFSET_PT;
            let (x, y) = (tx + bx - 9.0, ty + by + 2.0);
            pixmap
                .pixel(x.round() as u32, y.round() as u32)
                .unwrap()
                .alpha()
        };
        let with = alpha_at(cursor);
        let saved = cursor.options_override;
        let options = cursor.options();
        cursor.options_override = Some(CursorOptions {
            halo: false,
            ..options
        });
        let without = alpha_at(cursor);
        cursor.options_override = saved;
        with.saturating_sub(without)
    }

    #[test]
    fn the_halo_shows_in_every_state_follows_drags_and_hides_with_the_cursor() {
        let mut cursor = core(CursorOptions {
            float: false,
            // The probe reads the upright body; rotation has its own tests.
            rotate: RotateMode::Off,
            ..CursorOptions::DEFAULT
        });
        let resting = halo_probe(&mut cursor);
        assert!(resting > 0, "halo at rest");
        let mut plain = core(CursorOptions::NONE);
        assert_eq!(halo_probe(&mut plain), 0, "cursor.halo off");
        plain.options_override = Some(CursorOptions {
            halo: true,
            ..CursorOptions::NONE
        });
        assert_eq!(
            halo_probe(&mut plain),
            resting,
            "the halo needs no other extra"
        );

        // Click: no ring, no grow, no pulse; the halo is unchanged.
        cursor.apply_command_base(
            OverlayCommand::ClickPulse { x: 100.0, y: 100.0 },
            true,
            true,
        );
        assert_eq!(
            halo_probe(&mut cursor),
            resting,
            "no click effect on the halo"
        );

        // Drag: pressed and moving, the halo travels with the arrow.
        cursor.apply_command_base(OverlayCommand::SetPressed(true), false, false);
        assert_eq!(
            halo_probe(&mut cursor),
            resting,
            "no press effect on the halo"
        );
        move_to(&mut cursor, 180.0, 160.0);
        cursor.tick_motion(cursor.trajectory.as_ref().unwrap().arrival_t * 0.5);
        assert!(halo_probe(&mut cursor) > 0, "halo mid-drag");
        play(&mut cursor);
        assert_eq!(halo_probe(&mut cursor), resting, "halo at the drop point");

        // Scroll and typing keep it.
        cursor.apply_command_base(
            OverlayCommand::BeginAction {
                action: CursorAction::Scroll,
                delivery: None,
                target: None,
            },
            false,
            false,
        );
        assert_eq!(halo_probe(&mut cursor), resting);

        // It fades with the idle fade and is gone when the session ends.
        cursor.idle_alpha = 0.5;
        assert!(halo_probe(&mut cursor) < resting);
        cursor.idle_alpha = 1.0;
        cursor.apply_command_base(OverlayCommand::SetEnabled(false), false, false);
        assert_eq!(halo_probe(&mut cursor), 0, "hidden with the cursor");
        // Surfaces that cannot blend get no halo.
        cursor.apply_command_base(OverlayCommand::SetEnabled(true), false, false);
        cursor.effects_capable = false;
        assert_eq!(halo_probe(&mut cursor), 0);
    }

    #[test]
    fn the_focus_rect_is_never_painted() {
        let focus = Some(FocusRect {
            rect: [20.0, 20.0, 60.0, 30.0],
            t: 0.0,
        });
        for options in [CursorOptions::NONE, CursorOptions::ALL_ON] {
            let cursor = core(options);
            assert_eq!(paint(&cursor, focus), paint(&cursor, None));
        }
    }

    #[test]
    fn rapid_retargeting_adapts_trajectory_duration_and_idle_resets_it() {
        let mut cursor = core(CursorOptions::DEFAULT);
        move_to(&mut cursor, 900.0, 600.0);
        let baseline_arrival = cursor.trajectory.as_ref().unwrap().arrival_t;
        assert!(baseline_arrival > 0.25, "baseline move should be >250 ms");

        // Advance part-way through the move, then retarget at a 100 ms cadence.
        cursor.tick_motion(0.10);
        let mid_pos = cursor.pos;
        move_to(&mut cursor, 120.0, 520.0);
        let adapted = cursor.trajectory.as_ref().unwrap();
        let start = adapted.sample_at(0.0);
        let mid_pointer = crate::pointer_for_anchor(mid_pos.0, mid_pos.1, cursor.heading);
        assert!(
            (start.x - mid_pointer.0).hypot(start.y - mid_pointer.1) < 1.0,
            "retargeted move starts from the live in-flight pose without jumping"
        );
        assert!(
            adapted.arrival_t <= 0.105 && adapted.arrival_t >= MIN_ADAPTIVE_ARRIVAL_SECS,
            "rapid cadence compresses arrival toward 100 ms, got {:.3}s",
            adapted.arrival_t
        );

        // Even faster burst clamps at MIN_ADAPTIVE_ARRIVAL_SECS instead of snapping.
        cursor.tick_motion(0.01);
        move_to(&mut cursor, 880.0, 140.0);
        cursor.tick_motion(0.01);
        move_to(&mut cursor, 140.0, 620.0);
        let clamped = cursor.trajectory.as_ref().unwrap().arrival_t;
        assert!(
            clamped >= MIN_ADAPTIVE_ARRIVAL_SECS - 1e-6,
            "adapted arrival must stay >= {MIN_ADAPTIVE_ARRIVAL_SECS}s, got {clamped:.3}s"
        );

        // After an idle gap past CADENCE_RESET_SECS, cadence resets to natural duration.
        cursor.advance_cadence_clock(CADENCE_RESET_SECS + 0.1);
        move_to(&mut cursor, 900.0, 600.0);
        let reset_arrival = cursor.trajectory.as_ref().unwrap().arrival_t;
        assert!(
            reset_arrival > 0.25,
            "idle gap must restore natural glide duration, got {reset_arrival:.3}s"
        );
    }

    #[test]
    fn fixed_timing_is_not_compressed_by_rapid_cadence() {
        let mut cfg = CursorConfig::default();
        cfg.motion.timing = crate::MotionTiming::Fixed;
        cfg.motion.glide_duration_ms = 320.0;
        let mut cursor = RenderStateCore::new(cfg);
        cursor.apply_command_base(
            OverlayCommand::SnapTo {
                x: 100.0,
                y: 100.0,
                heading_radians: Some(std::f64::consts::FRAC_PI_4),
            },
            false,
            false,
        );
        move_to(&mut cursor, 800.0, 500.0);
        let first_arrival = cursor.trajectory.as_ref().unwrap().arrival_t;
        cursor.tick_motion(0.05);
        move_to(&mut cursor, 120.0, 520.0);
        let second_arrival = cursor.trajectory.as_ref().unwrap().arrival_t;
        assert!(
            second_arrival >= 0.25 && (second_arrival - first_arrival).abs() < 0.02,
            "explicit fixed duration should be preserved (first={first_arrival:.3}s, second={second_arrival:.3}s)"
        );
    }

    #[test]
    fn click_pulse_mid_flight_fires_ripple_without_teleporting_cursor() {
        let mut cursor = core(CursorOptions::DEFAULT);
        move_to(&mut cursor, 900.0, 600.0);
        cursor.tick_motion(0.04);
        let pos_before = cursor.pos;

        // Even with click_sentinel_only = false (Linux/Windows), an immediate
        // ClickPulse sent right after a non-blocking MoveTo must not snap pos.
        cursor.apply_command_base(
            OverlayCommand::ClickPulse { x: 900.0, y: 600.0 },
            false,
            false,
        );
        assert_eq!(
            cursor.pos, pos_before,
            "mid-flight ClickPulse must not teleport cursor"
        );
        assert!(
            cursor.click_t.is_some(),
            "ClickPulse still fires its click ripple"
        );
        assert!(
            cursor.trajectory.is_some(),
            "active glide trajectory stays in flight"
        );
    }

    #[test]
    fn next_theme_frame_wait_and_theme_bounds_cover_resting_custom_themes() {
        use crate::{
            CompiledAnimation, CompiledDrawCommand, CompiledFrame, CompiledGeometry, CompiledTheme,
            CompiledTransform,
        };
        use std::collections::BTreeMap;
        use std::sync::Arc;
        use std::time::Duration;

        let make_frame = |color: [u8; 4], x: f32| CompiledFrame {
            commands: vec![CompiledDrawCommand {
                geometries: vec![CompiledGeometry::Rectangle {
                    center: [x, 64.0],
                    size: [20.0, 20.0],
                    roundness: 2.0,
                }],
                transform: CompiledTransform::default(),
                opacity: 1.0,
                fill: Some(color),
                stroke: None,
            }],
        };
        let frame_a = make_frame([255, 0, 0, 255], 64.0);
        let frame_b = make_frame([0, 255, 0, 255], 64.0);
        let build_theme = |frames: Vec<CompiledFrame>| {
            let animation = CompiledAnimation {
                still_frame: 0,
                frames,
            };
            Arc::new(CompiledTheme {
                id: "com.example.cadence".into(),
                name: "Cadence".into(),
                version: "1.0.0".into(),
                author: "Test".into(),
                license: "MIT".into(),
                profile: "cua-driver-development-v2".into(),
                source_hash: [1; 32],
                hotspot: [55, 30],
                actions: BTreeMap::from([
                    ("idle".into(), animation.clone()),
                    ("click".into(), animation),
                ]),
            })
        };

        let mut cursor = core(CursorOptions::DEFAULT);
        cursor.motion.idle_hide_ms = 15_000.0;

        // Floating built-in default uses 60 fps float, not theme frame wait.
        assert_eq!(cursor.next_theme_frame_wait(), None);

        // Single-frame custom theme has no theme frame wait.
        cursor.theme = Some(build_theme(vec![frame_a.clone()]));
        assert_eq!(cursor.next_theme_frame_wait(), None);

        // Multi-frame custom theme with identical frames also has no wait.
        cursor.theme = Some(build_theme(vec![frame_a.clone(); 30]));
        assert_eq!(cursor.next_theme_frame_wait(), None);

        // Low-frequency custom theme (15 frames A, 15 frames B at 30 fps) waits ~0.5 s.
        let mut slow_frames = vec![frame_a.clone(); 15];
        slow_frames.extend(vec![frame_b.clone(); 15]);
        cursor.theme = Some(build_theme(slow_frames));
        cursor.visual.elapsed_secs = 0.0;
        let wait = cursor
            .next_theme_frame_wait()
            .expect("distinct frames schedule wait");
        assert!(
            (wait.as_secs_f64() - 0.5).abs() < 1e-6,
            "expected ~0.5s wait, got {wait:?}"
        );

        // Never-hiding, reduced-motion, off-workspace, hidden, and clamped clocks return None.
        cursor.motion.idle_hide_ms = 0.0;
        assert_eq!(cursor.next_theme_frame_wait(), None);
        cursor.motion.idle_hide_ms = 15_000.0;
        cursor.visual.reduced_motion = crate::ReducedMotion::On;
        assert_eq!(cursor.next_theme_frame_wait(), None);
        cursor.visual.reduced_motion = crate::ReducedMotion::Auto;
        cursor.pinned_target_off_workspace = true;
        assert_eq!(cursor.next_theme_frame_wait(), None);
        cursor.pinned_target_off_workspace = false;
        cursor.visual.elapsed_secs = crate::theme::MAX_VISUAL_ELAPSED_SECS;
        assert_eq!(cursor.next_theme_frame_wait(), None);
        cursor.visual.elapsed_secs = 0.0;
        cursor.visible = false;
        assert_eq!(cursor.next_theme_frame_wait(), None);
        assert_eq!(cursor.theme_bounds(), None);

        // Off-canvas custom artwork expands theme_bounds beyond 128x128 canvas.
        cursor.visible = true;
        cursor.theme = Some(build_theme(vec![make_frame([0, 0, 255, 255], 400.0)]));
        let bounds = cursor.theme_bounds().expect("visible bounds");
        let (tip_x, _) = crate::pointer_for_anchor(cursor.pos.0, cursor.pos.1, cursor.heading);
        let expected_center_x = tip_x
            + (400.0 - 55.0) * f64::from(crate::theme::DISPLAY_SIZE / crate::theme::CANVAS_SIZE);
        assert!(
            bounds[0] < expected_center_x && bounds[0] + bounds[2] > expected_center_x,
            "bounds {bounds:?} must contain {expected_center_x}"
        );
        assert!(
            bounds[2] < 30.0 && bounds[3] < 30.0,
            "bounds {bounds:?} should stay tight around the 20x20 shape"
        );
        // 30 fps distinct animation waits ~1/30 s.
        cursor.theme = Some(build_theme(vec![frame_a, frame_b]));
        let fast = cursor.next_theme_frame_wait().unwrap();
        assert!(fast >= Duration::from_millis(33) && fast <= Duration::from_millis(34));
    }
}
