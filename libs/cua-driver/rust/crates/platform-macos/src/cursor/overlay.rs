// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The macOS overlay surface: one transparent window per display, with one
//! layer per cursor.
//!
//! AppKit needs the main thread, which [`run_on_main_thread`] gives it for the
//! rest of the process. The overlay's host thread draws by running each frame
//! there. Positions are screen points from the main display's top-left corner.
//! AppKit counts from its bottom-left corner.
//!
//! The windows stay at the normal level, so a window the user works in covers
//! a cursor that acts behind it. A display has one window for all cursors, so
//! the cursor that acted last decides what that window is stacked above.
//!
//! What lets the windows into other Spaces is their collection behavior, not
//! their level: see [`collection_behavior`].

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use cua_driver_core::agent_cursor::OverlayUnavailableReason;
use cursor_overlay::{
    Display, Opened, OverlaySurface, SessionKey, SurfaceLost, Tile, OVERLAY, RESTACK_EVERY,
};
use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_app_kit::NSWindowCollectionBehavior;
use objc2_foundation::{NSPoint, NSRect, NSSize};

use crate::windows::WindowInfo;

/// The overlay's own windows, main display first.
static WINDOW_IDS: Mutex<Vec<u32>> = Mutex::new(Vec::new());

fn window_ids() -> MutexGuard<'static, Vec<u32>> {
    WINDOW_IDS.lock().unwrap_or_else(PoisonError::into_inner)
}

pub(crate) fn is_overlay_window(window_id: u32) -> bool {
    window_ids().contains(&window_id)
}

/// The overlay window of every display, the main display's first.
pub(crate) fn overlay_window_ids() -> Vec<u32> {
    window_ids().clone()
}

/// Accept cursor commands. Drawing begins with [`run_on_main_thread`].
pub fn init(config: cursor_overlay::CursorConfig) {
    OVERLAY.init(config);
}

/// Monotonic counter bumped on `NSWorkspaceActiveSpaceDidChangeNotification` so
/// Space switches invalidate confirmed overlay pins even when `DesktopState`
/// window or focus epochs do not advance.
static SPACE_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Monotonic counter bumped on `NSWorkspace` lifecycle notifications
/// (activate, deactivate, hide, unhide, terminate, session active/resign).
static WORKSPACE_EPOCH: AtomicU64 = AtomicU64::new(0);
/// Set after [`observe_desktop`] finishes registering every `NSWorkspace`
/// observer and advancing the startup epochs so a confirmation cannot straddle
/// startup observer registration.
static WORKSPACE_OBSERVERS_INSTALLED: AtomicBool = AtomicBool::new(false);
/// Monotonic counter bumped on every [`request_repin`] call (including when
/// `Dispatch::draw_cursor()` is false) and on global mouse-down events so an
/// in-flight window-list lookup cannot record a stale confirmation afterward.
static REPIN_EPOCH: AtomicU64 = AtomicU64::new(0);

/// Bounded safety TTL for a confirmed overlay pin (matching
/// `FRONTMOST_PID_CACHE_TTL` and `PRIMED_KEY_WINDOWS_TTL`), so an
/// already-frontmost target that self-raises under targeted event delivery
/// without emitting an AX, workspace, or mouse-down notification is re-verified
/// on the next frame.
const CONFIRMED_STACK_TTL: Duration = Duration::from_secs(10);

const WORKSPACE_LIFECYCLE_INVALIDATION_NOTIFICATIONS: &[&str] = &[
    "NSWorkspaceDidDeactivateApplicationNotification",
    "NSWorkspaceDidHideApplicationNotification",
    "NSWorkspaceDidUnhideApplicationNotification",
    "NSWorkspaceDidTerminateApplicationNotification",
    "NSWorkspaceSessionDidBecomeActiveNotification",
    "NSWorkspaceSessionDidResignActiveNotification",
];

/// Put the overlay back above its pinned window. Call after raising a window
/// for input: the raise covers the overlay, whose host thread may be parked.
pub(crate) fn request_repin() {
    // Always advance `REPIN_EPOCH` before checking `draw_cursor`: a foreground
    // call can raise a window over an already-visible overlay from another
    // session or an explicit cursor.
    REPIN_EPOCH.fetch_add(1, Ordering::AcqRel);
    if cua_driver_core::desktop_state::Dispatch::draw_cursor() {
        #[cfg(test)]
        REPINS.set(REPINS.get() + 1);
        OVERLAY.wake();
    }
}

