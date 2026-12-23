// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep the user's key window while a background target opens a menu.
//!
//! When an app that is not active opens a menu (a popup button, a `<select>`,
//! a context menu), AppKit's menu tracking calls
//! `SLPSStealKeyFocusReturningID`. WindowServer then tells the app that holds
//! key focus, normally the user's frontmost app, that it lost key focus, and
//! routes the keyboard to the menu until it closes. The user's window resigns
//! key and their typing stops landing in it, even though no app was activated
//! and no window was raised.
//!
//! While the driver acts on a background target, this module holds a
//! per-process event tap on the user's frontmost app. When that app is told it
//! lost key focus to a guarded target (a type-21 event, subtype `0x4000`, whose
//! field 73 is the thief's pid), the tap releases the theft by id with
//! `SLPSReleaseKeyFocusWithID` and drops the event. The user's app never sees
//! the loss; the menu stays open and is still operable through accessibility.
//!
//! Opening a menu also makes WindowServer order the menu's window group to the
//! front, which lifts the target's parent window above the user's window. No
//! client can stop that ordering or reorder another app's windows, so the
//! guard restores the order right after: once the menu window is on screen
//! (and again when the action ends), if a target window sits above the user's
//! front window, the already-active front app is re-activated with all its
//! windows. Key status does not move and the menu stays open; the raise is
//! visible for at most a frame or two.
//!
//! Theft ids come from one session-wide counter that only the thief learns.
//! The guard learns the target's id only after the tap has seen the theft:
//! it steals and releases key focus on the driver's own connection, which
//! takes the next id, and then releases the newest live theft below it. By
//! then the target's menu already holds the keyboard, so the round trip costs
//! the user nothing. Arming the guard never moves key focus: a steal on every
//! action used to route a user keystroke that arrived in that instant to the
//! driver, which dropped it.
//!
//! The driver's steal tells the current key-focus holder, the target whose
//! menu is open, that it lost key focus, and AppKit ends menu tracking on that
//! notice. So the guard also taps each guarded target and drops the notices
//! whose thief is the driver itself; the menu stays open through the lookup.

use cua_driver_core::desktop_state::desktop;
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::focus_arbiter::{Decision, Epoch, UndoWatch};
use crate::input::skylight;

/// How long a guarded target's tap hides the driver's own theft after an id
/// lookup starts. Outside that window the notice passes: the target may be the
/// frontmost app by then, and dropping a key-focus change there leaves AppKit
/// with a stale key window.
const LOOKUP_WINDOW: Duration = Duration::from_millis(500);
/// How long a target stays guarded after the action that armed it ends.
/// AppKit opens a pressed popup's menu from a delayed perform that runs just
/// after the accessibility call returns.
const TAIL: Duration = Duration::from_secs(3);
/// Older ids tried after the newest one when another app stole in between.
const ID_SLACK: i32 = 3;
/// Longest wait for the thief's menu window before releasing the theft.
const MENU_WAIT: Duration = Duration::from_millis(150);
/// CGWindowLevel of popup menus (`kCGPopUpMenuWindowLevel`).
const POPUP_MENU_LAYER: i32 = 101;

/// Whether a normal-level window of `target` sits above the frontmost
/// normal-level window of `front` in the on-screen order.
fn target_above_front(target: i32, front: i32) -> bool {
    // Every layer, without the Space queries of `visible_windows`: this runs
    // while the raise is on screen, so it has to be quick. On-screen windows
    // only: the all-windows list did not show a Chromium raise.
    let windows = crate::windows::on_screen_windows_any_layer();
    target_above_front_in(&windows, target, front)
}

fn target_above_front_in(windows: &[crate::windows::WindowInfo], target: i32, front: i32) -> bool {
    let top = |pid: i32| {
        windows
            .iter()
            .filter(|w| w.pid == pid && w.layer == 0 && w.is_on_screen)
            .filter(|w| w.bounds.width > 1.0 && w.bounds.height > 1.0)
            .map(|w| w.z_index)
            .max()
    };
    match (top(target), top(front)) {
        (Some(t), Some(f)) => t > f,
        _ => false,
    }
}

/// Put the user's window back above a background target that raised its
/// window (AppKit orders a popup menu's window group to the front, which
/// lifts its parent window). The user's app raises its own focused window,
/// which restores the order without an activation or a key change; the
/// target's menu stays open. See [`put_front_window_back`].
pub fn restore_order_now(target: i32, front: i32, watch: &UndoWatch) -> bool {
    // NSWorkspace's frontmost reading can lag inside the daemon; the caller
    // has already checked WindowServer's front process. Each step rechecks
    // `watch`, so a driver activation meanwhile is not undone.
    if !target_above_front(target, front) || !watch.is_armed() {
        return false;
    }
    let raise_watch = watch.clone();
    crate::ax::bindings::raise_focused_window_of_pid_if(front, move || raise_watch.is_armed())
        || (watch.is_armed() && activate_with_all_windows(front))
}

/// Order the user's window back above a raised target without activating
/// anything: the user's app raises its own focused window (`AXRaise`). Only
/// if that fails, re-activate the user's app with all its windows, which is a
/// request the system may ignore and, when honoured, re-activates the app.
fn put_front_window_back(front: i32) -> bool {
    crate::ax::bindings::raise_focused_window_of_pid(front) || activate_with_all_windows(front)
}

fn activate_with_all_windows(front: i32) -> bool {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    unsafe {
        NSRunningApplication::runningApplicationWithProcessIdentifier(front).is_some_and(|app| {
            app.activateWithOptions(NSApplicationActivationOptions::NSApplicationActivateAllWindows)
        })
    }
}

/// Whether a normal-level window of `target` sits above `front`'s frontmost
/// normal-level window.
pub fn target_window_above_front(target: i32, front: i32) -> bool {
    target_above_front(target, front)
}

/// Whether opening a menu in `window_id` of the background app `pid` would
/// raise that window over another app's window.
///
/// A menu that opens in an app that is not frontmost (a popup button, a
/// `<select>`) makes WindowServer order the menu's window group to the front,
/// and that group includes the window the menu belongs to. [`restore_order_now`]
/// puts the user's window back about 20 ms later, but the raise is on screen
/// for a frame or two first, so a background action must not open such a
/// menu. Nothing is raised when the app is frontmost or when no other app's
/// window sits above `window_id`.
pub fn menu_open_would_raise(pid: i32, window_id: u32) -> bool {
    if crate::apps::frontmost_pid() == Some(pid) {
        return false;
    }
    window_below_another_app(
        &crate::windows::on_screen_windows_any_layer(),
        pid,
        window_id,
    )
}

