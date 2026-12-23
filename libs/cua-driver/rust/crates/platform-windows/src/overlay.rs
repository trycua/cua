// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Win32 agent-cursor overlay — transparent, click-through layered window.
//!
//! Design:
//!
//! - Extended style: `WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW`
//! - Spans the virtual screen (all monitors).
//! - Render loop: dedicated STA thread, ~125 Hz (8ms timer via `SetTimer`).
//! - Pixel pipeline: `tiny-skia` → BGRA DIB → `UpdateLayeredWindow` per-pixel alpha.
//! - Z-ordering: every 80ms call `SetWindowPos` to stay just above the pinned target.
//! - Idle-hide: fade out over 180ms once `idle_hide_ms` has elapsed with no activity.
//!
//! ## Per-session cursors (2026-06 port from platform-macos #1779)
//!
//! Before this, the overlay was a process-wide singleton (one `RenderState`),
//! so concurrent MCP sessions clobbered each other last-writer-wins → one
//! shared cursor. It now keeps the shared keyed [`cursor_overlay::RenderMap`]:
//! each declared `session` owns its own cursor with its own visual state, and
//! the ~125 Hz tick composites them all into the single layered window in the
//! map's stable insertion (z) order. The lifecycle (lazy create, `session_end`
//! removal, resurrection tombstone, revival, default guard, sentinel seed) and
//! the frame-tick predicate live in `cursor_overlay` so every platform behaves
//! identically; this adapter adds per-key arrival waiters and Win32 plumbing.
//!
//! ## Cross-platform note (2026-05 dedup audit)
//!
//! Animation state + render pipeline live in `cursor_overlay::render_state`
//! (`RenderStateCore`, `tick_motion`, `apply_command_base`, `paint_cursor`).
//! What stays here is purely the Win32 window plumbing: message loop,
//! UpdateLayeredWindow paint, virtual-screen offset, z-order maintenance.

#![allow(non_snake_case, non_upper_case_globals)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Instant;

use cua_driver_core::agent_cursor::{
    overlay_unavailable_from_try_send, OverlayHostTracker, OverlayUnavailableReason,
    DEFAULT_OVERLAY_STARTUP_TIMEOUT,
};
use cua_driver_core::cursor_hook::{self, CursorHookEvent};

#[cfg(target_os = "windows")]
use cursor_overlay::SurfaceFit;
use cursor_overlay::{
    CursorConfig, CursorKey, KeyedOverlayCommand, MotionConfig, MsgOutcome, OverlayCommand,
    OverlayMsg, RenderEntry, RenderStateCore, ScreenFrame, SurfaceGeometry, ZOrderEnforcer,
};

// ── Global channel ────────────────────────────────────────────────────────

static CMD_TX: OnceLock<std::sync::mpsc::SyncSender<OverlayMsg>> = OnceLock::new();
static CMD_RX_CELL: Mutex<Option<std::sync::mpsc::Receiver<OverlayMsg>>> = Mutex::new(None);
static RENDER: Mutex<Option<RenderMap>> = Mutex::new(None);
static OVERLAY_HOST: OverlayHostTracker = OverlayHostTracker::new();

// ── Arrival-signal channels (one waiter slot per cursor key) ──────────────
//
// Each session's `animate_cursor_to` registers an arrival oneshot keyed by its
// own cursor key. A new animation only supersedes the SAME key's prior waiter,
// so concurrent sessions never cross-cancel each other's arrivals. Mirrors
// macOS so click handlers can `.await` until the cursor visually lands before
// dispatching the actual UIA / PostMessage action.
static ARRIVAL_TX: Mutex<Option<HashMap<CursorKey, tokio::sync::oneshot::Sender<()>>>> =
    Mutex::new(None);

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

// ── Per-monitor DPI scaling ───────────────────────────────────────────────
//
// The overlay thread enters `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` via
// `dpi::owned_thread`, so every Win32 coordinate (`GetSystemMetrics`,
// `GetMonitorInfoW`, `GetCursorPos`, `UpdateLayeredWindowIndirect`) and every
// cursor command (`core.pos`, `ClickPulse`, `target`) is in physical
// virtual-screen pixels. Each monitor can still run at a different display
// scale (e.g. 125% laptop next to 100% external monitor), so we cache each
// monitor's physical rectangle and effective DPI (`GetDpiForMonitor` / 96) and
// scale each cursor's artwork, effects, badge, dirty rect, and hover area
// independently while keeping `coord_scale = 1.0`.

/// Baseline Win32 DPI corresponding to 100% display scaling.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const USER_DEFAULT_SCREEN_DPI: u32 = 96;

/// Upper bound on resolved display scale (Windows Settings allows up to 500% /
/// 480 DPI; 800% leaves headroom while preventing dirty-rect overflow or huge
/// glyph allocations from malformed DPI values).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const MAX_DPI_SCALE: f32 = 8.0;

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn clamp_scale(scale: f32) -> f32 {
    if scale.is_finite() {
        scale.clamp(1.0, MAX_DPI_SCALE)
    } else {
        1.0
    }
}

/// Convert a Win32 DPI value (`96` = 100%) to a display scale factor.
/// Zero and below-baseline values return `1.0`.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn dpi_to_scale(dpi: u32) -> f32 {
    if dpi <= USER_DEFAULT_SCREEN_DPI {
        1.0
    } else {
        clamp_scale(dpi as f32 / USER_DEFAULT_SCREEN_DPI as f32)
    }
}

/// One monitor's half-open physical rectangle `[left, right) × [top, bottom)`
/// paired with its effective DPI scale factor (`dpi / 96.0`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
struct MonitorDpi {
    left: i32,
    top: i32,
    right: i32,
    bottom: i32,
    scale: f32,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl MonitorDpi {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    /// Squared Euclidean distance from `(x, y)` to the nearest pixel inside
    /// this monitor (`0` when contained), or `None` for degenerate rects.
    fn distance_sq(&self, x: i32, y: i32) -> Option<i128> {
        if self.right <= self.left || self.bottom <= self.top {
            return None;
        }
        let cx = i128::from(x).clamp(i128::from(self.left), i128::from(self.right) - 1);
        let cy = i128::from(y).clamp(i128::from(self.top), i128::from(self.bottom) - 1);
        let dx = i128::from(x) - cx;
        let dy = i128::from(y) - cy;
        Some(dx * dx + dy * dy)
    }
}

/// Resolve the display scale factor at physical virtual-screen point `(x, y)`,
/// matching `MonitorFromPoint(..., MONITOR_DEFAULTTONEAREST)`: half-open
/// containment first, then the nearest monitor for dead-space or out-of-bounds
/// points, and `fallback_scale` when no valid monitor is available.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn scale_for_point(monitors: &[MonitorDpi], x: f64, y: f64, fallback_scale: f32) -> f32 {
    let fallback = clamp_scale(fallback_scale);
    if monitors.is_empty() || !x.is_finite() || !y.is_finite() {
        return fallback;
    }
    // Floor rather than round so continuous coordinates in `[left, right)` stay
    // on the owning pixel column right up to a monitor seam.
    let px = x.floor().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let py = y.floor().clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    if let Some(monitor) = monitors.iter().find(|m| m.contains(px, py)) {
        return clamp_scale(monitor.scale);
    }
    monitors
        .iter()
        .filter_map(|m| m.distance_sq(px, py).map(|dist| (dist, m.scale)))
        .min_by_key(|(dist, _)| *dist)
        .map_or(fallback, |(_, scale)| clamp_scale(scale))
}

// ── Keyed render collection ───────────────────────────────────────────────

/// Virtual-screen geometry, per-monitor DPI table, and timing kept beside the
/// shared keyed render map (screen-global, written in `run_overlay_thread`,
/// then refitted by the WM_TIMER handler when the display layout or DPI
/// changes; see [`cursor_overlay::SurfaceFit`]).
struct WinScreen {
    /// Virtual screen bounds (physical pixels under Per-Monitor V2 DPI
    /// awareness). `virt_x/y` are subtracted from each cursor's `core.pos`
    /// when rendering so the pixmap is laid out in window-local physical
    /// pixel coordinates.
    virt_x: i32,
    virt_y: i32,
    virt_w: i32,
    virt_h: i32,
    /// Cached per-monitor physical rectangles and effective DPI scales, sorted
    /// by rect for deterministic change detection across polls.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    monitors: Vec<MonitorDpi>,
    /// Fallback scale (from `GetDpiForWindow` / `GetDpiForSystem`) when
    /// `monitors` is empty or a monitor DPI lookup fails.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fallback_scale: f32,
    /// Last WM_TIMER wall-clock stamp; used to compute real `dt` (Windows
    /// timer resolution defaults to 15ms so a hardcoded 8ms would run the
    /// animation at half speed).
    last_tick: Instant,
}

impl WinScreen {
    fn new(virt_x: i32, virt_y: i32, virt_w: i32, virt_h: i32) -> Self {
        Self {
            virt_x,
            virt_y,
            virt_w,
            virt_h,
            monitors: Vec::new(),
            fallback_scale: 1.0,
            last_tick: Instant::now(),
        }
    }

    /// The geometry the layered surface covers (physical pixels, 1:1 backing
    /// store; per-monitor DPI is applied per cursor during paint).
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fn geometry(&self) -> Option<SurfaceGeometry> {
        self.frame().map(|frame| SurfaceGeometry::new(frame, 1.0))
    }

    /// Cover `geometry`. The next composite recreates the surface at the new
    /// bounds and its first present moves and resizes the layered window.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fn refit(&mut self, geometry: SurfaceGeometry) {
        self.virt_x = geometry.frame.x.round() as i32;
        self.virt_y = geometry.frame.y.round() as i32;
        self.virt_w = geometry.frame.width.round() as i32;
        self.virt_h = geometry.frame.height.round() as i32;
    }

    /// Replace the cached per-monitor DPI table and fallback scale. Returns
    /// `true` when either changed so static cursors are repainted.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fn update_monitors(&mut self, mut monitors: Vec<MonitorDpi>, fallback_scale: f32) -> bool {
        let fallback_scale = clamp_scale(fallback_scale);
        monitors.retain(|m| m.right > m.left && m.bottom > m.top);
        for monitor in &mut monitors {
            monitor.scale = clamp_scale(monitor.scale);
        }
        monitors.sort_by_key(|m| (m.left, m.top, m.right, m.bottom));
        let monitors_changed = if monitors.is_empty() && !self.monitors.is_empty() {
            // Keep the last good table across transient empty readings during a
            // display mode switch (matching SurfaceFit).
            false
        } else if self.monitors != monitors {
            self.monitors = monitors;
            true
        } else {
            false
        };
        let fallback_changed = (self.fallback_scale - fallback_scale).abs() > f32::EPSILON;
        if fallback_changed {
            self.fallback_scale = fallback_scale;
        }
        monitors_changed || fallback_changed
    }

    /// Display scale factor at `core`'s pointer hotspot (matching the native
    /// Windows pointer, which switches scale when its hotspot crosses a seam).
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fn scale_for_cursor(&self, core: &RenderStateCore) -> f32 {
        let (tip_x, tip_y) =
            cursor_overlay::pointer_for_anchor(core.pos.0, core.pos.1, core.heading);
        scale_for_point(&self.monitors, tip_x, tip_y, self.fallback_scale)
    }

    fn frame(&self) -> Option<ScreenFrame> {
        (self.virt_w > 0 && self.virt_h > 0).then(|| {
            ScreenFrame::new(
                f64::from(self.virt_x),
                f64::from(self.virt_y),
                f64::from(self.virt_w),
                f64::from(self.virt_h),
            )
        })
    }
}

type RenderMap = cursor_overlay::RenderMap<RenderState, WinScreen>;

struct PendingCursorEvent {
    event: CursorHookEvent,
    live: Arc<AtomicBool>,
}

/// Drain one message into the shared map, releasing a removed session's
/// arrival waiter. Returns the commanded key (also recorded as the map's
/// `last_active`).
fn apply_msg(
    map: &mut RenderMap,
    msg: OverlayMsg,
    events: &mut Vec<PendingCursorEvent>,
) -> Option<CursorKey> {
    let before = match &msg {
        OverlayMsg::Cmd(command) if cursor_hook::cursor_hook_enabled() => {
            map.cursors.get(&command.key).and_then(cursor_sample)
        }
        _ => None,
    };
    let press = matches!(
        &msg,
        OverlayMsg::Cmd(KeyedOverlayCommand {
            cmd: OverlayCommand::ClickPulse { .. },
            ..
        })
    );
    let outcome = map.apply_msg(msg);
    if let MsgOutcome::Removed { key, .. } = &outcome {
        arrival_cancel(key);
        events.retain(|pending| &pending.event.cursor_id != key);
    }
    if let Some(key) = outcome.applied_key() {
        queue_cursor_event(key, &map.cursors[key], before, press, events);
    }
    outcome.applied_key().cloned()
}

/// Observe the hotspot from the applied render state, never a move's target.
fn cursor_sample(state: &RenderState) -> Option<(f64, f64, bool)> {
    if !state.core.placed {
        return None;
    }
    let (x, y) =
        cursor_overlay::pointer_for_anchor(state.core.pos.0, state.core.pos.1, state.core.heading);
    (x.is_finite() && y.is_finite()).then_some((
        x,
        y,
        state.core.pressed || state.core.click_t.is_some(),
    ))
}

fn queue_cursor_event(
    key: &str,
    state: &RenderState,
    before: Option<(f64, f64, bool)>,
    press: bool,
    events: &mut Vec<PendingCursorEvent>,
) {
    if !cursor_hook::cursor_hook_enabled()
        || !state.live.load(Ordering::Acquire)
        || !draws_cursor(key)
        || cua_driver_core::session::is_session_ended(key)
    {
        return;
    }
    if let Some((x, y, pressed)) = cursor_sample(state) {
        // Consecutive click pulses remain separate press events, even at rest.
        if press || before != Some((x, y, pressed)) {
            events.push(PendingCursorEvent {
                event: CursorHookEvent {
                    cursor_id: key.to_owned(),
                    x,
                    y,
                    pressed,
                },
                live: Arc::clone(&state.live),
            });
        }
    }
}

fn tick_cursor(
    key: &str,
    state: &mut RenderState,
    dt: f64,
    events: &mut Vec<PendingCursorEvent>,
) -> bool {
    let before = cursor_hook::cursor_hook_enabled()
        .then(|| cursor_sample(state))
        .flatten();
    let arrived = state.tick(dt);
    queue_cursor_event(key, state, before, false, events);
    arrived
}

/// Call embedders after releasing RENDER so a hook may inspect cursor state.
fn publish_cursor_events(events: Vec<PendingCursorEvent>) {
    for pending in events {
        if pending.live.load(Ordering::Acquire)
            && draws_cursor(&pending.event.cursor_id)
            && !cua_driver_core::session::is_session_ended(&pending.event.cursor_id)
        {
            cursor_hook::push_cursor_event(pending.event);
        }
    }
}