#[cfg(test)]
thread_local! {
    /// Repins this thread asked for.
    pub(crate) static REPINS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Another window may cover the overlay or have the keys now. What the driver
/// remembers of both is cleared on a queue of its own, so clear it here too:
/// the overlay must not look at it first.
fn windows_changed() {
    crate::apps::invalidate_frontmost_pid_cache();
    crate::input::skylight::invalidate_primed_key_windows();
    request_repin();
}

fn on_application_activated() {
    WORKSPACE_EPOCH.fetch_add(1, Ordering::AcqRel);
    windows_changed();
}

fn on_active_space_changed() {
    SPACE_EPOCH.fetch_add(1, Ordering::AcqRel);
    windows_changed();
}

fn on_workspace_lifecycle_changed() {
    // Invalidate `frontmost_pid_cache` first because `apps` listens on its own
    // serial `NSOperationQueue` and may run after this callback.
    crate::apps::invalidate_frontmost_pid_cache();
    WORKSPACE_EPOCH.fetch_add(1, Ordering::AcqRel);
}

fn mark_workspace_observers_installed_in(
    installed: &AtomicBool,
    space_epoch: &AtomicU64,
    workspace_epoch: &AtomicU64,
    repin_epoch: &AtomicU64,
) {
    space_epoch.fetch_add(1, Ordering::AcqRel);
    workspace_epoch.fetch_add(1, Ordering::AcqRel);
    repin_epoch.fetch_add(1, Ordering::AcqRel);
    installed.store(true, Ordering::Release);
}

/// Run the main thread's event loop, with the overlay when the process has
/// one. Never returns while the process runs: without an overlay or a graphic
/// session it still pumps the main run loop and the main dispatch queue.
pub fn run_on_main_thread() {
    if !OVERLAY.configured() {
        OVERLAY.unavailable(OverlayUnavailableReason::NotEnabledByHost);
    } else if !crate::session::has_graphic_access() {
        // Without a graphic session, as over SSH or in a LaunchDaemon,
        // `+[NSApplication sharedApplication]` aborts the process.
        tracing::warn!("no graphic session: running without the cursor overlay");
        OVERLAY.unavailable(OverlayUnavailableReason::NoGraphicAccess);
    } else {
        unsafe { run_appkit() };
    }
    crate::run_main_runloop();
}

unsafe fn run_appkit() {
    struct Stopped;
    impl Drop for Stopped {
        fn drop(&mut self) {
            OVERLAY.unavailable(OverlayUnavailableReason::RendererStopped);
        }
    }
    let _stopped = Stopped;
    let _mtm = objc2_foundation::MainThreadMarker::new().expect("AppKit runs on the main thread");

    // AppKit uses Text Input Sources on this thread from here on.
    crate::input::input_source::main_thread_runs_event_loop();
    let app: *mut AnyObject = msg_send![class!(NSApplication), sharedApplication];
    // NSApplicationActivationPolicyProhibited: no Dock icon, never active.
    let _: bool = msg_send![app, setActivationPolicy: 2i64];
    let _: () = msg_send![app, finishLaunching];

    crate::os::screen::watch_displays();
    OVERLAY.start(AppKitSurface::open);
    observe_desktop();
    let _main_loop = crate::ax::main_thread::enter_appkit_main_loop();
    let _: () = msg_send![app, run];
}

/// Repaint when an app comes to the front, the user changes Space or the
/// displays change: each can cover, uncover or misplace a resting cursor. The
/// events arrive after the change, so no timer has to look for it.
unsafe fn observe_desktop() {
    use objc2_app_kit::{NSEvent, NSEventMask, NSWorkspace};
    use objc2_foundation::{NSNotification, NSNotificationCenter, NSOperationQueue, NSString};

    // A queue of its own, so the events need no running main run loop.
    let queue = NSOperationQueue::new();
    queue.setMaxConcurrentOperationCount(1);
    let observe = |center: &NSNotificationCenter, name: &str, changed: fn()| {
        let block = block2::RcBlock::new(move |_: NonNull<NSNotification>| changed());
        let token = center.addObserverForName_object_queue_usingBlock(
            Some(&NSString::from_str(name)),
            None,
            Some(&queue),
            &block,
        );
        // Observed for the rest of the process.
        std::mem::forget(token);
    };
    let workspace = NSWorkspace::sharedWorkspace().notificationCenter();
    observe(
        &workspace,
        "NSWorkspaceDidActivateApplicationNotification",
        on_application_activated,
    );
    observe(
        &workspace,
        "NSWorkspaceActiveSpaceDidChangeNotification",
        on_active_space_changed,
    );
    for &name in WORKSPACE_LIFECYCLE_INVALIDATION_NOTIFICATIONS {
        observe(&workspace, name, on_workspace_lifecycle_changed);
    }
    // Not CoreGraphics' own callback: AppKit places windows by its list of
    // screens, which is up to date only once it says so.
    observe(
        &NSNotificationCenter::defaultCenter(),
        "NSApplicationDidChangeScreenParametersNotification",
        || OVERLAY.displays_changed(),
    );
    observe(
        &workspace,
        "NSWorkspaceAccessibilityDisplayOptionsDidChangeNotification",
        || OVERLAY.displays_changed(),
    );
    std::mem::forget(queue);
    // Clicking an already-frontmost, already-focused window raises it above the
    // normal-level overlay without emitting AX or workspace notifications.
    // Advance `REPIN_EPOCH` without waking an idle overlay host.
    let mouse_down =
        NSEventMask::LeftMouseDown | NSEventMask::RightMouseDown | NSEventMask::OtherMouseDown;
    let block = block2::RcBlock::new(|_: NonNull<NSEvent>| {
        REPIN_EPOCH.fetch_add(1, Ordering::AcqRel);
    });
    if let Some(monitor) =
        NSEvent::addGlobalMonitorForEventsMatchingMask_handler(mouse_down, &block)
    {
        std::mem::forget(monitor);
    }
    mark_workspace_observers_installed_in(
        &WORKSPACE_OBSERVERS_INSTALLED,
        &SPACE_EPOCH,
        &WORKSPACE_EPOCH,
        &REPIN_EPOCH,
    );
}

/// Every display the overlay needs a window on, the main one first.
fn displays() -> Vec<Display> {
    crate::capture::displays::desktop()
        .into_iter()
        .map(|display| Display {
            x: display.frame.x,
            y: display.frame.y,
            width: display.frame.width,
            height: display.frame.height,
            scale: display.backing_scale(),
            pixels_per_unit: display.backing_scale(),
        })
        .collect()
}

/// "Reduce motion" in the accessibility settings.
fn reduce_motion() -> bool {
    unsafe {
        let workspace = objc2_app_kit::NSWorkspace::sharedWorkspace();
        msg_send![&*workspace, accessibilityDisplayShouldReduceMotion]
    }
}

/// `display` in AppKit's coordinates, where the main display is
/// `main_height` high.
fn appkit_frame(display: &Display, main_height: f64) -> NSRect {
    NSRect::new(
        NSPoint::new(display.x, main_height - display.y - display.height),
        NSSize::new(display.width, display.height),
    )
}

/// One display's window. AppKit objects are addresses, because the surface
/// lives on the host thread and only the main thread uses them.
struct Screen {
    display: Display,
    window: usize,
    /// The layer the cursors' layers are in.
    root: usize,
}

/// One cursor's layer on every screen.
struct CursorLayers {
    layers: Vec<usize>,
    /// The artwork they hold.
    serial: u64,
}

/// Observer, structural, and lifecycle epochs that must remain unchanged for a
/// confirmed overlay pin to stay valid without re-scanning
/// `CGWindowListCopyWindowInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StackEpochs {
    target_pid: u32,
    observer_generation: u64,
    windows_epoch: u64,
    focus_epoch: u64,
    space_epoch: u64,
    workspace_epoch: u64,
    repin_epoch: u64,
    display_generation: u64,
    surface_generation: u64,
    order_epoch: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ConfirmedStack {
    target_wid: u64,
    epochs: StackEpochs,
    confirmed_at: Instant,
}

fn sample_stack_epochs(
    target_pid: u32,
    surface_generation: u64,
    order_epoch: u64,
) -> Option<StackEpochs> {
    if target_pid == 0 || !WORKSPACE_OBSERVERS_INSTALLED.load(Ordering::Acquire) {
        return None;
    }
    // `active_primed_observer_generation` requires the attached `AXObserver`
    // for `target_pid` to register `AXWindowCreated`, `AXUIElementDestroyed`,
    // `AXFocusedWindowChanged`, `AXMainWindowChanged`, `AXWindowMiniaturized`,
    // `AXWindowDeminiaturized`, `AXSheetCreated`, `AXApplicationDeactivated`,
    // and menu notifications.
    let observer_generation = crate::events::active_primed_observer_generation(target_pid)?;
    let snap = cua_driver_core::desktop_state::desktop().snapshot();
    if !snap.connected {
        return None;
    }
    Some(StackEpochs {
        target_pid,
        observer_generation,
        windows_epoch: snap.windows_epoch,
        focus_epoch: snap.focus_epoch,
        space_epoch: SPACE_EPOCH.load(Ordering::Acquire),
        workspace_epoch: WORKSPACE_EPOCH.load(Ordering::Acquire),
        repin_epoch: REPIN_EPOCH.load(Ordering::Acquire),
        display_generation: crate::os::screen::display_changes(),
        surface_generation,
        order_epoch,
    })
}

/// Best-effort zero-IPC PID hint for a pinned window before querying
/// `CGWindowListCopyWindowInfo`. Uses the connected `DesktopState` focus
/// snapshot because `windows` keeps no cross-call description cache; subsequent
/// probes reuse `RestackState::last_target`, and misses or mismatches fail
/// closed against the live window-list owner.
fn hint_pid_for_window(window_id: u64) -> Option<u32> {
    hint_pid_from_snapshot(
        window_id,
        cua_driver_core::desktop_state::desktop().snapshot(),
    )
}

fn hint_pid_from_snapshot(
    window_id: u64,
    snap: cua_driver_core::desktop_state::DesktopSnapshot,
) -> Option<u32> {
    let wid = u32::try_from(window_id).ok().filter(|&id| id != 0)?;
    snap.connected
        .then_some(snap.focus)
        .flatten()
        .filter(|window| window.id == u64::from(wid) && window.pid != 0)
        .map(|window| window.pid)
}

/// Cursor `(session, pin)` entries ordered by most recent action first,
/// matching [`place`]'s tie-breaking.
fn stacking_order(tiles: &[Tile]) -> Vec<(SessionKey, Option<u64>)> {
    let mut indices: Vec<usize> = (0..tiles.len()).collect();
    indices.sort_by_key(|&i| std::cmp::Reverse(tiles[i].pose.acted));
    indices
        .into_iter()
        .map(|i| (tiles[i].session.clone(), tiles[i].pin))
        .collect()
}

struct RestackProbe<N, E, H, O, W, F, S> {
    now: N,
    sample_epochs: E,
    hint_pid: H,
    own_windows: O,
    fetch_windows: W,
    frontmost_pid: F,
    on_another_space: S,
}

#[derive(Default)]
struct RestackState {
    /// Stacking-priority order from the last restack check.
    order: Vec<(SessionKey, Option<u64>)>,
    /// When the last window-list lookup completed (not when it started).
    last_completed: Option<Instant>,
    /// Last resolved `(target_wid, target_pid)` for a direct `Above` pin so the
    /// next probe can sample `target_pid`'s observer state before IPC.
    last_target: Option<(u64, u32)>,
    /// Last direct `Above` placement confirmed in place by WindowServer while
    /// all tracked stacking epochs remain unchanged.
    confirmed: Option<ConfirmedStack>,
}

impl RestackState {
    fn reset(&mut self) {
        self.order.clear();
        self.last_completed = None;
        self.last_target = None;
        self.confirmed = None;
    }

    fn invalidate_confirmed(&mut self) {
        self.confirmed = None;
    }

    fn plan<N, E, H, O, W, F, S>(
        &mut self,
        tiles: &[Tile],
        shown: bool,
        elsewhere: &mut Vec<u64>,
        mut probe: RestackProbe<N, E, H, O, W, F, S>,
    ) -> Option<Place>
    where
        N: FnMut() -> Instant,
        E: FnMut(u32) -> Option<StackEpochs>,
        H: FnMut(u64) -> Option<u32>,
        O: FnOnce() -> Vec<u32>,
        W: FnOnce() -> Vec<WindowInfo>,
        F: FnOnce() -> Option<i32>,
        S: FnMut(u64) -> bool,
    {
        let order = stacking_order(tiles);
        let same_order = self.order == order;
        self.order = order;

        // Forgotten, unless it proves to hold still.
        let confirmed = self.confirmed.take();

        if tiles.is_empty() {
            elsewhere.clear();
            return None;
        }

        let primary_pin = self.order.first().and_then(|(_, pin)| *pin);
        let started = (probe.now)();

        if same_order {
            if let Some(confirmed) = confirmed.filter(|_| shown) {
                let within_ttl = started
                    .checked_duration_since(confirmed.confirmed_at)
                    .is_some_and(|age| age < CONFIRMED_STACK_TTL);
                if within_ttl
                    && primary_pin == Some(confirmed.target_wid)
                    && elsewhere.is_empty()
                    && (probe.sample_epochs)(confirmed.epochs.target_pid) == Some(confirmed.epochs)
                {
                    self.confirmed = Some(confirmed);
                    return None;
                }
            }
            if self
                .last_completed
                .is_some_and(|at| started.saturating_duration_since(at) < RESTACK_EVERY)
            {
                return None;
            }
        }

        // Sample the target pid's observer and structural epochs before issuing
        // WindowServer IPC so a transition or observer attach that lands
        // mid-fetch cannot record a stale confirmation afterward.
        let before_target_pid = primary_pin.and_then(|wid| {
            self.last_target
                .filter(|&(last_wid, _)| last_wid == wid)
                .map(|(_, pid)| pid)
                .or_else(|| (probe.hint_pid)(wid))
        });
        let epochs_before = before_target_pid.and_then(&mut probe.sample_epochs);

        let own = (probe.own_windows)();
        let windows = (probe.fetch_windows)();
        let others: Vec<WindowInfo> = windows
            .iter()
            .filter(|window| !own.contains(&window.window_id))
            .cloned()
            .collect();
        *elsewhere = tiles
            .iter()
            .filter_map(|tile| tile.pin)
            .filter(|pin| !in_stack(*pin, &others) && (probe.on_another_space)(*pin))
            .collect();
        let here: Vec<&Tile> = tiles
            .iter()
            .filter(|tile| !tile.pin.is_some_and(|pin| elsewhere.contains(&pin)))
            .collect();
        let desired = place(&here, (probe.frontmost_pid)(), &others);

        // Stamp cooldown after the WindowServer probe completes so a slow reply
        // (>= `RESTACK_EVERY`) never triggers back-to-back retries on the next
        // animation frame.
        self.last_completed = Some((probe.now)());

        // Only confirm direct `PinOrder::Above` pins for the primary requested
        // window: `PinOrder::Below` is anchored to an unwatched frontmost app,
        // and unpinned `Place::Front` has no watched target app.
        let resolved_target = match desired {
            Some(Place::Pinned(PinOrder::Above { target_wid, .. }))
                if target_wid != 0 && primary_pin == Some(target_wid) =>
            {
                others
                    .iter()
                    .find(|w| u64::from(w.window_id) == target_wid)
                    .and_then(|w| u32::try_from(w.pid).ok())
                    .filter(|&pid| pid != 0)
                    .map(|pid| (target_wid, pid))
            }
            _ => None,
        };
        self.last_target = resolved_target;

        match desired {
            Some(desired_place) if shown && in_place(desired_place, &own, &windows) => {
                if elsewhere.is_empty() {
                    if let Some((target_wid, target_pid)) = resolved_target {
                        let epochs_after = (epochs_before.is_some()
                            && before_target_pid == Some(target_pid))
                        .then(|| (probe.sample_epochs)(target_pid))
                        .flatten();
                        if let Some(epochs) =
                            epochs_after.filter(|after| Some(*after) == epochs_before)
                        {
                            self.confirmed = Some(ConfirmedStack {
                                target_wid,
                                epochs,
                                confirmed_at: started,
                            });
                        }
                    }
                }
                None
            }
            other => other,
        }
    }
}

struct AppKitSurface {
    screens: Vec<Screen>,
    /// The display reconfiguration the screens were made after.
    generation: u64,
    /// Incremented whenever the overlay windows are ordered in, ordered out, or rebuilt.
    order_epoch: u64,
    cursors: HashMap<SessionKey, CursorLayers>,
    /// The cursors as they were last drawn: session, place and artwork.
    drawn: Vec<(SessionKey, f64, f64, u64)>,
    /// The windows are on screen.
    shown: bool,
    /// Post-completion cooldown and observer-gated stack confirmation state.
    restack: RestackState,
    /// Pinned windows on a Space the user is not looking at. The overlay is on
    /// every Space, so it must not draw their cursors on this one.
    elsewhere: Vec<u64>,
}

impl AppKitSurface {
    fn open() -> Opened {
        let generation = crate::os::screen::display_changes();
        let displays = displays();
        if displays.is_empty() {
            return Err(OverlayUnavailableReason::NoDisplay);
        }
        let mut surface = Self {
            screens: Vec::new(),
            generation,
            order_epoch: 0,
            cursors: HashMap::new(),
            drawn: Vec::new(),
            shown: false,
            restack: RestackState::default(),
            elsewhere: Vec::new(),
        };
        on_appkit(|| unsafe { surface.rebuild(&displays) })
            .then(|| Box::new(surface) as Box<dyn OverlaySurface>)
            .ok_or(OverlayUnavailableReason::InitializationFailed)
    }

    /// Replace the windows. On failure the old ones stay.
    unsafe fn rebuild(&mut self, displays: &[Display]) -> bool {
        let main_height = displays.first().map_or(0.0, |main| main.height);
        let mut screens = Vec::new();
        let mut ids = Vec::new();
        for display in displays {
            let created = create_window(appkit_frame(display, main_height));
            let Some((window, root, id)) = created else {
                tracing::warn!("cursor overlay: AppKit created no window");
                for screen in &screens {
                    close(screen);
                }
                return false;
            };
            ids.push(id);
            screens.push(Screen {
                display: *display,
                window,
                root,
            });
        }
        *window_ids() = ids;
        for cursor in std::mem::take(&mut self.cursors).into_values() {
            remove(&cursor);
        }
        for screen in std::mem::replace(&mut self.screens, screens) {
            close(&screen);
        }
        self.shown = false;
        self.drawn.clear();
        self.elsewhere.clear();
        self.order_epoch = self.order_epoch.wrapping_add(1);
        self.restack.reset();
        true
    }

    /// The cursors whose window is not on another Space.
    fn here<'a>(&self, tiles: &'a [Tile]) -> Vec<&'a Tile> {
        let elsewhere = |tile: &Tile| tile.pin.is_some_and(|pin| self.elsewhere.contains(&pin));
        tiles.iter().filter(|tile| !elsewhere(tile)).collect()
    }

    /// Look at the other windows, and return where the overlay has to go.
    /// `None` when it is confirmed in place, there already, or within the
    /// post-completion restack cooldown.
    ///
    /// These lookups wait for the WindowServer. They run on the host thread,
    /// because activation and accessibility work is queued on the main one.
    fn restack(&mut self, tiles: &[Tile]) -> Option<Place> {
        let surface_generation = self.generation;
        let order_epoch = self.order_epoch;
        self.restack.plan(
            tiles,
            self.shown,
            &mut self.elsewhere,
            RestackProbe {
                now: Instant::now,
                sample_epochs: |target_pid| {
                    sample_stack_epochs(target_pid, surface_generation, order_epoch)
                },
                hint_pid: hint_pid_for_window,
                own_windows: overlay_window_ids,
                fetch_windows: crate::windows::visible_windows,
                frontmost_pid: crate::apps::frontmost_pid,
                on_another_space,
            },
        )
    }

    unsafe fn show(&mut self, tiles: &[&Tile], place: Option<Place>) {
        let _: () = msg_send![class!(CATransaction), begin];
        // Core Animation would otherwise animate every change on its own.
        let _: () = msg_send![class!(CATransaction), setDisableActions: true];
        self.draw(tiles);
        let _: () = msg_send![class!(CATransaction), commit];
        if tiles.is_empty() {
            self.order_out();
        } else if let Some(place) = place {
            self.order_in(place);
        }
    }

    /// Give every cursor's layers their pixels and place. A window clips what
    /// is not on its display.
    unsafe fn draw(&mut self, tiles: &[&Tile]) {
        self.cursors.retain(|session, cursor| {
            let kept = tiles.iter().any(|tile| tile.session == *session);
            if !kept {
                remove(cursor);
            }
            kept
        });
        for (depth, tile) in tiles.iter().enumerate() {
            let screens = &self.screens;
            let cursor = self
                .cursors
                .entry(tile.session.clone())
                .or_insert_with(|| CursorLayers {
                    layers: screens
                        .iter()
                        .map(|screen| add_layer(screen.root))
                        .collect(),
                    serial: 0,
                });
            let image = (cursor.serial != tile.serial)
                .then(|| cg_image(tile))
                .flatten();
            for (screen, layer) in screens.iter().zip(&cursor.layers) {
                let layer = *layer as *mut AnyObject;
                let root = screen.root as *mut AnyObject;
                let (x, y) = (tile.x - screen.display.x, tile.y - screen.display.y);
                let size = NSSize::new(
                    f64::from(tile.width) / tile.scale,
                    f64::from(tile.height) / tile.scale,
                );
                let flipped: bool = msg_send![root, isGeometryFlipped];
                let bounds: NSRect = msg_send![root, bounds];
                let y = if flipped {
                    y
                } else {
                    bounds.size.height - y - size.height
                };
                let _: () = msg_send![layer, setFrame: NSRect::new(NSPoint::new(x, y), size)];
                let _: () = msg_send![layer, setZPosition: depth as f64];
                if let Some(image) = &image {
                    let _: () = msg_send![layer, setContentsScale: tile.scale];
                    // A CGImage is an Objective-C object to `setContents:`.
                    let contents = image.0.as_ptr().cast::<AnyObject>();
                    let _: () = msg_send![layer, setContents: contents];
                }
            }
            if image.is_some() {
                cursor.serial = tile.serial;
            }
        }
    }

    unsafe fn order_in(&mut self, place: Place) {
        for screen in &self.screens {
            let window = screen.window as *mut AnyObject;
            let raise = match place {
                Place::Front => true,
                Place::Pinned(PinOrder::Above {
                    target_wid,
                    raise_front,
                }) => {
                    let _: () = msg_send![
                        window,
                        orderWindow: NS_WINDOW_ABOVE relativeTo: target_wid as i64
                    ];
                    // macOS 26 can leave a transparent window behind another
                    // process's frontmost window despite the order above. This
                    // does not activate the driver.
                    raise_front
                }
                Place::Pinned(PinOrder::Below { anchor_wid }) => {
                    let _: () = msg_send![
                        window,
                        orderWindow: NS_WINDOW_BELOW relativeTo: anchor_wid as i64
                    ];
                    false
                }
            };
            if raise {
                let _: () = msg_send![window, orderFrontRegardless];
            }
        }
        self.shown = true;
        self.order_epoch = self.order_epoch.wrapping_add(1);
        self.restack.invalidate_confirmed();
    }

    unsafe fn order_out(&mut self) {
        if std::mem::take(&mut self.shown) {
            self.order_epoch = self.order_epoch.wrapping_add(1);
            self.restack.invalidate_confirmed();
            for screen in &self.screens {
                let window = screen.window as *mut AnyObject;
                let _: () = msg_send![window, orderOut: std::ptr::null::<AnyObject>()];
            }
        }
    }
}