fn window_below_another_app(
    windows: &[crate::windows::WindowInfo],
    pid: i32,
    window_id: u32,
) -> bool {
    let Some(target) = windows
        .iter()
        .find(|w| w.window_id == window_id && w.pid == pid && w.is_on_screen)
    else {
        return false;
    };
    windows.iter().any(|w| {
        w.pid != pid
            && w.layer == 0
            && w.is_on_screen
            && w.bounds.width > 1.0
            && w.bounds.height > 1.0
            && w.z_index > target.z_index
    })
}

/// How often the guard has undone a background target's raise or
/// self-activation since the daemon started. An action compares these before
/// and after to tell the caller that the user's window was disturbed and put
/// back.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Undone {
    /// The target's window was raised over the user's window and put back.
    pub raises: u64,
    /// The target activated itself and the user's app was made active again.
    pub activations: u64,
}

pub fn undone() -> Undone {
    Undone {
        raises: RESTORED.load(Ordering::Relaxed),
        activations: REVERTED.load(Ordering::Relaxed) + crate::focus_steal::restores(),
    }
}

fn restore_front_if_raised(target: i32, front: i32) -> bool {
    if crate::apps::frontmost_pid() != Some(front) || !target_above_front(target, front) {
        return false;
    }
    let restored = put_front_window_back(front);
    if restored {
        crate::cursor::overlay::request_repin();
    }
    RESTORED.fetch_add(1, Ordering::Relaxed);
    tracing::debug!(
        target,
        front,
        restored,
        "restored the user's window above a background target"
    );
    true
}

/// Whether WindowServer's front process is the background target: it
/// activated itself (`activateIgnoringOtherApps:`) in answer to the action,
/// such as Chrome focusing its omnibox on cmd+L or GnuCash opening a register
/// on a double-click. No client can stop an app from activating itself.
fn target_self_activated(front_process: Option<i32>, target: i32, front: i32) -> bool {
    target != front && front_process == Some(target)
}

/// Undo a background target's self-activation: re-activate the user's app
/// and hand key focus back to its window. Reads WindowServer's front process
/// directly; `NSWorkspace` only learns of the activation once the daemon's run
/// loop processes the notice, which took about a second in Bench v2 CDB-G04.
/// Revert `target`'s self-activation right now, giving `front` its key
/// window back, if `watch` allows it (see [`revert_self_activation`]).
pub fn revert_now(target: i32, front: i32, watch: &UndoWatch) -> bool {
    revert_self_activation(target, front, watch)
}

fn revert_self_activation(target: i32, front: i32, watch: &UndoWatch) -> bool {
    if !target_self_activated(skylight::front_process_pid(), target, front) {
        return false;
    }
    // The driver activated an app since `watch` was armed, or the user may
    // have switched to the target themselves (a click on its window, or
    // Cmd-Tab).
    if watch.decide() == Decision::Leave {
        return false;
    }
    let started = Instant::now();
    // Make the user's key window frontmost and key again, the way the
    // foreground tools front an exact window (a user-generated front request
    // plus the make-key records). `NSRunningApplication.activate` from the
    // daemon is only a request under cooperative activation and can be
    // ignored, so it is the fallback.
    let restored = skylight::key_window_of_pid(front)
        .is_some_and(|wid| skylight::return_key_to(front, wid))
        && skylight::front_process_pid() == Some(front);
    if !restored {
        use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
        unsafe {
            if let Some(app) = NSRunningApplication::runningApplicationWithProcessIdentifier(front)
            {
                app.activateWithOptions(NSApplicationActivationOptions(0));
            }
        }
    }
    REVERTED.fetch_add(1, Ordering::Relaxed);
    tracing::debug!(
        target,
        front,
        restored,
        elapsed_ms = started.elapsed().as_millis() as u64,
        "reverted a background target's self-activation"
    );
    true
}

/// How long the order stays watched after a guarded action ends. A target
/// can raise a window a moment after the call that caused it returns (a
/// banner, a sheet, or a menu that a renderer process opens later).
const ORDER_WATCH: Duration = Duration::from_millis(2500);
/// WindowServer Z-order raises (`orderFront` without activation) emit neither
/// NSWorkspace nor AXObserver notifications; wake on desktop events and keep
/// a bounded fallback cadence well below the 100 ms background z-order contract.
const ORDER_POLL: Duration = Duration::from_millis(20);
const MAX_RESTORES_PER_WATCH: u32 = 3;

/// One target's watch during and after a guarded action.
#[derive(Clone)]
struct Watch {
    until: Instant,
    front: i32,
    /// Also restore the window order (off when the user had put the target
    /// above their window before the action).
    order: bool,
    /// The action's right to undo the target's changes.
    undo: UndoWatch,
    /// Live [`Lease`] guards currently covering this target. While non-zero,
    /// the watch stays alive past `until` so blocking actions remain covered.
    active_leases: usize,
    /// Monotonic token incremented whenever a new action arms or extends this
    /// watch, so the watcher thread resets its restore and revert budgets.
    generation: u64,
    /// Whether a watcher thread currently owns polling this target.
    running: bool,
}

impl Watch {
    fn is_live(&self, now: Instant) -> bool {
        self.active_leases > 0 || now < self.until
    }

