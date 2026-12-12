// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS agent-cursor overlay — transparent click-through NSWindow.
//!
//! ## Architecture
//!
//! The MCP/tokio server runs on a **background thread** (spawned in
//! `cua-driver/src/main.rs`).  AppKit MUST run on the **main thread**.
//! The two sides communicate through a global lock-free channel:
//!
//! - MCP tool calls → `send_command(OverlayCommand)` → `CMD_TX` (SyncSender)
//! - main thread → `run_on_main_thread()` → drains `CMD_RX` every frame
//!
//! The render loop uses a GCD background thread at ~60 fps.  Each tick it
//! renders the animation state into a `tiny_skia::Pixmap`, converts to a
//! `CGImage`, and dispatches `CALayer.setContents` back to the main queue.
//!
//! ## Coordinate system
//!
//! All coordinates are **screen points** with the **top-left origin**
//! (matching `OverlayCommand::MoveTo` and AX element coordinates).  The
//! Each display has a surface with its own backing scale. Global points are
//! translated to display-local tiles; AppKit frames use a bottom-left origin.
//!
//! ## Cross-platform note (2026-05 dedup audit)
//!
//! Animation state + render pipeline live in `cursor_overlay::render_state`
//! (`RenderStateCore`, `tick_motion`, `apply_command_base`,
//! `render_frame`).  macOS uses the hardcoded Swift reference constants
//! (peakSpeed=900, springK=400, overshoot=0.8) and the sentinel-snap
//! variants of MoveTo / ClickPulse — see the wrapper around
//! `apply_command_base` below.

use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use cursor_overlay::{
    CursorConfig, CursorKey, KeyedOverlayCommand, MotionConfig, MsgOutcome, OverlayCommand,
    OverlayMsg, RenderEntry, RenderStateCore, ScreenFrame, SurfaceGeometry, ZOrderEnforcer,
};

// ── Arrival-signal channels (one waiter slot per cursor key) ──────────────
//
// Each session's `animate_cursor_to` registers an arrival oneshot keyed by its
// own cursor key. A new animation only supersedes the SAME key's prior waiter,
// so concurrent sessions never cross-cancel each other's arrivals.

static ARRIVAL_TX: Mutex<Option<HashMap<CursorKey, tokio::sync::oneshot::Sender<()>>>> =
    Mutex::new(None);

fn arrival_register(key: CursorKey, tx: tokio::sync::oneshot::Sender<()>) {
    let mut guard = ARRIVAL_TX.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    // Cancel only the same key's previous waiter (superseded by new animation).
    if let Some(old_tx) = map.insert(key, tx) {
        let _ = old_tx.send(());
    }
}

fn arrival_fire(key: &CursorKey) {
    if let Ok(mut guard) = ARRIVAL_TX.lock() {
        if let Some(map) = guard.as_mut() {
            if let Some(tx) = map.remove(key) {
                let _ = tx.send(());
            }
        }
    }
}

/// Drop a removed session's waiter; the dropped sender releases its await.
fn arrival_cancel(key: &CursorKey) {
    if let Ok(mut guard) = ARRIVAL_TX.lock() {
        if let Some(map) = guard.as_mut() {
            map.remove(key);
        }
    }
}

// ── Global overlay state ──────────────────────────────────────────────────

static CMD_TX: OnceLock<std::sync::mpsc::SyncSender<OverlayMsg>> = OnceLock::new();
// Single-consumer slot; receiver is moved into run_on_main_thread().
static CMD_RX_CELL: Mutex<Option<std::sync::mpsc::Receiver<OverlayMsg>>> = Mutex::new(None);
static RENDER: Mutex<Option<RenderMap>> = Mutex::new(None);
static OVERLAY_WINDOW_IDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());
static DISPLAY_LAYOUT: Mutex<Option<super::display_layout::DisplayLayout>> = Mutex::new(None);
/// True while the render loop that fires arrival signals runs. Only
/// [`run_on_main_thread`] (through `run_appkit`) starts it: a host that
/// initializes the overlay but never hands it the main thread has no one to
/// fire an arrival, so [`animate_cursor_to`] must not wait for one.
static RENDER_LOOP_RUNNING: AtomicBool = AtomicBool::new(false);
/// The longest [`animate_cursor_to`] waits for an arrival. A glide across the
/// largest display at the reference peak speed (900 pt/s) plus the spring
/// settles well inside it; a stalled render loop must never wedge a tool.
const ARRIVAL_TIMEOUT: Duration = Duration::from_secs(8);

/// Environment variable a host sets to `1` to keep the agent cursor above every
/// application window instead of directly above its target window.
///
/// By default the overlay sits at the normal window level, ordered just above
/// the window being driven, so it never paints over an unrelated foreground
/// app. A host that drives windows *behind* the user's (background computer
/// use) then never shows the cursor, because the user's own windows cover the
/// target. With this set, the overlay lives at the status window level: always
/// visible, still click-through (`ignoresMouseEvents`), still excluded from the
/// driver's own per-window captures. Each display's window covers only the last
/// active cursor, so other sessions' cursors are not drawn while one is active.
/// Read once, at overlay start.
pub const OVERLAY_ABOVE_ALL_ENV: &str = "CUA_DRIVER_OVERLAY_ABOVE_ALL";

/// `NSStatusWindowLevel` (25): above normal and floating windows and the menu bar (24), below
/// pop-up menus (101).
const ABOVE_ALL_WINDOW_LEVEL: i64 = 25;

/// Whether the host asked for the above-all overlay (see [`OVERLAY_ABOVE_ALL_ENV`]).
pub(crate) fn overlay_above_all() -> bool {
    static ABOVE_ALL: OnceLock<bool> = OnceLock::new();
    *ABOVE_ALL
        .get_or_init(|| above_all_requested(std::env::var(OVERLAY_ABOVE_ALL_ENV).ok().as_deref()))
}

/// Only the exact value `1` turns it on, like the driver's other boolean host variables.
fn above_all_requested(value: Option<&str>) -> bool {
    value == Some("1")
}

/// Whether the overlay windows are ordered in, as `request << 2 | state`.
/// The render loop requests a show under a new request id; the main queue
/// settles that request once, confirming it when AppKit ordered the windows
/// in or rejecting it when the pin target left the stack, and the loop then
/// retries. A callback from an older request cannot settle a newer one, and
/// a repin never settles a show.
static OVERLAY_ORDER: AtomicU64 = AtomicU64::new(ORDERED_OUT);
const ORDERED_OUT: u64 = 0;
const SHOW_REQUESTED: u64 = 1;
const ORDERED_IN: u64 = 2;

fn order_state() -> u64 {
    OVERLAY_ORDER.load(Ordering::Acquire) & 3
}

fn settle_show(request: Option<u64>, ordered: bool) {
    let Some(request) = request else {
        return;
    };
    let settled = if ordered { ORDERED_IN } else { ORDERED_OUT };
    let _ = OVERLAY_ORDER.compare_exchange(
        (request << 2) | SHOW_REQUESTED,
        (request << 2) | settled,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
}

/// Set when another window was raised over the overlay's pin target, so the
/// render loop re-orders the overlay above it even though the target did not
/// change and no cursor is animating.
static REPIN_REQUESTED: AtomicBool = AtomicBool::new(false);

/// Re-order the overlay above its pinned window. Call after raising a window
/// for input: the raise puts it over the normal-level overlay, and a resting
/// cursor's parked render loop would otherwise leave it covered.
pub(crate) fn request_repin() {
    REPIN_REQUESTED.store(true, Ordering::Release);
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.try_send(OverlayMsg::Wake);
    }
}

/// Re-order the overlay when the active application actually changes.
///
/// A foreground input raises the target window over the normal-level overlay
/// and hands the front back to the previous app. Both are asynchronous
/// WindowServer changes, so one re-order issued by the caller can land before
/// they finish and leave the overlay behind the target (a hosted macOS run
/// hid the agent cursor for the rest of a clip). The overlay stays at the
/// normal window level on purpose: it is ordered directly above its target
/// window so it never paints over an unrelated foreground app, and it must
/// appear in `list_windows` (CGWindowList layer 0). So the order is repaired
/// on the event that changes it, not on a timer: every application
/// activation requests a repin, after the activation has completed.
///
/// An activation of this process never moves another window over the overlay.
fn repin_on_application_activation(activated_pid: i32, own_pid: i32) {
    if activated_pid != own_pid {
        request_repin();
    }
}

/// Observe `NSWorkspaceDidActivateApplicationNotification` for the process
/// lifetime. The block runs on a private background queue, so it needs no
/// running main run loop, and `request_repin` is thread-safe.
fn install_activation_repin_observer() {
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{
        NSWorkspace, NSWorkspaceApplicationKey, NSWorkspaceDidActivateApplicationNotification,
    };
    use objc2_foundation::{NSNotification, NSOperationQueue};
    use std::ptr::NonNull;

    let own_pid = std::process::id() as i32;
    let block = RcBlock::new(move |note: NonNull<NSNotification>| {
        // SAFETY: AppKit lends the notification for the duration of the block.
        let note = unsafe { note.as_ref() };
        let Some(info) = (unsafe { note.userInfo() }) else {
            return;
        };
        let app: *mut AnyObject =
            unsafe { msg_send![&*info, objectForKey: NSWorkspaceApplicationKey] };
        if app.is_null() {
            return;
        }
        let pid: i32 = unsafe { msg_send![app, processIdentifier] };
        repin_on_application_activation(pid, own_pid);
    });
    unsafe {
        let center = NSWorkspace::sharedWorkspace().notificationCenter();
        let queue = NSOperationQueue::new();
        queue.setMaxConcurrentOperationCount(1);
        let token = center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceDidActivateApplicationNotification),
            None,
            Some(&queue),
            &block,
        );
        // Process-lifetime observer: never torn down.
        std::mem::forget(token);
        std::mem::forget(queue);
    }
}

/// Serialises tests that read or clear the process-wide repin request.
#[cfg(test)]
pub(crate) static REPIN_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Read and clear the pending repin request.
#[cfg(test)]
pub(crate) fn take_repin_request() -> bool {
    REPIN_REQUESTED.swap(false, Ordering::AcqRel)
}

/// Whether the render loop re-orders the overlay above `pinned` this frame.
fn should_repin(
    pinned: Option<u64>,
    pin_changed: bool,
    requested: bool,
    repin_frames: u32,
) -> bool {
    pinned.is_some() && (pin_changed || requested || repin_frames >= 60)
}

pub(crate) fn is_overlay_window(window_id: u32) -> bool {
    window_id != 0 && OVERLAY_WINDOW_IDS.lock().unwrap().contains(&window_id)
}

/// Main-display overlay, for the main-display capture exclusion filter.
pub(crate) fn overlay_window_id() -> Option<u32> {
    OVERLAY_WINDOW_IDS.lock().unwrap().first().copied()
}

/// Whether the last composed frame could hold visible pixels, and when that
/// was last true. The layer update reaches WindowServer asynchronously, so a
/// frame that just cleared is still treated as visible for a short grace.
static OVERLAY_FRAME_PAINTS: AtomicBool = AtomicBool::new(false);
static OVERLAY_LAST_PAINT: Mutex<Option<Instant>> = Mutex::new(None);
const OVERLAY_CLEAR_GRACE: Duration = Duration::from_millis(250);
/// Cursor art and click effects fit within this many points of the anchor.
const CURSOR_TILE_MARGIN: f64 = 64.0;
/// The session badge's glow reaches this far past its pill.
const BADGE_GLOW_PAD: f64 = cursor_overlay::session_badge_extents().above as f64;

fn note_overlay_frame(paints: bool) {
    OVERLAY_FRAME_PAINTS.store(paints, Ordering::Release);
    if paints {
        if let Ok(mut last) = OVERLAY_LAST_PAINT.lock() {
            *last = Some(Instant::now());
        }
    }
}

/// Whether overlay pixels may be on screen right now: a cursor, its session
/// pill, a fade, or a focus rect. Desktop captures only need to exclude the
/// overlay window when this is true.
pub(crate) fn overlay_may_show_pixels() -> bool {
    if OVERLAY_FRAME_PAINTS.load(Ordering::Acquire) {
        return true;
    }
    OVERLAY_LAST_PAINT
        .lock()
        .ok()
        .and_then(|last| *last)
        .is_some_and(|last| last.elapsed() < OVERLAY_CLEAR_GRACE)
}

/// Negative coordinates are ordinary display positions, never hidden sentinels.
fn contains(f: ScreenFrame, (x, y): (f64, f64)) -> bool {
    x >= f.x && x < f.x + f.width && y >= f.y && y < f.y + f.height
}

#[cfg(test)]
fn paint_main_screen(pm: &mut tiny_skia::Pixmap, map: &RenderMap, origin: (f64, f64), scale: f32) {
    paint_surface(
        pm,
        map.cursors.values(),
        origin,
        scale,
        main_geometry(map).frame,
    );
}

/// Prefer the last command's cursor, then the last painted cursor, then
/// the most recently inserted drawable session.
fn focus_cursor(map: &RenderMap) -> Option<&CursorKey> {
    let drawable = |key: &&CursorKey| {
        map.cursors
            .get(*key)
            .is_some_and(cursor_is_externally_visible)
    };
    map.last_active
        .as_ref()
        .filter(drawable)
        .or_else(|| map.platform.drawn.as_ref().filter(drawable))
        .or_else(|| {
            map.cursors
                .iter()
                .rev()
                .find(|(_, rs)| cursor_is_externally_visible(rs))
                .map(|(key, _)| key)
        })
}

fn finite_position(pos: (f64, f64)) -> bool {
    pos.0.is_finite() && pos.1.is_finite()
}

fn cursor_may_paint(state: &RenderState) -> bool {
    state.core.cfg.enabled
        && state.core.visible
        && state.core.placed
        && state.core.idle_alpha > 0.0
        && finite_position(state.core.pos)
}

/// Paint cursor art into a display tile at a global top-left origin.
/// Only the display containing the anchor paints the session badge.
fn paint_surface<'a>(
    pm: &mut tiny_skia::Pixmap,
    cursors: impl Iterator<Item = &'a RenderState>,
    origin: (f64, f64),
    backing_scale: f32,
    frame: ScreenFrame,
) {
    for rs in cursors {
        if !finite_position(rs.core.pos) {
            continue;
        }
        cursor_overlay::render_state::paint_cursor_with_badge(
            pm,
            &rs.core,
            origin.0,
            origin.1,
            None,
            backing_scale,
            contains(frame, rs.core.pos),
        );
    }
}

