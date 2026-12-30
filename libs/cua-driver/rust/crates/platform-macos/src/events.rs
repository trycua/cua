// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One AX subscription for the authorized native target. NSWorkspace handles
//! process changes, including activation of an unrelated application. No
//! window contents leave the observer.
//!
//! `HIServices` mutates an observer's internal `remoteNotificationDict`
//! unlocked on `_dispatch_main_q` during `AXObserverAddNotification` and
//! `AXObserverRemoveNotification`, while `_XXMIGPostNotification` reads it
//! unlocked on whichever `CFRunLoop` owns the observer's run-loop source.
//! Therefore the source must be attached exclusively to `CFRunLoopGetMain()`
//! via `_dispatch_main_q` FIFO barriers, and [`changed`] performs no AX or
//! WindowServer IPC on the main thread — it forwards retained events to a
//! single bounded `cua-ax-dispatch` worker thread.

use crate::ax::{
    bindings::{self, AXUIElementRef, Ax},
    enablement::{live_process_start_stamp, ProcessStartStamp},
    main_thread::{dispatch_main_uncancellable, main_queue_available, main_queue_pumped},
};
use crate::window_kind::AX_READ_TIMEOUT_SECONDS;
use core_foundation::{
    base::{CFRelease, CFRetain, CFTypeRef, TCFType},
    runloop::{
        kCFRunLoopCommonModes, CFRunLoopAddSource, CFRunLoopGetMain, CFRunLoopRemoveSource,
        CFRunLoopSourceInvalidate, CFRunLoopSourceRef,
    },
    string::{CFString, CFStringRef},
};
use cua_driver_core::desktop_state::{desktop, Bounds, Event, OpenWindowsForPid, Ready, Window};
use std::{
    any::Any,
    collections::HashSet,
    ffi::c_void,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

mod signals;
#[cfg(test)]
pub(crate) use signals::AxSignals;
pub(crate) use signals::{note_displays, AxNotices, AxSignal, AxWait};

const WATCH_WAIT_TIMEOUT: Duration = Duration::from_millis(1000);
const AX_SUBSCRIBE_TIMEOUT_SECONDS: f32 = 1.0;
const AX_OPTIONAL_SUBSCRIBE_TIMEOUT_SECONDS: f32 = 0.25;
const AX_TEARDOWN_TIMEOUT_SECONDS: f32 = 0.25;
const AX_RETRY_INITIAL_BACKOFF: Duration = Duration::from_secs(1);
const AX_RETRY_MAX_BACKOFF: Duration = Duration::from_secs(5);
const AX_SUBSCRIBE_MAX_RETRIES: u32 = 5;
const AX_RETRY_WARN_INTERVAL: Duration = Duration::from_secs(60);
const MAIN_QUEUE_ATTACH_TIMEOUT: Duration = Duration::from_millis(500);
const MAIN_QUEUE_DETACH_TIMEOUT: Duration = Duration::from_millis(500);
const DISPATCH_QUEUE_CAPACITY: usize = 1024;
const OVERFLOW_WARN_INTERVAL: Duration = Duration::from_secs(5);
const OVERFLOW_COALESCE_BATCH: usize = 64;

// Register required notifications first so a transient timeout or permanent
// rejection aborts immediately without issuing optional notification IPCs.
const REQUIRED_NOTIFICATIONS: &[&str] = &[
    "AXFocusedWindowChanged",
    "AXWindowCreated",
    "AXUIElementDestroyed",
];

// Keep focus and geometry notices early so aborting on a later optional timeout
// preserves speculative geometry and focused-element tracking when possible.
const OPTIONAL_NOTIFICATIONS: &[&str] = &[
    "AXFocusedUIElementChanged",
    "AXMoved",
    "AXResized",
    "AXMainWindowChanged",
    "AXApplicationActivated",
    "AXApplicationDeactivated",
    "AXWindowMiniaturized",
    "AXWindowDeminiaturized",
    "AXSheetCreated",
    "AXMenuOpened",
    "AXMenuClosed",
    "AXValueChanged",
    "AXSelectedChildrenChanged",
    "AXSelectedRowsChanged",
    "AXTitleChanged",
];

// Full subscription list in registration order (referenced by `signals` tests).
#[cfg(test)]
const NOTIFICATIONS: &[&str] = &[
    "AXFocusedWindowChanged",
    "AXWindowCreated",
    "AXUIElementDestroyed",
    "AXFocusedUIElementChanged",
    "AXMoved",
    "AXResized",
    "AXMainWindowChanged",
    "AXApplicationActivated",
    "AXApplicationDeactivated",
    "AXWindowMiniaturized",
    "AXWindowDeminiaturized",
    "AXSheetCreated",
    "AXMenuOpened",
    "AXMenuClosed",
    "AXValueChanged",
    "AXSelectedChildrenChanged",
    "AXSelectedRowsChanged",
    "AXTitleChanged",
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ActiveObserver {
    observer_addr: usize,
    generation: u64,
    pid: u32,
    subscribed: bool,
    attached: bool,
    deactivated_registered: bool,
    sheet_created_registered: bool,
    miniaturized_registered: bool,
    deminiaturized_registered: bool,
    main_window_registered: bool,
    menus_registered: bool,
    geometry_registered: bool,
    focused_element_registered: bool,
}

static ACTIVE_OBSERVER: Mutex<Option<ActiveObserver>> = Mutex::new(None);
static CURRENT_GENERATION: AtomicU64 = AtomicU64::new(0);
static FOCUSED_UI_ELEMENT_EPOCH: AtomicU64 = AtomicU64::new(0);
static AX_CALLBACK_EPOCH: AtomicU64 = AtomicU64::new(0);
static DISPATCH_OVERFLOW_DROPPED: AtomicU64 = AtomicU64::new(0);
static FINALIZED_ON_MAIN_COUNT: AtomicU64 = AtomicU64::new(0);
/// Count of `teardown_observer` finalizers queued on `_dispatch_main_q` that
/// have not yet finished executing on OS thread 0.
static PENDING_FINALIZERS: AtomicUsize = AtomicUsize::new(0);

/// Whether `_dispatch_main_q` is pumped, free of timed-out `run_queued`
/// requests, and has no pending `teardown_observer` finalizers waiting behind
/// thread 0.
fn main_queue_ready_for_observer() -> bool {
    main_queue_available() && PENDING_FINALIZERS.load(Ordering::Acquire) == 0
}

fn is_current_generation(generation: u64) -> bool {
    CURRENT_GENERATION.load(Ordering::Acquire) == generation
}

/// Advance the monotonic counter tracking intra-request `AXFocusedUIElement`
/// validity. Lock-free and safe to call from `CFRunLoopGetMain()` or under any
/// cache invalidation hook without nesting mutexes.
pub(crate) fn invalidate_focused_ui_element_epoch() {
    FOCUSED_UI_ELEMENT_EPOCH.fetch_add(1, Ordering::SeqCst);
}

/// Monotonic counter bumped synchronously in the AX callback whenever a
/// non-self, non-content, non-element-focus structural notification (window,
/// sheet, menu, geometry, focus, or activation) is observed, as well as on
/// observer attach and teardown.
pub(crate) fn ax_callback_epoch() -> u64 {
    AX_CALLBACK_EPOCH.load(Ordering::SeqCst)
}

/// Advance the monotonic counter tracking synchronous AX structural/menu/focus
/// callback transitions. Lock-free and safe to call from `CFRunLoopGetMain()`.
pub(crate) fn bump_ax_callback_epoch() {
    AX_CALLBACK_EPOCH.fetch_add(1, Ordering::SeqCst);
}

fn lookup_active_observer(observer_addr: usize) -> Option<ActiveObserver> {
    let guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    guard.filter(|active| active.observer_addr == observer_addr)
}

fn mark_active_observer_attached(observer_addr: usize, generation: u64) {
    let mut guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(active) = guard.as_mut() {
        if active.observer_addr == observer_addr
            && active.generation == generation
            && active.subscribed
            && is_current_generation(generation)
        {
            active.attached = true;
        }
    }
}

/// Generation of the active, attached, subscribed `AXObserver` for `pid` when
/// it registered every focus/sheet/minimize/main-window/menu notification
/// required to invalidate `PrimedKeyWindows`, or `None` otherwise.
pub(crate) fn active_primed_observer_generation(pid: u32) -> Option<u64> {
    let guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .filter(|active| {
            active.pid == pid
                && active.subscribed
                && active.attached
                && active.deactivated_registered
                && active.sheet_created_registered
                && active.miniaturized_registered
                && active.deminiaturized_registered
                && active.main_window_registered
                && active.menus_registered
                && is_current_generation(active.generation)
        })
        .map(|active| active.generation)
}

/// `(pid, generation)` of the currently active, attached, subscribed
/// `AXObserver` when it registered both `AXMoved` and `AXResized`, or `None`
/// otherwise.
pub(crate) fn current_geometry_observer() -> Option<(u32, u64)> {
    let guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .filter(|active| {
            active.subscribed
                && active.attached
                && active.geometry_registered
                && is_current_generation(active.generation)
        })
        .map(|active| (active.pid, active.generation))
}

/// Generation of the active, attached, subscribed `AXObserver` for `pid` when
/// it registered both `AXMoved` and `AXResized`, or `None` otherwise.
pub(crate) fn active_geometry_observer_generation(pid: u32) -> Option<u64> {
    current_geometry_observer()
        .filter(|&(active_pid, _)| active_pid == pid)
        .map(|(_, generation)| generation)
}

/// Generation of the active, attached, subscribed `AXObserver` for `pid` when
/// it registered `AXWindowCreated`, `AXUIElementDestroyed`, and
/// `AXSheetCreated` (required to invalidate the window-parent cache), or `None`
/// otherwise.
pub(crate) fn active_window_parent_observer_generation(pid: u32) -> Option<u64> {
    let guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .filter(|active| {
            active.pid == pid
                && active.subscribed
                && active.attached
                && active.sheet_created_registered
                && is_current_generation(active.generation)
        })
        .map(|active| active.generation)
}

/// Generation of the active, attached, subscribed `AXObserver` for `pid` when
/// it registered `AXWindowCreated`, `AXUIElementDestroyed`, `AXSheetCreated`,
/// `AXMoved`, and `AXResized` (required to retain observer-scoped negative
/// Open/Save panel confirmations), or `None` otherwise.
pub(crate) fn active_panel_observer_generation(pid: u32) -> Option<u64> {
    let guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .filter(|active| {
            active.pid == pid
                && active.subscribed
                && active.attached
                && active.sheet_created_registered
                && active.geometry_registered
                && is_current_generation(active.generation)
        })
        .map(|active| active.generation)
}
/// `(observer_generation, focused_ui_element_epoch)` for `pid` when its active,
/// attached, subscribed `AXObserver` registered `AXFocusedUIElementChanged`, or
/// `None` otherwise.
pub(crate) fn active_focused_element_observer_state(pid: u32) -> Option<(u64, u64)> {
    let guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    let active = (*guard).filter(|active| {
        active.pid == pid
            && active.subscribed
            && active.attached
            && active.focused_element_registered
            && is_current_generation(active.generation)
    })?;
    Some((
        active.generation,
        FOCUSED_UI_ELEMENT_EPOCH.load(Ordering::SeqCst),
    ))
}

fn clear_active_observer(observer_addr: usize) {
    let mut guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some_and(|active| active.observer_addr == observer_addr) {
        *guard = None;
    }
}

struct OwnedObserver(CFTypeRef);

// SAFETY: CoreFoundation reference-counts `AXObserver` objects atomically.
// After `AXObserverAddNotification` / `AXObserverRemoveNotification` return,
// ownership of `OwnedObserver` is transferred solely onto `_dispatch_main_q`
// via `dispatch_main_uncancellable` so its final `CFRelease` always runs on OS
// thread 0 strictly after every prior HIServices block and run-loop callback.
unsafe impl Send for OwnedObserver {}

impl OwnedObserver {
    fn as_ptr(&self) -> CFTypeRef {
        self.0
    }
}

impl Drop for OwnedObserver {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

/// Owned, retained `CFRunLoopSourceRef` safe to pass between the
/// `cua-ax-events` lifecycle thread and `_dispatch_main_q`.
struct RetainedRunLoopSource(CFRunLoopSourceRef);

// SAFETY: CoreFoundation reference-counts run-loop sources atomically and
// documents `CFRunLoopAddSource`, `CFRunLoopRemoveSource`, and
// `CFRunLoopSourceInvalidate` as thread-safe. Callers also serialize attach
// and detach for `AXObserver` sources on `_dispatch_main_q`.
unsafe impl Send for RetainedRunLoopSource {}

impl RetainedRunLoopSource {
    unsafe fn retain(raw: CFRunLoopSourceRef) -> Option<Self> {
        if raw.is_null() {
            return None;
        }
        CFRetain(raw.cast());
        Some(Self(raw))
    }

    fn as_ptr(&self) -> CFRunLoopSourceRef {
        self.0
    }

    fn invalidate(&self) {
        unsafe { CFRunLoopSourceInvalidate(self.0) };
    }
}

impl Clone for RetainedRunLoopSource {
    fn clone(&self) -> Self {
        unsafe { CFRetain(self.0.cast()) };
        Self(self.0)
    }
}

impl Drop for RetainedRunLoopSource {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0.cast()) };
    }
}

struct RawAxEvent {
    generation: u64,
    pid: u32,
    element: Option<Ax>,
    name: String,
}

fn panic_message(payload: &(dyn Any + Send)) -> &str {
    payload
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic payload")
}

struct OverflowReporter {
    last_warn: Option<Instant>,
    suppressed: u64,
    interval: Duration,
}

impl OverflowReporter {
    fn new() -> Self {
        Self::with_interval(OVERFLOW_WARN_INTERVAL)
    }

    fn with_interval(interval: Duration) -> Self {
        Self {
            last_warn: None,
            suppressed: 0,
            interval,
        }
    }

    /// Record `dropped` newly observed overflow drops at `now`. Returns
    /// `Some(total_since_last_warn)` when a rate-limited warning should emit.
    fn record(&mut self, dropped: u64, now: Instant) -> Option<u64> {
        let total = self.suppressed.saturating_add(dropped);
        let should_warn = self
            .last_warn
            .is_none_or(|prev| now.saturating_duration_since(prev) >= self.interval);
        if should_warn {
            self.last_warn = Some(now);
            self.suppressed = 0;
            Some(total)
        } else {
            self.suppressed = total;
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct RetryWarnKey {
    stage: &'static str,
    error: Option<bindings::AXError>,
}

struct RetryWarnLimiter {
    last_key: Option<RetryWarnKey>,
    reporter: OverflowReporter,
}

impl RetryWarnLimiter {
    fn new(interval: Duration) -> Self {
        Self {
            last_key: None,
            reporter: OverflowReporter::with_interval(interval),
        }
    }

    /// Record one retryable failure and return `Some(suppressed)` when a
    /// `WARN` should emit (`suppressed` is the count of omitted warnings since
    /// the last `WARN`). A change in `(stage, error)` emits immediately.
    fn record(&mut self, key: RetryWarnKey, now: Instant) -> Option<u64> {
        if self.last_key.is_some_and(|prev| prev != key) {
            self.last_key = Some(key);
            let suppressed = self.reporter.suppressed;
            self.reporter.last_warn = Some(now);
            self.reporter.suppressed = 0;
            return Some(suppressed);
        }
        self.last_key = Some(key);
        self.reporter
            .record(1, now)
            .map(|total| total.saturating_sub(1))
    }
}

fn try_enqueue_event<T>(
    tx: &mpsc::SyncSender<T>,
    event: T,
    overflow_dropped: &AtomicU64,
    on_drop: impl FnOnce(),
) {
    if let Err(mpsc::TrySendError::Full(event)) = tx.try_send(event) {
        // Record the overflow before retrying so `run_dispatch_loop` cannot
        // drain the queue, observe 0, sleep in `recv()`, and strand the wake.
        overflow_dropped.fetch_add(1, Ordering::SeqCst);
        if tx.try_send(event).is_ok() {
            let mut current = overflow_dropped.load(Ordering::Acquire);
            while let Some(next) = current.checked_sub(1) {
                match overflow_dropped.compare_exchange_weak(
                    current,
                    next,
                    Ordering::AcqRel,
                    Ordering::Acquire,
                ) {
                    Ok(_) => break,
                    Err(observed) => current = observed,
                }
            }
        } else {
            // Invalidate non-IPC caches immediately on drop instead of waiting
            // for `run_dispatch_loop` to drain up to `OVERFLOW_COALESCE_BATCH`
            // potentially blocking events.
            on_drop();
        }
    }
}

fn run_dispatch_loop<T>(
    rx: mpsc::Receiver<T>,
    overflow_dropped: &AtomicU64,
    mut handle: impl FnMut(T),
    mut on_overflow: impl FnMut(),
) {
    let mut reporter = OverflowReporter::new();
    let mut flush_overflow = || {
        let dropped = overflow_dropped.swap(0, Ordering::SeqCst);
        if dropped == 0 {
            return;
        }
        if let Some(total) = reporter.record(dropped, Instant::now()) {
            tracing::warn!(
                dropped = total,
                capacity = DISPATCH_QUEUE_CAPACITY,
                "AX event dispatch queue overflowed; triggering window-list reconciliation"
            );
        }
        if let Err(payload) =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(&mut on_overflow))
        {
            tracing::error!(
                panic = panic_message(payload.as_ref()),
                "panic while signaling AX event dispatch overflow"
            );
        }
    };

    while let Ok(mut raw) = rx.recv() {
        let mut batch = 0usize;
        loop {
            if let Err(payload) =
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| handle(raw)))
            {
                tracing::error!(
                    panic = panic_message(payload.as_ref()),
                    "panic while dispatching AX event"
                );
            }
            batch += 1;
            if batch >= OVERFLOW_COALESCE_BATCH {
                flush_overflow();
                batch = 0;
            }
            match rx.try_recv() {
                Ok(next) => raw = next,
                Err(mpsc::TryRecvError::Empty) => {
                    flush_overflow();
                    break;
                }
                Err(mpsc::TryRecvError::Disconnected) => {
                    flush_overflow();
                    return;
                }
            }
        }
    }
    flush_overflow();
}