impl OverlaySurface for AppKitSurface {
    fn sync_displays(&mut self) -> Result<Vec<Display>, SurfaceLost> {
        let generation = crate::os::screen::display_changes();
        let current = displays();
        let known = |surface: &Self| {
            surface
                .screens
                .iter()
                .map(|s| s.display)
                .collect::<Vec<_>>()
        };
        // AppKit moves the windows of a display that goes away, also when it
        // is back before anyone looks. A display that wakes up or changes its
        // mode is briefly not listed.
        let changed = generation != self.generation || current != known(self);
        if changed && !current.is_empty() && on_appkit(|| unsafe { self.rebuild(&current) }) {
            self.generation = generation;
        }
        Ok(known(self))
    }

    fn prefers_reduced_motion(&self) -> bool {
        reduce_motion()
    }

    fn present(&mut self, tiles: &[Tile]) -> Result<(), SurfaceLost> {
        let place = self.restack(tiles);
        let here = self.here(tiles);
        let drawn: Vec<_> = here
            .iter()
            .map(|tile| (tile.session.clone(), tile.x, tile.y, tile.serial))
            .collect();
        // A look at the other windows seldom finds anything to do.
        if place.is_some() || drawn != self.drawn {
            on_appkit(|| unsafe { self.show(&here, place) });
            self.drawn = drawn;
        }
        Ok(())
    }