/// The global region `[left, top, right, bottom]`, in whole points, that
/// this frame paints: each drawn cursor's tile grown by its motion effects
/// and focus rect, clamped to the screen. A custom theme may paint past the
/// tile, so a drawn cursor with one takes the whole screen. `None` when
/// nothing paints.
#[cfg(test)]
fn paint_bounds(map: &RenderMap) -> Option<[f64; 4]> {
    cursor_paint_bounds(map.cursors.values(), main_geometry(map), false)
}

#[cfg(test)]
fn main_geometry(map: &RenderMap) -> SurfaceGeometry {
    SurfaceGeometry::new(
        ScreenFrame::new(0.0, 0.0, map.platform.win_w, map.platform.win_h),
        map.platform.backing_scale,
    )
}

fn cursor_paint_bounds<'a>(
    cursors: impl Iterator<Item = &'a RenderState>,
    geometry: SurfaceGeometry,
    above_all: bool,
) -> Option<[f64; 4]> {
    let mut bounds: Option<[f64; 4]> = None;
    let mut add = |[x0, y0, x1, y1]: [f64; 4]| {
        if ![x0, y0, x1, y1].iter().all(|v| v.is_finite()) {
            return;
        }
        bounds = Some(match bounds {
            None => [x0, y0, x1, y1],
            Some([a, b, c, d]) => [a.min(x0), b.min(y0), c.max(x1), d.max(y1)],
        });
    };
    let f = geometry.frame;
    let (ox, oy, w, h) = (f.x, f.y, f.width, f.height);
    let scale = geometry.scale.max(1.0);
    for rs in cursors {
        let core = &rs.core;
        if !finite_position(core.pos) || !core.is_revealed() || core.pinned_target_off_workspace {
            continue;
        }
        if !above_all
            && core
                .theme
                .as_ref()
                .is_some_and(|theme| theme.id != cursor_overlay::DEFAULT_THEME_ID)
        {
            add([ox, oy, ox + w, oy + h]);
        }
        add([
            core.pos.0 - CURSOR_TILE_MARGIN,
            core.pos.1 - CURSOR_TILE_MARGIN,
            core.pos.0 + CURSOR_TILE_MARGIN,
            core.pos.1 + CURSOR_TILE_MARGIN,
        ]);
        // The badge is clamped into the screen, so near an edge it shifts
        // away from the cursor.
        if contains(f, core.pos) {
            if let Some(layout) = cursor_overlay::session_badge_layout(core.session_badge_input(
                (
                    ((core.pos.0 - ox) * scale) as f32,
                    ((core.pos.1 - oy) * scale) as f32,
                ),
                scale as f32,
                Some(((w * scale) as f32, (h * scale) as f32)),
            )) {
                let rect = layout.rect;
                add([
                    ox + f64::from(rect.left()) / scale - BADGE_GLOW_PAD,
                    oy + f64::from(rect.top()) / scale - BADGE_GLOW_PAD,
                    ox + f64::from(rect.right()) / scale + BADGE_GLOW_PAD,
                    oy + f64::from(rect.bottom()) / scale + BADGE_GLOW_PAD,
                ]);
            }
        }
        if let Some([x, y, w, h]) = core.effect_bounds().filter(|_| !above_all) {
            add([x, y, x + w, y + h]);
        }
    }
    let [x0, y0, x1, y1] = bounds?;
    let left = x0.floor().clamp(ox, ox + w);
    let top = y0.floor().clamp(oy, oy + h);
    let right = x1.ceil().clamp(ox, ox + w);
    let bottom = y1.ceil().clamp(oy, oy + h);
    (right > left && bottom > top).then_some([left, top, right, bottom])
}

/// Whether any composed tile holds a visible pixel. The overlay windows stay
/// ordered out while none does.
fn tiles_have_pixels<'a>(tiles: impl IntoIterator<Item = &'a Option<PaintTile>>) -> bool {
    tiles.into_iter().flatten().any(PaintTile::has_pixels)
}

/// One frame's pixels and where they sit on their display.
struct PaintTile {
    /// `[left, top, width, height]` in display-local points.
    frame: [f64; 4],
    scale: f64,
    pixmap: tiny_skia::Pixmap,
}

impl PaintTile {
    fn has_pixels(&self) -> bool {
        self.pixmap.pixels().iter().any(|pixel| pixel.alpha() > 0)
    }
}

/// Paint only the region this frame covers.
#[cfg(test)]
fn paint_tile(map: &RenderMap) -> Option<PaintTile> {
    paint_tile_for(map, main_geometry(map))
}

fn paint_tile_for(map: &RenderMap, geometry: SurfaceGeometry) -> Option<PaintTile> {
    cursor_tile(map.cursors.values(), geometry, false)
}

fn above_all_tile(map: &RenderMap, geometry: SurfaceGeometry) -> Option<PaintTile> {
    let cursor = map.cursors.get(focus_cursor(map)?)?;
    cursor_tile(std::iter::once(cursor), geometry, true).filter(|tile| tile.has_pixels())
}

/// The composed tile of `cursors` on one display.
fn cursor_tile<'a>(
    cursors: impl Iterator<Item = &'a RenderState> + Clone,
    geometry: SurfaceGeometry,
    above_all: bool,
) -> Option<PaintTile> {
    let [left, top, right, bottom] = cursor_paint_bounds(cursors.clone(), geometry, above_all)?;
    let scale = geometry.scale.max(1.0);
    let mut pixmap = tiny_skia::Pixmap::new(
        ((right - left) * scale).ceil() as u32,
        ((bottom - top) * scale).ceil() as u32,
    )?;
    paint_surface(
        &mut pixmap,
        cursors,
        (left, top),
        scale as f32,
        geometry.frame,
    );
    Some(PaintTile {
        frame: [
            left - geometry.frame.x,
            top - geometry.frame.y,
            right - left,
            bottom - top,
        ],
        scale,
        pixmap,
    })
}

/// Screen-global geometry kept beside the shared keyed render map
/// ([`cursor_overlay::RenderMap`], which owns the per-session lifecycle:
/// lazy creation, stable z-order, tombstones, revival, and the default guard).
/// Written in `run_appkit`, then refitted by the render loop whenever the
/// display geometry is supplied separately to each surface. These dimensions
/// are retained for the full-frame reference renderer in tests.
#[cfg_attr(not(test), allow(dead_code))]
struct MacScreen {
    win_w: f64,
    win_h: f64,
    /// `NSScreen.backingScaleFactor` of the screen the overlay window sits on.
    /// 1.0 on a non-retina display, 2.0 on a typical retina Mac. Drives the
    /// physical-pixel pixmap sizing + `paint_cursor` `backing_scale` so the
    /// rendered cursor is crisp at native resolution instead of being
    /// bilinear-upsampled by Core Animation from a logical-pixel buffer.
    backing_scale: f64,
    /// Session with visible pixels in the last above-all frame.
    drawn: Option<CursorKey>,
}

type RenderMap = cursor_overlay::RenderMap<RenderState, MacScreen>;

/// Drain one message into the shared map, releasing a removed session's
/// arrival waiter. Returns the commanded key for z-order pinning.
/// The cursor whose target the overlay is pinned to: the last one a command
/// touched, or, once that session ends, the latest surviving cursor that is
/// visible on one of `displays`.
fn pin_owner(
    map: &RenderMap,
    owner: Option<CursorKey>,
    touched: Option<&CursorKey>,
    displays: &[SurfaceGeometry],
) -> Option<CursorKey> {
    let owner = touched
        .filter(|k| map.cursors.contains_key(*k))
        .cloned()
        .or(owner);
    if owner.as_ref().is_some_and(|k| map.cursors.contains_key(k)) {
        return owner;
    }
    map.cursors
        .iter()
        .rev()
        .find(|(_, rs)| cursor_paints_on_a_display(rs, displays.iter().copied()))
        .map(|(k, _)| k.clone())
}

fn win_ptrs(surfaces: &[DisplaySurface]) -> Vec<usize> {
    surfaces.iter().map(|s| s.win_ptr).collect()
}

/// Whether this cursor alone puts pixels on one of these displays, composed
/// exactly as the overlay composes it, so showing the overlay for it is
/// visible.
fn cursor_paints_on_a_display(
    state: &RenderState,
    mut displays: impl Iterator<Item = SurfaceGeometry>,
) -> bool {
    cursor_is_externally_visible(state)
        && displays.any(|geometry| {
            tiles_have_pixels(&[cursor_tile(std::iter::once(state), geometry, false)])
        })
}

/// The first painting cursor the overlay can be shown for: one pinned to a
/// live target, or a standalone one.
fn showable_pin(
    candidates: impl IntoIterator<Item = (CursorKey, Option<u64>)>,
    live: impl Fn(u64) -> bool,
) -> Option<(CursorKey, Option<u64>)> {
    candidates
        .into_iter()
        .find(|(_, pin)| pin.is_none_or(&live))
}

fn apply_msg(map: &mut RenderMap, msg: OverlayMsg) -> Option<CursorKey> {
    apply_overlay_msg(map, msg, overlay_above_all())
}

fn apply_overlay_msg(map: &mut RenderMap, msg: OverlayMsg, above_all: bool) -> Option<CursorKey> {
    // get_session refreshes a label even for a previously placed cursor.
    // Keep the shared map's normal command ordering outside this mode.
    let label_only = above_all
        && matches!(
            &msg,
            OverlayMsg::Cmd(KeyedOverlayCommand {
                cmd: OverlayCommand::SetSessionLabel(_),
                ..
            })
        );
    let previous = label_only.then(|| map.last_active.take());
    let outcome = map.apply_msg(msg);
    if let Some(previous) = previous {
        map.last_active = previous;
    }
    if let MsgOutcome::Removed { key, .. } = &outcome {
        arrival_cancel(key);
    }
    outcome.applied_key().cloned()
}

/// Initialise global overlay state (call once, before run_on_main_thread).
pub fn init(cfg: CursorConfig) {
    static INITIALIZED: OnceLock<()> = OnceLock::new();
    INITIALIZED.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(4096);
        CMD_TX
            .set(tx)
            .expect("cursor overlay sender is initialized exactly once");
        *CMD_RX_CELL.lock().unwrap() = Some(rx);
        *ARRIVAL_TX.lock().unwrap() = Some(HashMap::new());
        *RENDER.lock().unwrap() = Some(RenderMap::new(
            cfg,
            MacScreen {
                drawn: None,
                win_w: 0.0,
                win_h: 0.0,
                backing_scale: 1.0,
            },
        ));
    });
    cua_driver_core::cursor_events::install_cursor_event_sink(std::sync::Arc::new(
        |event: cua_driver_core::cursor_events::CursorEvent| {
            use cua_driver_core::cursor_events::{CursorEvent, CursorEventPhase};
            let (session, cmd) = match event {
                CursorEvent::SetSessionLabel { session, label } => {
                    (session, OverlayCommand::SetSessionLabel(label))
                }
                CursorEvent::Action {
                    session,
                    phase: CursorEventPhase::Begin,
                    semantics,
                } => (
                    session,
                    OverlayCommand::BeginAction {
                        action: semantics.action,
                        delivery: semantics.delivery,
                        target: semantics.target,
                    },
                ),
                CursorEvent::Action {
                    session,
                    phase: CursorEventPhase::End,
                    semantics,
                } => (session, OverlayCommand::EndAction(semantics.action)),
                CursorEvent::SelectTheme { session, selection } => (
                    session,
                    OverlayCommand::SetTheme {
                        theme_id: selection.theme_id,
                        reduced_motion: selection.reduced_motion,
                    },
                ),
                CursorEvent::KeyCombo { session, keys } => {
                    (session, OverlayCommand::ShowKeyCombo(keys))
                }
                CursorEvent::SelectMotion { session, motion } => {
                    (session, OverlayCommand::ApplyMotion(motion))
                }
                CursorEvent::SetSessionLabelVisible { session, visible } => {
                    (session, OverlayCommand::SetSessionLabelVisible(visible))
                }
            };
            send_command(session, cmd);
        },
    ));
}

/// Whether commands for `key` reach the renderer: not the empty no-cursor
/// key (direct platform calls that bypass lifecycle dispatch), and not a
/// human-origin session, whose client draws the human's own cursor (see
/// `cua_driver_core::agent_cursor`).
pub(crate) fn draws_cursor(key: &str) -> bool {
    !key.is_empty() && !cua_driver_core::agent_cursor::overlay_suppressed(key)
}

/// Send a keyed command from any thread (MCP tool, etc.).  Non-blocking; drops
/// if the channel is full (old commands are less important than new ones).
pub fn send_command(key: CursorKey, cmd: OverlayCommand) {
    if !draws_cursor(&key) {
        return;
    }
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.try_send(OverlayMsg::Cmd(KeyedOverlayCommand { key, cmd }));
    }
}

/// Convenience for callsites not yet threaded with a session key: drives the
/// seeded `"default"` cursor (the anonymous / one-shot identity).
pub fn send_command_default(cmd: OverlayCommand) {
    send_command("default".to_owned(), cmd);
}

/// Truthful render acknowledgement for lifecycle inspection. This never falls
/// back to the seeded default cursor: an absent, off-screen, disabled, or
/// idle-faded session cursor is not reported as visible.
pub fn is_visible_for_session(key: &str) -> bool {
    RENDER
        .lock()
        .ok()
        .and_then(|guard| {
            guard.as_ref().and_then(|map| {
                // Above-all mode draws only the active cursor (`focus_cursor`).
                if overlay_above_all() {
                    return Some(map.platform.drawn.as_deref() == Some(key));
                }
                map.cursors.get(key).map(cursor_is_externally_visible)
            })
        })
        .unwrap_or(false)
}

/// Remove a session's owned cursor from the render collection (fired from the
/// `session_end` hook). The `"default"` key is guarded against removal on the
/// render side, so this is a no-op for it; removing an absent key (anonymous
/// session that never created a cursor) is a harmless no-op.
pub fn remove_cursor(key: CursorKey) {
    if key.is_empty() {
        return;
    }
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.try_send(OverlayMsg::Remove(key));
    }
}

/// Clear the render-side tombstone after a successful explicit session
/// revival. Cursor recreation remains lazy until the next render command.
pub fn revive_cursor(key: CursorKey) {
    if key.is_empty() {
        return;
    }
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.try_send(OverlayMsg::Revive(key));
    }
}