pub fn init(cfg: CursorConfig) {
    static INITIALIZED: OnceLock<()> = OnceLock::new();
    INITIALIZED.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel(4096);
        CMD_TX
            .set(tx)
            .expect("cursor overlay sender is initialized exactly once");
        *CMD_RX_CELL.lock().unwrap() = Some(rx);
        *ARRIVAL_TX.lock().unwrap() = Some(HashMap::new());
        *RENDER.lock().unwrap() = Some(RenderMap::new(cfg, WinScreen::new(0, 0, 1920, 1080)));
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

/// Send a keyed command from any thread (MCP tool, etc.). Non-blocking; drops
/// if the channel is full (old commands are less important than new ones).
///
/// Empty key = anonymous (no session declared) → no cursor; the command is
/// dropped so a cursor-less run never paints. See `tools::resolve_cursor_key`.
pub fn send_command(key: CursorKey, cmd: OverlayCommand) {
    if !draws_cursor(&key) {
        return;
    }
    if let Some(tx) = CMD_TX.get() {
        let _ = tx.try_send(OverlayMsg::Cmd(KeyedOverlayCommand { key, cmd }));
        wake_overlay();
    }
}

/// Wait for any in-flight overlay startup to settle and verify that the Win32
/// overlay renderer is live.
pub async fn ensure_ready() -> Result<(), OverlayUnavailableReason> {
    OVERLAY_HOST
        .wait_ready_async(DEFAULT_OVERLAY_STARTUP_TIMEOUT)
        .await?;
    #[cfg(target_os = "windows")]
    if OVERLAY_HWND.load(Ordering::Acquire) == 0 {
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::RendererStopped);
        return Err(OverlayUnavailableReason::RendererStopped);
    }
    Ok(())
}

/// Enable or disable `key`'s cursor only when a live overlay renderer accepts
/// the command. Updates `RENDER` alongside the queued command so an immediate
/// `get_agent_cursor_state` matches the reply instead of racing `WM_TIMER`.
pub async fn set_enabled(key: CursorKey, enabled: bool) -> Result<(), OverlayUnavailableReason> {
    if key.is_empty() {
        return Err(OverlayUnavailableReason::NotEnabledByHost);
    }
    if cua_driver_core::agent_cursor::overlay_suppressed(&key) {
        return Err(OverlayUnavailableReason::SuppressedForSession);
    }
    ensure_ready().await?;
    let result = set_enabled_with(CMD_TX.get(), &RENDER, key, enabled);
    match result {
        Ok(()) => {
            wake_overlay();
            Ok(())
        }
        Err(OverlayUnavailableReason::RendererStopped) => {
            OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::RendererStopped);
            Err(OverlayUnavailableReason::RendererStopped)
        }
        Err(reason) => Err(reason),
    }
}

fn set_enabled_with(
    sender: Option<&std::sync::mpsc::SyncSender<OverlayMsg>>,
    render: &Mutex<Option<RenderMap>>,
    key: CursorKey,
    enabled: bool,
) -> Result<(), OverlayUnavailableReason> {
    let Some(tx) = sender else {
        return Err(OverlayUnavailableReason::NotEnabledByHost);
    };
    let mut guard = render.lock().unwrap_or_else(|e| e.into_inner());
    let Some(map) = guard.as_mut() else {
        return Err(OverlayUnavailableReason::RendererStopped);
    };
    overlay_unavailable_from_try_send(tx.try_send(OverlayMsg::Cmd(KeyedOverlayCommand {
        key: key.clone(),
        cmd: OverlayCommand::SetEnabled(enabled),
    })))?;
    let _ = map.apply_command(key, OverlayCommand::SetEnabled(enabled));
    Ok(())
}

/// Kick the overlay render timer back to the ACTIVE cadence immediately so a
/// command enqueued while the loop is parked in the slow IDLE heartbeat is
/// picked up within ~8ms instead of waiting out the full idle period (issue
/// #1808). `SetTimer` may be called cross-thread for a window owned by another
/// thread, so this is safe to invoke from the MCP tool threads. No-op until the
/// overlay window exists and a no-op when already ACTIVE.
#[cfg(target_os = "windows")]
fn wake_overlay() {
    use std::sync::atomic::Ordering::Relaxed;
    if TIMER_PERIOD_MS.load(Relaxed) == TIMER_MS_ACTIVE {
        return; // already ticking at frame cadence
    }
    let hwnd_isize = OVERLAY_HWND.load(Relaxed);
    if hwnd_isize == 0 {
        return; // overlay window not created yet
    }
    // Flip the cadence flag first so a racing WM_TIMER doesn't re-park us, then
    // arm the ACTIVE-period timer. The WM_TIMER handler re-confirms the cadence
    // from render state, so an over-eager wake just costs one cheap idle tick.
    TIMER_PERIOD_MS.store(TIMER_MS_ACTIVE, Relaxed);
    // Raise the 1 ms timer resolution alongside the ACTIVE arm — this is the
    // only wake path that bypasses the WM_TIMER re-arm (it pre-stores ACTIVE,
    // so the handler's cadence flip won't fire). `timeBeginPeriod` is
    // process-global and thread-safe; the atomic in the helper keeps the
    // begin/end calls balanced across this and the render thread.
    set_timer_resolution_raised(true);
    unsafe {
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::SetTimer;
        let hwnd = HWND(hwnd_isize as *mut _);
        SetTimer(Some(hwnd), TIMER_ID, TIMER_MS_ACTIVE, None);
    }
}

#[cfg(not(target_os = "windows"))]
fn wake_overlay() {}

/// Convenience for callsites not yet threaded with a session key: drives the
/// seeded `"default"` cursor (the anonymous / one-shot identity).
pub fn send_command_default(cmd: OverlayCommand) {
    send_command("default".to_owned(), cmd);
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
        wake_overlay();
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
        wake_overlay();
    }
}

/// Read the render map, treating a poisoned or uninitialised map as absent.
fn read_render<T>(f: impl FnOnce(&RenderMap) -> T) -> Option<T> {
    RENDER.lock().ok()?.as_ref().map(f)
}

/// Returns true if the cursor for `key` is currently enabled/visible. A session
/// with no own cursor yet falls back to the seeded `"default"` cursor.
pub fn is_enabled(key: &str) -> bool {
    read_render(|map| map.is_enabled(key)).unwrap_or(false)
}

/// Truthful render acknowledgement for lifecycle inspection. Unlike
/// [`is_enabled`], this checks the exact session key and never falls back to
/// the seeded default cursor.
pub fn is_visible_for_session(key: &str) -> bool {
    RENDER
        .lock()
        .ok()
        .and_then(|guard| {
            guard
                .as_ref()
                .and_then(|map| map.cursors.get(key))
                .map(|rs| rs.core.cfg.enabled && rs.core.is_revealed())
        })
        .unwrap_or(false)
}

/// Snapshot the current motion config for `key`, falling back to the
/// `"default"` cursor's motion when that key has no own entry yet.
pub fn current_motion(key: &str) -> MotionConfig {
    read_render(|map| map.motion(key)).unwrap_or_default()
}

pub fn current_show_session_label(key: &str) -> bool {
    read_render(|map| map.show_session_label(key)).unwrap_or(true)
}

pub fn current_theme_state(key: &str) -> Option<cursor_overlay::CursorThemeState> {
    read_render(|map| map.theme_state(key)).flatten()
}

/// Current screen position, or `None` for an absent or unplaced cursor.
pub fn current_position(key: &str) -> Option<(f64, f64)> {
    read_render(|map| map.placed_position(key)).flatten()
}

/// Clicks can place the cursor without updating the move registry. Use the
/// applied hotspot, including during a glide, once this session's cursor is
/// placed. Until then use the registry: a first keyboard action records its
/// point there before the overlay thread applies the queued snap.
pub(crate) fn session_hotspot(key: &str, remembered: Option<(f64, f64)>) -> Option<(f64, f64)> {
    read_render(|map| session_hotspot_in(map, key, remembered)).unwrap_or(remembered)
}

fn session_hotspot_in(
    map: &RenderMap,
    key: &str,
    remembered: Option<(f64, f64)>,
) -> Option<(f64, f64)> {
    map.cursors
        .get(key)
        .and_then(cursor_sample)
        .map(|(x, y, _)| (x, y))
        .or(remembered)
}

/// Seed a brand-new (sentinel-positioned) cursor at an on-screen start point
/// offset up-left of `(target_x, target_y)` so the immediately-following
/// `MoveTo` glides INTO the target instead of silently snapping. No-op when the
/// cursor is already on-screen or its session already ended. Returns true if a
/// seed was applied. Mirrors `platform_macos::cursor::overlay::seed_start_*`.
fn seed_start_if_unplaced(key: &CursorKey, target_x: f64, target_y: f64) -> bool {
    let mut guard = RENDER.lock().unwrap();
    let Some(map) = guard.as_mut() else {
        return false;
    };
    let frame = map.platform.frame();
    map.seed_start_if_unplaced(key, target_x, target_y, frame)
}

/// Animate the overlay cursor for `key` to `(x, y)` and suspend until the
/// planned path completes (the spring-settle phase that follows is allowed to
/// keep running — we only wait for the visible glide to land).
///
/// Returns immediately (no animation, no wait) when:
/// - the key is empty (anonymous run → no cursor), or
/// - the cursor for `key` is disabled.
///
/// A brand-new cursor still at the off-screen sentinel is first seeded
/// on-screen via [`seed_start_if_unplaced`] so its FIRST action glides in.
/// Mirrors `platform_macos::cursor::overlay::animate_cursor_to`.
pub async fn animate_cursor_to(key: CursorKey, x: f64, y: f64) {
    animate_cursor_to_target(key, x, y, None).await;
}

/// Enqueue a cursor glide toward `(x, y)` without stalling the calling action.
///
/// The Win32 overlay thread animates and smoothly retargets the trajectory
/// concurrently, adapting duration to rapid interaction cadences so input
/// dispatch never waits on visual arrival.
pub async fn animate_cursor_to_target(key: CursorKey, x: f64, y: f64, target: Option<[f64; 4]>) {
    if key.is_empty() {
        return;
    }
    // Seed a sentinel cursor on-screen so the MoveTo below glides instead of
    // being short-circuited.
    seed_start_if_unplaced(&key, x, y);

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

    send_command(
        key,
        OverlayCommand::MoveTo {
            x,
            y,
            // Arrive pointing upper-left (45°) — same convention as macOS /
            // Swift reference (`endAngleDegrees: 45`).
            end_heading_radians: std::f64::consts::FRAC_PI_4,
            target,
        },
    );
}

#[cfg(test)]
const ARRIVAL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);

#[cfg(test)]
async fn await_arrival(mut rx: tokio::sync::oneshot::Receiver<()>) -> bool {
    let limit = cua_driver_core::step_pacing::glide_wait_limit(ARRIVAL_TIMEOUT);
    if limit.is_zero() {
        return rx.try_recv().is_ok();
    }
    tokio::time::timeout(limit, rx).await.is_ok()
}

struct WinOverlayThreadCleanup;

impl Drop for WinOverlayThreadCleanup {
    fn drop(&mut self) {
        OVERLAY_HWND.store(0, Ordering::Release);
        drop(CMD_RX_WIN.lock().ok().and_then(|mut guard| guard.take()));
        if let Ok(mut guard) = RENDER.lock() {
            *guard = None;
        }
        if let Ok(mut guard) = ARRIVAL_TX.lock() {
            if let Some(map) = guard.as_mut() {
                map.clear();
            }
        }
        #[cfg(target_os = "windows")]
        set_timer_resolution_raised(false);
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::RendererStopped);
    }
}

/// Spin up the overlay on a dedicated thread (STA for Win32 message loop).
/// This is a non-blocking call — the overlay runs on its own thread.
pub fn run_on_thread() {
    let rx = match CMD_RX_CELL.lock().unwrap().take() {
        Some(r) => r,
        None => return, // init() not called or run_on_thread() already started
    };

    let cfg = {
        let guard = RENDER.lock().unwrap();
        match &*guard {
            Some(m) => m.template.clone(),
            None => {
                OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::NotEnabledByHost);
                return;
            }
        }
    };

    if !cfg.enabled {
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::NotEnabledByHost);
        return;
    }

    OVERLAY_HOST.mark_starting();
    let work = move || run_overlay_thread(cfg, rx);
    #[cfg(target_os = "windows")]
    let work = crate::dpi::owned_thread(work);
    if let Err(error) = std::thread::Builder::new()
        .name("cua-overlay-win".into())
        .spawn(move || {
            let _cleanup = WinOverlayThreadCleanup;
            // Windows message loops must run on the same thread that created the window.
            #[cfg(target_os = "windows")]
            if let Err(error) = work() {
                tracing::error!("Windows overlay thread refused: {error}");
                OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::InitializationFailed);
            }
            #[cfg(not(target_os = "windows"))]
            {
                work();
                OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::InitializationFailed);
            }
        })
    {
        tracing::error!("Windows overlay: failed to spawn overlay thread: {error}");
        if let Ok(mut guard) = RENDER.lock() {
            *guard = None;
        }
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::SpawnFailed);
    }
}

// ── Animation / render state ──────────────────────────────────────────────
//
// The platform-agnostic fields + tick + apply_command + render pipeline live
// in `cursor_overlay::render_state`. What stays here is just the per-cursor
// wrapper; the virtual-screen geometry + dt stamp live in `WinScreen`.

struct RenderState {
    core: RenderStateCore,
    live: Arc<AtomicBool>,
    _session_end_hook: Option<cua_driver_core::session::SessionEndHookRegistration>,
}

impl Drop for RenderState {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

impl RenderEntry for RenderState {
    fn from_config(cfg: CursorConfig) -> Self {
        let live = Arc::new(AtomicBool::new(true));
        let key = cfg.cursor_id.clone();
        let session_end_hook = (!key.is_empty() && key != "default").then(|| {
            let ended = Arc::clone(&live);
            let session = key.clone();
            // End callbacks do not acquire RENDER. The entry owns this hook,
            // and queued samples retain only its lifetime flag after removal.
            cua_driver_core::session::register_scoped_session_end_hook(move |key| {
                if key == session {
                    ended.store(false, Ordering::Release);
                }
            })
        });
        // Register before checking lifecycle so an end cannot escape both.
        // Retired runtime keys have no live record after tombstones are freed;
        // queued commands must not create a new publication lifetime for them.
        let active = if key.starts_with("__cua_runtime_") {
            cua_driver_core::session::list_session_snapshots_with_prefix(
                &key,
                cua_driver_core::session::DEFAULT_SESSION_IDLE_TTL,
            )
            .iter()
            .any(|session| session.runtime_id == key && !session.ending)
        } else {
            !cua_driver_core::session::is_session_ended(&key)
        };
        if !active {
            live.store(false, Ordering::Release);
        }
        RenderState {
            core: RenderStateCore::new(cfg),
            live,
            _session_end_hook: session_end_hook,
        }
    }

    fn core(&self) -> &RenderStateCore {
        &self.core
    }

    fn core_mut(&mut self) -> &mut RenderStateCore {
        &mut self.core
    }

    fn apply_command(&mut self, cmd: OverlayCommand) -> bool {
        // Windows uses the non-sentinel-snap behaviour for both MoveTo and
        // ClickPulse: every command updates `self.pos` unconditionally.
        // `ShowFocusRect` is not rendered on Windows — `apply_command_base`
        // returns `false` for it and we silently drop it here.
        self.core.apply_command_base(cmd, false, false)
    }