    fn excluded_window_ids(&self) -> Vec<u64> {
        window_ids().iter().copied().map(u64::from).collect()
    }
}

/// On every Space and beside full-screen windows, still while Spaces slide,
/// and not in the window cycle.
///
/// This decides which Spaces a window is on. `orderWindow:relativeTo:` orders
/// it among the windows of its level there, and a full-screen window has the
/// normal level too, so pins need no higher level on a full-screen Space.
///
/// `NSWindowStyleMaskNonactivatingPanel` would add nothing: it keeps a click on
/// a panel from activating its app, and this app never activates and its
/// overlay takes no clicks.
fn collection_behavior() -> NSWindowCollectionBehavior {
    NSWindowCollectionBehavior::CanJoinAllSpaces
        | NSWindowCollectionBehavior::Stationary
        | NSWindowCollectionBehavior::IgnoresCycle
        | NSWindowCollectionBehavior::FullScreenAuxiliary
}

/// A borderless window that lets every click through and never takes focus.
/// Returns it, its layer and its WindowServer id.
unsafe fn create_window(frame: NSRect) -> Option<(usize, usize, u32)> {
    let window: *mut AnyObject = msg_send![class!(NSWindow), alloc];
    let window: *mut AnyObject = msg_send![window,
        initWithContentRect: frame
        styleMask: 0u64 // NSWindowStyleMaskBorderless
        backing: 2u64 // NSBackingStoreBuffered
        defer: false
    ];
    if window.is_null() {
        return None;
    }
    let clear: *mut AnyObject = msg_send![class!(NSColor), clearColor];
    let _: () = msg_send![window, setOpaque: false];
    let _: () = msg_send![window, setBackgroundColor: clear];
    let _: () = msg_send![window, setHasShadow: false];
    let _: () = msg_send![window, setIgnoresMouseEvents: true];
    // NSWindowSharingReadOnly. Recordings must show the cursor, and macOS 15
    // ignores NSWindowSharingNone for ScreenCaptureKit anyway. The driver's own
    // captures leave these windows out by id.
    let _: () = msg_send![window, setSharingType: 1u64];
    // NSNormalWindowLevel, see the module's documentation.
    let _: () = msg_send![window, setLevel: 0i64];
    let _: () = msg_send![window, setCollectionBehavior: collection_behavior()];
    let _: () = msg_send![window, setReleasedWhenClosed: false];
    let _: () = msg_send![window, setHidesOnDeactivate: false];
    let view: *mut AnyObject = msg_send![window, contentView];
    let _: () = msg_send![view, setWantsLayer: true];
    let root: *mut AnyObject = msg_send![view, layer];
    let number: isize = msg_send![window, windowNumber];
    Some((window as usize, root as usize, u32::try_from(number).ok()?))
}