    /// Whether this watch is actively restoring `(target, front)` in `epoch`.
    fn is_restoring(&self, front: i32, now: Instant, epoch: Epoch) -> bool {
        self.front == front
            && self.order
            && self.is_live(now)
            && !self.undo.has_left()
            && self.undo.epoch() == epoch
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WatchBegin {
    /// Effective `order` flag after preserving any active restore for `(target, front)`.
    order: bool,
    /// Whether the caller must spawn a watcher thread for `target`.
    spawn: bool,
}

/// Pure state machine for per-target order/activation watches, tested without
/// spawning threads or querying WindowServer.
#[derive(Default)]
struct WatchTable {
    watches: HashMap<i32, Watch>,
    next_generation: u64,
}

impl WatchTable {
    fn alloc_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        if self.next_generation == 0 {
            self.next_generation = 1;
        }
        self.next_generation
    }

    fn get(&self, target: i32) -> Option<Watch> {
        self.watches.get(&target).cloned()
    }

    fn is_restoring(&self, target: i32, front: i32, now: Instant, epoch: Epoch) -> bool {
        self.watches
            .get(&target)
            .is_some_and(|w| w.is_restoring(front, now, epoch))
    }

    /// Start or extend a watch when a guarded action begins. Preserves
    /// `order == true` when an active watch is already restoring
    /// `(target, front)` in `current_epoch`, and bumps `generation` so the
    /// watcher thread refreshes its restore/revert budget.
    fn begin(
        &mut self,
        target: i32,
        front: i32,
        order: bool,
        undo: UndoWatch,
        now: Instant,
        current_epoch: Epoch,
    ) -> WatchBegin {
        let generation = self.alloc_generation();
        let tail = now + ORDER_WATCH;
        let (effective_order, active_leases, until, running) = match self.watches.get(&target) {
            Some(existing) if existing.front == front => {
                let preserved = existing.is_restoring(front, now, current_epoch);
                (
                    order || preserved,
                    existing.active_leases.saturating_add(1),
                    existing.until.max(tail),
                    existing.running,
                )
            }
            Some(existing) => (
                order,
                existing.active_leases.saturating_add(1),
                tail,
                existing.running,
            ),
            None => (order, 1, tail, false),
        };
        let spawn = !running;
        self.watches.insert(
            target,
            Watch {
                until,
                front,
                order: effective_order,
                undo,
                active_leases,
                generation,
                running: true,
            },
        );
        WatchBegin {
            order: effective_order,
            spawn,
        }
    }

    /// Release one lease when its action ends and extend the post-action tail
    /// without bumping `generation` (so a single action's re-raising popup
    /// stays capped at [`MAX_RESTORES_PER_WATCH`] across the action and tail).
    /// Returns whether the caller must spawn a watcher thread.
    fn finish(
        &mut self,
        target: i32,
        front: i32,
        order: bool,
        undo: UndoWatch,
        now: Instant,
    ) -> bool {
        let tail = now + ORDER_WATCH;
        if let Some(existing) = self.watches.get_mut(&target) {
            existing.active_leases = existing.active_leases.saturating_sub(1);
            if existing.front == front {
                existing.until = existing.until.max(tail);
            }
            if !existing.running && existing.is_live(now) {
                existing.running = true;
                return true;
            }
            return false;
        }
        let generation = self.alloc_generation();
        self.watches.insert(
            target,
            Watch {
                until: tail,
                front,
                order,
                undo,
                active_leases: 0,
                generation,
                running: true,
            },
        );
        true
    }

    /// Record that spawning the watcher thread failed. Keep the entry while a
    /// lease is still live so sticky `order` and `active_leases` remain intact;
    /// remove it once no lease remains.
    fn spawn_failed(&mut self, target: i32) {
        if let Some(existing) = self.watches.get_mut(&target) {
            existing.running = false;
            if existing.active_leases == 0 {
                self.watches.remove(&target);
            }
        }
    }

    /// Compute the next wait deadline for `target`'s watcher, or remove it and
    /// return `None` when no lease is live and the post-action tail has ended.
    fn poll_deadline(&mut self, target: i32, now: Instant) -> Option<Instant> {
        let existing = self.watches.get(&target)?;
        if existing.active_leases == 0 && now >= existing.until {
            self.watches.remove(&target);
            return None;
        }
        Some(if existing.active_leases > 0 {
            now + ORDER_POLL
        } else {
            existing.until.min(now + ORDER_POLL)
        })
    }
}

/// Per-generation restore and revert counters inside the watcher thread.
#[derive(Debug, Default)]
struct WatchBudget {
    generation: u64,
    restores: u32,
    reverts: u32,
}

impl WatchBudget {
    fn sync_generation(&mut self, generation: u64) {
        if self.generation != generation {
            self.generation = generation;
            self.restores = 0;
            self.reverts = 0;
        }
    }

    fn can_restore(&self) -> bool {
        self.restores < MAX_RESTORES_PER_WATCH
    }

    fn record_restore(&mut self) {
        self.restores = self.restores.saturating_add(1);
    }

    fn can_revert(&self) -> bool {
        self.reverts < MAX_RESTORES_PER_WATCH
    }

    fn record_revert(&mut self) {
        self.reverts = self.reverts.saturating_add(1);
    }
}

fn watch_table() -> &'static Mutex<WatchTable> {
    static WATCHING: OnceLock<Mutex<WatchTable>> = OnceLock::new();
    WATCHING.get_or_init(|| Mutex::new(WatchTable::default()))
}

fn has_restoring_watch(target: i32, front: i32, epoch: Epoch) -> bool {
    watch_table()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .is_restoring(target, front, Instant::now(), epoch)
}

/// Keep restoring the user's window above `target`, and undoing the target's
/// self-activation, while the action runs and for [`ORDER_WATCH`] after it
/// ends. One watcher per target; a later action extends it and refreshes its
/// restore budget. Returns the effective `order` flag after preserving any
/// active restore for `(target, front)`.
fn begin_order_watch(target: i32, front: i32, order: bool, undo: UndoWatch) -> bool {
    let watching = watch_table();
    let epoch = undo.epoch();
    let started = watching
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .begin(target, front, order, undo, Instant::now(), epoch);
    if started.spawn {
        spawn_order_watcher(watching, target);
    }
    started.order
}

/// Release a lease's hold on `target`'s order watch and keep watching for
/// [`ORDER_WATCH`] after the action ends.
fn finish_order_watch(target: i32, front: i32, order: bool, undo: UndoWatch) {
    let watching = watch_table();
    let spawn = watching
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .finish(target, front, order, undo, Instant::now());
    if spawn {
        spawn_order_watcher(watching, target);
    }
}

fn step_order_watch(
    current: &Watch,
    budget: &mut WatchBudget,
    epoch_current: bool,
    revert: impl FnOnce() -> bool,
    restore: impl FnOnce() -> bool,
) {
    budget.sync_generation(current.generation);
    if budget.can_revert() && revert() {
        budget.record_revert();
    }
    if current.order && budget.can_restore() && epoch_current && restore() {
        budget.record_restore();
    }
}

fn spawn_order_watcher(watching: &'static Mutex<WatchTable>, target: i32) {
    let spawned = std::thread::Builder::new()
        .name("cua-order-watch".into())
        .spawn(move || {
            // Some apps re-raise right after each restore (a Chromium popup
            // that stays open); cap the restores per action generation so the
            // user's app is not re-activated in a loop, while giving each later
            // action that extends the watch a fresh budget.
            let mut budget = WatchBudget::default();
            loop {
                // Record the cursor before reading window order. A raise
                // racing the read must wake us even if it already finished.
                let epoch = desktop().snapshot().epoch;
                let current = watching
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .get(target);
                let Some(current) = current else { return };
                step_order_watch(
                    &current,
                    &mut budget,
                    current.undo.epoch().is_current(),
                    || revert_self_activation(target, current.front, &current.undo),
                    || restore_front_if_raised(target, current.front),
                );
                let next = watching
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .poll_deadline(target, Instant::now());
                let Some(next) = next else { return };
                desktop().until(next, |s| (s.epoch != epoch).then_some(()));
            }
        });
    if spawned.is_err() {
        watching
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .spawn_failed(target);
    }
}