    // `tick` (arrival on path end) and `needs_frame_tick` use the shared
    // defaults. The shared predicate keeps a revealed cursor with resting
    // motion (the float bob) at the ACTIVE cadence, and parks a reduced-motion
    // cursor through its constant-alpha idle-hide countdown; that countdown is
    // advanced by [`RenderState::in_idle_countdown`] at the slow IDLE cadence.
}

impl RenderState {
    /// True while the cursor rests on-screen at full alpha with idle-hide
    /// pending: pixels are static (alpha pinned at 1.0) but `idle_secs` must
    /// keep accruing wall-clock time so the fade still starts on schedule.
    /// Ticked at the slow IDLE cadence; see the `real_dt` catch-up in the
    /// WM_TIMER handler, which compensates for the 0.05 s motion-dt clamp.
    #[cfg_attr(not(target_os = "windows"), allow(dead_code))]
    fn in_idle_countdown(&self) -> bool {
        self.core.trajectory.is_none()
            && self.core.click_t.is_none()
            && self.core.click_age.is_none()
            && self.core.motion.idle_hide_ms > 0.0
            && self.core.visible
            && self.core.placed
            && self.core.idle_alpha >= 1.0
    }
}

// ── Win32 message-loop thread ─────────────────────────────────────────────

#[cfg(target_os = "windows")]
const NON_RUDE_HWND_PROP: windows::core::PCWSTR = windows::core::w!("NonRudeHWND");

/// Ask Explorer to exclude the virtual-screen overlay from full-screen
/// detection so it doesn't suppress notifications or demote the taskbar.
#[cfg(target_os = "windows")]
unsafe fn mark_non_rude_hwnd(hwnd: windows::Win32::Foundation::HWND) {
    use windows::Win32::Foundation::HANDLE;
    use windows::Win32::UI::WindowsAndMessaging::SetPropW;
    let marker = HANDLE(std::ptr::without_provenance_mut(1));
    if let Err(error) = SetPropW(hwnd, NON_RUDE_HWND_PROP, Some(marker)) {
        tracing::warn!("Win32 overlay: could not set NonRudeHWND: {error}");
    }
}

#[cfg(target_os = "windows")]
fn run_overlay_thread(cfg: CursorConfig, rx: std::sync::mpsc::Receiver<OverlayMsg>) {
    use windows::core::PCWSTR;
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::WindowsAndMessaging::*;

    // NOTE: the 1 ms multimedia timer resolution (`timeBeginPeriod`) is NOT
    // raised unconditionally here any more — it is scoped to the ACTIVE
    // render cadence via `set_timer_resolution_raised` so an idle daemon no
    // longer holds the global resolution at 1 ms for its whole lifetime
    // (it raises system-wide timer-interrupt/wakeup rates and power draw).

    // Collect virtual screen bounds (all monitors).
    let virt_x = unsafe { GetSystemMetrics(SM_XVIRTUALSCREEN) };
    let virt_y = unsafe { GetSystemMetrics(SM_YVIRTUALSCREEN) };
    let virt_w = unsafe { GetSystemMetrics(SM_CXVIRTUALSCREEN) };
    let virt_h = unsafe { GetSystemMetrics(SM_CYVIRTUALSCREEN) };
    if virt_w <= 0 || virt_h <= 0 {
        tracing::error!("Win32 overlay: virtual screen has non-positive size ({virt_w}x{virt_h})");
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::NoDisplay);
        return;
    }

    // Update render map with virtual screen bounds.
    {
        let mut guard = RENDER.lock().unwrap();
        if let Some(map) = guard.as_mut() {
            map.platform = WinScreen::new(virt_x, virt_y, virt_w, virt_h);
            let applied = map.platform.geometry();
            SURFACE_FIT.with(|fit| *fit.borrow_mut() = SurfaceFit::new(applied));
        }
    }

    // Register window class. Class + title use the `Cua.` namespace.
    let class_name_w: Vec<u16> = "Cua.AgentCursorOverlay\0".encode_utf16().collect();
    let title_w: Vec<u16> = format!("Cua.AgentCursorOverlay.{}\0", cfg.cursor_id)
        .encode_utf16()
        .collect();

    let hinstance = unsafe { GetModuleHandleW(PCWSTR::null()).unwrap_or_default() };

    let wc = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(wnd_proc),
        hInstance: hinstance.into(),
        lpszClassName: PCWSTR(class_name_w.as_ptr()),
        ..Default::default()
    };
    unsafe {
        RegisterClassExW(&wc);
    } // ignore error if already registered

    // WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW
    let ex_style = WS_EX_TRANSPARENT | WS_EX_LAYERED | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW;
    let style = WS_POPUP;

    let hwnd = unsafe {
        CreateWindowExW(
            ex_style,
            PCWSTR(class_name_w.as_ptr()),
            PCWSTR(title_w.as_ptr()),
            style,
            virt_x,
            virt_y,
            virt_w,
            virt_h,
            None,
            None,
            Some(hinstance.into()),
            None,
        )
    };

    if hwnd.is_err() {
        tracing::error!("Win32 overlay: CreateWindowExW failed");
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::InitializationFailed);
        return;
    }
    let hwnd = hwnd.unwrap();

    // Seed the per-monitor DPI table once the overlay HWND exists so
    // `GetDpiForWindow` provides the fallback scale for the very first frame.
    {
        let fallback_scale = window_dpi_scale(Some(hwnd));
        let monitors = enumerate_monitor_dpis(fallback_scale);
        let mut guard = RENDER.lock().unwrap();
        if let Some(map) = guard.as_mut() {
            map.platform.update_monitors(monitors, fallback_scale);
        }
    }

    // Explorer can classify the window as soon as it becomes visible.
    unsafe {
        mark_non_rude_hwnd(hwnd);
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
    }

    // Arm the render timer in the ACTIVE cadence (~125 Hz) so the very first
    // frames (seed glide / startup) are smooth. The WM_TIMER handler drops it
    // to the slow IDLE cadence as soon as every cursor goes quiescent and
    // re-arms ACTIVE the instant a command arrives (issue #1808).
    let timer = unsafe { SetTimer(Some(hwnd), TIMER_ID, TIMER_MS_ACTIVE, None) };
    if timer == 0 {
        tracing::error!("Win32 overlay: SetTimer failed");
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        OVERLAY_HOST.mark_unavailable(OverlayUnavailableReason::InitializationFailed);
        return;
    }
    TIMER_PERIOD_MS.store(TIMER_MS_ACTIVE, std::sync::atomic::Ordering::Relaxed);
    // Timer starts ACTIVE, so the 1 ms resolution is needed until the first
    // quiescent tick parks the loop (and lowers it again).
    set_timer_resolution_raised(true);

    // Store hwnd and rx globally for the wnd_proc callback.
    OVERLAY_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::Release);
    *CMD_RX_WIN.lock().unwrap() = Some(rx);
    LAST_ZTICK.store(0, std::sync::atomic::Ordering::Relaxed);
    let _ = Z_ORDER.set(WinZOrderEnforcer {
        hwnd_isize: hwnd.0 as isize,
    });
    cursor_hook::declare_cursor_hook_emitter();
    OVERLAY_HOST.mark_running();

    // Standard Win32 message loop.
    let mut msg = MSG::default();
    unsafe {
        while GetMessageW(&mut msg, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Message loop ended (WM_DESTROY): release the raised timer resolution
    // if the loop went down while still at the ACTIVE cadence.
    OVERLAY_HWND.store(0, std::sync::atomic::Ordering::Release);
    set_timer_resolution_raised(false);
}

#[cfg(not(target_os = "windows"))]
fn run_overlay_thread(_cfg: CursorConfig, _rx: std::sync::mpsc::Receiver<OverlayMsg>) {
    // No-op on non-Windows targets (cross-compile guard).
}

// ── Win32 globals (only used on Windows) ─────────────────────────────────

static OVERLAY_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
static CMD_RX_WIN: Mutex<Option<std::sync::mpsc::Receiver<OverlayMsg>>> = Mutex::new(None);
static LAST_ZTICK: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Pin target (0 = none) the overlay's z-slot was last asserted for.
static LAST_PIN_WID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static Z_ORDER: OnceLock<WinZOrderEnforcer> = OnceLock::new();

// ── Scoped multimedia timer resolution ────────────────────────────────────
//
// `timeBeginPeriod(1)` raises the GLOBAL Windows timer resolution to 1 ms —
// more timer interrupts and CPU wakeups machine-wide. The overlay only needs
// it while WM_TIMER runs at the 8 ms ACTIVE cadence, so it is raised on the
// IDLE→ACTIVE flip and released on ACTIVE→IDLE instead of being held for the
// daemon's whole lifetime (the old behaviour leaked it: `timeBeginPeriod` at
// thread start with no `timeEndPeriod` anywhere).
/// Tracks whether we currently hold a `timeBeginPeriod(1)` request. The lock
/// covers both the state transition and the WinMM call: an atomic swap alone
/// permits `timeEndPeriod` on one thread to overtake a delayed
/// `timeBeginPeriod` on another, leaving the process raised while the flag
/// says it is not.
static TIMER_RES_RAISED: Mutex<bool> = Mutex::new(false);

#[cfg(target_os = "windows")]
fn set_timer_resolution_raised(raise: bool) {
    use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
    let mut raised = TIMER_RES_RAISED
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *raised == raise {
        return;
    }
    unsafe {
        if raise {
            let _ = timeBeginPeriod(1);
        } else {
            let _ = timeEndPeriod(1);
        }
    }
    *raised = raise;
}

#[cfg(not(target_os = "windows"))]
fn set_timer_resolution_raised(_raise: bool) {}

// ── Dirty-rect render surface ─────────────────────────────────────────────
//
// The composite path used to rebuild everything per frame: allocate + zero a
// full virtual-screen RGBA pixmap (~28 MB on a large desktop), create a full
// DIB section, swizzle EVERY pixel RGBA→BGRA, `UpdateLayeredWindow` the whole
// surface, then free it all — ~52 ms/frame measured, which saturated a core
// whenever the loop ran at frame cadence. Cursors only ever touch a tiny
// region, so the surface is now persistent and only the union of last frame's
// and this frame's cursor bounds is cleared, repainted, swizzled, and pushed
// via `UpdateLayeredWindowIndirect(prcDirty)`. The surface is freed whenever
// the loop parks at the IDLE cadence (the DWM keeps its own copy of the
// layered surface), so idle memory returns to baseline.

/// Half-open pixel rect `[x0, x1) × [y0, y1)` in overlay-window-local
/// coordinates.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
#[derive(Clone, Copy, Debug, PartialEq)]
struct DirtyRect {
    x0: i32,
    y0: i32,
    x1: i32,
    y1: i32,
}

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
impl DirtyRect {
    fn union(a: Option<DirtyRect>, b: Option<DirtyRect>) -> Option<DirtyRect> {
        match (a, b) {
            (Some(a), Some(b)) => Some(DirtyRect {
                x0: a.x0.min(b.x0),
                y0: a.y0.min(b.y0),
                x1: a.x1.max(b.x1),
                y1: a.y1.max(b.y1),
            }),
            (r, None) | (None, r) => r,
        }
    }

    /// Clamp to `[0, w) × [0, h)`; `None` if nothing remains.
    fn clamped(self, w: i32, h: i32) -> Option<DirtyRect> {
        let r = DirtyRect {
            x0: self.x0.max(0),
            y0: self.y0.max(0),
            x1: self.x1.min(w),
            y1: self.y1.min(h),
        };
        (r.x1 > r.x0 && r.y1 > r.y0).then_some(r)
    }
}

/// Conservative 1× half-extent for the checked-in theme plus the session badge.
/// The badge is up to 188 px wide and clamps independently at display edges,
/// so a cursor at an edge can have badge pixels almost 188 px to one side.
/// Custom themes use a full-surface dirty rect because their bounded artifact
/// coordinates can legitimately extend beyond this default-theme envelope.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
const CURSOR_PAD: i32 = cursor_overlay::session_badge::BADGE_MAX_WIDTH as i32 + 12;

/// Half-extent in physical pixels around `core.pos` for a cursor rendered at
/// `scale`. At `1.0` this equals [`CURSOR_PAD`]; above `1.0` it scales the base
/// envelope and covers the extra `POINTER_ANCHOR_OFFSET` shift between
/// `core.pos` and the scaled badge anchor.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn cursor_pad_for_scale(scale: f32) -> i32 {
    let scale = clamp_scale(scale);
    if (scale - 1.0).abs() <= f32::EPSILON {
        CURSOR_PAD
    } else {
        (CURSOR_PAD as f32 * scale + cursor_overlay::POINTER_ANCHOR_OFFSET as f32 * scale).ceil()
            as i32
    }
}

/// Window-local region one cursor paints this frame at display scale `scale`:
/// the scaled cursor/badge envelope plus the exact edge-clamped badge rect and
/// its motion effects (trail, glow, magnet target glow, click ripple), which
/// `paint_cursor_with_scales` draws into the same surface and which can reach
/// far past `CURSOR_PAD`. `composite_dirty` keeps this frame's union in
/// `PREV_DIRTY`, so the next frame clears and re-presents the area an effect
/// covered after it shrinks, moves to a lower-DPI monitor, or ends. `None` when
/// the cursor paints nothing.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn cursor_dirty_rect(
    core: &RenderStateCore,
    virt_x: i32,
    virt_y: i32,
    w: i32,
    h: i32,
    scale: f32,
) -> Option<DirtyRect> {
    // Mirrors paint_cursor_with_scales's own visibility early-return.
    if !core.is_revealed()
        || core.pinned_target_off_workspace
        || w <= 0
        || h <= 0
        || !core.pos.0.is_finite()
        || !core.pos.1.is_finite()
    {
        return None;
    }
    let scale = clamp_scale(scale);
    let custom_theme = core
        .theme
        .as_deref()
        .is_some_and(|theme| theme.id != cursor_overlay::DEFAULT_THEME_ID);
    if custom_theme {
        return DirtyRect {
            x0: 0,
            y0: 0,
            x1: w,
            y1: h,
        }
        .clamped(w, h);
    }
    let cx = (core.pos.0 - f64::from(virt_x))
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let cy = (core.pos.1 - f64::from(virt_y))
        .round()
        .clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32;
    let pad = cursor_pad_for_scale(scale);
    let cursor = DirtyRect {
        x0: cx.saturating_sub(pad),
        y0: cy.saturating_sub(pad),
        x1: cx.saturating_add(pad),
        y1: cy.saturating_add(pad),
    }
    .clamped(w, h);
    // Include the exact edge-clamped session badge plus its diffuse glow,
    // drop-shadow offset, and outline stroke so a cursor parked near a surface
    // edge leaves no stale pixels behind at any DPI scale.
    let (ax, ay) = core.visual_anchor(scale);
    let badge = cursor_overlay::session_badge_layout(core.session_badge_input(
        (
            (ax - f64::from(virt_x)) as f32,
            (ay - f64::from(virt_y)) as f32,
        ),
        scale,
        Some((w as f32, h as f32)),
    ))
    .and_then(|layout| {
        let glow = (cursor_overlay::session_badge_extents().above + 3.0) * scale;
        let r = layout.rect;
        DirtyRect {
            x0: (r.left() - glow).floor() as i32,
            y0: (r.top() - glow).floor() as i32,
            x1: (r.right() + glow).ceil() as i32,
            y1: (r.bottom() + glow).ceil() as i32,
        }
        .clamped(w, h)
    });
    let effect = core
        .effect_bounds_with_scale(scale)
        .and_then(|rect| effect_dirty_rect(rect, virt_x, virt_y, w, h));
    DirtyRect::union(DirtyRect::union(cursor, badge), effect)
}