/// Return a snapshot of a cursor's current motion config (for use by
/// set_agent_cursor_motion to apply partial overrides without losing other
/// knobs). Reads the motion of the cursor `key`, falling back to the
/// `"default"` cursor's motion when that key has no own entry yet (e.g. a
/// session whose first motion call precedes any move/enable).
pub fn current_motion(key: &str) -> MotionConfig {
    let guard = RENDER.lock().unwrap();
    let Some(map) = guard.as_ref() else {
        return MotionConfig::default();
    };
    map.cursor_or_default(key)
        .map(|rs| rs.core.motion.clone())
        .unwrap_or_default()
}

/// Whether the cursor `key` (or the `"default"` cursor) may show its
/// session label text.
pub fn current_show_session_label(key: &str) -> bool {
    let guard = RENDER.lock().unwrap();
    guard.as_ref().is_none_or(|map| map.show_session_label(key))
}

/// Return the render-owned theme and semantic playback state for one cursor.
pub fn current_theme_state(
    key: &str,
) -> Option<(
    String,
    String,
    String,
    Option<String>,
    cursor_overlay::CursorVisualState,
)> {
    let guard = RENDER.lock().unwrap();
    let map = guard.as_ref()?;
    let state = map.cursor_or_default(key)?;
    let (id, version, profile, fallback) = state.core.active_theme_metadata();
    Some((id, version, profile, fallback, state.core.visual.clone()))
}

/// Seed a brand-new (sentinel-positioned) cursor at an on-screen start point
/// offset up-left of `(target_x, target_y)` so the immediately-following
/// `MoveTo` glides INTO the target instead of silently snapping. Without this,
/// a cursor's very first action (common on a pure-AX run — launch app, AX-press
/// a button) produces no visible motion: `animate_cursor_to` early-returned at
/// the sentinel and only `ClickPulse` snapped a static arrow, which is easy to
/// miss. See the AX-no-glide report.
///
/// No-op when the cursor is already placed or absent. Seed inside the
/// target display, including displays at negative global coordinates.
/// Returns true if a seed was applied (i.e. the cursor was at the sentinel and
/// is now primed to glide).
fn seed_start_if_unplaced(key: &CursorKey, target_x: f64, target_y: f64) -> bool {
    let mut guard = RENDER.lock().unwrap();
    let Some(map) = guard.as_mut() else {
        return false;
    };
    // `win_w/h` are 0 until the AppKit window is up; the shared seed then only
    // keeps the start point off negative coordinates.
    let frame = DISPLAY_LAYOUT
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|layout| layout.display_at(target_x, target_y))
        .map(|d| ScreenFrame::new(d.x, d.y, d.width, d.height));
    map.seed_start_if_unplaced(key, target_x, target_y, frame)
}

/// Animate the overlay cursor to `(x, y)` and suspend until the Dubins path
/// completes and the spring overshoot begins.
///
/// Mirrors Swift's `AgentCursor.shared.animateAndWait(to:)`.
/// Returns immediately (no animation) only when the overlay is disabled for
/// this cursor. A brand-new cursor still at the off-screen sentinel is first
/// seeded on-screen via [`seed_start_if_unplaced`] so its FIRST action glides
/// in (it previously snapped silently via `ClickPulse`, invisible on a pure-AX
/// run).
pub async fn animate_cursor_to(key: CursorKey, x: f64, y: f64) {
    animate_cursor_to_target(key, x, y, None).await;
}

/// [`animate_cursor_to`] with the targeted element's screen rect
/// `[x, y, width, height]` (same space as `x`/`y`), so motion styles can use
/// Fitts timing and highlight the target. `None` when the action has no
/// element (pixel coordinates).
pub async fn animate_cursor_to_target(key: CursorKey, x: f64, y: f64, target: Option<[f64; 4]>) {
    // Empty key is the explicit no-cursor sentinel → nothing to animate.
    if key.is_empty() {
        return;
    }
    // Seed a sentinel cursor on-screen so the MoveTo below glides instead of
    // being short-circuited. After this the cursor is placed, so the
    // should-animate check passes on the first action just like later ones.
    seed_start_if_unplaced(&key, x, y);

    // An absent cursor (seed found nothing to prime) is skipped.
    let should_animate = {
        let guard = RENDER.lock().unwrap();
        guard
            .as_ref()
            .and_then(|m| m.cursors.get(&key))
            .is_some_and(|rs| rs.core.animates())
    };
    if !should_animate {
        return;
    }

    // Create a one-shot channel; store the sender (keyed) so the render thread
    // can fire it when this cursor's path finishes.
    let (tx, rx) = tokio::sync::oneshot::channel::<()>();
    arrival_register(key.clone(), tx);

    // Send the MoveTo command (click offset applied inside apply_command).
    send_command(
        key,
        OverlayCommand::MoveTo {
            x,
            y,
            // Arrive pointing upper-left (45°), matching the macOS system-cursor
            // convention and Swift reference (`endAngleDegrees: 45`).
            end_heading_radians: std::f64::consts::FRAC_PI_4,
            target,
        },
    );

    // Await arrival signal (fired from render thread when Dubins path ends).
    // Without a render loop nothing ever fires it (a daemon whose main
    // thread never entered `run_on_main_thread`): the command stays queued
    // for a loop that starts later, and the action proceeds now. Bounded
    // either way.
    await_arrival(rx, RENDER_LOOP_RUNNING.load(Ordering::Acquire)).await;
}

/// Waits for the cursor's arrival signal for as long as the current step's
/// pacing allows. A step of a batch waits only briefly for the glide (it plays
/// on), so a chain of actions is not held up by one cursor move per step.
pub(crate) async fn await_arrival(
    rx: tokio::sync::oneshot::Receiver<()>,
    render_loop_running: bool,
) -> bool {
    let limit = cua_driver_core::step_pacing::glide_wait_limit(ARRIVAL_TIMEOUT);
    if limit < ARRIVAL_TIMEOUT {
        wait_for_arrival_briefly(rx, render_loop_running, limit).await
    } else {
        wait_for_arrival(rx, render_loop_running, ARRIVAL_TIMEOUT).await
    }
}

/// [`wait_for_arrival`] for a deliberately short wait: the cursor is still
/// gliding when the limit passes, which is expected and not logged.
async fn wait_for_arrival_briefly(
    rx: tokio::sync::oneshot::Receiver<()>,
    render_loop_running: bool,
    limit: Duration,
) -> bool {
    render_loop_running && tokio::time::timeout(limit, rx).await.is_ok()
}

/// Waits for `rx` only while a render loop runs, and never longer than
/// `limit`. Returns whether the arrival came.
async fn wait_for_arrival(
    rx: tokio::sync::oneshot::Receiver<()>,
    render_loop_running: bool,
    limit: Duration,
) -> bool {
    if !render_loop_running {
        return false;
    }
    match tokio::time::timeout(limit, rx).await {
        Ok(_) => true,
        Err(_) => {
            tracing::warn!("cursor overlay: no arrival within {limit:?}; continuing without it");
            false
        }
    }
}

/// Whether the overlay's render loop runs in this process (it fires the
/// arrivals [`animate_cursor_to`] waits for).
pub fn render_loop_running() -> bool {
    RENDER_LOOP_RUNNING.load(Ordering::Acquire)
}

/// Block the calling thread (must be the OS main thread) running the AppKit
/// event loop and the overlay window.  Never returns normally.
///
/// Call this from `main()` after spawning the tokio background thread.
pub fn run_on_main_thread() {
    // Take the receiver.
    let rx = match CMD_RX_CELL.lock().unwrap().take() {
        Some(r) => r,
        None => {
            // init() was never called — no overlay, just spin.
            loop {
                std::thread::park();
            }
        }
    };

    let cfg = {
        let guard = RENDER.lock().unwrap();
        match guard.as_ref() {
            Some(m) => m.template.clone(),
            None => return,
        }
    };

    if !cfg.enabled {
        loop {
            std::thread::park();
        }
    }

    // AppKit's `+[NSApplication sharedApplication]` registers the process with
    // the Window Server and ABORTS the whole process (SIGABRT in
    // `_RegisterApplication`) when there's no graphic-session access — e.g.
    // `mcp` run as a stdio child from SSH, a LaunchDaemon, or headless CI.
    // Detect that without touching AppKit and run headless: the MCP server
    // keeps serving on its background thread while this thread just parks,
    // exactly as it does when the overlay is disabled. See issue #1724.
    if !crate::session::has_graphic_access() {
        tracing::warn!(
            "no Window Server / graphic-session access — skipping cursor \
             overlay and running headless (issue #1724)"
        );
        loop {
            std::thread::park();
        }
    }

    // ------------------------------------------------------------------
    // AppKit setup (all on the main thread).
    // ------------------------------------------------------------------
    unsafe { run_appkit(cfg, rx) };
}

// ── Animation / render state ──────────────────────────────────────────────
//
// The platform-agnostic fields + tick + apply_command + render pipeline live
// in `cursor_overlay::render_state` (2026-05 dedup audit). What stays here
// is the macOS-specific NSScreen window dimensions.

struct RenderState {
    core: RenderStateCore,
}

impl RenderEntry for RenderState {
    fn from_config(cfg: CursorConfig) -> Self {
        RenderState {
            core: RenderStateCore::new(cfg),
        }
    }

    fn core(&self) -> &RenderStateCore {
        &self.core
    }

    fn core_mut(&mut self) -> &mut RenderStateCore {
        &mut self.core
    }

    /// Advance the animation by `dt` with the shared trajectory player (see
    /// [`RenderStateCore::tick_motion`]). Returns true if an arrival signal
    /// should be fired (the cursor just reached its target).
    fn tick(&mut self, dt: f64) -> bool {
        self.core.tick_motion(dt)
    }

    fn apply_command(&mut self, cmd: OverlayCommand) -> bool {
        // macOS uses the sentinel-snap variants of MoveTo / ClickPulse:
        //   - MoveTo only snaps `self.pos` if the cursor is still at the
        //     off-screen sentinel `(-200, -200)` (otherwise the path starts
        //     from the current position so the animation is continuous).
        //   - ClickPulse only updates `self.pos` if the cursor is still at
        //     the sentinel (otherwise the animation already landed it there).
        match cmd {
            OverlayCommand::PinAbove(wid) => {
                // The overlay window joins every Space, so a target on another
                // Space would otherwise animate over the user's current one at
                // that window's coordinates. Unknown membership keeps painting.
                self.core.pinned_target_off_workspace = u32::try_from(wid)
                    .ok()
                    .and_then(crate::windows::window_on_current_space_by_id)
                    == Some(false);
                self.core.apply_command_base(cmd, true, true)
            }
            other => self.core.apply_command_base(other, true, true),
        }
    }

    /// The shared predicate (glide, spring, pulse, badge, resting motion,
    /// idle fade) plus one macOS term: the opaque idle-hide countdown. The macOS loop parks on a blocking `recv` with no
    /// deadline, so a reduced-motion cursor must keep frame ticks through the
    /// countdown for its idle fade to start on time.
    fn needs_frame_tick(&self) -> bool {
        self.core.needs_frame_tick()
            || (self.core.motion.idle_hide_ms > 0.0 && self.core.is_revealed())
    }
}

// ── AppKit / CGImage plumbing ─────────────────────────────────────────────

#[derive(Clone, Copy)]
struct DisplaySurface {
    geometry: SurfaceGeometry,
    win_ptr: usize,
    layer_ptr: usize,
    window_id: u32,
    /// The display's AppKit frame `[x, y, width, height]` (bottom-left origin), where the window
    /// starts. Above-all mode shrinks the window to the cursor's painted tile inside it.
    display_frame: [f64; 4],
    /// Above-all mode: the tile frame the window was last fitted to (`Some(None)`: ordered out);
    /// `None` until the first fit.
    fitted: Option<Option<[f64; 4]>>,
}

/// AppKit window creation and disposal are confined to its main queue.
unsafe fn create_surface(
    d: super::display_layout::DisplayGeometry,
    primary_height: f64,
) -> Option<DisplaySurface> {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    let screen_frame = d.appkit_frame(primary_height);
    // ---- NSWindow: single alloc + initWithContentRect:... ----
    let win: *mut AnyObject = {
        let allocated: *mut AnyObject = msg_send![class!(NSWindow), alloc];
        // NSWindowStyleMaskBorderless = 0
        // NSBackingStoreBuffered = 2
        let w: *mut AnyObject = msg_send![allocated,
            initWithContentRect: screen_frame
            styleMask: 0u64
            backing: 2u64
            defer: false
        ];
        w
    };
    if win.is_null() {
        return None;
    }

    let _: () = msg_send![win, setOpaque: false];
    let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
    let _: () = msg_send![win, setBackgroundColor: clear];
    let _: () = msg_send![win, setHasShadow: false];
    let _: () = msg_send![win, setIgnoresMouseEvents: true];
    // NSWindowSharingReadOnly = 1. AppKit documents this as the default, but
    // set it explicitly for the transparent agent overlay so ScreenCaptureKit
    // includes browser-session cursors in Cua Driver recordings. Tahoe can
    // otherwise show the overlay live while omitting it from an in-process
    // display recording.
    let _: () = msg_send![win, setSharingType: 1u64];
    // By default the overlay lives at NSNormalWindowLevel (0) so
    // it appears in CGWindowList layer=0 results (which agents inspect via
    // list_windows).  Z-ordering above the target is managed dynamically via
    // orderWindow:relativeTo: (see dispatch_pin_above / render_loop repin).
    let level = if overlay_above_all() {
        ABOVE_ALL_WINDOW_LEVEL
    } else {
        0i64
    };
    let _: () = msg_send![win, setLevel: level];
    // Join every Space without participating in keyboard window cycling.
    let _: () = msg_send![win, setCollectionBehavior: (1u64 | (1<<8) | (1<<4) | (1<<6))];
    let _: () = msg_send![win, setReleasedWhenClosed: false];
    let _: () = msg_send![win, setHidesOnDeactivate: false];

    // ---- Layer-backed content view ----
    let content_view: *mut AnyObject = msg_send![win, contentView];
    let _: () = msg_send![content_view, setWantsLayer: true];
    let layer: *mut AnyObject = msg_send![content_view, layer];

    let tile_layer: *mut AnyObject = msg_send![class!(CALayer), new];
    let _: () = msg_send![layer, addSublayer: tile_layer];

    let number: isize = msg_send![win, windowNumber];
    let _: () = msg_send![tile_layer, release]; // owned by the root layer
    Some(DisplaySurface {
        geometry: d.surface_geometry(),
        win_ptr: win as usize,
        layer_ptr: tile_layer as usize,
        window_id: u32::try_from(number).ok()?,
        display_frame: [
            screen_frame.origin.x,
            screen_frame.origin.y,
            screen_frame.size.width,
            screen_frame.size.height,
        ],
        fitted: None,
    })
}

