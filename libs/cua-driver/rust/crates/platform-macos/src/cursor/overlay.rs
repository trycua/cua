// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS agent-cursor overlay — transparent click-through NSWindow.
//!
//! ## Architecture
//!
//! The MCP/tokio server runs on a **background thread** (spawned in
//! `cua-driver/src/main.rs`).  AppKit MUST run on the **main thread**.
//! The two sides communicate through [`cursor_overlay::Overlay`]:
//!
//! - MCP tool calls → `send_command(OverlayCommand)` → its queue
//! - main thread → `run_on_main_thread()` → starts the loop that drains it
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

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::hash::{Hash, Hasher};
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use cua_driver_core::agent_cursor::{OverlayHostState, OverlayUnavailableReason};
use cursor_overlay::{
    CursorConfig, CursorKey, KeyedOverlayCommand, MsgOutcome, Overlay, OverlayCommand, OverlayMsg,
    PinSlot, RenderEntry, RenderStateCore, ScreenFrame, SurfaceGeometry, ZOrderEnforcer,
    DEFAULT_CURSOR_KEY,
};

pub(crate) use cursor_overlay::draws_cursor;

use crate::cursor::display_layout::DisplayLayout;

/// macOS overlay channel message. Reuses [`Overlay`]'s message type parameter
/// so `GlideTo` travels in FIFO order over the existing non-blocking queue
/// without locking `OVERLAY.map` on the calling worker thread.
#[derive(Debug, Clone)]
pub(crate) enum MacOverlayMsg {
    Base(OverlayMsg),
    GlideTo {
        key: CursorKey,
        x: f64,
        y: f64,
        target: Option<[f64; 4]>,
    },
}

impl From<OverlayMsg> for MacOverlayMsg {
    fn from(msg: OverlayMsg) -> Self {
        Self::Base(msg)
    }
}

pub(crate) static OVERLAY: Overlay<RenderState, MacScreen, MacOverlayMsg> = Overlay::new();
/// The overlay's own windows, main display first. They outlive a renderer
/// that stopped.
static WINDOW_IDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

/// Whether the overlay windows are ordered in, as `request << 2 | state`.
/// The render loop requests a show under a new request id; the main queue
/// settles that request once, confirming it when AppKit ordered the windows
/// in or rejecting it when the pin target left the stack, and the loop then
/// retries. A callback from an older request cannot settle a newer one, and
/// a repin never settles a show.
static OVERLAY_ORDER: AtomicU64 = AtomicU64::new(ORDERED_OUT);
/// Monotonic counter bumped on `_dispatch_main_q` whenever overlay surfaces
/// are replaced or disposed, so an off-main-queue pin callback can never
/// dereference a freed `NSWindow`.
static SURFACE_GENERATION: AtomicU64 = AtomicU64::new(0);
/// Monotonic counter bumped whenever the overlay is hidden, rebuilt, or raised
/// unpinned, so an older in-flight pin cannot re-order the overlay back in.
static OVERLAY_ORDER_EPOCH: AtomicU64 = AtomicU64::new(0);
const ORDERED_OUT: u64 = 0;
const SHOW_REQUESTED: u64 = 1;
const ORDERED_IN: u64 = 2;

/// Monotonic counter bumped on `NSWorkspaceActiveSpaceDidChangeNotification` so
/// Space switches invalidate confirmed pin checks even when `DesktopState`
/// window/focus epochs do not advance.
static SPACE_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Monotonic counter bumped on `NSWorkspace` lifecycle notifications
/// (deactivate, hide, unhide, terminate, session active/resign) that can alter
/// `frontmost_pid` or the layer-0 stack without emitting an activation or
/// Space-change notification.
static WORKSPACE_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Set after [`install_activation_repin_observer`] finishes registering every
/// `NSWorkspace` observer and bumping the startup epochs so pins resolved
/// during startup cannot be confirmed before observers are active.
static WORKSPACE_OBSERVERS_INSTALLED: AtomicBool = AtomicBool::new(false);
/// Monotonic counter bumped on every [`request_repin`] call (including when
/// `Dispatch::draw_cursor()` is false), on global mouse-down events, and on
/// [`invalidate_confirmed_pin`] so an in-flight pin resolution started before
/// the transition cannot record a stale confirmed pin afterward.
static REPIN_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Bounded safety TTL for a confirmed overlay pin (matching
/// `FRONTMOST_PID_CACHE_TTL` and `PRIMED_KEY_WINDOWS_TTL`), so an
/// already-frontmost target that self-raises under targeted event delivery
/// without emitting an AX, workspace, or global mouse-down notification is
/// re-verified on the next command.
const CONFIRMED_PIN_TTL: Duration = Duration::from_secs(10);

const WORKSPACE_LIFECYCLE_INVALIDATION_NOTIFICATIONS: &[&str] = &[
    "NSWorkspaceDidDeactivateApplicationNotification",
    "NSWorkspaceDidHideApplicationNotification",
    "NSWorkspaceDidUnhideApplicationNotification",
    "NSWorkspaceDidTerminateApplicationNotification",
    "NSWorkspaceSessionDidBecomeActiveNotification",
    "NSWorkspaceSessionDidResignActiveNotification",
];

/// Structural/lifecycle epochs that must remain unchanged for a confirmed
/// overlay pin to stay valid without re-scanning `CGWindowListCopyWindowInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PinEpochs {
    target_pid: u32,
    observer_generation: u64,
    windows_epoch: u64,
    focus_epoch: u64,
    space_epoch: u64,
    workspace_epoch: u64,
    repin_epoch: u64,
    surface_generation: u64,
    order_epoch: u64,
}

#[derive(Debug, Clone, Copy)]
struct PinEpochSample {
    desktop_connected: bool,
    workspace_observers_installed: bool,
    stacking_observer: Option<(u32, u64)>,
    windows_epoch: u64,
    focus_epoch: u64,
    space_epoch: u64,
    workspace_epoch: u64,
    repin_epoch: u64,
    surface_generation: u64,
    order_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConfirmedPin {
    wid: u64,
    epochs: PinEpochs,
    confirmed_at: Instant,
}

static CONFIRMED_PIN: Mutex<Option<ConfirmedPin>> = Mutex::new(None);

fn sample_pin_epochs_from(sample: PinEpochSample) -> Option<PinEpochs> {
    if !sample.desktop_connected || !sample.workspace_observers_installed {
        return None;
    }
    let (target_pid, observer_generation) = sample.stacking_observer?;
    if target_pid == 0 {
        return None;
    }
    Some(PinEpochs {
        target_pid,
        observer_generation,
        windows_epoch: sample.windows_epoch,
        focus_epoch: sample.focus_epoch,
        space_epoch: sample.space_epoch,
        workspace_epoch: sample.workspace_epoch,
        repin_epoch: sample.repin_epoch,
        surface_generation: sample.surface_generation,
        order_epoch: sample.order_epoch,
    })
}

fn sample_pin_epochs_for_observer(
    stacking_observer: Option<(u32, u64)>,
    surface_generation: u64,
    order_epoch: u64,
) -> Option<PinEpochs> {
    let workspace_observers_installed = WORKSPACE_OBSERVERS_INSTALLED.load(Ordering::Acquire);
    if !workspace_observers_installed || stacking_observer.is_none() {
        return None;
    }
    let snap = cua_driver_core::desktop_state::desktop().snapshot();
    sample_pin_epochs_from(PinEpochSample {
        desktop_connected: snap.connected,
        workspace_observers_installed,
        stacking_observer,
        windows_epoch: snap.windows_epoch,
        focus_epoch: snap.focus_epoch,
        space_epoch: SPACE_EPOCH.load(Ordering::Acquire),
        workspace_epoch: WORKSPACE_EPOCH.load(Ordering::Acquire),
        repin_epoch: REPIN_EPOCH.load(Ordering::Acquire),
        surface_generation,
        order_epoch,
    })
}

fn sample_pin_epochs_for_pid(
    target_pid: u32,
    surface_generation: u64,
    order_epoch: u64,
) -> Option<PinEpochs> {
    let observer_generation = crate::events::active_stacking_observer_generation(target_pid)?;
    sample_pin_epochs_for_observer(
        Some((target_pid, observer_generation)),
        surface_generation,
        order_epoch,
    )
}

fn load_confirmed_pin() -> Option<ConfirmedPin> {
    *CONFIRMED_PIN.lock().unwrap_or_else(|e| e.into_inner())
}

fn clear_confirmed_pin_in(slot: &Mutex<Option<ConfirmedPin>>) {
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
}

fn clear_confirmed_pin() {
    clear_confirmed_pin_in(&CONFIRMED_PIN);
}

fn clear_confirmed_pin_if_in(slot: &Mutex<Option<ConfirmedPin>>, expected: ConfirmedPin) {
    let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
    if *guard == Some(expected) {
        *guard = None;
    }
}

fn clear_confirmed_pin_if(expected: ConfirmedPin) {
    clear_confirmed_pin_if_in(&CONFIRMED_PIN, expected);
}

fn invalidate_confirmed_pin_in(repin_epoch: &AtomicU64, confirmed: &Mutex<Option<ConfirmedPin>>) {
    // Advance the epoch before clearing so a concurrent confirmation check
    // cannot observe the old epoch after the clear.
    repin_epoch.fetch_add(1, Ordering::AcqRel);
    clear_confirmed_pin_in(confirmed);
}

/// Invalidate any confirmed overlay pin without waking the render loop. Safe
/// to call from `CFRunLoopGetMain()` (no IPC, strict leaf mutex).
pub(crate) fn invalidate_confirmed_pin() {
    invalidate_confirmed_pin_in(&REPIN_EPOCH, &CONFIRMED_PIN);
}

fn expected_epochs_for_target(
    wid: u64,
    order: PinOrder,
    is_promoted: bool,
    target_pid: Option<u32>,
    epochs_before: Option<PinEpochs>,
) -> Option<(u32, PinEpochs)> {
    // Only confirm direct `PinOrder::Above` pins for the requested window:
    // `PinOrder::Below` is anchored to an unwatched frontmost application.
    if wid == 0 || is_promoted {
        return None;
    }
    match order {
        PinOrder::Above { target_wid, .. } if target_wid == wid => {}
        PinOrder::Above { .. } | PinOrder::Below { .. } => return None,
    }
    let pid = target_pid.filter(|&pid| pid != 0)?;
    let epochs = epochs_before.filter(|epochs| epochs.target_pid == pid)?;
    Some((pid, epochs))
}

fn maybe_confirm_pin_in(
    slot: &Mutex<Option<ConfirmedPin>>,
    wid: u64,
    expected: Option<PinEpochs>,
    current: Option<PinEpochs>,
    settled_ordered_in: bool,
    confirmed_at: Instant,
) -> bool {
    let Some(epochs) = expected else {
        return false;
    };
    if wid == 0 || !settled_ordered_in || current != Some(epochs) {
        return false;
    }
    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(ConfirmedPin {
        wid,
        epochs,
        confirmed_at,
    });
    true
}

#[allow(clippy::too_many_arguments)]
fn update_confirmed_pin_for_action_in(
    slot: &Mutex<Option<ConfirmedPin>>,
    wid: u64,
    action: &ResolvedPinAction,
    target_pid: Option<u32>,
    epochs_before: Option<PinEpochs>,
    sample_current: impl FnOnce(u32) -> Option<PinEpochs>,
    settled_ordered_in: bool,
    confirmed_at: Instant,
) -> bool {
    match action {
        ResolvedPinAction::AlreadyOrdered { order, promoted } => {
            if let Some((pid, expected)) = expected_epochs_for_target(
                wid,
                *order,
                promoted.is_some(),
                target_pid,
                epochs_before,
            ) {
                maybe_confirm_pin_in(
                    slot,
                    wid,
                    Some(expected),
                    sample_current(pid),
                    settled_ordered_in,
                    confirmed_at,
                )
            } else {
                clear_confirmed_pin_in(slot);
                false
            }
        }
        ResolvedPinAction::Order { .. }
        | ResolvedPinAction::RaiseUnpinned { .. }
        | ResolvedPinAction::Skip => {
            clear_confirmed_pin_in(slot);
            false
        }
    }
}

fn update_confirmed_pin_for_action(
    wid: u64,
    action: &ResolvedPinAction,
    target_pid: Option<u32>,
    epochs_before: Option<PinEpochs>,
    confirmed_at: Instant,
) {
    let _ = update_confirmed_pin_for_action_in(
        &CONFIRMED_PIN,
        wid,
        action,
        target_pid,
        epochs_before,
        |pid| {
            sample_pin_epochs_for_pid(
                pid,
                SURFACE_GENERATION.load(Ordering::Acquire),
                OVERLAY_ORDER_EPOCH.load(Ordering::Acquire),
            )
        },
        order_state() == ORDERED_IN,
        confirmed_at,
    );
}

fn advance_order_epoch_in(order_epoch: &AtomicU64, confirmed: &Mutex<Option<ConfirmedPin>>) -> u64 {
    // Advance the epoch before clearing so a concurrent confirmation check
    // cannot observe the old epoch after the clear.
    let next = order_epoch.fetch_add(1, Ordering::AcqRel).wrapping_add(1);
    clear_confirmed_pin_in(confirmed);
    next
}

fn advance_order_epoch() -> u64 {
    advance_order_epoch_in(&OVERLAY_ORDER_EPOCH, &CONFIRMED_PIN)
}

/// Wake the overlay render loop after a CoreGraphics display reconfiguration so
/// it checks `display_layout::active_layout` without 4 Hz polling. Safe to call
/// from `CGDisplayRegisterReconfigurationCallback` (no CoreGraphics calls, no
/// blocking).
pub(crate) fn notify_display_reconfiguration() {
    OVERLAY.ask(&OVERLAY.refit);
}

fn order_state() -> u64 {
    OVERLAY_ORDER.load(Ordering::Acquire) & 3
}

fn settle_show_in(order: &AtomicU64, request: Option<u64>, ordered: bool) {
    let Some(request) = request else {
        return;
    };
    let settled = if ordered { ORDERED_IN } else { ORDERED_OUT };
    let _ = order.compare_exchange(
        (request << 2) | SHOW_REQUESTED,
        (request << 2) | settled,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
}

fn settle_show(request: Option<u64>, ordered: bool) {
    settle_show_in(&OVERLAY_ORDER, request, ordered);
}

fn request_repin_with(
    draw_cursor: bool,
    repin_epoch: &AtomicU64,
    confirmed: &Mutex<Option<ConfirmedPin>>,
    ask_repin: impl FnOnce(),
) {
    // Always bump `REPIN_EPOCH` and clear `CONFIRMED_PIN` before checking
    // `draw_cursor`: a `DesktopMode::Foreground` call can raise a window over
    // an already-visible overlay from another session or an explicit cursor.
    invalidate_confirmed_pin_in(repin_epoch, confirmed);
    if !draw_cursor {
        return;
    }
    ask_repin();
}

/// Re-order the overlay above its pinned window. Call after raising a window
/// for input: the raise puts it over the normal-level overlay, and a resting
/// cursor's parked render loop would otherwise leave it covered.
pub(crate) fn request_repin() {
    request_repin_with(
        cua_driver_core::desktop_state::Dispatch::draw_cursor(),
        &REPIN_EPOCH,
        &CONFIRMED_PIN,
        || OVERLAY.ask(&OVERLAY.repin),
    );
}

fn on_active_space_changed_in(
    space_epoch: &AtomicU64,
    confirmed: &Mutex<Option<ConfirmedPin>>,
    notify_repin: impl FnOnce(),
) {
    space_epoch.fetch_add(1, Ordering::AcqRel);
    clear_confirmed_pin_in(confirmed);
    notify_repin();
}

fn on_active_space_changed() {
    on_active_space_changed_in(&SPACE_EPOCH, &CONFIRMED_PIN, request_repin);
}

fn on_workspace_lifecycle_changed_in(
    workspace_epoch: &AtomicU64,
    confirmed: &Mutex<Option<ConfirmedPin>>,
    invalidate_frontmost: impl FnOnce(),
) {
    // Invalidate `frontmost_pid_cache` first because
    // `apps::ensure_frontmost_pid_observer` listens on its own serial
    // `NSOperationQueue` and may run after this block.
    invalidate_frontmost();
    workspace_epoch.fetch_add(1, Ordering::AcqRel);
    clear_confirmed_pin_in(confirmed);
}

fn on_workspace_lifecycle_changed() {
    on_workspace_lifecycle_changed_in(
        &WORKSPACE_EPOCH,
        &CONFIRMED_PIN,
        crate::apps::invalidate_frontmost_pid_cache,
    );
}

fn mark_workspace_observers_installed_in(
    installed: &AtomicBool,
    space_epoch: &AtomicU64,
    workspace_epoch: &AtomicU64,
    repin_epoch: &AtomicU64,
    confirmed: &Mutex<Option<ConfirmedPin>>,
) {
    space_epoch.fetch_add(1, Ordering::AcqRel);
    workspace_epoch.fetch_add(1, Ordering::AcqRel);
    repin_epoch.fetch_add(1, Ordering::AcqRel);
    clear_confirmed_pin_in(confirmed);
    installed.store(true, Ordering::Release);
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
    // `apps::ensure_frontmost_pid_observer` listens on its own serial
    // `NSOperationQueue`; invalidate before waking the pin worker so a repin
    // delivered first never reads the pre-activation frontmost pid.
    crate::apps::invalidate_frontmost_pid_cache();
    if activated_pid != own_pid {
        crate::input::skylight::invalidate_primed_key_windows();
        request_repin();
    }
}

/// Observe `NSWorkspace` activation, Space-change, and lifecycle notifications
/// (`WORKSPACE_LIFECYCLE_INVALIDATION_NOTIFICATIONS`) for the process
/// lifetime. All blocks run on a private serial background queue, so they need
/// no running main run loop, and every handler is thread-safe.
fn install_activation_repin_observer() {
    use block2::RcBlock;
    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{
        NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification, NSWorkspaceApplicationKey,
        NSWorkspaceDidActivateApplicationNotification,
    };
    use objc2_foundation::{NSNotification, NSOperationQueue, NSString};

    let own_pid = std::process::id() as i32;
    let block = RcBlock::new(move |note: NonNull<NSNotification>| {
        // SAFETY: AppKit lends the notification for the duration of the block.
        let note = unsafe { note.as_ref() };
        let Some(info) = (unsafe { note.userInfo() }) else {
            on_workspace_lifecycle_changed();
            return;
        };
        let app: *mut AnyObject =
            unsafe { msg_send![&*info, objectForKey: NSWorkspaceApplicationKey] };
        if app.is_null() {
            on_workspace_lifecycle_changed();
            return;
        }
        let pid: i32 = unsafe { msg_send![app, processIdentifier] };
        repin_on_application_activation(pid, own_pid);
    });
    let space_block = RcBlock::new(|_note: NonNull<NSNotification>| {
        on_active_space_changed();
    });
    let lifecycle_block = RcBlock::new(|_note: NonNull<NSNotification>| {
        on_workspace_lifecycle_changed();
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
        let space_token = center.addObserverForName_object_queue_usingBlock(
            Some(NSWorkspaceActiveSpaceDidChangeNotification),
            None,
            Some(&queue),
            &space_block,
        );
        for &name in WORKSPACE_LIFECYCLE_INVALIDATION_NOTIFICATIONS {
            let ns_name = NSString::from_str(name);
            let lifecycle_token = center.addObserverForName_object_queue_usingBlock(
                Some(&ns_name),
                None,
                Some(&queue),
                &lifecycle_block,
            );
            std::mem::forget(lifecycle_token);
        }
        // Process-lifetime observers: never torn down.
        std::mem::forget(token);
        std::mem::forget(space_token);
        std::mem::forget(queue);
    }
    // Bump epochs, clear any prior confirmation, and flip installed only after
    // every observer is registered so transitions during startup cannot leave
    // a stale confirmation behind.
    mark_workspace_observers_installed_in(
        &WORKSPACE_OBSERVERS_INSTALLED,
        &SPACE_EPOCH,
        &WORKSPACE_EPOCH,
        &REPIN_EPOCH,
        &CONFIRMED_PIN,
    );
}

/// Serialises tests that read or clear the process-wide repin request.
#[cfg(test)]
pub(crate) static REPIN_TEST_LOCK: Mutex<()> = Mutex::new(());

/// Read and clear the pending repin request.
#[cfg(test)]
pub(crate) fn take_repin_request() -> bool {
    OVERLAY.repin.take()
}

/// How often an active render loop puts the overlay above its target again,
/// in case something covered it unnoticed.
const REPIN_PERIOD: Duration = Duration::from_secs(1);

pub(crate) fn is_overlay_window(window_id: u32) -> bool {
    window_id != 0 && WINDOW_IDS.lock().unwrap().contains(&window_id)
}

/// Main-display overlay, for the main-display capture exclusion filter.
pub(crate) fn overlay_window_id() -> Option<u32> {
    WINDOW_IDS.lock().unwrap().first().copied()
}

/// The layer update reaches WindowServer asynchronously, so a frame that just
/// cleared is still treated as visible this long.
const OVERLAY_CLEAR_GRACE: Duration = Duration::from_millis(250);

/// No overlay pixels are painted and no clear-grace window is active.
const PAINT_STATE_CLEAN: u64 = 0;
/// Overlay pixels may be visible (uninitialized, actively painting, or renderer
/// stopped with its last frame left on screen). Values in
/// `1..PAINT_STATE_ALWAYS_EXCLUDE` encode `clear_ms + 1` relative to
/// [`PAINT_EPOCH`].
const PAINT_STATE_ALWAYS_EXCLUDE: u64 = u64::MAX;

static PAINT_EPOCH: OnceLock<Instant> = OnceLock::new();
static OVERLAY_PAINT_STATE: AtomicU64 = AtomicU64::new(PAINT_STATE_ALWAYS_EXCLUDE);

fn paint_now_ms() -> u64 {
    let epoch = *PAINT_EPOCH.get_or_init(Instant::now);
    u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
}

fn encode_paint_clear_ms(now_ms: u64) -> u64 {
    now_ms.saturating_add(1).min(PAINT_STATE_ALWAYS_EXCLUDE - 1)
}

fn paint_state_may_show_pixels(state: u64, now_ms: u64) -> bool {
    match state {
        PAINT_STATE_CLEAN => false,
        PAINT_STATE_ALWAYS_EXCLUDE => true,
        encoded => {
            let cleared_ms = encoded - 1;
            let grace_ms = u64::try_from(OVERLAY_CLEAR_GRACE.as_millis()).unwrap_or(u64::MAX);
            // Fail closed if a caller supplies an earlier timestamp. Use `<=`
            // so up to 0.999 ms of floor-truncation in `paint_now_ms()` never
            // shortens the clear-grace window below `OVERLAY_CLEAR_GRACE`.
            now_ms
                .checked_sub(cleared_ms)
                .is_none_or(|elapsed| elapsed <= grace_ms)
        }
    }
}

/// Whether overlay pixels may be on screen right now: a cursor, its session
/// pill, a fade, or a focus rect. Desktop captures only need to exclude the
/// overlay window when this is true. Lock-free so capture never blocks on the
/// overlay render loop mutex.
pub(crate) fn overlay_may_show_pixels() -> bool {
    let state = OVERLAY_PAINT_STATE.load(Ordering::Acquire);
    match state {
        PAINT_STATE_CLEAN => false,
        // Before `init()`, while painting, or after a stopped renderer leaves
        // its last frame on screen.
        PAINT_STATE_ALWAYS_EXCLUDE => true,
        _ => paint_state_may_show_pixels(state, paint_now_ms()),
    }
}

fn contains(f: ScreenFrame, (x, y): (f64, f64)) -> bool {
    x >= f.x && x < f.x + f.width && y >= f.y && y < f.y + f.height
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

fn single_cursor_raw_bounds(rs: &RenderState, geometry: SurfaceGeometry) -> Option<ScreenFrame> {
    let frame = geometry.frame;
    rs.core
        .paint_bounds(frame, geometry.scale, contains(frame, rs.core.pos))
}

fn rects_intersect(a: ScreenFrame, b: ScreenFrame) -> bool {
    a.x < b.x + b.width && a.x + a.width > b.x && a.y < b.y + b.height && a.y + a.height > b.y
}

fn cursor_paint_bounds<'a>(
    cursors: impl Iterator<Item = &'a RenderState>,
    geometry: SurfaceGeometry,
) -> Option<ScreenFrame> {
    ScreenFrame::union(cursors.filter_map(|rs| single_cursor_raw_bounds(rs, geometry)))?
        .round_out_within(geometry.frame)
}

fn tile_has_pixels(tile: &PaintTile) -> bool {
    tile.pixmap.pixels().iter().any(|pixel| pixel.alpha() > 0)
}

/// Whether any composed tile holds a visible pixel. The overlay windows stay
/// ordered out while none does.
fn tiles_have_pixels<'a>(tiles: impl IntoIterator<Item = &'a Option<PaintTile>>) -> bool {
    tiles.into_iter().flatten().any(tile_has_pixels)
}

/// One frame's pixels and where they sit on their display.
struct PaintTile {
    /// `[left, top, width, height]` in display-local points.
    frame: [f64; 4],
    scale: f64,
    pixmap: tiny_skia::Pixmap,
}

#[cfg(test)]
fn paint_tile_for(map: &RenderMap, geometry: SurfaceGeometry) -> Option<PaintTile> {
    cursor_tile(map.cursors.values(), geometry)
}

fn rasterize_tile<'a>(
    cursors: impl Iterator<Item = &'a RenderState>,
    geometry: SurfaceGeometry,
    bounds: ScreenFrame,
) -> Option<PaintTile> {
    let scale = geometry.scale.max(1.0);
    let mut pixmap = tiny_skia::Pixmap::new(
        (bounds.width * scale).ceil() as u32,
        (bounds.height * scale).ceil() as u32,
    )?;
    paint_surface(
        &mut pixmap,
        cursors,
        (bounds.x, bounds.y),
        scale as f32,
        geometry.frame,
    );
    Some(PaintTile {
        frame: [
            bounds.x - geometry.frame.x,
            bounds.y - geometry.frame.y,
            bounds.width,
            bounds.height,
        ],
        scale,
        pixmap,
    })
}

/// The composed tile of `cursors` on one display.
fn cursor_tile<'a>(
    cursors: impl Iterator<Item = &'a RenderState> + Clone,
    geometry: SurfaceGeometry,
) -> Option<PaintTile> {
    let bounds = cursor_paint_bounds(cursors.clone(), geometry)?;
    rasterize_tile(cursors, geometry, bounds)
}

/// What the overlay draws on, kept beside the cursors.
#[derive(Default)]
pub(crate) struct MacScreen {
    /// The displays the current windows cover; none until AppKit is up.
    layout: DisplayLayout,
    /// Whether the last composed frame could hold visible pixels.
    /// Mirrored into `OVERLAY_PAINT_STATE` along with the clear-grace deadline.
    paints: bool,
}

type RenderMap = cursor_overlay::RenderMap<RenderState, MacScreen>;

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

fn overlay_window_ids(surfaces: &[DisplaySurface]) -> Vec<u32> {
    surfaces.iter().map(|s| s.window_id).collect()
}

/// Whether this cursor alone puts pixels on one of these displays, composed
/// exactly as the overlay composes it, so showing the overlay for it is
/// visible.
fn cursor_paints_on_a_display(
    state: &RenderState,
    mut displays: impl Iterator<Item = SurfaceGeometry>,
) -> bool {
    state.core.is_shown()
        && displays
            .any(|geometry| tiles_have_pixels(&[cursor_tile(std::iter::once(state), geometry)]))
}