/// Wait until `pid` shows a menu-level window, or `budget` runs out.
fn wait_for_menu_window(pid: i32, budget: Duration) {
    let deadline = Instant::now() + budget;
    loop {
        // A menu is above the layer-zero windows in the regular list.
        if crate::windows::all_windows_any_layer()
            .iter()
            .any(|w| w.pid == pid && w.layer >= POPUP_MENU_LAYER && w.is_on_screen)
        {
            return;
        }
        let now = Instant::now();
        if now >= deadline {
            return;
        }
        let epoch = desktop().snapshot().epoch;
        let next = deadline.min(now + Duration::from_millis(5));
        desktop().until(next, |s| (s.epoch != epoch).then_some(()));
    }
}

/// CGEvent type of the WindowServer focus notices an app receives.
const FOCUS_NOTICE_TYPE: u32 = 21;
/// Field holding the notice subtype.
const FIELD_SUBTYPE: u32 = 64;
/// Field holding the pid of the process that took key focus.
const FIELD_THIEF_PID: u32 = 73;
/// Subtype: "you lost key focus".
const SUBTYPE_LOST_KEY_FOCUS: i64 = 0x4000;

const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventTapCreateForPid(
        pid: i32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFMachPortInvalidate(port: *mut c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRun();
    fn CFRunLoopStop(rl: *mut c_void);
    fn CFRelease(cf: *const c_void);
    static kCFRunLoopCommonModes: *const c_void;
}

/// What the guard did, for tool results and tests.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    /// Thefts by a guarded target that were released.
    pub released: u64,
    /// Thefts by a guarded target that could not be released.
    pub missed: u64,
}

struct Tap {
    /// The process the tap sits on.
    pid: i32,
    port: usize,
    run_loop: usize,
}

#[derive(Default)]
struct State {
    tap: Option<Tap>,
    /// Taps on guarded targets that hide the driver's own id lookup from
    /// them (see [`target_tap_callback`]).
    target_taps: HashMap<i32, Tap>,
    /// Guarded pid -> (live leases, end of the tail after the last lease,
    /// epoch when last armed).
    guarded: HashMap<i32, (usize, Instant, Epoch)>,
    /// End of the window in which target taps drop the driver's own theft
    /// notice (see [`release_target_theft`]).
    lookup_until: Option<Instant>,
}

fn state() -> &'static Mutex<State> {
    static STATE: OnceLock<Mutex<State>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(State::default()))
}

fn lock() -> std::sync::MutexGuard<'static, State> {
    state()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

static RELEASED: AtomicU64 = AtomicU64::new(0);
static MISSED: AtomicU64 = AtomicU64::new(0);
static RESTORED: AtomicU64 = AtomicU64::new(0);
static REVERTED: AtomicU64 = AtomicU64::new(0);

/// Counters since the daemon started.
pub fn stats() -> Stats {
    Stats {
        released: RELEASED.load(Ordering::Relaxed),
        missed: MISSED.load(Ordering::Relaxed),
    }
}

/// While alive, key-focus thefts by the guarded pid are handed back to the
/// user's frontmost app and z-order watch coverage is active. Dropping it
/// starts a short tail (see [`TAIL`] and [`ORDER_WATCH`]).
pub struct Lease {
    pid: i32,
    front: i32,
    /// A target window already sat above the user's window when the action
    /// started (the user arranged it so); then nothing is restored.
    above_before: bool,
    /// Whether [`begin_order_watch`] was called for this lease (false if
    /// [`protect`] returned early after failing to install the front tap).
    watch_armed: bool,
    /// The action's right to undo. If the driver activated an app itself
    /// since, or the user switched, the target's activation is not reverted.
    undo: UndoWatch,
}

impl Drop for Lease {
    fn drop(&mut self) {
        if self.watch_armed {
            revert_self_activation(self.pid, self.front, &self.undo);
            if !self.above_before && self.undo.epoch().is_current() {
                restore_front_if_raised(self.pid, self.front);
            }
            finish_order_watch(self.pid, self.front, !self.above_before, self.undo.clone());
        }
        let mut st = lock();
        if let Some((leases, until, _)) = st.guarded.get_mut(&self.pid) {
            *leases = leases.saturating_sub(1);
            *until = Instant::now() + TAIL;
        }
        drop(st);
        schedule_idle_teardown();
    }
}

/// Guard the user's key focus while the driver acts on `target_pid` in the
/// background. Returns `None` (no guard) when the target is the frontmost app,
/// when there is no other frontmost app, or when the SPIs or the event tap are
/// unavailable; the action then runs exactly as before.
pub fn protect(target_pid: i32) -> Option<Lease> {
    if std::env::var_os("CUA_DRIVER_DISABLE_KEY_FOCUS_GUARD").is_some() {
        return None;
    }
    let own = std::process::id() as i32;
    if !skylight::key_focus_theft_available() {
        return None;
    }
    // Tap the process that holds key focus now. That is the one WindowServer
    // tells when a menu steals it, and it may be a non-activating panel
    // rather than the frontmost app. Only guard when it is the frontmost app:
    // otherwise a launcher-style panel would see the calibration theft.
    let front = crate::apps::frontmost_pid()?;
    let holder = skylight::key_focus_pid().unwrap_or(front);
    if holder != front || front == target_pid || front == own {
        return None;
    }
    // Register first, so an idle teardown cannot remove the tap right after
    // ensure_tap.
    let undo = UndoWatch::arm();
    {
        let mut st = lock();
        let epoch = undo.epoch();
        let entry = st
            .guarded
            .entry(target_pid)
            .or_insert((0, Instant::now(), epoch));
        entry.0 += 1;
        entry.1 = Instant::now() + TAIL;
        entry.2 = epoch;
    }
    let mut lease = Lease {
        pid: target_pid,
        front,
        above_before: true,
        watch_armed: false,
        undo: undo.clone(),
    };
    // Do not touch key focus here. This runs before every background action
    // while the user may be typing, and any key event that reaches
    // WindowServer while focus is away from their app is lost.
    if !ensure_tap(front) {
        return None;
    }
    // Arming this tap does not move key focus either. Without it, the
    // driver's id lookup would close the target's menu.
    if !ensure_target_tap(target_pid) {
        tracing::warn!(target_pid, "key-focus guard: target event tap unavailable");
    }
    // If an active watch is already restoring `(target_pid, front)` in this
    // epoch, keep `above_before = false` so a transient raise from an earlier
    // step is not mistaken for the user's resting window order.
    let observed_above = !has_restoring_watch(target_pid, front, undo.epoch())
        && target_above_front(target_pid, front);
    // Start z-order watch coverage now so raises during blocking actions are
    // restored while the lease is held, not only after `Lease::drop`.
    let order = begin_order_watch(target_pid, front, !observed_above, undo);
    lease.above_before = !order;
    lease.watch_armed = true;
    Some(lease)
}