fn on_appkit<T: Send, F: FnOnce() -> T + Send>(work: F) -> T {
    use std::ffi::c_void;
    #[link(name = "System", kind = "framework")]
    extern "C" {
        static _dispatch_main_q: u8;
        fn dispatch_sync_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }
    unsafe extern "C" fn invoke<F: FnOnce() -> T, T>(ctx: *mut c_void) {
        let (work, result) = &mut *(ctx as *mut (Option<F>, Option<T>));
        *result = Some(work.take().unwrap()());
    }
    let mut context = (Some(work), None);
    unsafe {
        dispatch_sync_f(
            &raw const _dispatch_main_q as *const c_void,
            &mut context as *mut _ as *mut c_void,
            invoke::<F, T>,
        );
    }
    context.1.unwrap()
}

unsafe fn dispose_surface(surface: DisplaySurface) {
    use objc2::msg_send;
    let win = surface.win_ptr as *mut objc2::runtime::AnyObject;
    let _: () = msg_send![win, orderOut: std::ptr::null::<objc2::runtime::AnyObject>()];
    let _: () = msg_send![win, close];
    let _: () = msg_send![win, release];
}

unsafe fn rebuild_surfaces(
    layout: &super::display_layout::DisplayLayout,
    old: Vec<DisplaySurface>,
) -> Vec<DisplaySurface> {
    // Build the replacement before touching the live set. A transient display
    // reconfiguration or allocation failure must not remove working overlays.
    let mut surfaces = Vec::new();
    for d in &layout.displays {
        let Some(surface) = create_surface(*d, layout.primary_height().unwrap_or(0.0)) else {
            for surface in surfaces {
                dispose_surface(surface);
            }
            return old;
        };
        surfaces.push(surface);
    }
    // Main queue is FIFO: pending old-layer presentations finish before disposal.
    for surface in old {
        dispose_surface(surface);
    }
    *OVERLAY_WINDOW_IDS.lock().unwrap() = surfaces.iter().map(|s| s.window_id).collect();
    *DISPLAY_LAYOUT.lock().unwrap() = Some(layout.clone());
    surfaces
}

unsafe fn run_appkit(_cfg: CursorConfig, rx: std::sync::mpsc::Receiver<OverlayMsg>) {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    // ---- NSApplication ----
    // Verify main thread (MainThreadMarker is a zero-size compile-time token).
    let _mtm = objc2_foundation::MainThreadMarker::new()
        .expect("run_appkit must be called from the main thread");

    // AppKit uses Text Input Sources on this thread from here on.
    crate::input::input_source::main_thread_runs_event_loop();
    let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
    // NSApplicationActivationPolicyProhibited = 2 (no Dock icon, no menu bar, never active)
    // setActivationPolicy: returns BOOL (success), not void.
    let _: bool = msg_send![app, setActivationPolicy: 2i64];
    // Finish launching without presenting a UI (needed for NSApp.run())
    let _: () = msg_send![app, finishLaunching];

    let Ok(layout) = super::display_layout::active_layout(0) else {
        return;
    };
    let surfaces = rebuild_surfaces(&layout, Vec::new());
    RENDER_LOOP_RUNNING.store(true, Ordering::Release);
    std::thread::spawn(move || {
        render_loop(surfaces, layout, rx);
        RENDER_LOOP_RUNNING.store(false, Ordering::Release);
    });

    install_activation_repin_observer();

    // ---- NSApplication run loop (blocks until process exits) ----
    let _: () = msg_send![app, run];
    OVERLAY_WINDOW_IDS.lock().unwrap().clear();
}

fn render_loop(
    mut surfaces: Vec<DisplaySurface>,
    mut layout: super::display_layout::DisplayLayout,
    rx: std::sync::mpsc::Receiver<OverlayMsg>,
) {
    let above_all = overlay_above_all();
    let target_frame_ms = Duration::from_millis(16); // ~60 fps while pixels can change
    let hover_poll_ms = Duration::from_millis(80);
    let mut last_tick = Instant::now();
    // Whether the last composed frame had pixels. The windows' order is in
    // OVERLAY_ORDER, and differs while a show waits for its pin target.
    let mut painted = false;
    OVERLAY_ORDER.store(ORDERED_OUT, Ordering::Release);
    let mut show_request: u64 = 0;
    // Whether an order-in was dispatched since the last order-out. A rejected
    // show can still order the windows in from a callback queued before it,
    // so hiding follows this, not only the settled state.
    let mut may_be_ordered_in = false;
    let mut frame_tick_needed = false;
    let mut hover_poll_needed = false;
    // Repin bookkeeping: track last pinned wid and a frame counter for
    // the periodic defensive-repin (every ~60 active frames ≈ 1 s).
    let mut last_pinned: Option<u64> = None;
    let mut owner: Option<CursorKey> = None;
    let mut repin_frames: u32 = 0;
    let mut last_display_check = Instant::now();

    loop {
        // When no cursor animation/fade is active, block until the MCP side
        // sends a command. This is the idle-server fast path: no fullscreen
        // pixmap allocation, no CGImage conversion, no 60fps wakeup.
        let (first_msg, hover_poll_tick) = if frame_tick_needed {
            (None, hover_poll_needed)
        } else if hover_poll_needed {
            match rx.recv_timeout(hover_poll_ms) {
                Ok(msg) => (Some(msg), true),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (None, true),
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match rx.recv_timeout(Duration::from_millis(250)) {
                Ok(msg) => (Some(msg), false),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (None, false),
                Err(_) => break,
            }
        };

        let woke_from_idle = first_msg.is_some();
        let now = Instant::now();
        let dt = if woke_from_idle {
            // The blocking recv() above can span an arbitrarily long idle period.
            // Do not charge that time to the first animation tick after a command;
            // let the wake-up frame render the newly-applied state at t=0.
            0.0
        } else {
            now.duration_since(last_tick).as_secs_f64().min(0.05)
        };
        last_tick = now;

        let mut refit = false;
        if last_display_check.elapsed() >= Duration::from_millis(250) {
            last_display_check = now;
            if let Ok(reading) = super::display_layout::active_layout(layout.generation) {
                if surfaces.is_empty() || reading != layout {
                    let previous: Vec<usize> = surfaces.iter().map(|s| s.win_ptr).collect();
                    surfaces = on_appkit(move || unsafe { rebuild_surfaces(&reading, surfaces) });
                    if let Some(applied) = DISPLAY_LAYOUT.lock().unwrap().clone() {
                        layout = applied;
                    }
                    refit = true;
                    // Replacement surfaces start ordered out; a failed rebuild
                    // keeps the old ones as they were.
                    if surfaces.iter().map(|s| s.win_ptr).ne(previous) {
                        OVERLAY_ORDER.store(ORDERED_OUT, Ordering::Release);
                        may_be_ordered_in = false;
                    }
                }
            }
        }

        // ── Phase 1: drain + tick all cursors (one lock acquisition) ──────
        // `pinned_wid` follows the most-recently-updated cursor: a single
        // NSWindow can occupy only one z-band, so the last-active cursor's
        // target wins. `arrived` collects the keys whose path just ended.
        let (
            mut pinned_wid,
            mut raise_unpinned,
            arrived,
            had_msg,
            hover_changed,
            next_frame_tick_needed,
            next_hover_poll_needed,
        ) = {
            let mut guard = RENDER.lock().unwrap();
            match guard.as_mut() {
                Some(map) => {
                    // Drain via get-or-create; track the last-touched key so we
                    // can read its pinned_wid after ticking.
                    let mut last_key: Option<CursorKey> = None;
                    let mut had_msg = false;
                    if let Some(msg) = first_msg {
                        had_msg = true;
                        if let Some(k) = apply_msg(map, msg) {
                            last_key = Some(k);
                        }
                    }
                    while let Ok(msg) = rx.try_recv() {
                        had_msg = true;
                        if let Some(k) = apply_msg(map, msg) {
                            last_key = Some(k);
                        }
                    }
                    // Tick every cursor while an animation/fade is in progress
                    // or immediately after a command changed render state. The
                    // latter lets a just-created path/click/focus rect start on
                    // this frame without waiting for the next 16ms tick.
                    let mut arrived: Vec<CursorKey> = Vec::new();
                    if frame_tick_needed || had_msg {
                        arrived = map.tick_all(dt);
                    }
                    let pointer = if hover_poll_tick
                        || map
                            .cursors
                            .values()
                            .any(|rs| rs.core.session_badge_needs_hover_poll())
                    {
                        hardware_cursor_position()
                    } else {
                        None
                    };
                    let mut hover_changed = false;
                    if pointer.is_some() || hover_poll_tick {
                        for rs in map.cursors.values_mut() {
                            hover_changed |= rs.core.update_session_badge_hover(pointer);
                        }
                    }
                    let previous_owner = owner.take();
                    let displays: Vec<SurfaceGeometry> =
                        surfaces.iter().map(|s| s.geometry).collect();
                    owner = pin_owner(map, previous_owner.clone(), last_key.as_ref(), &displays);
                    // A handoff from an ended session counts as a touch of
                    // the survivor, so a standalone one is raised.
                    let touched = last_key
                        .clone()
                        .filter(|k| map.cursors.contains_key(k))
                        .or_else(|| owner.clone().filter(|k| Some(k) != previous_owner.as_ref()));
                    let pinned = owner
                        .as_ref()
                        .and_then(|k| map.cursors.get(k))
                        .map(|rs| rs.core.pinned_wid)
                        .unwrap_or(last_pinned);
                    let raise_unpinned = touched
                        .as_ref()
                        .and_then(|k| map.cursors.get(k))
                        .is_some_and(cursor_is_externally_visible)
                        && pinned.is_none();
                    let next_frame_tick_needed = map.needs_frame_tick();
                    let next_hover_poll_needed = map
                        .cursors
                        .values()
                        .any(|rs| rs.core.session_badge_needs_hover_poll());
                    (
                        pinned,
                        raise_unpinned,
                        arrived,
                        had_msg,
                        hover_changed,
                        next_frame_tick_needed,
                        next_hover_poll_needed,
                    )
                }
                None => break,
            }
        };

        // Fire arrival signals so each session's animate_cursor_to() unblocks.
        for k in &arrived {
            arrival_fire(k);
        }

        // ── Phase 2: composite one tile per display ─────────────────
        // Render only when a command arrived or the previous/next tick can
        // change pixels. A final frame is emitted as animations/fades finish so
        // the layer is left in the completed/cleared state before blocking.
        // The windows' visibility follows the composed pixels.
        let mut has_pixels = painted;
        if had_msg || refit || hover_changed || frame_tick_needed || next_frame_tick_needed {
            let tiles = {
                let mut guard = RENDER.lock().unwrap();
                let Some(map) = guard.as_mut() else {
                    break;
                };
                note_overlay_frame(map.cursors.values().any(cursor_may_paint));
                let tiles = surfaces
                    .iter()
                    .map(|surface| {
                        if above_all {
                            above_all_tile(map, surface.geometry)
                        } else {
                            paint_tile_for(map, surface.geometry)
                        }
                    })
                    .collect::<Vec<_>>();
                if above_all {
                    map.platform.drawn = if tiles.iter().any(Option::is_some) {
                        focus_cursor(map).cloned()
                    } else {
                        None
                    };
                }
                tiles
            };
            // Only normal-level windows use the shared target-relative show request.
            has_pixels = !above_all && tiles_have_pixels(&tiles);
            painted = has_pixels;
            for (surface, mut tile) in surfaces.iter_mut().zip(tiles) {
                if above_all {
                    // The window covers only the painted cursor, never the whole display: a
                    // full-display window above every app would sit under every point of the
                    // screen and break other tools' point hit-testing. It is moved (and shown or
                    // hidden) only when its tile changes, and once per new cursor command, so a
                    // same-level window that covered a resting cursor gives way. The tile then
                    // fills the window from its origin.
                    let wanted = tile.as_ref().map(|tile| tile.frame);
                    if had_msg || surface.fitted != Some(wanted) {
                        // Ordered front only when it was hidden (or unknown), or on a new
                        // command; a gliding cursor's window is only moved.
                        let raise = had_msg || !matches!(surface.fitted, Some(Some(_)));
                        surface.fitted = Some(wanted);
                        dispatch_fit_window(surface.win_ptr, surface.display_frame, wanted, raise);
                    }
                    if let Some(tile) = tile.as_mut() {
                        tile.frame = [0.0, 0.0, tile.frame[2], tile.frame[3]];
                    }
                }
                dispatch_set_layer_contents(surface.layer_ptr, tile);
            }
        }

        let ordered_in = order_state() != ORDERED_OUT;
        if (ordered_in || may_be_ordered_in) && !has_pixels {
            OVERLAY_ORDER.store(ORDERED_OUT, Ordering::Release);
            may_be_ordered_in = false;
            dispatch_visibility(win_ptrs(&surfaces), false, None);
        }
        // A pinned show waits until its target is in the window stack, and is
        // retried on every wake until AppKit confirms it.
        let show_pending = has_pixels && !ordered_in;
        if show_pending {
            show_request += 1;
            OVERLAY_ORDER.store((show_request << 2) | SHOW_REQUESTED, Ordering::Release);
            // The owner's target closed: show for another painting cursor
            // whose target is live, or a standalone one, instead.
            if let Some(wid) = pinned_wid {
                let stack = stack_without_overlays();
                if !target_in_stack(wid, &stack) {
                    let candidates: Vec<(CursorKey, Option<u64>)> = {
                        let guard = RENDER.lock().unwrap();
                        guard.as_ref().map_or_else(Vec::new, |map| {
                            map.cursors
                                .iter()
                                .rev()
                                .filter(|(_, rs)| {
                                    cursor_paints_on_a_display(
                                        rs,
                                        surfaces.iter().map(|s| s.geometry),
                                    )
                                })
                                .map(|(k, rs)| (k.clone(), rs.core.pinned_wid))
                                .collect()
                        })
                    };
                    if let Some((key, pin)) =
                        showable_pin(candidates, |wid| target_in_stack(wid, &stack))
                    {
                        owner = Some(key);
                        pinned_wid = pin;
                        raise_unpinned = pin.is_none();
                    }
                }
            }
        }

        // Repin: immediately on target change, then defensive every ~1 s while
        // the render loop is active. When quiescent, z-order is left unchanged
        // until the next command wakes the loop. The pin is tracked on hidden
        // frames too: a cursor can take its target before it moves onto a
        // display, and ordering the windows in follows it.
        let pin_changed = pinned_wid != last_pinned;
        last_pinned = pinned_wid;
        if show_pending || (has_pixels && (frame_tick_needed || had_msg || refit)) {
            let request = show_pending.then_some(show_request);
            repin_frames += 1;
            let requested = REPIN_REQUESTED.swap(false, Ordering::AcqRel);
            if should_repin(
                pinned_wid,
                show_pending || pin_changed || refit,
                requested,
                repin_frames,
            ) {
                MacZOrderEnforcer {
                    win_ptrs: win_ptrs(&surfaces),
                    request,
                }
                .reassert(pinned_wid);
                may_be_ordered_in = true;
                repin_frames = 0;
            } else if raise_unpinned || show_pending {
                // A direct move_cursor has no target window to pin against.
                // Raise the normal-level, click-through overlay without
                // activating the driver so a later foreground application
                // cannot cover a standalone session cursor.
                dispatch_visibility(win_ptrs(&surfaces), true, request);
                may_be_ordered_in = true;
                repin_frames = 0;
            } else if repin_frames >= 60 {
                repin_frames = 0;
            }
        }

        frame_tick_needed = next_frame_tick_needed;
        hover_poll_needed = next_hover_poll_needed;
        if frame_tick_needed {
            // Sleep remainder of frame budget.
            let elapsed = Instant::now().duration_since(last_tick);
            if let Some(remaining) = target_frame_ms.checked_sub(elapsed) {
                std::thread::sleep(remaining);
            }
        }
    }
}

fn hardware_cursor_position() -> Option<(f64, f64)> {
    use core_graphics::{
        event::CGEvent,
        event_source::{CGEventSource, CGEventSourceStateID},
    };

    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState).ok()?;
    let event = CGEvent::new(source).ok()?;
    let location = event.location();
    Some((location.x, location.y))
}