/// Collect fallback cursors in reverse iteration order for a pending pinned
/// show, skipping the current owner and avoiding per-cursor rasterization when
/// at most one cursor exists.
fn collect_fallback_candidates_with(
    map: &RenderMap,
    owner: Option<&CursorKey>,
    mut paints: impl FnMut(&RenderState) -> bool,
) -> Vec<(CursorKey, Option<u64>)> {
    if map.cursors.len() <= 1 {
        return Vec::new();
    }
    map.cursors
        .iter()
        .rev()
        .filter(|(k, rs)| owner != Some(*k) && paints(rs))
        .map(|(k, rs)| (k.clone(), rs.core.pinned_wid))
        .collect()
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

/// Initialise global overlay state (call once, before run_on_main_thread).
pub fn init(cfg: CursorConfig) {
    let enabled = cfg.enabled;
    if OVERLAY.init(cfg, MacScreen::default()) {
        let _ = PAINT_EPOCH.get_or_init(Instant::now);
        OVERLAY_PAINT_STATE.store(PAINT_STATE_CLEAN, Ordering::Release);
        if enabled {
            OVERLAY.state.mark_starting();
        } else {
            OVERLAY
                .state
                .mark_unavailable(OverlayUnavailableReason::NotEnabledByHost);
        }
    }
    cursor_overlay::install_event_sink(send_command);
}

/// Send a keyed command from any thread (MCP tool, etc.).  Non-blocking; drops
/// if the channel is full (old commands are less important than new ones).
pub fn send_command(key: CursorKey, cmd: OverlayCommand) {
    OVERLAY.send(key, cmd);
}

/// Remove an ended session's cursor.
pub fn remove_cursor(key: CursorKey) {
    OVERLAY.post(OverlayMsg::Remove(key));
}

/// Let an explicitly revived session draw a cursor again.
pub fn revive_cursor(key: CursorKey) {
    OVERLAY.post(OverlayMsg::Revive(key));
}

/// Glide `key`'s cursor to `(x, y)` without holding up the calling action.
/// `target` is the frame of the element it moves to, if known.
pub fn animate_cursor_to(key: CursorKey, x: f64, y: f64, target: Option<[f64; 4]>) {
    enqueue_glide_to(&OVERLAY, key, x, y, target);
}

fn enqueue_glide_to(
    overlay: &Overlay<RenderState, MacScreen, MacOverlayMsg>,
    key: CursorKey,
    x: f64,
    y: f64,
    target: Option<[f64; 4]>,
) {
    if !draws_cursor(&key) {
        return;
    }
    if let Some(tx) = overlay.queue.get() {
        let _ = tx.try_send(MacOverlayMsg::GlideTo { key, x, y, target });
    }
}

/// Block the calling thread (must be the OS main thread) running the AppKit
/// event loop and the overlay window.  Never returns normally: when the overlay
/// is disabled, there is no graphic-session access, or AppKit exits early, it
/// falls through to [`crate::run_main_runloop`] so `CFRunLoopGetMain()` and
/// `_dispatch_main_q` stay pumped without initializing `NSApplication`.
///
/// Call this from `main()` after spawning the tokio background thread.
pub fn run_on_main_thread() {
    // Without a receiver, init() was never called: no overlay.
    let receiver = OVERLAY.receiver.lock().unwrap().take();
    let enabled = OVERLAY.read(|map| map.template.enabled) == Some(true);
    let (Some(rx), true) = (receiver, enabled) else {
        OVERLAY
            .state
            .mark_unavailable(OverlayUnavailableReason::NotEnabledByHost);
        crate::run_main_runloop();
        return;
    };

    // AppKit's `+[NSApplication sharedApplication]` registers the process with
    // the Window Server and ABORTS the whole process (SIGABRT in
    // `_RegisterApplication`) when there's no graphic-session access — e.g.
    // `mcp` run as a stdio child from SSH, a LaunchDaemon, or headless CI.
    // Detect that without touching AppKit and pump only `CFRunLoopGetMain()` /
    // `_dispatch_main_q` while the worker keeps serving (and without returning
    // early to callers that rely on this call owning the main thread). See
    // issue #1724.
    if !crate::session::has_graphic_access() {
        tracing::warn!(
            "no Window Server / graphic-session access — skipping cursor \
             overlay and running headless (issue #1724)"
        );
        OVERLAY
            .state
            .mark_unavailable(OverlayUnavailableReason::NoGraphicAccess);
        crate::run_main_runloop();
        return;
    }

    // ------------------------------------------------------------------
    // AppKit setup (all on the main thread).
    // ------------------------------------------------------------------
    unsafe { run_appkit(rx) };
    // Keep pumping `CFRunLoopGetMain()` / `_dispatch_main_q` if `run_appkit`
    // returned early (e.g. `NoDisplay`, `SpawnFailed`) or `NSApp.run()` exited.
    crate::run_main_runloop();
}

// ── Animation / render state ──────────────────────────────────────────────
//
// The platform-agnostic fields + tick + apply_command + render pipeline live
// in `cursor_overlay::render_state` (2026-05 dedup audit).

pub(crate) struct RenderState {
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

    fn apply_command(&mut self, cmd: OverlayCommand) -> bool {
        // macOS uses the sentinel-snap variants of MoveTo / ClickPulse:
        //   - MoveTo only snaps `self.pos` if the cursor is still at the
        //     off-screen sentinel `(-200, -200)` (otherwise the path starts
        //     from the current position so the animation is continuous).
        //   - ClickPulse only updates `self.pos` if the cursor is still at
        //     the sentinel (otherwise the animation already landed it there).
        // `PinAbove` Space membership is resolved in `render_loop` strictly
        // outside `OVERLAY.cursors()` and applied via `apply_mac_overlay_msg`,
        // so synchronous WindowServer/Space IPC never holds `OVERLAY.map`.
        self.core.apply_command_base(cmd, true, true)
    }

    // `needs_frame_tick` uses the shared default predicate. Stationary cursors
    // waiting out their opaque idle-hide countdown park on `idle_fade_wait()`
    // instead of repainting at 60 fps, matching Linux and Windows.
}

/// Whether `wid` is known to sit on a Space other than the active Space of its
/// display. Uses the cached window description and single-Space cache to avoid
/// synchronous WindowServer IPC in the common single-Space case; misses and
/// multi-Space/off-screen windows fall back to `live_on_current_space` (which
/// runs outside `OVERLAY.map`).
fn is_window_off_current_space_with(
    wid: u32,
    cached_desc: impl FnOnce(u32) -> Option<crate::windows::WindowDescription>,
    cached_single_space: impl FnOnce() -> bool,
    live_on_current_space: impl FnOnce(u32) -> Option<bool>,
) -> bool {
    if let Some(desc) = cached_desc(wid) {
        // Non-layer-0 windows yield `None` in `on_current_space_for_description`
        // (unknown membership keeps painting).
        if desc.layer != 0 {
            return false;
        }
        if desc.is_on_screen && cached_single_space() {
            return false;
        }
    }
    live_on_current_space(wid) == Some(false)
}

fn is_window_off_current_space(wid: u32) -> bool {
    is_window_off_current_space_with(
        wid,
        crate::windows::cached_window_description,
        crate::input::skylight::SpaceQuery::cached_all_displays_single_space,
        crate::windows::window_on_current_space_by_id,
    )
}

/// Final surviving `(batch_index, wid)` of `OverlayCommand::PinAbove` for each
/// cursor key in `batch`, updating `ended` in place to mirror `RenderMap::ended`
/// across ticks. Earlier pins superseded by a later `PinAbove`, `Unpin`, or
/// non-default `Remove` are omitted, as are pins for keys already ended in a
/// prior or current batch without an intervening `Revive` (which `RenderMap`
/// will drop).
fn collect_final_pin_targets(
    batch: &[MacOverlayMsg],
    ended: &mut HashSet<CursorKey>,
) -> HashMap<CursorKey, (usize, u64)> {
    let mut final_pins = HashMap::new();
    for (idx, msg) in batch.iter().enumerate() {
        match msg {
            MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
                key,
                cmd: OverlayCommand::PinAbove(wid),
            })) if !key.is_empty() && !ended.contains(key) => {
                final_pins.insert(key.clone(), (idx, *wid));
            }
            MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
                key,
                cmd: OverlayCommand::Unpin,
            })) => {
                final_pins.remove(key);
            }
            MacOverlayMsg::Base(OverlayMsg::Remove(key))
                if !key.is_empty() && key != DEFAULT_CURSOR_KEY =>
            {
                final_pins.remove(key);
                ended.insert(key.clone());
            }
            MacOverlayMsg::Base(OverlayMsg::Revive(key))
                if !key.is_empty() && key != DEFAULT_CURSOR_KEY =>
            {
                ended.remove(key);
            }
            _ => {}
        }
    }
    final_pins
}

/// Resolve each distinct `wid` referenced by `final_pins` once.
fn resolve_pin_targets_off_workspace(
    final_pins: &HashMap<CursorKey, (usize, u64)>,
    mut is_off_space: impl FnMut(u32) -> bool,
) -> HashMap<u64, bool> {
    let mut resolved = HashMap::new();
    for &(_, wid) in final_pins.values() {
        resolved
            .entry(wid)
            .or_insert_with(|| u32::try_from(wid).ok().is_some_and(&mut is_off_space));
    }
    resolved
}

/// Render-thread counterpart of `Overlay::glide`: seeds an unplaced cursor
/// inside the display covering `(x, y)` and issues `MoveTo` with `FRAC_PI_4`
/// only when the cursor animates.
fn apply_glide_to(
    map: &mut RenderMap,
    key: CursorKey,
    x: f64,
    y: f64,
    target: Option<[f64; 4]>,
) -> MsgOutcome {
    if !draws_cursor(&key) {
        return MsgOutcome::Ignored;
    }
    let frame = map
        .platform
        .layout
        .display_at(x, y)
        .map(|d| ScreenFrame::new(d.x, d.y, d.width, d.height));
    map.seed_start_if_unplaced(&key, x, y, frame);
    let animates = map
        .cursors
        .get(&key)
        .is_some_and(|cursor| cursor.core().animates());
    if !animates {
        return if map.ended.contains(&key) {
            MsgOutcome::Dropped(key)
        } else {
            MsgOutcome::Ignored
        };
    }
    map.apply_command(
        key,
        OverlayCommand::MoveTo {
            x,
            y,
            // Arrive pointing up and to the left, like the system cursor.
            end_heading_radians: std::f64::consts::FRAC_PI_4,
            target,
        },
    )
}

fn apply_mac_overlay_msg(
    map: &mut RenderMap,
    idx: usize,
    msg: MacOverlayMsg,
    final_pins: &HashMap<CursorKey, (usize, u64)>,
    resolved_off_workspace: &HashMap<u64, bool>,
) -> MsgOutcome {
    match msg {
        MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
            key,
            cmd: OverlayCommand::PinAbove(wid),
        })) => {
            let is_final = final_pins.get(&key) == Some(&(idx, wid));
            let outcome = map.apply_command(key, OverlayCommand::PinAbove(wid));
            if let Some(applied_key) = outcome.applied_key() {
                if let Some(cursor) = map.cursors.get_mut(applied_key) {
                    // The overlay window joins every Space, so a target on another
                    // Space would otherwise animate over the user's current one at
                    // that window's coordinates. Unknown membership keeps painting.
                    cursor.core.pinned_target_off_workspace = if is_final {
                        resolved_off_workspace.get(&wid).copied().unwrap_or(false)
                    } else {
                        false
                    };
                }
            }
            outcome
        }
        MacOverlayMsg::Base(base) => map.apply_msg(base),
        MacOverlayMsg::GlideTo { key, x, y, target } => apply_glide_to(map, key, x, y, target),
    }
}

const DISPLAY_CHECK_INTERVAL: Duration = Duration::from_millis(250);
const IDLE_PARKED_WAIT: Duration = Duration::from_secs(60);
const HOVER_POLL_INTERVAL: Duration = Duration::from_millis(80);
const MIN_PARKED_WAIT: Duration = Duration::from_millis(1);
/// Maximum cached tile bytes per display for a stationary looping custom theme.
/// Cleared immediately when the surface hides, moves, fades, or rebuilds.
const MAX_LOOP_CACHE_BYTES: usize = 16 * 1024 * 1024;
const MAX_LOOP_CACHE_ENTRIES: usize = 120;
const MAX_SINGLE_CACHED_TILE_BYTES: usize = 4 * 1024 * 1024;

/// Whether `core` requires continuous 60 fps ticks (motion, click, badge
/// animation, idle fade, or the floating default cursor). A non-floating
/// multi-frame custom theme at rest is paced instead by
/// [`RenderStateCore::next_theme_frame_wait`].
fn cursor_needs_continuous_tick(core: &RenderStateCore) -> bool {
    core.trajectory.is_some()
        || core.click_t.is_some()
        || core.click_age.is_some()
        || core.session_badge_needs_frame_tick()
        || core.idle_fade_in_progress()
        || (core.has_resting_motion() && core.floats())
}

fn map_needs_continuous_tick(map: &RenderMap) -> bool {
    map.cursors
        .values()
        .any(|rs| cursor_needs_continuous_tick(&rs.core))
}

fn map_next_theme_frame_wait(map: &RenderMap) -> Option<Duration> {
    map.cursors
        .values()
        .filter_map(|rs| {
            (!cursor_needs_continuous_tick(&rs.core))
                .then(|| rs.core.next_theme_frame_wait())
                .flatten()
        })
        .min()
}

fn parked_wait_timeout(
    hover_poll_needed: bool,
    idle_fade_wait: Option<Duration>,
    theme_frame_wait: Option<Duration>,
    poll_display: bool,
) -> Duration {
    let mut timeout = if hover_poll_needed {
        HOVER_POLL_INTERVAL
    } else if poll_display {
        DISPLAY_CHECK_INTERVAL
    } else {
        IDLE_PARKED_WAIT
    };
    if let Some(wait) = idle_fade_wait {
        timeout = timeout.min(wait.max(MIN_PARKED_WAIT));
    }
    if let Some(wait) = theme_frame_wait {
        timeout = timeout.min(wait.max(MIN_PARKED_WAIT));
    }
    timeout
}

/// Whether a display refit request or reconfiguration generation bump is
/// already queued, so `render_loop` must bypass `recv_timeout` instead of
/// parking until `IDLE_PARKED_WAIT` after its `Wake` message was drained or
/// dropped.
fn has_pending_refit(refit_raised: bool, current_generation: u64, seen_generation: u64) -> bool {
    refit_raised || current_generation != seen_generation
}

/// Whether `render_loop` should call `display_layout::active_layout` on this
/// wake. When the display reconfiguration callback is active and surfaces are
/// populated, only a generation bump or explicit refit triggers a `CGDisplay`
/// query; otherwise fall back to `DISPLAY_CHECK_INTERVAL` polling.
fn should_check_display_layout(
    current_generation: u64,
    seen_generation: u64,
    refit_requested: bool,
    fallback_needed: bool,
    callback_active: bool,
    elapsed_since_check: Duration,
) -> bool {
    if current_generation != seen_generation || refit_requested {
        return true;
    }
    if !callback_active || fallback_needed {
        return elapsed_since_check >= DISPLAY_CHECK_INTERVAL;
    }
    false
}

/// Whether `render_loop` should arm the 12.5 Hz `HOVER_POLL_INTERVAL` timer
/// while parked. Suppressed whenever the push-based `NSEvent` global pointer
/// monitor is active and delivering events on the main run loop.
fn should_poll_hover_timer(hover_poll_needed: bool, hover_monitor_active: bool) -> bool {
    hover_poll_needed && !hover_monitor_active
}

/// Whether `hardware_cursor_position()` should be polled on this tick, capping
/// fallback HID queries at `HOVER_POLL_INTERVAL` (12.5 Hz) even during 60 fps ticks.
fn hover_poll_due(hover_poll_needed: bool, last_hover_poll: Option<Instant>, now: Instant) -> bool {
    hover_poll_needed
        && last_hover_poll
            .is_none_or(|last| now.saturating_duration_since(last) >= HOVER_POLL_INTERVAL)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PinConfirmation {
    /// No valid confirmation (none recorded, target changed, desktop observer
    /// disconnected, or overlay is not settled in `ORDERED_IN`).
    Unconfirmed,
    /// Overlay is settled in `ORDERED_IN` and the last confirmed pin matches
    /// `pinned_wid` and every current epoch.
    Confirmed,
    /// A pin was confirmed for `pinned_wid` at an earlier epoch and at least
    /// one observer, window-list, focus, space, workspace, repin, surface, or
    /// order epoch changed.
    EpochChanged,
}

fn classify_pin_confirmation(
    settled_ordered_in: bool,
    confirmed: Option<ConfirmedPin>,
    pinned_wid: Option<u64>,
    current_epochs: Option<PinEpochs>,
    now: Instant,
    ttl: Duration,
) -> PinConfirmation {
    if !settled_ordered_in {
        return PinConfirmation::Unconfirmed;
    }
    let (Some(confirmed), Some(wid), Some(current)) = (confirmed, pinned_wid, current_epochs)
    else {
        return PinConfirmation::Unconfirmed;
    };
    if confirmed.wid != wid {
        return PinConfirmation::Unconfirmed;
    }
    if confirmed.epochs != current {
        return PinConfirmation::EpochChanged;
    }
    if now.saturating_duration_since(confirmed.confirmed_at) >= ttl {
        return PinConfirmation::Unconfirmed;
    }
    PinConfirmation::Confirmed
}

#[derive(Debug, Clone, Copy)]
struct PinCheck {
    had_msg: bool,
    refit: bool,
    repin_raised: bool,
    ordered_in: bool,
    pinned_wid: Option<u64>,
    previous_pinned: Option<u64>,
    continuous_tick_needed: bool,
    confirmation: PinConfirmation,
}

/// Whether `render_loop` should evaluate `pin.due(...)` on this tick.
///
/// Once the overlay is settled in `ORDERED_IN`, `pinned_wid` is unchanged, the
/// desktop observer is connected, and the confirmed pin's epochs still match,
/// repeat commands (such as `PinAbove(same_wid)` / `GlideTo` / `ClickPulse`) do
/// not trigger redundant `CGWindowListCopyWindowInfo` scans on `cua-overlay-pin`.
/// Any target change, display refit, explicit repin signal, epoch bump,
/// visibility transition, or unconfirmed/disconnected state still checks.
fn should_check_pin(check: PinCheck) -> bool {
    if check.refit
        || check.repin_raised
        || check.pinned_wid != check.previous_pinned
        || check.confirmation == PinConfirmation::EpochChanged
    {
        return true;
    }
    if check.had_msg {
        return !(check.ordered_in && check.confirmation == PinConfirmation::Confirmed);
    }
    !check.ordered_in && check.continuous_tick_needed
}

/// Advance wall-clock timers that progress while the render loop is parked.
///
/// The idle-hide countdown is clamped to `fade_start` so a coarse wakeup
/// never skips the 180 ms fade-out animation and pops the cursor out.
fn advance_parked(map: &mut RenderMap, elapsed_dt: f64) {
    let dt = if elapsed_dt.is_finite() {
        elapsed_dt.max(0.0)
    } else {
        0.0
    };
    if dt == 0.0 {
        return;
    }
    for rs in map.cursors.values_mut() {
        let core = &mut rs.core;
        core.advance_cadence_clock(dt);
        if core.next_theme_frame_wait().is_some()
            && core.visual.resolved_action == cursor_overlay::CursorAction::Idle
        {
            core.visual.tick(dt);
        }
        if !core.pressed && core.idle_fade_wait().is_some() {
            let fade_start = core.motion.idle_hide_ms / 1000.0;
            core.idle_secs = (core.idle_secs + dt).min(fade_start);
        }
    }
}

fn f64_bits(value: f64) -> u64 {
    if value == 0.0 {
        0
    } else {
        value.to_bits()
    }
}

fn f32_bits(value: f32) -> u32 {
    if value == 0.0 {
        0
    } else {
        value.to_bits()
    }
}

#[derive(Clone)]
struct ThemePtr(Arc<cursor_overlay::CompiledTheme>);

impl PartialEq for ThemePtr {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ThemePtr {}

impl Hash for ThemePtr {
    fn hash<H: Hasher>(&self, state: &mut H) {
        Arc::as_ptr(&self.0).hash(state);
    }
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct BadgeSurfaceKey {
    label: Option<String>,
    delivery: Option<cursor_overlay::DeliveryModifier>,
    target: Option<cursor_overlay::TargetModifier>,
    label_alpha: u32,
    chip_alpha: u32,
}

#[derive(Clone, PartialEq, Eq, Hash)]
struct CursorSurfaceKey {
    cursor_id: String,
    pos: [u64; 2],
    heading: u64,
    rotation: u64,
    float: [u64; 3],
    alpha: u32,
    halo: bool,
    action: cursor_overlay::CursorAction,
    theme: Option<ThemePtr>,
    frame_index: Option<usize>,
    badge: Option<BadgeSurfaceKey>,
}

/// Complete visual identity of one composed display tile. Two frames with the
/// same key produce identical pixels and layer geometry.
#[derive(Clone, PartialEq, Eq, Hash)]
struct SurfaceFrameKey {
    display_origin: [u64; 2],
    scale: u64,
    bounds: [u64; 4],
    cursors: Vec<CursorSurfaceKey>,
}

fn surface_frame_key<'a>(
    cursors: impl Iterator<Item = &'a RenderState>,
    geometry: SurfaceGeometry,
    bounds: ScreenFrame,
) -> Option<SurfaceFrameKey> {
    let scale = geometry.scale.max(1.0);
    let f = geometry.frame;
    let pm_w = (bounds.width * scale).ceil() as f32;
    let pm_h = (bounds.height * scale).ceil() as f32;
    let mut keys = Vec::new();
    for rs in cursors {
        let core = &rs.core;
        let Some(raw) = single_cursor_raw_bounds(rs, geometry) else {
            continue;
        };
        if !rects_intersect(raw, bounds) {
            continue;
        }
        // Active trajectories and click effects vary continuously (including
        // squish, trail, glow, magnet, and ripple); always rasterize them.
        if core.trajectory.is_some() || core.click_age.is_some() {
            return None;
        }
        let float = core.float_offset();
        let action = core.painted_action();
        let reduced = core.visual.reduced_motion == cursor_overlay::ReducedMotion::On;
        let default_theme;
        let theme_ref = match core.theme.as_deref() {
            Some(theme) => theme,
            None => {
                default_theme = cursor_overlay::embedded_default_theme();
                &*default_theme
            }
        };
        let frame_index = theme_ref.animation_for_action(action).and_then(|anim| {
            let idx = anim.frame_index(core.visual.elapsed_secs, reduced)?;
            Some(anim.canonical_frame_index(idx))
        });
        let badge = if contains(f, core.pos) {
            let px = ((core.pos.0 - bounds.x) * scale) as f32;
            let py = ((core.pos.1 - bounds.y) * scale) as f32;
            let input = core.session_badge_input((px, py), scale as f32, Some((pm_w, pm_h)));
            let label_alpha = input.label_alpha.clamp(0.0, 1.0);
            let chip_alpha = input.chip_alpha.clamp(0.0, 1.0);
            let show_label = input.label.is_some() && label_alpha > 0.001;
            let delivery = (chip_alpha > 0.001).then_some(input.delivery).flatten();
            let target = (chip_alpha > 0.001).then_some(input.target).flatten();
            (show_label || delivery.is_some() || target.is_some()).then(|| BadgeSurfaceKey {
                label: show_label.then(|| input.label.unwrap().to_owned()),
                delivery,
                target,
                label_alpha: f32_bits(label_alpha),
                chip_alpha: f32_bits(chip_alpha),
            })
        } else {
            None
        };
        keys.push(CursorSurfaceKey {
            cursor_id: core.cfg.cursor_id.clone(),
            pos: [f64_bits(core.pos.0), f64_bits(core.pos.1)],
            heading: f64_bits(core.heading),
            rotation: f64_bits(core.painted_rotation()),
            float: [f64_bits(float.dx), f64_bits(float.dy), f64_bits(float.tilt)],
            alpha: f32_bits(core.idle_alpha as f32),
            halo: core.options().halo && core.effects_capable,
            action,
            theme: core.theme.as_ref().map(|t| ThemePtr(Arc::clone(t))),
            frame_index,
            badge,
        });
    }
    Some(SurfaceFrameKey {
        display_origin: [f64_bits(f.x), f64_bits(f.y)],
        scale: f64_bits(scale),
        bounds: [
            f64_bits(bounds.x),
            f64_bits(bounds.y),
            f64_bits(bounds.width),
            f64_bits(bounds.height),
        ],
        cursors: keys,
    })
}

enum PresentedState {
    Cleared { key: Option<SurfaceFrameKey> },
    Painted { key: Option<SurfaceFrameKey> },
}

struct CachedTile<T> {
    image: T,
    frame: [f64; 4],
    scale: f64,
    bytes: usize,
}

enum SurfacePlan<T> {
    Unchanged,
    Clear {
        key: Option<SurfaceFrameKey>,
    },
    Cached {
        key: SurfaceFrameKey,
        image: T,
        frame: [f64; 4],
        scale: f64,
    },
    Rasterize {
        key: Option<SurfaceFrameKey>,
        tile: PaintTile,
    },
}

#[derive(Debug, PartialEq)]
enum SurfaceUpdate<T> {
    Unchanged,
    Clear,
    Present {
        image: T,
        frame: [f64; 4],
        scale: f64,
    },
}

struct SurfaceRenderCache<T> {
    presented: PresentedState,
    loop_cache: HashMap<SurfaceFrameKey, CachedTile<T>>,
    loop_order: VecDeque<SurfaceFrameKey>,
    loop_bytes: usize,
}

impl<T> Default for SurfaceRenderCache<T> {
    fn default() -> Self {
        Self {
            presented: PresentedState::Cleared { key: None },
            loop_cache: HashMap::new(),
            loop_order: VecDeque::new(),
            loop_bytes: 0,
        }
    }
}

impl<T: Clone> SurfaceRenderCache<T> {
    fn has_pixels(&self) -> bool {
        matches!(self.presented, PresentedState::Painted { .. })
    }

    fn clear_loop_cache(&mut self) {
        self.loop_cache.clear();
        self.loop_order.clear();
        self.loop_bytes = 0;
    }

    fn insert_loop_cache(
        &mut self,
        key: SurfaceFrameKey,
        image: T,
        frame: [f64; 4],
        scale: f64,
        bytes: usize,
    ) {
        if bytes > MAX_SINGLE_CACHED_TILE_BYTES || self.loop_cache.contains_key(&key) {
            return;
        }
        while self.loop_bytes + bytes > MAX_LOOP_CACHE_BYTES
            || self.loop_cache.len() >= MAX_LOOP_CACHE_ENTRIES
        {
            let Some(oldest) = self.loop_order.pop_front() else {
                break;
            };
            if let Some(removed) = self.loop_cache.remove(&oldest) {
                self.loop_bytes = self.loop_bytes.saturating_sub(removed.bytes);
            }
        }
        self.loop_bytes += bytes;
        self.loop_order.push_back(key.clone());
        self.loop_cache.insert(
            key,
            CachedTile {
                image,
                frame,
                scale,
                bytes,
            },
        );
    }

    /// Decide under the render-map lock whether this surface is unchanged,
    /// clears, reuses a cached looping frame, or must rasterize a new tile.
    fn plan<'a>(
        &mut self,
        cursors: impl Iterator<Item = &'a RenderState> + Clone,
        geometry: SurfaceGeometry,
        allow_loop_cache: bool,
    ) -> SurfacePlan<T> {
        if !allow_loop_cache {
            self.clear_loop_cache();
        }
        let Some(bounds) = cursor_paint_bounds(cursors.clone(), geometry) else {
            self.clear_loop_cache();
            return SurfacePlan::Clear { key: None };
        };
        let key = surface_frame_key(cursors.clone(), geometry, bounds);
        if let Some(ref k) = key {
            match &self.presented {
                PresentedState::Painted { key: Some(prev) }
                | PresentedState::Cleared { key: Some(prev) }
                    if prev == k =>
                {
                    return SurfacePlan::Unchanged;
                }
                _ => {}
            }
            if allow_loop_cache {
                if let Some(entry) = self.loop_cache.get(k) {
                    return SurfacePlan::Cached {
                        key: k.clone(),
                        image: entry.image.clone(),
                        frame: entry.frame,
                        scale: entry.scale,
                    };
                }
            }
        }
        match rasterize_tile(cursors, geometry, bounds) {
            Some(tile) => SurfacePlan::Rasterize { key, tile },
            None => SurfacePlan::Clear { key: None },
        }
    }

    /// Finalize a plan outside the render-map lock, converting a freshly
    /// rasterized pixmap via `build_image` only when it contains visible pixels.
    fn finalize(
        &mut self,
        plan: SurfacePlan<T>,
        allow_loop_cache: bool,
        build_image: impl FnOnce(tiny_skia::Pixmap) -> Option<T>,
    ) -> SurfaceUpdate<T> {
        match plan {
            SurfacePlan::Unchanged => SurfaceUpdate::Unchanged,
            SurfacePlan::Clear { key } => {
                let was_painted = self.has_pixels();
                self.presented = PresentedState::Cleared { key };
                if was_painted {
                    SurfaceUpdate::Clear
                } else {
                    SurfaceUpdate::Unchanged
                }
            }
            SurfacePlan::Cached {
                key,
                image,
                frame,
                scale,
            } => {
                self.presented = PresentedState::Painted { key: Some(key) };
                SurfaceUpdate::Present {
                    image,
                    frame,
                    scale,
                }
            }
            SurfacePlan::Rasterize { key, tile } => {
                if !tile_has_pixels(&tile) {
                    let was_painted = self.has_pixels();
                    self.presented = PresentedState::Cleared { key };
                    return if was_painted {
                        SurfaceUpdate::Clear
                    } else {
                        SurfaceUpdate::Unchanged
                    };
                }
                let bytes = tile.pixmap.data().len();
                let frame = tile.frame;
                let scale = tile.scale;
                let Some(image) = build_image(tile.pixmap) else {
                    self.presented = if self.has_pixels() {
                        PresentedState::Painted { key: None }
                    } else {
                        PresentedState::Cleared { key: None }
                    };
                    return SurfaceUpdate::Unchanged;
                };
                if allow_loop_cache {
                    if let Some(ref k) = key {
                        self.insert_loop_cache(k.clone(), image.clone(), frame, scale, bytes);
                    }
                }
                self.presented = PresentedState::Painted { key };
                SurfaceUpdate::Present {
                    image,
                    frame,
                    scale,
                }
            }
        }
    }
}

/// Owned, retained `CGImageRef`.
struct RetainedCgImage(NonNull<c_void>);

// SAFETY: CoreGraphics documents `CGImage` as immutable and its reference
// counting (`CGImageRetain` / `CGImageRelease`) as thread-safe.
unsafe impl Send for RetainedCgImage {}
unsafe impl Sync for RetainedCgImage {}

impl RetainedCgImage {
    fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }
}