unsafe fn close(screen: &Screen) {
    let window = screen.window as *mut AnyObject;
    let _: () = msg_send![window, orderOut: std::ptr::null::<AnyObject>()];
    let _: () = msg_send![window, close];
    let _: () = msg_send![window, release];
}

unsafe fn add_layer(root: usize) -> usize {
    let layer: *mut AnyObject = msg_send![class!(CALayer), new];
    let _: () = msg_send![root as *mut AnyObject, addSublayer: layer];
    layer as usize
}

unsafe fn remove(cursor: &CursorLayers) {
    for layer in &cursor.layers {
        let layer = *layer as *mut AnyObject;
        let _: () = msg_send![layer, removeFromSuperlayer];
        let _: () = msg_send![layer, release];
    }
}

/// Run `work` on the main thread and wait for it.
fn on_appkit<T: Send, F: FnOnce() -> T + Send>(work: F) -> T {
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

/// Where the overlay windows go among the other windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// In front of every normal window.
    Front,
    Pinned(PinOrder),
}

/// The place of the cursor that acted last, or of the latest one whose pinned
/// window is on screen. AppKit puts a window that is ordered relative to an
/// unknown one in front of everything, so `None` keeps the current order.
fn place(tiles: &[&Tile], frontmost: Option<i32>, windows: &[WindowInfo]) -> Option<Place> {
    let mut latest = tiles.to_vec();
    latest.sort_by_key(|tile| std::cmp::Reverse(tile.pose.acted));
    latest.into_iter().find_map(|tile| match tile.pin {
        None => Some(Place::Front),
        Some(pin) => plan_pin_order(pin, frontmost, windows).map(Place::Pinned),
    })
}

fn in_stack(window: u64, windows: &[WindowInfo]) -> bool {
    windows
        .iter()
        .any(|other| u64::from(other.window_id) == window && other.is_on_screen)
}

/// Whether the overlay's windows are where `place` puts them already.
fn in_place(place: Place, own: &[u32], windows: &[WindowInfo]) -> bool {
    let height = |id: u64| {
        let window = windows.iter().find(|w| u64::from(w.window_id) == id)?;
        window.z_index.filter(|_| window.is_on_screen)
    };
    let ours: Option<Vec<usize>> = own.iter().map(|id| height(u64::from(*id))).collect();
    let ours = ours.unwrap_or_default();
    let (Some(&lowest), Some(&highest)) = (ours.iter().min(), ours.iter().max()) else {
        return false;
    };
    let others_between = |low: usize, high: usize| {
        windows.iter().any(|window| {
            !own.contains(&window.window_id) && window.z_index.is_some_and(|z| low < z && z < high)
        })
    };
    match place {
        Place::Front => !others_between(lowest, usize::MAX),
        Place::Pinned(PinOrder::Above { target_wid, .. }) => height(target_wid)
            .is_some_and(|target| target < lowest && !others_between(target, highest)),
        Place::Pinned(PinOrder::Below { anchor_wid }) => height(anchor_wid)
            .is_some_and(|anchor| highest < anchor && !others_between(lowest, anchor)),
    }
}

fn on_another_space(window: u64) -> bool {
    let space = u32::try_from(window)
        .ok()
        .and_then(crate::windows::window_on_current_space_by_id);
    space == Some(false)
}