/// Whether key-focus thefts by `pid` are background menu thefts to release.
/// Not once the driver itself has activated an app since the guard was armed
/// (bring_to_front, launch_app, foreground delivery): the target taking key
/// focus then is that activation, and releasing it would leave the target
/// active without a key window (0.35.4 gate: bring_to_front within the tail
/// of a refused background invoke_menu, then the foreground invoke_menu found
/// its key-window-gated item disabled).
fn is_guarded(pid: i32) -> bool {
    let epoch = Epoch::now();
    let st = lock();
    st.guarded.get(&pid).is_some_and(|&(leases, until, armed)| {
        guard_applies(leases, until, armed, Instant::now(), epoch)
    })
}

/// Pure part of [`is_guarded`], for tests.
fn guard_applies(leases: usize, until: Instant, armed: Epoch, now: Instant, epoch: Epoch) -> bool {
    armed == epoch && (leases > 0 || now < until)
}

/// Release the theft a guarded target just made. Only called once the tap
/// has seen that theft, so the target's menu holds the keyboard already: a
/// steal on the driver's own connection takes the next id, and the target's
/// theft is the newest live one below it.
fn release_target_theft() -> bool {
    lock().lookup_until = Some(Instant::now() + LOOKUP_WINDOW);
    let Some(own) = skylight::steal_key_focus() else {
        return false;
    };
    skylight::release_key_focus(own);
    release_newest_theft_below(own, skylight::release_key_focus).is_some()
}

/// Release the newest live theft older than `own`, trying [`ID_SLACK`] older
/// ids too in case another app stole in between. `release` returns 0 when the
/// id was live. Pure apart from `release`, for tests.
fn release_newest_theft_below(own: i32, mut release: impl FnMut(i32) -> i32) -> Option<i32> {
    (1..=ID_SLACK + 1)
        .map(|back| own.wrapping_sub(back))
        .find(|&id| id != 0 && release(id) == 0)
}

/// What the tap does with one focus notice. Pure, for tests.
#[derive(Debug, PartialEq, Eq)]
enum NoticeAction {
    Pass,
    /// The driver's own theft while it looks up a target's id: swallow it.
    DropOwn,
    /// A guarded target stole key focus: release it, then swallow the notice.
    ReleaseAndDrop,
}

fn classify_notice(
    event_type: u32,
    subtype: i64,
    thief_pid: i64,
    own_pid: i32,
    guarded: impl Fn(i32) -> bool,
) -> NoticeAction {
    if event_type != FOCUS_NOTICE_TYPE || subtype != SUBTYPE_LOST_KEY_FOCUS {
        return NoticeAction::Pass;
    }
    let Ok(thief) = i32::try_from(thief_pid) else {
        return NoticeAction::Pass;
    };
    if thief == own_pid {
        NoticeAction::DropOwn
    } else if guarded(thief) {
        NoticeAction::ReleaseAndDrop
    } else {
        NoticeAction::Pass
    }
}

extern "C" fn tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    _user_info: *mut c_void,
) -> *mut c_void {
    if event_type == TAP_DISABLED_BY_TIMEOUT || event_type == TAP_DISABLED_BY_USER_INPUT {
        if let Some(port) = lock().tap.as_ref().map(|tap| tap.port) {
            unsafe { CGEventTapEnable(port as *mut c_void, true) };
        }
        return event;
    }
    if event.is_null() {
        return event;
    }
    let (subtype, thief) = unsafe {
        (
            CGEventGetIntegerValueField(event, FIELD_SUBTYPE),
            CGEventGetIntegerValueField(event, FIELD_THIEF_PID),
        )
    };
    match classify_notice(
        event_type,
        subtype,
        thief,
        std::process::id() as i32,
        is_guarded,
    ) {
        NoticeAction::Pass => event,
        NoticeAction::DropOwn => std::ptr::null_mut(),
        NoticeAction::ReleaseAndDrop => {
            // Swallow the notice now, so the user's window never resigns key,
            // but release the theft only once the menu window is on screen.
            // Released earlier, AppKit orders the menu's window group to the
            // front, which raises the target's window over the user's.
            let thief_pid = thief as i32;
            let spawned = std::thread::Builder::new()
                .name("cua-key-focus-release".into())
                .spawn(move || {
                    wait_for_menu_window(thief_pid, MENU_WAIT);
                    let front = lock().tap.as_ref().map(|tap| tap.pid);
                    if let Some(front) = front {
                        restore_front_if_raised(thief_pid, front);
                    }
                    if release_target_theft() {
                        RELEASED.fetch_add(1, Ordering::Relaxed);
                        tracing::debug!(thief_pid, "released a background key-focus theft");
                    } else {
                        MISSED.fetch_add(1, Ordering::Relaxed);
                        tracing::warn!(thief_pid, "could not release a background key-focus theft");
                    }
                });
            if spawned.is_ok() {
                std::ptr::null_mut()
            } else {
                event
            }
        }
    }
}

/// Make sure the tap sits on `front_pid`, the app that holds key focus.
fn ensure_tap(front_pid: i32) -> bool {
    {
        let mut st = lock();
        if st.tap.as_ref().is_some_and(|tap| tap.pid == front_pid) {
            return true;
        }
        if let Some(old) = st.tap.take() {
            stop_tap(old);
        }
    }
    let Some(tap) = spawn_tap(front_pid, tap_callback) else {
        tracing::warn!(front_pid, "key-focus guard: event tap unavailable");
        return false;
    };
    if let Some(old) = lock().tap.replace(tap) {
        stop_tap(old);
    }
    true
}

/// Make sure a guarded target has a tap that hides the driver's own theft.
fn ensure_target_tap(target_pid: i32) -> bool {
    if lock().target_taps.contains_key(&target_pid) {
        return true;
    }
    let Some(tap) = spawn_tap(target_pid, target_tap_callback) else {
        return false;
    };
    if let Some(old) = lock().target_taps.insert(target_pid, tap) {
        stop_tap(old);
    }
    true
}

/// Tap on a guarded target: drop the "lost key focus" notice the driver's id
/// lookup sends it while its menu holds the keyboard. AppKit ends menu
/// tracking on that notice, which closed popups and context menus the action
/// had just opened. Every other event passes, including the driver's own
/// key-focus changes outside a lookup: the tap outlives the action by the
/// tail, and a foreground action that follows (bring_to_front, then
/// invoke_menu) needs AppKit to see them, or its menu items validate against
/// a stale key window (0.35.4 gate, harness_appkit_invoke_menu_live_path).
extern "C" fn target_tap_callback(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    _user_info: *mut c_void,
) -> *mut c_void {
    if event_type == TAP_DISABLED_BY_TIMEOUT || event_type == TAP_DISABLED_BY_USER_INPUT {
        let st = lock();
        for tap in st.target_taps.values() {
            unsafe { CGEventTapEnable(tap.port as *mut c_void, true) };
        }
        return event;
    }
    if event.is_null() {
        return event;
    }
    let (subtype, thief) = unsafe {
        (
            CGEventGetIntegerValueField(event, FIELD_SUBTYPE),
            CGEventGetIntegerValueField(event, FIELD_THIEF_PID),
        )
    };
    let in_lookup = lock()
        .lookup_until
        .is_some_and(|until| Instant::now() < until);
    if in_lookup && is_own_theft_notice(event_type, subtype, thief, std::process::id() as i32) {
        std::ptr::null_mut()
    } else {
        event
    }
}