impl Clone for RetainedCgImage {
    fn clone(&self) -> Self {
        extern "C" {
            fn CGImageRetain(image: *mut c_void) -> *mut c_void;
        }
        let retained = unsafe { CGImageRetain(self.0.as_ptr()) };
        Self(NonNull::new(retained).unwrap_or(self.0))
    }
}

impl Drop for RetainedCgImage {
    fn drop(&mut self) {
        extern "C" {
            fn CGImageRelease(image: *mut c_void);
        }
        unsafe { CGImageRelease(self.0.as_ptr()) };
    }
}

// ── AppKit / CGImage plumbing ─────────────────────────────────────────────

#[derive(Clone, Copy)]
struct DisplaySurface {
    geometry: SurfaceGeometry,
    win_ptr: usize,
    layer_ptr: usize,
    window_id: u32,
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
    // NSNormalWindowLevel = 0.  The overlay lives at the normal window level so
    // it appears in CGWindowList layer=0 results (which agents inspect via
    // list_windows).  Z-ordering above the target is managed dynamically via
    // orderWindow:relativeTo: (see dispatch_pin_above / render_loop repin).
    let _: () = msg_send![win, setLevel: 0i64];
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
    // Drop any coalesced pending update for this layer before releasing its
    // window so a follow-up main-queue commit scheduled behind `on_appkit`
    // cannot dereference a disposed `CALayer`.
    LAYER_COMMIT_COALESCER.cancel_layer(surface.layer_ptr);
    let win = surface.win_ptr as *mut objc2::runtime::AnyObject;
    let _: () = msg_send![win, orderOut: std::ptr::null::<objc2::runtime::AnyObject>()];
    let _: () = msg_send![win, close];
    let _: () = msg_send![win, release];
}

unsafe fn rebuild_surfaces(
    layout: &DisplayLayout,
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
    // Bump the surface generation and drop any pending pin request before
    // disposing old windows so a pin resolved off the main queue cannot touch
    // a released `NSWindow`. `dispose_surface` also cancels any coalesced
    // pending layer update before closing and releasing its window.
    SURFACE_GENERATION.fetch_add(1, Ordering::AcqRel);
    clear_confirmed_pin();
    cancel_pending_pin();
    for surface in old {
        dispose_surface(surface);
    }
    *WINDOW_IDS.lock().unwrap() = surfaces.iter().map(|s| s.window_id).collect();
    if let Some(map) = OVERLAY.cursors().as_mut() {
        map.platform.layout = layout.clone();
    }
    surfaces
}

unsafe fn run_appkit(rx: std::sync::mpsc::Receiver<MacOverlayMsg>) {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};

    // Settle OVERLAY.state if setup panics/unwinds before `cua-overlay-mac` or
    // `NSApp.run()` exits. Earlier explicit `mark_unavailable` calls (such as
    // `NoDisplay`, `SpawnFailed`, or `RendererStopped`) are preserved.
    struct AppKitRunGuard;
    impl Drop for AppKitRunGuard {
        fn drop(&mut self) {
            teardown_hover_pointer_monitor();
            let reason = if OVERLAY.state.state() == OverlayHostState::Running {
                OverlayUnavailableReason::RendererStopped
            } else {
                OverlayUnavailableReason::InitializationFailed
            };
            OVERLAY.state.mark_unavailable(reason);
        }
    }
    let _run_guard = AppKitRunGuard;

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

    // Register the display reconfiguration callback and sample its generation
    // before reading the initial layout so no reconfiguration between them can
    // be missed once `render_loop` stops polling at 4 Hz.
    let display_callback_registered = crate::capture::ensure_display_reconfiguration_callback();
    let initial_display_generation = crate::capture::display_reconfig_generation();
    let Ok(layout) = super::display_layout::active_layout(0) else {
        tracing::warn!("macOS cursor overlay: no active display layout; overlay disabled");
        OVERLAY
            .state
            .mark_unavailable(OverlayUnavailableReason::NoDisplay);
        return;
    };
    let surfaces = rebuild_surfaces(&layout, Vec::new());
    let fallback_surfaces = surfaces.clone();
    let _ = install_hover_pointer_monitor(_mtm);
    let spawn_result = std::thread::Builder::new()
        .name("cua-overlay-mac".into())
        .spawn(move || {
            struct MacRenderLoopGuard;
            impl Drop for MacRenderLoopGuard {
                fn drop(&mut self) {
                    teardown_hover_pointer_monitor();
                    OVERLAY_PAINT_STATE.store(PAINT_STATE_ALWAYS_EXCLUDE, Ordering::Release);
                    OVERLAY.stop(OverlayUnavailableReason::RendererStopped);
                }
            }
            let _guard = MacRenderLoopGuard;
            OVERLAY.state.mark_running();
            render_loop(
                surfaces,
                layout,
                rx,
                display_callback_registered,
                initial_display_generation,
            );
        });
    if let Err(error) = spawn_result {
        tracing::error!("macOS cursor overlay: failed to spawn render loop thread: {error}");
        teardown_hover_pointer_monitor();
        SURFACE_GENERATION.fetch_add(1, Ordering::AcqRel);
        clear_confirmed_pin();
        cancel_pending_pin();
        for surface in fallback_surfaces {
            dispose_surface(surface);
        }
        WINDOW_IDS.lock().unwrap().clear();
        OVERLAY
            .state
            .mark_unavailable(OverlayUnavailableReason::SpawnFailed);
        return;
    }

    install_activation_repin_observer();

    // ---- NSApplication run loop (blocks until process exits) ----
    let _main_loop = crate::ax::main_thread::enter_main_loop();
    let _: () = msg_send![app, run];
    drop(_main_loop);
    WINDOW_IDS.lock().unwrap().clear();
    OVERLAY
        .state
        .mark_unavailable(OverlayUnavailableReason::RendererStopped);
}

fn render_loop(
    mut surfaces: Vec<DisplaySurface>,
    mut layout: DisplayLayout,
    rx: std::sync::mpsc::Receiver<MacOverlayMsg>,
    display_callback_registered: bool,
    mut seen_display_generation: u64,
) {
    let target_frame_ms = Duration::from_millis(16); // ~60 fps while pixels change continuously
    let mut last_tick = Instant::now();
    let mut caches: Vec<SurfaceRenderCache<RetainedCgImage>> = (0..surfaces.len())
        .map(|_| SurfaceRenderCache::default())
        .collect();
    // Whether the last composed frame had pixels. The windows' order is in
    // OVERLAY_ORDER, and differs while a show waits for its pin target.
    let mut painted = false;
    OVERLAY_ORDER.store(ORDERED_OUT, Ordering::Release);
    let mut surface_generation = SURFACE_GENERATION.load(Ordering::Acquire);
    let mut order_epoch = advance_order_epoch();
    let mut show_request: u64 = 0;
    // Whether an order-in was dispatched since the last order-out. A rejected
    // show can still order the windows in from a callback queued before it,
    // so hiding follows this, not only the settled state.
    let mut may_be_ordered_in = false;
    let mut continuous_tick_needed = false;
    let mut hover_poll_needed = false;
    let mut last_hover_poll: Option<Instant> = None;
    let mut seen_hover_seq: u64 = 0;
    let mut last_hover_pointer: Option<(f64, f64)> = None;
    let mut hover_pointer_seeded = false;
    let mut idle_fade_wait: Option<Duration> = None;
    let mut theme_frame_wait: Option<Duration> = None;
    let mut pin = PinSlot::default();
    // What an overlay without a cursor to follow stays above.
    let mut last_pinned: Option<u64> = None;
    let mut owner: Option<CursorKey> = None;
    // Render-thread mirror of `RenderMap::ended` so cross-tick late `PinAbove`
    // messages for tombstoned keys skip off-lock Space probes without locking
    // `OVERLAY.map`.
    let mut ended_keys: HashSet<CursorKey> = HashSet::new();
    let promoted_owner: PromotedOwner = Arc::new(Mutex::new(None));
    let mut last_display_check = Instant::now();
    let mut display_check_failed = false;

    loop {
        // When no cursor needs continuous 60 fps updates, park on
        // `recv_timeout` bounded by the earliest hover poll, idle-hide
        // deadline, distinct resting-theme frame transition, or (only when the
        // reconfiguration callback is unavailable, surfaces are empty, or a
        // pinned show is still waiting to settle) the fallback display check.
        let main_queue_ready = crate::ax::main_thread::main_queue_available();
        let callback_active = display_callback_registered && main_queue_ready;
        let hover_monitor_active = HOVER_POINTER.is_active() && main_queue_ready;
        let pending_refit = has_pending_refit(
            OVERLAY.refit.is_raised(),
            crate::capture::display_reconfig_generation(),
            seen_display_generation,
        );
        let pending_hover = hover_monitor_active
            && hover_poll_needed
            && HOVER_POINTER.arm_wake_and_has_unread(seen_hover_seq);
        let (first_msg, hover_poll_tick) =
            if continuous_tick_needed || pending_refit || pending_hover {
                (None, hover_poll_needed)
            } else {
                let poll_display = !callback_active
                    || surfaces.is_empty()
                    || display_check_failed
                    || (painted && order_state() != ORDERED_IN);
                let poll_hover = should_poll_hover_timer(hover_poll_needed, hover_monitor_active);
                let mut timeout =
                    parked_wait_timeout(poll_hover, idle_fade_wait, theme_frame_wait, poll_display);
                if poll_hover {
                    if let Some(last) = last_hover_poll {
                        let remaining = HOVER_POLL_INTERVAL
                            .saturating_sub(last.elapsed())
                            .max(MIN_PARKED_WAIT);
                        timeout = timeout.min(remaining);
                    }
                }
                match rx.recv_timeout(timeout) {
                    Ok(msg) => (Some(msg), hover_poll_needed),
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => (None, hover_poll_needed),
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }
            };

        let now = Instant::now();
        let elapsed_dt = now.duration_since(last_tick).as_secs_f64();
        last_tick = now;

        let callback_active =
            display_callback_registered && crate::ax::main_thread::main_queue_available();
        let refit_requested = OVERLAY.refit.take();
        let current_display_generation = crate::capture::display_reconfig_generation();
        let mut refit = false;
        let mut display_checked = false;
        if should_check_display_layout(
            current_display_generation,
            seen_display_generation,
            refit_requested,
            surfaces.is_empty() || display_check_failed,
            callback_active,
            now.saturating_duration_since(last_display_check),
        ) {
            last_display_check = now;
            display_checked = true;
            match super::display_layout::active_layout(layout.generation) {
                Ok(reading) => {
                    seen_display_generation = current_display_generation;
                    display_check_failed = false;
                    if surfaces.is_empty() || reading != layout {
                        let previous: Vec<usize> = surfaces.iter().map(|s| s.win_ptr).collect();
                        surfaces =
                            on_appkit(move || unsafe { rebuild_surfaces(&reading, surfaces) });
                        if let Some(applied) = OVERLAY.read(|map| map.platform.layout.clone()) {
                            layout = applied;
                        }
                        refit = true;
                        // Replacement surfaces start ordered out with fresh empty
                        // layers; a failed rebuild keeps the old ones as they were.
                        if surfaces.iter().map(|s| s.win_ptr).ne(previous) {
                            surface_generation = SURFACE_GENERATION.load(Ordering::Acquire);
                            order_epoch = advance_order_epoch();
                            cancel_pending_pin();
                            OVERLAY_ORDER.store(ORDERED_OUT, Ordering::Release);
                            may_be_ordered_in = false;
                            caches.clear();
                            caches.resize_with(surfaces.len(), SurfaceRenderCache::default);
                            painted = false;
                        }
                    }
                }
                Err(_) => {
                    // Advance seen generation so transient failures retry on
                    // `DISPLAY_CHECK_INTERVAL` instead of every 16 ms frame,
                    // while a subsequent reconfiguration still wakes at once.
                    seen_display_generation = current_display_generation;
                    display_check_failed = true;
                }
            }
        }

        // ── Phase 1: drain + tick all cursors ────────────────────────────
        // `pinned_wid` follows the most-recently-updated cursor: a single
        // NSWindow can occupy only one z-band, so the last-active cursor's
        // target wins. `hardware_cursor_position()` runs strictly outside the
        // `OVERLAY.cursors()` mutex and at most once per `HOVER_POLL_INTERVAL`
        // so tool calls animating/pressing the cursor never stall on HID IPC.
        let had_theme_wait = theme_frame_wait.is_some();
        // Drain pending messages and resolve Space membership for the final
        // surviving `PinAbove` per cursor key strictly outside
        // `OVERLAY.cursors()` so WindowServer/Space IPC never blocks callers
        // that acquire `OVERLAY.map`.
        let batch: Vec<MacOverlayMsg> = first_msg.into_iter().chain(rx.try_iter()).collect();
        let final_pins = collect_final_pin_targets(&batch, &mut ended_keys);
        let resolved_off_workspace =
            resolve_pin_targets_off_workspace(&final_pins, is_window_off_current_space);
        let (
            pinned_wid,
            raise_unpinned,
            had_msg,
            had_dirty_msg,
            hover_changed,
            next_continuous_tick_needed,
            next_hover_poll_needed,
            next_idle_fade_wait,
            next_theme_frame_wait,
        ) = {
            let mut cursors = OVERLAY.cursors();
            let mut last_key: Option<CursorKey> = None;
            let mut had_msg = false;
            let mut had_dirty_msg = false;
            let mut hover_changed = false;
            let should_poll_hover = match cursors.as_mut() {
                Some(map) => {
                    if !continuous_tick_needed {
                        // Advance cadence, idle-hide countdown (clamped to
                        // fade_start so the 180 ms fade is never skipped), and
                        // resting theme playback before draining commands so a
                        // newly arrived command still starts at dt = 0.
                        advance_parked(map, elapsed_dt);
                    }
                    // Apply the drained batch via get-or-create; track the
                    // last-touched key so we can read its pinned_wid after
                    // ticking.
                    for (idx, msg) in batch.into_iter().enumerate() {
                        let is_wake = matches!(msg, MacOverlayMsg::Base(OverlayMsg::Wake));
                        let is_glide = matches!(msg, MacOverlayMsg::GlideTo { .. });
                        let outcome = apply_mac_overlay_msg(
                            map,
                            idx,
                            msg,
                            &final_pins,
                            &resolved_off_workspace,
                        );
                        if !is_wake && (!is_glide || outcome.applied_key().is_some()) {
                            had_msg = true;
                        }
                        had_dirty_msg |= outcome.is_dirty();
                        if let Some(key) = outcome.applied_key() {
                            last_key = Some(key.clone());
                        }
                    }
                    debug_assert_eq!(ended_keys, map.ended);
                    // Tick every cursor while a continuous animation/fade is in
                    // progress, or at dt = 0 right after a dirty command so a
                    // just-created path/click starts without waiting a frame.
                    if continuous_tick_needed {
                        map.tick_all(elapsed_dt.min(0.05));
                    } else if had_dirty_msg {
                        map.tick_all(0.0);
                    }
                    let wants_hover_poll = map
                        .cursors
                        .values()
                        .any(|rs| rs.core.session_badge_needs_hover_poll());
                    HOVER_POINTER.set_wants_hover(wants_hover_poll);
                    let hover_monitor_active =
                        HOVER_POINTER.is_active() && crate::ax::main_thread::main_queue_available();
                    if refit {
                        // A display reconfiguration can shift AppKit's primary-height
                        // origin without emitting a mouse-moved event; skip any
                        // pre-refit raw sample and re-seed once if needed.
                        seen_hover_seq = HOVER_POINTER.current_seq();
                        hover_pointer_seeded = false;
                    }
                    if !wants_hover_poll {
                        last_hover_poll = None;
                        if hover_poll_tick {
                            for rs in map.cursors.values_mut() {
                                hover_changed |= rs.core.update_session_badge_hover(None);
                            }
                        }
                        false
                    } else if hover_monitor_active {
                        last_hover_poll = None;
                        let mut pointer_updated = false;
                        if let Some(appkit_xy) = HOVER_POINTER.read_if_changed(&mut seen_hover_seq)
                        {
                            if let Some(primary_height) = layout.primary_height() {
                                last_hover_pointer = appkit_point_to_cg(appkit_xy, primary_height);
                                hover_pointer_seeded = true;
                                pointer_updated = true;
                            }
                        }
                        if hover_pointer_seeded {
                            if pointer_updated
                                || !hover_poll_tick
                                || had_dirty_msg
                                || continuous_tick_needed
                                || refit
                            {
                                for rs in map.cursors.values_mut() {
                                    hover_changed |=
                                        rs.core.update_session_badge_hover(last_hover_pointer);
                                }
                            }
                            false
                        } else {
                            // One-time initial (or post-refit) seed before the first
                            // global monitor event arrives so a stationary human cursor
                            // resting over a newly revealed badge still triggers hover.
                            true
                        }
                    } else {
                        hover_poll_due(true, last_hover_poll, now)
                    }
                }
                None => break,
            };
            if should_poll_hover {
                drop(cursors);
                let sampled = hardware_cursor_position();
                let polled_at = Instant::now();
                cursors = OVERLAY.cursors();
                let Some(map) = cursors.as_mut() else {
                    break;
                };
                let mut pointer = sampled;
                let monitor_ready =
                    HOVER_POINTER.is_active() && crate::ax::main_thread::main_queue_available();
                if monitor_ready {
                    if let Some(appkit_xy) = HOVER_POINTER.read_if_changed(&mut seen_hover_seq) {
                        if let Some(primary_height) = layout.primary_height() {
                            pointer = appkit_point_to_cg(appkit_xy, primary_height);
                        }
                    }
                    last_hover_poll = None;
                } else {
                    last_hover_poll = Some(polled_at);
                }
                last_hover_pointer = pointer;
                hover_pointer_seeded = true;
                for rs in map.cursors.values_mut() {
                    hover_changed |= rs.core.update_session_badge_hover(pointer);
                }
            }
            let Some(map) = cursors.as_mut() else {
                break;
            };
            if last_key.is_none() && !refit {
                if let Some((req, key)) = promoted_owner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take()
                {
                    if req == show_request && map.cursors.contains_key(&key) {
                        owner = Some(key);
                    }
                }
            } else {
                promoted_owner
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .take();
            }
            let previous_owner = owner.take();
            let displays: Vec<SurfaceGeometry> = surfaces.iter().map(|s| s.geometry).collect();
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
                .is_some_and(|rs| rs.core.is_shown())
                && pinned.is_none();
            let next_continuous_tick_needed = map_needs_continuous_tick(map);
            let next_theme_frame_wait = if next_continuous_tick_needed {
                None
            } else {
                map_next_theme_frame_wait(map)
            };
            let next_idle_fade_wait = if next_continuous_tick_needed {
                None
            } else {
                map.idle_fade_wait()
            };
            let next_hover_poll_needed = map
                .cursors
                .values()
                .any(|rs| rs.core.session_badge_needs_hover_poll());
            HOVER_POINTER.set_wants_hover(next_hover_poll_needed);
            (
                pinned,
                raise_unpinned,
                had_msg,
                had_dirty_msg,
                hover_changed,
                next_continuous_tick_needed,
                next_hover_poll_needed,
                next_idle_fade_wait,
                next_theme_frame_wait,
            )
        };

        // ── Phase 2: composite changed tiles per display ─────────────────
        // Each display's cache skips rasterization, `CGImage` allocation, and
        // `CALayer.setContents:` whenever its visual state is unchanged, and
        // reuses retained `CGImage`s across loops of a resting animated theme.
        let mut has_pixels = painted;
        let allow_loop_cache = !next_continuous_tick_needed && next_theme_frame_wait.is_some();
        let check_surfaces = had_dirty_msg
            || refit
            || hover_changed
            || continuous_tick_needed
            || next_continuous_tick_needed
            || had_theme_wait
            || display_checked;
        if check_surfaces {
            let (plans, cleared_paint) = {
                let mut cursors = OVERLAY.cursors();
                let Some(map) = cursors.as_mut() else {
                    break;
                };
                let was_painting = map.platform.paints;
                let paints = map.cursors.values().any(cursor_may_paint);
                map.platform.paints = paints;
                if paints {
                    OVERLAY_PAINT_STATE.store(PAINT_STATE_ALWAYS_EXCLUDE, Ordering::Release);
                }
                let plans = surfaces
                    .iter()
                    .zip(caches.iter_mut())
                    .map(|(surface, cache)| {
                        (
                            surface.layer_ptr,
                            cache.plan(map.cursors.values(), surface.geometry, allow_loop_cache),
                        )
                    })
                    .collect::<Vec<_>>();
                (plans, was_painting && !paints)
            };
            for ((layer, plan), cache) in plans.into_iter().zip(caches.iter_mut()) {
                match cache.finalize(plan, allow_loop_cache, pixmap_to_cgimage) {
                    SurfaceUpdate::Unchanged => {}
                    SurfaceUpdate::Clear => dispatch_set_layer_contents(layer, None),
                    SurfaceUpdate::Present {
                        image,
                        frame,
                        scale,
                    } => dispatch_set_layer_contents(layer, Some((image, frame, scale))),
                }
            }
            if cleared_paint {
                // Start the clear-grace timer after clear updates are queued
                // for WindowServer.
                OVERLAY_PAINT_STATE.store(encode_paint_clear_ms(paint_now_ms()), Ordering::Release);
            }
            has_pixels = caches.iter().any(SurfaceRenderCache::has_pixels);
            painted = has_pixels;
        }

        let ordered_in = order_state() != ORDERED_OUT;
        if (ordered_in || may_be_ordered_in) && !has_pixels {
            order_epoch = advance_order_epoch();
            cancel_pending_pin();
            OVERLAY_ORDER.store(ORDERED_OUT, Ordering::Release);
            may_be_ordered_in = false;
            dispatch_visibility(win_ptrs(&surfaces), false, None);
        }
        // A pinned show waits until its target is in the window stack, and is
        // retried on every wake until AppKit confirms it.
        let mut fallback_candidates = Vec::new();
        let show_pending = has_pixels && !ordered_in;
        if show_pending {
            show_request += 1;
            OVERLAY_ORDER.store((show_request << 2) | SHOW_REQUESTED, Ordering::Release);
            // If the owner's target closed, the pin worker promotes another
            // painting cursor whose target is live (or a standalone one) using
            // its single live stack read off the main queue.
            if pinned_wid.is_some() {
                fallback_candidates = OVERLAY
                    .read(|map| {
                        let displays = || surfaces.iter().map(|s| s.geometry);
                        collect_fallback_candidates_with(map, owner.as_ref(), |rs| {
                            cursor_paints_on_a_display(rs, displays())
                        })
                    })
                    .unwrap_or_default();
            }
        }

        let previous_pinned = last_pinned;
        last_pinned = pinned_wid;
        // Hidden frames leave the slot alone, so a target taken before the
        // cursor reaches a display is still new once it shows. Once ordered in
        // with an unchanged pin target, repinning is purely event-driven: only
        // incoming commands, display refits, or explicit repin signals (e.g.
        // app activation / `AXFocusedWindowChanged`) re-check the stack.
        let settled_ordered_in = order_state() == ORDERED_IN;
        let confirmed_pin = load_confirmed_pin();
        let current_pin_epochs = confirmed_pin
            .filter(|confirmed| Some(confirmed.wid) == pinned_wid)
            .and_then(|confirmed| {
                sample_pin_epochs_for_pid(
                    confirmed.epochs.target_pid,
                    surface_generation,
                    order_epoch,
                )
            });
        let pin_now = Instant::now();
        let pin_confirmation = classify_pin_confirmation(
            settled_ordered_in,
            confirmed_pin,
            pinned_wid,
            current_pin_epochs,
            pin_now,
            CONFIRMED_PIN_TTL,
        );
        let wanted = should_check_pin(PinCheck {
            had_msg,
            refit,
            repin_raised: OVERLAY.repin.is_raised(),
            ordered_in,
            pinned_wid,
            previous_pinned,
            continuous_tick_needed,
            confirmation: pin_confirmation,
        });
        if show_pending || (has_pixels && wanted) {
            let request = show_pending.then_some(show_request);
            let epoch_changed = pin_confirmation == PinConfirmation::EpochChanged;
            if epoch_changed {
                if let Some(stale) = confirmed_pin {
                    clear_confirmed_pin_if(stale);
                }
            }
            let now_needed = OVERLAY.repin.take() || show_pending || refit || epoch_changed;
            let due = pin.due(pinned_wid, pin_now, REPIN_PERIOD, now_needed, || true);
            if due && pinned_wid.is_some() {
                MacZOrderEnforcer {
                    win_ptrs: win_ptrs(&surfaces),
                    overlay_window_ids: overlay_window_ids(&surfaces),
                    surface_generation,
                    order_epoch,
                    request,
                    fallback_candidates,
                    promoted_owner: show_pending.then(|| Arc::clone(&promoted_owner)),
                }
                .reassert(pinned_wid);
                may_be_ordered_in = true;
            } else if raise_unpinned || show_pending {
                // A desktop hover has no target window to pin against.
                // Raise the normal-level, click-through overlay without
                // activating the driver so a later foreground application
                // cannot cover a standalone session cursor.
                order_epoch = advance_order_epoch();
                cancel_pending_pin();
                dispatch_visibility(win_ptrs(&surfaces), true, request);
                may_be_ordered_in = true;
            }
        }

        continuous_tick_needed = next_continuous_tick_needed;
        hover_poll_needed = next_hover_poll_needed;
        idle_fade_wait = next_idle_fade_wait;
        theme_frame_wait = next_theme_frame_wait;
        if continuous_tick_needed {
            // Sleep remainder of frame budget.
            let elapsed = Instant::now().duration_since(last_tick);
            if let Some(remaining) = target_frame_ms.checked_sub(elapsed) {
                std::thread::sleep(remaining);
            }
        }
    }
}