fn cursor_is_externally_visible(state: &RenderState) -> bool {
    state.core.cfg.enabled
        && state.core.visible
        && state.core.placed
        && !state.core.pinned_target_off_workspace
        && finite_position(state.core.pos)
        && state.core.idle_alpha >= 0.004
}

/// Above-all mode: resize overlay window `win_ptr` to `tile` (display-local points, top-left origin)
/// inside the display whose AppKit frame is `display_frame` and order it front, or order it out when
/// nothing is painted. Queued on the main queue before the tile's contents, so the window is in place
/// when they land. The render loop calls it when the tile frame changes and once per new cursor
/// command.
fn dispatch_fit_window(
    win_ptr: usize,
    display_frame: [f64; 4],
    tile: Option<[f64; 4]>,
    raise: bool,
) {
    #[link(name = "System", kind = "framework")]
    extern "C" {
        static _dispatch_main_q: u8;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }

    unsafe extern "C" fn fit_cb(ctx: *mut c_void) {
        use objc2::msg_send;
        use objc2::runtime::AnyObject;
        use objc2_foundation::NSRect;
        let (win_ptr, display_frame, tile, raise): (usize, [f64; 4], Option<[f64; 4]>, bool) =
            *Box::from_raw(ctx as *mut _);
        let win = win_ptr as *mut AnyObject;
        if let Some(tile) = tile {
            let [x, y, w, h] = fitted_window_frame(display_frame, tile);
            let frame = NSRect::new(
                objc2_foundation::NSPoint::new(x, y),
                objc2_foundation::NSSize::new(w, h),
            );
            let _: () = msg_send![win, setFrame: frame display: false];
            // Shown (when it was hidden, or once per new command) without activating the
            // driver; the level keeps it above every app window.
            if raise {
                let _: () = msg_send![win, orderFrontRegardless];
            }
        } else {
            // Nothing painted: out of the window list, so no hit test anywhere can find it.
            let _: () = msg_send![win, orderOut: std::ptr::null::<AnyObject>()];
        }
    }

    let payload = Box::new((win_ptr, display_frame, tile, raise));
    unsafe {
        let main_queue = &raw const _dispatch_main_q as *const c_void;
        dispatch_async_f(main_queue, Box::into_raw(payload) as *mut c_void, fit_cb);
    }
}

/// The AppKit window frame for [`dispatch_fit_window`]: the tile (display-local, top-left origin)
/// flipped into the display's bottom-left coordinates.
fn fitted_window_frame(display_frame: [f64; 4], tile: [f64; 4]) -> [f64; 4] {
    let [dx, dy, _, dh] = display_frame;
    let [left, top, w, h] = tile;
    [dx + left, dy + dh - top - h, w, h]
}

/// Place `tile` on the tile `CALayer` via `dispatch_async(main_queue, ...)`;
/// `None` clears it.
fn dispatch_set_layer_contents(layer_ptr: usize, tile: Option<PaintTile>) {
    let (cg_image_ptr, frame, scale) = match tile {
        Some(tile) => match pixmap_to_cgimage(&tile.pixmap) {
            Some(p) => (p, tile.frame, tile.scale),
            None => return,
        },
        None => (0, [0.0; 4], 1.0),
    };

    // Box the payload for the C callback.
    let payload = Box::new((layer_ptr, cg_image_ptr, frame, scale));

    // GCD symbols from libdispatch (part of the macOS system library stubs).
    // `dispatch_get_main_queue()` is an inline C function; the underlying
    // symbol is `_dispatch_main_q`, a *struct* (not a pointer).
    // We declare it as `u8` (opaque placeholder) and take its ADDRESS to
    // obtain the `dispatch_queue_t` (pointer to the struct).
    #[link(name = "System", kind = "framework")]
    extern "C" {
        // Opaque placeholder — we only ever take &_dispatch_main_q, never read it.
        static _dispatch_main_q: u8;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }

    unsafe extern "C" fn set_contents_cb(ctx: *mut c_void) {
        use objc2::runtime::AnyObject;
        use objc2::{class, msg_send};
        use objc2_foundation::{NSPoint, NSRect, NSSize};

        let (layer_ptr, cg_image_ptr, [x, top, w, h], scale): (usize, usize, [f64; 4], f64) =
            *Box::from_raw(ctx as *mut _);
        let layer = layer_ptr as *mut AnyObject;
        // A standalone layer animates frame and contents changes by default.
        let _: () = msg_send![class!(CATransaction), begin];
        let _: () = msg_send![class!(CATransaction), setDisableActions: true];
        if cg_image_ptr != 0 {
            let root: *mut AnyObject = msg_send![layer, superlayer];
            let flipped: bool = msg_send![root, isGeometryFlipped];
            let bounds: NSRect = msg_send![root, bounds];
            let y = if flipped {
                top
            } else {
                bounds.size.height - top - h
            };
            let frame = NSRect::new(NSPoint::new(x, y), NSSize::new(w, h));
            let _: () = msg_send![layer, setContentsScale: scale];
            let _: () = msg_send![layer, setFrame: frame];
        }
        // setContents: expects an `id` (type '@'), not a raw void pointer.
        // CGImageRef is toll-free bridged to NSObject, so we cast it to *mut AnyObject.
        let cg_id = cg_image_ptr as *mut AnyObject;
        let _: () = msg_send![layer, setContents: cg_id];
        let _: () = msg_send![class!(CATransaction), commit];
        if cg_image_ptr != 0 {
            // Release the CGImage ref we retained in pixmap_to_cgimage.
            CGImageRelease(cg_image_ptr as *mut c_void);
        }
    }

    extern "C" {
        fn CGImageRelease(image: *mut c_void);
    }

    unsafe {
        // &_dispatch_main_q is the queue pointer (same as dispatch_get_main_queue()).
        let main_queue = &raw const _dispatch_main_q as *const c_void;
        dispatch_async_f(
            main_queue,
            Box::into_raw(payload) as *mut c_void,
            set_contents_cb,
        );
    }
}

/// Change overlay visibility without activating the driver application.
/// Order every overlay window in or out in one main-queue operation, so a
/// show settles once for all displays.
fn dispatch_visibility(win_ptrs: Vec<usize>, visible: bool, request: Option<u64>) {
    use std::ffi::c_void;

    #[link(name = "System", kind = "framework")]
    extern "C" {
        static _dispatch_main_q: u8;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }

    unsafe extern "C" fn visibility_cb(ctx: *mut c_void) {
        let (win_ptrs, visible, request) =
            *Box::from_raw(ctx as *mut (Vec<usize>, bool, Option<u64>));
        for win_ptr in win_ptrs {
            let win = win_ptr as *mut objc2::runtime::AnyObject;
            if visible {
                let _: () = objc2::msg_send![win, orderFrontRegardless];
            } else {
                let _: () =
                    objc2::msg_send![win, orderOut: std::ptr::null::<objc2::runtime::AnyObject>()];
            }
        }
        if visible {
            settle_show(request, true);
        }
    }

    let payload = Box::new((win_ptrs, visible, request));
    unsafe {
        let main_queue = &raw const _dispatch_main_q as *const c_void;
        dispatch_async_f(
            main_queue,
            Box::into_raw(payload) as *mut c_void,
            visibility_cb,
        );
    }
}

/// Order the overlay NSWindow just above `target_wid` in the global window
/// server list.  Called from the render thread; dispatches to the main queue
/// (AppKit must be used on the main thread).
///
/// `NSWindowAbove = 1`; `orderWindow:relativeTo:` accepts any CGWindowID as
/// the `relativeTo` argument — it works cross-application via CGS.
fn target_is_frontmost_visible_window(
    target_wid: u64,
    frontmost_pid: Option<i32>,
    windows: &[crate::windows::WindowInfo],
) -> bool {
    let Some(target) = windows
        .iter()
        .find(|window| u64::from(window.window_id) == target_wid)
    else {
        return false;
    };
    if !target.is_on_screen || target.layer != 0 || frontmost_pid != Some(target.pid) {
        return false;
    }

    // NSWorkspace can report the target app active while its window stays
    // behind another app's: a background click's focus-without-raise prologue
    // does exactly that. Only the live stack says whether the overlay would
    // paint over a window covering the target.
    let covered = windows.iter().any(|window| {
        window.pid != target.pid
            && window.is_on_screen
            && window.layer == 0
            && window.z_index > target.z_index
            && crate::windows::overlap_area(&window.bounds, &target.bounds) > 0.0
    });
    if covered {
        return false;
    }

    windows
        .iter()
        .filter(|window| {
            window.is_on_screen
                && window.layer == 0
                && window.pid == target.pid
                && window.bounds.width > 1.0
                && window.bounds.height > 1.0
        })
        .max_by_key(|window| window.z_index)
        .is_some_and(|window| u64::from(window.window_id) == target_wid)
}

/// Whether `target_wid` is an on-screen window the overlay can be ordered
/// relative to.
fn target_in_stack(target_wid: u64, windows: &[crate::windows::WindowInfo]) -> bool {
    windows
        .iter()
        .any(|window| u64::from(window.window_id) == target_wid && window.is_on_screen)
}

fn stack_without_overlays() -> Vec<crate::windows::WindowInfo> {
    let mut windows = crate::windows::visible_windows();
    windows.retain(|window| !is_overlay_window(window.window_id));
    windows
}

/// Order every overlay window above `target_wid` in one main-queue
/// operation, so a show settles once for all displays.
fn dispatch_pin_above(win_ptrs: Vec<usize>, target_wid: u64, request: Option<u64>) {
    use std::ffi::c_void;

    #[link(name = "System", kind = "framework")]
    extern "C" {
        static _dispatch_main_q: u8;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }

    unsafe extern "C" fn reorder_cb(ctx: *mut c_void) {
        let (win_ptrs, target_wid, raise_front, request): (Vec<usize>, u64, bool, Option<u64>) =
            *Box::from_raw(ctx as *mut (Vec<usize>, u64, bool, Option<u64>));
        // The target can close between the render thread's snapshot and this
        // callback; ordering against its stale number would still lift the
        // overlay above the user's front app.
        let target_live = u32::try_from(target_wid)
            .ok()
            .and_then(crate::windows::describe_window)
            .is_some_and(|window| window.layer == 0 && window.is_on_screen);
        if !target_live {
            settle_show(request, false);
            return;
        }
        for win_ptr in win_ptrs {
            let win = win_ptr as *mut objc2::runtime::AnyObject;
            // NSWindowAbove = 1; relativeTo: takes NSInteger (i64 on 64-bit)
            let _: () = objc2::msg_send![win, orderWindow: 1i64 relativeTo: target_wid as i64];

            // Tahoe can leave a normal-level transparent window behind an
            // already-frontmost cross-process target even after the relative
            // ordering request. `orderFrontRegardless` does not activate the
            // driver app. Use it only when the exact target is already the
            // frontmost visible normal window, so background browser actions
            // do not put the overlay above the user's foreground app.
            if raise_front {
                let _: () = objc2::msg_send![win, orderFrontRegardless];
            }
        }
        settle_show(request, true);
    }

    let windows = stack_without_overlays();
    // A target that closed or left the screen (a dialog the action dismissed)
    // has no place in the stack: AppKit orders a window relative to an unknown
    // window number above every window of its level, which put the agent
    // cursor over the user's front app. Keep the current order instead.
    if !target_in_stack(target_wid, &windows) {
        settle_show(request, false);
        return;
    }
    let raise_front =
        target_is_frontmost_visible_window(target_wid, crate::apps::frontmost_pid(), &windows);
    let payload = Box::new((win_ptrs, target_wid, raise_front, request));
    unsafe {
        let main_queue = &raw const _dispatch_main_q as *const c_void;
        dispatch_async_f(
            main_queue,
            Box::into_raw(payload) as *mut c_void,
            reorder_cb,
        );
    }
}

// ── Z-order enforcer (macOS impl of cursor_overlay::ZOrderEnforcer) ──────

/// macOS implementation of [`cursor_overlay::ZOrderEnforcer`].
///
/// Holds the NSWindow pointer as a `usize` and dispatches the
/// `orderWindow:relativeTo:` call to the main queue (AppKit must run on
/// the main thread).
///
/// `target = None` is treated as a no-op here. Direct unpinned cursor commands
/// raise the overlay once in the render loop, while this enforcer remains
/// responsible only for target-relative ordering.
struct MacZOrderEnforcer {
    win_ptrs: Vec<usize>,
    /// The show request this ordering settles; `None` for a repin.
    request: Option<u64>,
}