fn invalidate_caches_on_dispatch_drop() {
    invalidate_focused_ui_element_epoch();
    bump_ax_callback_epoch();
    crate::windows::invalidate_window_description_cache();
    crate::windows::invalidate_panel_negative_cache();
    crate::capture::invalidate_window_parent_cache();
    crate::input::skylight::invalidate_primed_key_windows();
}

fn enqueue_or_invalidate_event<T>(
    sender: Option<&mpsc::SyncSender<T>>,
    event: T,
    overflow_dropped: &AtomicU64,
) {
    if let Some(tx) = sender {
        try_enqueue_event(
            tx,
            event,
            overflow_dropped,
            invalidate_caches_on_dispatch_drop,
        );
    } else {
        invalidate_caches_on_dispatch_drop();
    }
}

fn recover_from_dispatch_overflow(target_desktop: &cua_driver_core::desktop_state::DesktopState) {
    invalidate_caches_on_dispatch_drop();
    target_desktop.notice(Event::WindowList, None);
}

fn dispatch_sender() -> Option<&'static mpsc::SyncSender<RawAxEvent>> {
    static DISPATCH_TX: OnceLock<Option<mpsc::SyncSender<RawAxEvent>>> = OnceLock::new();
    DISPATCH_TX
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<RawAxEvent>(DISPATCH_QUEUE_CAPACITY);
            match std::thread::Builder::new()
                .name("cua-ax-dispatch".into())
                .spawn(move || {
                    run_dispatch_loop(rx, &DISPATCH_OVERFLOW_DROPPED, handle_raw_event, || {
                        recover_from_dispatch_overflow(desktop());
                    });
                }) {
                Ok(_) => Some(tx),
                Err(error) => {
                    tracing::warn!(%error, "could not spawn AX event dispatch thread");
                    None
                }
            }
        })
        .as_ref()
}

/// Restores an `AXUIElementRef` to the process/system default messaging timeout
/// (`0.0`) on drop so a short probe budget never leaks past this scope.
struct ScopedMessagingTimeout {
    element: AXUIElementRef,
}

impl ScopedMessagingTimeout {
    /// # Safety
    ///
    /// `element` must remain a valid, non-null `AXUIElementRef` until the guard
    /// drops.
    unsafe fn new(element: AXUIElementRef, timeout_seconds: f32) -> Self {
        let _ = bindings::AXUIElementSetMessagingTimeout(element, timeout_seconds);
        Self { element }
    }
}

impl Drop for ScopedMessagingTimeout {
    fn drop(&mut self) {
        unsafe {
            let _ = bindings::AXUIElementSetMessagingTimeout(self.element, 0.0);
        }
    }
}

fn rounded_bounds(info: &crate::windows::WindowDescription) -> Option<Bounds> {
    info.is_on_screen.then(|| rounded(&info.bounds))
}

fn rounded(bounds: &crate::windows::WindowBounds) -> Bounds {
    (
        bounds.x.round() as i32,
        bounds.y.round() as i32,
        bounds.width.round() as i32,
        bounds.height.round() as i32,
    )
}

fn window_bounds(id: u64) -> Option<Bounds> {
    rounded_bounds(&crate::windows::describe_window(id as u32)?)
}

/// Seed an already-observed window description into `DesktopState` without
/// issuing any WindowServer IPC.
pub(crate) fn adopt_observed_window(info: &crate::windows::WindowDescription) {
    if info.window_id != 0 {
        // A pid WindowServer cannot name stays zero, never another process.
        let pid = u32::try_from(info.pid).unwrap_or(0);
        let window = Window {
            pid,
            id: info.window_id.into(),
        };
        desktop().adopt(window, rounded_bounds(info));
    }
}

fn invalidate_cache_for_ax_notification(name: &str, window_id: u64, is_non_window_role: bool) {
    match name {
        "AXMoved" | "AXResized" | "AXWindowMiniaturized" | "AXWindowDeminiaturized" => {
            if is_non_window_role {
                return;
            }
            if let Ok(wid) = u32::try_from(window_id) {
                if wid != 0 {
                    crate::windows::invalidate_window_description(wid);
                    crate::windows::invalidate_panel_negative_window(wid);
                } else {
                    crate::windows::invalidate_window_description_cache();
                    crate::windows::invalidate_panel_negative_cache();
                }
            }
        }
        "AXUIElementDestroyed" | "AXWindowCreated" => {
            if is_non_window_role {
                return;
            }
            if let Ok(wid) = u32::try_from(window_id) {
                if wid != 0 {
                    crate::windows::invalidate_window_description(wid);
                    crate::windows::invalidate_panel_negative_window(wid);
                    crate::capture::invalidate_window_parent(wid);
                } else {
                    crate::windows::invalidate_window_description_cache();
                    crate::windows::invalidate_panel_negative_cache();
                    crate::capture::invalidate_window_parent_cache();
                }
            }
        }
        "AXSheetCreated" => {
            crate::windows::invalidate_window_description_cache();
            crate::windows::invalidate_panel_negative_cache();
            crate::capture::invalidate_window_parent_cache();
        }
        _ => {}
    }
}

type Callback = unsafe extern "C" fn(CFTypeRef, AXUIElementRef, CFStringRef, *mut c_void);
#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXObserverCreate(pid: i32, callback: Callback, observer: *mut CFTypeRef) -> i32;
    fn AXObserverAddNotification(
        observer: CFTypeRef,
        app: AXUIElementRef,
        name: CFStringRef,
        context: *mut c_void,
    ) -> i32;
    fn AXObserverRemoveNotification(
        observer: CFTypeRef,
        app: AXUIElementRef,
        name: CFStringRef,
    ) -> i32;
    fn AXObserverGetRunLoopSource(observer: CFTypeRef) -> CFRunLoopSourceRef;
}

/// Runs strictly on `CFRunLoopGetMain()` (OS thread 0). Performs zero AX IPC
/// or WindowServer calls; matches the active observer without touching
/// `refcon` (which is always registered as null) and forwards retained data
/// non-blockingly to `cua-ax-dispatch`.
unsafe extern "C" fn changed(
    observer: CFTypeRef,
    element: AXUIElementRef,
    name: CFStringRef,
    _data: *mut c_void,
) {
    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        if observer.is_null() || name.is_null() {
            return;
        }
        let Some(active) = lookup_active_observer(observer as usize) else {
            return;
        };
        let name = unsafe { CFString::wrap_under_get_rule(name) }.to_string();
        if note_ax_notification_in_callback(active.pid, name.as_str()) {
            return;
        }
        let element = unsafe { Ax::retain(element) };
        let event = RawAxEvent {
            generation: active.generation,
            pid: active.pid,
            element,
            name,
        };
        enqueue_or_invalidate_event(dispatch_sender(), event, &DISPATCH_OVERFLOW_DROPPED);
    }));
}

/// Apply synchronous, non-IPC invalidations on `CFRunLoopGetMain()` so focus
/// changes, primed-window, and sheet parent-cache invalidations do not wait
/// behind queued blocking events on `cua-ax-dispatch`, and wake the [`AxWait`]s
/// armed for it. Returns
/// `true` when the notification is fully handled here and should not be
/// enqueued: focused-element, value, selection and title changes.
fn note_ax_notification_in_callback(pid: u32, name: &str) -> bool {
    // Changes inside a window: no structure moves, so nothing is dispatched.
    let content = matches!(
        name,
        "AXValueChanged" | "AXSelectedChildrenChanged" | "AXSelectedRowsChanged" | "AXTitleChanged"
    );
    let handled = content || name == "AXFocusedUIElementChanged";
    if pid == std::process::id() {
        return handled;
    }
    if !content && !matches!(name, "AXMoved" | "AXResized") {
        invalidate_focused_ui_element_epoch();
    }
    // Bump synchronously for every non-content, non-element-focus notification
    // (window, sheet, menu, geometry, focus, activation) so observer-fenced
    // `OnScreenWindows` snapshots do not wait behind queued `cua-ax-dispatch` work.
    if !handled {
        bump_ax_callback_epoch();
    }
    if matches!(
        name,
        "AXApplicationDeactivated"
            | "AXFocusedWindowChanged"
            | "AXMainWindowChanged"
            | "AXWindowMiniaturized"
            | "AXWindowDeminiaturized"
            | "AXSheetCreated"
            | "AXMenuOpened"
            | "AXMenuClosed"
    ) {
        crate::input::skylight::invalidate_primed_key_windows();
    }
    if name == "AXSheetCreated" {
        crate::capture::invalidate_window_parent_cache();
        crate::windows::invalidate_panel_negative_cache();
    } else if matches!(
        name,
        "AXWindowCreated"
            | "AXUIElementDestroyed"
            | "AXMoved"
            | "AXResized"
            | "AXWindowMiniaturized"
            | "AXWindowDeminiaturized"
    ) {
        if let Ok(pid_i32) = i32::try_from(pid) {
            crate::windows::invalidate_panel_negative_for_pid(pid_i32);
        } else {
            crate::windows::invalidate_panel_negative_cache();
        }
    }
    // Last, so a woken waiter never reads a cache this notice retires.
    signals::note(pid, name);
    handled
}

/// Ignore AX events for `cua-driver`'s own process or registered cursor-overlay
/// windows so ordering/updating the overlay never bumps `DesktopState` epochs.
fn should_ignore_overlay_ax_event(
    pid: u32,
    window_id: u64,
    is_overlay: impl FnOnce(u32) -> bool,
) -> bool {
    pid == std::process::id() || (window_id != 0 && u32::try_from(window_id).is_ok_and(is_overlay))
}

fn handle_raw_event(raw: RawAxEvent) {
    if !is_current_generation(raw.generation) {
        return;
    }
    let pid = raw.pid;
    if pid == std::process::id() {
        return;
    }
    let element = raw.element;
    let _timeout = element
        .as_deref()
        .map(|el| unsafe { ScopedMessagingTimeout::new(*el, AX_READ_TIMEOUT_SECONDS) });
    let id = element
        .as_deref()
        .and_then(|el| unsafe { bindings::ax_get_window_id(*el) })
        .unwrap_or_default()
        .into();
    if should_ignore_overlay_ax_event(pid, id, crate::cursor::overlay::is_overlay_window) {
        return;
    }
    let window = Window { pid, id };
    let is_window = || {
        element
            .as_deref()
            .and_then(|el| unsafe { bindings::copy_string_attr(*el, "AXRole") })
            .as_deref()
            == Some("AXWindow")
    };
    let event = match raw.name.as_str() {
        // A background application can change its key window without
        // acquiring global input. AX sometimes supplies the application
        // object, so resolve its focused window in that case.
        "AXFocusedWindowChanged"
            if crate::input::skylight::front_process_pid() == Some(pid as i32) =>
        {
            let id = if id == 0 {
                bindings::focused_window_id_of_pid(pid as i32).map_or(0, |w| w.own.into())
            } else {
                id
            };
            if should_ignore_overlay_ax_event(pid, id, crate::cursor::overlay::is_overlay_window) {
                return;
            }
            crate::input::skylight::invalidate_primed_key_windows();
            crate::cursor::overlay::request_repin();
            Event::Focus(Window { pid, id })
        }
        "AXApplicationActivated" => {
            crate::apps::invalidate_frontmost_pid_cache();
            Event::Configure(Window { pid, id: 0 })
        }
        "AXApplicationDeactivated" => {
            crate::apps::invalidate_frontmost_pid_cache();
            crate::input::skylight::invalidate_primed_key_windows();
            Event::Configure(Window { pid, id: 0 })
        }
        "AXFocusedWindowChanged" | "AXMainWindowChanged" => {
            crate::input::skylight::invalidate_primed_key_windows();
            crate::cursor::overlay::request_repin();
            Event::Configure(Window { pid, id: 0 })
        }
        "AXWindowMiniaturized" | "AXWindowDeminiaturized" => {
            invalidate_cache_for_ax_notification(raw.name.as_str(), id, false);
            crate::input::skylight::invalidate_primed_key_windows();
            crate::cursor::overlay::request_repin();
            Event::Configure(window)
        }
        // `_AXUIElementGetWindow` maps child controls (e.g. DOM text nodes
        // reflowing while typing in Electron) to their enclosing window id,
        // and Chromium can emit spurious AXMoved/AXResized notifications on
        // the window itself without changing its WindowServer bounds.
        "AXMoved" | "AXResized" if id != 0 && is_window() => {
            invalidate_cache_for_ax_notification(raw.name.as_str(), id, false);
            let bounds = window_bounds(id);
            if is_current_generation(raw.generation) {
                desktop().notice(Event::Configure(window), bounds);
            }
            return;
        }
        // Ignore offscreen/zero-size helper windows, lazy AXWindowCreated
        // notifications emitted for windows that were already open, and
        // non-focus-taking auxiliary popups (such as Chrome's omnibox
        // suggestion dropdown) while another window of the same app stays
        // focused. Read AXModal once under the element messaging timeout so
        // modal windows still publish Event::Modal and unreadable AXModal
        // fails closed into Event::Open.
        "AXWindowCreated" => {
            invalidate_cache_for_ax_notification("AXWindowCreated", id, false);
            let ax_modal = element
                .as_deref()
                .and_then(|el| unsafe { bindings::copy_bool_attr(*el, "AXModal") });
            if ax_modal == Some(true) {
                crate::input::skylight::invalidate_primed_key_windows();
                crate::cursor::overlay::request_repin();
                Event::Modal(window)
            } else {
                let window_id = id as u32;
                let Some(info) = (window_id != 0)
                    .then(|| crate::windows::describe_window(window_id))
                    .flatten()
                else {
                    crate::input::skylight::invalidate_primed_key_windows();
                    return;
                };
                let Some(rect) = rounded_bounds(&info) else {
                    crate::input::skylight::invalidate_primed_key_windows();
                    return;
                };
                if desktop().is_open(id) || rect.2 < 2 || rect.3 < 2 {
                    return;
                }
                if element.as_deref().is_some_and(|el| unsafe {
                    crate::window_kind::opens_passively(*el, pid as i32, &info)
                }) {
                    if is_current_generation(raw.generation) {
                        desktop().ignore_popup(id);
                    }
                    return;
                }
                crate::input::skylight::invalidate_primed_key_windows();
                if is_current_generation(raw.generation) {
                    crate::cursor::overlay::request_repin();
                    desktop().notice(Event::Open(window), Some(rect));
                }
                return;
            }
        }
        // Destroyed child elements also carry the parent window's id; ignore
        // them while the window itself still exists in WindowServer.
        "AXUIElementDestroyed" => {
            let is_non_window = element
                .as_deref()
                .and_then(|el| unsafe { bindings::copy_string_attr(*el, "AXRole") })
                .as_deref()
                .is_some_and(|role| role != "AXWindow");
            if is_non_window {
                return;
            }
            if id != 0 {
                invalidate_cache_for_ax_notification("AXUIElementDestroyed", id, false);
                let exists = u32::try_from(id)
                    .ok()
                    .and_then(crate::windows::describe_window)
                    .is_some();
                if exists {
                    return;
                }
                crate::input::skylight::invalidate_primed_key_windows();
                Event::Close(window)
            } else {
                // A destroyed element can no longer report its role or window,
                // so web content churn (a selection, a scroll, a drag) looks
                // like this too. Publish only the windows of this process that
                // WindowServer no longer has; a pid-wide close would void a
                // validated target that is still open.
                let outcome = resolve_id_less_destroy(
                    desktop().open_windows_for_pid(pid),
                    crate::windows::windows_present_in_window_server,
                );
                apply_id_less_destroy(pid, outcome, |closed| {
                    if is_current_generation(raw.generation) {
                        desktop().notice(Event::Close(closed), None);
                    }
                });
                return;
            }
        }
        "AXMenuOpened" => {
            bump_ax_callback_epoch();
            crate::windows::clear_on_screen_cache();
            crate::input::skylight::invalidate_primed_key_windows();
            Event::Menu(window, true)
        }
        "AXMenuClosed" => {
            bump_ax_callback_epoch();
            crate::windows::clear_on_screen_cache();
            crate::input::skylight::invalidate_primed_key_windows();
            Event::Menu(window, false)
        }
        // Attached sheets (such as NSAlert) can raise their parent window
        // without emitting AXWindowCreated. Publish a stacking/inventory wake
        // so watchers re-read native state promptly without emitting an
        // unpaired Modal/Open (AXUIElementDestroyed drops non-AXWindow roles)
        // or revoking an active focus loan.
        "AXSheetCreated" => {
            invalidate_cache_for_ax_notification("AXSheetCreated", id, false);
            crate::input::skylight::invalidate_primed_key_windows();
            crate::cursor::overlay::request_repin();
            Event::WindowList
        }
        _ => return,
    };
    if is_current_generation(raw.generation) {
        desktop().notice(event, None);
    }
}