fn pack_appkit_point(x: f64, y: f64) -> Option<u64> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let xf = x as f32;
    let yf = y as f32;
    if !xf.is_finite() || !yf.is_finite() {
        return None;
    }
    Some((u64::from(xf.to_bits()) << 32) | u64::from(yf.to_bits()))
}

fn unpack_appkit_point(packed: u64) -> (f64, f64) {
    let x = f32::from_bits((packed >> 32) as u32);
    let y = f32::from_bits(packed as u32);
    (f64::from(x), f64::from(y))
}

/// Convert an AppKit screen point (bottom-left of primary display, +Y up) into
/// CoreGraphics global coordinates (top-left of primary display, +Y down).
fn appkit_point_to_cg((x, y): (f64, f64), primary_height: f64) -> Option<(f64, f64)> {
    if !x.is_finite() || !y.is_finite() || !primary_height.is_finite() {
        return None;
    }
    Some((x, primary_height - y))
}

/// Lock-free state shared between the AppKit global mouse monitor callback and
/// `cua-overlay-mac`'s `render_loop`. Both `(x, y)` coordinates travel in a
/// single `AtomicU64` (two `f32` bit patterns) so readers never observe torn
/// pairs, and `wake_pending` / `seq` use a `SeqCst` Dekker handshake so wakes
/// are coalesced without lost wakeups.
struct HoverPointerState {
    packed_appkit_xy: AtomicU64,
    seq: AtomicU64,
    active: AtomicBool,
    wants_hover: AtomicBool,
    wake_pending: AtomicBool,
}

impl HoverPointerState {
    const fn new() -> Self {
        Self {
            packed_appkit_xy: AtomicU64::new(0),
            seq: AtomicU64::new(0),
            active: AtomicBool::new(false),
            wants_hover: AtomicBool::new(false),
            wake_pending: AtomicBool::new(false),
        }
    }

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire)
    }

    fn set_active(&self, active: bool) {
        self.active.store(active, Ordering::Release);
    }

    fn set_wants_hover(&self, wants: bool) {
        self.wants_hover.store(wants, Ordering::SeqCst);
    }

    fn current_seq(&self) -> u64 {
        self.seq.load(Ordering::Acquire)
    }

    fn record_appkit_position(&self, x: f64, y: f64, wake: impl FnOnce()) {
        if !self.active.load(Ordering::Acquire) {
            return;
        }
        let Some(packed) = pack_appkit_point(x, y) else {
            return;
        };
        self.packed_appkit_xy.store(packed, Ordering::Relaxed);
        self.seq.fetch_add(1, Ordering::SeqCst);
        if self.wants_hover.load(Ordering::SeqCst)
            && !self.wake_pending.swap(true, Ordering::SeqCst)
        {
            wake();
        }
    }

    /// Clear `wake_pending` before parking and report whether a newer pointer
    /// sample than `seen_seq` has already been published.
    fn arm_wake_and_has_unread(&self, seen_seq: u64) -> bool {
        self.wake_pending.store(false, Ordering::SeqCst);
        self.seq.load(Ordering::SeqCst) != seen_seq
    }

    fn read_if_changed(&self, seen_seq: &mut u64) -> Option<(f64, f64)> {
        let seq = self.seq.load(Ordering::Acquire);
        if seq == 0 || seq == *seen_seq {
            return None;
        }
        let packed = self.packed_appkit_xy.load(Ordering::Relaxed);
        *seen_seq = seq;
        Some(unpack_appkit_point(packed))
    }
}

/// Atomic single-owner slot for the opaque `NSEvent` global monitor handle.
struct HoverMonitorSlot {
    token: AtomicUsize,
}

impl HoverMonitorSlot {
    const fn new() -> Self {
        Self {
            token: AtomicUsize::new(0),
        }
    }

    fn has_token(&self) -> bool {
        self.token.load(Ordering::Acquire) != 0
    }

    fn install_with(
        &self,
        state: &HoverPointerState,
        create: impl FnOnce() -> Option<usize>,
        remove: impl FnOnce(usize),
    ) -> bool {
        if self.token.load(Ordering::Acquire) != 0 {
            state.set_active(true);
            return true;
        }
        let Some(raw) = create().filter(|&ptr| ptr != 0) else {
            state.set_active(false);
            return false;
        };
        state.set_active(true);
        if self
            .token
            .compare_exchange(0, raw, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            remove(raw);
        }
        true
    }

    fn remove_with(&self, state: &HoverPointerState, remove: impl FnOnce(usize)) -> bool {
        state.set_active(false);
        state.set_wants_hover(false);
        let raw = self.token.swap(0, Ordering::AcqRel);
        if raw != 0 {
            remove(raw);
            true
        } else {
            false
        }
    }
}

static HOVER_POINTER: HoverPointerState = HoverPointerState::new();
static HOVER_MONITOR: HoverMonitorSlot = HoverMonitorSlot::new();

fn remove_raw_hover_monitor(_mtm: objc2_foundation::MainThreadMarker, raw: usize) {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::NSEvent;

    // SAFETY: `raw` came from `Retained::into_raw` on the return value of
    // `NSEvent::addGlobalMonitorForEventsMatchingMask_handler`, ownership was
    // taken exclusively via atomic `swap(0, ...)`, and `_mtm` proves we are on
    // the AppKit main thread.
    if let Some(monitor) = unsafe { Retained::from_raw(raw as *mut AnyObject) } {
        unsafe { NSEvent::removeMonitor(&monitor) };
        // `monitor` drops here, releasing the single retained reference.
    }
}

fn global_pointer_monitor_mask() -> objc2_app_kit::NSEventMask {
    use objc2_app_kit::NSEventMask;

    NSEventMask::MouseMoved
        | NSEventMask::LeftMouseDragged
        | NSEventMask::RightMouseDragged
        | NSEventMask::OtherMouseDragged
        | NSEventMask::LeftMouseDown
        | NSEventMask::RightMouseDown
        | NSEventMask::OtherMouseDown
}

fn is_mouse_down_event_type(event_type: objc2_app_kit::NSEventType) -> bool {
    use objc2_app_kit::NSEventType;

    matches!(
        event_type,
        NSEventType::LeftMouseDown | NSEventType::RightMouseDown | NSEventType::OtherMouseDown
    )
}

fn handle_global_pointer_event(
    is_mouse_down: bool,
    x: f64,
    y: f64,
    hover: &HoverPointerState,
    repin_epoch: &AtomicU64,
    confirmed: &Mutex<Option<ConfirmedPin>>,
    wake: impl FnOnce(),
) {
    if is_mouse_down {
        // Clicking an already-frontmost, already-focused target window raises
        // it above the normal-level overlay without emitting AX or workspace
        // notifications. Invalidate without waking an idle render loop.
        invalidate_confirmed_pin_in(repin_epoch, confirmed);
        return;
    }
    hover.record_appkit_position(x, y, wake);
}

fn install_hover_pointer_monitor(mtm: objc2_foundation::MainThreadMarker) -> bool {
    use block2::RcBlock;
    use objc2::rc::Retained;
    use objc2_app_kit::NSEvent;

    let installed = HOVER_MONITOR.install_with(
        &HOVER_POINTER,
        || {
            let mask = global_pointer_monitor_mask();
            let block = RcBlock::new(|event: NonNull<NSEvent>| {
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    // SAFETY: AppKit lends `event` for the duration of the block.
                    // Global monitor events have a `nil` window, so
                    // `locationInWindow` returns AppKit screen coordinates with
                    // no WindowServer IPC.
                    let event_ref = unsafe { event.as_ref() };
                    let is_mouse_down = is_mouse_down_event_type(unsafe { event_ref.r#type() });
                    let loc = unsafe { event_ref.locationInWindow() };
                    handle_global_pointer_event(
                        is_mouse_down,
                        loc.x,
                        loc.y,
                        &HOVER_POINTER,
                        &REPIN_EPOCH,
                        &CONFIRMED_PIN,
                        || {
                            let _ = OVERLAY.post(OverlayMsg::Wake);
                        },
                    );
                }));
            });
            // SAFETY: Called on the main thread after `NSApp.finishLaunching`.
            // AppKit copies `block` internally and retains it until
            // `NSEvent::removeMonitor` is called.
            let monitor =
                unsafe { NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mask, &block) }?;
            Some(Retained::into_raw(monitor) as usize)
        },
        |raw| remove_raw_hover_monitor(mtm, raw),
    );
    if !installed {
        tracing::warn!(
            "macOS cursor overlay: NSEvent global pointer monitor unavailable; falling back to cached-source hover polling"
        );
    }
    installed
}

fn remove_hover_pointer_monitor_on_main(mtm: objc2_foundation::MainThreadMarker) {
    let _ = HOVER_MONITOR.remove_with(&HOVER_POINTER, |raw| remove_raw_hover_monitor(mtm, raw));
}

fn teardown_hover_pointer_monitor() {
    HOVER_POINTER.set_active(false);
    HOVER_POINTER.set_wants_hover(false);
    if !HOVER_MONITOR.has_token() {
        return;
    }
    if let Some(mtm) = objc2_foundation::MainThreadMarker::new() {
        remove_hover_pointer_monitor_on_main(mtm);
    } else {
        crate::ax::main_thread::dispatch_main_uncancellable(|| {
            if let Some(mtm) = objc2_foundation::MainThreadMarker::new() {
                remove_hover_pointer_monitor_on_main(mtm);
            }
        });
    }
}

fn hardware_cursor_position_with_source<S, E>(
    cached_source: &mut Option<S>,
    mut make_source: impl FnMut() -> Option<S>,
    mut make_event: impl FnMut(&S) -> Option<E>,
    location: impl FnOnce(E) -> (f64, f64),
) -> Option<(f64, f64)> {
    let was_cached = cached_source.is_some();
    let source = match cached_source.as_ref() {
        Some(source) => source,
        None => cached_source.insert(make_source()?),
    };
    if let Some(event) = make_event(source) {
        return Some(location(event));
    }
    // Drop a potentially stale source (e.g. after a WindowServer reset) and
    // retry once when it came from the thread-local cache.
    *cached_source = None;
    if !was_cached {
        return None;
    }
    let fresh = cached_source.insert(make_source()?);
    match make_event(fresh) {
        Some(event) => Some(location(event)),
        None => {
            *cached_source = None;
            None
        }
    }
}

fn hardware_cursor_position() -> Option<(f64, f64)> {
    use core_graphics::{
        event::CGEvent,
        event_source::{CGEventSource, CGEventSourceStateID},
    };
    use std::cell::RefCell;

    thread_local! {
        static HID_EVENT_SOURCE: RefCell<Option<CGEventSource>> = const { RefCell::new(None) };
    }

    HID_EVENT_SOURCE
        .try_with(|slot| {
            let mut guard = slot.borrow_mut();
            hardware_cursor_position_with_source(
                &mut guard,
                || CGEventSource::new(CGEventSourceStateID::HIDSystemState).ok(),
                |source| CGEvent::new(source.clone()).ok(),
                |event| {
                    let location = event.location();
                    (location.x, location.y)
                },
            )
        })
        .ok()
        .flatten()
}

type LayerContents = (RetainedCgImage, [f64; 4], f64);

struct LayerCommitState<T> {
    in_flight: bool,
    pending: Vec<(usize, T)>,
}

/// Coalesces per-layer updates so at most one commit callback is queued or
/// running on `_dispatch_main_q` at a time. Newer frames replace stale pending
/// frames for the same display layer while preserving the latest update for
/// every display and guaranteeing the final frame is always delivered.
struct LayerCommitCoalescer<T> {
    state: Mutex<LayerCommitState<T>>,
}

impl<T> LayerCommitCoalescer<T> {
    const fn new() -> Self {
        Self {
            state: Mutex::new(LayerCommitState {
                in_flight: false,
                pending: Vec::new(),
            }),
        }
    }

    /// Store the latest update for `layer_ptr` and return `true` when the
    /// caller must schedule the sole in-flight commit callback.
    fn enqueue(&self, layer_ptr: usize, contents: T) -> bool {
        let displaced = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let replaced = if let Some((_, slot)) =
                state.pending.iter_mut().find(|(ptr, _)| *ptr == layer_ptr)
            {
                Some(std::mem::replace(slot, contents))
            } else {
                state.pending.push((layer_ptr, contents));
                None
            };
            let should_schedule = !state.in_flight;
            if should_schedule {
                state.in_flight = true;
            }
            (replaced, should_schedule)
        };
        // Drop any displaced `RetainedCgImage` outside the mutex.
        drop(displaced.0);
        displaced.1
    }

    /// Remove any pending (not yet drained) update for `layer_ptr`.
    fn cancel_layer(&self, layer_ptr: usize) {
        let removed = {
            let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            state
                .pending
                .iter()
                .position(|(ptr, _)| *ptr == layer_ptr)
                .map(|idx| state.pending.swap_remove(idx))
        };
        drop(removed);
    }

    fn take_pending_or_finish(&self) -> Option<Vec<(usize, T)>> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.pending.is_empty() {
            state.in_flight = false;
            None
        } else {
            Some(std::mem::take(&mut state.pending))
        }
    }

    fn complete_or_reschedule(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.pending.is_empty() {
            state.in_flight = false;
            false
        } else {
            true
        }
    }

    /// Drain one coalesced batch, execute `apply`, and either release the
    /// in-flight slot (if no newer update arrived) or call `schedule` once to
    /// deliver the latest update without starving the main queue.
    fn drain_one(&self, apply: impl FnOnce(Vec<(usize, T)>), schedule: impl FnOnce()) {
        struct FinishGuard<'a, T, F: FnOnce()> {
            coalescer: &'a LayerCommitCoalescer<T>,
            schedule: Option<F>,
        }
        impl<T, F: FnOnce()> Drop for FinishGuard<'_, T, F> {
            fn drop(&mut self) {
                if self.coalescer.complete_or_reschedule() {
                    if let Some(schedule) = self.schedule.take() {
                        schedule();
                    }
                }
            }
        }
        let Some(batch) = self.take_pending_or_finish() else {
            return;
        };
        let _guard = FinishGuard {
            coalescer: self,
            schedule: Some(schedule),
        };
        apply(batch);
    }

    #[cfg(test)]
    fn is_in_flight(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight
    }
}

static LAYER_COMMIT_COALESCER: LayerCommitCoalescer<Option<LayerContents>> =
    LayerCommitCoalescer::new();

fn apply_layer_contents_batch(batch: Vec<(usize, Option<LayerContents>)>) {
    use objc2::runtime::AnyObject;
    use objc2::{class, msg_send};
    use objc2_foundation::{NSPoint, NSRect, NSSize};

    unsafe {
        // A standalone layer animates frame and contents changes by default.
        let _: () = msg_send![class!(CATransaction), begin];
        let _: () = msg_send![class!(CATransaction), setDisableActions: true];
        for (layer_ptr, contents) in &batch {
            let layer = *layer_ptr as *mut AnyObject;
            if layer.is_null() {
                continue;
            }
            let cg_id = match contents.as_ref() {
                Some((image, [x, top, w, h], scale)) => {
                    let root: *mut AnyObject = msg_send![layer, superlayer];
                    if root.is_null() {
                        continue;
                    }
                    let flipped: bool = msg_send![root, isGeometryFlipped];
                    let bounds: NSRect = msg_send![root, bounds];
                    let y = if flipped {
                        *top
                    } else {
                        bounds.size.height - top - h
                    };
                    let frame = NSRect::new(NSPoint::new(*x, y), NSSize::new(*w, *h));
                    let _: () = msg_send![layer, setContentsScale: *scale];
                    let _: () = msg_send![layer, setFrame: frame];
                    // setContents: expects an `id` (type '@'), not a raw void pointer.
                    // CGImageRef is toll-free bridged to NSObject.
                    image.as_ptr() as *mut AnyObject
                }
                None => std::ptr::null_mut::<AnyObject>(),
            };
            let _: () = msg_send![layer, setContents: cg_id];
        }
        let _: () = msg_send![class!(CATransaction), commit];
    }
    // Release retained `CGImage` handles after `CATransaction::commit`.
    drop(batch);
}

fn schedule_layer_commit() {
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

    unsafe extern "C" fn set_contents_cb(_ctx: *mut c_void) {
        LAYER_COMMIT_COALESCER.drain_one(apply_layer_contents_batch, schedule_layer_commit);
    }

    unsafe {
        // &_dispatch_main_q is the queue pointer (same as dispatch_get_main_queue()).
        let main_queue = &raw const _dispatch_main_q as *const c_void;
        dispatch_async_f(main_queue, std::ptr::null_mut(), set_contents_cb);
    }
}

/// Place `contents` (`(image, frame, scale)`) on the tile `CALayer` via a
/// single in-flight `dispatch_async(main_queue, ...)` commit; `None` clears it.
fn dispatch_set_layer_contents(
    layer_ptr: usize,
    contents: Option<(RetainedCgImage, [f64; 4], f64)>,
) {
    if LAYER_COMMIT_COALESCER.enqueue(layer_ptr, contents) {
        schedule_layer_commit();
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

/// Whether window `target_wid` is the frontmost visible window of the
/// frontmost app: on screen at the normal level, its app frontmost, no other
/// app's window over it, and its app's topmost window. Also used by scroll to
/// decide whether a wheel event reaches the window.
pub(crate) fn target_is_frontmost_visible_window(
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

const NS_WINDOW_BELOW: i64 = -1;
const NS_WINDOW_ABOVE: i64 = 1;

/// Ordering action for pinning the layer-0 overlay relative to a target window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PinOrder {
    /// Order immediately above `target_wid` (`NSWindowAbove`), optionally
    /// following with `orderFrontRegardless` when `target_wid` is already the
    /// frontmost visible normal window.
    Above { target_wid: u64, raise_front: bool },
    /// Order immediately below `anchor_wid` (`NSWindowBelow`) so the layer-0
    /// overlay is not lifted above the frontmost app's top window while a
    /// background target transiently sits above it.
    Below { anchor_wid: u64 },
}

/// Choose how to order the overlay windows for `target_wid` given the live
/// overlay-free layer-0 stack and WindowServer's frontmost pid. Returns `None`
/// when `target_wid` is not an on-screen layer-0 window.
fn plan_pin_order(
    target_wid: u64,
    frontmost_pid: Option<i32>,
    windows: &[crate::windows::WindowInfo],
) -> Option<PinOrder> {
    if target_wid == 0 {
        return None;
    }
    let target = windows.iter().find(|window| {
        u64::from(window.window_id) == target_wid && window.is_on_screen && window.layer == 0
    })?;
    if let Some(front_pid) = frontmost_pid.filter(|&pid| pid != target.pid) {
        let front_top = windows
            .iter()
            .filter(|window| {
                window.window_id != 0
                    && window.pid == front_pid
                    && window.is_on_screen
                    && window.layer == 0
                    && window.bounds.width > 1.0
                    && window.bounds.height > 1.0
            })
            .max_by_key(|window| window.z_index);
        if let Some(front_top) = front_top {
            if matches!(
                (target.z_index, front_top.z_index),
                (Some(target_z), Some(front_z)) if target_z > front_z
            ) {
                return Some(PinOrder::Below {
                    anchor_wid: u64::from(front_top.window_id),
                });
            }
        }
    }
    let raise_front = target_is_frontmost_visible_window(target_wid, frontmost_pid, windows);
    Some(PinOrder::Above {
        target_wid,
        raise_front,
    })
}

type PromotedOwner = Arc<Mutex<Option<(u64, CursorKey)>>>;

#[derive(Debug, Clone, PartialEq, Eq)]
enum ResolvedPinAction {
    Order {
        order: PinOrder,
        promoted: Option<CursorKey>,
    },
    /// Every overlay window is already ordered in at the exact target stacking
    /// slot with no intervening non-overlay window; skip AppKit ordering calls.
    AlreadyOrdered {
        order: PinOrder,
        promoted: Option<CursorKey>,
    },
    RaiseUnpinned {
        promoted: CursorKey,
    },
    Skip,
}

/// Whether every overlay window is already on screen at layer 0 in the exact
/// slot required by `order`, with no non-overlay layer-0 window between it and
/// the anchor/target.
fn is_already_ordered_for_pin(
    order: PinOrder,
    overlay_window_ids: &[u32],
    all_windows: &[crate::windows::WindowInfo],
) -> bool {
    if overlay_window_ids.is_empty() {
        return false;
    }
    let Some(overlay_zs) = overlay_window_ids
        .iter()
        .map(|&oid| {
            all_windows
                .iter()
                .find(|w| w.window_id == oid && w.is_on_screen && w.layer == 0)
                .and_then(|w| w.z_index)
        })
        .collect::<Option<Vec<_>>>()
    else {
        return false;
    };
    match order {
        PinOrder::Above { target_wid, .. } => {
            let Some(target_z) = all_windows
                .iter()
                .find(|w| u64::from(w.window_id) == target_wid && w.is_on_screen && w.layer == 0)
                .and_then(|w| w.z_index)
            else {
                return false;
            };
            let Some(&max_overlay_z) = overlay_zs.iter().max() else {
                return false;
            };
            if !overlay_zs.iter().all(|&oz| oz > target_z) {
                return false;
            }
            !all_windows.iter().any(|w| {
                w.is_on_screen
                    && w.layer == 0
                    && !overlay_window_ids.contains(&w.window_id)
                    && w.z_index
                        .is_some_and(|wz| target_z < wz && wz < max_overlay_z)
            })
        }
        PinOrder::Below { anchor_wid } => {
            let Some(anchor_z) = all_windows
                .iter()
                .find(|w| u64::from(w.window_id) == anchor_wid && w.is_on_screen && w.layer == 0)
                .and_then(|w| w.z_index)
            else {
                return false;
            };
            let Some(&min_overlay_z) = overlay_zs.iter().min() else {
                return false;
            };
            if !overlay_zs.iter().all(|&oz| oz < anchor_z) {
                return false;
            }
            !all_windows.iter().any(|w| {
                w.is_on_screen
                    && w.layer == 0
                    && !overlay_window_ids.contains(&w.window_id)
                    && w.z_index
                        .is_some_and(|wz| min_overlay_z < wz && wz < anchor_z)
            })
        }
    }
}

/// Resolve the ordering action for `target_wid` (or the first live/standalone
/// show fallback) using at most one live `fetch_stack` lookup and at most one
/// `frontmost` lookup.
fn resolve_pin_with_stack(
    target_wid: u64,
    fallback_candidates: &[(CursorKey, Option<u64>)],
    fetch_stack: impl FnOnce() -> Vec<crate::windows::WindowInfo>,
    frontmost: impl FnOnce() -> Option<i32>,
) -> ResolvedPinAction {
    if target_wid == 0 && fallback_candidates.is_empty() {
        return ResolvedPinAction::Skip;
    }
    let windows = fetch_stack();
    if target_wid != 0 && target_in_stack(target_wid, &windows) {
        return match plan_pin_order(target_wid, frontmost(), &windows) {
            Some(order) => ResolvedPinAction::Order {
                order,
                promoted: None,
            },
            None => ResolvedPinAction::Skip,
        };
    }
    if let Some((key, pin)) = showable_pin(fallback_candidates.iter().cloned(), |wid| {
        target_in_stack(wid, &windows)
    }) {
        return match pin {
            Some(alt_wid) => match plan_pin_order(alt_wid, frontmost(), &windows) {
                Some(order) => ResolvedPinAction::Order {
                    order,
                    promoted: Some(key),
                },
                None => ResolvedPinAction::Skip,
            },
            None => ResolvedPinAction::RaiseUnpinned { promoted: key },
        };
    }
    ResolvedPinAction::Skip
}

/// Resolve a pin action against the unfiltered layer-0 stack (including the
/// overlay's own windows) in one lookup, returning
/// [`ResolvedPinAction::AlreadyOrdered`] when `already_ordered_in` is true and
/// every overlay window already sits in the desired slot.
fn resolve_pin_with_overlay_stack(
    target_wid: u64,
    fallback_candidates: &[(CursorKey, Option<u64>)],
    overlay_window_ids: &[u32],
    already_ordered_in: bool,
    fetch_all_stack: impl FnOnce() -> Vec<crate::windows::WindowInfo>,
    frontmost: impl FnOnce() -> Option<i32>,
) -> ResolvedPinAction {
    if target_wid == 0 && fallback_candidates.is_empty() {
        return ResolvedPinAction::Skip;
    }
    let all_windows = fetch_all_stack();
    let non_overlay: Vec<crate::windows::WindowInfo> = all_windows
        .iter()
        .filter(|w| !overlay_window_ids.contains(&w.window_id))
        .cloned()
        .collect();
    match resolve_pin_with_stack(target_wid, fallback_candidates, || non_overlay, frontmost) {
        ResolvedPinAction::Order { order, promoted }
            if already_ordered_in
                && is_already_ordered_for_pin(order, overlay_window_ids, &all_windows) =>
        {
            ResolvedPinAction::AlreadyOrdered { order, promoted }
        }
        other => other,
    }
}

fn record_promoted_owner(
    promoted_owner: Option<&PromotedOwner>,
    request: Option<u64>,
    key: Option<CursorKey>,
) {
    let (Some(slot), Some(req), Some(key)) = (promoted_owner, request, key) else {
        return;
    };
    if OVERLAY_ORDER.load(Ordering::Acquire) == ((req << 2) | SHOW_REQUESTED) {
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some((req, key));
    }
}

struct PinDispatchPayload {
    win_ptrs: Vec<usize>,
    overlay_window_ids: Vec<u32>,
    surface_generation: u64,
    order_epoch: u64,
    target_wid: u64,
    request: Option<u64>,
    fallback_candidates: Vec<(CursorKey, Option<u64>)>,
    promoted_owner: Option<PromotedOwner>,
}

/// Merge a newer pin payload over an unstarted pending one without dropping a
/// pending `show_pending` request (or its fallback/promotion metadata) from the
/// same `order_epoch`, while always adopting the newest target and window list.
fn merge_pin_payload(prev: PinDispatchPayload, mut next: PinDispatchPayload) -> PinDispatchPayload {
    if prev.order_epoch == next.order_epoch && next.request.is_none() && prev.request.is_some() {
        next.request = prev.request;
        if next.promoted_owner.is_none() {
            next.promoted_owner = prev.promoted_owner;
        }
        if next.fallback_candidates.is_empty() {
            next.fallback_candidates = prev.fallback_candidates;
        }
    }
    next
}

struct PinCoalescerState<T> {
    in_flight: bool,
    pending: Option<T>,
}

/// Coalesces pin requests so at most one pin operation (off-main-queue stack
/// resolution plus optional main-queue AppKit ordering) is in flight at a time.
/// Mirrors [`LayerCommitCoalescer`].
struct PinCoalescer<T> {
    state: Mutex<PinCoalescerState<T>>,
}

impl<T> PinCoalescer<T> {
    const fn new() -> Self {
        Self {
            state: Mutex::new(PinCoalescerState {
                in_flight: false,
                pending: None,
            }),
        }
    }

    /// Store `item`, merging over any unstarted pending item via `merge`, and
    /// return `true` when the caller must wake the sole in-flight worker.
    fn enqueue(&self, item: T, merge: impl FnOnce(T, T) -> T) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pending = Some(match state.pending.take() {
            Some(prev) => merge(prev, item),
            None => item,
        });
        if state.in_flight {
            false
        } else {
            state.in_flight = true;
            true
        }
    }

    fn take_pending_or_finish(&self) -> Option<T> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        match state.pending.take() {
            Some(item) => Some(item),
            None => {
                state.in_flight = false;
                None
            }
        }
    }

    fn complete_or_reschedule(&self) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.pending.is_some() {
            true
        } else {
            state.in_flight = false;
            false
        }
    }

    fn cancel_pending(&self) -> Option<T> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pending
            .take()
    }

    /// Atomically release `in_flight` and take any queued pending item under
    /// the same lock so a concurrent `enqueue` cannot slip between cancelling
    /// pending work and clearing `in_flight`.
    fn cancel_pending_and_release_in_flight(&self) -> Option<T> {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.in_flight = false;
        state.pending.take()
    }

    #[cfg(test)]
    fn is_in_flight(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .in_flight
    }
}