/// Whether a notice tells its receiver that the driver itself took key focus.
fn is_own_theft_notice(event_type: u32, subtype: i64, thief_pid: i64, own_pid: i32) -> bool {
    classify_notice(event_type, subtype, thief_pid, own_pid, |_| false) == NoticeAction::DropOwn
}

/// Install a focus-notice tap on `pid` on its own run-loop thread.
fn spawn_tap(
    pid: i32,
    callback: extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void,
) -> Option<Tap> {
    let (tx, rx) = std::sync::mpsc::channel::<Option<(usize, usize)>>();
    let spawned = std::thread::Builder::new()
        .name("cua-key-focus-guard".into())
        .spawn(move || unsafe {
            let mask = 1u64 << FOCUS_NOTICE_TYPE;
            // kCGHeadInsertEventTap = 0, kCGEventTapOptionDefault = 0.
            let port = CGEventTapCreateForPid(pid, 0, 0, mask, callback, std::ptr::null_mut());
            if port.is_null() {
                let _ = tx.send(None);
                return;
            }
            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
            if source.is_null() {
                CFMachPortInvalidate(port);
                CFRelease(port);
                let _ = tx.send(None);
                return;
            }
            let run_loop = CFRunLoopGetCurrent();
            CFRunLoopAddSource(run_loop, source, kCFRunLoopCommonModes);
            CGEventTapEnable(port, true);
            let _ = tx.send(Some((port as usize, run_loop as usize)));
            CFRunLoopRun();
            CFMachPortInvalidate(port);
            CFRelease(source);
            CFRelease(port);
        });
    if spawned.is_err() {
        return None;
    }
    match rx.recv_timeout(Duration::from_secs(2)) {
        Ok(Some((port, run_loop))) => Some(Tap {
            pid,
            port,
            run_loop,
        }),
        _ => None,
    }
}

fn stop_tap(tap: Tap) {
    unsafe {
        CGEventTapEnable(tap.port as *mut c_void, false);
        CFRunLoopStop(tap.run_loop as *mut c_void);
    }
}