impl ZOrderEnforcer for MacZOrderEnforcer {
    fn reassert(&self, target: Option<u64>) {
        if let Some(wid) = target {
            dispatch_pin_above(self.win_ptrs.clone(), wid, self.request);
        }
        // target = None → no-op; see struct doc comment.
    }
}

/// Create a `CGImage` from a `tiny_skia::Pixmap` (premultiplied RGBA).
/// Returns a `+1` retained pointer that the caller must release.
fn pixmap_to_cgimage(pixmap: &tiny_skia::Pixmap) -> Option<usize> {
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    if w == 0 || h == 0 {
        return None;
    }

    let data = pixmap.data();
    let bytes_per_row = w * 4;

    // tiny-skia produces premultiplied RGBA with bytes in memory order [R, G, B, A].
    // CGImage flag breakdown (Apple CGBitmapInfo / CGImageAlphaInfo enums):
    //   kCGImageAlphaPremultipliedLast = 0x0001  → alpha is the LAST channel  (RGBA)
    //   kCGImageAlphaPremultipliedFirst = 0x0002 → alpha is the FIRST channel (ARGB)  ← NOT what we want
    //   kCGBitmapByteOrder32Big        = 0x4000  → big-endian 32-bit pixel,
    //     so memory order is the same as component order (bytes = [R, G, B, A]).
    // Combined: kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big = 0x4001
    // This correctly maps tiny-skia's [R, G, B, A] bytes to the display RGB channels.
    const BITMAP_INFO: u32 = 0x0001 | 0x4000; // kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big

    // Release callback: CGDataProvider calls this when it is done with the buffer.
    // `info` is the Box<Vec<u8>> we passed as the `info` argument below.
    unsafe extern "C" fn release_pixel_data(info: *mut c_void, _data: *const c_void, _size: usize) {
        // Re-box and drop to free the buffer.
        drop(Box::from_raw(info as *mut Vec<u8>));
    }

    unsafe {
        extern "C" {
            fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
            fn CGColorSpaceRelease(cs: *mut c_void);
            fn CGDataProviderCreateWithData(
                info: *mut c_void,
                data: *const c_void,
                size: usize,
                release_data: Option<unsafe extern "C" fn(*mut c_void, *const c_void, usize)>,
            ) -> *mut c_void;
            fn CGDataProviderRelease(provider: *mut c_void);
            fn CGImageCreate(
                width: usize,
                height: usize,
                bits_per_component: usize,
                bits_per_pixel: usize,
                bytes_per_row: usize,
                color_space: *mut c_void,
                bitmap_info: u32,
                provider: *mut c_void,
                decode: *const f64,
                should_interpolate: bool,
                intent: u32,
            ) -> *mut c_void;
        }

        // Copy the pixel data into a heap Vec; the data provider will own it
        // and free it via release_pixel_data when the CGImage is released.
        let copied: Vec<u8> = data.to_vec();
        let len = copied.len();
        let ptr = copied.as_ptr();
        // Leak the Vec into a raw Box so we can pass it as the `info` opaque pointer.
        let copied_box: *mut Vec<u8> = Box::into_raw(Box::new(copied));

        let cs = CGColorSpaceCreateDeviceRGB();
        let provider = CGDataProviderCreateWithData(
            copied_box as *mut c_void,
            ptr as *const c_void,
            len,
            Some(release_pixel_data), // frees copied_box when provider is released
        );
        let img = CGImageCreate(
            w,
            h,
            8,  // bits_per_component
            32, // bits_per_pixel
            bytes_per_row,
            cs,
            BITMAP_INFO,
            provider,
            std::ptr::null(),
            false,
            0, // kCGRenderingIntentDefault
        );

        CGColorSpaceRelease(cs);
        CGDataProviderRelease(provider);
        // Do NOT drop copied_box here — release_pixel_data owns it now.

        if img.is_null() {
            None
        } else {
            Some(img as usize)
        }
    }
}

// ── Headless unit tests for the keyed render collection ───────────────────
//
// These prove the per-session ownership data model, the session_end removal
// lifecycle, the "default" guard, and per-key arrival isolation WITHOUT any
// AppKit / NSWindow. The on-screen rendering (CGImage / CALayer setContents)
// still needs a real display and is verified separately on the macOS VM.

#[cfg(test)]
mod tests {
    use super::*;

    /// A raised target window must get the overlay back above it at once,
    /// even with no pin change and a parked render loop; nothing re-orders
    /// an overlay that has no pin target.
    #[test]
    fn another_apps_activation_requests_a_repin_and_our_own_does_not() {
        let _serial = REPIN_TEST_LOCK.lock().unwrap();
        REPIN_REQUESTED.store(false, Ordering::Release);
        repin_on_application_activation(100, 100);
        assert!(!REPIN_REQUESTED.load(Ordering::Acquire));
        repin_on_application_activation(200, 100);
        assert!(REPIN_REQUESTED.swap(false, Ordering::AcqRel));
    }

    #[test]
    fn a_requested_repin_reorders_the_overlay_above_its_target() {
        assert!(should_repin(Some(7), false, true, 0));
        assert!(should_repin(Some(7), true, false, 0));
        assert!(should_repin(Some(7), false, false, 60));
        assert!(!should_repin(Some(7), false, false, 1));
        assert!(!should_repin(None, false, true, 60));
    }

    /// A human-origin session (a Cua Spaces viewer's relayed input) never
    /// reaches the renderer; an agent's session does. The rule itself lives
    /// in `cua_driver_core::agent_cursor`.
    #[test]
    fn human_origin_sessions_draw_no_agent_cursor() {
        use cua_driver_core::agent_cursor::{set_input_origin, InputOrigin};
        let human = "overlay-test-human-origin-session";
        assert!(draws_cursor(human));
        set_input_origin(human, InputOrigin::Human);
        assert!(!draws_cursor(human));
        assert!(draws_cursor("overlay-test-agent-session"));
        assert!(!draws_cursor(""));
        set_input_origin(human, InputOrigin::Agent);
        assert!(draws_cursor(human));
    }
    use std::collections::HashMap;

    // The keyed lifecycle, sentinel seed, and shared frame-tick predicate are
    // covered once in `cursor_overlay::render_map`. These tests cover only the
    // macOS adapter: window ordering, external visibility, and the macOS
    // frame-tick terms layered on the shared predicate.

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    /// cua-spacesd `serve` initialized the overlay (a GUI session) but never
    /// ran its AppKit loop, and the first animated click waited forever for
    /// an arrival only the render loop fires, wedging the driver.
    #[test]
    fn animate_without_a_render_loop_never_waits() {
        init(CursorConfig {
            enabled: true,
            ..CursorConfig::default()
        });
        assert!(!render_loop_running());
        let done = runtime().block_on(async {
            tokio::time::timeout(
                Duration::from_secs(2),
                animate_cursor_to("session-no-loop".to_owned(), 240.0, 180.0),
            )
            .await
        });
        assert!(
            done.is_ok(),
            "animate_cursor_to waited for a render loop that is not running"
        );
    }