static PIN_COALESCER: PinCoalescer<PinDispatchPayload> = PinCoalescer::new();

fn cancel_pending_pin() {
    if let Some(cancelled) = PIN_COALESCER.cancel_pending() {
        settle_show(cancelled.request, false);
    }
}

fn pin_payload_is_current(surface_generation: u64, order_epoch: u64) -> bool {
    surface_generation == SURFACE_GENERATION.load(Ordering::Acquire)
        && order_epoch == OVERLAY_ORDER_EPOCH.load(Ordering::Acquire)
}

/// Releases the sole in-flight pin slot (or wakes the worker if a newer pin
/// arrived while AppKit ordering ran) when dropped on `_dispatch_main_q`.
struct PinFlightGuard;

impl Drop for PinFlightGuard {
    fn drop(&mut self) {
        if PIN_COALESCER.complete_or_reschedule() {
            schedule_pin_worker();
        }
    }
}

struct MainPinApply {
    win_ptrs: Vec<usize>,
    surface_generation: u64,
    order_epoch: u64,
    request: Option<u64>,
    promoted_owner: Option<PromotedOwner>,
    action: ResolvedPinAction,
    _flight: PinFlightGuard,
}

fn dispatch_apply_pin_on_main(payload: PinDispatchPayload, action: ResolvedPinAction) {
    #[link(name = "System", kind = "framework")]
    extern "C" {
        static _dispatch_main_q: u8;
        fn dispatch_async_f(
            queue: *const c_void,
            context: *mut c_void,
            work: unsafe extern "C" fn(*mut c_void),
        );
    }

    unsafe extern "C" fn apply_pin_cb(ctx: *mut c_void) {
        let MainPinApply {
            win_ptrs,
            surface_generation,
            order_epoch,
            request,
            promoted_owner,
            action,
            _flight,
        } = *Box::from_raw(ctx as *mut MainPinApply);

        // Serialized on `_dispatch_main_q` with `rebuild_surfaces` and
        // visibility transitions: never touch disposed `NSWindow` pointers or
        // re-order a hidden/re-raised overlay back in.
        if !pin_payload_is_current(surface_generation, order_epoch) || order_state() == ORDERED_OUT
        {
            settle_show(request, false);
            return;
        }

        match action {
            ResolvedPinAction::Order { order, promoted } => {
                for win_ptr in win_ptrs {
                    let win = win_ptr as *mut objc2::runtime::AnyObject;
                    match order {
                        PinOrder::Above {
                            target_wid,
                            raise_front,
                        } => {
                            // relativeTo: takes NSInteger (i64 on 64-bit).
                            let _: () = objc2::msg_send![
                                win,
                                orderWindow: NS_WINDOW_ABOVE relativeTo: target_wid as i64
                            ];

                            // Tahoe can leave a normal-level transparent window behind an
                            // already-frontmost cross-process target even after the relative
                            // ordering request. `orderFrontRegardless` does not activate the
                            // driver app. Use it only when the exact target is already the
                            // frontmost visible normal window (and the overlay was not already
                            // immediately above it), so background actions do not put the
                            // overlay above the user's foreground app.
                            if raise_front {
                                let _: () = objc2::msg_send![win, orderFrontRegardless];
                            }
                        }
                        PinOrder::Below { anchor_wid } => {
                            let _: () = objc2::msg_send![
                                win,
                                orderWindow: NS_WINDOW_BELOW relativeTo: anchor_wid as i64
                            ];
                        }
                    }
                }
                // WindowServer ordering is asynchronous; never confirm here.
                // A subsequent verified `AlreadyOrdered` read confirms once the
                // overlay is actually observed in its target slot.
                clear_confirmed_pin();
                record_promoted_owner(promoted_owner.as_ref(), request, promoted);
                settle_show(request, true);
            }
            ResolvedPinAction::RaiseUnpinned { promoted } => {
                clear_confirmed_pin();
                for win_ptr in win_ptrs {
                    let win = win_ptr as *mut objc2::runtime::AnyObject;
                    let _: () = objc2::msg_send![win, orderFrontRegardless];
                }
                record_promoted_owner(promoted_owner.as_ref(), request, Some(promoted));
                settle_show(request, true);
            }
            ResolvedPinAction::AlreadyOrdered { promoted, .. } => {
                // `run_pin_worker_loop` handles `AlreadyOrdered` inline; settle
                // defensively without writing confirmation if ever reached.
                record_promoted_owner(promoted_owner.as_ref(), request, promoted);
                settle_show(request, true);
            }
            ResolvedPinAction::Skip => {
                clear_confirmed_pin();
                settle_show(request, false);
            }
        }
    }

    let apply = Box::new(MainPinApply {
        win_ptrs: payload.win_ptrs,
        surface_generation: payload.surface_generation,
        order_epoch: payload.order_epoch,
        request: payload.request,
        promoted_owner: payload.promoted_owner,
        action,
        _flight: PinFlightGuard,
    });
    unsafe {
        let main_queue = &raw const _dispatch_main_q as *const c_void;
        dispatch_async_f(
            main_queue,
            Box::into_raw(apply) as *mut c_void,
            apply_pin_cb,
        );
    }
}

/// On unwind out of `run_pin_worker_loop`, settle any in-flight show request as
/// not ordered so `OVERLAY_ORDER` cannot remain stuck in `SHOW_REQUESTED`, then
/// release `in_flight` or reschedule the worker if a newer pin arrived.
struct WorkerPanicGuard<'a, T, S, R>
where
    S: FnMut(Option<u64>, bool),
    R: FnMut(),
{
    armed: bool,
    request: Option<u64>,
    coalescer: &'a PinCoalescer<T>,
    settle: S,
    reschedule: R,
}

impl<T, S, R> Drop for WorkerPanicGuard<'_, T, S, R>
where
    S: FnMut(Option<u64>, bool),
    R: FnMut(),
{
    fn drop(&mut self) {
        if self.armed {
            (self.settle)(self.request, false);
            if self.coalescer.complete_or_reschedule() {
                (self.reschedule)();
            }
        }
    }
}

fn run_pin_worker_thread(rx: std::sync::mpsc::Receiver<()>, mut run: impl FnMut()) {
    while rx.recv().is_ok() {
        if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut run)) {
            let detail = payload
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("non-string panic payload");
            tracing::error!(panic = detail, "macOS cursor overlay: pin worker panicked");
        }
    }
}

fn run_pin_worker_loop() {
    loop {
        let Some(payload) = PIN_COALESCER.take_pending_or_finish() else {
            break;
        };
        let mut panic_guard = WorkerPanicGuard {
            armed: true,
            request: payload.request,
            coalescer: &PIN_COALESCER,
            settle: settle_show,
            reschedule: schedule_pin_worker,
        };
        if !pin_payload_is_current(payload.surface_generation, payload.order_epoch) {
            settle_show(payload.request, false);
            panic_guard.armed = false;
            continue;
        }
        let checked_at = Instant::now();
        let epochs_before = sample_pin_epochs_for_observer(
            crate::events::current_stacking_observer(),
            payload.surface_generation,
            payload.order_epoch,
        );
        let already_ordered_in = payload.request.is_none() && order_state() == ORDERED_IN;
        let mut resolved_target_pid: Option<u32> = None;
        let action = resolve_pin_with_overlay_stack(
            payload.target_wid,
            &payload.fallback_candidates,
            &payload.overlay_window_ids,
            already_ordered_in,
            || {
                let windows = crate::windows::visible_windows_without_spaces();
                resolved_target_pid = windows
                    .iter()
                    .find(|w| {
                        !payload.overlay_window_ids.contains(&w.window_id)
                            && u64::from(w.window_id) == payload.target_wid
                            && w.is_on_screen
                            && w.layer == 0
                    })
                    .and_then(|w| u32::try_from(w.pid).ok())
                    .filter(|&pid| pid > 0);
                windows
            },
            crate::apps::frontmost_pid,
        );
        match action {
            ResolvedPinAction::Order { .. } => {
                clear_confirmed_pin();
                if !pin_payload_is_current(payload.surface_generation, payload.order_epoch) {
                    settle_show(payload.request, false);
                    panic_guard.armed = false;
                    continue;
                }
                // Transfer `in_flight` ownership to `MainPinApply._flight` on `_dispatch_main_q`.
                panic_guard.armed = false;
                dispatch_apply_pin_on_main(payload, action);
                break;
            }
            ResolvedPinAction::RaiseUnpinned { .. } => {
                clear_confirmed_pin();
                if !pin_payload_is_current(payload.surface_generation, payload.order_epoch) {
                    settle_show(payload.request, false);
                    panic_guard.armed = false;
                    continue;
                }
                // Transfer `in_flight` ownership to `MainPinApply._flight` on `_dispatch_main_q`.
                panic_guard.armed = false;
                dispatch_apply_pin_on_main(payload, action);
                break;
            }
            ResolvedPinAction::AlreadyOrdered { ref promoted, .. } => {
                let target_wid = payload.target_wid;
                record_promoted_owner(
                    payload.promoted_owner.as_ref(),
                    payload.request,
                    promoted.clone(),
                );
                settle_show(payload.request, true);
                update_confirmed_pin_for_action(
                    target_wid,
                    &action,
                    resolved_target_pid,
                    epochs_before,
                    checked_at,
                );
                panic_guard.armed = false;
            }
            ResolvedPinAction::Skip => {
                clear_confirmed_pin();
                settle_show(payload.request, false);
                panic_guard.armed = false;
            }
        }
    }
}

fn schedule_pin_worker() {
    static WORKER: std::sync::OnceLock<Option<std::sync::mpsc::SyncSender<()>>> =
        std::sync::OnceLock::new();
    let tx = WORKER.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        match std::thread::Builder::new()
            .name("cua-overlay-pin".into())
            .spawn(move || run_pin_worker_thread(rx, run_pin_worker_loop))
        {
            Ok(_) => Some(tx),
            Err(error) => {
                tracing::warn!("macOS cursor overlay: failed to spawn pin worker: {error}");
                None
            }
        }
    });
    let disconnected = match tx {
        Some(tx) => matches!(
            tx.try_send(()),
            Err(std::sync::mpsc::TrySendError::Disconnected(()))
        ),
        None => true,
    };
    if disconnected {
        if let Some(cancelled) = PIN_COALESCER.cancel_pending_and_release_in_flight() {
            settle_show(cancelled.request, false);
        }
    }
}

/// Order every overlay window above `target_wid` via a single-flight coalesced
/// worker (resolving WindowServer stacking off `_dispatch_main_q`) followed by
/// a single main-queue AppKit ordering step when the overlay is not already in
/// the exact target slot.
fn dispatch_pin_above(payload: PinDispatchPayload) {
    if payload.target_wid == 0 && payload.fallback_candidates.is_empty() {
        settle_show(payload.request, false);
        return;
    }
    if PIN_COALESCER.enqueue(payload, merge_pin_payload) {
        schedule_pin_worker();
    }
}

// ── Z-order enforcer (macOS impl of cursor_overlay::ZOrderEnforcer) ──────

/// macOS implementation of [`cursor_overlay::ZOrderEnforcer`].
///
/// Holds the NSWindow pointer as a `usize`, coalesces stacking resolution on a
/// bounded background worker, and dispatches only the resolved
/// `orderWindow:relativeTo:` call to the main queue (AppKit must run on the
/// main thread).
///
/// `target = None` is treated as a no-op here. Direct unpinned cursor commands
/// raise the overlay once in the render loop, while this enforcer remains
/// responsible only for target-relative ordering.
struct MacZOrderEnforcer {
    win_ptrs: Vec<usize>,
    overlay_window_ids: Vec<u32>,
    surface_generation: u64,
    order_epoch: u64,
    /// The show request this ordering settles; `None` for a repin.
    request: Option<u64>,
    fallback_candidates: Vec<(CursorKey, Option<u64>)>,
    promoted_owner: Option<PromotedOwner>,
}

impl ZOrderEnforcer for MacZOrderEnforcer {
    fn reassert(&self, target: Option<u64>) {
        if let Some(wid) = target {
            dispatch_pin_above(PinDispatchPayload {
                win_ptrs: self.win_ptrs.clone(),
                overlay_window_ids: self.overlay_window_ids.clone(),
                surface_generation: self.surface_generation,
                order_epoch: self.order_epoch,
                target_wid: wid,
                request: self.request,
                fallback_candidates: self.fallback_candidates.clone(),
                promoted_owner: self.promoted_owner.clone(),
            });
        }
        // target = None → no-op; see struct doc comment.
    }
}

/// Create an owned `CGImage` from a `tiny_skia::Pixmap` (premultiplied RGBA),
/// transferring ownership of its pixel buffer without copying.
fn pixmap_to_cgimage(pixmap: tiny_skia::Pixmap) -> Option<RetainedCgImage> {
    let w = pixmap.width() as usize;
    let h = pixmap.height() as usize;
    if w == 0 || h == 0 {
        return None;
    }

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

        // Move the pixmap's pixel buffer into a boxed Vec; the data provider
        // owns it and frees it via release_pixel_data when the CGImage drops.
        let pixels_box = Box::new(pixmap.take());
        let len = pixels_box.len();
        let ptr = pixels_box.as_ptr();
        let info = Box::into_raw(pixels_box) as *mut c_void;

        let cs = CGColorSpaceCreateDeviceRGB();
        let provider =
            CGDataProviderCreateWithData(info, ptr as *const c_void, len, Some(release_pixel_data));
        if provider.is_null() {
            drop(Box::from_raw(info as *mut Vec<u8>));
            CGColorSpaceRelease(cs);
            return None;
        }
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
        // Do NOT drop info here — release_pixel_data owns it now.

        NonNull::new(img).map(RetainedCgImage)
    }
}

// ── Headless unit tests for the keyed render collection ───────────────────
//
// These prove the per-session ownership data model, the session_end removal
// lifecycle and the "default" guard WITHOUT any
// AppKit / NSWindow. The on-screen rendering (CGImage / CALayer setContents)
// still needs a real display and is verified separately on the macOS VM.

#[cfg(test)]
mod tests {
    use super::*;
    use cursor_overlay::render_state::CURSOR_PAINT_MARGIN;

    /// A raised target window must get the overlay back above it at once,
    /// even with no pin change and a parked render loop; nothing re-orders
    /// an overlay that has no pin target.
    #[test]
    fn another_apps_activation_requests_a_repin_and_our_own_does_not() {
        let _serial = REPIN_TEST_LOCK.lock().unwrap();
        take_repin_request();
        let gen0 = crate::apps::frontmost_pid_cache_generation();
        repin_on_application_activation(100, 100);
        let gen1 = crate::apps::frontmost_pid_cache_generation();
        assert_ne!(gen1, gen0);
        assert!(!take_repin_request());
        repin_on_application_activation(200, 100);
        let gen2 = crate::apps::frontmost_pid_cache_generation();
        assert_ne!(gen2, gen1);
        assert!(take_repin_request());
    }