/// Whether nothing covers the pinned window of the frontmost app. NSWorkspace can report that app
/// active while its window stays behind another app's (a background click's prologue does that), so
/// the live stack decides whether a raised overlay would paint over a window in between.
fn target_is_frontmost_visible_window(
    target_wid: u64,
    frontmost_pid: Option<i32>,
    windows: &[crate::windows::WindowInfo],
) -> bool {
    let shown = windows
        .iter()
        .filter(|window| window.is_on_screen && window.layer == 0);
    let mut shown: Vec<_> = shown.collect();
    shown.sort_by_key(|window| std::cmp::Reverse(window.z_index));
    let shown = shown
        .iter()
        .map(|window| (window.window_id, window.pid, &window.bounds));
    u32::try_from(target_wid)
        .ok()
        .zip(frontmost_pid)
        .is_some_and(|(target, front)| crate::windows::is_front_window(shown, target, front))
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

/// Owned, retained `CGImageRef`.
struct RetainedCgImage(NonNull<c_void>);

// SAFETY: CoreGraphics documents `CGImage` as immutable and its reference
// counting (`CGImageRetain` / `CGImageRelease`) as thread-safe.
unsafe impl Send for RetainedCgImage {}
unsafe impl Sync for RetainedCgImage {}

impl Drop for RetainedCgImage {
    fn drop(&mut self) {
        extern "C" {
            fn CGImageRelease(image: *mut c_void);
        }
        unsafe { CGImageRelease(self.0.as_ptr()) };
    }
}

/// `tile`'s premultiplied RGBA pixels as an image that shares them.
fn cg_image(tile: &Tile) -> Option<RetainedCgImage> {
    // kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big: R, G, B, A in
    // memory order.
    const BITMAP_INFO: u32 = 0x0001 | 0x4000;

    extern "C" {
        fn CGColorSpaceCreateDeviceRGB() -> *mut c_void;
        fn CGColorSpaceRelease(space: *mut c_void);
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
    unsafe extern "C" fn release_pixels(info: *mut c_void, _: *const c_void, _: usize) {
        drop(Arc::from_raw(info.cast::<Vec<u8>>()));
    }

    let (width, height) = (tile.width as usize, tile.height as usize);
    if tile.pixels.is_empty() || tile.pixels.len() != width * height * 4 {
        return None;
    }
    // SAFETY: the provider owns one reference to the pixels until it calls
    // `release_pixels`, and nothing writes to them.
    unsafe {
        let pixels = tile.pixels.as_ptr();
        let info = Arc::into_raw(Arc::clone(&tile.pixels))
            .cast_mut()
            .cast::<c_void>();
        let provider = CGDataProviderCreateWithData(
            info,
            pixels.cast::<c_void>(),
            tile.pixels.len(),
            Some(release_pixels),
        );
        if provider.is_null() {
            drop(Arc::from_raw(info.cast::<Vec<u8>>()));
            return None;
        }
        let space = CGColorSpaceCreateDeviceRGB();
        let image = CGImageCreate(
            width,
            height,
            8,
            32,
            width * 4,
            space,
            BITMAP_INFO,
            provider,
            std::ptr::null(),
            false,
            0, // kCGRenderingIntentDefault
        );
        CGColorSpaceRelease(space);
        CGDataProviderRelease(provider);
        NonNull::new(image).map(RetainedCgImage)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cursor_overlay::Pose;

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

    fn tile(session: &str, pin: Option<u64>, acted: u64) -> Tile {
        Tile {
            session: session.to_owned(),
            x: 0.0,
            y: 0.0,
            width: 2,
            height: 1,
            scale: 1.0,
            pixels: Arc::new(vec![255; 8]),
            serial: 1,
            pin,
            pose: Pose {
                at: (0.0, 0.0),
                target: (0.0, 0.0),
                fill: [0; 3],
                label: None,
                clicks: 0,
                acted,
            },
        }
    }

    /// A 1728x1117 @2x main display below a 5120x1440 @1x one at
    /// (-4333, -1440): each window must be where `NSScreen` reports its own
    /// display, not at the main display's origin with the other one's size.
    #[test]
    fn a_display_keeps_its_own_appkit_frame() {
        let frame = |x, y, width, height| {
            let display = Display {
                x,
                y,
                width,
                height,
                scale: 1.0,
                pixels_per_unit: 1.0,
            };
            let frame = appkit_frame(&display, 1117.0);
            let (origin, size) = (frame.origin, frame.size);
            (origin.x, origin.y, size.width, size.height)
        };
        assert_eq!(frame(0.0, 0.0, 1728.0, 1117.0), (0.0, 0.0, 1728.0, 1117.0));
        assert_eq!(
            frame(-4333.0, -1440.0, 5120.0, 1440.0),
            (-4333.0, 1117.0, 5120.0, 1440.0)
        );
    }

    /// What `defaults` says; no value means that it was never turned on.
    #[test]
    fn reduce_motion_is_the_systems_own_setting() {
        let read = std::process::Command::new("/usr/bin/defaults")
            .args(["read", "com.apple.Accessibility", "ReduceMotionEnabled"])
            .output()
            .unwrap();
        let on = String::from_utf8_lossy(&read.stdout).trim() == "1";
        assert_eq!(reduce_motion(), on);
    }

    #[test]
    fn the_overlay_joins_every_space_and_full_screen_windows() {
        // CanJoinAllSpaces, Stationary, IgnoresCycle and FullScreenAuxiliary.
        assert_eq!(collection_behavior().0, 1 | 1 << 4 | 1 << 6 | 1 << 8);
    }

    #[test]
    fn the_latest_cursor_with_a_window_on_screen_places_the_overlay() {
        let windows = [window(10, 100, 10), window(11, 200, 20)];
        let above = |target_wid| {
            Some(Place::Pinned(PinOrder::Above {
                target_wid,
                raise_front: false,
            }))
        };
        let (first, second) = (tile("first", Some(10), 1), tile("second", Some(11), 2));
        assert_eq!(place(&[&second, &first], None, &windows), above(11));
        // The latest one's window closed.
        let gone = tile("gone", Some(99), 3);
        assert_eq!(place(&[&first, &gone], None, &windows), above(10));
        assert_eq!(place(&[&gone], None, &windows), None);
        let free = tile("free", None, 4);
        assert_eq!(place(&[&free, &second], None, &windows), Some(Place::Front));
    }

    #[test]
    fn an_overlay_that_is_in_place_is_not_ordered_again() {
        let above = |target_wid, raise_front| {
            Place::Pinned(PinOrder::Above {
                target_wid,
                raise_front,
            })
        };
        let below = |anchor_wid| Place::Pinned(PinOrder::Below { anchor_wid });
        // Bottom to top: 10, the overlay's 1 and 2, then 11.
        let windows = [
            window(10, 100, 10),
            window(1, 7, 11),
            window(2, 7, 12),
            window(11, 200, 13),
        ];
        let own = [1, 2];
        assert!(in_place(above(10, false), &own, &windows));
        assert!(in_place(below(11), &own, &windows));
        assert!(!in_place(above(11, true), &own, &windows));
        assert!(!in_place(below(10), &own, &windows));
        assert!(!in_place(Place::Front, &own, &windows));
        assert!(in_place(Place::Front, &own, &windows[..3]));
        // Another window came between them.
        let mut covered = windows.to_vec();
        covered[2].z_index = Some(14);
        assert!(!in_place(above(10, false), &own, &covered));
        // A window of the overlay is not on screen, or there is none.
        assert!(!in_place(above(10, false), &own, &windows[..2]));
        assert!(!in_place(above(10, false), &[], &windows));
        assert!(!in_place(above(99, false), &own, &windows));
    }

    #[test]
    fn another_app_in_front_forgets_the_old_one_and_repins() {
        let (cached, repins) = (crate::apps::frontmost_pid_cache_generation(), REPINS.get());
        windows_changed();
        assert!(crate::apps::frontmost_pid_cache_generation() > cached);
        assert_eq!(REPINS.get(), repins + 1);
    }

    #[test]
    fn an_image_shares_the_tiles_pixels_and_gives_them_back() {
        extern "C" {
            fn CGImageGetWidth(image: *mut c_void) -> usize;
            fn CGImageGetHeight(image: *mut c_void) -> usize;
        }
        let tile = tile("image", None, 0);
        let image = cg_image(&tile).unwrap();
        let size = unsafe {
            (
                CGImageGetWidth(image.0.as_ptr()),
                CGImageGetHeight(image.0.as_ptr()),
            )
        };
        assert_eq!(size, (2, 1));
        assert_eq!(Arc::strong_count(&tile.pixels), 2);
        drop(image);
        assert_eq!(Arc::strong_count(&tile.pixels), 1);
        let short = Tile { width: 3, ..tile };
        assert!(cg_image(&short).is_none());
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

        // So does another visible window belonging to the active target app,
        // unless it is a helper of one point.
        let mut helper = window(12, target_pid, 40);
        (helper.bounds.width, helper.bounds.height) = (1.0, 1.0);
        windows.push(helper);
        assert!(target_is_frontmost_visible_window(
            10,
            Some(target_pid),
            &windows,
        ));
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

    fn base_epochs() -> StackEpochs {
        StackEpochs {
            target_pid: 100,
            observer_generation: 7,
            windows_epoch: 1,
            focus_epoch: 2,
            space_epoch: 3,
            workspace_epoch: 4,
            repin_epoch: 5,
            display_generation: 6,
            surface_generation: 8,
            order_epoch: 9,
        }
    }

    #[test]
    fn slow_window_list_fetch_respects_post_completion_cooldown() {
        use std::cell::Cell;

        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let fetches = Cell::new(0usize);
        let tiles = [tile("s", Some(10), 1)];
        let mut state = RestackState::default();
        let mut elsewhere = Vec::new();

        let mut run = |shown: bool, fetch_latency: Duration| {
            state.plan(
                &tiles,
                shown,
                &mut elsewhere,
                RestackProbe {
                    now: || clock.get(),
                    sample_epochs: |_| None,
                    hint_pid: |_| Some(100),
                    own_windows: || vec![1],
                    fetch_windows: || {
                        fetches.set(fetches.get() + 1);
                        clock.set(clock.get() + fetch_latency);
                        vec![window(10, 100, 10), window(1, 7, 11)]
                    },
                    frontmost_pid: || Some(100),
                    on_another_space: |_| false,
                },
            )
        };

        // Initial fetch starts at t0 and stalls in WindowServer for 150 ms
        // (>= RESTACK_EVERY = 100 ms), completing at t0 + 150 ms.
        let slow = RESTACK_EVERY + Duration::from_millis(50);
        assert!(run(false, slow).is_some());
        assert_eq!(fetches.get(), 1);
        assert_eq!(clock.get(), t0 + slow);

        // Immediately following 16 ms animation frame and every tick before
        // `completed + RESTACK_EVERY` must not re-trigger WindowServer IPC.
        clock.set(t0 + slow + Duration::from_millis(16));
        assert_eq!(run(true, slow), None);
        clock.set(t0 + slow + RESTACK_EVERY - Duration::from_millis(1));
        assert_eq!(run(true, slow), None);
        assert_eq!(fetches.get(), 1);

        // Once the full cooldown elapses after completion, the next fetch runs.
        clock.set(t0 + slow + RESTACK_EVERY);
        assert_eq!(run(true, Duration::from_millis(1)), None);
        assert_eq!(fetches.get(), 2);
    }

    #[test]
    fn confirmed_pin_skips_window_list_ipcs_until_epoch_change_or_ttl() {
        use std::cell::Cell;

        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let fetches = Cell::new(0usize);
        let epochs = Cell::new(Some(base_epochs()));
        let tiles = [tile("s", Some(10), 1)];
        let mut state = RestackState::default();
        let mut elsewhere = Vec::new();

        let run = |state: &mut RestackState, elsewhere: &mut Vec<u64>, tiles: &[Tile]| {
            state.plan(
                tiles,
                true,
                elsewhere,
                RestackProbe {
                    now: || clock.get(),
                    sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                    hint_pid: |wid| (wid == 10).then_some(100),
                    own_windows: || vec![1],
                    fetch_windows: || {
                        fetches.set(fetches.get() + 1);
                        vec![window(10, 100, 10), window(1, 7, 11)]
                    },
                    frontmost_pid: || Some(100),
                    on_another_space: |_| false,
                },
            )
        };

        // First shown in-place check confirms the pin in one IPC.
        assert_eq!(run(&mut state, &mut elsewhere, &tiles), None);
        assert_eq!(fetches.get(), 1);

        // Repeated 16 ms animation frames and 200 ms restack ticks well past
        // RESTACK_EVERY (even as `acted` increments for the same cursor) issue
        // zero additional window-list IPCs while epochs are unchanged.
        for step in 1..=20u64 {
            clock.set(clock.get() + Duration::from_millis(if step <= 15 { 16 } else { 200 }));
            let moved = [tile("s", Some(10), step)];
            assert_eq!(run(&mut state, &mut elsewhere, &moved), None);
        }
        assert_eq!(fetches.get(), 1);

        // Every single epoch field bump invalidates confirmation and triggers a
        // clean re-verification once past the post-completion cooldown.
        let mut current = base_epochs();
        let bumps: [fn(&mut StackEpochs); 10] = [
            |e| e.observer_generation += 1,
            |e| e.windows_epoch += 1,
            |e| e.focus_epoch += 1,
            |e| e.space_epoch += 1,
            |e| e.workspace_epoch += 1,
            |e| e.repin_epoch += 1,
            |e| e.display_generation += 1,
            |e| e.surface_generation += 1,
            |e| e.order_epoch += 1,
            |e| e.target_pid += 1,
        ];
        for (idx, bump) in bumps.into_iter().enumerate() {
            let before = fetches.get();
            bump(&mut current);
            epochs.set(Some(current));
            clock.set(clock.get() + RESTACK_EVERY);
            assert_eq!(run(&mut state, &mut elsewhere, &tiles), None);
            assert_eq!(fetches.get(), before + 1, "bump index {idx}");
            if current.target_pid != 100 {
                // Restore matching target pid and confirm again for TTL check.
                current.target_pid = 100;
                epochs.set(Some(current));
                clock.set(clock.get() + RESTACK_EVERY);
                assert_eq!(run(&mut state, &mut elsewhere, &tiles), None);
            }
        }

        // Disconnected observer (`None`) invalidates confirmation and re-checks.
        let before = fetches.get();
        epochs.set(None);
        clock.set(clock.get() + RESTACK_EVERY);
        assert_eq!(run(&mut state, &mut elsewhere, &tiles), None);
        assert_eq!(fetches.get(), before + 1);

        // Reconnect and confirm again; verify TTL boundary.
        epochs.set(Some(current));
        let confirmed_at = clock.get() + RESTACK_EVERY;
        clock.set(confirmed_at);
        let before = fetches.get();
        assert_eq!(run(&mut state, &mut elsewhere, &tiles), None);
        assert_eq!(fetches.get(), before + 1);

        clock.set(confirmed_at + CONFIRMED_STACK_TTL - Duration::from_millis(1));
        assert_eq!(run(&mut state, &mut elsewhere, &tiles), None);
        assert_eq!(fetches.get(), before + 1);

        clock.set(confirmed_at + CONFIRMED_STACK_TTL);
        assert_eq!(run(&mut state, &mut elsewhere, &tiles), None);
        assert_eq!(fetches.get(), before + 2);

        // An epoch bump *within* `RESTACK_EVERY` clears confirmation without
        // storming, then re-verifies and returns `Some(Place)` when covered.
        current.repin_epoch += 1;
        epochs.set(Some(current));
        let bumped_at = clock.get() + Duration::from_millis(16);
        clock.set(bumped_at);
        let before = fetches.get();
        assert_eq!(run(&mut state, &mut elsewhere, &tiles), None);
        assert!(state.confirmed.is_none());
        assert_eq!(fetches.get(), before);

        clock.set(confirmed_at + CONFIRMED_STACK_TTL + RESTACK_EVERY);
        let covered = state.plan(
            &tiles,
            true,
            &mut elsewhere,
            RestackProbe {
                now: || clock.get(),
                sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                hint_pid: |_| Some(100),
                own_windows: || vec![1],
                fetch_windows: || {
                    fetches.set(fetches.get() + 1);
                    // Another window (20) slipped between target (10) and overlay (1).
                    vec![window(10, 100, 10), window(20, 200, 11), window(1, 7, 12)]
                },
                frontmost_pid: || Some(200),
                on_another_space: |_| false,
            },
        );
        assert_eq!(
            covered,
            Some(Place::Pinned(PinOrder::Above {
                target_wid: 10,
                raise_front: false,
            }))
        );
        assert!(state.confirmed.is_none());
        assert_eq!(fetches.get(), before + 1);
    }

    #[test]
    fn unconfirmed_mid_fetch_and_priority_changes_fail_closed() {
        use std::cell::Cell;

        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let fetches = Cell::new(0usize);
        let epochs = Cell::new(Some(base_epochs()));
        let bump_mid_fetch = Cell::new(false);
        let mut state = RestackState::default();
        let mut elsewhere = Vec::new();
        let single = [tile("a", Some(10), 1)];

        // 0. `shown == false` never confirms, even if `in_place` is true and
        //    observer epochs match; a subsequent fetch with a missing target
        //    still obeys the post-completion `RESTACK_EVERY` cooldown.
        assert!(state
            .plan(
                &single,
                false,
                &mut elsewhere,
                RestackProbe {
                    now: || clock.get(),
                    sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                    hint_pid: |_| Some(100),
                    own_windows: || vec![1],
                    fetch_windows: || {
                        fetches.set(fetches.get() + 1);
                        vec![window(10, 100, 10), window(1, 7, 11)]
                    },
                    frontmost_pid: || Some(100),
                    on_another_space: |_| false,
                },
            )
            .is_some());
        assert!(state.confirmed.is_none());
        let before = fetches.get();
        clock.set(clock.get() + Duration::from_millis(16));
        assert_eq!(
            state.plan(
                &single,
                false,
                &mut elsewhere,
                RestackProbe {
                    now: || clock.get(),
                    sample_epochs: |_| None,
                    hint_pid: |_| None,
                    own_windows: || vec![1],
                    fetch_windows: || {
                        fetches.set(fetches.get() + 1);
                        Vec::new()
                    },
                    frontmost_pid: || None,
                    on_another_space: |_| false,
                },
            ),
            None
        );
        assert_eq!(fetches.get(), before);
        state.reset();

        // 1. Mid-fetch epoch bump must not confirm the pin.
        bump_mid_fetch.set(true);
        state.plan(
            &single,
            true,
            &mut elsewhere,
            RestackProbe {
                now: || clock.get(),
                sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                hint_pid: |_| Some(100),
                own_windows: || vec![1],
                fetch_windows: || {
                    fetches.set(fetches.get() + 1);
                    if bump_mid_fetch.replace(false) {
                        let mut next = epochs.get().unwrap();
                        next.windows_epoch += 1;
                        epochs.set(Some(next));
                    }
                    vec![window(10, 100, 10), window(1, 7, 11)]
                },
                frontmost_pid: || Some(100),
                on_another_space: |_| false,
            },
        );
        assert!(state.confirmed.is_none());

        // 2. Without a pre-fetch pid hint on a fresh state, first fetch does not
        //    confirm, records `last_target`, and the second fetch confirms.
        state.reset();
        clock.set(clock.get() + RESTACK_EVERY);
        state.plan(
            &single,
            true,
            &mut elsewhere,
            RestackProbe {
                now: || clock.get(),
                sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                hint_pid: |_| None,
                own_windows: || vec![1],
                fetch_windows: || {
                    fetches.set(fetches.get() + 1);
                    vec![window(10, 100, 10), window(1, 7, 11)]
                },
                frontmost_pid: || Some(100),
                on_another_space: |_| false,
            },
        );
        assert!(state.confirmed.is_none());
        clock.set(clock.get() + RESTACK_EVERY);
        state.plan(
            &single,
            true,
            &mut elsewhere,
            RestackProbe {
                now: || clock.get(),
                sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                hint_pid: |_| None,
                own_windows: || vec![1],
                fetch_windows: || {
                    fetches.set(fetches.get() + 1);
                    vec![window(10, 100, 10), window(1, 7, 11)]
                },
                frontmost_pid: || Some(100),
                on_another_space: |_| false,
            },
        );
        assert!(state.confirmed.is_some());

        // 3. `PinOrder::Below` and unpinned `Place::Front` never confirm.
        state.reset();
        state.plan(
            &single,
            true,
            &mut elsewhere,
            RestackProbe {
                now: || clock.get(),
                sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                hint_pid: |_| Some(100),
                own_windows: || vec![1],
                fetch_windows: || vec![window(11, 200, 20), window(1, 7, 19), window(10, 100, 30)],
                frontmost_pid: || Some(200),
                on_another_space: |_| false,
            },
        );
        assert!(state.confirmed.is_none());

        state.reset();
        let unpinned = [tile("a", None, 1)];
        state.plan(
            &unpinned,
            true,
            &mut elsewhere,
            RestackProbe {
                now: || clock.get(),
                sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                hint_pid: |_| Some(100),
                own_windows: || vec![1],
                fetch_windows: || vec![window(10, 100, 10), window(1, 7, 11)],
                frontmost_pid: || Some(100),
                on_another_space: |_| false,
            },
        );
        assert!(state.confirmed.is_none());

        // 4. Non-empty `elsewhere` does not confirm, and empty tiles clear it.
        state.reset();
        let pair = [tile("a", Some(10), 2), tile("b", Some(20), 1)];
        state.plan(
            &pair,
            true,
            &mut elsewhere,
            RestackProbe {
                now: || clock.get(),
                sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                hint_pid: |_| Some(100),
                own_windows: || vec![1],
                fetch_windows: || vec![window(10, 100, 10), window(1, 7, 11)],
                frontmost_pid: || Some(100),
                on_another_space: |wid| wid == 20,
            },
        );
        assert_eq!(elsewhere, vec![20]);
        assert!(state.confirmed.is_none());

        // 5. Empty tiles clear both `elsewhere` and `confirmed`.
        state.confirmed = Some(ConfirmedStack {
            target_wid: 10,
            epochs: base_epochs(),
            confirmed_at: clock.get(),
        });
        assert_eq!(
            state.plan(
                &[],
                false,
                &mut elsewhere,
                RestackProbe {
                    now: || clock.get(),
                    sample_epochs: |_| None,
                    hint_pid: |_| None,
                    own_windows: || vec![1],
                    fetch_windows: || panic!("empty tiles must not fetch windows"),
                    frontmost_pid: || None,
                    on_another_space: |_| false,
                },
            ),
            None
        );
        assert!(elsewhere.is_empty());
        assert!(state.confirmed.is_none());

        // 6. When two cursors flip `acted` priority, restack re-fetches even
        //    within `RESTACK_EVERY`.
        let pair_a_first = [tile("a", Some(10), 2), tile("b", Some(20), 1)];
        let pair_b_first = [tile("a", Some(10), 2), tile("b", Some(20), 3)];
        let before = fetches.get();
        state.plan(
            &pair_a_first,
            true,
            &mut elsewhere,
            RestackProbe {
                now: || clock.get(),
                sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                hint_pid: |_| Some(100),
                own_windows: || vec![1],
                fetch_windows: || {
                    fetches.set(fetches.get() + 1);
                    vec![window(10, 100, 10), window(1, 7, 11), window(20, 200, 20)]
                },
                frontmost_pid: || Some(100),
                on_another_space: |_| false,
            },
        );
        assert_eq!(fetches.get(), before + 1);
        clock.set(clock.get() + Duration::from_millis(16));
        state.plan(
            &pair_b_first,
            true,
            &mut elsewhere,
            RestackProbe {
                now: || clock.get(),
                sample_epochs: |pid| epochs.get().filter(|e| e.target_pid == pid),
                hint_pid: |_| Some(200),
                own_windows: || vec![1],
                fetch_windows: || {
                    fetches.set(fetches.get() + 1);
                    vec![window(10, 100, 10), window(20, 200, 20), window(1, 7, 21)]
                },
                frontmost_pid: || Some(200),
                on_another_space: |_| false,
            },
        );
        assert_eq!(fetches.get(), before + 2);
    }

    #[test]
    fn workspace_callbacks_and_startup_install_advance_stack_epochs() {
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

        let ws0 = WORKSPACE_EPOCH.load(Ordering::Acquire);
        let rep0 = REPIN_EPOCH.load(Ordering::Acquire);
        on_application_activated();
        assert!(WORKSPACE_EPOCH.load(Ordering::Acquire) > ws0);
        assert!(REPIN_EPOCH.load(Ordering::Acquire) > rep0);

        let sp0 = SPACE_EPOCH.load(Ordering::Acquire);
        let rep1 = REPIN_EPOCH.load(Ordering::Acquire);
        on_active_space_changed();
        assert!(SPACE_EPOCH.load(Ordering::Acquire) > sp0);
        assert!(REPIN_EPOCH.load(Ordering::Acquire) > rep1);

        // Lifecycle notifications invalidate `frontmost_pid_cache` and bump
        // `WORKSPACE_EPOCH` without waking an idle overlay host.
        let ws1 = WORKSPACE_EPOCH.load(Ordering::Acquire);
        let fg0 = crate::apps::frontmost_pid_cache_generation();
        let repins0 = REPINS.get();
        on_workspace_lifecycle_changed();
        assert!(WORKSPACE_EPOCH.load(Ordering::Acquire) > ws1);
        assert!(crate::apps::frontmost_pid_cache_generation() > fg0);
        assert_eq!(REPINS.get(), repins0);

        let installed = AtomicBool::new(false);
        let sp = AtomicU64::new(0);
        let ws = AtomicU64::new(0);
        let rep = AtomicU64::new(0);
        mark_workspace_observers_installed_in(&installed, &sp, &ws, &rep);
        assert!(installed.load(Ordering::Acquire));
        assert_eq!(sp.load(Ordering::Acquire), 1);
        assert_eq!(ws.load(Ordering::Acquire), 1);
        assert_eq!(rep.load(Ordering::Acquire), 1);
    }

    #[test]
    fn hint_pid_from_snapshot_requires_connected_matching_nonzero_focus() {
        use cua_driver_core::desktop_state::{DesktopSnapshot, Window};

        let connected = DesktopSnapshot {
            connected: true,
            focus: Some(Window { pid: 100, id: 10 }),
            ..Default::default()
        };
        assert_eq!(hint_pid_from_snapshot(10, connected), Some(100));
        assert_eq!(hint_pid_from_snapshot(0, connected), None);
        assert_eq!(
            hint_pid_from_snapshot(u64::from(u32::MAX) + 1, connected),
            None
        );
        assert_eq!(hint_pid_from_snapshot(11, connected), None);
        assert_eq!(
            hint_pid_from_snapshot(
                10,
                DesktopSnapshot {
                    connected: false,
                    ..connected
                }
            ),
            None
        );
        assert_eq!(
            hint_pid_from_snapshot(
                10,
                DesktopSnapshot {
                    connected: true,
                    focus: Some(Window { pid: 0, id: 10 }),
                    ..Default::default()
                }
            ),
            None
        );
        assert_eq!(
            hint_pid_from_snapshot(
                10,
                DesktopSnapshot {
                    connected: true,
                    focus: None,
                    ..Default::default()
                }
            ),
            None
        );
    }
}