/// What a destroy notice that names no window means for its process.
#[derive(Debug, PartialEq, Eq)]
enum IdLessDestroy {
    /// Every window it may refer to still exists: content churn.
    Churn,
    /// These windows are gone, ascending.
    Vanished(Vec<u64>),
    /// Which window went away cannot be told, so the whole process closes.
    Unresolved,
}

/// Check every window `known` lists against WindowServer in one lookup.
/// An id no `CGWindowID` can hold names no live window.
fn resolve_id_less_destroy(
    known: OpenWindowsForPid,
    present: impl FnOnce(&[u32]) -> Option<HashSet<u32>>,
) -> IdLessDestroy {
    if known.ids.is_empty() {
        return if known.unscoped_loan {
            IdLessDestroy::Unresolved
        } else {
            IdLessDestroy::Churn
        };
    }
    let asked: Vec<u32> = known
        .ids
        .iter()
        .filter_map(|&id| u32::try_from(id).ok())
        .collect();
    let Some(present) = present(&asked) else {
        return IdLessDestroy::Unresolved;
    };
    let vanished: Vec<u64> = known
        .ids
        .into_iter()
        .filter(|&id| !u32::try_from(id).is_ok_and(|id| present.contains(&id)))
        .collect();
    if vanished.is_empty() {
        IdLessDestroy::Churn
    } else {
        IdLessDestroy::Vanished(vanished)
    }
}

/// Invalidate only the cached metadata of windows that are gone (or all cached
/// entries when the vanished window cannot be resolved), and hand each close to
/// `publish`.
fn apply_id_less_destroy(pid: u32, outcome: IdLessDestroy, publish: impl Fn(Window)) {
    match outcome {
        IdLessDestroy::Churn => {}
        IdLessDestroy::Vanished(ids) => {
            crate::input::skylight::invalidate_primed_key_windows();
            for id in ids {
                if let Ok(window_id) = u32::try_from(id) {
                    crate::windows::invalidate_window_description(window_id);
                    crate::windows::invalidate_panel_negative_window(window_id);
                    crate::capture::invalidate_window_parent(window_id);
                }
                publish(Window { pid, id });
            }
        }
        IdLessDestroy::Unresolved => {
            crate::windows::invalidate_window_description_cache();
            crate::windows::invalidate_panel_negative_cache();
            crate::capture::invalidate_window_parent_cache();
            crate::input::skylight::invalidate_primed_key_windows();
            publish(Window { pid, id: 0 });
        }
    }
}

/// Tell `target_desktop` what the target's app has open.
fn seed_open_windows(
    target_desktop: &cua_driver_core::desktop_state::DesktopState,
    target: Window,
    on_screen: &[crate::windows::WindowDescription],
) {
    let own = on_screen
        .iter()
        .filter(|w| w.layer == 0 && w.pid as u32 == target.pid);
    target_desktop.seed(own.map(|w| {
        let window = Window {
            pid: target.pid,
            id: w.window_id.into(),
        };
        (window, Some(rounded(&w.bounds)))
    }));
}

fn seed_and_adopt_from_cache(
    target_desktop: &cua_driver_core::desktop_state::DesktopState,
    target: Window,
) {
    let on_screen: Vec<_> = crate::windows::cached_descriptions_for_pid(target.pid as i32)
        .into_iter()
        .filter(|w| w.is_on_screen)
        .collect();
    seed_open_windows(target_desktop, target, &on_screen);
    if target.id != 0 {
        let cached = crate::windows::cached_window_description(target.id as u32)
            .as_ref()
            .and_then(rounded_bounds);
        target_desktop.adopt(target, cached);
    }
}

/// Attach `AXObserver` for `target.pid` and seed/adopt strictly from the
/// process-local window description cache with zero WindowServer IPC on both
/// the caller thread and `cua-ax-events`.
fn watch_on_desktop(
    target_desktop: &'static cua_driver_core::desktop_state::DesktopState,
    target: Window,
    has_main_queue: fn() -> bool,
    run_subscribe: impl FnOnce(u32, Ready) + Send + 'static,
) {
    let pid = target.pid;
    target_desktop.feed("cua-ax-events", pid, WATCH_WAIT_TIMEOUT, move |ready| {
        if !has_main_queue() {
            return;
        }
        crate::input::skylight::invalidate_primed_key_windows();
        seed_and_adopt_from_cache(target_desktop, target);
        run_subscribe(pid, ready);
    });
    if target.id != 0 {
        let cached = crate::windows::cached_window_description(target.id as u32)
            .as_ref()
            .and_then(rounded_bounds);
        target_desktop.adopt(target, cached);
    }
}

pub fn watch(target: Window) {
    // Guard against self-deadlock: `feed()` waits on `cua-ax-events`, which
    // attaches and detaches the observer source on `_dispatch_main_q`.
    if objc2_foundation::MainThreadMarker::new().is_some() {
        return;
    }
    crate::focus_steal::observe();
    let pid = target.pid;
    if pid == 0 || pid > i32::MAX as u32 || !unsafe { bindings::AXIsProcessTrusted() } {
        return;
    }
    let target_desktop = desktop();
    watch_on_desktop(
        target_desktop,
        target,
        main_queue_pumped,
        move |pid, ready| {
            subscribe_on_desktop(target_desktop, pid, ready);
        },
    );
}