    // The keyed lifecycle, sentinel seed, and shared frame-tick predicate are
    // covered once in `cursor_overlay::render_map`. These tests cover only the
    // macOS adapter: window ordering, external visibility, and the macOS
    // frame-tick terms layered on the shared predicate.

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
            kind: Default::default(),
        }
    }

    fn empty_map() -> RenderMap {
        RenderMap::new(CursorConfig::default(), MacScreen::default())
    }

    fn main_display(width: f64, height: f64, scale: f64) -> SurfaceGeometry {
        SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, width, height), scale)
    }

    fn bounds(map: &RenderMap, main: SurfaceGeometry) -> Option<ScreenFrame> {
        cursor_paint_bounds(map.cursors.values(), main)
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
    fn background_target_transiently_above_frontmost_pins_overlay_below_frontmost() {
        let target_pid = 100;
        let front_pid = 200;

        // Background target sitting below the frontmost window stays pinned
        // directly above the target without a fallback raise.
        let below = vec![window(10, target_pid, 10), window(11, front_pid, 20)];
        assert_eq!(
            plan_pin_order(10, Some(front_pid), &below),
            Some(PinOrder::Above {
                target_wid: 10,
                raise_front: false,
            })
        );

        // Background target transiently raised above frontmost (e.g. an OS
        // alert sheet lift) must not lift the layer-0 overlay above frontmost.
        let raised = vec![window(10, target_pid, 30), window(11, front_pid, 20)];
        assert_eq!(
            plan_pin_order(10, Some(front_pid), &raised),
            Some(PinOrder::Below { anchor_wid: 11 })
        );

        // Non-overlapping side-by-side windows still respect the layer-0
        // stacking order against frontmost's top window.
        let mut side_by_side = raised.clone();
        side_by_side[1].bounds.x = 900.0;
        assert_eq!(
            plan_pin_order(10, Some(front_pid), &side_by_side),
            Some(PinOrder::Below { anchor_wid: 11 })
        );

        // Compare against frontmost's top real layer-0 window, ignoring 1x1
        // helper windows.
        let mut tiny_helper = window(12, front_pid, 50);
        tiny_helper.bounds.width = 1.0;
        tiny_helper.bounds.height = 1.0;
        let with_helper = vec![
            window(10, target_pid, 30),
            window(11, front_pid, 20),
            tiny_helper,
        ];
        assert_eq!(
            plan_pin_order(10, Some(front_pid), &with_helper),
            Some(PinOrder::Below { anchor_wid: 11 })
        );

        // Target between two real frontmost windows stays pinned above itself
        // because it is still below frontmost's top window; once above both, it
        // pins below the topmost frontmost window.
        let between = vec![
            window(11, front_pid, 10),
            window(10, target_pid, 20),
            window(12, front_pid, 30),
        ];
        assert_eq!(
            plan_pin_order(10, Some(front_pid), &between),
            Some(PinOrder::Above {
                target_wid: 10,
                raise_front: false,
            })
        );
        let above_both = vec![
            window(11, front_pid, 10),
            window(12, front_pid, 30),
            window(10, target_pid, 40),
        ];
        assert_eq!(
            plan_pin_order(10, Some(front_pid), &above_both),
            Some(PinOrder::Below { anchor_wid: 12 })
        );

        // When the target itself belongs to the frontmost app, normal ordering
        // (and fallback raise when unoccluded) still applies.
        assert_eq!(
            plan_pin_order(10, Some(target_pid), &raised),
            Some(PinOrder::Above {
                target_wid: 10,
                raise_front: true,
            })
        );

        // Missing, zero, off-screen, or non-layer-0 targets return None so we
        // never order relative to an invalid window number.
        assert_eq!(plan_pin_order(0, Some(front_pid), &raised), None);
        assert_eq!(plan_pin_order(999, Some(front_pid), &raised), None);
        let mut off_screen = window(10, target_pid, 30);
        off_screen.is_on_screen = false;
        assert_eq!(
            plan_pin_order(
                10,
                Some(front_pid),
                &[off_screen, window(11, front_pid, 20)]
            ),
            None
        );
        let mut non_normal = window(10, target_pid, 30);
        non_normal.layer = 101;
        assert_eq!(
            plan_pin_order(
                10,
                Some(front_pid),
                &[non_normal, window(11, front_pid, 20)]
            ),
            None
        );

        // No frontmost pid or no frontmost layer-0 window falls back to pinning
        // above the target without `orderFrontRegardless`.
        assert_eq!(
            plan_pin_order(10, None, &raised),
            Some(PinOrder::Above {
                target_wid: 10,
                raise_front: false,
            })
        );
        assert_eq!(
            plan_pin_order(10, Some(front_pid), &[window(10, target_pid, 30)]),
            Some(PinOrder::Above {
                target_wid: 10,
                raise_front: false,
            })
        );
    }

    #[test]
    fn only_enabled_on_screen_cursor_is_externally_visible() {
        let mut map = empty_map();
        assert!(!map.cursors["default"].core.is_shown());

        placed(&mut map, "sessA");
        assert!(map.cursors["sessA"].core.is_shown());
        map.cursors.get_mut("sessA").unwrap().core.placed = false;
        assert!(!cursor_may_paint(&map.cursors["sessA"]));
        assert!(!map.cursors["sessA"].core.is_shown());
        map.cursors.get_mut("sessA").unwrap().core.placed = true;

        map.cursors.get_mut("sessA").unwrap().core.cfg.enabled = false;
        assert!(!map.cursors["sessA"].core.is_shown());
        map.cursors.get_mut("sessA").unwrap().core.cfg.enabled = true;
        assert!(map.cursors["sessA"].core.is_shown());

        // Pinned to a window on another Space, the cursor paints nothing.
        let core = &mut map.cursors.get_mut("sessA").unwrap().core;
        core.pinned_target_off_workspace = true;
        assert!(!map.cursors["sessA"].core.is_shown());
    }

    #[test]
    fn a_cursor_left_of_the_main_screen_paints_nothing_there() {
        let mut map = empty_map();
        let state = placed(&mut map, "sessA");
        state.core.session_label = Some("A".to_owned());
        let painted = |map: &RenderMap| {
            let mut pm = tiny_skia::Pixmap::new(100, 100).unwrap();
            let frame = main_display(100.0, 100.0, 1.0).frame;
            paint_surface(&mut pm, map.cursors.values(), (0.0, 0.0), 1.0, frame);
            pm.pixels().iter().any(|pixel| pixel.alpha() > 0)
        };
        assert!(painted(&map));
        assert!(cursor_may_paint(&map.cursors["sessA"]));

        // Placed on a display left of the main screen: the label would clamp
        // its badge into the main-screen pixmap if this cursor were painted.
        map.cursors.get_mut("sessA").unwrap().core.pos = (-200.0, 30.0);
        assert!(!painted(&map));
        assert!(cursor_may_paint(&map.cursors["sessA"]));
        assert!(map.cursors["sessA"].core.is_shown());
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

        // A compact custom theme's tile stays tight around its artwork instead
        // of covering the whole display when its cursor is elsewhere.
        map.cursors.shift_remove("sessB");
        let mut theme = (*cursor_overlay::embedded_default_theme()).clone();
        theme.id = "com.example.custom".into();
        map.cursors.get_mut("sessA").unwrap().core.theme = Some(std::sync::Arc::new(theme));
        map.cursors.get_mut("sessA").unwrap().core.pos = (-2000.0, 30.0);
        assert!(paint_tile_for(&map, main).is_none());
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

        assert!(map.apply_msg(OverlayMsg::Remove(a.clone())).is_dirty());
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
        assert!(map.apply_msg(OverlayMsg::Remove(a.clone())).is_dirty());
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
        for d in 1..CURSOR_PAINT_MARGIN as i32 {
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

        // A custom theme uses its own tight artwork bounds, including when
        // anchored off-display with geometry reaching across the seam.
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

    fn assert_tile_matches_full_screen(map: &RenderMap, main: SurfaceGeometry) {
        let (frame, scale) = (main.frame, main.scale);
        let size = |points: f64| (points * scale) as u32;
        let mut full = tiny_skia::Pixmap::new(size(frame.width), size(frame.height)).unwrap();
        let cursors = map.cursors.values();
        paint_surface(&mut full, cursors, (0.0, 0.0), scale as f32, frame);
        let tile = paint_tile_for(map, main);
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
                        let mut map = empty_map();
                        let main = main_display(400.0, 300.0, scale);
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
                                assert_tile_matches_full_screen(&map, main);
                            }
                        }
                    }
                }
            }
        }
        assert!(badge_frames > 0, "no frame showed the session badge");
        assert!(effect_frames > 0, "no frame played a motion effect");
    }

    fn make_custom_theme(
        id: &str,
        frames: Vec<cursor_overlay::CompiledFrame>,
    ) -> Arc<cursor_overlay::CompiledTheme> {
        let mut theme = (*cursor_overlay::embedded_default_theme()).clone();
        theme.id = id.to_owned();
        theme.actions.insert(
            "idle".into(),
            cursor_overlay::CompiledAnimation {
                still_frame: 0,
                frames,
            },
        );
        Arc::new(theme)
    }

    fn rect_frame(
        center: [f32; 2],
        size: [f32; 2],
        color: [u8; 4],
        stroke: Option<cursor_overlay::CompiledStroke>,
    ) -> cursor_overlay::CompiledFrame {
        cursor_overlay::CompiledFrame {
            commands: vec![cursor_overlay::CompiledDrawCommand {
                geometries: vec![cursor_overlay::CompiledGeometry::Rectangle {
                    center,
                    size,
                    roundness: 0.0,
                }],
                transform: cursor_overlay::CompiledTransform::default(),
                opacity: 1.0,
                fill: Some(color),
                stroke,
            }],
        }
    }

    #[test]
    fn custom_theme_tile_fits_its_artwork_instead_of_the_whole_screen() {
        let mut map = empty_map();
        let main = main_display(1440.0, 900.0, 2.0);
        placed(&mut map, "sessA").core.pos = (400.0, 300.0);
        let default_bounds = bounds(&map, main).expect("default tile");
        assert_ne!(default_bounds, main.frame);

        // A renamed copy of `cua.default` gets the exact same tight tile.
        let mut renamed = (*cursor_overlay::embedded_default_theme()).clone();
        renamed.id = "com.example.custom".into();
        map.cursors.get_mut("sessA").unwrap().core.theme = Some(Arc::new(renamed));
        assert_eq!(bounds(&map, main), Some(default_bounds));

        // Oversized custom artwork (including thick mitered stroke) expands the
        // tile to contain every painted pixel without inflating to full screen.
        let oversized = make_custom_theme(
            "com.example.oversized",
            vec![rect_frame(
                [500.0, 64.0],
                [60.0, 40.0],
                [255, 80, 40, 255],
                Some(cursor_overlay::CompiledStroke {
                    color: [255, 255, 255, 255],
                    width: 12.0,
                    line_cap: 3,
                    line_join: 1,
                }),
            )],
        );
        let main = main_display(600.0, 400.0, 1.0);
        let core = &mut map.cursors.get_mut("sessA").unwrap().core;
        core.pos = (180.0, 200.0);
        core.theme = Some(oversized);
        let expanded = bounds(&map, main).expect("oversized tile");
        assert!(
            expanded.x + expanded.width > 180.0 + CURSOR_PAINT_MARGIN,
            "expanded right edge {expanded:?} must exceed default margin"
        );
        assert!(
            expanded.x + expanded.width < 600.0
                && expanded.y > 0.0
                && expanded.y + expanded.height < 400.0,
            "expanded tile {expanded:?} must stay smaller than the full display"
        );
        assert_tile_matches_full_screen(&map, main);

        // Anchored off-display to the left, the oversized artwork still counts
        // when it reaches across the seam into the main display, and returns
        // None when moved completely past it.
        map.cursors.get_mut("sessA").unwrap().core.pos = (-100.0, 200.0);
        assert!(cursor_paints_on_a_display(
            &map.cursors["sessA"],
            [main].into_iter()
        ));
        map.cursors.get_mut("sessA").unwrap().core.pos = (-1000.0, 200.0);
        assert!(paint_tile_for(&map, main).is_none());
    }

    #[test]
    fn resting_cursor_floats_until_idle_hide_and_never_hide_parks() {
        let mut map = empty_map();
        let cursor = placed(&mut map, "sessA");
        cursor.core.motion.idle_hide_ms = 20_000.0;
        // With `cursor.float` off the cursor rests still; the default floats.
        cursor.core.options_override = Some(cursor_overlay::CursorOptions::NONE);
        assert!(!cursor.core.has_resting_motion());
        assert!(!cursor.needs_frame_tick());
        cursor.core.options_override = Some(cursor_overlay::CursorOptions::default());
        assert!(cursor.core.has_resting_motion());
        assert!(map.needs_frame_tick());
        assert!(map_needs_continuous_tick(&map));

        let cursor = map.cursors.get_mut("sessA").unwrap();
        cursor.core.motion.idle_hide_ms = 0.0;
        assert!(!map.needs_frame_tick(), "a never-hiding cursor rests still");
        assert!(!map_needs_continuous_tick(&map));
    }

    #[test]
    fn reduced_motion_and_still_custom_theme_park_until_idle_fade() {
        let mut map = empty_map();
        let cursor = placed(&mut map, "sessA");
        cursor.core.visual.reduced_motion = cursor_overlay::ReducedMotion::On;
        cursor.core.motion.idle_hide_ms = 15_000.0;
        // Reduced-motion countdown parks on `idle_fade_wait()` instead of ticking at 60 fps.
        assert!(!cursor.core.needs_frame_tick());
        assert!(!cursor.needs_frame_tick());
        assert!(!map_needs_continuous_tick(&map));
        assert_eq!(map.idle_fade_wait(), Some(Duration::from_secs(15)));

        // Single-frame custom theme (even with ReducedMotion::Auto and default float)
        // also parks during the 15 s countdown.
        let mut renamed = (*cursor_overlay::embedded_default_theme()).clone();
        renamed.id = "com.example.still".into();
        let cursor = map.cursors.get_mut("sessA").unwrap();
        cursor.core.visual.reduced_motion = cursor_overlay::ReducedMotion::Auto;
        cursor.core.options_override = Some(cursor_overlay::CursorOptions::default());
        cursor.core.theme = Some(Arc::new(renamed));
        assert!(!cursor.needs_frame_tick());
        assert!(!map_needs_continuous_tick(&map));
        assert_eq!(map_next_theme_frame_wait(&map), None);
        assert_eq!(
            parked_wait_timeout(false, map.idle_fade_wait(), None, true),
            DISPLAY_CHECK_INTERVAL
        );
        assert_eq!(
            parked_wait_timeout(false, map.idle_fade_wait(), None, false),
            Duration::from_secs(15)
        );
        assert_eq!(
            parked_wait_timeout(true, map.idle_fade_wait(), None, true),
            HOVER_POLL_INTERVAL
        );

        // Parked advancement walks `idle_secs` without triggering the fade early.
        advance_parked(&mut map, 10.0);
        assert_eq!(map.cursors["sessA"].core.idle_secs, 10.0);
        assert_eq!(map.cursors["sessA"].core.idle_alpha, 1.0);
        assert!(!map_needs_continuous_tick(&map));
        assert_eq!(map.idle_fade_wait(), Some(Duration::from_secs(5)));

        // Advancing past `fade_start` clamps to `fade_start` so the 180 ms fade
        // plays smoothly instead of popping out.
        advance_parked(&mut map, 10.0);
        assert_eq!(map.cursors["sessA"].core.idle_secs, 15.0);
        assert_eq!(map.cursors["sessA"].core.idle_alpha, 1.0);
        assert!(map.cursors["sessA"].core.idle_fade_in_progress());
        assert!(map.needs_frame_tick());
        assert!(map_needs_continuous_tick(&map));
        assert_eq!(map.idle_fade_wait(), None);

        // Ticking the fade runs to 0.0 and parks again.
        for _ in 0..20 {
            map.tick_all(1.0 / 60.0);
        }
        assert_eq!(map.cursors["sessA"].core.idle_alpha, 0.0);
        assert!(!map.needs_frame_tick(), "a fully hidden cursor must park");
        assert!(!map_needs_continuous_tick(&map));

        // A retired focus-rect command is not dirty and keeps no frames alive.
        let cursor = map.cursors.get_mut("sessA").unwrap();
        cursor.core.motion.idle_hide_ms = 0.0;
        cursor.core.options_override = Some(cursor_overlay::CursorOptions::NONE);
        let retired = OverlayCommand::ShowFocusRect(Some([0.0, 0.0, 10.0, 10.0]));
        assert!(!map.apply_command("sessA".into(), retired).is_dirty());
        assert!(!map.apply_msg(OverlayMsg::Wake).is_dirty());
        assert!(!map.needs_frame_tick());
    }

    #[test]
    fn stationary_custom_theme_has_zero_redundant_redraws_and_rasterizations() {
        let primary = SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, 1440.0, 900.0), 2.0);
        let secondary = SurfaceGeometry::new(ScreenFrame::new(1440.0, 0.0, 1440.0, 900.0), 2.0);
        let mut primary_cache: SurfaceRenderCache<u64> = SurfaceRenderCache::default();
        let mut secondary_cache: SurfaceRenderCache<u64> = SurfaceRenderCache::default();
        let next_id = AtomicU64::new(0);
        let step = |cache: &mut SurfaceRenderCache<u64>,
                    map: &RenderMap,
                    geometry: SurfaceGeometry,
                    allow_loop_cache: bool| {
            let plan = cache.plan(map.cursors.values(), geometry, allow_loop_cache);
            let rasterized = matches!(plan, SurfacePlan::Rasterize { .. });
            let update = cache.finalize(plan, allow_loop_cache, |_pm| {
                Some(next_id.fetch_add(1, Ordering::Relaxed) + 1)
            });
            (rasterized, update)
        };

        let mut map = empty_map();
        let mut renamed = (*cursor_overlay::embedded_default_theme()).clone();
        renamed.id = "com.example.still".into();
        let theme = Arc::new(renamed);
        let cursor = placed(&mut map, "sessA");
        cursor.core.pos = (300.0, 200.0);
        cursor.core.motion.idle_hide_ms = 15_000.0;
        cursor.core.theme = Some(Arc::clone(&theme));

        // First paint rasterizes once on primary; secondary stays unchanged (never cleared).
        let (rast, upd) = step(&mut primary_cache, &map, primary, false);
        assert!(rast);
        assert!(matches!(upd, SurfaceUpdate::Present { image: 1, .. }));
        assert_eq!(
            step(&mut secondary_cache, &map, secondary, false),
            (false, SurfaceUpdate::Unchanged)
        );

        // Repeated checks across the idle countdown, Wake, and same-theme re-assign
        // produce zero rasterizations and zero layer updates.
        for _ in 0..20 {
            advance_parked(&mut map, 0.5);
            assert!(!map.apply_msg(OverlayMsg::Wake).is_dirty());
            assert_eq!(
                step(&mut primary_cache, &map, primary, false),
                (false, SurfaceUpdate::Unchanged)
            );
            assert_eq!(
                step(&mut secondary_cache, &map, secondary, false),
                (false, SurfaceUpdate::Unchanged)
            );
        }
        assert_eq!(next_id.load(Ordering::Relaxed), 1);

        // A 30-frame custom theme whose frames are all identical also stays at 0 redraws
        // after its initial frame.
        let identical = rect_frame([64.0, 64.0], [20.0, 20.0], [10, 200, 100, 255], None);
        map.cursors.get_mut("sessA").unwrap().core.theme =
            Some(make_custom_theme("com.example.dup", vec![identical; 30]));
        assert!(!map_needs_continuous_tick(&map));
        assert_eq!(map_next_theme_frame_wait(&map), None);
        let (rast, upd) = step(&mut primary_cache, &map, primary, false);
        assert!(rast);
        assert!(matches!(upd, SurfaceUpdate::Present { image: 2, .. }));
        for _ in 0..30 {
            map.cursors.get_mut("sessA").unwrap().core.visual.tick(0.05);
            assert_eq!(
                step(&mut primary_cache, &map, primary, false),
                (false, SurfaceUpdate::Unchanged)
            );
        }
        assert_eq!(next_id.load(Ordering::Relaxed), 2);

        // Hiding emits Clear exactly once, then Unchanged.
        map.cursors.get_mut("sessA").unwrap().core.idle_alpha = 0.0;
        assert_eq!(
            step(&mut primary_cache, &map, primary, false),
            (false, SurfaceUpdate::Clear)
        );
        assert!(!primary_cache.has_pixels());
        assert_eq!(
            step(&mut primary_cache, &map, primary, false),
            (false, SurfaceUpdate::Unchanged)
        );

        // A freshly created cache (display rebuild) paints again.
        map.cursors.get_mut("sessA").unwrap().core.idle_alpha = 1.0;
        let mut rebuilt: SurfaceRenderCache<u64> = SurfaceRenderCache::default();
        let (rast, upd) = step(&mut rebuilt, &map, primary, false);
        assert!(rast);
        assert!(matches!(upd, SurfaceUpdate::Present { image: 3, .. }));
    }

    #[test]
    fn animated_and_low_frequency_custom_themes_pace_and_reuse_cached_frames() {
        let primary = SurfaceGeometry::new(ScreenFrame::new(0.0, 0.0, 800.0, 600.0), 1.0);
        let mut cache: SurfaceRenderCache<u64> = SurfaceRenderCache::default();
        let next_id = AtomicU64::new(0);
        let step = |cache: &mut SurfaceRenderCache<u64>, map: &RenderMap| {
            let allow_loop_cache =
                !map_needs_continuous_tick(map) && map_next_theme_frame_wait(map).is_some();
            let plan = cache.plan(map.cursors.values(), primary, allow_loop_cache);
            let rasterized = matches!(plan, SurfacePlan::Rasterize { .. });
            let update = cache.finalize(plan, allow_loop_cache, |_pm| {
                Some(next_id.fetch_add(1, Ordering::Relaxed) + 1)
            });
            (rasterized, update)
        };

        let frame_a = rect_frame([64.0, 64.0], [20.0, 20.0], [255, 0, 0, 255], None);
        let frame_b = rect_frame([64.0, 64.0], [20.0, 20.0], [0, 0, 255, 255], None);
        let mut slow_frames = vec![frame_a.clone(); 15];
        slow_frames.extend(vec![frame_b.clone(); 15]);

        let mut map = empty_map();
        let cursor = placed(&mut map, "sessA");
        cursor.core.pos = (300.0, 200.0);
        cursor.core.motion.idle_hide_ms = 15_000.0;
        cursor.core.visual.elapsed_secs = 0.0;
        cursor.core.theme = Some(make_custom_theme("com.example.slow", slow_frames));

        assert!(!map_needs_continuous_tick(&map));
        let wait = map_next_theme_frame_wait(&map).unwrap();
        assert!((wait.as_secs_f64() - 0.5).abs() < 1e-6);

        // Frame A renders once at t = 0 and holds through t = 0.49 without re-rasterizing.
        let (rast, upd) = step(&mut cache, &map);
        assert!(rast);
        assert!(matches!(upd, SurfaceUpdate::Present { image: 1, .. }));
        for dt in [0.1, 0.15, 0.24] {
            advance_parked(&mut map, dt);
            assert_eq!(step(&mut cache, &map), (false, SurfaceUpdate::Unchanged));
        }

        // At t = 0.50 (frame 15 = B), rasterizes once and presents image 2.
        advance_parked(&mut map, 0.02);
        let (rast, upd) = step(&mut cache, &map);
        assert!(rast);
        assert!(matches!(upd, SurfaceUpdate::Present { image: 2, .. }));
        advance_parked(&mut map, 0.25);
        assert_eq!(step(&mut cache, &map), (false, SurfaceUpdate::Unchanged));

        // Wrapping back to frame A (t >= 1.0) reuses cached image 1 with zero rasterization.
        advance_parked(&mut map, 0.25);
        let (rast, upd) = step(&mut cache, &map);
        assert!(!rast, "second loop must reuse cached image");
        assert!(matches!(upd, SurfaceUpdate::Present { image: 1, .. }));
        assert_eq!(next_id.load(Ordering::Relaxed), 2);
        assert_eq!(cache.loop_cache.len(), 2);

        // Starting a MoveTo enters continuous mode, drops the loop cache, and renders.
        map.apply_command(
            "sessA".into(),
            OverlayCommand::MoveTo {
                x: 500.0,
                y: 300.0,
                end_heading_radians: std::f64::consts::FRAC_PI_4,
                target: None,
            },
        );
        assert!(map_needs_continuous_tick(&map));
        let (rast, upd) = step(&mut cache, &map);
        assert!(rast);
        assert!(matches!(upd, SurfaceUpdate::Present { image: 3, .. }));
        assert!(cache.loop_cache.is_empty());

        // A never-hiding multi-frame custom theme freezes its visual clock while parked.
        let cursor = map.cursors.get_mut("sessA").unwrap();
        cursor.core.cancel_motion();
        cursor.core.motion.idle_hide_ms = 0.0;
        let frozen_t = cursor.core.visual.elapsed_secs;
        advance_parked(&mut map, 1.0);
        assert_eq!(map.cursors["sessA"].core.visual.elapsed_secs, frozen_t);

        // `parked_wait_timeout` clamps to the earliest deadline and never returns 0.
        assert_eq!(
            parked_wait_timeout(
                false,
                Some(Duration::from_secs(10)),
                Some(Duration::from_millis(33)),
                true,
            ),
            Duration::from_millis(33)
        );
        assert_eq!(
            parked_wait_timeout(
                true,
                Some(Duration::from_millis(120)),
                Some(Duration::from_millis(500)),
                true,
            ),
            HOVER_POLL_INTERVAL
        );
        assert_eq!(
            parked_wait_timeout(false, Some(Duration::ZERO), None, true),
            MIN_PARKED_WAIT
        );
        assert_eq!(
            parked_wait_timeout(false, None, None, false),
            IDLE_PARKED_WAIT
        );
    }

    #[test]
    fn pixmap_to_cgimage_transfers_buffer_and_supports_retain_clone() {
        extern "C" {
            fn CGImageGetWidth(image: *mut c_void) -> usize;
            fn CGImageGetHeight(image: *mut c_void) -> usize;
        }
        let mut pm = tiny_skia::Pixmap::new(16, 24).unwrap();
        pm.fill(tiny_skia::Color::from_rgba8(10, 20, 30, 255));
        let img = pixmap_to_cgimage(pm).expect("valid CGImage");
        let cloned = img.clone();
        unsafe {
            assert_eq!(CGImageGetWidth(img.as_ptr()), 16);
            assert_eq!(CGImageGetHeight(img.as_ptr()), 24);
            assert_eq!(CGImageGetWidth(cloned.as_ptr()), 16);
        }
        drop(img);
        unsafe {
            assert_eq!(CGImageGetHeight(cloned.as_ptr()), 24);
        }
        drop(cloned);
    }

    #[test]
    fn layer_commit_coalescer_drops_stale_frames_and_delivers_final_frame() {
        let coalescer: LayerCommitCoalescer<u32> = LayerCommitCoalescer::new();
        assert!(!coalescer.is_in_flight());

        // Burst of 5 frames for display 1 and 2 frames for display 2 before the
        // first main-queue callback runs: only 1 callback is scheduled.
        assert!(coalescer.enqueue(0x100, 1));
        assert!(coalescer.is_in_flight());
        assert!(!coalescer.enqueue(0x100, 2));
        assert!(!coalescer.enqueue(0x200, 10));
        assert!(!coalescer.enqueue(0x100, 3));
        assert!(!coalescer.enqueue(0x200, 20));
        assert!(!coalescer.enqueue(0x100, 4));
        assert!(!coalescer.enqueue(0x100, 5));

        // While the first callback is applying (5, 20), newer frames (6, 7)
        // arrive on display 1; the coalescer schedules exactly one follow-up.
        let mut delivered: Vec<Vec<(usize, u32)>> = Vec::new();
        let mut rescheduled = 0usize;
        coalescer.drain_one(
            |mut batch| {
                batch.sort_by_key(|(ptr, _)| *ptr);
                delivered.push(batch);
                assert!(!coalescer.enqueue(0x100, 6));
                assert!(!coalescer.enqueue(0x100, 7));
            },
            || rescheduled += 1,
        );
        assert_eq!(rescheduled, 1);
        assert!(coalescer.is_in_flight());
        assert_eq!(delivered, vec![vec![(0x100, 5), (0x200, 20)]]);

        // Follow-up delivers only the final frame 7 and releases `in_flight`.
        coalescer.drain_one(|batch| delivered.push(batch), || rescheduled += 1);
        assert_eq!(rescheduled, 1);
        assert!(!coalescer.is_in_flight());
        assert_eq!(
            delivered,
            vec![vec![(0x100, 5), (0x200, 20)], vec![(0x100, 7)]]
        );

        // Cancelling a disposed layer drops its pending update safely and lets
        // the scheduled callback exit cleanly without touching the layer.
        assert!(coalescer.enqueue(0x300, 99));
        coalescer.cancel_layer(0x300);
        let mut apply_calls = 0usize;
        coalescer.drain_one(|_| apply_calls += 1, || rescheduled += 1);
        assert_eq!(apply_calls, 0);
        assert_eq!(rescheduled, 1);
        assert!(!coalescer.is_in_flight());

        // Subsequent frame after idle schedules again cleanly.
        assert!(coalescer.enqueue(0x400, 123));
        coalescer.drain_one(|batch| delivered.push(batch), || rescheduled += 1);
        assert_eq!(delivered.last(), Some(&vec![(0x400, 123)]));
        assert!(!coalescer.is_in_flight());
    }

    #[test]
    fn resolve_pin_with_stack_queries_window_stack_at_most_once() {
        // Zero target with no fallbacks skips without querying WindowServer.
        assert_eq!(
            resolve_pin_with_stack(
                0,
                &[],
                || panic!("must not query stack for zero target with no fallbacks"),
                || panic!("must not query frontmost pid"),
            ),
            ResolvedPinAction::Skip
        );

        // Live target uses one stack read and does not promote a fallback.
        let mut stack_calls = 0usize;
        let stack = vec![window(10, 42, 0), window(20, 99, 1)];
        let action = resolve_pin_with_stack(
            10,
            &[("sessB".to_owned(), Some(20))],
            || {
                stack_calls += 1;
                stack.clone()
            },
            || Some(99),
        );
        assert_eq!(stack_calls, 1);
        assert_eq!(
            action,
            ResolvedPinAction::Order {
                order: PinOrder::Above {
                    target_wid: 10,
                    raise_front: false,
                },
                promoted: None,
            }
        );

        // Missing target falls back to a live pinned candidate in the same single stack read.
        let mut fallback_stack_calls = 0usize;
        let fallback_action = resolve_pin_with_stack(
            999,
            &[
                ("sessA".to_owned(), Some(999)),
                ("sessB".to_owned(), Some(20)),
            ],
            || {
                fallback_stack_calls += 1;
                stack.clone()
            },
            || Some(99),
        );
        assert_eq!(fallback_stack_calls, 1);
        assert_eq!(
            fallback_action,
            ResolvedPinAction::Order {
                order: PinOrder::Above {
                    target_wid: 20,
                    raise_front: true,
                },
                promoted: Some("sessB".to_owned()),
            }
        );

        // Missing target with only a standalone fallback raises unpinned in one stack read.
        let mut standalone_calls = 0usize;
        let standalone = resolve_pin_with_stack(
            999,
            &[("sessC".to_owned(), None)],
            || {
                standalone_calls += 1;
                stack
            },
            || panic!("standalone fallback does not need frontmost pid"),
        );
        assert_eq!(standalone_calls, 1);
        assert_eq!(
            standalone,
            ResolvedPinAction::RaiseUnpinned {
                promoted: "sessC".to_owned(),
            }
        );
    }

    #[test]
    fn fallback_candidates_skip_single_cursor_and_current_owner() {
        // `RenderMap::new` starts with only the default cursor (len == 1).
        let mut map = empty_map();
        assert_eq!(map.cursors.len(), 1);
        assert!(collect_fallback_candidates_with(&map, None, |_| {
            panic!("default single-cursor map must not rasterize fallback candidates")
        })
        .is_empty());

        map.cursors.clear();
        assert!(collect_fallback_candidates_with(&map, None, |_| {
            panic!("empty map must not rasterize fallback candidates")
        })
        .is_empty());

        let owner_a = "sessA".to_owned();
        placed(&mut map, "sessA").core.pinned_wid = Some(10);
        assert_eq!(map.cursors.len(), 1);
        for owner in [Some(&owner_a), None] {
            assert!(collect_fallback_candidates_with(&map, owner, |_| {
                panic!("single-cursor map must not rasterize fallback candidates")
            })
            .is_empty());
        }

        placed(&mut map, "sessB").core.pinned_wid = Some(20);
        placed(&mut map, "sessC").core.pinned_wid = Some(30);
        let mut checked = Vec::new();
        let candidates = collect_fallback_candidates_with(&map, Some(&owner_a), |rs| {
            checked.push(rs.core.pinned_wid);
            rs.core.pinned_wid != Some(30)
        });
        assert_eq!(checked, vec![Some(30), Some(20)]);
        assert_eq!(candidates, vec![("sessB".to_owned(), Some(20))]);
    }

    #[test]
    fn pin_coalescer_keeps_single_in_flight_and_preserves_show_request_and_final_target() {
        let make_payload =
            |target_wid, request, order_epoch, fallbacks: Vec<&str>| PinDispatchPayload {
                win_ptrs: vec![0x1000],
                overlay_window_ids: vec![500],
                surface_generation: 1,
                order_epoch,
                target_wid,
                request,
                fallback_candidates: fallbacks
                    .into_iter()
                    .map(|k| (k.to_owned(), Some(99)))
                    .collect(),
                promoted_owner: request.map(|_| Arc::new(Mutex::new(None))),
            };

        let coalescer: PinCoalescer<PinDispatchPayload> = PinCoalescer::new();
        assert!(!coalescer.is_in_flight());

        // A show request followed by repins targeting newer windows keeps one
        // worker slot, adopts the final target, and preserves `request` +
        // fallback metadata.
        assert!(coalescer.enqueue(
            make_payload(10, Some(7), 1, vec!["sessB"]),
            merge_pin_payload
        ));
        assert!(coalescer.is_in_flight());
        assert!(!coalescer.enqueue(make_payload(20, None, 1, vec![]), merge_pin_payload));
        assert!(!coalescer.enqueue(make_payload(30, None, 1, vec![]), merge_pin_payload));

        let taken = coalescer.take_pending_or_finish().expect("pending payload");
        assert_eq!(taken.target_wid, 30);
        assert_eq!(taken.request, Some(7));
        assert_eq!(taken.fallback_candidates.len(), 1);
        assert!(taken.promoted_owner.is_some());
        assert!(coalescer.is_in_flight());

        // Arrival while in flight schedules one follow-up on completion.
        assert!(!coalescer.enqueue(make_payload(40, None, 1, vec![]), merge_pin_payload));
        assert!(coalescer.complete_or_reschedule());
        let next = coalescer
            .take_pending_or_finish()
            .expect("follow-up payload");
        assert_eq!(next.target_wid, 40);
        assert_eq!(next.request, None);
        assert!(!coalescer.complete_or_reschedule());
        assert!(!coalescer.is_in_flight());

        // A newer order epoch (e.g. hide + re-show) drops the stale request.
        assert!(coalescer.enqueue(
            make_payload(10, Some(8), 2, vec!["sessB"]),
            merge_pin_payload
        ));
        assert!(!coalescer.enqueue(make_payload(50, None, 3, vec![]), merge_pin_payload));
        let epoch_crossed = coalescer.take_pending_or_finish().expect("epoch payload");
        assert_eq!(epoch_crossed.target_wid, 50);
        assert_eq!(epoch_crossed.request, None);
        assert!(epoch_crossed.fallback_candidates.is_empty());

        // Cancelling clears pending without dropping in_flight until drained.
        assert!(!coalescer.enqueue(make_payload(60, Some(9), 3, vec![]), merge_pin_payload));
        let cancelled = coalescer.cancel_pending().expect("cancelled payload");
        assert_eq!(cancelled.request, Some(9));
        assert!(coalescer.is_in_flight());
        assert!(coalescer.take_pending_or_finish().is_none());
        assert!(!coalescer.is_in_flight());
    }

    #[test]
    fn resolve_pin_with_overlay_stack_skips_when_already_immediately_above_target() {
        let overlay_ids = [500u32];
        // Frontmost target at z=10, overlay immediately above at z=11: skip
        // both `orderWindow:relativeTo:` and `orderFrontRegardless` when
        // already ordered in.
        let ordered_above = vec![window(10, 42, 10), window(500, 1, 11)];
        let action = resolve_pin_with_overlay_stack(
            10,
            &[],
            &overlay_ids,
            true,
            || ordered_above.clone(),
            || Some(42),
        );
        assert_eq!(
            action,
            ResolvedPinAction::AlreadyOrdered {
                order: PinOrder::Above {
                    target_wid: 10,
                    raise_front: true,
                },
                promoted: None,
            }
        );

        // Initial show (`already_ordered_in == false`) still orders in.
        let initial = resolve_pin_with_overlay_stack(
            10,
            &[],
            &overlay_ids,
            false,
            || ordered_above,
            || Some(42),
        );
        assert_eq!(
            initial,
            ResolvedPinAction::Order {
                order: PinOrder::Above {
                    target_wid: 10,
                    raise_front: true,
                },
                promoted: None,
            }
        );

        // Intervening non-overlay window between target and overlay must reorder.
        let intervening = vec![window(10, 42, 10), window(20, 99, 11), window(500, 1, 12)];
        assert!(matches!(
            resolve_pin_with_overlay_stack(
                10,
                &[],
                &overlay_ids,
                true,
                || intervening,
                || Some(99)
            ),
            ResolvedPinAction::Order {
                order: PinOrder::Above {
                    target_wid: 10,
                    raise_front: false,
                },
                promoted: None,
            }
        ));

        // Overlay behind target must reorder.
        let behind = vec![window(500, 1, 9), window(10, 42, 10)];
        assert!(matches!(
            resolve_pin_with_overlay_stack(10, &[], &overlay_ids, true, || behind, || Some(42)),
            ResolvedPinAction::Order { .. }
        ));

        // Multi-display: two overlays adjacent above target both skip; a
        // missing second overlay forces reorder.
        let dual_ok = vec![window(10, 42, 10), window(500, 1, 11), window(501, 1, 12)];
        assert_eq!(
            resolve_pin_with_overlay_stack(10, &[], &[500, 501], true, || dual_ok, || Some(42)),
            ResolvedPinAction::AlreadyOrdered {
                order: PinOrder::Above {
                    target_wid: 10,
                    raise_front: true,
                },
                promoted: None,
            }
        );
        let dual_missing = vec![window(10, 42, 10), window(500, 1, 11)];
        assert!(matches!(
            resolve_pin_with_overlay_stack(
                10,
                &[],
                &[500, 501],
                true,
                || dual_missing,
                || Some(42),
            ),
            ResolvedPinAction::Order { .. }
        ));

        // `PinOrder::Below` skips when immediately below anchor and reorders otherwise.
        let below_ok = vec![window(500, 1, 19), window(11, 99, 20), window(10, 42, 30)];
        assert_eq!(
            resolve_pin_with_overlay_stack(10, &[], &overlay_ids, true, || below_ok, || Some(99)),
            ResolvedPinAction::AlreadyOrdered {
                order: PinOrder::Below { anchor_wid: 11 },
                promoted: None,
            }
        );
        let below_gap = vec![
            window(500, 1, 18),
            window(12, 77, 19),
            window(11, 99, 20),
            window(10, 42, 30),
        ];
        assert!(matches!(
            resolve_pin_with_overlay_stack(10, &[], &overlay_ids, true, || below_gap, || Some(99)),
            ResolvedPinAction::Order {
                order: PinOrder::Below { anchor_wid: 11 },
                promoted: None,
            }
        ));
    }

    #[test]
    fn event_driven_repin_predicate_ignores_continuous_float_when_ordered_in() {
        let base = PinCheck {
            had_msg: false,
            refit: false,
            repin_raised: false,
            ordered_in: true,
            pinned_wid: Some(10),
            previous_pinned: Some(10),
            continuous_tick_needed: false,
            confirmation: PinConfirmation::Unconfirmed,
        };
        // Resting float while ordered in with unchanged target stays false.
        assert!(!should_check_pin(PinCheck {
            continuous_tick_needed: true,
            ..base
        }));
        // Any unconfirmed message, refit, repin signal, or target change flips true.
        assert!(should_check_pin(PinCheck {
            had_msg: true,
            ..base
        }));
        assert!(should_check_pin(PinCheck {
            refit: true,
            ..base
        }));
        assert!(should_check_pin(PinCheck {
            repin_raised: true,
            ..base
        }));
        assert!(should_check_pin(PinCheck {
            pinned_wid: Some(11),
            ..base
        }));
        // Not yet ordered in during continuous ticks still checks.
        assert!(should_check_pin(PinCheck {
            ordered_in: false,
            continuous_tick_needed: true,
            ..base
        }));
    }

    #[test]
    fn display_layout_check_skips_when_reconfig_generation_is_unchanged() {
        // Callback active, surfaces present, generation unchanged -> never poll.
        assert!(!should_check_display_layout(
            3,
            3,
            false,
            false,
            true,
            Duration::from_secs(60),
        ));
        // Generation bump or explicit refit checks immediately.
        assert!(should_check_display_layout(
            4,
            3,
            false,
            false,
            true,
            Duration::ZERO
        ));
        assert!(should_check_display_layout(
            3,
            3,
            true,
            false,
            true,
            Duration::ZERO
        ));
        // Callback unavailable or empty surfaces falls back to DISPLAY_CHECK_INTERVAL.
        assert!(!should_check_display_layout(
            3,
            3,
            false,
            false,
            false,
            Duration::from_millis(100),
        ));
        assert!(should_check_display_layout(
            3,
            3,
            false,
            false,
            false,
            DISPLAY_CHECK_INTERVAL,
        ));
        assert!(!should_check_display_layout(
            3,
            3,
            false,
            true,
            true,
            Duration::from_millis(100),
        ));
        assert!(should_check_display_layout(
            3,
            3,
            false,
            true,
            true,
            DISPLAY_CHECK_INTERVAL,
        ));
    }

    #[test]
    fn hover_poll_is_throttled_to_interval() {
        let t0 = Instant::now();
        assert!(!hover_poll_due(false, None, t0));
        assert!(hover_poll_due(true, None, t0));
        assert!(!hover_poll_due(
            true,
            Some(t0),
            t0 + Duration::from_millis(16)
        ));
        assert!(!hover_poll_due(
            true,
            Some(t0),
            t0 + Duration::from_millis(79)
        ));
        assert!(hover_poll_due(true, Some(t0), t0 + HOVER_POLL_INTERVAL));
    }

    #[test]
    fn pin_coalescer_cancel_pending_and_release_in_flight_is_atomic() {
        let coalescer: PinCoalescer<(u64, Option<u64>)> = PinCoalescer::new();
        assert!(coalescer.enqueue((10, Some(1)), |_, next| next));
        assert!(coalescer.is_in_flight());

        assert_eq!(
            coalescer.cancel_pending_and_release_in_flight(),
            Some((10, Some(1)))
        );
        assert!(!coalescer.is_in_flight());
        assert_eq!(coalescer.take_pending_or_finish(), None);
        assert!(!coalescer.is_in_flight());

        assert!(coalescer.enqueue((20, None), |_, next| next));
        assert_eq!(coalescer.take_pending_or_finish(), Some((20, None)));
        assert!(coalescer.is_in_flight());
        assert_eq!(coalescer.cancel_pending_and_release_in_flight(), None);
        assert!(!coalescer.is_in_flight());
        assert!(coalescer.enqueue((30, Some(2)), |_, next| next));
    }

    #[test]
    fn worker_panic_guard_settles_show_reschedules_pending_and_worker_survives() {
        // 1. Armed panic with no pending work settles SHOW_REQUESTED -> ORDERED_OUT
        //    and releases in_flight without rescheduling.
        let coalescer: PinCoalescer<u64> = PinCoalescer::new();
        let order = AtomicU64::new((7 << 2) | SHOW_REQUESTED);
        assert!(coalescer.enqueue(1, |_, next| next));
        assert_eq!(coalescer.take_pending_or_finish(), Some(1));
        let reschedules = std::cell::Cell::new(0usize);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = WorkerPanicGuard {
                armed: true,
                request: Some(7),
                coalescer: &coalescer,
                settle: |req, ordered| settle_show_in(&order, req, ordered),
                reschedule: || reschedules.set(reschedules.get() + 1),
            };
            panic!("boom without pending");
        }));
        assert!(panicked.is_err());
        assert_eq!(order.load(Ordering::Acquire), (7 << 2) | ORDERED_OUT);
        assert_eq!(reschedules.get(), 0);
        assert!(!coalescer.is_in_flight());

        // 2. Armed panic with a newer pending item settles the panicked request,
        //    keeps in_flight set, and reschedules exactly once.
        let order = AtomicU64::new((8 << 2) | SHOW_REQUESTED);
        assert!(coalescer.enqueue(2, |_, next| next));
        assert_eq!(coalescer.take_pending_or_finish(), Some(2));
        assert!(!coalescer.enqueue(3, |_, next| next));
        let reschedules = std::cell::Cell::new(0usize);
        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _guard = WorkerPanicGuard {
                armed: true,
                request: Some(8),
                coalescer: &coalescer,
                settle: |req, ordered| settle_show_in(&order, req, ordered),
                reschedule: || reschedules.set(reschedules.get() + 1),
            };
            panic!("boom with pending");
        }));
        assert!(panicked.is_err());
        assert_eq!(order.load(Ordering::Acquire), (8 << 2) | ORDERED_OUT);
        assert_eq!(reschedules.get(), 1);
        assert!(coalescer.is_in_flight());
        assert_eq!(coalescer.take_pending_or_finish(), Some(3));

        // 3. Disarmed guard does not settle, reschedule, or release in_flight.
        let order = AtomicU64::new((9 << 2) | SHOW_REQUESTED);
        let reschedules = std::cell::Cell::new(0usize);
        {
            let mut guard = WorkerPanicGuard {
                armed: true,
                request: Some(9),
                coalescer: &coalescer,
                settle: |req, ordered| settle_show_in(&order, req, ordered),
                reschedule: || reschedules.set(reschedules.get() + 1),
            };
            guard.armed = false;
        }
        assert_eq!(order.load(Ordering::Acquire), (9 << 2) | SHOW_REQUESTED);
        assert_eq!(reschedules.get(), 0);
        assert!(coalescer.is_in_flight());

        // 4. `run_pin_worker_thread` catches a panic, stays alive, and runs the
        //    rescheduled payload delivered on `sync_channel(1)`.
        let worker_coalescer = Arc::new(PinCoalescer::<(u64, Option<u64>)>::new());
        let worker_order = Arc::new(AtomicU64::new((11 << 2) | SHOW_REQUESTED));
        let completed = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::sync_channel::<()>(1);
        let mut tx_for_reschedule = Some(tx.clone());
        let wc = Arc::clone(&worker_coalescer);
        let wo = Arc::clone(&worker_order);
        let done = Arc::clone(&completed);

        assert!(worker_coalescer.enqueue((100, Some(11)), |_, next| next));
        tx.try_send(()).expect("initial wake");
        drop(tx);

        let handle = std::thread::spawn(move || {
            run_pin_worker_thread(rx, || {
                while let Some((wid, req)) = wc.take_pending_or_finish() {
                    let mut guard = WorkerPanicGuard {
                        armed: true,
                        request: req,
                        coalescer: &wc,
                        settle: |r, ordered| settle_show_in(&wo, r, ordered),
                        reschedule: || {
                            if let Some(ref sender) = tx_for_reschedule {
                                let _ = sender.try_send(());
                            }
                        },
                    };
                    if wid == 100 {
                        assert!(!wc.enqueue((200, Some(12)), |_, next| next));
                        panic!("simulated worker panic");
                    }
                    assert_eq!(wo.load(Ordering::Acquire), (11 << 2) | ORDERED_OUT);
                    wo.store((12 << 2) | SHOW_REQUESTED, Ordering::Release);
                    settle_show_in(&wo, req, true);
                    done.lock().unwrap().push(wid);
                    guard.armed = false;
                    drop(guard);
                    tx_for_reschedule.take();
                }
            });
        });
        handle.join().expect("worker thread must survive panic");
        assert_eq!(*completed.lock().unwrap(), vec![200]);
        assert_eq!(worker_order.load(Ordering::Acquire), (12 << 2) | ORDERED_IN);
        assert!(!worker_coalescer.is_in_flight());
    }

    #[test]
    fn pending_refit_bypasses_idle_park_after_wake_drain() {
        assert!(!has_pending_refit(false, 3, 3));
        assert!(has_pending_refit(true, 3, 3));
        assert!(has_pending_refit(false, 4, 3));

        let refit = cursor_overlay::Request::default();
        let (tx, rx) = std::sync::mpsc::sync_channel::<OverlayMsg>(4);
        let seen_generation = 5u64;
        assert!(!refit.take());
        refit.raise();
        tx.try_send(OverlayMsg::Wake).expect("queue wake");
        let _drained: Vec<_> = rx.try_iter().collect();
        assert!(rx.try_recv().is_err());

        assert!(has_pending_refit(
            refit.is_raised(),
            seen_generation,
            seen_generation
        ));
        assert!(refit.take());
        assert!(!has_pending_refit(
            refit.is_raised(),
            seen_generation,
            seen_generation
        ));
    }

    fn test_window_desc(
        wid: u32,
        layer: i32,
        is_on_screen: bool,
    ) -> crate::windows::WindowDescription {
        crate::windows::WindowDescription {
            window_id: wid,
            pid: 100,
            app_name: "Demo".into(),
            title: "Main".into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        }
    }

    #[test]
    fn is_window_off_current_space_fast_paths_and_fallbacks() {
        // Cached non-layer-0: false with zero single-space or live probes.
        assert!(!is_window_off_current_space_with(
            10,
            |_| Some(test_window_desc(10, 8, false)),
            || false,
            |_| panic!("non-layer-0 must not invoke live probe"),
        ));

        // Cached on-screen layer-0 on single-Space: false with zero live probes.
        assert!(!is_window_off_current_space_with(
            11,
            |_| Some(test_window_desc(11, 0, true)),
            || true,
            |_| panic!("single-Space on-screen layer-0 must not invoke live probe"),
        ));

        // Cached off-screen layer-0 even on single-Space: must invoke live probe.
        for (live, expected) in [(Some(false), true), (Some(true), false), (None, false)] {
            let mut called = 0;
            let got = is_window_off_current_space_with(
                12,
                |_| Some(test_window_desc(12, 0, false)),
                || true,
                |wid| {
                    called += 1;
                    assert_eq!(wid, 12);
                    live
                },
            );
            assert_eq!(called, 1);
            assert_eq!(got, expected);
        }

        // Cache miss or multi-Space: must invoke live probe.
        for (cached, single_space) in [(None, true), (Some(test_window_desc(13, 0, true)), false)] {
            for (live, expected) in [(Some(false), true), (Some(true), false), (None, false)] {
                let mut called = 0;
                let got = is_window_off_current_space_with(
                    13,
                    |_| cached.clone(),
                    || single_space,
                    |wid| {
                        called += 1;
                        assert_eq!(wid, 13);
                        live
                    },
                );
                assert_eq!(called, 1);
                assert_eq!(got, expected);
            }
        }
    }

    #[test]
    fn collect_and_resolve_pin_targets_deduplicates_and_drops_superseded() {
        let pin = |key: &str, wid: u64| {
            MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
                key: key.into(),
                cmd: OverlayCommand::PinAbove(wid),
            }))
        };
        let unpin = |key: &str| {
            MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
                key: key.into(),
                cmd: OverlayCommand::Unpin,
            }))
        };

        let batch = vec![
            pin("a", 10),
            pin("a", 20),
            pin("b", 20),
            pin("unpinned", 30),
            unpin("unpinned"),
            pin("removed", 40),
            MacOverlayMsg::Base(OverlayMsg::Remove("removed".into())),
            pin("removed", 41),
            pin("revived", 50),
            MacOverlayMsg::Base(OverlayMsg::Remove("revived".into())),
            MacOverlayMsg::Base(OverlayMsg::Revive("revived".into())),
            pin("revived", 51),
            pin(DEFAULT_CURSOR_KEY, 60),
            MacOverlayMsg::Base(OverlayMsg::Remove(DEFAULT_CURSOR_KEY.into())),
            pin("", 70),
        ];

        let mut ended = HashSet::new();
        let final_pins = collect_final_pin_targets(&batch, &mut ended);
        assert_eq!(final_pins.len(), 4);
        assert_eq!(final_pins.get("a"), Some(&(1, 20)));
        assert_eq!(final_pins.get("b"), Some(&(2, 20)));
        assert_eq!(final_pins.get("revived"), Some(&(11, 51)));
        assert_eq!(final_pins.get(DEFAULT_CURSOR_KEY), Some(&(12, 60)));

        let mut probed = Vec::new();
        let resolved = resolve_pin_targets_off_workspace(&final_pins, |wid| {
            probed.push(wid);
            wid == 20
        });
        probed.sort_unstable();
        assert_eq!(probed, vec![20, 51, 60]);
        assert_eq!(resolved.get(&20), Some(&true));
        assert_eq!(resolved.get(&51), Some(&false));
        assert_eq!(resolved.get(&60), Some(&false));
        assert_eq!(ended, HashSet::from([String::from("removed")]));
    }

    #[test]
    fn collect_final_pin_targets_skips_cross_tick_ended_keys_until_revived() {
        let pin = |key: &str, wid: u64| {
            MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
                key: key.into(),
                cmd: OverlayCommand::PinAbove(wid),
            }))
        };
        let mut map = RenderMap::new(CursorConfig::default(), MacScreen::default());
        let mut ended = HashSet::new();

        // Tick 1: remove a session key (and verify guarded keys are not tombstoned).
        let tick1 = vec![
            pin("sess", 10),
            MacOverlayMsg::Base(OverlayMsg::Remove("sess".into())),
            MacOverlayMsg::Base(OverlayMsg::Remove(DEFAULT_CURSOR_KEY.into())),
            MacOverlayMsg::Base(OverlayMsg::Remove(String::new())),
        ];
        let pins1 = collect_final_pin_targets(&tick1, &mut ended);
        assert!(pins1.is_empty());
        assert_eq!(ended, HashSet::from([String::from("sess")]));
        let resolved1 = resolve_pin_targets_off_workspace(&pins1, |_| {
            panic!("tick 1 has no surviving pins to resolve")
        });
        for (idx, msg) in tick1.into_iter().enumerate() {
            apply_mac_overlay_msg(&mut map, idx, msg, &pins1, &resolved1);
        }
        assert_eq!(ended, map.ended);

        // Tick 2: late PinAbove for the previously ended key skips off-lock resolution,
        // while the guarded default key still resolves.
        let tick2 = vec![pin("sess", 11), pin(DEFAULT_CURSOR_KEY, 12)];
        let pins2 = collect_final_pin_targets(&tick2, &mut ended);
        assert_eq!(pins2.len(), 1);
        assert_eq!(pins2.get(DEFAULT_CURSOR_KEY), Some(&(1, 12)));
        let mut probed2 = Vec::new();
        let resolved2 = resolve_pin_targets_off_workspace(&pins2, |wid| {
            probed2.push(wid);
            false
        });
        assert_eq!(probed2, vec![12]);
        let outcomes2: Vec<_> = tick2
            .into_iter()
            .enumerate()
            .map(|(idx, msg)| apply_mac_overlay_msg(&mut map, idx, msg, &pins2, &resolved2))
            .collect();
        assert_eq!(outcomes2[0], MsgOutcome::Dropped("sess".into()));
        assert!(!map.cursors.contains_key("sess"));
        assert_eq!(map.cursors[DEFAULT_CURSOR_KEY].core.pinned_wid, Some(12));
        assert_eq!(ended, map.ended);

        // Tick 3: pin before Revive is skipped; pin after Revive resolves and applies.
        let tick3 = vec![
            pin("sess", 13),
            MacOverlayMsg::Base(OverlayMsg::Revive("sess".into())),
            pin("sess", 14),
        ];
        let pins3 = collect_final_pin_targets(&tick3, &mut ended);
        assert_eq!(pins3.len(), 1);
        assert_eq!(pins3.get("sess"), Some(&(2, 14)));
        let mut probed3 = Vec::new();
        let resolved3 = resolve_pin_targets_off_workspace(&pins3, |wid| {
            probed3.push(wid);
            wid == 14
        });
        assert_eq!(probed3, vec![14]);
        for (idx, msg) in tick3.into_iter().enumerate() {
            apply_mac_overlay_msg(&mut map, idx, msg, &pins3, &resolved3);
        }
        assert_eq!(map.cursors["sess"].core.pinned_wid, Some(14));
        assert!(map.cursors["sess"].core.pinned_target_off_workspace);
        assert!(ended.is_empty());
        assert_eq!(ended, map.ended);

        // Tick 4: subsequent tick after Revive keeps resolving normally.
        let tick4 = vec![pin("sess", 15)];
        let pins4 = collect_final_pin_targets(&tick4, &mut ended);
        assert_eq!(pins4.get("sess"), Some(&(0, 15)));
    }

    #[test]
    fn apply_glide_to_seeds_display_respects_disabled_ended_and_preserves_off_workspace() {
        use super::super::display_layout::{DisplayGeometry, DisplayLayout};

        let mut map = RenderMap::new(
            CursorConfig::default(),
            MacScreen {
                layout: DisplayLayout {
                    generation: 1,
                    displays: vec![DisplayGeometry {
                        id: 1,
                        x: 1000.0,
                        y: 0.0,
                        width: 800.0,
                        height: 600.0,
                        backing_scale: 2.0,
                        is_primary: true,
                    }],
                },
                paints: false,
            },
        );

        let batch = vec![
            MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
                key: "sess".into(),
                cmd: OverlayCommand::PinAbove(42),
            })),
            MacOverlayMsg::GlideTo {
                key: "sess".into(),
                x: 1005.0,
                y: 5.0,
                target: Some([1000.0, 0.0, 20.0, 20.0]),
            },
        ];
        let mut ended = HashSet::new();
        let final_pins = collect_final_pin_targets(&batch, &mut ended);
        let resolved = HashMap::from([(42u64, true)]);
        for (idx, msg) in batch.into_iter().enumerate() {
            let outcome = apply_mac_overlay_msg(&mut map, idx, msg, &final_pins, &resolved);
            assert_eq!(outcome.applied_key().map(String::as_str), Some("sess"));
        }
        let cursor = &map.cursors["sess"].core;
        assert!(cursor.placed);
        // Seed flipped down-right inside the secondary display frame.
        assert!(cursor.pos.0 >= 1002.0 && cursor.pos.0 <= 1798.0);
        assert!(cursor.pos.1 >= 2.0 && cursor.pos.1 <= 598.0);
        assert!(cursor.trajectory.is_some());
        assert!(cursor.pinned_target_off_workspace);

        // Disabled cursor does not glide.
        map.apply_command("off".into(), OverlayCommand::SetEnabled(false));
        let off_outcome = apply_glide_to(&mut map, "off".into(), 1200.0, 200.0, None);
        assert_eq!(off_outcome, MsgOutcome::Ignored);
        assert!(map.cursors["off"].core.trajectory.is_none());

        // Ended/tombstoned cursor does not resurrect.
        map.remove("gone".into());
        let gone_outcome = apply_glide_to(&mut map, "gone".into(), 1200.0, 200.0, None);
        assert_eq!(gone_outcome, MsgOutcome::Dropped("gone".into()));
        assert!(!map.cursors.contains_key("gone"));

        // Empty key is ignored.
        assert_eq!(
            apply_glide_to(&mut map, String::new(), 1200.0, 200.0, None),
            MsgOutcome::Ignored
        );
    }

    #[test]
    fn animate_cursor_to_enqueues_glide_without_locking_map() {
        let overlay: Overlay<RenderState, MacScreen, MacOverlayMsg> = Overlay::new();
        // Before init, enqueue is a non-blocking no-op.
        enqueue_glide_to(&overlay, "s".into(), 1.0, 2.0, None);
        assert!(overlay.init(CursorConfig::default(), MacScreen::default()));
        let rx = overlay.receiver.lock().unwrap().take().unwrap();
        let _held = overlay.cursors();
        // Empty key is ignored; valid key enqueues while `overlay.map` is locked.
        enqueue_glide_to(&overlay, String::new(), 5.0, 6.0, None);
        enqueue_glide_to(&overlay, "s".into(), 10.0, 20.0, None);
        assert!(matches!(
            rx.try_recv(),
            Ok(MacOverlayMsg::GlideTo { ref key, x, y, target: None })
                if key == "s" && (x, y) == (10.0, 20.0)
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn apply_mac_overlay_msg_clears_superseded_and_ignores_ended_pin_above() {
        let mut map = RenderMap::new(CursorConfig::default(), MacScreen::default());
        let batch = vec![
            MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
                key: "sess".into(),
                cmd: OverlayCommand::PinAbove(10),
            })),
            MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
                key: "sess".into(),
                cmd: OverlayCommand::PinAbove(20),
            })),
        ];
        let mut ended = HashSet::new();
        let final_pins = collect_final_pin_targets(&batch, &mut ended);
        let resolved = HashMap::from([(20u64, true)]);
        for (idx, msg) in batch.into_iter().enumerate() {
            apply_mac_overlay_msg(&mut map, idx, msg, &final_pins, &resolved);
        }
        assert_eq!(map.cursors["sess"].core.pinned_wid, Some(20));
        assert!(map.cursors["sess"].core.pinned_target_off_workspace);

        // Subsequent on-Space pin clears `pinned_target_off_workspace`.
        let batch2 = vec![MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
            key: "sess".into(),
            cmd: OverlayCommand::PinAbove(30),
        }))];
        let final_pins2 = collect_final_pin_targets(&batch2, &mut ended);
        let resolved2 = HashMap::from([(30u64, false)]);
        apply_mac_overlay_msg(
            &mut map,
            0,
            batch2.into_iter().next().unwrap(),
            &final_pins2,
            &resolved2,
        );
        assert_eq!(map.cursors["sess"].core.pinned_wid, Some(30));
        assert!(!map.cursors["sess"].core.pinned_target_off_workspace);

        // Ended cursor is not resurrected by a late PinAbove.
        map.remove("ended".into());
        let batch3 = vec![MacOverlayMsg::Base(OverlayMsg::Cmd(KeyedOverlayCommand {
            key: "ended".into(),
            cmd: OverlayCommand::PinAbove(40),
        }))];
        let final_pins3 = collect_final_pin_targets(&batch3, &mut HashSet::new());
        let resolved3 = HashMap::from([(40u64, true)]);
        let outcome = apply_mac_overlay_msg(
            &mut map,
            0,
            batch3.into_iter().next().unwrap(),
            &final_pins3,
            &resolved3,
        );
        assert_eq!(outcome, MsgOutcome::Dropped("ended".into()));
        assert!(!map.cursors.contains_key("ended"));
    }

    #[test]
    fn paint_state_may_show_pixels_respects_grace_and_sentinels() {
        assert!(!paint_state_may_show_pixels(PAINT_STATE_CLEAN, 0));
        assert!(!paint_state_may_show_pixels(PAINT_STATE_CLEAN, 10_000));
        assert!(paint_state_may_show_pixels(PAINT_STATE_ALWAYS_EXCLUDE, 0));
        assert!(paint_state_may_show_pixels(
            PAINT_STATE_ALWAYS_EXCLUDE,
            u64::MAX
        ));

        let cleared_at_0 = encode_paint_clear_ms(0);
        assert_eq!(cleared_at_0, 1);
        assert_ne!(cleared_at_0, PAINT_STATE_CLEAN);
        assert_ne!(cleared_at_0, PAINT_STATE_ALWAYS_EXCLUDE);
        assert!(paint_state_may_show_pixels(cleared_at_0, 0));
        assert!(paint_state_may_show_pixels(cleared_at_0, 250));
        assert!(!paint_state_may_show_pixels(cleared_at_0, 251));

        let cleared_at_1000 = encode_paint_clear_ms(1000);
        assert!(paint_state_may_show_pixels(cleared_at_1000, 999));
        assert!(paint_state_may_show_pixels(cleared_at_1000, 1000));
        assert!(paint_state_may_show_pixels(cleared_at_1000, 1249));
        // Inclusive boundary guards against up to 0.999 ms floor-truncation.
        assert!(paint_state_may_show_pixels(cleared_at_1000, 1250));
        assert!(!paint_state_may_show_pixels(cleared_at_1000, 1251));
        assert!(!paint_state_may_show_pixels(cleared_at_1000, 5000));

        // Saturation never collides with `PAINT_STATE_ALWAYS_EXCLUDE`.
        assert_ne!(encode_paint_clear_ms(u64::MAX), PAINT_STATE_ALWAYS_EXCLUDE);
    }

    #[test]
    fn render_state_apply_command_pin_above_sets_wid_without_window_server() {
        let mut state = RenderState::from_config(CursorConfig::default());
        crate::windows::reset_thread_ipc_counters_for_test();
        assert!(state.apply_command(OverlayCommand::PinAbove(42)));
        assert_eq!(crate::windows::thread_ipc_counters_for_test(), (0, 0));
        assert_eq!(state.core.pinned_wid, Some(42));
        assert!(!state.core.pinned_target_off_workspace);
    }

    #[test]
    fn should_check_pin_skips_confirmed_repeat_and_fires_on_wid_or_epoch_change() {
        let base_sample = PinEpochSample {
            desktop_connected: true,
            workspace_observers_installed: true,
            stacking_observer: Some((100, 7)),
            windows_epoch: 10,
            focus_epoch: 20,
            space_epoch: 3,
            workspace_epoch: 8,
            repin_epoch: 4,
            surface_generation: 5,
            order_epoch: 6,
        };
        let epochs = sample_pin_epochs_from(base_sample).expect("connected with observer");
        for missing in [
            PinEpochSample {
                desktop_connected: false,
                ..base_sample
            },
            PinEpochSample {
                workspace_observers_installed: false,
                ..base_sample
            },
            PinEpochSample {
                stacking_observer: None,
                ..base_sample
            },
            PinEpochSample {
                stacking_observer: Some((0, 7)),
                ..base_sample
            },
        ] {
            assert!(sample_pin_epochs_from(missing).is_none());
        }

        let t0 = Instant::now();
        let confirmed_slot = Mutex::new(None);
        // Reject storing when disconnected, wid==0, unsettled, or epochs drifted mid-probe.
        assert!(!maybe_confirm_pin_in(
            &confirmed_slot,
            42,
            None,
            Some(epochs),
            true,
            t0,
        ));
        assert!(!maybe_confirm_pin_in(
            &confirmed_slot,
            0,
            Some(epochs),
            Some(epochs),
            true,
            t0,
        ));
        assert!(!maybe_confirm_pin_in(
            &confirmed_slot,
            42,
            Some(epochs),
            Some(epochs),
            false,
            t0,
        ));
        for drifted in [
            None,
            Some(PinEpochs {
                windows_epoch: 11,
                ..epochs
            }),
            Some(PinEpochs {
                target_pid: 101,
                ..epochs
            }),
            Some(PinEpochs {
                observer_generation: 8,
                ..epochs
            }),
            Some(PinEpochs {
                workspace_epoch: 9,
                ..epochs
            }),
            Some(PinEpochs {
                surface_generation: 99,
                ..epochs
            }),
            Some(PinEpochs {
                order_epoch: 99,
                ..epochs
            }),
        ] {
            assert!(!maybe_confirm_pin_in(
                &confirmed_slot,
                42,
                Some(epochs),
                drifted,
                true,
                t0,
            ));
        }
        assert!(confirmed_slot.lock().unwrap().is_none());

        // Store succeeds when settled and all epochs match.
        assert!(maybe_confirm_pin_in(
            &confirmed_slot,
            42,
            Some(epochs),
            Some(epochs),
            true,
            t0,
        ));
        let confirmed = *confirmed_slot.lock().unwrap();
        assert_eq!(
            confirmed,
            Some(ConfirmedPin {
                wid: 42,
                epochs,
                confirmed_at: t0,
            })
        );

        // Repeat PinAbove(same_wid) with matching epochs skips repin within TTL.
        assert_eq!(
            classify_pin_confirmation(
                true,
                confirmed,
                Some(42),
                Some(epochs),
                t0,
                CONFIRMED_PIN_TTL
            ),
            PinConfirmation::Confirmed
        );
        assert!(!should_check_pin(PinCheck {
            had_msg: true,
            refit: false,
            repin_raised: false,
            ordered_in: true,
            pinned_wid: Some(42),
            previous_pinned: Some(42),
            continuous_tick_needed: true,
            confirmation: PinConfirmation::Confirmed,
        }));

        // Target change, explicit repin, refit, or visibility transition still fires.
        for check in [
            PinCheck {
                had_msg: true,
                refit: false,
                repin_raised: false,
                ordered_in: true,
                pinned_wid: Some(43),
                previous_pinned: Some(42),
                continuous_tick_needed: false,
                confirmation: PinConfirmation::Unconfirmed,
            },
            PinCheck {
                had_msg: false,
                refit: false,
                repin_raised: true,
                ordered_in: true,
                pinned_wid: Some(42),
                previous_pinned: Some(42),
                continuous_tick_needed: false,
                confirmation: PinConfirmation::Confirmed,
            },
            PinCheck {
                had_msg: false,
                refit: true,
                repin_raised: false,
                ordered_in: true,
                pinned_wid: Some(42),
                previous_pinned: Some(42),
                continuous_tick_needed: false,
                confirmation: PinConfirmation::Confirmed,
            },
            PinCheck {
                had_msg: true,
                refit: false,
                repin_raised: false,
                ordered_in: false,
                pinned_wid: Some(42),
                previous_pinned: Some(42),
                continuous_tick_needed: false,
                confirmation: PinConfirmation::Unconfirmed,
            },
        ] {
            assert!(should_check_pin(check));
        }

        // Unsettled (`SHOW_REQUESTED`), disconnected, unpinned, or mismatched wid fail closed.
        assert_eq!(
            classify_pin_confirmation(
                false,
                confirmed,
                Some(42),
                Some(epochs),
                t0,
                CONFIRMED_PIN_TTL
            ),
            PinConfirmation::Unconfirmed
        );
        assert_eq!(
            classify_pin_confirmation(true, confirmed, Some(42), None, t0, CONFIRMED_PIN_TTL),
            PinConfirmation::Unconfirmed
        );
        assert_eq!(
            classify_pin_confirmation(true, confirmed, None, Some(epochs), t0, CONFIRMED_PIN_TTL),
            PinConfirmation::Unconfirmed
        );
        assert_eq!(
            classify_pin_confirmation(
                true,
                confirmed,
                Some(99),
                Some(epochs),
                t0,
                CONFIRMED_PIN_TTL
            ),
            PinConfirmation::Unconfirmed
        );

        // Every single epoch field bump flips to EpochChanged and triggers immediately,
        // even without a new overlay message.
        for bumped in [
            PinEpochs {
                target_pid: 101,
                ..epochs
            },
            PinEpochs {
                observer_generation: 8,
                ..epochs
            },
            PinEpochs {
                windows_epoch: 11,
                ..epochs
            },
            PinEpochs {
                focus_epoch: 21,
                ..epochs
            },
            PinEpochs {
                space_epoch: 4,
                ..epochs
            },
            PinEpochs {
                workspace_epoch: 9,
                ..epochs
            },
            PinEpochs {
                repin_epoch: 5,
                ..epochs
            },
            PinEpochs {
                surface_generation: 6,
                ..epochs
            },
            PinEpochs {
                order_epoch: 7,
                ..epochs
            },
        ] {
            let status = classify_pin_confirmation(
                true,
                confirmed,
                Some(42),
                Some(bumped),
                t0,
                CONFIRMED_PIN_TTL,
            );
            assert_eq!(status, PinConfirmation::EpochChanged);
            assert!(should_check_pin(PinCheck {
                had_msg: false,
                refit: false,
                repin_raised: false,
                ordered_in: true,
                pinned_wid: Some(42),
                previous_pinned: Some(42),
                continuous_tick_needed: false,
                confirmation: status,
            }));
        }

        // Conditional clear leaves a newer confirmation intact and drops a matching stale one.
        let stale = ConfirmedPin {
            wid: 42,
            epochs,
            confirmed_at: t0,
        };
        let newer = ConfirmedPin {
            wid: 42,
            epochs: PinEpochs {
                windows_epoch: 12,
                ..epochs
            },
            confirmed_at: t0,
        };
        *confirmed_slot.lock().unwrap() = Some(newer);
        clear_confirmed_pin_if_in(&confirmed_slot, stale);
        assert_eq!(*confirmed_slot.lock().unwrap(), Some(newer));
        clear_confirmed_pin_if_in(&confirmed_slot, newer);
        assert_eq!(*confirmed_slot.lock().unwrap(), None);

        // Active space change bumps space_epoch, clears confirmed pin, and notifies repin.
        let space_epoch = AtomicU64::new(3);
        let repins = std::cell::Cell::new(0usize);
        *confirmed_slot.lock().unwrap() = Some(stale);
        on_active_space_changed_in(&space_epoch, &confirmed_slot, || {
            repins.set(repins.get() + 1);
        });
        assert_eq!(space_epoch.load(Ordering::Acquire), 4);
        assert_eq!(*confirmed_slot.lock().unwrap(), None);
        assert_eq!(repins.get(), 1);
    }

    #[test]
    fn pin_confirmation_requires_matching_pid_observer_and_above_order() {
        let epochs = PinEpochs {
            target_pid: 100,
            observer_generation: 12,
            windows_epoch: 1,
            focus_epoch: 2,
            space_epoch: 3,
            workspace_epoch: 4,
            repin_epoch: 5,
            surface_generation: 6,
            order_epoch: 7,
        };
        let above_bg = PinOrder::Above {
            target_wid: 42,
            raise_front: false,
        };
        let above_fg = PinOrder::Above {
            target_wid: 42,
            raise_front: true,
        };
        let below = PinOrder::Below { anchor_wid: 99 };

        assert_eq!(
            expected_epochs_for_target(42, above_bg, false, Some(100), Some(epochs)),
            Some((100, epochs))
        );
        assert_eq!(
            expected_epochs_for_target(42, above_fg, false, Some(100), Some(epochs)),
            Some((100, epochs))
        );
        // Never confirm `PinOrder::Below` (anchored to an unwatched frontmost app).
        assert_eq!(
            expected_epochs_for_target(42, below, false, Some(100), Some(epochs)),
            None
        );
        // Never confirm promoted fallback pins, wid==0, or mismatched target_wid.
        assert_eq!(
            expected_epochs_for_target(42, above_bg, true, Some(100), Some(epochs)),
            None
        );
        assert_eq!(
            expected_epochs_for_target(0, above_bg, false, Some(100), Some(epochs)),
            None
        );
        assert_eq!(
            expected_epochs_for_target(43, above_bg, false, Some(100), Some(epochs)),
            None
        );
        // Never confirm when the active AXObserver watches a different PID or is absent.
        assert_eq!(
            expected_epochs_for_target(42, above_bg, false, Some(200), Some(epochs)),
            None
        );
        assert_eq!(
            expected_epochs_for_target(42, above_bg, false, None, Some(epochs)),
            None
        );
        assert_eq!(
            expected_epochs_for_target(42, above_bg, false, Some(0), Some(epochs)),
            None
        );
        assert_eq!(
            expected_epochs_for_target(42, above_bg, false, Some(100), None),
            None
        );

        // `resolve_pin_with_overlay_stack` preserves `PinOrder::Below` on `AlreadyOrdered`
        // so it is rejected from confirmation.
        let below_stack = vec![window(500, 1, 19), window(11, 99, 20), window(42, 100, 30)];
        let action =
            resolve_pin_with_overlay_stack(42, &[], &[500], true, || below_stack, || Some(99));
        let ResolvedPinAction::AlreadyOrdered { order, promoted } = action else {
            panic!("expected AlreadyOrdered for Below pin, got {action:?}");
        };
        assert_eq!(order, PinOrder::Below { anchor_wid: 11 });
        assert!(promoted.is_none());
        assert_eq!(
            expected_epochs_for_target(42, order, false, Some(100), Some(epochs)),
            None
        );

        // Only verified `AlreadyOrdered` with direct `PinOrder::Above` confirms;
        // async `Order`, `Below`, promoted, `RaiseUnpinned`, and `Skip` clear
        // without confirming.
        let t0 = Instant::now();
        let slot = Mutex::new(None);
        let prior = ConfirmedPin {
            wid: 42,
            epochs,
            confirmed_at: t0,
        };
        for non_confirming in [
            ResolvedPinAction::Order {
                order: above_fg,
                promoted: None,
            },
            ResolvedPinAction::Order {
                order: below,
                promoted: None,
            },
            ResolvedPinAction::AlreadyOrdered {
                order: below,
                promoted: None,
            },
            ResolvedPinAction::AlreadyOrdered {
                order: above_bg,
                promoted: Some("alt".to_owned()),
            },
            ResolvedPinAction::RaiseUnpinned {
                promoted: "alt".to_owned(),
            },
            ResolvedPinAction::Skip,
        ] {
            *slot.lock().unwrap() = Some(prior);
            assert!(!update_confirmed_pin_for_action_in(
                &slot,
                42,
                &non_confirming,
                Some(100),
                Some(epochs),
                |_| panic!("must not confirm {non_confirming:?}"),
                true,
                t0,
            ));
            assert!(slot.lock().unwrap().is_none());
        }
        let verified_above = ResolvedPinAction::AlreadyOrdered {
            order: above_fg,
            promoted: None,
        };
        assert!(update_confirmed_pin_for_action_in(
            &slot,
            42,
            &verified_above,
            Some(100),
            Some(epochs),
            |pid| {
                assert_eq!(pid, 100);
                Some(epochs)
            },
            true,
            t0,
        ));
        assert_eq!(*slot.lock().unwrap(), Some(prior));
    }

    #[test]
    fn workspace_lifecycle_observers_and_startup_install_invalidate_confirmed_pin() {
        for name in [
            "NSWorkspaceDidDeactivateApplicationNotification",
            "NSWorkspaceDidHideApplicationNotification",
            "NSWorkspaceDidUnhideApplicationNotification",
            "NSWorkspaceDidTerminateApplicationNotification",
            "NSWorkspaceSessionDidBecomeActiveNotification",
            "NSWorkspaceSessionDidResignActiveNotification",
        ] {
            assert!(
                WORKSPACE_LIFECYCLE_INVALIDATION_NOTIFICATIONS.contains(&name),
                "missing lifecycle notification {name}"
            );
        }

        let t0 = Instant::now();
        let pin = ConfirmedPin {
            wid: 42,
            epochs: PinEpochs {
                target_pid: 100,
                observer_generation: 1,
                windows_epoch: 1,
                focus_epoch: 1,
                space_epoch: 1,
                workspace_epoch: 1,
                repin_epoch: 1,
                surface_generation: 1,
                order_epoch: 1,
            },
            confirmed_at: t0,
        };
        let workspace_epoch = AtomicU64::new(1);
        let confirmed = Mutex::new(Some(pin));
        let frontmost_invalidations = std::cell::Cell::new(0usize);
        on_workspace_lifecycle_changed_in(&workspace_epoch, &confirmed, || {
            frontmost_invalidations.set(frontmost_invalidations.get() + 1);
        });
        assert_eq!(frontmost_invalidations.get(), 1);
        assert_eq!(workspace_epoch.load(Ordering::Acquire), 2);
        assert!(confirmed.lock().unwrap().is_none());

        // Startup observer installation bumps all epochs, clears any pre-install
        // confirmation, and sets the installed flag last.
        let installed = AtomicBool::new(false);
        let space_epoch = AtomicU64::new(0);
        let repin_epoch = AtomicU64::new(0);
        *confirmed.lock().unwrap() = Some(pin);
        mark_workspace_observers_installed_in(
            &installed,
            &space_epoch,
            &workspace_epoch,
            &repin_epoch,
            &confirmed,
        );
        assert!(installed.load(Ordering::Acquire));
        assert_eq!(space_epoch.load(Ordering::Acquire), 1);
        assert_eq!(workspace_epoch.load(Ordering::Acquire), 3);
        assert_eq!(repin_epoch.load(Ordering::Acquire), 1);
        assert!(confirmed.lock().unwrap().is_none());

        // `advance_order_epoch_in` increments order epoch and clears confirmed pin.
        let order_epoch = AtomicU64::new(5);
        *confirmed.lock().unwrap() = Some(pin);
        assert_eq!(advance_order_epoch_in(&order_epoch, &confirmed), 6);
        assert_eq!(order_epoch.load(Ordering::Acquire), 6);
        assert!(confirmed.lock().unwrap().is_none());
    }

    #[test]
    fn pin_invalidation_handles_foreground_repin_mouse_down_and_ttl() {
        use cua_driver_core::desktop_state::DesktopMode;
        use objc2_app_kit::{NSEventMask, NSEventType};
        use std::cell::Cell;

        let t0 = Instant::now();
        let epochs = PinEpochs {
            target_pid: 100,
            observer_generation: 2,
            windows_epoch: 10,
            focus_epoch: 20,
            space_epoch: 3,
            workspace_epoch: 4,
            repin_epoch: 5,
            surface_generation: 6,
            order_epoch: 7,
        };
        let pin = ConfirmedPin {
            wid: 42,
            epochs,
            confirmed_at: t0,
        };

        // `request_repin_with` bumps `repin_epoch` and clears `confirmed` even when
        // `draw_cursor == false` (without asking the render loop to repin).
        let repin_epoch = AtomicU64::new(5);
        let confirmed = Mutex::new(Some(pin));
        let asks = Cell::new(0usize);
        request_repin_with(false, &repin_epoch, &confirmed, || {
            asks.set(asks.get() + 1);
        });
        assert_eq!(repin_epoch.load(Ordering::Acquire), 6);
        assert!(confirmed.lock().unwrap().is_none());
        assert_eq!(asks.get(), 0);

        *confirmed.lock().unwrap() = Some(pin);
        request_repin_with(true, &repin_epoch, &confirmed, || {
            asks.set(asks.get() + 1);
        });
        assert_eq!(repin_epoch.load(Ordering::Acquire), 7);
        assert!(confirmed.lock().unwrap().is_none());
        assert_eq!(asks.get(), 1);

        // Verify the real `request_repin()` under `DesktopMode::Foreground` bumps
        // `REPIN_EPOCH` without raising `OVERLAY.repin`.
        {
            let _serial = REPIN_TEST_LOCK.lock().unwrap();
            let _ = take_repin_request();
            let before = REPIN_EPOCH.load(Ordering::Acquire);
            let rt = tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap();
            rt.block_on(DesktopMode::Foreground.scope(async {
                assert!(!cua_driver_core::desktop_state::Dispatch::draw_cursor());
                request_repin();
            }));
            assert!(
                REPIN_EPOCH.load(Ordering::Acquire).wrapping_sub(before) >= 1,
                "foreground request_repin must advance REPIN_EPOCH"
            );
            assert!(!take_repin_request());
        }

        // Global pointer monitor observes all three mouse-down masks and classifies them.
        let mask = global_pointer_monitor_mask();
        for required in [
            NSEventMask::MouseMoved,
            NSEventMask::LeftMouseDragged,
            NSEventMask::RightMouseDragged,
            NSEventMask::OtherMouseDragged,
            NSEventMask::LeftMouseDown,
            NSEventMask::RightMouseDown,
            NSEventMask::OtherMouseDown,
        ] {
            assert!(mask.contains(required), "missing event mask {required:?}");
        }
        for down in [
            NSEventType::LeftMouseDown,
            NSEventType::RightMouseDown,
            NSEventType::OtherMouseDown,
        ] {
            assert!(is_mouse_down_event_type(down));
        }
        for motion in [
            NSEventType::MouseMoved,
            NSEventType::LeftMouseDragged,
            NSEventType::RightMouseDragged,
            NSEventType::OtherMouseDragged,
        ] {
            assert!(!is_mouse_down_event_type(motion));
        }

        // Mouse-down invalidates confirmed pin and bumps repin_epoch with zero wakes
        // (both when idle and when wants_hover is true) and does not perturb hover seq.
        let hover = HoverPointerState::new();
        hover.set_active(true);
        let wakes = Cell::new(0usize);
        for wants_hover in [false, true] {
            hover.set_wants_hover(wants_hover);
            *confirmed.lock().unwrap() = Some(pin);
            let prev_epoch = repin_epoch.load(Ordering::Acquire);
            let prev_seq = hover.current_seq();
            handle_global_pointer_event(true, 10.0, 20.0, &hover, &repin_epoch, &confirmed, || {
                wakes.set(wakes.get() + 1);
            });
            assert_eq!(repin_epoch.load(Ordering::Acquire), prev_epoch + 1);
            assert!(confirmed.lock().unwrap().is_none());
            assert_eq!(hover.current_seq(), prev_seq);
            assert_eq!(wakes.get(), 0);
        }
        // Motion events preserve confirmed pin and repin_epoch.
        hover.set_wants_hover(false);
        *confirmed.lock().unwrap() = Some(pin);
        let prev_epoch = repin_epoch.load(Ordering::Acquire);
        handle_global_pointer_event(false, 50.0, 60.0, &hover, &repin_epoch, &confirmed, || {
            wakes.set(wakes.get() + 1);
        });
        assert_eq!(repin_epoch.load(Ordering::Acquire), prev_epoch);
        assert_eq!(*confirmed.lock().unwrap(), Some(pin));
        assert_eq!(hover.current_seq(), 1);
        assert_eq!(wakes.get(), 0);

        // Bounded safety TTL matches `FRONTMOST_PID_CACHE_TTL` (10 s): expires to
        // `Unconfirmed` (re-checked on next message, no spurious idle scan), while
        // concurrent epoch changes still report `EpochChanged`.
        assert_eq!(CONFIRMED_PIN_TTL, Duration::from_secs(10));
        let before_expiry = t0 + CONFIRMED_PIN_TTL - Duration::from_millis(1);
        let at_expiry = t0 + CONFIRMED_PIN_TTL;
        assert_eq!(
            classify_pin_confirmation(
                true,
                Some(pin),
                Some(42),
                Some(epochs),
                before_expiry,
                CONFIRMED_PIN_TTL,
            ),
            PinConfirmation::Confirmed
        );
        assert_eq!(
            classify_pin_confirmation(
                true,
                Some(pin),
                Some(42),
                Some(epochs),
                at_expiry,
                CONFIRMED_PIN_TTL,
            ),
            PinConfirmation::Unconfirmed
        );
        assert!(should_check_pin(PinCheck {
            had_msg: true,
            refit: false,
            repin_raised: false,
            ordered_in: true,
            pinned_wid: Some(42),
            previous_pinned: Some(42),
            continuous_tick_needed: false,
            confirmation: PinConfirmation::Unconfirmed,
        }));
        assert!(!should_check_pin(PinCheck {
            had_msg: false,
            refit: false,
            repin_raised: false,
            ordered_in: true,
            pinned_wid: Some(42),
            previous_pinned: Some(42),
            continuous_tick_needed: false,
            confirmation: PinConfirmation::Unconfirmed,
        }));
        assert_eq!(
            classify_pin_confirmation(
                true,
                Some(pin),
                Some(42),
                Some(PinEpochs {
                    repin_epoch: epochs.repin_epoch + 1,
                    ..epochs
                }),
                at_expiry,
                CONFIRMED_PIN_TTL,
            ),
            PinConfirmation::EpochChanged
        );
    }

    #[test]
    fn hover_pointer_monitor_coalesces_updates_badge_and_tears_down_cleanly() {
        use std::cell::Cell;

        let state = HoverPointerState::new();
        let slot = HoverMonitorSlot::new();
        let creates = Cell::new(0usize);
        let removes = Cell::new(0usize);
        let wakes = Cell::new(0usize);

        // Before install (or when NSEvent returns nil), monitor is inactive and
        // parked wait falls back to the 12.5 Hz hover poll timer.
        assert!(!state.is_active());
        assert!(!slot.has_token());
        assert!(should_poll_hover_timer(true, false));
        assert!(!slot.install_with(
            &state,
            || {
                creates.set(creates.get() + 1);
                None
            },
            |_| panic!("nothing to remove when creation fails"),
        ));
        assert!(!state.is_active());
        assert_eq!(creates.get(), 1);

        // Successful install activates the monitor and disables the 80 ms poll timer.
        assert!(slot.install_with(
            &state,
            || {
                creates.set(creates.get() + 1);
                Some(0x1234)
            },
            |_| panic!("first install must not remove"),
        ));
        assert!(state.is_active());
        assert!(slot.has_token());
        assert!(!should_poll_hover_timer(true, true));
        assert_eq!(
            parked_wait_timeout(should_poll_hover_timer(true, true), None, None, false),
            IDLE_PARKED_WAIT
        );
        // Second install is idempotent.
        assert!(slot.install_with(
            &state,
            || panic!("already installed"),
            |_| panic!("already installed"),
        ));

        // Events while wants_hover == false still record the latest position, with 0 wakes.
        state.record_appkit_position(120.5, 650.25, || wakes.set(wakes.get() + 1));
        state.record_appkit_position(f64::NAN, 100.0, || wakes.set(wakes.get() + 1));
        state.record_appkit_position(100.0, f64::INFINITY, || wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 0);
        assert_eq!(state.current_seq(), 1);

        // Enabling wants_hover + burst of events coalesces into a single wake.
        state.set_wants_hover(true);
        state.record_appkit_position(300.0, 600.0, || wakes.set(wakes.get() + 1));
        state.record_appkit_position(305.0, 595.0, || wakes.set(wakes.get() + 1));
        state.record_appkit_position(310.0, 590.0, || wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 1);

        // arm_wake_and_has_unread reports unread when seen_seq lags behind, avoiding lost wakes.
        let mut seen = 0;
        assert!(state.arm_wake_and_has_unread(seen));
        let raw_ak = state.read_if_changed(&mut seen).expect("latest sample");
        assert_eq!(raw_ak, (310.0, 590.0));
        assert_eq!(seen, 4);
        assert_eq!(state.read_if_changed(&mut seen), None);
        assert!(!state.arm_wake_and_has_unread(seen));

        // After re-arming, the next move wakes once again.
        state.record_appkit_position(400.0, 500.0, || wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 2);
        let raw_ak = state.read_if_changed(&mut seen).expect("new sample");
        assert_eq!(raw_ak, (400.0, 500.0));

        // Coordinate conversion across primary, negative-left, and above-primary displays.
        let primary_h = 900.0;
        assert_eq!(
            appkit_point_to_cg((400.0, 500.0), primary_h),
            Some((400.0, 400.0))
        );
        let packed_neg = pack_appkit_point(-1200.5, 1350.0).expect("finite");
        assert_eq!(
            appkit_point_to_cg(unpack_appkit_point(packed_neg), primary_h),
            Some((-1200.5, -450.0))
        );
        assert_eq!(appkit_point_to_cg((0.0, 0.0), f64::NAN), None);

        // End-to-end Minimal session badge hover reveal and clear driven by monitor samples.
        let mut map = RenderMap::new(CursorConfig::default(), MacScreen::default());
        let cursor = placed(&mut map, "sessHover");
        cursor.core.badge_mode_override = Some(cursor_overlay::BadgeMode::Minimal);
        cursor.core.pos = (400.0, 400.0);
        cursor.apply_command(OverlayCommand::SetSessionLabel("ss-1".to_owned()));
        assert!(cursor.core.session_badge_needs_hover_poll());
        assert!(!cursor.core.session_badge_hovered);

        let cg_on = appkit_point_to_cg(raw_ak, primary_h);
        assert!(cursor.core.update_session_badge_hover(cg_on));
        assert!(cursor.core.session_badge_hovered);

        assert!(!state.arm_wake_and_has_unread(seen));
        state.record_appkit_position(50.0, 850.0, || wakes.set(wakes.get() + 1));
        assert_eq!(wakes.get(), 3);
        let cg_off = appkit_point_to_cg(state.read_if_changed(&mut seen).unwrap(), primary_h);
        assert!(cursor.core.update_session_badge_hover(cg_off));
        assert!(!cursor.core.session_badge_hovered);

        // Teardown removes the monitor token exactly once and silences subsequent events.
        assert!(slot.remove_with(&state, |raw| {
            assert_eq!(raw, 0x1234);
            removes.set(removes.get() + 1);
        }));
        assert!(!slot.remove_with(&state, |_| {
            removes.set(removes.get() + 1);
        }));
        assert_eq!(removes.get(), 1);
        assert!(!state.is_active());
        assert!(!slot.has_token());

        let seq_before = state.current_seq();
        state.record_appkit_position(400.0, 500.0, || wakes.set(wakes.get() + 1));
        assert_eq!(state.current_seq(), seq_before);
        assert_eq!(wakes.get(), 3);
    }

    #[test]
    fn hardware_cursor_position_reuses_source_and_recovers_on_stale_source() {
        use std::cell::Cell;

        let mut cached: Option<u32> = None;
        let next_source = Cell::new(0u32);
        let source_allocs = Cell::new(0usize);

        // 16 consecutive polls allocate CGEventSource exactly once.
        for i in 0..16 {
            let pos = hardware_cursor_position_with_source(
                &mut cached,
                || {
                    source_allocs.set(source_allocs.get() + 1);
                    let id = next_source.get() + 1;
                    next_source.set(id);
                    Some(id)
                },
                |&id| Some((id as f64, i as f64)),
                |ev| ev,
            );
            assert_eq!(pos, Some((1.0, i as f64)));
        }
        assert_eq!(source_allocs.get(), 1);
        assert_eq!(cached, Some(1));

        // If the cached source fails to create an event, it is evicted and recreated once.
        let pos = hardware_cursor_position_with_source(
            &mut cached,
            || {
                source_allocs.set(source_allocs.get() + 1);
                let id = next_source.get() + 1;
                next_source.set(id);
                Some(id)
            },
            |&id| {
                if id == 1 {
                    None
                } else {
                    Some((id as f64, 99.0))
                }
            },
            |ev| ev,
        );
        assert_eq!(pos, Some((2.0, 99.0)));
        assert_eq!(source_allocs.get(), 2);
        assert_eq!(cached, Some(2));

        // If both cached and fresh sources fail, the cache is cleared and None is returned.
        let pos = hardware_cursor_position_with_source::<u32, (f64, f64)>(
            &mut cached,
            || {
                source_allocs.set(source_allocs.get() + 1);
                let id = next_source.get() + 1;
                next_source.set(id);
                Some(id)
            },
            |_| None,
            |ev| ev,
        );
        assert_eq!(pos, None);
        assert_eq!(source_allocs.get(), 3);
        assert_eq!(cached, None);

        // When source creation itself fails on an empty cache, no retry occurs.
        let pos = hardware_cursor_position_with_source::<u32, (f64, f64)>(
            &mut cached,
            || {
                source_allocs.set(source_allocs.get() + 1);
                None
            },
            |_| panic!("must not create event without source"),
            |ev| ev,
        );
        assert_eq!(pos, None);
        assert_eq!(source_allocs.get(), 4);
        assert_eq!(cached, None);
    }
}