/// Convert a global `[x, y, w, h]` effect rect to a clamped window-local
/// dirty rect, applying the same virtual-screen origin offset `paint_cursor`
/// uses, with a pixel of antialiasing slack.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn effect_dirty_rect(
    [x, y, ew, eh]: [f64; 4],
    virt_x: i32,
    virt_y: i32,
    w: i32,
    h: i32,
) -> Option<DirtyRect> {
    if !(x.is_finite() && y.is_finite() && ew.is_finite() && eh.is_finite())
        || ew <= 0.0
        || eh <= 0.0
    {
        return None;
    }
    // Clamp in f64 before the cast so a far off-screen rect cannot saturate.
    let local_x = |v: f64| (v - f64::from(virt_x)).clamp(-1.0, f64::from(w) + 1.0);
    let local_y = |v: f64| (v - f64::from(virt_y)).clamp(-1.0, f64::from(h) + 1.0);
    DirtyRect {
        x0: local_x(x).floor() as i32 - 1,
        y0: local_y(y).floor() as i32 - 1,
        x1: local_x(x + ew).ceil() as i32 + 1,
        y1: local_y(y + eh).ceil() as i32 + 1,
    }
    .clamped(w, h)
}

#[cfg(target_os = "windows")]
struct WinSurface {
    pixmap: tiny_skia::Pixmap,
    /// Memory DC with the DIB selected, stored as isize (HDC is !Send).
    hdc_mem: isize,
    /// The DIB section bitmap handle.
    hbmp: isize,
    /// Pointer to the DIB's BGRA pixel bits (owned by the DIB section).
    bits: *mut u8,
    w: i32,
    h: i32,
    virt_x: i32,
    virt_y: i32,
}

#[cfg(target_os = "windows")]
impl WinSurface {
    unsafe fn create(virt_x: i32, virt_y: i32, w: i32, h: i32) -> Option<WinSurface> {
        use windows::Win32::Graphics::Gdi::*;

        let pixmap = tiny_skia::Pixmap::new(w.max(1) as u32, h.max(1) as u32)?;
        let hdc_screen = GetDC(None);
        let hdc_mem = CreateCompatibleDC(Some(hdc_screen));
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h, // negative = top-down
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits_ptr = std::ptr::null_mut::<std::ffi::c_void>();
        let hbmp = CreateDIBSection(Some(hdc_mem), &bmi, DIB_RGB_COLORS, &mut bits_ptr, None, 0);
        ReleaseDC(None, hdc_screen);
        let Ok(hbmp) = hbmp else {
            let _ = DeleteDC(hdc_mem);
            return None;
        };
        if bits_ptr.is_null() {
            let _ = DeleteObject(hbmp.into());
            let _ = DeleteDC(hdc_mem);
            return None;
        }
        SelectObject(hdc_mem, hbmp.into());
        Some(WinSurface {
            pixmap,
            hdc_mem: hdc_mem.0 as isize,
            hbmp: hbmp.0 as isize,
            bits: bits_ptr as *mut u8,
            w,
            h,
            virt_x,
            virt_y,
        })
    }

    /// Copy the pixels inside `r` from the pixmap (premultiplied RGBA) into
    /// the DIB bits (premultiplied BGRA). Only the dirty region is touched —
    /// this replaces the old full-surface per-frame swizzle.
    fn swizzle_rect(&mut self, r: DirtyRect) {
        let w = self.w as usize;
        let src = self.pixmap.data();
        // SAFETY: `bits` points at a live DIB section of exactly w*h*4 bytes;
        // the DIB outlives `self` (freed only in Drop) and only this (overlay)
        // thread touches it.
        let dst = unsafe { std::slice::from_raw_parts_mut(self.bits, w * self.h as usize * 4) };
        for y in r.y0..r.y1 {
            let row = (y as usize * w + r.x0 as usize) * 4;
            let row_end = (y as usize * w + r.x1 as usize) * 4;
            let (s, d) = (&src[row..row_end], &mut dst[row..row_end]);
            for i in (0..s.len()).step_by(4) {
                d[i] = s[i + 2]; // B
                d[i + 1] = s[i + 1]; // G
                d[i + 2] = s[i]; // R
                d[i + 3] = s[i + 3]; // A
            }
        }
    }
}

#[cfg(target_os = "windows")]
impl Drop for WinSurface {
    fn drop(&mut self) {
        use windows::Win32::Graphics::Gdi::{DeleteDC, DeleteObject, HBITMAP, HDC};
        unsafe {
            let _ = DeleteObject(HBITMAP(self.hbmp as *mut _).into());
            let _ = DeleteDC(HDC(self.hdc_mem as *mut _));
        }
    }
}

/// Zero the pixmap pixels inside `r` (`r` must already be clamped to `pixmap`).
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn clear_pixmap_rect(pixmap: &mut tiny_skia::Pixmap, r: DirtyRect) {
    let w = pixmap.width() as usize;
    let data = pixmap.data_mut();
    let row_len = (r.x1 - r.x0) as usize * 4;
    for y in r.y0..r.y1 {
        let start = (y as usize * w + r.x0 as usize) * 4;
        data[start..start + row_len].fill(0);
    }
}

/// Clear `prev_dirty` and this frame's dirty envelope in `pixmap`, then paint
/// every cursor at its owning monitor's DPI scale while keeping physical
/// coordinates unscaled (`coord_scale = 1.0`). Returns this frame's dirty rect.
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
fn composite_into_pixmap(
    pixmap: &mut tiny_skia::Pixmap,
    map: &RenderMap,
    prev_dirty: Option<DirtyRect>,
) -> Option<DirtyRect> {
    let screen = &map.platform;
    let w = pixmap.width() as i32;
    let h = pixmap.height() as i32;

    // Union of every cursor that will produce pixels this frame
    // (mirrors paint_cursor_with_scales's own visibility early-return).
    let mut current: Option<DirtyRect> = None;
    for rs in map.cursors.values() {
        let scale = screen.scale_for_cursor(&rs.core);
        current = DirtyRect::union(
            current,
            cursor_dirty_rect(&rs.core, screen.virt_x, screen.virt_y, w, h, scale),
        );
    }

    for r in [prev_dirty.and_then(|r| r.clamped(w, h)), current]
        .into_iter()
        .flatten()
    {
        clear_pixmap_rect(pixmap, r);
    }
    for rs in map.cursors.values() {
        let scale = screen.scale_for_cursor(&rs.core);
        cursor_overlay::paint_cursor_with_scales(
            pixmap,
            &rs.core,
            f64::from(screen.virt_x),
            f64::from(screen.virt_y),
            None, // focus-rect is macOS-only
            1.0,
            scale,
            true,
        );
    }
    current
}

#[cfg(target_os = "windows")]
thread_local! {
    /// The geometry the overlay window was last fitted to. Overlay-thread
    /// only; seeded in `run_overlay_thread`.
    static SURFACE_FIT: std::cell::RefCell<SurfaceFit> =
        std::cell::RefCell::new(SurfaceFit::new(None));
    /// Set by `WM_DPICHANGED` / `WM_DISPLAYCHANGE` so the next `WM_TIMER`
    /// refreshes virtual-screen bounds and per-monitor DPI scales immediately
    /// instead of waiting for `SURFACE_REFIT_INTERVAL`.
    static DISPLAY_CONFIG_DIRTY: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    /// The persistent render surface. Overlay-thread only. `None` while the
    /// loop is parked at the IDLE cadence (freed to keep idle memory flat).
    static SURFACE: std::cell::RefCell<Option<WinSurface>> =
        const { std::cell::RefCell::new(None) };
    /// Window-local region painted by the previous rendered frame. Survives
    /// surface teardown so the first frame after a re-park correctly clears
    /// the stale cursor pixels the DWM is still displaying.
    static PREV_DIRTY: std::cell::Cell<Option<DirtyRect>> =
        const { std::cell::Cell::new(None) };
    /// The first `UpdateLayeredWindowIndirect` for each newly-created surface
    /// must push the full surface to establish the layered-window backing
    /// store. Surface recreation and idle teardown reset this flag.
    static FIRST_PRESENT: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// Paint this frame's cursors into the persistent surface and return the
/// window-local region that must be pushed to the screen (`None` = nothing
/// painted and nothing stale to erase — skip the present entirely).
#[cfg(target_os = "windows")]
fn composite_dirty(map: &RenderMap) -> Option<DirtyRect> {
    let screen = &map.platform;
    let (w, h) = (screen.virt_w.max(1), screen.virt_h.max(1));
    SURFACE.with(|cell| {
        let mut slot = cell.borrow_mut();
        if slot.as_ref().map(|s| (s.virt_x, s.virt_y, s.w, s.h))
            != Some((screen.virt_x, screen.virt_y, w, h))
        {
            *slot = unsafe { WinSurface::create(screen.virt_x, screen.virt_y, w, h) };
            FIRST_PRESENT.with(|first| first.set(true));
        }
        let surf = slot.as_mut()?;

        let prev = PREV_DIRTY
            .with(std::cell::Cell::get)
            .and_then(|r| r.clamped(w, h));
        let current = composite_into_pixmap(&mut surf.pixmap, map, prev);
        PREV_DIRTY.with(|p| p.set(current));

        let upload = DirtyRect::union(prev, current)?;
        surf.swizzle_rect(upload);
        Some(upload)
    })
}

/// Push `dirty` from the persistent surface to the layered window via
/// `UpdateLayeredWindowIndirect`. The DWM copies the region into its own
/// backing store, so the surface itself may be freed afterwards.
#[cfg(target_os = "windows")]
unsafe fn present_surface(hwnd: windows::Win32::Foundation::HWND, dirty: DirtyRect) {
    use windows::Win32::Foundation::{COLORREF, POINT, RECT, SIZE};
    use windows::Win32::Graphics::Gdi::{GetDC, ReleaseDC, BLENDFUNCTION, HDC};
    use windows::Win32::UI::WindowsAndMessaging::{
        UpdateLayeredWindowIndirect, ULW_ALPHA, UPDATELAYEREDWINDOWINFO,
    };

    SURFACE.with(|cell| {
        let slot = cell.borrow();
        let Some(surf) = slot.as_ref() else { return };
        let dirty = if FIRST_PRESENT.with(std::cell::Cell::get) {
            DirtyRect {
                x0: 0,
                y0: 0,
                x1: surf.w,
                y1: surf.h,
            }
        } else {
            dirty
        };
        let hdc_screen = GetDC(None);
        let pt_dst = POINT {
            x: surf.virt_x,
            y: surf.virt_y,
        };
        let sz = SIZE {
            cx: surf.w,
            cy: surf.h,
        };
        let pt_src = POINT { x: 0, y: 0 };
        let blend = BLENDFUNCTION {
            BlendOp: 0, // AC_SRC_OVER
            BlendFlags: 0,
            SourceConstantAlpha: 255,
            AlphaFormat: 1, // AC_SRC_ALPHA
        };
        let rc_dirty = RECT {
            left: dirty.x0,
            top: dirty.y0,
            right: dirty.x1,
            bottom: dirty.y1,
        };
        let info = UPDATELAYEREDWINDOWINFO {
            cbSize: std::mem::size_of::<UPDATELAYEREDWINDOWINFO>() as u32,
            hdcDst: hdc_screen,
            pptDst: &pt_dst,
            psize: &sz,
            hdcSrc: HDC(surf.hdc_mem as *mut _),
            pptSrc: &pt_src,
            crKey: COLORREF(0),
            pblend: &blend,
            dwFlags: ULW_ALPHA,
            prcDirty: &rc_dirty,
        };
        if UpdateLayeredWindowIndirect(hwnd, &info).as_bool() {
            FIRST_PRESENT.with(|f| f.set(false));
        }
        ReleaseDC(None, hdc_screen);
    });
}

// ── Idle render gate (issue #1808) ────────────────────────────────────────
//
// The overlay window timer is re-armed between three cadences:
//   * ACTIVE  (`TIMER_MS_ACTIVE`, ~125 Hz) while any cursor is animating /
//     fading — this is what produces a smooth glide + click pulse.
//   * HOVER   (`TIMER_MS_HOVER`, 12.5 Hz) while a revealed cursor can show its
//     session badge again under the user's hardware pointer.
//   * IDLE    (`TIMER_MS_IDLE`, a slow heartbeat) when every cursor is
//     quiescent — the handler then only drains the command channel cheaply
//     and re-arms ACTIVE the instant a command arrives. No full-screen pixmap
//     allocation, no RGBA→BGRA copy, no UpdateLayeredWindow while idle.
//
// Before this gate the timer ran at ~125 Hz unconditionally and every tick
// allocated a virtual-screen pixmap, swizzled it pixel-by-pixel, and blitted
// it with UpdateLayeredWindow — burning 60–85% of a core with the cursor
// static (issue #1808). `TIMER_PERIOD_MS` is the cadence the timer is currently
// armed at; the WM_TIMER handler flips it based on `RenderMap::needs_frame_tick`.
const TIMER_ID: usize = 1;
const TIMER_MS_ACTIVE: u32 = 8; // ~125 Hz render rate
const TIMER_MS_HOVER: u32 = 80; // low-cost hardware-pointer hover sampling
const TIMER_MS_IDLE: u32 = 250; // slow heartbeat: drain channel, stay responsive
/// Current armed timer cadence in ms. Compared against the desired cadence each
/// WM_TIMER so we only call `SetTimer` when the desired cadence changes.
static TIMER_PERIOD_MS: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(TIMER_MS_ACTIVE);

// ── Window procedure ──────────────────────────────────────────────────────

/// The live virtual-screen bounds (all monitors) in physical pixels under
/// Per-Monitor V2 DPI awareness (1:1 backing store).
#[cfg(target_os = "windows")]
fn virtual_screen_geometry() -> Option<SurfaceGeometry> {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN,
        SM_YVIRTUALSCREEN,
    };
    let (x, y, w, h) = unsafe {
        (
            GetSystemMetrics(SM_XVIRTUALSCREEN),
            GetSystemMetrics(SM_YVIRTUALSCREEN),
            GetSystemMetrics(SM_CXVIRTUALSCREEN),
            GetSystemMetrics(SM_CYVIRTUALSCREEN),
        )
    };
    Some(SurfaceGeometry::new(
        ScreenFrame::new(f64::from(x), f64::from(y), f64::from(w), f64::from(h)),
        1.0,
    ))
}