/// Remove the tap once nothing has been guarded for a while, so the driver
/// does not keep a tap on the user's app between tasks.
fn schedule_idle_teardown() {
    let _ = std::thread::Builder::new()
        .name("cua-key-focus-guard-idle".into())
        .spawn(|| {
            std::thread::sleep(TAIL + Duration::from_secs(1));
            let mut st = lock();
            let now = Instant::now();
            st.guarded
                .retain(|_, (leases, until, _)| *leases > 0 || now < *until);
            let idle: Vec<i32> = st
                .target_taps
                .keys()
                .filter(|pid| !st.guarded.contains_key(pid))
                .copied()
                .collect();
            for pid in idle {
                if let Some(tap) = st.target_taps.remove(&pid) {
                    stop_tap(tap);
                }
            }
            if st.guarded.is_empty() {
                if let Some(tap) = st.tap.take() {
                    stop_tap(tap);
                }
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: i32 = 100;

    #[test]
    fn a_guarded_target_theft_is_released_and_swallowed() {
        let action = classify_notice(21, 0x4000, 42, OWN, |pid| pid == 42);
        assert_eq!(action, NoticeAction::ReleaseAndDrop);
    }

    fn win(pid: i32, layer: i32, z_index: usize) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id: z_index as u32,
            pid,
            app_name: String::new(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            z_index: Some(z_index),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        }
    }

    #[test]
    fn only_the_targets_own_activation_is_reverted() {
        // The target is WindowServer's front process: it activated itself.
        assert!(super::target_self_activated(Some(7), 7, OWN));
        // The user's app is still in front, or a third app took it (not ours
        // to undo), or nothing is known.
        assert!(!super::target_self_activated(Some(OWN), 7, OWN));
        assert!(!super::target_self_activated(Some(9), 7, OWN));
        assert!(!super::target_self_activated(None, 7, OWN));
        // A target that is the user's app is never reverted.
        assert!(!super::target_self_activated(Some(7), 7, 7));
    }

    #[test]
    fn a_target_window_above_the_users_window_is_detected() {
        // z_index: higher is closer to the front.
        let raised = [win(7, 0, 3), win(42, 0, 5), win(7, 0, 4)];
        assert!(target_above_front_in(&raised, 42, 7));
        let below = [win(7, 0, 5), win(42, 0, 3)];
        assert!(!target_above_front_in(&below, 42, 7));
        // A menu-level window does not count; only normal windows are raised.
        let menu_only = [win(7, 0, 4), win(42, 101, 9), win(42, 0, 2)];
        assert!(!target_above_front_in(&menu_only, 42, 7));
        // Without a window of either app there is nothing to restore.
        assert!(!target_above_front_in(&[win(42, 0, 9)], 42, 7));
    }

    #[test]
    fn a_menu_would_raise_a_window_that_another_app_covers() {
        // The target's window 3 sits under the user's window 5.
        let covered = [win(42, 0, 3), win(7, 0, 5)];
        assert!(window_below_another_app(&covered, 42, 3));
        // Already in front of every other app's window: nothing moves.
        let on_top = [win(7, 0, 3), win(42, 0, 5)];
        assert!(!window_below_another_app(&on_top, 42, 5));
        // The target's own windows, menus and the menu bar do not count.
        let own_and_menus = [win(42, 0, 3), win(42, 0, 4), win(7, 101, 6), win(7, 25, 7)];
        assert!(!window_below_another_app(&own_and_menus, 42, 3));
        // A window that is not on screen is not judged here.
        assert!(!window_below_another_app(&covered, 42, 99));
    }

    /// The target's tap hides only the driver's own id lookup: AppKit closes
    /// an open menu when its app is told it lost key focus (0.35.3 release
    /// gate: popup click, popup set_value and context menu all closed).
    #[test]
    fn the_target_tap_drops_only_the_drivers_own_theft_notice() {
        assert!(is_own_theft_notice(21, 0x4000, OWN as i64, OWN));
        // Another app taking key focus still closes the menu, as it should.
        assert!(!is_own_theft_notice(21, 0x4000, 42, OWN));
        // Other notices and event types pass.
        assert!(!is_own_theft_notice(21, 0x2000, OWN as i64, OWN));
        assert!(!is_own_theft_notice(10, 0x4000, OWN as i64, OWN));
    }

    #[test]
    fn an_intentional_activation_ends_the_guard() {
        let now = Instant::now();
        let later = now + Duration::from_secs(3);
        let (e, next) = (Epoch::now(), Epoch::now().next());
        // Live lease or tail, same epoch: guarded.
        assert!(guard_applies(1, now, e, now, e));
        assert!(guard_applies(0, later, e, now, e));
        // The driver activated an app since (bring_to_front in the tail):
        // the target's key-focus change is that activation, not a menu.
        assert!(!guard_applies(0, later, e, now, next));
        assert!(!guard_applies(1, later, e, now, next));
        // Tail over.
        assert!(!guard_applies(0, now, e, later, e));
    }

    #[test]
    fn the_drivers_own_theft_is_swallowed() {
        assert_eq!(
            classify_notice(21, 0x4000, OWN as i64, OWN, |_| false),
            NoticeAction::DropOwn
        );
    }

    #[test]
    fn other_apps_and_other_notices_pass_through() {
        // An app the driver is not acting on keeps normal macOS behaviour.
        assert_eq!(
            classify_notice(21, 0x4000, 7, OWN, |pid| pid == 42),
            NoticeAction::Pass
        );
        // "Key focus returned" and other subtypes are never touched.
        assert_eq!(
            classify_notice(21, 0x8000, 42, OWN, |_| true),
            NoticeAction::Pass
        );
        // Other event types are never touched.
        assert_eq!(
            classify_notice(13, 0x4000, 42, OWN, |_| true),
            NoticeAction::Pass
        );
        // A malformed pid passes.
        assert_eq!(
            classify_notice(21, 0x4000, i64::MAX, OWN, |_| true),
            NoticeAction::Pass
        );
    }

    #[test]
    fn the_targets_theft_is_the_newest_live_one_below_the_drivers() {
        // The target stole id 41 and the driver's lookup took 42.
        let mut tried = Vec::new();
        let released = release_newest_theft_below(42, |id| {
            tried.push(id);
            if id == 41 {
                0
            } else {
                1010
            }
        });
        assert_eq!(released, Some(41));
        assert_eq!(tried, vec![41]);

        // Another app stole in between and already let go: skip its id.
        assert_eq!(
            release_newest_theft_below(42, |id| if id == 40 { 0 } else { 1010 }),
            Some(40)
        );

        // Nothing live within reach: nothing is released, and the search
        // never goes further back than the slack allows.
        let mut tried = Vec::new();
        let released = release_newest_theft_below(42, |id| {
            tried.push(id);
            1010
        });
        assert_eq!(released, None);
        assert_eq!(tried, vec![41, 40, 39, 38]);

        // Id 0 means "no theft" and is never released.
        let mut tried = Vec::new();
        release_newest_theft_below(2, |id| {
            tried.push(id);
            1010
        });
        assert!(!tried.contains(&0));
    }

    /// Arming the guard runs before every background action, while the user
    /// may be typing. It must not steal key focus: a key event that reached
    /// WindowServer in that instant went to the driver and was lost (0.35.2,
    /// one keystroke in about 600 to 2500 during an agent run).
    #[test]
    fn arming_the_guard_never_steals_key_focus() {
        let source = include_str!("key_focus_guard.rs");
        let body = |name: &str| {
            let start = source
                .find(&format!("pub fn {name}("))
                .unwrap_or_else(|| panic!("{name} not found"));
            let end = source[start..].find("\n}\n").expect("end of fn") + start;
            &source[start..end]
        };
        let protect = body("protect");
        for call in ["steal_key_focus", "calibrate", "release_target_theft"] {
            assert!(!protect.contains(call), "protect() must not call {call}");
        }
    }

    #[test]
    fn sticky_order_survives_overlapping_and_tail_watches_for_same_pair() {
        let mut table = WatchTable::default();
        let t0 = Instant::now();
        let undo1 = UndoWatch::arm();
        let epoch = undo1.epoch();

        // Action 1 starts with target below front (`order = true`).
        assert_eq!(
            table.begin(42, 7, true, undo1.clone(), t0, epoch),
            WatchBegin {
                order: true,
                spawn: true,
            }
        );
        assert!(table.is_restoring(42, 7, t0, epoch));
        assert!(!table.is_restoring(42, 9, t0, epoch));

        // Action 2 starts while Action 1's lease is live and sees target above
        // front (`order = false`) due to an unrestored transient raise.
        let t1 = t0 + Duration::from_millis(20);
        let undo2 = UndoWatch::arm();
        assert_eq!(
            table.begin(42, 7, false, undo2.clone(), t1, epoch),
            WatchBegin {
                order: true,
                spawn: false,
            }
        );
        assert!(table.get(42).unwrap().order);
        assert_eq!(table.get(42).unwrap().active_leases, 2);

        // Both leases finish; watch remains restoring during the 2.5 s tail.
        assert!(!table.finish(42, 7, true, undo1, t1 + Duration::from_millis(10)));
        assert!(!table.finish(42, 7, true, undo2, t1 + Duration::from_millis(20)));
        let t_tail = t1 + Duration::from_millis(500);
        let undo3 = UndoWatch::arm();
        assert_eq!(
            table.begin(42, 7, false, undo3.clone(), t_tail, epoch),
            WatchBegin {
                order: true,
                spawn: false,
            }
        );
        assert!(!table.finish(42, 7, true, undo3, t_tail));

        // A different front app does not inherit sticky `order = true`.
        let t_other = t_tail + Duration::from_millis(50);
        let undo_other = UndoWatch::arm();
        assert_eq!(
            table.begin(42, 9, false, undo_other.clone(), t_other, epoch),
            WatchBegin {
                order: false,
                spawn: false,
            }
        );
        assert!(!table.finish(42, 9, false, undo_other, t_other));

        // After the tail expires (even before the watcher removes the entry),
        // `order = true` is no longer inherited.
        let mut expired_table = WatchTable::default();
        let u = UndoWatch::arm();
        let e = u.epoch();
        expired_table.begin(42, 7, true, u.clone(), t0, e);
        expired_table.finish(42, 7, true, u, t0);
        let past_tail = t0 + ORDER_WATCH + Duration::from_millis(1);
        assert!(!expired_table.is_restoring(42, 7, past_tail, e));
        assert_eq!(
            expired_table.begin(42, 7, false, UndoWatch::arm(), past_tail, e),
            WatchBegin {
                order: false,
                spawn: false,
            }
        );

        // An intentional activation (advanced epoch) or a user switch (`leave`)
        // ends sticky restoration.
        let mut epoch_table = WatchTable::default();
        let u = UndoWatch::arm();
        let e = u.epoch();
        epoch_table.begin(42, 7, true, u.clone(), t0, e);
        assert!(!epoch_table.is_restoring(42, 7, t0, e.next()));
        assert!(
            !epoch_table
                .begin(42, 7, false, UndoWatch::arm(), t0, e.next())
                .order
        );

        let mut left_table = WatchTable::default();
        let u = UndoWatch::arm();
        let e = u.epoch();
        left_table.begin(42, 7, true, u.clone(), t0, e);
        u.leave();
        assert!(!left_table.is_restoring(42, 7, t0, e));
        assert!(
            !left_table
                .begin(42, 7, false, UndoWatch::arm(), t0, e)
                .order
        );

        // A watch that started with `order = false` stays false until a step
        // observes the target below front, and a stale finish from an earlier
        // `(42, 7)` lease cannot flip a newer `(42, 7)` `order = false` watch.
        let mut switch_table = WatchTable::default();
        let l1 = UndoWatch::arm();
        let e = l1.epoch();
        assert!(switch_table.begin(42, 7, true, l1.clone(), t0, e).order);
        let l2 = UndoWatch::arm();
        assert!(!switch_table.begin(42, 9, false, l2.clone(), t0, e).order);
        let l3 = UndoWatch::arm();
        assert!(!switch_table.begin(42, 7, false, l3.clone(), t0, e).order);
        switch_table.finish(42, 7, true, l1, t0);
        assert!(!switch_table.get(42).unwrap().order);
        switch_table.finish(42, 9, false, l2, t0);
        switch_table.finish(42, 7, false, l3, t0);
        assert!(
            switch_table
                .begin(42, 7, true, UndoWatch::arm(), t0, e)
                .order
        );
    }

    #[test]
    fn restore_and_revert_budgets_reset_on_new_action_extension() {
        let mut table = WatchTable::default();
        let mut budget = WatchBudget::default();
        let t0 = Instant::now();
        let undo1 = UndoWatch::arm();
        let epoch = undo1.epoch();

        let started = table.begin(42, 7, true, undo1.clone(), t0, epoch);
        assert!(started.spawn);
        let gen1 = table.get(42).unwrap().generation;

        // Within a single generation, restores and reverts stop at MAX_RESTORES_PER_WATCH.
        let mut restores = 0;
        let mut reverts = 0;
        for _ in 0..(MAX_RESTORES_PER_WATCH + 2) {
            let current = table.get(42).unwrap();
            step_order_watch(
                &current,
                &mut budget,
                true,
                || {
                    reverts += 1;
                    true
                },
                || {
                    restores += 1;
                    true
                },
            );
        }
        assert_eq!(restores, MAX_RESTORES_PER_WATCH);
        assert_eq!(reverts, MAX_RESTORES_PER_WATCH);

        // Finishing the same lease extends the tail without refreshing the
        // budget, so one persistently re-raising popup stays capped.
        let t_drop = t0 + Duration::from_millis(100);
        assert!(!table.finish(42, 7, true, undo1, t_drop));
        assert_eq!(table.get(42).unwrap().generation, gen1);
        assert_eq!(table.get(42).unwrap().until, t_drop + ORDER_WATCH);
        let current = table.get(42).unwrap();
        step_order_watch(
            &current,
            &mut budget,
            true,
            || {
                reverts += 1;
                true
            },
            || {
                restores += 1;
                true
            },
        );
        assert_eq!(restores, MAX_RESTORES_PER_WATCH);
        assert_eq!(reverts, MAX_RESTORES_PER_WATCH);

        // Back-to-back subsequent actions within the 2.5 s tail bump the
        // generation without spawning a second thread, refreshing both budgets.
        for step in 1..=3 {
            let t = t_drop + Duration::from_millis(100 * step);
            let u = UndoWatch::arm();
            assert_eq!(
                table.begin(42, 7, true, u.clone(), t, epoch),
                WatchBegin {
                    order: true,
                    spawn: false,
                }
            );
            let current = table.get(42).unwrap();
            assert_ne!(current.generation, gen1);
            step_order_watch(
                &current,
                &mut budget,
                true,
                || {
                    reverts += 1;
                    true
                },
                || {
                    restores += 1;
                    true
                },
            );
            table.finish(42, 7, true, u, t);
        }
        assert_eq!(restores, MAX_RESTORES_PER_WATCH + 3);
        assert_eq!(reverts, MAX_RESTORES_PER_WATCH + 3);
    }

    #[test]
    fn order_watch_starts_before_drop_and_outlives_blocking_actions() {
        let mut table = WatchTable::default();
        let mut budget = WatchBudget::default();
        let t0 = Instant::now();
        let undo = UndoWatch::arm();
        let epoch = undo.epoch();

        // Watch activates immediately on `begin`, before `finish` (`Lease::drop`).
        assert_eq!(
            table.begin(42, 7, true, undo.clone(), t0, epoch),
            WatchBegin {
                order: true,
                spawn: true,
            }
        );
        let mut restored_during_action = 0;
        let current = table.get(42).unwrap();
        step_order_watch(
            &current,
            &mut budget,
            true,
            || false,
            || {
                restored_during_action += 1;
                true
            },
        );
        assert_eq!(restored_during_action, 1);

        // Even well past `ORDER_WATCH`, a live lease keeps the watch alive.
        let blocking_now = t0 + ORDER_WATCH + Duration::from_secs(10);
        assert_eq!(
            table.poll_deadline(42, blocking_now),
            Some(blocking_now + ORDER_POLL)
        );
        assert!(table.get(42).is_some());

        // Once the lease finishes, the watch stays alive for the full tail and
        // exits only after `t_end + ORDER_WATCH`.
        let t_end = blocking_now + Duration::from_secs(1);
        assert!(!table.finish(42, 7, true, undo, t_end));
        assert_eq!(table.get(42).unwrap().active_leases, 0);
        let near_end = t_end + ORDER_WATCH - Duration::from_millis(5);
        assert_eq!(table.poll_deadline(42, near_end), Some(t_end + ORDER_WATCH));
        assert_eq!(table.poll_deadline(42, t_end + ORDER_WATCH), None);
        assert!(table.get(42).is_none());

        // If thread spawn fails while a lease is live, sticky order is kept and
        // `finish` retries spawning; if spawn fails with no live lease, the
        // entry is removed instead of leaking.
        let u = UndoWatch::arm();
        assert!(table.begin(99, 7, true, u.clone(), t0, epoch).spawn);
        table.spawn_failed(99);
        assert!(table.is_restoring(99, 7, t0, epoch));
        assert!(table.finish(99, 7, true, u, t0));
        table.spawn_failed(99);
        assert!(table.get(99).is_none());
    }
}