fn remove_notifications(observer: &OwnedObserver, app: &Ax, registered: &[&'static str]) {
    if registered.is_empty() {
        return;
    }
    let _timeout = unsafe { ScopedMessagingTimeout::new(**app, AX_TEARDOWN_TIMEOUT_SECONDS) };
    for name in registered {
        unsafe {
            let _ = AXObserverRemoveNotification(
                observer.as_ptr(),
                **app,
                CFString::new(name).as_concrete_TypeRef(),
            );
        }
    }
}

fn teardown_observer(
    source: Option<RetainedRunLoopSource>,
    app: Ax,
    observer: OwnedObserver,
    registered: &[&'static str],
    aborted: Option<&AtomicBool>,
) {
    let observer_addr = observer.as_ptr() as usize;

    // 1. Invalidate the generation, prevent any still-queued attach block from
    //    attaching late, and clear `ACTIVE_OBSERVER` if it still names this
    //    observer. Safe against address reuse because `observer` stays alive
    //    until the finalizer below releases it on OS thread 0.
    CURRENT_GENERATION.fetch_add(1, Ordering::AcqRel);
    bump_ax_callback_epoch();
    crate::input::skylight::invalidate_primed_key_windows();
    crate::windows::clear_on_screen_cache();
    crate::windows::invalidate_panel_negative_cache();
    crate::capture::invalidate_window_parent_cache();
    if let Some(aborted) = aborted {
        aborted.store(true, Ordering::Release);
    }
    clear_active_observer(observer_addr);

    // 2. Unregister every notification added above while `observer` and `app`
    //    are still owned here, enqueueing HIServices's
    //    `___AXObserverRemoveNotificationAndCheckRemote_block_invoke` blocks
    //    onto `_dispatch_main_q`.
    remove_notifications(&observer, &app, registered);

    // 3. Hand ownership of `(source, app, observer)` to an uncancellable
    //    `_dispatch_main_q` finalizer (bypassing `STALLED_IN_FLIGHT`). Strict
    //    FIFO order guarantees every prior attach block, `_XXMIGPostNotification`
    //    callout, and HIServices add/remove block has already completed before
    //    invalidation and `CFRelease` run on OS thread 0.
    PENDING_FINALIZERS.fetch_add(1, Ordering::AcqRel);
    let pending_guard = PendingFinalizerGuard;
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    dispatch_main_uncancellable(move || {
        let pending_guard = pending_guard;
        clear_active_observer(observer_addr);
        if let Some(source) = source {
            unsafe {
                CFRunLoopRemoveSource(CFRunLoopGetMain(), source.as_ptr(), kCFRunLoopCommonModes);
            }
            source.invalidate();
            drop(source);
        }
        drop(app);
        drop(observer);
        if objc2_foundation::MainThreadMarker::new().is_some() {
            FINALIZED_ON_MAIN_COUNT.fetch_add(1, Ordering::AcqRel);
        }
        drop(pending_guard);
        let _ = done_tx.try_send(());
    });

    // 4. Wait up to `MAIN_QUEUE_DETACH_TIMEOUT` for thread 0 to finalize. If
    //    the main thread is transiently stalled, return cleanly without
    //    invalidating or releasing off-thread; `_dispatch_main_q` retains full
    //    ownership and frees them in FIFO order once thread 0 resumes.
    if done_rx.recv_timeout(MAIN_QUEUE_DETACH_TIMEOUT).is_err() {
        tracing::warn!(
            timeout_ms = MAIN_QUEUE_DETACH_TIMEOUT.as_millis() as u64,
            "timed out waiting for AXObserver main-queue finalizer; cleanup remains queued on thread 0"
        );
    }
}

struct PendingFinalizerGuard;

impl Drop for PendingFinalizerGuard {
    fn drop(&mut self) {
        PENDING_FINALIZERS.fetch_sub(1, Ordering::AcqRel);
    }
}

#[derive(Clone, Copy, Default)]
struct OptionalRegistrations {
    deactivated: bool,
    sheet_created: bool,
    miniaturized: bool,
    deminiaturized: bool,
    main_window: bool,
    menu_opened: bool,
    menu_closed: bool,
    moved: bool,
    resized: bool,
    focused_element: bool,
}

impl OptionalRegistrations {
    fn record(&mut self, name: &str) {
        match name {
            "AXApplicationDeactivated" => self.deactivated = true,
            "AXSheetCreated" => self.sheet_created = true,
            "AXWindowMiniaturized" => self.miniaturized = true,
            "AXWindowDeminiaturized" => self.deminiaturized = true,
            "AXMainWindowChanged" => self.main_window = true,
            "AXMenuOpened" => self.menu_opened = true,
            "AXMenuClosed" => self.menu_closed = true,
            "AXMoved" => self.moved = true,
            "AXResized" => self.resized = true,
            "AXFocusedUIElementChanged" => self.focused_element = true,
            _ => {}
        }
    }
}

fn should_abort_optional_notifications(status: bindings::AXError) -> bool {
    matches!(
        status,
        bindings::kAXErrorCannotComplete
            | bindings::kAXErrorAPIDisabled
            | bindings::kAXErrorInvalidUIElement
    )
}

/// Register optional notifications in order until all complete, the caller is
/// stopped, or a timeout/fatal AX error occurs. Returns `Some((name, status))`
/// when stopped early by an AX error.
fn register_optional_notifications(
    names: &[&'static str],
    registered: &mut Vec<&'static str>,
    flags: &mut OptionalRegistrations,
    mut is_active: impl FnMut() -> bool,
    mut add_notification: impl FnMut(&'static str) -> bindings::AXError,
) -> Option<(&'static str, bindings::AXError)> {
    for &name in names {
        if !is_active() {
            return None;
        }
        let status = add_notification(name);
        if status == bindings::kAXErrorSuccess {
            registered.push(name);
            flags.record(name);
        } else if should_abort_optional_notifications(status) {
            return Some((name, status));
        }
    }
    None
}

#[derive(Clone, Copy)]
struct RetryBackoff {
    initial: Duration,
    max: Duration,
    max_retries: u32,
}

const DEFAULT_RETRY_BACKOFF: RetryBackoff = RetryBackoff {
    initial: AX_RETRY_INITIAL_BACKOFF,
    max: AX_RETRY_MAX_BACKOFF,
    max_retries: AX_SUBSCRIBE_MAX_RETRIES,
};

fn retry_backoff_delay(step: u32, backoff: RetryBackoff) -> Duration {
    let shift = step.saturating_sub(1).min(16);
    backoff
        .initial
        .saturating_mul(1u32 << shift)
        .min(backoff.max)
}

fn retry_stage_timeout_ms(stage: &str) -> Option<u64> {
    match stage {
        "attach" => Some(MAIN_QUEUE_ATTACH_TIMEOUT.as_millis() as u64),
        "add_notification" => Some((AX_SUBSCRIBE_TIMEOUT_SECONDS * 1000.0) as u64),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProcessIdentityProbe {
    Live(ProcessStartStamp),
    PermissionDenied,
    DeadOrZombie,
}

fn probe_process_identity(pid: u32) -> ProcessIdentityProbe {
    let Some(pid) = i32::try_from(pid).ok().filter(|&p| p > 0) else {
        return ProcessIdentityProbe::DeadOrZombie;
    };
    if let Some(stamp) = live_process_start_stamp(pid) {
        return ProcessIdentityProbe::Live(stamp);
    }
    // Distinguish a cross-user process (`EPERM`) from an exited (`ESRCH`) or
    // un-reaped zombie (`kill == 0` while `PROC_PIDTBSDINFO` rejected it).
    // SAFETY: signal 0 does not deliver a signal.
    if unsafe { libc::kill(pid, 0) } != 0
        && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    {
        ProcessIdentityProbe::PermissionDenied
    } else {
        ProcessIdentityProbe::DeadOrZombie
    }
}

/// Whether `pid` still refers to the same live, non-zombie process incarnation
/// captured at subscription start. Returns `false` when `expected` is `None`
/// (e.g. a cross-user `EPERM` process whose identity cannot be verified), on
/// PID reuse, on zombies (`SZOMB`), on `ESRCH`, or on `EPERM`.
fn is_same_live_process(pid: u32, expected: Option<ProcessStartStamp>) -> bool {
    let Some(expected) = expected else {
        return false;
    };
    i32::try_from(pid).ok().and_then(live_process_start_stamp) == Some(expected)
}

fn is_permanent_ax_error(error: bindings::AXError) -> bool {
    matches!(
        error,
        bindings::kAXErrorAPIDisabled
            | bindings::kAXErrorIllegalArgument
            | bindings::kAXErrorNotificationUnsupported
            | bindings::kAXErrorNotImplemented
    )
}

struct RetryChannel {
    desktop: &'static cua_driver_core::desktop_state::DesktopState,
    stopped: Arc<AtomicBool>,
    stop_rx: mpsc::Receiver<()>,
}

/// Ownership of the current `DesktopState` feed slot across the initial
/// attempt and any subsequent bounded backoff retries.
///
/// On the first transient failure, [`Self::enter_backoff`] installs a wakeable
/// `stop` callback via `ready.up(false, stop)` so synchronous `feed()` callers
/// return `false` immediately, same-PID `feed()` calls do not spawn duplicate
/// threads, and scope switches wake the sleeping backoff immediately. Unlike
/// the old implementation, the loop never parks forever when disconnected: it
/// exits cleanly once retries are exhausted so a later `watch()` can retry.
enum SubscribeSlot {
    Initial(Ready),
    Retrying(RetryChannel),
}

impl SubscribeSlot {
    fn is_stopped(&self) -> bool {
        match self {
            Self::Initial(_) => false,
            Self::Retrying(channel) => channel.stopped.load(Ordering::Acquire),
        }
    }

    fn enter_backoff(
        self,
        target_desktop: &'static cua_driver_core::desktop_state::DesktopState,
    ) -> Option<RetryChannel> {
        match self {
            Self::Retrying(channel) => {
                (!channel.stopped.load(Ordering::Acquire)).then_some(channel)
            }
            Self::Initial(ready) => {
                let stopped = Arc::new(AtomicBool::new(false));
                let stop_flag = Arc::clone(&stopped);
                let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
                if ready.up(false, move || {
                    stop_flag.store(true, Ordering::Release);
                    let _ = stop_tx.try_send(());
                }) && !stopped.load(Ordering::Acquire)
                {
                    Some(RetryChannel {
                        desktop: target_desktop,
                        stopped,
                        stop_rx,
                    })
                } else {
                    None
                }
            }
        }
    }

    /// Commit a connected observer (or an unsubscribed test observer when
    /// `subscribed == false`), invoke `on_active` once active, and park until
    /// stopped. When recovering on a retry slot, always publishes
    /// `Event::Disconnected` before returning so a concurrent stop cannot leave
    /// `connected = true` before the replacement source spawns.
    fn activate_and_wait(self, subscribed: bool, on_active: impl FnOnce()) {
        match self {
            Self::Initial(ready) => {
                let stopped = Arc::new(AtomicBool::new(false));
                let stop_flag = Arc::clone(&stopped);
                let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
                if ready.up(subscribed, move || {
                    stop_flag.store(true, Ordering::Release);
                    let _ = stop_tx.try_send(());
                }) {
                    if subscribed && !stopped.load(Ordering::Acquire) {
                        on_active();
                    }
                    let _ = stop_rx.recv();
                }
            }
            Self::Retrying(channel) => {
                if subscribed && !channel.stopped.load(Ordering::Acquire) {
                    on_active();
                    channel.desktop.publish(Event::Connected);
                    if !channel.stopped.load(Ordering::Acquire) {
                        let _ = channel.stop_rx.recv();
                    }
                    channel.desktop.publish(Event::Disconnected);
                }
            }
        }
    }
}

enum SubscribeAttempt {
    /// Subscription ran and stopped cleanly, or was stopped/superseded.
    Done,
    /// Non-retryable failure; the slot has already been dropped.
    Permanent,
    /// Transient failure; any partial observer has already been torn down and
    /// `slot` is returned so the caller can sleep in bounded backoff and retry.
    Retryable {
        slot: SubscribeSlot,
        stage: &'static str,
        notification: Option<&'static str>,
        error: Option<bindings::AXError>,
        elapsed_ms: u64,
    },
}

#[allow(clippy::too_many_arguments)]
fn attach_and_run_observer(
    pid: u32,
    expected_identity: Option<ProcessStartStamp>,
    observer: OwnedObserver,
    app: Ax,
    registered: &[&'static str],
    flags: OptionalRegistrations,
    subscribed: bool,
    attempt: u32,
    slot: SubscribeSlot,
) -> SubscribeAttempt {
    let Some(source) =
        (unsafe { RetainedRunLoopSource::retain(AXObserverGetRunLoopSource(observer.as_ptr())) })
    else {
        if slot.is_stopped() || !is_same_live_process(pid, expected_identity) {
            drop(slot);
            teardown_observer(None, app, observer, registered, None);
            return SubscribeAttempt::Permanent;
        }
        teardown_observer(None, app, observer, registered, None);
        return SubscribeAttempt::Retryable {
            slot,
            stage: "runloop_source",
            notification: None,
            error: None,
            elapsed_ms: 0,
        };
    };

    // Warm the single dispatch worker off the main thread before attaching.
    let _ = dispatch_sender();

    let observer_addr = observer.as_ptr() as usize;
    let generation = CURRENT_GENERATION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    // Install the callback-lookup record with `attached = false` so early
    // `changed()` invocations delivered as soon as `CFRunLoopAddSource` runs
    // are not dropped, while `active_*_observer_*` helpers stay fail-closed
    // until both `CFRunLoopAddSource` and slot activation succeed.
    *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
        observer_addr,
        generation,
        pid,
        subscribed,
        attached: false,
        deactivated_registered: flags.deactivated,
        sheet_created_registered: flags.sheet_created,
        miniaturized_registered: flags.miniaturized,
        deminiaturized_registered: flags.deminiaturized,
        main_window_registered: flags.main_window,
        menus_registered: flags.menu_opened && flags.menu_closed,
        geometry_registered: flags.moved && flags.resized,
        focused_element_registered: flags.focused_element,
    });
    invalidate_focused_ui_element_epoch();
    bump_ax_callback_epoch();
    crate::input::skylight::invalidate_primed_key_windows();
    crate::windows::clear_on_screen_cache();
    crate::windows::invalidate_panel_negative_cache();

    // FIFO ordering on `_dispatch_main_q` guarantees every
    // `___AXObserverAddNotificationAndCheckRemote_block_invoke` enqueued above
    // completes before `CFRunLoopAddSource` attaches the source. Use
    // `dispatch_main_uncancellable` guarded by `aborted` so a timed-out attach
    // neither attaches late, nor drops its retained source off-thread, nor
    // trips `STALLED_IN_FLIGHT` against its own teardown.
    let aborted = Arc::new(AtomicBool::new(false));
    let attach_aborted = Arc::clone(&aborted);
    let attach_source = source.clone();
    let (attach_tx, attach_rx) = mpsc::sync_channel::<()>(1);
    let attach_started = Instant::now();
    dispatch_main_uncancellable(move || {
        if attach_aborted.load(Ordering::Acquire) {
            return;
        }
        unsafe {
            CFRunLoopAddSource(
                CFRunLoopGetMain(),
                attach_source.as_ptr(),
                kCFRunLoopCommonModes,
            );
        }
        let _ = attach_tx.try_send(());
    });
    let attached = attach_rx.recv_timeout(MAIN_QUEUE_ATTACH_TIMEOUT).is_ok();

    if !attached {
        let elapsed_ms = attach_started.elapsed().as_millis() as u64;
        if slot.is_stopped()
            || !main_queue_pumped()
            || !is_same_live_process(pid, expected_identity)
        {
            drop(slot);
            teardown_observer(Some(source), app, observer, registered, Some(&aborted));
            return SubscribeAttempt::Permanent;
        }
        teardown_observer(Some(source), app, observer, registered, Some(&aborted));
        return SubscribeAttempt::Retryable {
            slot,
            stage: "attach",
            notification: None,
            error: None,
            elapsed_ms,
        };
    }

    if slot.is_stopped()
        || (expected_identity.is_some() && !is_same_live_process(pid, expected_identity))
    {
        let stopped = slot.is_stopped();
        drop(slot);
        teardown_observer(Some(source), app, observer, registered, Some(&aborted));
        return if stopped {
            SubscribeAttempt::Done
        } else {
            SubscribeAttempt::Permanent
        };
    }

    slot.activate_and_wait(subscribed, || {
        if attempt > 1 {
            tracing::info!(
                pid,
                attempt,
                "AXObserver subscription recovered after retry"
            );
        }
        invalidate_focused_ui_element_epoch();
        bump_ax_callback_epoch();
        crate::input::skylight::invalidate_primed_key_windows();
        crate::windows::clear_on_screen_cache();
        crate::windows::invalidate_panel_negative_cache();
        mark_active_observer_attached(observer_addr, generation);
    });

    // Strict teardown always runs on normal stop or when activation is rejected.
    teardown_observer(Some(source), app, observer, registered, Some(&aborted));
    SubscribeAttempt::Done
}

fn subscribe_once(
    pid: u32,
    expected_identity: Option<ProcessStartStamp>,
    attempt: u32,
    slot: SubscribeSlot,
) -> SubscribeAttempt {
    if slot.is_stopped() {
        return SubscribeAttempt::Done;
    }
    if !main_queue_pumped() {
        return SubscribeAttempt::Permanent;
    }
    if !main_queue_ready_for_observer() {
        return SubscribeAttempt::Retryable {
            slot,
            stage: "main_queue_stalled",
            notification: None,
            error: None,
            elapsed_ms: 0,
        };
    }
    if expected_identity.is_some() && !is_same_live_process(pid, expected_identity) {
        return SubscribeAttempt::Permanent;
    }

    let create_started = Instant::now();
    let mut raw_observer = std::ptr::null();
    let create_status = unsafe { AXObserverCreate(pid as i32, changed, &mut raw_observer) };
    if create_status != bindings::kAXErrorSuccess || raw_observer.is_null() {
        let elapsed_ms = create_started.elapsed().as_millis() as u64;
        if slot.is_stopped() {
            return SubscribeAttempt::Done;
        }
        if !is_same_live_process(pid, expected_identity) {
            tracing::debug!(
                pid,
                attempt,
                error = create_status,
                error_name = bindings::ax_error_name(create_status),
                "AXObserverCreate failed after target process exited, changed, or was inaccessible; not retrying"
            );
            return SubscribeAttempt::Permanent;
        }
        if create_status != bindings::kAXErrorSuccess && is_permanent_ax_error(create_status) {
            tracing::warn!(
                pid,
                attempt,
                error = create_status,
                error_name = bindings::ax_error_name(create_status),
                "AXObserverCreate failed permanently; not retrying"
            );
            return SubscribeAttempt::Permanent;
        }
        return SubscribeAttempt::Retryable {
            slot,
            stage: "create",
            notification: None,
            error: (create_status != bindings::kAXErrorSuccess).then_some(create_status),
            elapsed_ms,
        };
    }
    let observer = OwnedObserver(raw_observer);

    let Some(app) = Ax::app(pid as i32) else {
        drop(observer);
        if slot.is_stopped() {
            return SubscribeAttempt::Done;
        }
        if !is_same_live_process(pid, expected_identity) {
            return SubscribeAttempt::Permanent;
        }
        return SubscribeAttempt::Retryable {
            slot,
            stage: "app_element",
            notification: None,
            error: None,
            elapsed_ms: 0,
        };
    };

    let mut flags = OptionalRegistrations::default();
    let mut registered =
        Vec::with_capacity(REQUIRED_NOTIFICATIONS.len() + OPTIONAL_NOTIFICATIONS.len());
    let mut failed_required: Option<(&'static str, bindings::AXError, u64)> = None;
    let mut stopped = false;
    {
        let _timeout = unsafe { ScopedMessagingTimeout::new(*app, AX_SUBSCRIBE_TIMEOUT_SECONDS) };
        for &name in REQUIRED_NOTIFICATIONS {
            if slot.is_stopped() {
                stopped = true;
                break;
            }
            let call_started = Instant::now();
            let status = unsafe {
                AXObserverAddNotification(
                    observer.as_ptr(),
                    *app,
                    CFString::new(name).as_concrete_TypeRef(),
                    std::ptr::null_mut(),
                )
            };
            if status == bindings::kAXErrorSuccess {
                registered.push(name);
            } else {
                failed_required = Some((name, status, call_started.elapsed().as_millis() as u64));
                break;
            }
        }
    }

    if stopped || slot.is_stopped() {
        drop(slot);
        teardown_observer(None, app, observer, &registered, None);
        return SubscribeAttempt::Done;
    }

    if let Some((name, status, elapsed_ms)) = failed_required {
        if !is_same_live_process(pid, expected_identity) {
            tracing::debug!(
                pid,
                attempt,
                notification = name,
                error = status,
                error_name = bindings::ax_error_name(status),
                "AXObserver required notification failed after target process exited, changed, or was inaccessible; not retrying"
            );
            drop(slot);
            teardown_observer(None, app, observer, &registered, None);
            return SubscribeAttempt::Permanent;
        }
        if is_permanent_ax_error(status) {
            tracing::warn!(
                pid,
                attempt,
                notification = name,
                error = status,
                error_name = bindings::ax_error_name(status),
                "AXObserver required notification failed permanently; not retrying"
            );
            drop(slot);
            teardown_observer(None, app, observer, &registered, None);
            return SubscribeAttempt::Permanent;
        }
        teardown_observer(None, app, observer, &registered, None);
        return SubscribeAttempt::Retryable {
            slot,
            stage: "add_notification",
            notification: Some(name),
            error: Some(status),
            elapsed_ms,
        };
    }

    // Use a shorter timeout for optional notifications and stop early on the
    // first timeout, fatal AX error, or stop signal so a post-required stall
    // cannot hold `cua-ax-events` for several seconds. Unregistered flags stay
    // `false` (fail-closed).
    {
        let _timeout =
            unsafe { ScopedMessagingTimeout::new(*app, AX_OPTIONAL_SUBSCRIBE_TIMEOUT_SECONDS) };
        if let Some((name, status)) = register_optional_notifications(
            OPTIONAL_NOTIFICATIONS,
            &mut registered,
            &mut flags,
            || !slot.is_stopped(),
            |name| unsafe {
                AXObserverAddNotification(
                    observer.as_ptr(),
                    *app,
                    CFString::new(name).as_concrete_TypeRef(),
                    std::ptr::null_mut(),
                )
            },
        ) {
            tracing::debug!(
                pid,
                attempt,
                notification = name,
                error = status,
                error_name = bindings::ax_error_name(status),
                timeout_ms = (AX_OPTIONAL_SUBSCRIBE_TIMEOUT_SECONDS * 1000.0) as u64,
                "stopping optional AXObserver notifications early"
            );
        }
    }

    if slot.is_stopped() {
        drop(slot);
        teardown_observer(None, app, observer, &registered, None);
        return SubscribeAttempt::Done;
    }

    if expected_identity.is_some() && !is_same_live_process(pid, expected_identity) {
        drop(slot);
        teardown_observer(None, app, observer, &registered, None);
        return SubscribeAttempt::Permanent;
    }

    attach_and_run_observer(
        pid,
        expected_identity,
        observer,
        app,
        &registered,
        flags,
        true,
        attempt,
        slot,
    )
}

#[allow(clippy::too_many_arguments)]
fn log_retry_failure(
    warn_limiter: &mut RetryWarnLimiter,
    pid: u32,
    attempt: u32,
    stage: &'static str,
    notification: Option<&'static str>,
    error: Option<bindings::AXError>,
    elapsed_ms: u64,
    delay: Duration,
) {
    let error_name = error.map(bindings::ax_error_name);
    let timeout_ms = retry_stage_timeout_ms(stage);
    let retry_in_ms = delay.as_millis() as u64;
    if let Some(suppressed_warnings) =
        warn_limiter.record(RetryWarnKey { stage, error }, Instant::now())
    {
        tracing::warn!(
            pid,
            attempt,
            stage,
            notification = notification.unwrap_or(""),
            error = ?error,
            error_name = error_name.unwrap_or(""),
            elapsed_ms,
            timeout_ms,
            retry_in_ms,
            suppressed_warnings,
            "AXObserver subscription failed; scheduling retry"
        );
    } else {
        tracing::debug!(
            pid,
            attempt,
            stage,
            notification = notification.unwrap_or(""),
            error = ?error,
            error_name = error_name.unwrap_or(""),
            elapsed_ms,
            timeout_ms,
            retry_in_ms,
            "AXObserver subscription failed; scheduling retry (warning rate-limited)"
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn run_subscribe_loop(
    target_desktop: &'static cua_driver_core::desktop_state::DesktopState,
    pid: u32,
    ready: Ready,
    backoff: RetryBackoff,
    mut is_alive: impl FnMut(u32) -> bool,
    mut is_main_queue_pumped: impl FnMut() -> bool,
    mut is_main_queue_ready: impl FnMut() -> bool,
    mut on_retry: impl FnMut(),
    mut attempt_subscribe: impl FnMut(u32, u32, SubscribeSlot) -> SubscribeAttempt,
) {
    let mut slot = SubscribeSlot::Initial(ready);
    let mut attempts_made: u32 = 0;
    let mut retries_used: u32 = 0;
    let mut backoff_step: u32 = 1;
    let mut warn_limiter = RetryWarnLimiter::new(AX_RETRY_WARN_INTERVAL);
    loop {
        if slot.is_stopped() || !is_main_queue_pumped() {
            drop(slot);
            return;
        }
        let outcome = if !is_main_queue_ready() {
            SubscribeAttempt::Retryable {
                slot,
                stage: "main_queue_stalled",
                notification: None,
                error: None,
                elapsed_ms: 0,
            }
        } else {
            if retries_used > 0 {
                on_retry();
            }
            attempts_made = attempts_made.saturating_add(1);
            attempt_subscribe(pid, attempts_made, slot)
        };
        match outcome {
            SubscribeAttempt::Done | SubscribeAttempt::Permanent => return,
            SubscribeAttempt::Retryable {
                slot: next_slot,
                stage,
                notification,
                error,
                elapsed_ms,
            } => {
                if next_slot.is_stopped() {
                    drop(next_slot);
                    return;
                }
                if !is_main_queue_pumped() {
                    tracing::debug!(
                        pid,
                        attempts = attempts_made,
                        stage,
                        "AXObserver subscription failed while main queue is not pumped; not retrying"
                    );
                    drop(next_slot);
                    return;
                }
                if !is_alive(pid) {
                    tracing::debug!(
                        pid,
                        attempts = attempts_made,
                        stage,
                        "AXObserver subscription failed after target process exited, changed, or was inaccessible; not retrying"
                    );
                    drop(next_slot);
                    return;
                }
                if retries_used >= backoff.max_retries {
                    let error_name = error.map(bindings::ax_error_name);
                    let timeout_ms = retry_stage_timeout_ms(stage);
                    tracing::warn!(
                        pid,
                        attempts = attempts_made,
                        retries = retries_used,
                        stage,
                        notification = notification.unwrap_or(""),
                        error = ?error,
                        error_name = error_name.unwrap_or(""),
                        elapsed_ms,
                        timeout_ms,
                        "AXObserver subscription failed after bounded retries; leaving observer disconnected until next watch"
                    );
                    drop(next_slot);
                    return;
                }
                let delay = retry_backoff_delay(backoff_step, backoff);
                log_retry_failure(
                    &mut warn_limiter,
                    pid,
                    attempts_made,
                    stage,
                    notification,
                    error,
                    elapsed_ms,
                    delay,
                );
                let Some(channel) = next_slot.enter_backoff(target_desktop) else {
                    return;
                };
                match channel.stop_rx.recv_timeout(delay) {
                    Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                    Err(mpsc::RecvTimeoutError::Timeout) => {}
                }
                if channel.stopped.load(Ordering::Acquire) {
                    return;
                }
                retries_used = retries_used.saturating_add(1);
                backoff_step = backoff_step.saturating_add(1);
                slot = SubscribeSlot::Retrying(channel);
            }
        }
    }
}

/// Manages one `AXObserver` lifecycle on `cua-ax-events`, attaching its run-loop
/// source exclusively to `CFRunLoopGetMain()` via `_dispatch_main_q` FIFO
/// barriers and retrying transient failures with bounded exponential backoff.
fn subscribe_on_desktop(
    target_desktop: &'static cua_driver_core::desktop_state::DesktopState,
    pid: u32,
    ready: Ready,
) {
    let expected_identity = match probe_process_identity(pid) {
        ProcessIdentityProbe::Live(stamp) => Some(stamp),
        ProcessIdentityProbe::PermissionDenied => None,
        ProcessIdentityProbe::DeadOrZombie => return,
    };
    run_subscribe_loop(
        target_desktop,
        pid,
        ready,
        DEFAULT_RETRY_BACKOFF,
        move |pid| is_same_live_process(pid, expected_identity),
        main_queue_pumped,
        main_queue_ready_for_observer,
        || {
            bump_ax_callback_epoch();
            crate::input::skylight::invalidate_primed_key_windows();
            crate::windows::invalidate_window_description_cache();
        },
        move |pid, attempt, slot| subscribe_once(pid, expected_identity, attempt, slot),
    );
}

#[cfg(test)]
fn subscribe(pid: u32, ready: Ready) {
    subscribe_on_desktop(desktop(), pid, ready);
}

/// Test hook for integration tests running without an Accessibility TCC grant
/// so they can still exercise the real `AXObserver` create/attach/detach/
/// finalizer lifecycle on `CFRunLoopGetMain()`.
#[doc(hidden)]
pub fn subscribe_for_test(pid: u32, ready: Ready) {
    if !main_queue_ready_for_observer() {
        return;
    }
    let Some(expected_identity) = i32::try_from(pid).ok().and_then(live_process_start_stamp) else {
        return;
    };
    let mut raw_observer = std::ptr::null();
    if unsafe { AXObserverCreate(pid as i32, changed, &mut raw_observer) }
        != bindings::kAXErrorSuccess
        || raw_observer.is_null()
    {
        return;
    }
    let observer = OwnedObserver(raw_observer);
    let Some(app) = Ax::app(pid as i32) else {
        drop(observer);
        return;
    };
    let _ = attach_and_run_observer(
        pid,
        Some(expected_identity),
        observer,
        app,
        &[],
        OptionalRegistrations::default(),
        false,
        1,
        SubscribeSlot::Initial(ready),
    );
}

/// Test hook returning how many `AXObserver` finalizers completed on OS
/// thread 0.
#[doc(hidden)]
pub fn finalized_count_for_test() -> u64 {
    FINALIZED_ON_MAIN_COUNT.load(Ordering::Acquire)
}

/// Test hook exposing `MAIN_QUEUE_DETACH_TIMEOUT` for stalled-queue tests.
#[doc(hidden)]
pub const MAIN_QUEUE_DETACH_TIMEOUT_FOR_TEST: Duration = MAIN_QUEUE_DETACH_TIMEOUT;

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::desktop_state::DesktopState;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

    fn candidates(ids: &[u64], unscoped_loan: bool) -> OpenWindowsForPid {
        OpenWindowsForPid {
            ids: ids.to_vec(),
            unscoped_loan,
        }
    }

    fn live(ids: &'static [u32]) -> impl FnOnce(&[u32]) -> Option<HashSet<u32>> {
        move |asked| {
            Some(
                asked
                    .iter()
                    .copied()
                    .filter(|id| ids.contains(id))
                    .collect(),
            )
        }
    }

    /// Windows no open notice announced (a loan target on a cold
    /// subscription, the focused window, a modal) are still checked, and a
    /// loan on an unknown window of the process fails closed.
    #[test]
    fn id_less_destroy_checks_unannounced_windows_and_fails_closed_on_unscoped_loan() {
        let pid = 4242;
        let machine = DesktopState::default();
        machine.seed([]);
        machine.publish(Event::Focus(Window { pid, id: 302 }));
        machine.notice(Event::Modal(Window { pid, id: 303 }), None);
        let known = machine.open_windows_for_pid(pid);
        assert_eq!(known.ids, [302, 303]);

        assert_eq!(
            resolve_id_less_destroy(known.clone(), live(&[302, 303])),
            IdLessDestroy::Churn
        );
        assert_eq!(
            resolve_id_less_destroy(known, live(&[303])),
            IdLessDestroy::Vanished(vec![302])
        );
        let loan_target = candidates(&[301], false);
        assert_eq!(
            resolve_id_less_destroy(loan_target, live(&[])),
            IdLessDestroy::Vanished(vec![301])
        );
        assert_eq!(
            resolve_id_less_destroy(candidates(&[], true), |_| panic!("nothing to ask")),
            IdLessDestroy::Unresolved
        );
        assert_eq!(
            resolve_id_less_destroy(candidates(&[], false), |_| panic!("nothing to ask")),
            IdLessDestroy::Churn
        );
        assert_eq!(
            resolve_id_less_destroy(candidates(&[u64::MAX], false), live(&[])),
            IdLessDestroy::Vanished(vec![u64::MAX])
        );

        let published = Mutex::new(Vec::new());
        let publish = |w: Window| published.lock().unwrap().push(w);
        let _guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        apply_id_less_destroy(pid, IdLessDestroy::Vanished(vec![302]), publish);
        apply_id_less_destroy(pid, IdLessDestroy::Unresolved, publish);
        assert_eq!(
            *published.lock().unwrap(),
            [Window { pid, id: 302 }, Window { pid, id: 0 }]
        );
    }

    /// Another process's adopted window is neither looked up nor closed when
    /// this process reports a destroy without a window.
    #[test]
    fn id_less_destroy_never_checks_another_process_window() {
        let (a, b) = (100, 200);
        let machine = DesktopState::default();
        machine.seed([(Window { pid: a, id: 11 }, None)]);
        machine.adopt(Window { pid: b, id: 22 }, None);
        let asked = Mutex::new(Vec::new());
        let outcome = resolve_id_less_destroy(machine.open_windows_for_pid(a), |ids| {
            asked.lock().unwrap().extend_from_slice(ids);
            Some(HashSet::new())
        });
        assert_eq!(*asked.lock().unwrap(), [11]);
        assert_eq!(outcome, IdLessDestroy::Vanished(vec![11]));
    }

    /// Content churn closes nothing, every candidate is checked in one lookup,
    /// and a failed lookup fails closed.
    #[test]
    fn id_less_destroy_checks_all_windows_in_one_lookup() {
        let _guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let calls = std::cell::Cell::new(0);
        let tracked = candidates(&[5, 3, 9, 7, 1], false);
        let outcome = resolve_id_less_destroy(tracked.clone(), |ids| {
            calls.set(calls.get() + 1);
            Some(ids.iter().copied().collect())
        });
        assert_eq!(outcome, IdLessDestroy::Churn);
        assert_eq!(
            calls.get(),
            1,
            "one lookup for {} windows",
            tracked.ids.len()
        );

        let token = crate::windows::window_description_invalidation_token(5);
        apply_id_less_destroy(4242, outcome, |_| panic!("churn closes nothing"));
        assert_eq!(
            crate::windows::window_description_invalidation_token(5),
            token,
            "churn must not invalidate the description cache"
        );

        calls.set(0);
        let outcome = resolve_id_less_destroy(tracked, |_| {
            calls.set(calls.get() + 1);
            None
        });
        assert_eq!(calls.get(), 1);
        assert_eq!(outcome, IdLessDestroy::Unresolved);
        let published = Mutex::new(Vec::new());
        apply_id_less_destroy(4242, outcome, |w| published.lock().unwrap().push(w));
        assert_eq!(*published.lock().unwrap(), [Window { pid: 4242, id: 0 }]);
        assert_ne!(
            crate::windows::window_description_invalidation_token(5),
            token,
            "a failed lookup invalidates the cache"
        );
    }

    #[test]
    fn windows_present_in_window_server_skips_the_lookup_for_no_ids() {
        let before = crate::windows::thread_presence_lookups_for_test();
        assert_eq!(
            crate::windows::windows_present_in_window_server(&[0]),
            Some(HashSet::new())
        );
        assert_eq!(crate::windows::thread_presence_lookups_for_test(), before);
    }

    /// A web view destroys DOM elements while it handles a double click,
    /// scroll or drag. The notices name no window. Resolving them against
    /// WindowServer keeps the validated foreground loan on a window that is
    /// still open, and still voids it when the target really closes.
    #[test]
    fn id_less_destroy_keeps_open_target_valid_and_resolves_real_close() {
        let target = Window { pid: 4242, id: 227 };
        let machine = DesktopState::default();
        machine.seed([(target, Some((0, 0, 900, 680)))]);
        machine.publish(Event::Focus(target));
        let before = machine.snapshot();
        let publish = |w: Window| machine.notice(Event::Close(w), None);

        let outcome =
            resolve_id_less_destroy(machine.open_windows_for_pid(target.pid), live(&[227]));
        assert_eq!(outcome, IdLessDestroy::Churn);
        apply_id_less_destroy(target.pid, outcome, publish);
        let after = machine.snapshot();
        assert_eq!(
            after.epoch, before.epoch,
            "content churn is not a desktop change"
        );
        assert_eq!(after.focus, Some(target));
        assert!(machine.is_open(target.id));

        let outcome = resolve_id_less_destroy(machine.open_windows_for_pid(target.pid), live(&[]));
        apply_id_less_destroy(target.pid, outcome, publish);
        let closed = machine.snapshot();
        assert_eq!(closed.epoch, before.epoch + 1);
        assert_eq!(closed.focus, None);
        assert!(!machine.is_open(target.id));
        assert!(machine.open_windows_for_pid(target.pid).ids.is_empty());
    }

    #[test]
    fn subscribe_returns_immediately_without_main_queue() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        assert!(
            !main_queue_available(),
            "cargo test harness must not pump _dispatch_main_q"
        );
        let machine: &'static DesktopState = Box::leak(Box::default());
        let pid = std::process::id();
        let started = Instant::now();
        let connected = machine.feed("test-no-main", pid, Duration::from_secs(5), move |ready| {
            subscribe(pid, ready);
        });
        assert!(!connected);
        assert!(!machine.snapshot().connected);
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "subscribe must fail fast when _dispatch_main_q is unpumped: {:?}",
            started.elapsed()
        );
        assert!(ACTIVE_OBSERVER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none());
    }

    #[test]
    fn active_observer_lookup_clear_and_generation_guard() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let generation = CURRENT_GENERATION
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let expected = ActiveObserver {
            observer_addr: 0x1234,
            generation,
            pid: 42,
            subscribed: false,
            attached: false,
            deactivated_registered: false,
            sheet_created_registered: false,
            miniaturized_registered: false,
            deminiaturized_registered: false,
            main_window_registered: false,
            menus_registered: false,
            geometry_registered: false,
            focused_element_registered: false,
        };
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(expected);

        assert_eq!(lookup_active_observer(0x1234), Some(expected));
        assert_eq!(lookup_active_observer(0x5678), None);
        assert!(is_current_generation(generation));

        // Null observer/name and mismatched observers are safely ignored.
        unsafe {
            changed(
                std::ptr::null(),
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null_mut(),
            );
            let name = CFString::new("AXMenuOpened");
            changed(
                0x5678 as CFTypeRef,
                std::ptr::null_mut(),
                name.as_concrete_TypeRef(),
                std::ptr::null_mut(),
            );
        }

        // Clearing a different observer leaves the active one intact.
        clear_active_observer(0x5678);
        assert!(lookup_active_observer(0x1234).is_some());

        // Bumping generation invalidates the prior generation.
        CURRENT_GENERATION.fetch_add(1, Ordering::AcqRel);
        assert!(!is_current_generation(generation));

        // Clearing the matching observer empties the slot.
        clear_active_observer(0x1234);
        assert_eq!(lookup_active_observer(0x1234), None);
    }

    #[test]
    fn watch_ignores_invalid_pids() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        watch(Window { pid: 0, id: 0 });
        watch(Window {
            pid: u32::MAX,
            id: 0,
        });
        assert!(ACTIVE_OBSERVER
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none());
    }

    #[test]
    fn dispatch_loop_recovers_from_panic_and_coalesces_overflow() {
        let (tx, rx) = mpsc::sync_channel::<u32>(2);
        let overflow = AtomicU64::new(0);
        let immediate_drops = AtomicU64::new(0);
        // Queue 1 (ok), 2 (panics), then overflow 3, 4, 5 while full.
        for item in 1..=5 {
            try_enqueue_event(&tx, item, &overflow, || {
                immediate_drops.fetch_add(1, Ordering::AcqRel);
            });
        }
        assert_eq!(overflow.load(Ordering::Acquire), 3);
        assert_eq!(
            immediate_drops.load(Ordering::Acquire),
            3,
            "on_drop must fire immediately on every overflow drop before the dispatch loop drains"
        );

        let seen = Mutex::new(Vec::new());
        let wakes = AtomicU64::new(0);
        let worker = std::thread::spawn(move || {
            run_dispatch_loop(
                rx,
                &overflow,
                |item| {
                    if item == 2 {
                        panic!("simulated dispatch handler panic");
                    }
                    seen.lock().unwrap().push(item);
                },
                || {
                    wakes.fetch_add(1, Ordering::AcqRel);
                },
            );
            (
                seen.into_inner().unwrap(),
                wakes.load(Ordering::Acquire),
                overflow.load(Ordering::Acquire),
            )
        });

        // After draining the first burst, a subsequent event still runs.
        tx.send(6).unwrap();
        drop(tx);
        let (seen, wakes, remaining_overflow) = worker.join().unwrap();
        assert_eq!(seen, vec![1, 6]);
        assert!(wakes >= 1, "overflow must trigger reconciliation wake");
        assert_eq!(remaining_overflow, 0);
    }

    #[test]
    fn dispatch_drop_unavailable_and_overflow_recovery_invalidate_window_parent_cache() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _cache_guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wid = 0x7FFF_0501;

        assert!(
            (0..50).any(|_| {
                let (tx, _rx) = mpsc::sync_channel::<u32>(1);
                let overflow = AtomicU64::new(0);
                crate::capture::seed_window_parent_for_test(wid, 42, Some(None));
                enqueue_or_invalidate_event(Some(&tx), 1, &overflow);
                overflow.load(Ordering::Acquire) == 0
                    && crate::capture::has_cached_window_parent_for_test(wid)
            }),
            "accepting an event into a non-full queue must not invalidate caches"
        );

        let (tx, rx) = mpsc::sync_channel::<u32>(1);
        let overflow = AtomicU64::new(0);
        enqueue_or_invalidate_event(Some(&tx), 1, &overflow);
        crate::capture::seed_window_parent_for_test(wid, 42, Some(None));
        let primed_before = crate::input::skylight::thread_primed_invalidations_for_test();
        enqueue_or_invalidate_event(Some(&tx), 2, &overflow);
        assert_eq!(overflow.load(Ordering::Acquire), 1);
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            primed_before + 1
        );
        assert!(
            !crate::capture::has_cached_window_parent_for_test(wid),
            "dispatch overflow on_drop must invalidate WINDOW_PARENT_CACHE"
        );

        crate::capture::seed_window_parent_for_test(wid, 42, Some(None));
        let primed_before = crate::input::skylight::thread_primed_invalidations_for_test();
        enqueue_or_invalidate_event::<u32>(None, 3, &overflow);
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            primed_before + 1
        );
        assert!(
            !crate::capture::has_cached_window_parent_for_test(wid),
            "unavailable dispatch sender must invalidate WINDOW_PARENT_CACHE"
        );

        crate::capture::seed_window_parent_for_test(wid, 42, Some(None));
        let target_desktop = DesktopState::default();
        let windows_epoch_before = target_desktop.snapshot().windows_epoch;
        let primed_before = crate::input::skylight::thread_primed_invalidations_for_test();
        drop(tx);
        run_dispatch_loop(
            rx,
            &overflow,
            |_| {},
            || {
                recover_from_dispatch_overflow(&target_desktop);
            },
        );
        assert_eq!(overflow.load(Ordering::Acquire), 0);
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            primed_before + 1
        );
        assert!(target_desktop.snapshot().windows_epoch > windows_epoch_before);
        assert!(
            !crate::capture::has_cached_window_parent_for_test(wid),
            "dispatch overflow recovery must invalidate WINDOW_PARENT_CACHE"
        );
    }

    #[test]
    fn ax_notification_invalidates_window_parent_cache_precisely() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _cache_guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let target = 0x7FFF_0301;
        let other = 0x7FFF_0302;

        // Non-window child destroy leaves the window parent entry intact.
        assert!((0..50).any(|_| {
            crate::capture::seed_window_parent_for_test(target, 42, Some(None));
            invalidate_cache_for_ax_notification("AXUIElementDestroyed", u64::from(target), true);
            crate::capture::has_cached_window_parent_for_test(target)
        }));

        for name in [
            "AXMoved",
            "AXResized",
            "AXWindowMiniaturized",
            "AXWindowDeminiaturized",
            "AXUIElementDestroyed",
            "AXWindowCreated",
        ] {
            let expect_parent_evict = matches!(name, "AXUIElementDestroyed" | "AXWindowCreated");
            let token_before = crate::windows::window_description_invalidation_token(target);
            if expect_parent_evict {
                assert!(
                    (0..50).any(|_| {
                        crate::capture::seed_window_parent_for_test(target, 42, Some(None));
                        crate::capture::seed_window_parent_for_test(other, 42, Some(None));
                        invalidate_cache_for_ax_notification(name, u64::from(target), false);
                        !crate::capture::has_cached_window_parent_for_test(target)
                            && crate::capture::has_cached_window_parent_for_test(other)
                    }),
                    "{name} must evict only the matching parent entry"
                );
            } else {
                assert!(
                    (0..50).any(|_| {
                        crate::capture::seed_window_parent_for_test(target, 42, Some(None));
                        crate::capture::seed_window_parent_for_test(other, 42, Some(None));
                        invalidate_cache_for_ax_notification(name, u64::from(target), false);
                        crate::capture::has_cached_window_parent_for_test(target)
                            && crate::capture::has_cached_window_parent_for_test(other)
                    }),
                    "{name} must leave parent entries intact"
                );
            }
            assert_ne!(
                crate::windows::window_description_invalidation_token(target),
                token_before,
                "{name} must advance window description invalidation fence"
            );
        }

        // AXWindowCreated with id 0 and AXSheetCreated clear the cache.
        for name in ["AXWindowCreated", "AXSheetCreated"] {
            crate::capture::seed_window_parent_for_test(other, 42, Some(None));
            invalidate_cache_for_ax_notification(name, 0, false);
            assert!(
                !crate::capture::has_cached_window_parent_for_test(other),
                "{name}(id=0) must clear WINDOW_PARENT_CACHE"
            );
        }
        crate::capture::seed_window_parent_for_test(other, 42, Some(None));
        invalidate_cache_for_ax_notification("AXSheetCreated", u64::from(other), false);
        assert!(!crate::capture::has_cached_window_parent_for_test(other));
    }

    #[test]
    fn overflow_reporter_rate_limits_and_accumulates_drops() {
        let mut reporter = OverflowReporter::new();
        let t0 = Instant::now();
        assert_eq!(reporter.record(4, t0), Some(4));
        assert_eq!(reporter.record(7, t0 + Duration::from_secs(1)), None);
        assert_eq!(reporter.record(3, t0 + Duration::from_secs(2)), None);
        assert_eq!(reporter.record(2, t0 + OVERFLOW_WARN_INTERVAL), Some(12));
    }

    fn described(window_id: u32, pid: i32) -> crate::windows::WindowDescription {
        crate::windows::WindowDescription {
            window_id,
            pid,
            app_name: "Demo".into(),
            title: "Main".into(),
            bounds: crate::windows::WindowBounds {
                x: 12.0,
                y: 34.0,
                width: 640.0,
                height: 480.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    #[test]
    fn a_watch_opens_only_the_apps_own_windows_with_their_bounds() {
        let desktop = DesktopState::default();
        let own = Window { pid: 55, id: 201 };
        seed_open_windows(&desktop, own, &[described(201, 55), described(202, 99)]);
        assert!(desktop.is_open(201));
        assert!(!desktop.is_open(202));
        let seeded = desktop.snapshot().epoch;
        desktop.notice(Event::Configure(own), Some((12, 34, 640, 480)));
        assert_eq!(desktop.snapshot().epoch, seeded, "nothing moved");
        desktop.notice(Event::Configure(own), Some((13, 34, 640, 480)));
        assert!(desktop.snapshot().epoch > seeded);
    }

    #[test]
    fn a_watch_adopts_its_window_and_does_not_wait_for_a_stalled_setup() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _cache_guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::windows::invalidate_window_description_cache();
        let desktop: &'static DesktopState = Box::leak(Box::default());
        let watch = |target| {
            watch_on_desktop(
                desktop,
                target,
                || false,
                |_, _| panic!("nothing is observed without a main queue"),
            )
        };
        crate::windows::reset_thread_ipc_counters_for_test();
        watch(Window { pid: 56, id: 299 });
        assert_eq!(crate::windows::thread_ipc_counters_for_test(), (0, 0));
        assert!(desktop.is_open(299));

        let (release, released) = mpsc::sync_channel::<()>(1);
        assert!(
            !desktop.feed("stalled", 70, Duration::from_millis(20), move |ready| {
                let _ = released.recv_timeout(Duration::from_secs(2));
                let _ = ready.up(true, || {});
            })
        );
        let started = Instant::now();
        watch(Window { pid: 70, id: 0 });
        assert!(started.elapsed() < Duration::from_millis(500));
        let _ = release.send(());
    }

    #[test]
    fn watch_seeds_from_cache_without_windowserver_ipc_or_blocking_on_stalled_prior() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _cache_guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::windows::invalidate_window_description_cache();
        crate::windows::record_window_description_for_test(described(0x7FFF_0201, 55));
        crate::windows::record_window_description_for_test(described(0x7FFF_0202, 99));

        static WORKER_COUNTERS: OnceLock<Mutex<Option<(usize, usize)>>> = OnceLock::new();
        static SUB_ENTERED: OnceLock<mpsc::SyncSender<()>> = OnceLock::new();
        static SUB_RELEASE: OnceLock<Mutex<Option<mpsc::Receiver<()>>>> = OnceLock::new();
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (release_tx, release_rx) = mpsc::sync_channel::<()>(1);
        let _ = WORKER_COUNTERS.set(Mutex::new(None));
        let _ = SUB_ENTERED.set(entered_tx);
        let _ = SUB_RELEASE.set(Mutex::new(Some(release_rx)));

        fn always_true() -> bool {
            crate::windows::reset_thread_ipc_counters_for_test();
            true
        }
        fn fake_subscribe(_pid: u32, ready: Ready) {
            let counters = crate::windows::thread_ipc_counters_for_test();
            *WORKER_COUNTERS.get().unwrap().lock().unwrap() = Some(counters);
            let _ = ready.up(true, || {
                if let Some(tx) = SUB_ENTERED.get() {
                    let _ = tx.try_send(());
                }
            });
            let _ = SUB_ENTERED.get().unwrap().try_send(());
            if let Some(rx) = SUB_RELEASE.get().unwrap().lock().unwrap().take() {
                let _ = rx.recv_timeout(Duration::from_secs(2));
            }
        }

        let machine: &'static DesktopState = Box::leak(Box::default());
        crate::windows::reset_thread_ipc_counters_for_test();
        watch_on_desktop(
            machine,
            Window {
                pid: 55,
                id: 0x7FFF_0201,
            },
            always_true,
            fake_subscribe,
        );
        assert_eq!(
            crate::windows::thread_ipc_counters_for_test(),
            (0, 0),
            "watch caller thread must not invoke WindowServer IPC"
        );
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            *WORKER_COUNTERS.get().unwrap().lock().unwrap(),
            Some((0, 0)),
            "cua-ax-events thread must not invoke WindowServer IPC"
        );
        assert!(machine.is_open(0x7FFF_0201));
        assert!(!machine.is_open(0x7FFF_0202));
        let epoch_before = machine.snapshot().epoch;
        machine.notice(
            Event::Configure(Window {
                pid: 55,
                id: 0x7FFF_0201,
            }),
            Some((12, 34, 640, 480)),
        );
        assert_eq!(machine.snapshot().epoch, epoch_before);
        machine.notice(
            Event::Configure(Window {
                pid: 55,
                id: 0x7FFF_0201,
            }),
            Some((13, 34, 640, 480)),
        );
        assert!(machine.snapshot().epoch > epoch_before);
        release_tx.send(()).unwrap();
        let _ = machine.feed("drain", 0, Duration::from_secs(2), |_| {});
    }

    #[test]
    fn ax_notifications_invalidate_window_description_cache() {
        let _cache_guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let seed = |id: u32| {
            crate::windows::record_window_description_for_test(described(id, 123));
        };

        seed(0x7FFF_0301);
        invalidate_cache_for_ax_notification("AXUIElementDestroyed", 0x7FFF_0301, true);
        assert!(crate::windows::cached_window_description(0x7FFF_0301).is_some());

        for name in [
            "AXMoved",
            "AXResized",
            "AXWindowMiniaturized",
            "AXWindowDeminiaturized",
            "AXUIElementDestroyed",
            "AXWindowCreated",
        ] {
            seed(0x7FFF_0301);
            seed(0x7FFF_0302);
            invalidate_cache_for_ax_notification(name, 0x7FFF_0301, false);
            assert!(
                crate::windows::cached_window_description(0x7FFF_0301).is_none(),
                "{name} must evict matching window"
            );
            assert!(
                crate::windows::cached_window_description(0x7FFF_0302).is_some(),
                "{name} should leave unrelated window cached"
            );
        }

        seed(0x7FFF_0302);
        invalidate_cache_for_ax_notification("AXSheetCreated", 0x7FFF_0302, false);
        assert!(crate::windows::cached_window_description(0x7FFF_0302).is_none());
    }

    #[test]
    fn overlay_and_own_pid_ax_events_are_ignored() {
        let own_pid = std::process::id();
        assert!(should_ignore_overlay_ax_event(own_pid, 0, |_| false));
        assert!(should_ignore_overlay_ax_event(own_pid, 42, |_| false));
        assert!(should_ignore_overlay_ax_event(own_pid + 1, 99, |id| id == 99));
        assert!(!should_ignore_overlay_ax_event(own_pid + 1, 100, |id| id == 99));
        assert!(!should_ignore_overlay_ax_event(own_pid + 1, 0, |id| id == 0));
    }

    #[test]
    fn id_less_destroy_invalidates_primed_key_windows_only_on_vanished_or_unresolved() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _cache_guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let vanished = 0x7FFF_0401;
        let unrelated = 0x7FFF_0402;
        let unrelated_none = 0x7FFF_0403;
        let before = crate::input::skylight::thread_primed_invalidations_for_test();
        assert!(
            (0..50).any(|_| {
                crate::capture::seed_window_parent_for_test(vanished, 42, Some(Some(unrelated)));
                crate::capture::seed_window_parent_for_test(unrelated, 42, Some(None));
                crate::capture::seed_window_parent_for_test(unrelated_none, 42, None);
                apply_id_less_destroy(42, IdLessDestroy::Churn, |_| {});
                crate::capture::has_cached_window_parent_for_test(vanished)
                    && crate::capture::has_cached_window_parent_for_test(unrelated)
                    && crate::capture::has_cached_window_parent_for_test(unrelated_none)
            }),
            "Churn must not invalidate WINDOW_PARENT_CACHE"
        );
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            before
        );

        crate::capture::seed_window_parent_for_test(vanished, 42, Some(Some(unrelated)));
        crate::capture::seed_window_parent_for_test(unrelated, 42, Some(None));
        crate::capture::seed_window_parent_for_test(unrelated_none, 42, None);
        apply_id_less_destroy(
            42,
            IdLessDestroy::Vanished(vec![u64::from(vanished)]),
            |_| {},
        );
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            before + 1
        );
        assert!(
            !crate::capture::has_cached_window_parent_for_test(vanished),
            "Vanished must evict the vanished window from WINDOW_PARENT_CACHE"
        );
        assert!(
            (crate::capture::has_cached_window_parent_for_test(unrelated)
                && crate::capture::has_cached_window_parent_for_test(unrelated_none))
                || (0..50).any(|_| {
                    crate::capture::seed_window_parent_for_test(unrelated, 42, Some(None));
                    crate::capture::seed_window_parent_for_test(unrelated_none, 42, None);
                    apply_id_less_destroy(
                        42,
                        IdLessDestroy::Vanished(vec![u64::from(vanished)]),
                        |_| {},
                    );
                    crate::capture::has_cached_window_parent_for_test(unrelated)
                        && crate::capture::has_cached_window_parent_for_test(unrelated_none)
                }),
            "Vanished must leave unrelated and negative-cached parent entries intact"
        );
        assert!(
            (0..50).any(|_| {
                crate::capture::seed_window_parent_for_test(unrelated, 42, Some(None));
                crate::capture::seed_window_parent_for_test(unrelated_none, 42, None);
                apply_id_less_destroy(
                    42,
                    IdLessDestroy::Vanished(vec![0, u64::from(u32::MAX) + 1]),
                    |_| {},
                );
                crate::capture::has_cached_window_parent_for_test(unrelated)
                    && crate::capture::has_cached_window_parent_for_test(unrelated_none)
            }),
            "Vanished with zero or out-of-range ids must not flush unrelated parent entries"
        );

        crate::capture::seed_window_parent_for_test(unrelated, 42, Some(None));
        crate::capture::seed_window_parent_for_test(unrelated_none, 42, None);
        let before_unresolved = crate::input::skylight::thread_primed_invalidations_for_test();
        apply_id_less_destroy(42, IdLessDestroy::Unresolved, |_| {});
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            before_unresolved + 1
        );
        assert!(
            !crate::capture::has_cached_window_parent_for_test(unrelated),
            "Unresolved must invalidate the entire WINDOW_PARENT_CACHE"
        );
        assert!(
            !crate::capture::has_cached_window_parent_for_test(unrelated_none),
            "Unresolved must invalidate negative-cached entries in WINDOW_PARENT_CACHE"
        );
    }

    #[test]
    fn ax_notifications_invalidate_panel_negative_cache() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _win = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());

        for name in [
            "AXWindowCreated",
            "AXUIElementDestroyed",
            "AXSheetCreated",
            "AXMoved",
            "AXResized",
            "AXWindowMiniaturized",
            "AXWindowDeminiaturized",
        ] {
            crate::windows::seed_panel_negative_for_test(9001, 42);
            crate::windows::seed_panel_service_windows_for_test();
            assert!(crate::windows::has_cached_panel_negative_for_test(9001));
            assert!(crate::windows::has_cached_panel_service_windows_for_test());
            let _ = note_ax_notification_in_callback(42, name);
            assert!(
                !crate::windows::has_cached_panel_negative_for_test(9001),
                "{name} callback must synchronously invalidate panel negative cache for pid"
            );
            assert!(
                !crate::windows::has_cached_panel_service_windows_for_test(),
                "{name} callback must synchronously invalidate panel service windows cache"
            );

            crate::windows::seed_panel_negative_for_test(9002, 42);
            crate::windows::seed_panel_service_windows_for_test();
            invalidate_cache_for_ax_notification(name, 9002, false);
            assert!(
                !crate::windows::has_cached_panel_negative_for_test(9002),
                "{name} dispatch must invalidate panel negative cache for window"
            );
            assert!(
                !crate::windows::has_cached_panel_service_windows_for_test(),
                "{name} dispatch must invalidate panel service windows cache"
            );
        }

        // Dispatch drop / overflow invalidates all cached panel negative confirmations
        // and any cached panel service window snapshot.
        crate::windows::seed_panel_negative_for_test(9003, 42);
        crate::windows::seed_panel_service_windows_for_test();
        invalidate_caches_on_dispatch_drop();
        assert!(!crate::windows::has_cached_panel_negative_for_test(9003));
        assert!(!crate::windows::has_cached_panel_service_windows_for_test());
    }

    #[test]
    fn active_observer_generation_helpers_check_pid_attach_subscribe_and_flags() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let prev = *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
        let generation = CURRENT_GENERATION
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let full = ActiveObserver {
            observer_addr: 1,
            generation,
            pid: 42,
            subscribed: true,
            attached: true,
            deactivated_registered: true,
            sheet_created_registered: true,
            miniaturized_registered: true,
            deminiaturized_registered: true,
            main_window_registered: true,
            menus_registered: true,
            geometry_registered: true,
            focused_element_registered: true,
        };

        // Unattached (before CFRunLoopAddSource + ready.up) returns None for all helpers.
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            attached: false,
            ..full
        });
        assert_eq!(active_primed_observer_generation(42), None);
        assert_eq!(active_geometry_observer_generation(42), None);
        assert_eq!(active_window_parent_observer_generation(42), None);
        assert_eq!(active_panel_observer_generation(42), None);
        assert_eq!(active_focused_element_observer_state(42), None);
        assert_eq!(current_geometry_observer(), None);

        // Unsubscribed stays None even after mark_active_observer_attached.
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            subscribed: false,
            attached: false,
            ..full
        });
        mark_active_observer_attached(1, generation);
        assert_eq!(active_primed_observer_generation(42), None);
        assert_eq!(active_window_parent_observer_generation(42), None);
        assert_eq!(active_focused_element_observer_state(42), None);

        // Subscribed + mark_active_observer_attached activates all helpers.
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            attached: false,
            ..full
        });
        mark_active_observer_attached(1, generation);
        assert_eq!(active_primed_observer_generation(42), Some(generation));
        assert_eq!(active_primed_observer_generation(43), None);
        assert_eq!(active_geometry_observer_generation(42), Some(generation));
        assert_eq!(current_geometry_observer(), Some((42, generation)));
        assert_eq!(
            active_window_parent_observer_generation(42),
            Some(generation)
        );
        assert_eq!(active_window_parent_observer_generation(43), None);
        assert_eq!(active_panel_observer_generation(42), Some(generation));
        assert_eq!(active_panel_observer_generation(43), None);
        let (obs_gen, focus_epoch_0) =
            active_focused_element_observer_state(42).expect("focused element observer active");
        assert_eq!(obs_gen, generation);

        // Clearing any single primed-required flag disables primed helper only.
        for missing in [
            ActiveObserver {
                deactivated_registered: false,
                ..full
            },
            ActiveObserver {
                sheet_created_registered: false,
                ..full
            },
            ActiveObserver {
                miniaturized_registered: false,
                ..full
            },
            ActiveObserver {
                deminiaturized_registered: false,
                ..full
            },
            ActiveObserver {
                main_window_registered: false,
                ..full
            },
            ActiveObserver {
                menus_registered: false,
                ..full
            },
        ] {
            *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(missing);
            assert_eq!(active_primed_observer_generation(42), None);
        }

        // Clearing sheet_created disables window-parent and panel observer tracking;
        // clearing geometry disables panel observer tracking; clearing unrelated
        // optional flags (e.g. menus) does not.
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            sheet_created_registered: false,
            ..full
        });
        assert_eq!(active_window_parent_observer_generation(42), None);
        assert_eq!(active_panel_observer_generation(42), None);
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            geometry_registered: false,
            ..full
        });
        assert_eq!(active_panel_observer_generation(42), None);
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            menus_registered: false,
            ..full
        });
        assert_eq!(active_panel_observer_generation(42), Some(generation));
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            sheet_created_registered: false,
            ..full
        });
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            menus_registered: false,
            ..full
        });
        assert_eq!(
            active_window_parent_observer_generation(42),
            Some(generation)
        );

        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            geometry_registered: false,
            ..full
        });
        assert_eq!(active_geometry_observer_generation(42), None);
        assert_eq!(active_primed_observer_generation(42), Some(generation));

        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            focused_element_registered: false,
            ..full
        });
        assert_eq!(active_focused_element_observer_state(42), None);
        assert_eq!(active_primed_observer_generation(42), Some(generation));

        // Bumping focused element epoch is reflected immediately.
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(full);
        invalidate_focused_ui_element_epoch();
        let (_, focus_epoch_1) =
            active_focused_element_observer_state(42).expect("focused element observer active");
        assert_ne!(focus_epoch_0, focus_epoch_1);

        // Advancing CURRENT_GENERATION invalidates all helpers immediately.
        CURRENT_GENERATION.fetch_add(1, Ordering::AcqRel);
        assert_eq!(active_primed_observer_generation(42), None);
        assert_eq!(active_geometry_observer_generation(42), None);
        assert_eq!(active_window_parent_observer_generation(42), None);
        assert_eq!(active_focused_element_observer_state(42), None);

        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = prev;
    }

    #[test]
    fn callback_invalidates_focused_element_and_primed_caches_synchronously() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _cache_guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let prev = *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
        let generation = CURRENT_GENERATION
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        let foreign_pid = std::process::id().wrapping_add(1).max(2);
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            observer_addr: 0x4321,
            generation,
            pid: foreign_pid,
            subscribed: true,
            attached: true,
            deactivated_registered: true,
            sheet_created_registered: true,
            miniaturized_registered: true,
            deminiaturized_registered: true,
            main_window_registered: true,
            menus_registered: true,
            geometry_registered: true,
            focused_element_registered: true,
        });

        let focus_before = active_focused_element_observer_state(foreign_pid)
            .expect("active")
            .1;
        let primed_before = crate::input::skylight::thread_primed_invalidations_for_test();
        unsafe {
            let name = CFString::new("AXFocusedUIElementChanged");
            changed(
                0x4321 as CFTypeRef,
                std::ptr::null_mut(),
                name.as_concrete_TypeRef(),
                std::ptr::null_mut(),
            );
        }
        let focus_after = active_focused_element_observer_state(foreign_pid)
            .expect("active")
            .1;
        assert_ne!(focus_before, focus_after);
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            primed_before,
            "AXFocusedUIElementChanged must not invalidate PrimedKeyWindows"
        );

        // Own-process AXFocusedUIElementChanged is consumed without bumping epochs.
        assert!(note_ax_notification_in_callback(
            std::process::id(),
            "AXFocusedUIElementChanged"
        ));
        assert_eq!(
            active_focused_element_observer_state(foreign_pid)
                .expect("active")
                .1,
            focus_after
        );

        // Focus/minimize/sheet/menu notifications invalidate PrimedKeyWindows immediately,
        // and AXSheetCreated also invalidates WINDOW_PARENT_CACHE synchronously with zero IPC.
        let parent_wid = 0x7FFF_0601;
        for note in [
            "AXApplicationDeactivated",
            "AXFocusedWindowChanged",
            "AXMainWindowChanged",
            "AXWindowMiniaturized",
            "AXWindowDeminiaturized",
            "AXSheetCreated",
            "AXMenuOpened",
            "AXMenuClosed",
        ] {
            let before = crate::input::skylight::thread_primed_invalidations_for_test();
            let callback_before = ax_callback_epoch();
            crate::capture::seed_window_parent_for_test(parent_wid, foreign_pid as i32, Some(None));
            assert!(!note_ax_notification_in_callback(foreign_pid, note));
            assert_eq!(
                crate::input::skylight::thread_primed_invalidations_for_test(),
                before + 1,
                "{note} must invalidate PrimedKeyWindows immediately in callback"
            );
            assert_ne!(
                ax_callback_epoch(),
                callback_before,
                "{note} must bump AX_CALLBACK_EPOCH immediately in callback"
            );
            if note == "AXSheetCreated" {
                assert!(
                    !crate::capture::has_cached_window_parent_for_test(parent_wid),
                    "AXSheetCreated must invalidate WINDOW_PARENT_CACHE immediately in callback"
                );
            } else {
                assert!(
                    crate::capture::has_cached_window_parent_for_test(parent_wid)
                        || (0..50).any(|_| {
                            crate::capture::seed_window_parent_for_test(
                                parent_wid,
                                foreign_pid as i32,
                                Some(None),
                            );
                            assert!(!note_ax_notification_in_callback(foreign_pid, note));
                            crate::capture::has_cached_window_parent_for_test(parent_wid)
                        }),
                    "{note} must not invalidate WINDOW_PARENT_CACHE in callback"
                );
            }
        }
        // Remaining non-menu structural/window/geometry/activation notifications
        // also bump AX_CALLBACK_EPOCH synchronously in the callback.
        for note in [
            "AXApplicationActivated",
            "AXWindowCreated",
            "AXUIElementDestroyed",
            "AXMoved",
            "AXResized",
        ] {
            let callback_before = ax_callback_epoch();
            assert!(!note_ax_notification_in_callback(foreign_pid, note));
            assert_ne!(
                ax_callback_epoch(),
                callback_before,
                "{note} must bump AX_CALLBACK_EPOCH immediately in callback"
            );
        }
        // Own-process structural notices, content notices, and focused-element
        // notices must not bump AX_CALLBACK_EPOCH.
        for note in ["AXMenuOpened", "AXWindowCreated", "AXMoved"] {
            assert!(
                (0..50).any(|_| {
                    let before = ax_callback_epoch();
                    note_ax_notification_in_callback(std::process::id(), note);
                    ax_callback_epoch() == before
                }),
                "own-process {note} must not bump AX_CALLBACK_EPOCH"
            );
        }
        for note in [
            "AXFocusedUIElementChanged",
            "AXValueChanged",
            "AXSelectedChildrenChanged",
            "AXSelectedRowsChanged",
            "AXTitleChanged",
        ] {
            assert!(
                (0..50).any(|_| {
                    let before = ax_callback_epoch();
                    note_ax_notification_in_callback(foreign_pid, note);
                    ax_callback_epoch() == before
                }),
                "{note} must not bump AX_CALLBACK_EPOCH"
            );
        }
        // Own-process AXSheetCreated is ignored for cache invalidation.
        assert!(
            (0..50).any(|_| {
                crate::capture::seed_window_parent_for_test(
                    parent_wid,
                    foreign_pid as i32,
                    Some(None),
                );
                assert!(!note_ax_notification_in_callback(
                    std::process::id(),
                    "AXSheetCreated"
                ));
                crate::capture::has_cached_window_parent_for_test(parent_wid)
            }),
            "own-process AXSheetCreated must not invalidate WINDOW_PARENT_CACHE"
        );

        // Content notices are handled here: no cache, no dispatch, and no
        // desktop change, but the wait armed for them ends.
        for (note, signals) in [
            ("AXValueChanged", &[AxSignal::ValueChanged]),
            ("AXSelectedChildrenChanged", &[AxSignal::Selection]),
            ("AXSelectedRowsChanged", &[AxSignal::Selection]),
        ] {
            let caches = crate::input::skylight::thread_primed_invalidations_for_test;
            let before = caches();
            let wait = AxWait::arm(foreign_pid as i32, signals);
            assert!(
                note_ax_notification_in_callback(foreign_pid, note),
                "{note}"
            );
            assert!(wait.arrived(Duration::ZERO), "{note} wakes its waiter");
            assert_eq!(caches(), before, "{note}");
            // Tests on other threads move this process-wide epoch too, so one
            // undisturbed try is the proof; a bump of its own fails them all.
            let epoch = || FOCUSED_UI_ELEMENT_EPOCH.load(Ordering::SeqCst);
            assert!(
                (0..50).any(|_| {
                    let before = epoch();
                    note_ax_notification_in_callback(foreign_pid, note);
                    epoch() == before
                }),
                "{note} must not retire the focused element"
            );
            assert!(note_ax_notification_in_callback(std::process::id(), note));
        }

        // Focus and activation notices wake theirs, after the caches are gone.
        for (note, signal, handled) in [
            (
                "AXFocusedUIElementChanged",
                &[AxSignal::FocusedElement],
                true,
            ),
            ("AXApplicationActivated", &[AxSignal::Activated], false),
            ("AXApplicationDeactivated", &[AxSignal::Deactivated], false),
            ("AXMainWindowChanged", &[AxSignal::KeyWindow], false),
        ] {
            let wait = AxWait::arm(foreign_pid as i32, signal);
            assert_eq!(note_ax_notification_in_callback(foreign_pid, note), handled);
            assert!(wait.arrived(Duration::ZERO), "{note} wakes its waiter");
            // The driver's own windows never answer for another app.
            let own = AxWait::arm(std::process::id() as i32, signal);
            assert_eq!(
                note_ax_notification_in_callback(std::process::id(), note),
                handled
            );
            assert!(!own.arrived(Duration::ZERO), "{note}");
        }

        // Geometry notifications do not invalidate PrimedKeyWindows or focused element epoch.
        let before_p = crate::input::skylight::thread_primed_invalidations_for_test();
        let before_f = active_focused_element_observer_state(foreign_pid)
            .expect("active")
            .1;
        assert!(!note_ax_notification_in_callback(foreign_pid, "AXMoved"));
        assert!(!note_ax_notification_in_callback(foreign_pid, "AXResized"));
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            before_p
        );
        assert_eq!(
            active_focused_element_observer_state(foreign_pid)
                .expect("active")
                .1,
            before_f
        );

        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = prev;
    }

    #[test]
    fn subscribe_timeout_backoff_and_error_classification() {
        assert_eq!(AX_SUBSCRIBE_TIMEOUT_SECONDS, 1.0);
        assert_eq!(AX_OPTIONAL_SUBSCRIBE_TIMEOUT_SECONDS, 0.25);
        assert_eq!(AX_SUBSCRIBE_MAX_RETRIES, 5);
        assert_eq!(REQUIRED_NOTIFICATIONS.len(), 3);
        assert_eq!(OPTIONAL_NOTIFICATIONS.len(), 15);
        assert_eq!(
            retry_backoff_delay(1, DEFAULT_RETRY_BACKOFF),
            Duration::from_secs(1)
        );
        assert_eq!(
            retry_backoff_delay(2, DEFAULT_RETRY_BACKOFF),
            Duration::from_secs(2)
        );
        assert_eq!(
            retry_backoff_delay(3, DEFAULT_RETRY_BACKOFF),
            Duration::from_secs(4)
        );
        assert_eq!(
            retry_backoff_delay(4, DEFAULT_RETRY_BACKOFF),
            Duration::from_secs(5)
        );
        assert_eq!(
            retry_backoff_delay(u32::MAX, DEFAULT_RETRY_BACKOFF),
            Duration::from_secs(5)
        );

        assert!(NOTIFICATIONS.starts_with(REQUIRED_NOTIFICATIONS));
        assert!(NOTIFICATIONS.ends_with(OPTIONAL_NOTIFICATIONS));
        assert_eq!(
            REQUIRED_NOTIFICATIONS.len() + OPTIONAL_NOTIFICATIONS.len(),
            NOTIFICATIONS.len()
        );
        let unique: HashSet<&str> = NOTIFICATIONS.iter().copied().collect();
        assert_eq!(unique.len(), 18);
        assert_eq!(NOTIFICATIONS.len(), 18);

        for permanent in [
            bindings::kAXErrorAPIDisabled,
            bindings::kAXErrorIllegalArgument,
            bindings::kAXErrorNotificationUnsupported,
            bindings::kAXErrorNotImplemented,
        ] {
            assert!(is_permanent_ax_error(permanent), "{permanent}");
        }
        for transient in [
            bindings::kAXErrorCannotComplete,
            bindings::kAXErrorFailure,
            bindings::kAXErrorInvalidUIElement,
        ] {
            assert!(!is_permanent_ax_error(transient), "{transient}");
        }
    }

    #[test]
    fn subscribe_loop_retries_transient_failure_and_recovers_to_connected() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let on_retry_calls = Arc::new(AtomicUsize::new(0));
        let active_calls = Arc::new(AtomicUsize::new(0));
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);

        let att = Arc::clone(&attempts);
        let retries = Arc::clone(&on_retry_calls);
        let active = Arc::clone(&active_calls);
        let backoff = RetryBackoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(20),
            max_retries: 4,
        };
        // Attempt 1 fails transiently so `feed` returns `false` immediately,
        // then attempt 3 recovers and flips `DesktopState.connected` to `true`.
        assert!(!machine.feed(
            "retry-recover",
            55_101,
            Duration::from_secs(2),
            move |ready| {
                run_subscribe_loop(
                    machine,
                    55_101,
                    ready,
                    backoff,
                    |_| true,
                    || true,
                    || true,
                    move || {
                        retries.fetch_add(1, Ordering::AcqRel);
                    },
                    move |_, attempt, slot| {
                        let n = att.fetch_add(1, Ordering::AcqRel) + 1;
                        assert_eq!(attempt as usize, n);
                        if n < 3 {
                            SubscribeAttempt::Retryable {
                                slot,
                                stage: "add_notification",
                                notification: Some("AXFocusedWindowChanged"),
                                error: Some(bindings::kAXErrorCannotComplete),
                                elapsed_ms: 1000,
                            }
                        } else {
                            let active_w = Arc::clone(&active);
                            slot.activate_and_wait(true, move || {
                                active_w.fetch_add(1, Ordering::AcqRel);
                            });
                            SubscribeAttempt::Done
                        }
                    },
                );
                let _ = exited_tx.try_send(());
            },
        ));
        assert!(machine
            .until(Instant::now() + Duration::from_secs(2), |s| s
                .connected
                .then_some(()))
            .is_some());
        assert_eq!(attempts.load(Ordering::Acquire), 3);
        assert_eq!(on_retry_calls.load(Ordering::Acquire), 2);
        assert_eq!(active_calls.load(Ordering::Acquire), 1);

        // Same-PID watch after recovery sees `connected = true` without spawning.
        assert!(
            machine.feed("same-pid", 55_101, Duration::from_secs(2), |_| {
                panic!("recovered observer must satisfy same-pid feed")
            })
        );

        // Stopping clears `connected` cleanly and exits the thread promptly.
        assert!(!machine.feed("stop", 0, Duration::from_secs(2), |_| {}));
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!machine.snapshot().connected);
    }

    struct WarnCollector {
        messages: Arc<Mutex<Vec<String>>>,
    }

    impl tracing::Subscriber for WarnCollector {
        fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
            *metadata.level() <= tracing::Level::WARN
        }
        fn new_span(&self, _span: &tracing::span::Attributes<'_>) -> tracing::span::Id {
            tracing::span::Id::from_u64(1)
        }
        fn record(&self, _span: &tracing::span::Id, _values: &tracing::span::Record<'_>) {}
        fn record_follows_from(&self, _span: &tracing::span::Id, _follows: &tracing::span::Id) {}
        fn event(&self, event: &tracing::Event<'_>) {
            struct MsgVisitor(String);
            impl tracing::field::Visit for MsgVisitor {
                fn record_debug(
                    &mut self,
                    field: &tracing::field::Field,
                    value: &dyn std::fmt::Debug,
                ) {
                    if field.name() == "message" {
                        self.0 = format!("{value:?}");
                    }
                }
            }
            let mut visitor = MsgVisitor(String::new());
            event.record(&mut visitor);
            self.messages.lock().unwrap().push(visitor.0);
        }
        fn enter(&self, _span: &tracing::span::Id) {}
        fn exit(&self, _span: &tracing::span::Id) {}
    }

    #[test]
    fn subscribe_loop_exhausts_bounded_retries_warns_and_does_not_park_forever() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let warnings = Arc::new(Mutex::new(Vec::new()));
        let dispatch = tracing::Dispatch::new(WarnCollector {
            messages: Arc::clone(&warnings),
        });
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);

        let att = Arc::clone(&attempts);
        let backoff = RetryBackoff {
            initial: Duration::from_millis(5),
            max: Duration::from_millis(5),
            max_retries: 2,
        };
        assert!(!machine.feed(
            "retry-exhaust",
            55_102,
            Duration::from_secs(2),
            move |ready| {
                tracing::dispatcher::with_default(&dispatch, || {
                    run_subscribe_loop(
                        machine,
                        55_102,
                        ready,
                        backoff,
                        |_| true,
                        || true,
                        || true,
                        || {},
                        move |_, _, slot| {
                            att.fetch_add(1, Ordering::AcqRel);
                            SubscribeAttempt::Retryable {
                                slot,
                                stage: "add_notification",
                                notification: Some("AXWindowCreated"),
                                error: Some(bindings::kAXErrorCannotComplete),
                                elapsed_ms: 1000,
                            }
                        },
                    );
                });
                let _ = exited_tx.try_send(());
            },
        ));
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(attempts.load(Ordering::Acquire), 3);
        assert!(!machine.snapshot().connected);

        let logged = warnings.lock().unwrap();
        assert!(
            logged
                .iter()
                .any(|m| m.contains("failed after bounded retries")),
            "expected exhaustion WARN log, got: {logged:?}"
        );

        // The callback signals before DesktopState drops its source. Until
        // then a same-PID feed reuses the disconnected source. Only a fresh
        // subscription can report success, and a parked one never will.
        let wait = Duration::from_secs(2);
        let reconnected = machine.poll(Instant::now() + wait, Duration::from_millis(1), || {
            machine
                .feed("fresh-after-exhaust", 55_102, wait, |ready| {
                    ready.up(true, || {});
                })
                .then_some(())
        });
        assert!(
            reconnected.is_some(),
            "same-PID subscription never restarted"
        );
    }

    #[test]
    fn subscribe_loop_wakes_immediately_on_stop_and_skips_permanent_failures() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
        assert!(!machine.feed(
            "long-backoff",
            55_103,
            Duration::from_secs(2),
            move |ready| {
                run_subscribe_loop(
                    machine,
                    55_103,
                    ready,
                    RetryBackoff {
                        initial: Duration::from_secs(60),
                        max: Duration::from_secs(60),
                        max_retries: 3,
                    },
                    |_| true,
                    || true,
                    || true,
                    || panic!("stopped backoff must not retry"),
                    |_, _, slot| SubscribeAttempt::Retryable {
                        slot,
                        stage: "add_notification",
                        notification: Some("AXFocusedWindowChanged"),
                        error: Some(bindings::kAXErrorCannotComplete),
                        elapsed_ms: 1000,
                    },
                );
                let _ = exited_tx.try_send(());
            },
        ));
        let stop_started = Instant::now();
        assert!(!machine.feed("switch", 0, Duration::from_secs(2), |_| {}));
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(stop_started.elapsed() < Duration::from_secs(1));

        // Permanent failure exits immediately without retrying or parking.
        let (perm_tx, perm_rx) = mpsc::sync_channel::<()>(1);
        let perm_started = Instant::now();
        assert!(
            !machine.feed("permanent", 55_104, Duration::from_secs(2), move |ready| {
                run_subscribe_loop(
                    machine,
                    55_104,
                    ready,
                    RetryBackoff {
                        initial: Duration::from_secs(60),
                        max: Duration::from_secs(60),
                        max_retries: 3,
                    },
                    |_| true,
                    || true,
                    || true,
                    || panic!("must not retry permanent failure"),
                    |_, _, _slot| SubscribeAttempt::Permanent,
                );
                let _ = perm_tx.try_send(());
            },)
        );
        perm_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(perm_started.elapsed() < Duration::from_secs(1));
    }

    #[test]
    fn subscribe_loop_waits_while_main_queue_stalled_and_exits_when_unpumped() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let ready_checks = Arc::new(AtomicUsize::new(0));
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);

        let att = Arc::clone(&attempts);
        let checks = Arc::clone(&ready_checks);
        let backoff = RetryBackoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(15),
            max_retries: 5,
        };
        assert!(!machine.feed(
            "stalled-then-ready",
            55_105,
            Duration::from_secs(2),
            move |ready| {
                run_subscribe_loop(
                    machine,
                    55_105,
                    ready,
                    backoff,
                    |_| true,
                    || true,
                    move || checks.fetch_add(1, Ordering::AcqRel) >= 2,
                    || {},
                    move |_, attempt, slot| {
                        assert_eq!(attempt, 1);
                        att.fetch_add(1, Ordering::AcqRel);
                        slot.activate_and_wait(true, || {});
                        SubscribeAttempt::Done
                    },
                );
                let _ = exited_tx.try_send(());
            },
        ));
        assert!(machine
            .until(Instant::now() + Duration::from_secs(2), |s| s
                .connected
                .then_some(()))
            .is_some());
        assert_eq!(attempts.load(Ordering::Acquire), 1);
        assert!(ready_checks.load(Ordering::Acquire) >= 3);
        assert!(!machine.feed("stop", 0, Duration::from_secs(2), |_| {}));
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let pumped_checks = Arc::new(AtomicUsize::new(0));
        let p_checks = Arc::clone(&pumped_checks);
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
        assert!(!machine.feed(
            "stalled-then-unpumped",
            55_106,
            Duration::from_secs(2),
            move |ready| {
                run_subscribe_loop(
                    machine,
                    55_106,
                    ready,
                    backoff,
                    |_| true,
                    move || p_checks.fetch_add(1, Ordering::AcqRel) < 3,
                    || false,
                    || panic!("must not call on_retry while main queue is stalled"),
                    |_, _, _| panic!("must not attempt subscribe while main queue is stalled"),
                );
                let _ = exited_tx.try_send(());
            },
        ));
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!machine.snapshot().connected);
    }

    #[test]
    fn process_identity_rejects_mismatch_zombie_and_dead() {
        let own_pid = std::process::id();
        let ProcessIdentityProbe::Live(stamp) = probe_process_identity(own_pid) else {
            panic!("current process must be Live");
        };
        assert!(is_same_live_process(own_pid, Some(stamp)));
        assert!(!is_same_live_process(
            own_pid,
            Some((stamp.0.wrapping_sub(1), stamp.1))
        ));
        assert!(!is_same_live_process(own_pid, None));
        assert_eq!(
            probe_process_identity(0),
            ProcessIdentityProbe::DeadOrZombie
        );
        assert_eq!(
            probe_process_identity(u32::MAX),
            ProcessIdentityProbe::DeadOrZombie
        );

        let mut child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn /usr/bin/true");
        let zombie_pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(2);
        while probe_process_identity(zombie_pid) != ProcessIdentityProbe::DeadOrZombie {
            assert!(Instant::now() < deadline, "child did not exit in time");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(!is_same_live_process(zombie_pid, Some(stamp)));
        let _ = child.wait();
    }

    #[test]
    fn optional_notifications_abort_early_and_track_geometry_flags() {
        let mut registered = Vec::new();
        let mut flags = OptionalRegistrations::default();
        let stopped = register_optional_notifications(
            OPTIONAL_NOTIFICATIONS,
            &mut registered,
            &mut flags,
            || true,
            |name| match name {
                "AXSheetCreated" => bindings::kAXErrorNotificationUnsupported,
                "AXMenuOpened" => bindings::kAXErrorNotImplemented,
                _ => bindings::kAXErrorSuccess,
            },
        );
        assert_eq!(stopped, None);
        assert!(flags.moved && flags.resized);
        assert!(!flags.sheet_created && !flags.menu_opened);
        assert!(flags.focused_element && flags.main_window && flags.deactivated);

        for fatal in [
            bindings::kAXErrorCannotComplete,
            bindings::kAXErrorAPIDisabled,
            bindings::kAXErrorInvalidUIElement,
        ] {
            let mut registered = Vec::new();
            let mut flags = OptionalRegistrations::default();
            let stopped = register_optional_notifications(
                OPTIONAL_NOTIFICATIONS,
                &mut registered,
                &mut flags,
                || true,
                |name| {
                    if name == "AXMoved" {
                        fatal
                    } else {
                        bindings::kAXErrorSuccess
                    }
                },
            );
            assert_eq!(stopped, Some(("AXMoved", fatal)));
            assert!(flags.focused_element);
            assert!(!flags.moved && !flags.resized);
            assert_eq!(registered, vec!["AXFocusedUIElementChanged"]);
        }

        let mut registered = Vec::new();
        let mut flags = OptionalRegistrations::default();
        let calls = std::cell::Cell::new(0usize);
        let stopped = register_optional_notifications(
            OPTIONAL_NOTIFICATIONS,
            &mut registered,
            &mut flags,
            || calls.get() < 2,
            |_| {
                calls.set(calls.get() + 1);
                bindings::kAXErrorSuccess
            },
        );
        assert_eq!(stopped, None);
        assert_eq!(calls.get(), 2);
        assert!(flags.moved && !flags.resized);
    }

    #[test]
    fn retry_stage_timeout_ms_and_rate_limiting() {
        assert_eq!(retry_stage_timeout_ms("attach"), Some(500));
        assert_eq!(retry_stage_timeout_ms("add_notification"), Some(1000));
        assert_eq!(retry_stage_timeout_ms("create"), None);
        assert_eq!(retry_stage_timeout_ms("main_queue_stalled"), None);

        let mut limiter = RetryWarnLimiter::new(AX_RETRY_WARN_INTERVAL);
        let t0 = Instant::now();
        let k1 = RetryWarnKey {
            stage: "add_notification",
            error: Some(bindings::kAXErrorCannotComplete),
        };
        let k2 = RetryWarnKey {
            stage: "attach",
            error: None,
        };
        assert_eq!(limiter.record(k1, t0), Some(0));
        assert_eq!(limiter.record(k1, t0 + Duration::from_secs(1)), None);
        assert_eq!(limiter.record(k2, t0 + Duration::from_secs(4)), Some(1));
        assert_eq!(limiter.record(k2, t0 + Duration::from_secs(10)), None);
        assert_eq!(limiter.record(k2, t0 + Duration::from_secs(64)), Some(1));
    }

    #[test]
    fn retrying_slot_skips_activation_when_already_stopped() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let (entered_tx, entered_rx) = mpsc::sync_channel::<()>(1);
        let (proceed_tx, proceed_rx) = mpsc::sync_channel::<()>(1);
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
        let activated = Arc::new(AtomicBool::new(false));
        let activated_w = Arc::clone(&activated);

        assert!(!machine.feed(
            "retry-stop-race",
            55_107,
            Duration::from_secs(2),
            move |ready| {
                let Some(channel) = SubscribeSlot::Initial(ready).enter_backoff(machine) else {
                    panic!("expected backoff channel");
                };
                let _ = entered_tx.try_send(());
                let _ = proceed_rx.recv_timeout(Duration::from_secs(2));
                SubscribeSlot::Retrying(channel).activate_and_wait(true, move || {
                    activated_w.store(true, Ordering::Release);
                });
                let _ = exited_tx.try_send(());
            },
        ));
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let stopper = std::thread::spawn(move || {
            let _ = machine.feed("stop", 0, Duration::from_secs(2), |_| {});
        });
        // Give the stopper a moment to invoke `stop()`, then release.
        std::thread::sleep(Duration::from_millis(20));
        let _ = proceed_tx.try_send(());
        stopper.join().unwrap();
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(!activated.load(Ordering::Acquire));
        assert!(!machine.snapshot().connected);
    }
}