/// Query the overlay window's fallback DPI scale via `GetDpiForWindow` (falling
/// back to `GetDpiForSystem` when `hwnd` is absent or returns `0`).
#[cfg(target_os = "windows")]
fn window_dpi_scale(hwnd: Option<windows::Win32::Foundation::HWND>) -> f32 {
    use windows::Win32::UI::HiDpi::{GetDpiForSystem, GetDpiForWindow};
    let dpi = match hwnd {
        Some(hwnd) if !hwnd.0.is_null() => {
            let d = unsafe { GetDpiForWindow(hwnd) };
            if d != 0 {
                d
            } else {
                unsafe { GetDpiForSystem() }
            }
        }
        _ => unsafe { GetDpiForSystem() },
    };
    dpi_to_scale(dpi)
}

/// Enumerate every display monitor's physical bounds and effective DPI scale.
/// Mirrors `browser_platform::physical_displays` under Per-Monitor V2.
#[cfg(target_os = "windows")]
fn enumerate_monitor_dpis(fallback_scale: f32) -> Vec<MonitorDpi> {
    use windows::core::BOOL;
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    struct CollectCtx {
        monitors: Vec<MonitorDpi>,
        fallback_scale: f32,
    }

    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _hdc: HDC,
        _clip: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let ctx = &mut *(data.0 as *mut CollectCtx);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
            let scale = match GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) {
                Ok(()) if dpi_x != 0 => dpi_to_scale(dpi_x),
                Ok(()) if dpi_y != 0 => dpi_to_scale(dpi_y),
                _ => ctx.fallback_scale,
            };
            let rect = info.rcMonitor;
            if rect.right > rect.left && rect.bottom > rect.top {
                ctx.monitors.push(MonitorDpi {
                    left: rect.left,
                    top: rect.top,
                    right: rect.right,
                    bottom: rect.bottom,
                    scale,
                });
            }
        }
        BOOL(1)
    }

    let mut ctx = CollectCtx {
        monitors: Vec::new(),
        fallback_scale: clamp_scale(fallback_scale),
    };
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut ctx as *mut CollectCtx as isize),
        );
    }
    ctx.monitors
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn wnd_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
) -> windows::Win32::Foundation::LRESULT {
    use windows::Win32::Foundation::*;
    use windows::Win32::UI::WindowsAndMessaging::*;

    match msg {
        WM_TIMER => {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;

            // ── Optional overlay-FPS probe ───────────────────────────────────
            // Set CUA_DRIVER_RS_OVERLAY_FPS_FILE=<path> to append a measured
            // render-FPS line ~once/sec. Diagnostic only; when the env var is
            // unset this is a single OnceLock read + branch (no behaviour change).
            {
                use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
                static FPS_PATH: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
                static FPS_FRAMES: AtomicU64 = AtomicU64::new(0);
                static FPS_LAST: AtomicU64 = AtomicU64::new(0);
                if let Some(path) =
                    FPS_PATH.get_or_init(|| std::env::var("CUA_DRIVER_RS_OVERLAY_FPS_FILE").ok())
                {
                    let n = FPS_FRAMES.fetch_add(1, Relaxed) + 1;
                    let last = FPS_LAST.load(Relaxed);
                    if last == 0 {
                        FPS_LAST.store(now_ms, Relaxed);
                    } else if now_ms.wrapping_sub(last) >= 1000 {
                        let secs = (now_ms - last) as f64 / 1000.0;
                        let fps = n as f64 / secs.max(1e-3);
                        let cursors = RENDER
                            .lock()
                            .ok()
                            .and_then(|g| g.as_ref().map(|m| m.cursors.len()))
                            .unwrap_or(0);
                        if let Ok(mut f) = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(path)
                        {
                            use std::io::Write;
                            let _ = writeln!(
                                f,
                                "overlay fps={fps:.1} avg_dt_ms={:.1} cursors={cursors}",
                                secs * 1000.0 / n as f64
                            );
                        }
                        FPS_FRAMES.store(0, Relaxed);
                        FPS_LAST.store(now_ms, Relaxed);
                    }
                }
            }

            // ── Drain commands, tick all cursors, maybe composite one pixmap ─
            // Measure real dt from last tick — Windows timer resolution defaults
            // to 15ms so the hardcoded 8ms ran the animation at half speed.
            //
            // Idle gate (issue #1808): the full-screen composite + RGBA→BGRA
            // swizzle + UpdateLayeredWindow only runs when a command arrived
            // this tick, when a previous tick left an animation in flight
            // (`was_active`), or when a cursor is still animating/fading after
            // this tick (`needs_tick`). When all three are false every cursor is
            // quiescent and the layered window already holds its resting frame,
            // so we skip the expensive work entirely and let the timer drop to
            // the slow IDLE cadence below.
            let was_active =
                TIMER_PERIOD_MS.load(std::sync::atomic::Ordering::Relaxed) == TIMER_MS_ACTIVE;
            let mut cursor_events = Vec::new();
            let (upload, arrived, pinned_wid, needs_tick, needs_hover_poll) = {
                let mut guard = RENDER.lock().unwrap();
                if let Some(map) = guard.as_mut() {
                    let now = Instant::now();
                    let real_dt = now.duration_since(map.platform.last_tick).as_secs_f64();
                    // Clamped dt for the motion physics: a large gap between
                    // ticks must not teleport an in-flight glide.
                    let dt = real_dt.clamp(0.0, 0.05);
                    map.platform.last_tick = now;

                    // Credit any unclamped idle remainder to the cadence clock
                    // before draining commands so a wake after a quiet period
                    // resets burst cadence without double-counting `dt`.
                    if real_dt > dt {
                        for rs in map.cursors.values_mut() {
                            rs.core.advance_cadence_clock(real_dt - dt);
                        }
                    }

                    // Drain the channel via get-or-create; the shared map
                    // tracks the last-touched key for z-order pinning.
                    let mut had_msg = false;
                    if let Ok(rx_guard) = CMD_RX_WIN.try_lock() {
                        if let Some(ref rx) = *rx_guard {
                            while let Ok(m) = rx.try_recv() {
                                had_msg = true;
                                apply_msg(map, m, &mut cursor_events);
                            }
                        }
                    }

                    // Follow display-layout and per-monitor DPI changes
                    // (resolution, monitor attach, or scaling percentage — the
                    // single virtual-screen HWND only receives `WM_DPICHANGED`
                    // for its primary monitor, so polling `monitors` alongside
                    // `SurfaceFit` also catches secondary-monitor DPI changes).
                    let display_dirty = DISPLAY_CONFIG_DIRTY.with(|dirty| dirty.replace(false));
                    let (refit, dpi_changed) = SURFACE_FIT.with(|fit| {
                        let mut fit = fit.borrow_mut();
                        if !display_dirty && !fit.due(now) {
                            return (false, false);
                        }
                        let refit = match fit.observe(now, virtual_screen_geometry()) {
                            Some(geometry) => {
                                map.platform.refit(geometry);
                                true
                            }
                            None => false,
                        };
                        let fallback_scale = window_dpi_scale(Some(hwnd));
                        let monitors = enumerate_monitor_dpis(fallback_scale);
                        let dpi_changed = map.platform.update_monitors(monitors, fallback_scale);
                        (refit, dpi_changed)
                    });

                    // Tick every cursor; record the ones that just arrived.
                    let mut arrived: Vec<CursorKey> = Vec::new();
                    for (k, rs) in map.cursors.iter_mut() {
                        if tick_cursor(k, rs, dt, &mut cursor_events) {
                            arrived.push(k.clone());
                        }
                        // Idle-countdown wall-clock catch-up (render-gate fix):
                        // cursors parked in the constant-alpha countdown tick at
                        // the slow IDLE cadence, where the 0.05 s motion clamp
                        // would stretch the `idle_hide_ms` countdown ~5x. Credit
                        // the unclamped remainder so the fade starts on real
                        // time — but never advance past `fade_start`, so the
                        // 180 ms fade itself always plays out at frame cadence
                        // (a single 250 ms step would otherwise skip the fade
                        // and pop the cursor out).
                        if real_dt > dt && rs.in_idle_countdown() {
                            let fade_start = rs.core.motion.idle_hide_ms / 1000.0;
                            rs.core.idle_secs =
                                (rs.core.idle_secs + (real_dt - dt)).min(fade_start);
                        }
                    }
                    let mut pointer = POINT::default();
                    let pointer = GetCursorPos(&mut pointer)
                        .ok()
                        .map(|_| (f64::from(pointer.x), f64::from(pointer.y)));
                    let mut hover_changed = false;
                    let screen = &map.platform;
                    let screen_frame = screen.frame();
                    for rs in map.cursors.values_mut() {
                        let scale = screen.scale_for_cursor(&rs.core);
                        hover_changed |= rs.core.update_session_badge_hover_in_frame(
                            pointer,
                            scale,
                            screen_frame,
                        );
                    }

                    // After ticking: does any cursor still need frame ticks?
                    let needs_tick = map.needs_frame_tick();
                    let needs_hover_poll = map
                        .cursors
                        .values()
                        .any(|rs| rs.core.session_badge_needs_hover_poll());

                    // Decide where to pin the single overlay window in z. This is
                    // computed on every tick, rendered or not: z-order is a
                    // property of the window stack, not of pixel changes, so a
                    // quiescent overlay must still be able to notice that it
                    // sits in the wrong slot.
                    //
                    // The overlay is ONE full-virtual-screen layered window,
                    // so it can occupy only one z-slot. It must sit ABOVE
                    // every window a live cursor is actuating, but NOT above
                    // whatever sits above those (the user's foreground). The
                    // right slot is therefore "just above the HIGHEST-z
                    // actuating window": the overlay is full-screen, so being
                    // above the topmost driven window puts it above all of
                    // them while still below anything stacked above them.
                    // Pinning above one fixed window (the old last-active
                    // behaviour) instead let any other driven window stacked
                    // above it occlude its cursors — the blink-out. NB: this
                    // is a RELATIVE z move (insert above a specific window),
                    // which works from this non-foreground thread; an
                    // absolute HWND_TOP can be refused by the foreground lock
                    // and sink the overlay behind everything.
                    let mut driven: Vec<u64> = Vec::new();
                    for rs in map.cursors.values() {
                        if !rs.core.visible || rs.core.idle_alpha < 0.004 {
                            continue;
                        }
                        if let Some(w) = rs.core.pinned_wid {
                            if !driven.contains(&w) {
                                driven.push(w);
                            }
                        }
                    }
                    let pinned = unsafe { topmost_of(&driven) };

                    // Render only when something can have changed pixels this
                    // frame: a fresh command, a still-running animation, or the
                    // final settle frame as the previous animation winds down
                    // (`was_active && !needs_tick`). A fully-quiescent idle tick
                    // returns `None` here and does no compositing at all.
                    let should_render = had_msg
                        || refit
                        || dpi_changed
                        || hover_changed
                        || needs_tick
                        || was_active;

                    if !should_render {
                        (None, arrived, pinned, needs_tick, needs_hover_poll)
                    } else {
                        // Dirty-rect composite: paint only the union of last
                        // frame's and this frame's cursor bounds into the
                        // persistent surface (see `composite_dirty`), scaling
                        // each cursor's artwork and badge by its owning
                        // monitor's effective DPI while keeping coordinates in
                        // 1:1 physical virtual-screen pixels.
                        let upload = composite_dirty(map);

                        (upload, arrived, pinned, needs_tick, needs_hover_poll)
                    }
                } else {
                    (None, Vec::new(), None, false, false)
                }
            };

            if let Some(dirty) = upload {
                unsafe { present_surface(hwnd, dirty) };
            }

            // Z-order maintenance, delegated to the cross-platform
            // ZOrderEnforcer so the contract for "z+1 of the application under
            // test" is documented once in `cursor_overlay::z_order`.
            //
            // It runs independently of rendering. It used to run only on ticks
            // that painted pixels, at most every 80 ms, with no trailing pass.
            // A pin change that painted nothing, or whose last painted frame
            // fell inside the throttle window, left the overlay in a stale slot
            // until some later render, so a target-bound overlay was sometimes
            // not directly above its target when the action returned.
            //
            // Reassert immediately when the pin target changes. Otherwise
            // reassert (throttled to 80 ms) whenever the overlay is observably
            // not in its slot, including on the slow idle heartbeat, and keep
            // the old once-per-80ms refresh while rendering.
            if let Some(enforcer) = Z_ORDER.get() {
                let pin_key = pinned_wid.unwrap_or(0);
                let pin_changed =
                    LAST_PIN_WID.swap(pin_key, std::sync::atomic::Ordering::Relaxed) != pin_key;
                let last = LAST_ZTICK.load(std::sync::atomic::Ordering::Relaxed);
                let due = now_ms.wrapping_sub(last) >= 80;
                if pin_changed || (due && (upload.is_some() || !enforcer.is_settled(pinned_wid))) {
                    LAST_ZTICK.store(now_ms, std::sync::atomic::Ordering::Relaxed);
                    enforcer.reassert(pinned_wid);
                }
            }

            publish_cursor_events(cursor_events);

            // Fire arrival oneshots for cursors whose path just ended — unblocks
            // each session's `animate_cursor_to(...).await` so the click action
            // only dispatches once that cursor has visually landed.
            for k in &arrived {
                arrival_fire(k);
            }

            // ── Re-arm the render timer at the cadence the current state needs ─
            // ACTIVE (~125 Hz) while animating/fading; IDLE (slow heartbeat) once
            // quiescent so a static cursor stops burning CPU (issue #1808). We
            // only call SetTimer on an actual cadence flip — re-arming with the
            // same period every tick would itself be needless work.
            let desired_ms = if needs_tick {
                TIMER_MS_ACTIVE
            } else if needs_hover_poll {
                TIMER_MS_HOVER
            } else {
                TIMER_MS_IDLE
            };
            // Hold the 1 ms global timer resolution only while at the ACTIVE
            // cadence (the helper no-ops unless the raised state changes).
            set_timer_resolution_raised(desired_ms == TIMER_MS_ACTIVE);
            if TIMER_PERIOD_MS.swap(desired_ms, std::sync::atomic::Ordering::Relaxed) != desired_ms
            {
                unsafe {
                    SetTimer(Some(hwnd), TIMER_ID, desired_ms, None);
                }
                if desired_ms == TIMER_MS_IDLE {
                    // Parked: free the render surface (pixmap + DIB, tens of
                    // MB on a large desktop). The DWM keeps its own copy of
                    // the layered window's contents, and PREV_DIRTY survives
                    // so the next rendered frame clears any stale cursor
                    // pixels before presenting.
                    SURFACE.with(|cell| {
                        cell.borrow_mut().take();
                    });
                    FIRST_PRESENT.with(|first| first.set(true));
                }
            }

            LRESULT(0)
        }
        WM_DPICHANGED => {
            DISPLAY_CONFIG_DIRTY.with(|dirty| dirty.set(true));
            wake_overlay();
            // Keep the overlay spanning the full physical virtual screen; do
            // not adopt the single-monitor suggested rect in `lparam`.
            LRESULT(0)
        }
        WM_DISPLAYCHANGE => {
            DISPLAY_CONFIG_DIRTY.with(|dirty| dirty.set(true));
            wake_overlay();
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_DESTROY => {
            let _ = RemovePropW(hwnd, NON_RUDE_HWND_PROP);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ── Z-order enforcer (Windows impl of cursor_overlay::ZOrderEnforcer) ────

/// Win32 implementation of [`cursor_overlay::ZOrderEnforcer`].
///
/// Stores the overlay HWND as an `isize` (HWND is `*mut c_void` and not
/// `Send`/`Sync`) and rehydrates it inside `reassert`. Driven by the
/// `WM_TIMER` branch in `wnd_proc` on the overlay STA thread.
struct WinZOrderEnforcer {
    hwnd_isize: isize,
}

/// Of the given window ids, return the one highest in the current z-order (the
/// first encountered walking top→bottom), or `None` if none are present. Used to
/// pick the single window the overlay should pin just above so it covers every
/// actuating window without rising above whatever sits above them.
#[cfg(target_os = "windows")]
unsafe fn topmost_of(ids: &[u64]) -> Option<u64> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{GetTopWindow, GetWindow, GW_HWNDNEXT};
    if ids.is_empty() {
        return None;
    }
    let mut h = GetTopWindow(None).unwrap_or(HWND(std::ptr::null_mut()));
    while !h.0.is_null() {
        if ids.contains(&(h.0 as u64)) {
            return Some(h.0 as u64);
        }
        h = GetWindow(h, GW_HWNDNEXT).unwrap_or(HWND(std::ptr::null_mut()));
    }
    ids.first().copied()
}

/// Pin above the highest popup associated with the target. WPF dropdowns
/// can be unowned, so they need a separate check from owned popups.
#[cfg(target_os = "windows")]
unsafe fn app_pin_window(
    target: windows::Win32::Foundation::HWND,
    overlay: windows::Win32::Foundation::HWND,
) -> windows::Win32::Foundation::HWND {
    use windows::Win32::Foundation::{HWND, RECT};
    use windows::Win32::UI::WindowsAndMessaging::*;

    use crate::win32::windows::{owner_chain_reaches_target, window_is_cloaked, window_owner};

    let mut target_pid = 0;
    let target_thread = GetWindowThreadProcessId(target, Some(&mut target_pid));
    if target_thread == 0 {
        return target;
    }

    let is_target_popup = |h: HWND| {
        let mut pid = 0;
        let thread = GetWindowThreadProcessId(h, Some(&mut pid));
        if pid != target_pid || !IsWindowVisible(h).as_bool() || IsIconic(h).as_bool() {
            return false;
        }
        let style = GetWindowLongPtrW(h, GWL_STYLE) as u32;
        if style & WS_POPUP.0 == 0 || style & WS_CAPTION.0 == WS_CAPTION.0 {
            return false;
        }
        let mut rect = RECT::default();
        if GetWindowRect(h, &mut rect).is_err()
            || rect.right <= rect.left
            || rect.bottom <= rect.top
            || window_is_cloaked(h) == Some(true)
        {
            return false;
        }

        let id = h.0 as u64;
        if window_owner(id).is_some() {
            return owner_chain_reaches_target(target.0 as u64, id, window_owner);
        }

        // A process can also host unrelated windows, including Explorer's
        // taskbar. Only infer an unowned menu on the same UI thread, in
        // the topmost band, touching or overlapping the target.
        let mut bounds = RECT::default();
        thread == target_thread
            && GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0
            && GetWindowRect(target, &mut bounds).is_ok()
            && rect.left <= bounds.right
            && rect.right >= bounds.left
            && rect.top <= bounds.bottom
            && rect.bottom >= bounds.top
    };

    let mut h = GetTopWindow(None).unwrap_or_default();
    while !h.0.is_null() && h != target {
        if h != overlay && is_target_popup(h) {
            return h;
        }
        h = GetWindow(h, GW_HWNDNEXT).unwrap_or(HWND(std::ptr::null_mut()));
    }
    target
}

impl WinZOrderEnforcer {
    /// True when the overlay already satisfies the target-bound contract:
    /// directly above the pin window (see [`app_pin_window`]) and in the same
    /// band as it - the ordinary band, unless the pin window is topmost (an
    /// open context menu). Untargeted overlays have no observable slot to
    /// verify, so they are reported settled and rely on the periodic reassert
    /// while rendering.
    fn is_settled(&self, target: Option<u64>) -> bool {
        #[cfg(target_os = "windows")]
        unsafe {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::*;
            let Some(target) = target else { return true };
            let target = HWND(target as *mut _);
            let overlay = HWND(self.hwnd_isize as *mut _);
            if !IsWindow(Some(target)).as_bool() {
                return GetWindowLongPtrW(overlay, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 == 0;
            }
            let pin = app_pin_window(target, overlay);
            let is_topmost =
                |h: HWND| GetWindowLongPtrW(h, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
            if is_topmost(overlay) != is_topmost(pin) {
                return false;
            }
            GetWindow(pin, GW_HWNDPREV).ok() == Some(overlay)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = target;
            true
        }
    }
}

impl ZOrderEnforcer for WinZOrderEnforcer {
    fn reassert(&self, target: Option<u64>) {
        #[cfg(target_os = "windows")]
        unsafe {
            use windows::Win32::Foundation::HWND;
            use windows::Win32::UI::WindowsAndMessaging::*;

            let hwnd = HWND(self.hwnd_isize as *mut _);

            let pinned_target = target.and_then(|wid| {
                let h = HWND(wid as *mut _);
                if IsWindow(Some(h)).as_bool() {
                    Some(h)
                } else {
                    None
                }
            });

            // The overlay must sit JUST above the pinned target window so the
            // user's foreground app (a different non-topmost window — say their
            // terminal) renders on top of the overlay. Three Win32 pitfalls:
            //
            //   1. HWND_TOPMOST was the previous fallback. Once Windows promotes
            //      a window into the topmost band (sets WS_EX_TOPMOST), a later
            //      SetWindowPos with a normal target_hwnd does NOT drop it back
            //      out — the overlay stays above EVERYTHING non-topmost (incl.
            //      the user's foreground). That was the symptom in #1688-style
            //      reports.
            //   2. To drop out of the topmost band, we need an explicit
            //      SetWindowPos(hwnd, HWND_NOTOPMOST, …) call before the real
            //      z-order placement.
            //   3. `SetWindowPos(hwnd, target_hwnd, …)` does NOT mean "put hwnd
            //      above target_hwnd" — Win32 semantics are "insert hwnd
            //      *after* target_hwnd in z-order" (i.e. one slot BELOW
            //      target). To land overlay *above* target we have to insert
            //      it after target's previous sibling instead — the window
            //      currently just above target. `GetWindow(target, GW_HWNDPREV)`
            //      returns that (or null when target is already the topmost
            //      non-topmost window, in which case HWND_TOP raises overlay
            //      to the top and pushes target one slot down). This is the
            //      pitfall macOS / Linux dodge by virtue of their explicit
            //      `orderWindow:above:` / `StackMode::ABOVE` APIs.
            //
            match pinned_target {
                Some(target) => {
                    // Preserve the target-bound contract: move into the pin
                    // window's band, then insert exactly one slot above it.
                    // The pin window is the target, or a popup (context menu)
                    // the target's app opened above it - usually topmost, in
                    // which case the overlay joins the topmost band only for as
                    // long as that popup is open; the next reassert after it
                    // closes drops the overlay back out.
                    let pin = app_pin_window(target, hwnd);
                    let pin_topmost =
                        GetWindowLongPtrW(pin, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST.0 != 0;
                    let _ = SetWindowPos(
                        hwnd,
                        Some(if pin_topmost {
                            HWND_TOPMOST
                        } else {
                            HWND_NOTOPMOST
                        }),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER,
                    );
                    let prev = GetWindow(pin, GW_HWNDPREV).unwrap_or(HWND(std::ptr::null_mut()));
                    let insert_after = if !prev.0.is_null() {
                        prev
                    } else if pin_topmost {
                        HWND_TOPMOST
                    } else {
                        HWND_TOP
                    };
                    let _ = SetWindowPos(
                        hwnd,
                        Some(insert_after),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE
                            | SWP_NOSIZE
                            | SWP_NOACTIVATE
                            | SWP_SHOWWINDOW
                            | SWP_NOOWNERZORDER,
                    );
                }
                None => {
                    // HWND_TOP is subject to the foreground lock and can leave
                    // the overlay in a stale ordinary-band slot. A temporary
                    // topmost transition is lock-free; immediately demoting it
                    // lands at the reliable front of the ordinary band. Both
                    // calls are non-activating, and the final state is never
                    // persistent topmost.
                    let flags = SWP_NOMOVE
                        | SWP_NOSIZE
                        | SWP_NOACTIVATE
                        | SWP_SHOWWINDOW
                        | SWP_NOOWNERZORDER;
                    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
                    let _ = SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
                }
            }

            let _ = target;
        }
    }
}

// ── Capture exclusion (Windows adapter of cursor_overlay::capture_exclusion) ─

/// Name reported in `agent_overlay_capture.method` for the Windows mechanism.
pub const CAPTURE_EXCLUSION_METHOD: &str = "win32_display_affinity_exclude_from_capture";

/// Keeps the overlay out of the Driver's own desktop BitBlt.
///
/// `WDA_EXCLUDEFROMCAPTURE` removes the window from every capture path DWM
/// serves — GDI `BitBlt` of the screen DC included — while it stays on the
/// monitor. It is applied only for the duration of one Driver desktop capture:
/// a permanent affinity would also hide the cursor from screen recorders and
/// from the Driver's own recordings, which must keep showing it.
///
/// The affinity is Windows 10 2004+ only. Older builds reject it; the capture
/// then runs anyway and reports `not_excluded` with the system error.
pub struct CaptureExcluder;

impl cursor_overlay::capture_exclusion::OverlayCaptureExcluder for CaptureExcluder {
    type Hidden = isize;

    fn exclude(&self) -> cursor_overlay::capture_exclusion::ExclusionStart<isize> {
        use cursor_overlay::capture_exclusion::ExclusionStart;
        let hwnd = OVERLAY_HWND.load(std::sync::atomic::Ordering::Acquire);
        if hwnd == 0 {
            return ExclusionStart::NotPresent;
        }
        match set_capture_excluded(hwnd, true) {
            Ok(()) => ExclusionStart::Excluded {
                method: CAPTURE_EXCLUSION_METHOD,
                hidden: hwnd,
            },
            Err(reason) => ExclusionStart::Unsupported { reason },
        }
    }

    fn restore(&self, hwnd: isize) {
        if let Err(error) = set_capture_excluded(hwnd, false) {
            tracing::warn!("Win32 overlay: could not restore capture visibility: {error}");
        }
    }
}

/// Apply or clear `WDA_EXCLUDEFROMCAPTURE` and wait for DWM to compose a frame
/// with the new affinity, so the very next screen read already honors it.
/// `SetWindowDisplayAffinity` accepts any window of the calling process, not
/// only windows of the calling thread.
#[cfg(target_os = "windows")]
fn set_capture_excluded(hwnd_isize: isize, excluded: bool) -> Result<(), String> {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::Graphics::Dwm::DwmFlush;
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowDisplayAffinity, WDA_EXCLUDEFROMCAPTURE, WDA_NONE,
    };
    let hwnd = HWND(hwnd_isize as *mut _);
    let affinity = if excluded {
        WDA_EXCLUDEFROMCAPTURE
    } else {
        WDA_NONE
    };
    unsafe { SetWindowDisplayAffinity(hwnd, affinity) }.map_err(|error| {
        format!(
            "SetWindowDisplayAffinity({}) failed on the agent cursor overlay: {error}; \
             excluding it from desktop captures requires Windows 10 version 2004 or later",
            if excluded {
                "WDA_EXCLUDEFROMCAPTURE"
            } else {
                "WDA_NONE"
            }
        )
    })?;
    if excluded {
        // One flush can land on a composition pass that started before the
        // affinity changed; the second is the first frame composed after it.
        for _ in 0..2 {
            if unsafe { DwmFlush() }.is_err() {
                break;
            }
        }
    }
    Ok(())
}

#[cfg(not(target_os = "windows"))]
fn set_capture_excluded(_hwnd_isize: isize, _excluded: bool) -> Result<(), String> {
    Err("window display affinity is only available on Windows".into())
}

// ── Headless unit tests for the Windows adapter ───────────────────────────
//
// The keyed lifecycle (ownership, removal, default guard, tombstone, revival,
// stable z-order), the sentinel seed, and the shared frame-tick predicate are
// covered once in `cursor_overlay::render_map`. These tests cover what this
// adapter adds: the dirty-rect envelope, virtual-screen seeding, the IDLE
// cadence countdown, and arrival release on removal. On-screen rendering
// (UpdateLayeredWindow) needs a real display and is verified separately.

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn direct_and_batched_glides_never_stall_waiting_for_arrival() {
        use cua_driver_core::step_pacing::{scope, StepPacing};
        // The sender stays alive and never fires; cursor motion never blocks.
        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        let started = tokio::time::Instant::now();
        assert!(!await_arrival(rx).await);
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);

        let (_tx, rx) = tokio::sync::oneshot::channel::<()>();
        assert!(!scope(StepPacing::Batched, await_arrival(rx)).await);
        assert_eq!(started.elapsed(), std::time::Duration::ZERO);

        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        tx.send(()).unwrap();
        assert!(scope(StepPacing::Batched, await_arrival(rx)).await);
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

    /// Adapter half of the shared surface-fit contract: a refit moves the
    /// virtual-screen origin and size the composite lays cursors out against.
    #[test]
    fn refit_follows_a_reconfigured_virtual_screen() {
        let mut map = empty_map();
        let grown = SurfaceGeometry::new(ScreenFrame::new(-1440.0, -120.0, 3360.0, 1200.0), 1.0);
        map.platform.refit(grown);
        assert_eq!(map.platform.geometry(), Some(grown));
        assert_eq!(
            (
                map.platform.virt_x,
                map.platform.virt_y,
                map.platform.virt_w,
                map.platform.virt_h
            ),
            (-1440, -120, 3360, 1200)
        );
    }

    fn empty_map() -> RenderMap {
        RenderMap::new(CursorConfig::default(), WinScreen::new(0, 0, 100, 100))
    }

    fn move_msg(key: &str, x: f64, y: f64) -> OverlayMsg {
        OverlayMsg::Cmd(KeyedOverlayCommand {
            key: key.to_owned(),
            cmd: OverlayCommand::MoveTo {
                x,
                y,
                end_heading_radians: 0.0,
                target: None,
            },
        })
    }

    fn settle(map: &mut RenderMap) {
        for _ in 0..2000 {
            map.tick_all(0.016);
            if map.cursors.values().all(|rs| {
                rs.core.trajectory.is_none()
                    && rs.core.click_t.is_none()
                    && rs.core.click_age.is_none()
            }) {
                break;
            }
        }
    }

    #[test]
    fn session_hotspot_follows_a_click_without_a_registry_update() {
        let mut map = empty_map();
        let key = "clicked";
        let remembered = Some((14.0, 22.0));
        map.apply_msg(OverlayMsg::Cmd(KeyedOverlayCommand {
            key: key.to_owned(),
            cmd: OverlayCommand::ClickPulse { x: -80.0, y: 70.0 },
        }));
        let (x, y, pressed) = cursor_sample(&map.cursors[key]).unwrap();
        assert!(pressed);
        assert!((x + 80.0).abs() < 0.001 && (y - 70.0).abs() < 0.001);
        assert_eq!(session_hotspot_in(&map, key, None), Some((x, y)));
        assert_eq!(session_hotspot_in(&map, key, remembered), Some((x, y)));
    }

    #[test]
    fn session_hotspot_uses_the_registry_until_the_session_cursor_is_placed() {
        let mut map = empty_map();
        map.apply_msg(move_msg("default", 60.0, 50.0));
        settle(&mut map);
        assert!(cursor_sample(&map.cursors["default"]).is_some());
        let remembered = Some((14.0, 22.0));
        assert_eq!(session_hotspot_in(&map, "other", None), None);
        assert_eq!(session_hotspot_in(&map, "other", remembered), remembered);
        // Enabling creates an unplaced entry. A keyboard action's registry
        // point stands until the overlay thread applies its queued snap.
        map.cursor_mut("other").unwrap();
        assert_eq!(session_hotspot_in(&map, "other", None), None);
        assert_eq!(session_hotspot_in(&map, "other", remembered), remembered);
    }

    #[test]
    fn cursor_hook_observes_applied_motion_press_edges_and_session_boundaries() {
        use cua_driver_core::agent_cursor::{set_input_origin, InputOrigin};
        use std::sync::Arc;

        let received = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&received);
        assert!(cursor_hook::set_cursor_hook_fn(move |event| {
            // The observer may inspect the overlay; publication must not hold RENDER.
            assert!(RENDER.try_lock().is_ok());
            sink.lock().unwrap().push(event);
        }));
        let mut map = empty_map();
        let mut events = Vec::new();
        let key = "windows-cursor-hook-agent";
        let command = |key: &str, cmd| {
            OverlayMsg::Cmd(KeyedOverlayCommand {
                key: key.to_owned(),
                cmd,
            })
        };

        // Seed near the first target. MoveTo plans a path; it does not report
        // the endpoint until the real render state reaches that endpoint.
        map.seed_start_if_unplaced(key, 80.0, 70.0, map.platform.frame());
        let state = map.cursors.get_mut(key).unwrap();
        state.core.visual.reduced_motion = cursor_overlay::ReducedMotion::Off;
        state.core.motion.glide_duration_ms = 500.0;
        apply_msg(&mut map, move_msg(key, 80.0, 70.0), &mut events);
        let start = cursor_sample(&map.cursors[key]).unwrap();
        assert_ne!((start.0, start.1), (80.0, 70.0));
        tick_cursor(key, map.cursors.get_mut(key).unwrap(), 0.016, &mut events);
        let moved = &events.last().unwrap().event;
        let rendered = cursor_sample(&map.cursors[key]).unwrap();
        assert_eq!((moved.x, moved.y, moved.pressed), rendered);
        assert_ne!((moved.x, moved.y), (start.0, start.1));
        assert_ne!((moved.x, moved.y), (80.0, 70.0));

        apply_msg(
            &mut map,
            command(key, OverlayCommand::ClickPulse { x: 80.0, y: 70.0 }),
            &mut events,
        );
        assert!(events.last().unwrap().event.pressed);
        let presses = events
            .iter()
            .filter(|pending| pending.event.pressed)
            .count();
        apply_msg(
            &mut map,
            command(key, OverlayCommand::ClickPulse { x: 80.0, y: 70.0 }),
            &mut events,
        );
        assert_eq!(
            events
                .iter()
                .filter(|pending| pending.event.pressed)
                .count(),
            presses + 1
        );
        for _ in 0..200 {
            tick_cursor(key, map.cursors.get_mut(key).unwrap(), 0.016, &mut events);
        }
        assert!(
            !events.last().unwrap().event.pressed,
            "click pulse releases"
        );

        apply_msg(
            &mut map,
            command(key, OverlayCommand::SetPressed(true)),
            &mut events,
        );
        assert!(events.last().unwrap().event.pressed);
        apply_msg(
            &mut map,
            command(
                key,
                OverlayCommand::SnapTo {
                    x: -900.0,
                    y: 200.0,
                    heading_radians: Some(0.0),
                },
            ),
            &mut events,
        );
        assert!(
            events.last().unwrap().event.pressed,
            "drag motion keeps the hold"
        );
        let hotspot = cursor_overlay::pointer_for_anchor(-900.0, 200.0, 0.0);
        assert_eq!(
            (
                events.last().unwrap().event.x,
                events.last().unwrap().event.y
            ),
            hotspot
        );
        apply_msg(
            &mut map,
            command(key, OverlayCommand::SetPressed(false)),
            &mut events,
        );
        assert!(!events.last().unwrap().event.pressed);
        publish_cursor_events(std::mem::take(&mut events));
        assert!(!received.lock().unwrap().is_empty());

        let human = "windows-cursor-hook-human";
        set_input_origin(human, InputOrigin::Human);
        apply_msg(
            &mut map,
            command(human, OverlayCommand::ClickPulse { x: 4.0, y: 5.0 }),
            &mut events,
        );
        apply_msg(
            &mut map,
            command("", OverlayCommand::ClickPulse { x: 4.0, y: 5.0 }),
            &mut events,
        );
        assert!(events.is_empty());
        set_input_origin(human, InputOrigin::Agent);

        apply_msg(
            &mut map,
            command(key, OverlayCommand::ClickPulse { x: 4.0, y: 5.0 }),
            &mut events,
        );
        assert!(!events.is_empty());
        apply_msg(&mut map, OverlayMsg::Remove(key.to_owned()), &mut events);
        assert!(
            events.is_empty(),
            "removal discards this frame's queued samples"
        );
        apply_msg(
            &mut map,
            command(key, OverlayCommand::ClickPulse { x: 4.0, y: 5.0 }),
            &mut events,
        );
        assert!(
            events.is_empty(),
            "late commands cannot resurrect a removed cursor"
        );

        let ending = "windows-cursor-hook-ending";
        apply_msg(
            &mut map,
            command(ending, OverlayCommand::ClickPulse { x: 4.0, y: 5.0 }),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        cua_driver_core::session::fire_session_end(ending);
        let count = received.lock().unwrap().len();
        publish_cursor_events(std::mem::take(&mut events));
        assert_eq!(
            received.lock().unwrap().len(),
            count,
            "session end wins before publication"
        );
        apply_msg(
            &mut map,
            command(ending, OverlayCommand::ClickPulse { x: 4.0, y: 5.0 }),
            &mut events,
        );
        assert!(events.is_empty());

        let prefix = "__cua_runtime_windows-cursor-hook-retirement:";
        let retired = format!("{prefix}named");
        cua_driver_core::session::activate_session(
            &retired,
            Some("named"),
            prefix,
            false,
            cua_driver_core::session::SessionTransport::Daemon,
            cua_driver_core::session::SessionClientKind::Direct,
        )
        .unwrap();
        apply_msg(
            &mut map,
            command(&retired, OverlayCommand::ClickPulse { x: 4.0, y: 5.0 }),
            &mut events,
        );
        assert_eq!(events.len(), 1);
        cua_driver_core::session::fire_session_end(&retired);
        assert_eq!(
            cua_driver_core::session::forget_ended_sessions_with_prefix(prefix),
            1
        );
        let count = received.lock().unwrap().len();
        publish_cursor_events(std::mem::take(&mut events));
        assert_eq!(
            received.lock().unwrap().len(),
            count,
            "runtime retirement invalidates samples after core tombstones are forgotten"
        );

        apply_msg(
            &mut map,
            command(&retired, OverlayCommand::ClickPulse { x: 9.0, y: 8.0 }),
            &mut events,
        );
        assert!(
            events.is_empty(),
            "retired entries cannot queue new samples"
        );
        apply_msg(&mut map, OverlayMsg::Remove(retired.clone()), &mut events);
        apply_msg(&mut map, OverlayMsg::Revive(retired.clone()), &mut events);
        apply_msg(
            &mut map,
            command(&retired, OverlayCommand::ClickPulse { x: 9.0, y: 8.0 }),
            &mut events,
        );
        assert!(
            events.is_empty(),
            "queued commands cannot recreate a retired runtime's publication lifetime"
        );

        let revived = "windows-cursor-hook-revived";
        apply_msg(
            &mut map,
            command(revived, OverlayCommand::ClickPulse { x: 4.0, y: 5.0 }),
            &mut events,
        );
        let stale = std::mem::take(&mut events);
        cua_driver_core::session::fire_session_end(revived);
        assert!(cua_driver_core::session::revive_session(revived));
        apply_msg(
            &mut map,
            OverlayMsg::Remove(revived.to_owned()),
            &mut events,
        );
        apply_msg(
            &mut map,
            OverlayMsg::Revive(revived.to_owned()),
            &mut events,
        );
        apply_msg(
            &mut map,
            command(revived, OverlayCommand::ClickPulse { x: 9.0, y: 8.0 }),
            &mut events,
        );
        assert_eq!(
            events.len(),
            1,
            "revival creates a new publication lifetime"
        );
        publish_cursor_events(stale);
        assert_eq!(received.lock().unwrap().len(), count);
        publish_cursor_events(std::mem::take(&mut events));
        assert_eq!(received.lock().unwrap().len(), count + 1);
    }

    #[test]
    fn default_dirty_envelope_covers_edge_clamped_session_badges() {
        assert!(
            CURSOR_PAD as f32 >= cursor_overlay::session_badge::BADGE_MAX_WIDTH + 8.0,
            "a cursor at a display edge can have the entire badge on one side"
        );
    }

    #[test]
    fn effect_area_widens_the_dirty_rect_in_window_local_coordinates() {
        let mut map = empty_map();
        map.platform.virt_x = -1920;
        map.platform.virt_w = 3840;
        map.platform.virt_h = 1080;
        let core = &mut map.cursors.get_mut("default").unwrap().core;
        core.pos = (-1000.0, 500.0);
        core.placed = true;
        let (vx, vy, w, h) = (-1920, 0, 3840, 1080);

        let cursor_only = cursor_dirty_rect(core, vx, vy, w, h, 1.0).unwrap();
        assert_eq!(
            cursor_only,
            DirtyRect {
                x0: 920 - CURSOR_PAD,
                y0: 500 - CURSOR_PAD,
                x1: 920 + CURSOR_PAD,
                y1: 500 + CURSOR_PAD,
            }
        );

        // A trail behind the cursor, in global coordinates left of the
        // primary display, lands at its window-local spot with 1 px slack.
        assert_eq!(
            effect_dirty_rect([-1500.0, 100.0, 520.5, 420.0], vx, vy, w, h),
            Some(DirtyRect {
                x0: 419,
                y0: 99,
                x1: 942,
                y1: 521,
            })
        );
        // Off-surface, degenerate, and non-finite rects clamp or vanish.
        assert_eq!(
            effect_dirty_rect([-5000.0, -50.0, 3200.0, 100.0], vx, vy, w, h),
            Some(DirtyRect {
                x0: 0,
                y0: 0,
                x1: 121,
                y1: 51,
            })
        );
        assert_eq!(effect_dirty_rect([0.0, 0.0, 0.0, 10.0], vx, vy, w, h), None);
        assert_eq!(
            effect_dirty_rect([f64::NAN, 0.0, 1.0, 1.0], vx, vy, w, h),
            None
        );

        core.visible = false;
        assert_eq!(cursor_dirty_rect(core, vx, vy, w, h, 1.0), None);
    }

    #[test]
    fn dpi_to_scale_maps_standard_windows_percentages_and_guards_invalid_values() {
        assert_eq!(dpi_to_scale(0), 1.0);
        assert_eq!(dpi_to_scale(72), 1.0);
        assert_eq!(dpi_to_scale(96), 1.0);
        assert_eq!(dpi_to_scale(120), 1.25);
        assert_eq!(dpi_to_scale(144), 1.5);
        assert_eq!(dpi_to_scale(168), 1.75);
        assert_eq!(dpi_to_scale(192), 2.0);
        assert_eq!(dpi_to_scale(216), 2.25);
        assert_eq!(dpi_to_scale(240), 2.5);
        assert_eq!(dpi_to_scale(288), 3.0);
        assert_eq!(dpi_to_scale(480), 5.0);
        assert_eq!(dpi_to_scale(u32::MAX), MAX_DPI_SCALE);
    }

    #[test]
    fn scale_for_point_resolves_mixed_dpi_monitors_seams_negative_coords_and_nearest() {
        let monitors = [
            MonitorDpi {
                left: -2560,
                top: 0,
                right: 0,
                bottom: 1440,
                scale: 2.0,
            },
            MonitorDpi {
                left: 0,
                top: 0,
                right: 1920,
                bottom: 1080,
                scale: 1.25,
            },
            MonitorDpi {
                left: 1920,
                top: 0,
                right: 4480,
                bottom: 1440,
                scale: 1.0,
            },
            // Degenerate zero-width monitor must be ignored.
            MonitorDpi {
                left: 100,
                top: 100,
                right: 100,
                bottom: 500,
                scale: 4.0,
            },
        ];

        assert_eq!(scale_for_point(&monitors, -1200.0, 700.0, 1.5), 2.0);
        assert_eq!(scale_for_point(&monitors, -0.01, 500.0, 1.5), 2.0);
        assert_eq!(scale_for_point(&monitors, 0.0, 500.0, 1.5), 1.25);
        assert_eq!(scale_for_point(&monitors, 1919.99, 500.0, 1.5), 1.25);
        assert_eq!(scale_for_point(&monitors, 1920.0, 500.0, 1.5), 1.0);
        // Dead space directly beneath the 1080p primary resolves to the nearest monitor (primary).
        assert_eq!(scale_for_point(&monitors, 400.0, 1200.0, 1.5), 1.25);
        // Far past the rightmost monitor resolves to the rightmost monitor.
        assert_eq!(scale_for_point(&monitors, 5000.0, 500.0, 1.5), 1.0);
        // Empty monitor list or non-finite coordinates use the sanitized fallback.
        assert_eq!(scale_for_point(&[], 400.0, 300.0, 1.5), 1.5);
        assert_eq!(scale_for_point(&[], 400.0, 300.0, f32::NAN), 1.0);
        assert_eq!(scale_for_point(&monitors, f64::NAN, 300.0, 1.75), 1.75);
    }

    #[test]
    fn scale_for_cursor_uses_hotspot_not_anchor_across_monitor_seam() {
        let mut screen = WinScreen::new(0, 0, 4480, 1440);
        screen.update_monitors(
            vec![
                MonitorDpi {
                    left: 0,
                    top: 0,
                    right: 1920,
                    bottom: 1080,
                    scale: 1.25,
                },
                MonitorDpi {
                    left: 1920,
                    top: 0,
                    right: 4480,
                    bottom: 1440,
                    scale: 1.0,
                },
            ],
            1.0,
        );

        let mut core = RenderStateCore::new(CursorConfig::default());
        core.heading = std::f64::consts::FRAC_PI_4;
        // Hotspot at x=1918 is on the 125% primary, while `core.pos` (anchor)
        // sits at x≈1929.3 on the 100% secondary.
        core.pos = cursor_overlay::anchor_for_pointer(1918.0, 500.0, core.heading);
        assert!(core.pos.0 > 1920.0);
        assert_eq!(screen.scale_for_cursor(&core), 1.25);

        core.pos = cursor_overlay::anchor_for_pointer(1920.0, 500.0, core.heading);
        assert_eq!(screen.scale_for_cursor(&core), 1.0);
    }

    #[test]
    fn update_monitors_detects_dpi_changes_ignores_order_and_keeps_last_on_empty() {
        let a = MonitorDpi {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
            scale: 1.25,
        };
        let b = MonitorDpi {
            left: 1920,
            top: 0,
            right: 4480,
            bottom: 1440,
            scale: 1.0,
        };
        let mut screen = WinScreen::new(0, 0, 4480, 1440);
        assert!(screen.update_monitors(vec![b, a], 1.0));
        assert!(
            !screen.update_monitors(vec![a, b], 1.0),
            "order-independent"
        );

        // Same physical geometry, secondary monitor DPI changed to 150%.
        let b_scaled = MonitorDpi { scale: 1.5, ..b };
        assert!(screen.update_monitors(vec![a, b_scaled], 1.0));
        assert!(!screen.update_monitors(vec![a, b_scaled], 1.0));

        // Transient empty reading during display reconfiguration preserves the
        // last known monitor table.
        assert!(!screen.update_monitors(Vec::new(), 1.0));
        assert_eq!(scale_for_point(&screen.monitors, 2200.0, 500.0, 1.0), 1.5);

        // Fallback scale changes still report dirty.
        assert!(screen.update_monitors(Vec::new(), 1.25));
    }

    fn non_transparent_bounds(pixmap: &tiny_skia::Pixmap, alpha_min: u8) -> Option<DirtyRect> {
        let w = pixmap.width() as i32;
        let mut out: Option<DirtyRect> = None;
        for (idx, px) in pixmap.data().chunks_exact(4).enumerate() {
            if px[3] < alpha_min {
                continue;
            }
            let x = idx as i32 % w;
            let y = idx as i32 / w;
            out = DirtyRect::union(
                out,
                Some(DirtyRect {
                    x0: x,
                    y0: y,
                    x1: x + 1,
                    y1: y + 1,
                }),
            );
        }
        out
    }

    #[test]
    fn cursor_dirty_rect_encloses_all_painted_pixels_at_hidpi_scales() {
        let (virt_x, virt_y, w, h) = (-600, -100, 1200, 900);
        for scale in [1.0_f32, 1.25, 1.5, 2.0, 3.0] {
            for (tip_x, tip_y) in [
                (-600.0, -100.0), // top-left corner (edge-clamped badge)
                (0.0, 350.0),     // center across negative origin
                (599.0, 799.0),   // bottom-right corner (edge-clamped badge)
            ] {
                let mut core = RenderStateCore::new(CursorConfig::default());
                core.badge_mode_override = Some(cursor_overlay::BadgeMode::Verbose);
                core.options_override = Some(cursor_overlay::CursorOptions::ALL_ON);
                core.motion.idle_hide_ms = 0.0;
                core.motion.effects = cursor_overlay::MotionEffects {
                    ripple: Some(true),
                    squish: Some(true),
                    ..Default::default()
                };
                core.apply_command_base(
                    OverlayCommand::SetSessionLabel("A very long public session label".into()),
                    false,
                    false,
                );
                core.apply_command_base(
                    OverlayCommand::ClickPulse { x: tip_x, y: tip_y },
                    false,
                    false,
                );
                core.tick_motion(0.2);

                let dirty = cursor_dirty_rect(&core, virt_x, virt_y, w, h, scale).unwrap();
                let mut pixmap = tiny_skia::Pixmap::new(w as u32, h as u32).unwrap();
                cursor_overlay::paint_cursor_with_scales(
                    &mut pixmap,
                    &core,
                    f64::from(virt_x),
                    f64::from(virt_y),
                    None,
                    1.0,
                    scale,
                    true,
                );
                let painted = non_transparent_bounds(&pixmap, 1).unwrap();
                assert!(
                    dirty.x0 <= painted.x0
                        && dirty.y0 <= painted.y0
                        && dirty.x1 >= painted.x1
                        && dirty.y1 >= painted.y1,
                    "scale={scale} tip=({tip_x}, {tip_y}): dirty {dirty:?} missed painted {painted:?}"
                );
            }
        }
    }

    #[test]
    fn composite_into_pixmap_scales_mixed_dpi_cursors_and_clears_transitions() {
        let mut map = RenderMap::new(CursorConfig::default(), WinScreen::new(-600, 0, 1200, 600));
        map.platform.update_monitors(
            vec![
                MonitorDpi {
                    left: -600,
                    top: 0,
                    right: 0,
                    bottom: 600,
                    scale: 1.0,
                },
                MonitorDpi {
                    left: 0,
                    top: 0,
                    right: 600,
                    bottom: 600,
                    scale: 2.0,
                },
            ],
            1.0,
        );

        for (key, tip_x, tip_y) in [("left", -300.0, 260.0), ("right", 300.0, 260.0)] {
            let entry = map.cursor_mut(key).unwrap();
            entry.core.options_override = Some(cursor_overlay::CursorOptions::NONE);
            entry.core.badge_mode_override = Some(cursor_overlay::BadgeMode::Verbose);
            entry.core.motion.idle_hide_ms = 0.0;
            entry.core.apply_command_base(
                OverlayCommand::SetSessionLabel(key.to_owned()),
                false,
                false,
            );
            entry.core.apply_command_base(
                OverlayCommand::ClickPulse { x: tip_x, y: tip_y },
                false,
                false,
            );
            entry.core.click_age = None;
        }

        let mut pixmap = tiny_skia::Pixmap::new(1200, 600).unwrap();
        let dirty_1 = composite_into_pixmap(&mut pixmap, &map, None);
        assert!(dirty_1.is_some());

        // Measure strongly visible bounds in the left (1x, x in 0..600) and
        // right (2x, x in 600..1200) halves independently.
        let half_bounds = |pm: &tiny_skia::Pixmap, x_range: std::ops::Range<i32>| {
            let w = pm.width() as i32;
            let mut out: Option<DirtyRect> = None;
            for y in 0..pm.height() as i32 {
                for x in x_range.clone() {
                    let a = pm.data()[((y * w + x) * 4 + 3) as usize];
                    if a > 96 {
                        out = DirtyRect::union(
                            out,
                            Some(DirtyRect {
                                x0: x,
                                y0: y,
                                x1: x + 1,
                                y1: y + 1,
                            }),
                        );
                    }
                }
            }
            out
        };
        let left = half_bounds(&pixmap, 0..600).unwrap();
        let right = half_bounds(&pixmap, 600..1200).unwrap();
        let left_h = (left.y1 - left.y0) as f64;
        let right_h = (right.y1 - right.y0) as f64;
        assert!(
            (right_h / left_h - 2.0).abs() < 0.25,
            "2x monitor cursor+badge height should roughly double 1x: left={left_h} right={right_h}"
        );

        // Move the right cursor onto the 1x left monitor; no ghost pixels may
        // remain on the 2x right monitor.
        let right_entry = map.cursor_mut("right").unwrap();
        right_entry.core.apply_command_base(
            OverlayCommand::ClickPulse {
                x: -420.0,
                y: 260.0,
            },
            false,
            false,
        );
        right_entry.core.click_age = None;
        let _dirty_2 = composite_into_pixmap(&mut pixmap, &map, dirty_1);
        let right_has_any_pixel =
            (0..600).any(|y| (600..1200).any(|x| pixmap.data()[(y * 1200 + x) * 4 + 3] > 0));
        assert!(
            !right_has_any_pixel,
            "no ghost pixels left after 2x -> 1x transition"
        );
    }

    #[test]
    fn seed_clamps_into_a_virtual_screen_left_of_the_primary() {
        let mut map = empty_map();
        map.platform.virt_x = -1920;
        map.platform.virt_w = 3840;
        map.platform.virt_h = 1080;
        let frame = map.platform.frame();
        assert!(map.seed_start_if_unplaced("sessA", -1800.0, 500.0, frame));
        assert_eq!(map.cursors["sessA"].core.pos, (-1918.0, 360.0));

        map.platform.virt_w = 0;
        assert_eq!(map.platform.frame(), None);
    }

    #[test]
    fn removal_through_the_adapter_resolves_no_pin_key() {
        let mut map = empty_map();
        let mut events = Vec::new();
        assert_eq!(
            apply_msg(&mut map, move_msg("sessA", 10.0, 10.0), &mut events).as_deref(),
            Some("sessA")
        );
        assert_eq!(
            apply_msg(
                &mut map,
                OverlayMsg::Remove("sessA".to_owned()),
                &mut events
            ),
            None
        );
        assert_eq!(map.last_active, None);
    }

    // Before the shared predicate, a landed Windows cursor dropped to the IDLE
    // cadence for the whole idle-hide delay and its resting bob froze. The bob
    // is `cursor.float`, on by default.
    #[test]
    fn resting_cursor_keeps_the_active_cadence_for_its_bob() {
        let mut map = empty_map();
        map.seed_start_if_unplaced("sessA", 60.0, 60.0, map.platform.frame());
        map.cursors.get_mut("sessA").unwrap().core.options_override =
            Some(cursor_overlay::CursorOptions::default());
        apply_msg(&mut map, move_msg("sessA", 10.0, 10.0), &mut Vec::new());
        settle(&mut map);
        let rs = &map.cursors["sessA"];
        assert!(rs.core.trajectory.is_none());
        assert_eq!(rs.core.idle_alpha, 1.0);
        assert!(rs.core.has_resting_motion());
        assert!(map.needs_frame_tick(), "the resting bob needs frames");
    }

    #[test]
    fn reduced_motion_countdown_parks_at_idle_cadence_but_fade_ticks() {
        let mut map = empty_map();
        map.seed_start_if_unplaced("sessA", 60.0, 60.0, map.platform.frame());
        map.cursors
            .get_mut("sessA")
            .unwrap()
            .core
            .visual
            .reduced_motion = cursor_overlay::ReducedMotion::On;
        apply_msg(&mut map, move_msg("sessA", 10.0, 10.0), &mut Vec::new());
        for _ in 0..2000 {
            map.tick_all(0.016);
            if !map.needs_frame_tick() {
                break;
            }
        }

        // Landed cursor at constant alpha 1.0, idle-hide pending: pixels
        // cannot change, so it must NOT demand frame ticks (the render-gate
        // fix), but it must still be ticked for wall-clock accrual.
        let rs = &map.cursors["sessA"];
        assert!(rs.core.trajectory.is_none());
        assert_eq!(rs.core.idle_alpha, 1.0);
        assert!(!map.needs_frame_tick());
        assert!(rs.in_idle_countdown());
        let rs = map.cursors.get_mut("sessA").unwrap();
        rs.core.pos = (-200.0, -200.0);
        assert!(rs.in_idle_countdown());
        rs.core.placed = false;
        assert!(!rs.in_idle_countdown());
        rs.core.placed = true;

        // The fade animates pixels, so frame ticks return until alpha ~0.
        let rs = map.cursors.get_mut("sessA").unwrap();
        rs.core.idle_secs = rs.core.motion.idle_hide_ms / 1000.0;
        rs.tick(0.016);
        assert!(rs.core.idle_alpha < 1.0 && rs.core.idle_alpha >= 0.004);
        assert!(rs.needs_frame_tick());
        assert!(!rs.in_idle_countdown());

        for _ in 0..60 {
            map.tick_all(0.016);
        }
        assert!(
            !map.needs_frame_tick(),
            "fully faded cursor must be quiescent"
        );
    }

    #[test]
    fn set_enabled_with_refuses_when_overlay_cannot_accept_commands() {
        let render = Mutex::new(Some(empty_map()));
        assert_eq!(
            set_enabled_with(None, &render, "s".to_owned(), true),
            Err(OverlayUnavailableReason::NotEnabledByHost)
        );
        assert!(!render
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .cursors
            .contains_key("s"));

        let (tx, _rx) = std::sync::mpsc::sync_channel::<OverlayMsg>(1);
        let cleared: Mutex<Option<RenderMap>> = Mutex::new(None);
        assert_eq!(
            set_enabled_with(Some(&tx), &cleared, "s".to_owned(), true),
            Err(OverlayUnavailableReason::RendererStopped)
        );

        let (tx, rx) = std::sync::mpsc::sync_channel::<OverlayMsg>(1);
        drop(rx);
        assert_eq!(
            set_enabled_with(Some(&tx), &render, "s".to_owned(), false),
            Err(OverlayUnavailableReason::RendererStopped)
        );
        assert!(render.lock().unwrap().as_ref().unwrap().is_enabled("s"));

        let (tx, _rx) = std::sync::mpsc::sync_channel::<OverlayMsg>(1);
        tx.try_send(OverlayMsg::Wake).unwrap();
        assert_eq!(
            set_enabled_with(Some(&tx), &render, "s".to_owned(), false),
            Err(OverlayUnavailableReason::CommandQueueFull)
        );
        assert!(render.lock().unwrap().as_ref().unwrap().is_enabled("s"));
    }

    #[test]
    fn set_enabled_with_updates_render_and_queues_command_when_healthy() {
        let (tx, rx) = std::sync::mpsc::sync_channel::<OverlayMsg>(4);
        let render = Mutex::new(Some(empty_map()));

        set_enabled_with(Some(&tx), &render, "alpha".to_owned(), false).unwrap();
        assert!(!render.lock().unwrap().as_ref().unwrap().is_enabled("alpha"));
        assert!(render.lock().unwrap().as_ref().unwrap().is_enabled("beta"));
        assert!(matches!(
            rx.try_recv(),
            Ok(OverlayMsg::Cmd(KeyedOverlayCommand {
                ref key,
                cmd: OverlayCommand::SetEnabled(false),
            })) if key == "alpha"
        ));

        set_enabled_with(Some(&tx), &render, "alpha".to_owned(), true).unwrap();
        assert!(render.lock().unwrap().as_ref().unwrap().is_enabled("alpha"));
        assert!(matches!(
            rx.try_recv(),
            Ok(OverlayMsg::Cmd(KeyedOverlayCommand {
                ref key,
                cmd: OverlayCommand::SetEnabled(true),
            })) if key == "alpha"
        ));

        let refusal =
            crate::tools::cursor_overlay_unavailable(OverlayUnavailableReason::NotEnabledByHost);
        assert_eq!(refusal.is_error, Some(true));
        let body = refusal.structured_content.unwrap();
        assert_eq!(body["refusal"]["code"], "facility_unavailable");
        assert_eq!(body["refusal"]["facility"], "windows_cursor_overlay");
        assert_eq!(body["refusal"]["reason"], "not_enabled_by_host");
    }

    #[tokio::test]
    async fn set_enabled_refuses_human_origin_sessions() {
        use cua_driver_core::agent_cursor::{forget_input_origin, set_input_origin, InputOrigin};
        let session = "win-overlay-human-set-enabled";
        set_input_origin(session, InputOrigin::Human);
        let result = set_enabled(session.to_owned(), true).await;
        forget_input_origin(session);
        assert_eq!(result, Err(OverlayUnavailableReason::SuppressedForSession));
    }
}