    /// A cursor turned off with `set_agent_cursor_enabled(false)` after it was
    /// shown never registers a glide waiter, so the action does not wait for
    /// an arrival the hidden cursor never reports (#4276).
    #[test]
    fn a_cursor_turned_off_at_runtime_registers_no_glide_wait() {
        init(CursorConfig {
            enabled: true,
            ..CursorConfig::default()
        });
        let waits = |key: &str| {
            ARRIVAL_TX
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|map| map.contains_key(key))
        };
        let rt = runtime();
        for (key, enabled) in [("session-runtime-on", true), ("session-runtime-off", false)] {
            rt.block_on(animate_cursor_to(key.to_owned(), 240.0, 180.0));
            assert!(waits(key), "{key}: a shown cursor glides");
            arrival_cancel(&key.to_owned());
            // The render loop applies queued commands; none runs in a test.
            let mut guard = RENDER.lock().unwrap();
            let map = guard.as_mut().unwrap();
            map.apply_command(key.to_owned(), OverlayCommand::SetEnabled(enabled));
            drop(guard);
            rt.block_on(animate_cursor_to(key.to_owned(), 300.0, 220.0));
            assert_eq!(waits(key), enabled, "{key}");
            arrival_cancel(&key.to_owned());
        }
    }

    #[test]
    fn arrival_wait_is_bounded_and_skipped_without_a_loop() {
        let rt = runtime();
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        assert!(!rt.block_on(wait_for_arrival(rx, false, Duration::from_secs(60))));
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        let started = Instant::now();
        assert!(!rt.block_on(wait_for_arrival(rx, true, Duration::from_millis(50))));
        assert!(started.elapsed() < Duration::from_secs(5));
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tx.send(()).unwrap();
        assert!(rt.block_on(wait_for_arrival(rx, true, Duration::from_secs(60))));
    }

    #[test]
    fn a_batched_step_waits_for_the_glide_only_up_to_the_batch_cap() {
        use cua_driver_core::step_pacing::{glide_wait_limit, scope, StepPacing, BATCH_GLIDE_WAIT};
        let rt = runtime();
        // The sender stays alive and never fires: the glide is still playing.
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        let started = Instant::now();
        let arrived = rt.block_on(scope(StepPacing::Batched, async {
            let limit = glide_wait_limit(ARRIVAL_TIMEOUT);
            assert_eq!(limit, BATCH_GLIDE_WAIT);
            wait_for_arrival_briefly(rx, true, limit).await
        }));
        assert!(!arrived);
        assert!(started.elapsed() >= BATCH_GLIDE_WAIT);
        assert!(started.elapsed() < ARRIVAL_TIMEOUT / 4);
        // A direct call keeps the full arrival limit.
        assert_eq!(glide_wait_limit(ARRIVAL_TIMEOUT), ARRIVAL_TIMEOUT);
        // An arrival inside the cap is still seen.
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tx.send(()).unwrap();
        assert!(rt.block_on(wait_for_arrival_briefly(rx, true, BATCH_GLIDE_WAIT)));
    }

    fn window(window_id: u32, pid: i32, z_index: usize) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id,
            pid,
            app_name: format!("app-{pid}"),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
            layer: 0,
            z_index: Some(z_index),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        }
    }

    #[test]
    fn an_above_all_window_covers_only_the_painted_tile() {
        // A 3008 x 1692 display whose AppKit origin is (0, 0); a 96 x 96 tile 200 pt from the top.
        let display = [0.0, 0.0, 3008.0, 1692.0];
        assert_eq!(
            fitted_window_frame(display, [500.0, 200.0, 96.0, 96.0]),
            [500.0, 1692.0 - 200.0 - 96.0, 96.0, 96.0]
        );
        // A display left of and above the primary keeps its own origin.
        assert_eq!(
            fitted_window_frame([-2048.0, -378.0, 2048.0, 2304.0], [10.0, 20.0, 50.0, 60.0]),
            [-2038.0, -378.0 + 2304.0 - 20.0 - 60.0, 50.0, 60.0]
        );
    }

    #[test]
    fn overlay_above_all_needs_exactly_one() {
        assert!(above_all_requested(Some("1")));
        assert!(!above_all_requested(None));
        assert!(!above_all_requested(Some("")));
        assert!(!above_all_requested(Some("0")));
        assert!(!above_all_requested(Some("true")));
    }

    fn empty_map() -> RenderMap {
        RenderMap::new(
            CursorConfig::default(),
            MacScreen {
                drawn: None,
                win_w: 100.0,
                win_h: 100.0,
                backing_scale: 1.0,
            },
        )
    }

    fn placed<'a>(map: &'a mut RenderMap, key: &str) -> &'a mut RenderState {
        let frame = Some(ScreenFrame::new(0.0, 0.0, 100.0, 100.0));
        assert!(map.seed_start_if_unplaced(key, 60.0, 60.0, frame));
        map.cursors.get_mut(key).unwrap()
    }

    #[test]
    fn tiles_render_on_negative_and_lower_displays_at_each_backing_scale() {
        for (x, y) in [(-400.0, 0.0), (0.0, -300.0), (0.0, 820.0), (1180.0, 0.0)] {
            for scale in [1.0, 2.0] {
                let mut map = empty_map();
                placed(&mut map, "sessA").core.pos = (x + 150.0, y + 150.0);
                let geometry = SurfaceGeometry::new(ScreenFrame::new(x, y, 400.0, 300.0), scale);
                let tile = paint_tile_for(&map, geometry).expect("secondary display must paint");
                assert!(tile.pixmap.pixels().iter().any(|p| p.alpha() > 0));
                assert!(tile.frame[0] >= 0.0 && tile.frame[1] >= 0.0);
                assert!(tile.frame[0] + tile.frame[2] <= 400.0);
                assert_eq!(tile.pixmap.width(), (tile.frame[2] * scale).ceil() as u32);
                assert_eq!(tile.pixmap.height(), (tile.frame[3] * scale).ceil() as u32);
            }
        }
    }

    #[test]
    fn cross_display_art_paints_both_sides_and_clears_departed_display() {
        let mut map = empty_map();
        placed(&mut map, "sessA").core.pos = (-2.0, 50.0);
        let left = SurfaceGeometry::new(ScreenFrame::new(-400.0, 0.0, 400.0, 300.0), 2.0);
        let right = SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, 400.0, 300.0), 1.0);
        for geometry in [left, right] {
            let tile = paint_tile_for(&map, geometry).unwrap();
            assert!(
                tile.pixmap.pixels().iter().any(|p| p.alpha() > 0),
                "cursor crossing seam must not clip"
            );
        }
        map.cursors.get_mut("sessA").unwrap().core.pos = (200.0, 150.0);
        assert!(paint_tile_for(&map, left).is_none());
        assert!(paint_tile_for(&map, right).is_some());
    }

    /// The top-left corner of a tile's painted pixels, in global points.
    fn painted_origin(tile: &PaintTile, geometry: SurfaceGeometry) -> (f64, f64) {
        let width = tile.pixmap.width() as usize;
        let (col, row) = tile
            .pixmap
            .pixels()
            .iter()
            .enumerate()
            .filter(|(_, p)| p.alpha() > 128)
            .fold((usize::MAX, usize::MAX), |(c, r), (i, _)| {
                (c.min(i % width), r.min(i / width))
            });
        assert_ne!(col, usize::MAX, "tile paints");
        (
            geometry.frame.x + tile.frame[0] + col as f64 / tile.scale,
            geometry.frame.y + tile.frame[1] + row as f64 / tile.scale,
        )
    }

    /// trycua/cua#4907: with a 1728x1117 @2x primary and a 5120x1440 @1x
    /// display at (-4333, -1440), the cursor sits at the same offset from its
    /// target on either display as on a zero-origin display of that scale,
    /// and only the display holding the target paints it.
    #[test]
    fn cursor_lands_on_target_on_an_upper_left_mixed_scale_display() {
        let primary = SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, 1728.0, 1117.0), 2.0);
        let external =
            SurfaceGeometry::new(ScreenFrame::new(-4333.0, -1440.0, 5120.0, 1440.0), 1.0);
        let paint_at = |geometry: SurfaceGeometry, (x, y): (f64, f64)| {
            let mut map = empty_map();
            let core = &mut placed(&mut map, "sessA").core;
            core.pos = cursor_overlay::anchor_for_pointer(x, y, core.heading);
            let tile = paint_tile_for(&map, geometry);
            (map, tile)
        };
        for (target, owner, other) in [
            ((800.0, 500.0), primary, external),
            ((-2000.0, -700.0), external, primary),
            ((-4000.0, -1400.0), external, primary),
        ] {
            let (map, tile) = paint_at(owner, target);
            assert!(paint_tile_for(&map, other).is_none(), "{target:?}");
            let tile = tile.expect("the display holding the target paints");
            assert_eq!(tile.scale, owner.scale);
            let painted = painted_origin(&tile, owner);

            let reference =
                SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, 400.0, 300.0), owner.scale);
            let (_, ref_tile) = paint_at(reference, (200.0, 150.0));
            let ref_painted = painted_origin(&ref_tile.unwrap(), reference);
            let expected = (
                target.0 + ref_painted.0 - 200.0,
                target.1 + ref_painted.1 - 150.0,
            );
            assert!(
                (painted.0 - expected.0).abs() <= 0.5 && (painted.1 - expected.1).abs() <= 0.5,
                "painted at {painted:?}, expected {expected:?} for target {target:?}"
            );
        }
    }

    /// trycua/cua#5336: on each reported layout, every active display gets a
    /// surface, and a cursor at a target paints only on the surface of the
    /// display holding that target, at the target.
    #[test]
    fn each_reported_layout_draws_the_cursor_on_the_display_holding_the_target() {
        use super::super::display_layout::{DisplayGeometry, DisplayLayout};
        let display = |id, x, y, width, height, backing_scale| DisplayGeometry {
            id,
            x,
            y,
            width,
            height,
            backing_scale,
            is_primary: id == 1,
        };
        let layouts = [
            // The issue: a display below the main one and a portrait one left.
            vec![
                display(1, 0.0, 0.0, 3008.0, 1692.0, 1.0),
                display(2, 0.0, 1692.0, 1800.0, 1169.0, 2.0),
                display(3, -1080.0, -200.0, 1080.0, 1920.0, 1.0),
            ],
            // A wider display to the right of a 2x main display.
            vec![
                display(1, 0.0, 0.0, 1728.0, 1117.0, 2.0),
                display(2, 1728.0, 0.0, 3008.0, 1692.0, 1.0),
            ],
            // A display above the main one, partly at negative X.
            vec![
                display(1, 0.0, 0.0, 1470.0, 956.0, 2.0),
                display(2, -227.0, -1080.0, 1920.0, 1080.0, 1.0),
            ],
            // Taller portrait displays on both sides, offset upward.
            vec![
                display(1, 0.0, 0.0, 3072.0, 1728.0, 2.0),
                display(2, 3072.0, -430.0, 1440.0, 2560.0, 2.0),
                display(3, -1440.0, -467.0, 1440.0, 2560.0, 2.0),
            ],
        ];
        for displays in layouts {
            let layout = DisplayLayout {
                generation: 0,
                displays,
            };
            let surfaces: Vec<SurfaceGeometry> = layout
                .displays
                .iter()
                .map(|d| d.surface_geometry())
                .collect();
            for d in &layout.displays {
                // The centre, and a point near the bottom edge.
                for target in [
                    (d.x + d.width / 2.0, d.y + d.height / 2.0),
                    (d.x + d.width / 2.0, d.y + d.height - 200.0),
                ] {
                    assert_eq!(layout.display_at(target.0, target.1), Some(*d));
                    let mut map = empty_map();
                    let core = &mut placed(&mut map, "sessA").core;
                    core.pos = cursor_overlay::anchor_for_pointer(target.0, target.1, core.heading);
                    for (other, surface) in layout.displays.iter().zip(&surfaces) {
                        let tile = paint_tile_for(&map, *surface);
                        if other.id != d.id {
                            assert!(tile.is_none(), "display {} paints {target:?}", other.id);
                            continue;
                        }
                        let tile = tile.expect("the display holding the target paints");
                        assert_eq!(tile.scale, d.backing_scale);
                        let (left, top) = (d.x + tile.frame[0], d.y + tile.frame[1]);
                        assert!(
                            left <= target.0
                                && target.0 < left + tile.frame[2]
                                && top <= target.1
                                && target.1 < top + tile.frame[3],
                            "tile {:?} on display {} misses {target:?}",
                            tile.frame,
                            d.id
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn frontmost_target_can_raise_overlay_without_covering_another_app() {
        let target_pid = 100;
        let mut windows = vec![window(10, target_pid, 20), window(11, 200, 10)];
        assert!(target_is_frontmost_visible_window(
            10,
            Some(target_pid),
            &windows,
        ));

        // A background click's focus-without-raise prologue makes NSWorkspace
        // report the target app active while another app's window still
        // covers the target (#3332). Raising the overlay then paints the agent
        // cursor over the user's foreground window.
        windows[1].z_index = Some(30);
        assert!(!target_is_frontmost_visible_window(
            10,
            Some(target_pid),
            &windows,
        ));

        // Another app's window ahead that does not overlap the target leaves
        // nothing for the overlay to paint over.
        windows[1].bounds.x = 900.0;
        assert!(target_is_frontmost_visible_window(
            10,
            Some(target_pid),
            &windows,
        ));

        // A different foreground app blocks the fallback raise.
        assert!(!target_is_frontmost_visible_window(10, Some(200), &windows,));

        // So does another visible window belonging to the active target app.
        windows.push(window(13, target_pid, 40));
        assert!(!target_is_frontmost_visible_window(
            10,
            Some(target_pid),
            &windows,
        ));
    }

    #[test]
    fn a_closed_or_hidden_target_is_not_pinned_against() {
        let mut windows = vec![window(10, 100, 20), window(11, 200, 30)];
        assert!(target_in_stack(10, &windows));
        // The dialog the action closed is gone from the list.
        assert!(!target_in_stack(726, &windows));
        // A window that is still listed but off screen.
        windows[0].is_on_screen = false;
        assert!(!target_in_stack(10, &windows));
    }

    #[test]
    fn only_enabled_on_screen_cursor_is_externally_visible() {
        let mut map = empty_map();
        assert!(!cursor_is_externally_visible(&map.cursors["default"]));

        placed(&mut map, "sessA");
        assert!(cursor_is_externally_visible(&map.cursors["sessA"]));
        map.cursors.get_mut("sessA").unwrap().core.placed = false;
        assert!(!cursor_may_paint(&map.cursors["sessA"]));
        assert!(!cursor_is_externally_visible(&map.cursors["sessA"]));
        map.cursors.get_mut("sessA").unwrap().core.placed = true;

        map.cursors.get_mut("sessA").unwrap().core.cfg.enabled = false;
        assert!(!cursor_is_externally_visible(&map.cursors["sessA"]));
        map.cursors.get_mut("sessA").unwrap().core.cfg.enabled = true;
        assert!(cursor_is_externally_visible(&map.cursors["sessA"]));

        // Pinned to a window on another Space, the cursor paints nothing.
        let core = &mut map.cursors.get_mut("sessA").unwrap().core;
        core.pinned_target_off_workspace = true;
        assert!(!cursor_is_externally_visible(&map.cursors["sessA"]));
    }

    #[test]
    fn a_cursor_left_of_the_main_screen_paints_nothing_there() {
        let mut map = empty_map();
        let state = placed(&mut map, "sessA");
        state.core.session_label = Some("A".to_owned());
        let painted = |map: &RenderMap| {
            let mut pm = tiny_skia::Pixmap::new(100, 100).unwrap();
            paint_main_screen(&mut pm, map, (0.0, 0.0), 1.0);
            pm.pixels().iter().any(|pixel| pixel.alpha() > 0)
        };
        assert!(painted(&map));
        assert!(cursor_may_paint(&map.cursors["sessA"]));

        // Placed on a display left of the main screen: the label would clamp
        // its badge into the main-screen pixmap if this cursor were painted.
        map.cursors.get_mut("sessA").unwrap().core.pos = (-200.0, 30.0);
        assert!(!painted(&map));
        assert!(cursor_may_paint(&map.cursors["sessA"]));
        assert!(cursor_is_externally_visible(&map.cursors["sessA"]));
    }

    #[test]
    fn overlay_windows_show_only_while_a_display_gets_pixels() {
        let main = SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, 400.0, 300.0), 2.0);
        let left = SurfaceGeometry::new(ScreenFrame::new(-400.0, 0.0, 400.0, 300.0), 1.0);
        let shows = |map: &RenderMap, displays: &[SurfaceGeometry]| {
            let tiles: Vec<_> = displays.iter().map(|d| paint_tile_for(map, *d)).collect();
            tiles_have_pixels(&tiles)
        };
        let mut map = empty_map();
        assert!(!shows(&map, &[main, left]));

        placed(&mut map, "sessA");
        assert!(shows(&map, &[main]));

        // Beyond every display: nothing paints, so the windows stay out.
        map.cursors.get_mut("sessA").unwrap().core.pos = (-2000.0, 30.0);
        assert!(!shows(&map, &[main, left]));
        map.cursors.get_mut("sessA").unwrap().core.pos = (-200.0, 30.0);
        assert!(!shows(&map, &[main]));
        assert!(shows(&map, &[main, left]));

        // Two cursors parked off opposite edges span the display with an
        // empty tile.
        placed(&mut map, "sessB").core.pos = (600.0, 150.0);
        assert!(paint_tile_for(&map, main).is_some());
        assert!(!shows(&map, &[main]));

        // A custom theme's tile covers the whole display even when its
        // cursor is elsewhere.
        map.cursors.shift_remove("sessB");
        let mut theme = (*cursor_overlay::embedded_default_theme()).clone();
        theme.id = "com.example.custom".into();
        map.cursors.get_mut("sessA").unwrap().core.theme = Some(std::sync::Arc::new(theme));
        map.cursors.get_mut("sessA").unwrap().core.pos = (-2000.0, 30.0);
        assert!(paint_tile_for(&map, main).is_some());
        assert!(!shows(&map, &[main]));

        // The idle fade's last frames fall below the painter's cutoff.
        map.cursors.get_mut("sessA").unwrap().core.pos = (150.0, 150.0);
        assert!(shows(&map, &[main]));
        map.cursors.get_mut("sessA").unwrap().core.idle_alpha = 0.002;
        assert!(!shows(&map, &[main, left]));
    }

    #[test]
    fn an_ended_pin_owner_hands_the_pin_to_a_visible_survivor() {
        let displays = [SurfaceGeometry::new(
            ScreenFrame::new(0.0, 0.0, 400.0, 300.0),
            1.0,
        )];
        let mut map = empty_map();
        placed(&mut map, "sessA");
        placed(&mut map, "sessB");
        let a = "sessA".to_owned();
        let b = "sessB".to_owned();
        assert_eq!(pin_owner(&map, None, Some(&a), &displays), Some(a.clone()));
        // A frame no command touched keeps the owner.
        assert_eq!(
            pin_owner(&map, Some(a.clone()), None, &displays),
            Some(a.clone())
        );

        assert_eq!(apply_msg(&mut map, OverlayMsg::Remove(a.clone())), None);
        assert_eq!(
            pin_owner(&map, Some(a.clone()), None, &displays),
            Some(b.clone())
        );
        assert_eq!(
            pin_owner(&map, Some(a.clone()), Some(&a), &displays),
            Some(b.clone())
        );

        map.cursors.get_mut("sessB").unwrap().core.placed = false;
        assert_eq!(pin_owner(&map, Some(a), None, &displays), None);
    }

    #[test]
    fn an_off_display_standalone_cursor_never_takes_the_pin() {
        let displays = [SurfaceGeometry::new(
            ScreenFrame::new(0.0, 0.0, 400.0, 300.0),
            1.0,
        )];
        let mut map = empty_map();
        placed(&mut map, "sessA").core.pinned_wid = Some(5);
        placed(&mut map, "sessB").core.pinned_wid = Some(7);
        // Newest, standalone, and off every display.
        placed(&mut map, "sessC").core.pos = (-2000.0, 30.0);
        let a = "sessA".to_owned();
        assert_eq!(apply_msg(&mut map, OverlayMsg::Remove(a.clone())), None);
        assert_eq!(
            pin_owner(&map, Some(a), None, &displays),
            Some("sessB".to_owned())
        );
    }

    #[test]
    fn only_a_cursor_on_a_display_can_take_over_a_show() {
        let main = SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, 400.0, 300.0), 2.0);
        let left = SurfaceGeometry::new(ScreenFrame::new(-400.0, 0.0, 400.0, 300.0), 1.0);
        let mut map = empty_map();
        placed(&mut map, "sessA");
        assert!(cursor_paints_on_a_display(
            &map.cursors["sessA"],
            [main].into_iter()
        ));
        map.cursors.get_mut("sessA").unwrap().core.pos = (-200.0, 30.0);
        assert!(!cursor_paints_on_a_display(
            &map.cursors["sessA"],
            [main].into_iter()
        ));
        assert!(cursor_paints_on_a_display(
            &map.cursors["sessA"],
            [main, left].into_iter()
        ));
        map.cursors.get_mut("sessA").unwrap().core.pos = (-2000.0, 30.0);
        assert!(!cursor_paints_on_a_display(
            &map.cursors["sessA"],
            [main, left].into_iter()
        ));
    }

    #[test]
    fn a_cursor_anchored_just_off_a_display_still_counts_when_it_paints_there() {
        let frame = ScreenFrame::new(0.0, 0.0, 400.0, 300.0);
        let main = SurfaceGeometry::new(frame, 2.0);
        let mut map = empty_map();
        placed(&mut map, "sessA");
        let mut paints_from_outside = false;
        for d in 1..CURSOR_TILE_MARGIN as i32 {
            let d = f64::from(d);
            for pos in [
                (-d, 150.0),
                (400.0 + d, 150.0),
                (150.0, -d),
                (150.0, 300.0 + d),
            ] {
                map.cursors.get_mut("sessA").unwrap().core.pos = pos;
                let state = &map.cursors["sessA"];
                assert!(!contains(frame, pos));
                paints_from_outside |= cursor_paints_on_a_display(state, [main].into_iter());
            }
        }
        assert!(paints_from_outside);
        map.cursors.get_mut("sessA").unwrap().core.pos = (-2000.0, 150.0);
        assert!(!cursor_paints_on_a_display(
            &map.cursors["sessA"],
            [main].into_iter()
        ));

        // A custom theme paints across the whole display wherever its anchor
        // is; the probe follows the compositor's bounds for it.
        let mut theme = (*cursor_overlay::embedded_default_theme()).clone();
        theme.id = "com.example.custom".into();
        map.cursors.get_mut("sessA").unwrap().core.theme = Some(std::sync::Arc::new(theme));
        map.cursors.get_mut("sessA").unwrap().core.pos = (150.0, 150.0);
        assert!(cursor_paints_on_a_display(
            &map.cursors["sessA"],
            [main].into_iter()
        ));
        assert_eq!(
            cursor_paints_on_a_display(&map.cursors["sessA"], [main].into_iter()),
            tiles_have_pixels(&[paint_tile_for(&map, main)])
        );
    }

    #[test]
    fn a_show_skips_a_closed_target_for_a_live_or_standalone_cursor() {
        let live = |wid: u64| wid == 7;
        let a = "sessA".to_owned();
        let b = "sessB".to_owned();
        assert_eq!(
            showable_pin([(a.clone(), Some(9)), (b.clone(), Some(7))], live),
            Some((b.clone(), Some(7)))
        );
        assert_eq!(
            showable_pin([(a.clone(), Some(9)), (b.clone(), None)], live),
            Some((b, None))
        );
        assert_eq!(showable_pin([(a, Some(9))], live), None);
    }

    /// Painting at the tile's origin rounds sub-pixel coordinates apart from
    /// the full-screen paint, which moves an antialiased edge by at most one
    /// of its 16 coverage samples.
    const COVERAGE_SAMPLE: u8 = 17;

    fn assert_tile_matches_full_screen(map: &RenderMap) {
        let scale = map.platform.backing_scale;
        let mut full = tiny_skia::Pixmap::new(
            (map.platform.win_w * scale) as u32,
            (map.platform.win_h * scale) as u32,
        )
        .unwrap();
        paint_main_screen(&mut full, map, (0.0, 0.0), scale as f32);
        let tile = paint_tile(map);
        let width = full.width() as usize;
        for (i, pixel) in full.pixels().iter().enumerate() {
            let (x, y) = (i % width, i / width);
            let in_tile = tile.as_ref().and_then(|tile| {
                let tx = x.checked_sub((tile.frame[0] * scale) as usize)?;
                let ty = y.checked_sub((tile.frame[1] * scale) as usize)?;
                (tx < tile.pixmap.width() as usize && ty < tile.pixmap.height() as usize)
                    .then(|| tile.pixmap.pixels()[ty * tile.pixmap.width() as usize + tx])
            });
            match in_tile {
                Some(tile_pixel) => {
                    let channels = |p: tiny_skia::PremultipliedColorU8| {
                        [p.red(), p.green(), p.blue(), p.alpha()]
                    };
                    let close = channels(tile_pixel)
                        .into_iter()
                        .zip(channels(*pixel))
                        .all(|(a, b)| a.abs_diff(b) <= COVERAGE_SAMPLE);
                    assert!(close, "pixel ({x}, {y}): {tile_pixel:?} vs {pixel:?}");
                }
                None => assert_eq!(pixel.alpha(), 0, "pixel ({x}, {y}) outside the tile"),
            }
        }
    }

    /// The tile holds every pixel the full-screen paint draws: cursor, badge,
    /// glide and click effects, also where the screen edge
    /// clamps the badge.
    #[test]
    fn the_tile_holds_every_pixel_of_the_full_screen_paint() {
        let starts = [(200.0, 150.0), (3.0, 4.0), (397.0, 296.0), (-30.0, 150.0)];
        let mut badge_frames = 0;
        let mut effect_frames = 0;
        for scale in [1.0, 2.0] {
            for (x, y) in starts {
                for label in [None, Some("a session with a long name")] {
                    {
                        let mut map = RenderMap::new(
                            CursorConfig::default(),
                            MacScreen {
                                drawn: None,
                                win_w: 400.0,
                                win_h: 300.0,
                                backing_scale: scale,
                            },
                        );
                        let frame = Some(ScreenFrame::new(0.0, 0.0, 400.0, 300.0));
                        assert!(map.seed_start_if_unplaced("sessA", x, y, frame));
                        let cursor = map.cursors.get_mut("sessA").unwrap();
                        // Every motion effect is opt-in; turn them all on so the
                        // tile must hold them.
                        cursor.core.options_override = Some(cursor_overlay::CursorOptions::ALL_ON);
                        cursor.core.motion.effects = cursor_overlay::MotionEffects {
                            trail: Some(true),
                            glow: Some(true),
                            magnet: Some(true),
                            ripple: Some(true),
                            squish: Some(true),
                        };
                        if let Some(label) = label {
                            cursor.core.badge_mode_override =
                                Some(cursor_overlay::BadgeMode::Verbose);
                            cursor.apply_command(OverlayCommand::SetSessionLabel(label.to_owned()));
                        }
                        cursor.apply_command(OverlayCommand::MoveTo {
                            x: 400.0 - x,
                            y: 300.0 - y,
                            end_heading_radians: 0.0,
                            target: None,
                        });
                        for step in 0..40 {
                            if step == 20 {
                                let cursor = map.cursors.get_mut("sessA").unwrap();
                                let (x, y) = cursor.core.pos;
                                cursor.apply_command(OverlayCommand::ClickPulse { x, y });
                            }
                            map.tick_all(1.0 / 60.0);
                            if step % 4 == 1 {
                                badge_frames += usize::from(
                                    map.cursors["sessA"].core.session_badge_is_visible(),
                                );
                                effect_frames += usize::from(
                                    map.cursors["sessA"].core.effect_bounds().is_some(),
                                );
                                assert_tile_matches_full_screen(&map);
                            }
                        }
                    }
                }
            }
        }
        assert!(badge_frames > 0, "no frame showed the session badge");
        assert!(effect_frames > 0, "no frame played a motion effect");
    }

    #[test]
    fn a_custom_theme_paints_the_whole_screen() {
        let mut map = empty_map();
        placed(&mut map, "sessA");
        map.platform.win_w = 400.0;
        map.platform.win_h = 300.0;
        assert_ne!(paint_bounds(&map), Some([0.0, 0.0, 400.0, 300.0]));

        let mut theme = (*cursor_overlay::embedded_default_theme()).clone();
        theme.id = "com.example.custom".into();
        map.cursors.get_mut("sessA").unwrap().core.theme = Some(std::sync::Arc::new(theme));
        assert_eq!(paint_bounds(&map), Some([0.0, 0.0, 400.0, 300.0]));
    }

    #[test]
    fn an_above_all_tile_covers_only_the_last_active_cursor() {
        let geometry = SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, 3000.0, 1600.0), 2.0);
        let mut map = empty_map();
        placed(&mut map, "sessA").core.pos = (200.0, 200.0);
        placed(&mut map, "sessB").core.pos = (2700.0, 1400.0);
        map.last_active = Some("sessB".to_owned());
        // A custom theme would paint the whole screen in the default mode.
        let mut theme = (*cursor_overlay::embedded_default_theme()).clone();
        theme.id = "com.example.custom".into();
        map.cursors.get_mut("sessB").unwrap().core.theme = Some(std::sync::Arc::new(theme));
        assert_eq!(
            cursor_paint_bounds(map.cursors.values(), geometry, false),
            Some([0.0, 0.0, 3000.0, 1600.0])
        );

        let [left, top, width, height] = above_all_tile(&map, geometry).unwrap().frame;
        assert!(
            width <= 400.0 && height <= 400.0,
            "{:?}",
            [left, top, width, height]
        );
        assert!(
            left <= 2700.0 && 2700.0 <= left + width && top <= 1400.0 && 1400.0 <= top + height
        );
    }

    #[test]
    fn a_session_that_is_active_but_not_placed_does_not_hide_the_drawn_cursor() {
        // `get_session` labels session B, which makes it last active without placing it.
        let geometry = SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, 800.0, 600.0), 2.0);
        let mut map = empty_map();
        placed(&mut map, "sessA").core.pos = (400.0, 300.0);
        placed(&mut map, "sessB").core.pos = (f64::NAN, f64::NAN);
        map.last_active = Some("sessB".to_owned());
        assert_eq!(focus_cursor(&map).map(String::as_str), Some("sessA"));
        let [left, top, width, height] = above_all_tile(&map, geometry).unwrap().frame;
        assert!(left <= 400.0 && 400.0 <= left + width && top <= 300.0 && 300.0 <= top + height);
    }

    #[test]
    fn inspecting_another_session_preserves_above_all_focus() {
        let mut map = empty_map();
        placed(&mut map, "sessA").core.pos = (100.0, 100.0);
        placed(&mut map, "sessB").core.pos = (500.0, 400.0);
        map.last_active = Some("sessA".to_owned());
        // get_session emits a label for both previously placed and new cursors.
        for key in ["sessB", "sessC"] {
            apply_overlay_msg(
                &mut map,
                OverlayMsg::Cmd(KeyedOverlayCommand {
                    key: key.to_owned(),
                    cmd: OverlayCommand::SetSessionLabel(key.to_owned()),
                }),
                true,
            );
            assert_eq!(focus_cursor(&map).map(String::as_str), Some("sessA"));
            assert_eq!(map.cursors[key].core.session_label.as_deref(), Some(key));
        }
    }

    #[test]
    fn a_disabled_cursor_is_never_drawn() {
        let mut map = empty_map();
        placed(&mut map, "sessA").core.pos = (100.0, 100.0);
        map.cursors.get_mut("sessA").unwrap().core.cfg.enabled = false;
        map.last_active = Some("sessA".to_owned());
        assert_eq!(focus_cursor(&map), None);
    }

    #[test]
    fn an_above_all_tile_paints_only_the_active_cursor() {
        let geometry = SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, 800.0, 600.0), 2.0);
        let mut alone = empty_map();
        placed(&mut alone, "sessB").core.pos = (400.0, 300.0);
        alone.last_active = Some("sessB".to_owned());
        let expected = above_all_tile(&alone, geometry).unwrap();

        // A second session's cursor close enough to fall inside B's tile.
        let mut both = empty_map();
        placed(&mut both, "sessA").core.pos = (420.0, 320.0);
        placed(&mut both, "sessB").core.pos = (400.0, 300.0);
        both.last_active = Some("sessB".to_owned());
        let tile = above_all_tile(&both, geometry).unwrap();
        assert_eq!(tile.frame, expected.frame);
        assert!(
            tile.pixmap.data() == expected.pixmap.data(),
            "another session's cursor was painted"
        );
    }

    #[test]
    fn removal_through_the_adapter_releases_only_that_arrival_waiter() {
        let mut map = empty_map();
        assert_eq!(
            apply_msg(
                &mut map,
                OverlayMsg::Cmd(KeyedOverlayCommand {
                    key: "sessA".to_owned(),
                    cmd: OverlayCommand::SetEnabled(true),
                }),
            )
            .as_deref(),
            Some("sessA")
        );
        assert_eq!(
            apply_msg(&mut map, OverlayMsg::Remove("sessA".to_owned())),
            None
        );
        assert!(!map.cursors.contains_key("sessA"));
    }

    #[test]
    fn resting_cursor_floats_until_idle_hide_and_never_hide_parks() {
        let mut map = empty_map();
        let cursor = placed(&mut map, "sessA");
        cursor.core.motion.idle_hide_ms = 20_000.0;
        // With `cursor.float` off the cursor rests still; the default floats.
        cursor.core.options_override = Some(cursor_overlay::CursorOptions::NONE);
        assert!(!cursor.core.has_resting_motion());
        cursor.core.options_override = Some(cursor_overlay::CursorOptions::default());
        assert!(cursor.core.has_resting_motion());
        assert!(map.needs_frame_tick());

        let cursor = map.cursors.get_mut("sessA").unwrap();
        cursor.core.motion.idle_hide_ms = 0.0;
        assert!(!map.needs_frame_tick(), "a never-hiding cursor rests still");
    }

    #[test]
    fn reduced_motion_countdown_keeps_macos_frames() {
        let mut map = empty_map();
        let cursor = placed(&mut map, "sessA");
        cursor.core.visual.reduced_motion = cursor_overlay::ReducedMotion::On;
        cursor.core.motion.idle_hide_ms = 20_000.0;
        // The macOS loop has no idle deadline, so the opaque countdown ticks.
        assert!(!cursor.core.needs_frame_tick());
        assert!(cursor.needs_frame_tick());

        cursor.core.motion.idle_hide_ms = 0.0;
        assert!(!cursor.needs_frame_tick());
        // A retired focus-rect command draws nothing and keeps no frames alive.
        cursor.core.options_override = Some(cursor_overlay::CursorOptions::NONE);
        cursor.apply_command(OverlayCommand::ShowFocusRect(Some([0.0, 0.0, 10.0, 10.0])));
        assert!(!cursor.needs_frame_tick());

        cursor.core.idle_alpha = 0.0;
        assert!(!map.needs_frame_tick(), "a fully hidden cursor must park");
    }

    #[test]
    fn per_key_arrival_isolation() {
        // Two concurrent waiters keyed A and B; firing A must not cancel B.
        // This mirrors the ARRIVAL_TX HashMap logic in isolation (no statics).
        let mut waiters: HashMap<CursorKey, tokio::sync::oneshot::Sender<()>> = HashMap::new();
        let (txa, mut rxa) = tokio::sync::oneshot::channel::<()>();
        let (txb, mut rxb) = tokio::sync::oneshot::channel::<()>();
        waiters.insert("A".to_owned(), txa);
        waiters.insert("B".to_owned(), txb);

        // Fire A's arrival.
        if let Some(tx) = waiters.remove("A") {
            let _ = tx.send(());
        }
        // A resolved, B still pending.
        assert!(matches!(rxa.try_recv(), Ok(())));
        assert!(matches!(
            rxb.try_recv(),
            Err(tokio::sync::oneshot::error::TryRecvError::Empty)
        ));
    }
}
