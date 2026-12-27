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
const AX_RETRY_WARN_INTERVAL: Duration = Duration::from_secs(60);
const MAIN_QUEUE_ATTACH_TIMEOUT: Duration = Duration::from_millis(500);
const MAIN_QUEUE_DETACH_TIMEOUT: Duration = Duration::from_millis(500);
const DISPATCH_QUEUE_CAPACITY: usize = 1024;
const OVERFLOW_WARN_INTERVAL: Duration = Duration::from_secs(5);
const OVERFLOW_COALESCE_BATCH: usize = 64;

const REQUIRED_NOTIFICATIONS: &[&str] = &[
    "AXFocusedWindowChanged",
    "AXWindowCreated",
    "AXUIElementDestroyed",
];

const OPTIONAL_NOTIFICATIONS: &[&str] = &[
    "AXFocusedUIElementChanged",
    "AXMainWindowChanged",
    "AXApplicationActivated",
    "AXApplicationDeactivated",
    "AXWindowMiniaturized",
    "AXWindowDeminiaturized",
    "AXMoved",
    "AXResized",
    "AXSheetCreated",
    "AXMenuOpened",
    "AXMenuClosed",
    "AXValueChanged",
    "AXSelectedChildrenChanged",
    "AXSelectedRowsChanged",
    "AXTitleChanged",
];

// Register required notifications first so a transient timeout or permanent
// rejection aborts immediately without issuing optional notification IPCs.
const NOTIFICATIONS: &[&str] = &[
    "AXFocusedWindowChanged",
    "AXWindowCreated",
    "AXUIElementDestroyed",
    "AXFocusedUIElementChanged",
    "AXMainWindowChanged",
    "AXApplicationActivated",
    "AXApplicationDeactivated",
    "AXWindowMiniaturized",
    "AXWindowDeminiaturized",
    "AXMoved",
    "AXResized",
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
    focused_element_registered: bool,
}

static ACTIVE_OBSERVER: Mutex<Option<ActiveObserver>> = Mutex::new(None);
static CURRENT_GENERATION: AtomicU64 = AtomicU64::new(0);
static FOCUSED_UI_ELEMENT_EPOCH: AtomicU64 = AtomicU64::new(0);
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

fn dispatch_sender() -> Option<&'static mpsc::SyncSender<RawAxEvent>> {
    static DISPATCH_TX: OnceLock<Option<mpsc::SyncSender<RawAxEvent>>> = OnceLock::new();
    DISPATCH_TX
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<RawAxEvent>(DISPATCH_QUEUE_CAPACITY);
            match std::thread::Builder::new()
                .name("cua-ax-dispatch".into())
                .spawn(move || {
                    run_dispatch_loop(rx, &DISPATCH_OVERFLOW_DROPPED, handle_raw_event, || {
                        invalidate_focused_ui_element_epoch();
                        crate::input::skylight::invalidate_primed_key_windows();
                        desktop().notice(Event::WindowList, None);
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
        if let Some(tx) = dispatch_sender() {
            try_enqueue_event(tx, event, &DISPATCH_OVERFLOW_DROPPED, || {
                invalidate_focused_ui_element_epoch();
                crate::input::skylight::invalidate_primed_key_windows();
            });
        } else {
            invalidate_focused_ui_element_epoch();
            crate::input::skylight::invalidate_primed_key_windows();
        }
    }));
}

/// Apply synchronous, non-IPC invalidations on `CFRunLoopGetMain()` so focus
/// changes and primed-window invalidations do not wait behind queued blocking
/// events on `cua-ax-dispatch`, and wake the [`AxWait`]s armed for it. Returns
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
            crate::input::skylight::invalidate_primed_key_windows();
            crate::cursor::overlay::request_repin();
            Event::Configure(window)
        }
        // `_AXUIElementGetWindow` maps child controls (e.g. DOM text nodes
        // reflowing while typing in Electron) to their enclosing window id,
        // and Chromium can emit spurious AXMoved/AXResized notifications on
        // the window itself without changing its WindowServer bounds.
        "AXMoved" | "AXResized" if id != 0 && is_window() => {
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
            crate::input::skylight::invalidate_primed_key_windows();
            Event::Menu(window, true)
        }
        "AXMenuClosed" => {
            crate::input::skylight::invalidate_primed_key_windows();
            Event::Menu(window, false)
        }
        // Attached sheets (such as NSAlert) can raise their parent window
        // without emitting AXWindowCreated. Publish a stacking/inventory wake
        // so watchers re-read native state promptly without emitting an
        // unpaired Modal/Open (AXUIElementDestroyed drops non-AXWindow roles)
        // or revoking an active focus loan.
        "AXSheetCreated" => {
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

/// Hand each close to `publish`.
fn apply_id_less_destroy(pid: u32, outcome: IdLessDestroy, publish: impl Fn(Window)) {
    match outcome {
        IdLessDestroy::Churn => {}
        IdLessDestroy::Vanished(ids) => {
            crate::input::skylight::invalidate_primed_key_windows();
            for id in ids {
                publish(Window { pid, id });
            }
        }
        IdLessDestroy::Unresolved => {
            crate::input::skylight::invalidate_primed_key_windows();
            publish(Window { pid, id: 0 });
        }
    }
}

fn own_open_windows(
    pid: u32,
    on_screen: &[crate::windows::WindowDescription],
) -> impl Iterator<Item = (Window, Option<Bounds>)> + '_ {
    on_screen
        .iter()
        .filter(move |w| w.layer == 0 && w.pid as u32 == pid)
        .map(move |w| {
            let window = Window {
                pid,
                id: w.window_id.into(),
            };
            (window, Some(rounded(&w.bounds)))
        })
}

/// Tell `target_desktop` what the target's app has open.
fn seed_open_windows(
    target_desktop: &cua_driver_core::desktop_state::DesktopState,
    target: Window,
    on_screen: &[crate::windows::WindowDescription],
) {
    target_desktop.seed(own_open_windows(target.pid, on_screen));
}

/// Merge currently on-screen windows for `pid` on retry without wiping newer
/// windows adopted during backoff, clearing muted menus, or re-adopting a stale
/// initial target window id that may have already closed.
fn merge_seed_open_windows(
    target_desktop: &cua_driver_core::desktop_state::DesktopState,
    pid: u32,
    on_screen: &[crate::windows::WindowDescription],
) {
    target_desktop.merge_seed(own_open_windows(pid, on_screen));
}

fn watch_on_desktop(
    target_desktop: &'static cua_driver_core::desktop_state::DesktopState,
    target: Window,
    has_main_queue: fn() -> bool,
    on_screen: fn() -> Vec<crate::windows::WindowDescription>,
    bounds_of: fn(u64) -> Option<Bounds>,
    run_subscribe: impl FnOnce(u32, Ready) + Send + 'static,
) {
    let pid = target.pid;
    target_desktop.feed("cua-ax-events", pid, WATCH_WAIT_TIMEOUT, move |ready| {
        if !has_main_queue() {
            return;
        }
        crate::input::skylight::invalidate_primed_key_windows();
        seed_open_windows(target_desktop, target, &on_screen());
        run_subscribe(pid, ready);
    });
    if target.id != 0 {
        target_desktop.adopt(target, bounds_of(target.id));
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
        crate::windows::on_screen_descriptions,
        window_bounds,
        move |pid, ready| subscribe_with_reseed(target_desktop, pid, ready),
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
    crate::input::skylight::invalidate_primed_key_windows();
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

/// Register optional notifications in order until all complete, the caller's
/// `Ready` generation is superseded, or a timeout/fatal AX error occurs.
/// Returns `Some((name, status))` if stopped early by an AX error.
fn register_optional_notifications(
    names: &[&'static str],
    registered: &mut Vec<&'static str>,
    flags: &mut OptionalRegistrations,
    mut is_current: impl FnMut() -> bool,
    mut add_notification: impl FnMut(&'static str) -> bindings::AXError,
) -> Option<(&'static str, bindings::AXError)> {
    for &name in names {
        if !is_current() {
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
}

const DEFAULT_RETRY_BACKOFF: RetryBackoff = RetryBackoff {
    initial: AX_RETRY_INITIAL_BACKOFF,
    max: AX_RETRY_MAX_BACKOFF,
};

fn retry_backoff_delay(attempt: u32, backoff: RetryBackoff) -> Duration {
    let shift = attempt.saturating_sub(1).min(16);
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

enum SubscribeAttempt {
    /// Subscription ran and stopped cleanly, or was superseded while installing.
    Done,
    /// Non-retryable failure; `Ready` has already been dropped.
    Permanent,
    /// Transient failure; any partial observer has already been torn down and
    /// `ready` is returned so the caller can enter backoff without latching
    /// `SourcePhase::Running`.
    Retryable {
        ready: Ready,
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
    ready: Ready,
) -> SubscribeAttempt {
    let Some(source) =
        (unsafe { RetainedRunLoopSource::retain(AXObserverGetRunLoopSource(observer.as_ptr())) })
    else {
        if !is_same_live_process(pid, expected_identity) {
            drop(ready);
            teardown_observer(None, app, observer, registered, None);
            return SubscribeAttempt::Permanent;
        }
        teardown_observer(None, app, observer, registered, None);
        return SubscribeAttempt::Retryable {
            ready,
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
    // until both `CFRunLoopAddSource` and `ready.up(true, ...)` succeed.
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
        focused_element_registered: flags.focused_element,
    });
    invalidate_focused_ui_element_epoch();
    crate::input::skylight::invalidate_primed_key_windows();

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
        if !main_queue_pumped() || !is_same_live_process(pid, expected_identity) {
            drop(ready);
            teardown_observer(Some(source), app, observer, registered, Some(&aborted));
            return SubscribeAttempt::Permanent;
        }
        teardown_observer(Some(source), app, observer, registered, Some(&aborted));
        return SubscribeAttempt::Retryable {
            ready,
            stage: "attach",
            notification: None,
            error: None,
            elapsed_ms,
        };
    }

    if expected_identity.is_some() && !is_same_live_process(pid, expected_identity) {
        drop(ready);
        teardown_observer(Some(source), app, observer, registered, Some(&aborted));
        return SubscribeAttempt::Permanent;
    }

    let stopped = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stopped);
    let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
    if ready.up(true, move || {
        stop_flag.store(true, Ordering::Release);
        let _ = stop_tx.try_send(());
    }) {
        if subscribed {
            if attempt > 1 {
                tracing::info!(
                    pid,
                    attempt,
                    "AXObserver subscription recovered after retry"
                );
            }
            if !stopped.load(Ordering::Acquire) {
                invalidate_focused_ui_element_epoch();
                crate::input::skylight::invalidate_primed_key_windows();
                mark_active_observer_attached(observer_addr, generation);
            }
        }
        let _ = stop_rx.recv();
    }

    // Strict teardown always runs on normal stop or when `ready.up` returns `false`.
    teardown_observer(Some(source), app, observer, registered, Some(&aborted));
    SubscribeAttempt::Done
}

fn subscribe_once(
    pid: u32,
    expected_identity: Option<ProcessStartStamp>,
    attempt: u32,
    ready: Ready,
) -> SubscribeAttempt {
    if !main_queue_pumped() {
        return SubscribeAttempt::Permanent;
    }
    if !main_queue_ready_for_observer() {
        return SubscribeAttempt::Retryable {
            ready,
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
            ready,
            stage: "create",
            notification: None,
            error: (create_status != bindings::kAXErrorSuccess).then_some(create_status),
            elapsed_ms,
        };
    }
    let observer = OwnedObserver(raw_observer);

    let Some(app) = Ax::app(pid as i32) else {
        drop(observer);
        if !is_same_live_process(pid, expected_identity) {
            return SubscribeAttempt::Permanent;
        }
        return SubscribeAttempt::Retryable {
            ready,
            stage: "app_element",
            notification: None,
            error: None,
            elapsed_ms: 0,
        };
    };

    let mut flags = OptionalRegistrations::default();
    let mut registered = Vec::with_capacity(NOTIFICATIONS.len());
    let mut failed_required: Option<(&'static str, bindings::AXError, u64)> = None;
    let mut superseded = false;
    {
        let _timeout = unsafe { ScopedMessagingTimeout::new(*app, AX_SUBSCRIBE_TIMEOUT_SECONDS) };
        for &name in REQUIRED_NOTIFICATIONS {
            if !ready.is_current() {
                superseded = true;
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

    if superseded {
        drop(ready);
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
            drop(ready);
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
            drop(ready);
            teardown_observer(None, app, observer, &registered, None);
            return SubscribeAttempt::Permanent;
        }
        teardown_observer(None, app, observer, &registered, None);
        return SubscribeAttempt::Retryable {
            ready,
            stage: "add_notification",
            notification: Some(name),
            error: Some(status),
            elapsed_ms,
        };
    }

    // Use a shorter timeout for optional notifications and stop early on the
    // first timeout, fatal AX error, or superseded `Ready` generation so a
    // post-required stall cannot block `SourcePhase::Starting` for 15 seconds.
    // Unregistered flags remain `false` (fail-closed).
    {
        let _timeout =
            unsafe { ScopedMessagingTimeout::new(*app, AX_OPTIONAL_SUBSCRIBE_TIMEOUT_SECONDS) };
        if let Some((name, status)) = register_optional_notifications(
            OPTIONAL_NOTIFICATIONS,
            &mut registered,
            &mut flags,
            || ready.is_current(),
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

    if !ready.is_current() {
        drop(ready);
        teardown_observer(None, app, observer, &registered, None);
        return SubscribeAttempt::Done;
    }

    if expected_identity.is_some() && !is_same_live_process(pid, expected_identity) {
        drop(ready);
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
        ready,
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
    pid: u32,
    mut ready: Ready,
    backoff: RetryBackoff,
    mut is_alive: impl FnMut(u32) -> bool,
    mut is_main_queue_pumped: impl FnMut() -> bool,
    mut is_main_queue_ready: impl FnMut() -> bool,
    mut on_retry: impl FnMut(),
    mut attempt_subscribe: impl FnMut(u32, u32, Ready) -> SubscribeAttempt,
) {
    let mut attempt: u32 = 1;
    let mut backoff_step: u32 = 1;
    let mut warn_limiter = RetryWarnLimiter::new(AX_RETRY_WARN_INTERVAL);
    loop {
        if !is_main_queue_pumped() {
            drop(ready);
            return;
        }
        let outcome = if !is_main_queue_ready() {
            SubscribeAttempt::Retryable {
                ready,
                stage: "main_queue_stalled",
                notification: None,
                error: None,
                elapsed_ms: 0,
            }
        } else {
            attempt_subscribe(pid, attempt, ready)
        };
        match outcome {
            SubscribeAttempt::Done | SubscribeAttempt::Permanent => return,
            SubscribeAttempt::Retryable {
                ready: next_ready,
                stage,
                notification,
                error,
                elapsed_ms,
            } => {
                if !is_main_queue_pumped() {
                    tracing::debug!(
                        pid,
                        attempt,
                        stage,
                        "AXObserver subscription failed while main queue is not pumped; not retrying"
                    );
                    drop(next_ready);
                    return;
                }
                if !is_alive(pid) {
                    tracing::debug!(
                        pid,
                        attempt,
                        stage,
                        "AXObserver subscription failed after target process exited, changed, or was inaccessible; not retrying"
                    );
                    drop(next_ready);
                    return;
                }
                let mut delay = retry_backoff_delay(backoff_step, backoff);
                log_retry_failure(
                    &mut warn_limiter,
                    pid,
                    attempt,
                    stage,
                    notification,
                    error,
                    elapsed_ms,
                    delay,
                );
                let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
                let Some(retry) = next_ready.backoff(move || {
                    let _ = stop_tx.try_send(());
                }) else {
                    return;
                };
                loop {
                    match stop_rx.recv_timeout(delay) {
                        Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => return,
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    if !is_main_queue_pumped() {
                        tracing::debug!(
                            pid,
                            attempt,
                            "stopping AXObserver retries: main queue is no longer pumped"
                        );
                        drop(retry);
                        return;
                    }
                    if !is_alive(pid) {
                        tracing::debug!(
                            pid,
                            attempt,
                            "stopping AXObserver retries: target process exited, changed, or was inaccessible"
                        );
                        drop(retry);
                        return;
                    }
                    if is_main_queue_ready() {
                        break;
                    }
                    // Main queue is still pumped, but transiently stalled or a
                    // prior teardown finalizer has not drained yet. Remain in
                    // `Backoff` without creating an observer or enqueueing work
                    // onto `_dispatch_main_q` until both drain to zero.
                    backoff_step = backoff_step.saturating_add(1);
                    delay = retry_backoff_delay(backoff_step, backoff);
                    log_retry_failure(
                        &mut warn_limiter,
                        pid,
                        attempt,
                        "main_queue_stalled",
                        None,
                        None,
                        0,
                        delay,
                    );
                }
                let Some(resumed_ready) = retry.begin() else {
                    return;
                };
                on_retry();
                ready = resumed_ready;
                if stage != "main_queue_stalled" {
                    attempt = attempt.saturating_add(1);
                }
                backoff_step = backoff_step.saturating_add(1);
            }
        }
    }
}

fn subscribe_with_reseed(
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
        pid,
        ready,
        DEFAULT_RETRY_BACKOFF,
        move |pid| is_same_live_process(pid, expected_identity),
        main_queue_pumped,
        main_queue_ready_for_observer,
        move || {
            crate::input::skylight::invalidate_primed_key_windows();
            merge_seed_open_windows(
                target_desktop,
                pid,
                &crate::windows::on_screen_descriptions(),
            );
        },
        move |pid, attempt, ready| subscribe_once(pid, expected_identity, attempt, ready),
    );
}

/// Manages one `AXObserver` lifecycle on `cua-ax-events`, attaching its run-loop
/// source exclusively to `CFRunLoopGetMain()` via `_dispatch_main_q` FIFO
/// barriers and retrying transient failures with bounded exponential backoff.
fn subscribe(pid: u32, ready: Ready) {
    subscribe_with_reseed(desktop(), pid, ready);
}

/// Test hook for integration tests running without an Accessibility TCC grant
/// so they can still exercise the real `AXObserver` lifecycle on
/// `CFRunLoopGetMain()`.
#[doc(hidden)]
pub fn subscribe_for_test(pid: u32, ready: Ready) {
    subscribe(pid, ready);
}

/// Test hook that attaches a real `AXObserver` onto `CFRunLoopGetMain()` and
/// parks until stopped without requiring notification registration, keeping
/// `ACTIVE_OBSERVER.subscribed` fail-closed. Returns `true` when an observer
/// was handed to `attach_and_run_observer` (and therefore will finalize once
/// on OS thread 0).
///
/// Note: `attach_and_run_observer` still calls `ready.up(true, ...)`, which
/// sets `desktop().snapshot().connected = true` while
/// `ACTIVE_OBSERVER.subscribed` remains `false`. Test callers must always drain
/// afterward (for example via a no-op `feed` on scope `0` followed by a
/// main-queue barrier) so `desktop()` returns to disconnected.
#[doc(hidden)]
pub fn attach_observer_for_test(pid: u32, ready: Ready) -> bool {
    if !main_queue_ready_for_observer() {
        return false;
    }
    let Some(expected_identity) = i32::try_from(pid).ok().and_then(live_process_start_stamp) else {
        return false;
    };
    let mut raw_observer = std::ptr::null();
    if unsafe { AXObserverCreate(pid as i32, changed, &mut raw_observer) }
        != bindings::kAXErrorSuccess
        || raw_observer.is_null()
    {
        return false;
    }
    let observer = OwnedObserver(raw_observer);
    let Some(app) = Ax::app(pid as i32) else {
        drop(observer);
        return false;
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
        ready,
    );
    true
}

/// Test hook returning how many `AXObserver` finalizers are currently queued on
/// `_dispatch_main_q` waiting to finish on OS thread 0.
#[doc(hidden)]
pub fn pending_finalizers_for_test() -> usize {
    PENDING_FINALIZERS.load(Ordering::Acquire)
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

        apply_id_less_destroy(4242, outcome, |_| panic!("churn closes nothing"));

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
        let desktop: &'static DesktopState = Box::leak(Box::default());
        let watch = |target| {
            watch_on_desktop(
                desktop,
                target,
                || false,
                || panic!("nothing is read without a main queue"),
                |_| None,
                |_, _| panic!("nothing is observed without a main queue"),
            )
        };
        watch(Window { pid: 56, id: 299 });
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
        let before = crate::input::skylight::thread_primed_invalidations_for_test();
        apply_id_less_destroy(42, IdLessDestroy::Churn, |_| {});
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            before
        );

        apply_id_less_destroy(42, IdLessDestroy::Vanished(vec![7]), |_| {});
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            before + 1
        );

        apply_id_less_destroy(42, IdLessDestroy::Unresolved, |_| {});
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            before + 2
        );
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
            focused_element_registered: true,
        };

        // Unattached (before CFRunLoopAddSource + ready.up) returns None for all helpers.
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            attached: false,
            ..full
        });
        assert_eq!(active_primed_observer_generation(42), None);
        assert_eq!(active_focused_element_observer_state(42), None);

        // Unsubscribed stays None even after mark_active_observer_attached.
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            subscribed: false,
            attached: false,
            ..full
        });
        mark_active_observer_attached(1, generation);
        assert_eq!(active_primed_observer_generation(42), None);
        assert_eq!(active_focused_element_observer_state(42), None);

        // Subscribed + mark_active_observer_attached activates all helpers.
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            attached: false,
            ..full
        });
        mark_active_observer_attached(1, generation);
        assert_eq!(active_primed_observer_generation(42), Some(generation));
        assert_eq!(active_primed_observer_generation(43), None);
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

        // Advancing CURRENT_GENERATION invalidates all three helpers immediately.
        CURRENT_GENERATION.fetch_add(1, Ordering::AcqRel);
        assert_eq!(active_primed_observer_generation(42), None);
        assert_eq!(active_focused_element_observer_state(42), None);

        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = prev;
    }

    #[test]
    fn callback_invalidates_focused_element_and_primed_caches_synchronously() {
        let _serial = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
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

        // Focus/minimize/sheet/menu notifications invalidate PrimedKeyWindows immediately.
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
            assert!(!note_ax_notification_in_callback(foreign_pid, note));
            assert_eq!(
                crate::input::skylight::thread_primed_invalidations_for_test(),
                before + 1,
                "{note} must invalidate PrimedKeyWindows immediately in callback"
            );
        }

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
            bindings::kAXErrorInvalidUIElementObserver,
        ] {
            assert!(!is_permanent_ax_error(transient), "{transient}");
        }
    }

    #[test]
    fn subscribe_loop_retries_with_backoff_and_connects() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let on_retry_calls = Arc::new(AtomicUsize::new(0));
        let active_observers = Arc::new(AtomicUsize::new(0));
        let timestamps = Arc::new(Mutex::new(Vec::<Instant>::new()));
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);

        let att = Arc::clone(&attempts);
        let retries = Arc::clone(&on_retry_calls);
        let active = Arc::clone(&active_observers);
        let times = Arc::clone(&timestamps);
        let backoff = RetryBackoff {
            initial: Duration::from_millis(20),
            max: Duration::from_millis(60),
        };
        let connected = machine.feed("test-retry", 42, Duration::from_secs(2), move |ready| {
            let active_ref = Arc::clone(&active);
            let retries_ref = Arc::clone(&retries);
            run_subscribe_loop(
                42,
                ready,
                backoff,
                |_| true,
                || true,
                || true,
                move || {
                    assert_eq!(
                        active_ref.load(Ordering::Acquire),
                        0,
                        "previous partial observer must be torn down before retry"
                    );
                    retries_ref.fetch_add(1, Ordering::AcqRel);
                },
                move |_pid, attempt, ready| {
                    let n = att.fetch_add(1, Ordering::AcqRel) + 1;
                    assert_eq!(n as u32, attempt);
                    times.lock().unwrap().push(Instant::now());
                    // Simulate creating an observer and tearing it down on failure.
                    active.fetch_add(1, Ordering::AcqRel);
                    if n < 3 {
                        active.fetch_sub(1, Ordering::AcqRel);
                        return SubscribeAttempt::Retryable {
                            ready,
                            stage: "add_notification",
                            notification: Some("AXWindowCreated"),
                            error: Some(bindings::kAXErrorCannotComplete),
                            elapsed_ms: 1000,
                        };
                    }
                    let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
                    if ready.up(true, move || {
                        let _ = stop_tx.try_send(());
                    }) {
                        let _ = stop_rx.recv();
                    }
                    active.fetch_sub(1, Ordering::AcqRel);
                    SubscribeAttempt::Done
                },
            );
            let _ = exited_tx.try_send(());
        });
        assert!(!connected, "initial failed attempt must return false");

        assert!(
            machine
                .until(Instant::now() + Duration::from_secs(2), |s| s
                    .connected
                    .then_some(()))
                .is_some(),
            "subscription must recover to connected after backoff retries"
        );
        assert_eq!(attempts.load(Ordering::Acquire), 3);
        assert_eq!(on_retry_calls.load(Ordering::Acquire), 2);
        assert_eq!(active_observers.load(Ordering::Acquire), 1);
        let recorded = timestamps.lock().unwrap().clone();
        assert_eq!(recorded.len(), 3);
        assert!(recorded[1].saturating_duration_since(recorded[0]) >= Duration::from_millis(12));
        assert!(recorded[2].saturating_duration_since(recorded[1]) >= Duration::from_millis(25));

        assert!(!machine.feed("stop", 0, Duration::from_secs(2), |_| {}));
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(active_observers.load(Ordering::Acquire), 0);
        assert!(!machine.snapshot().connected);
    }

    #[test]
    fn subscribe_loop_stops_retrying_when_pid_exits() {
        // Real exited process yields ESRCH and DeadOrZombie.
        let mut child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn /usr/bin/true");
        let dead_pid = child.id();
        let _ = child.wait().expect("reap /usr/bin/true");
        assert_eq!(
            crate::apps::process_exists(dead_pid as i32)
                .expect_err("exited pid must fail process_exists")
                .raw_os_error(),
            Some(libc::ESRCH)
        );
        assert_eq!(
            probe_process_identity(dead_pid),
            ProcessIdentityProbe::DeadOrZombie
        );
        let own_pid = std::process::id();
        let ProcessIdentityProbe::Live(own_stamp) = probe_process_identity(own_pid) else {
            panic!("current process must resolve to Live identity");
        };
        assert!(is_same_live_process(own_pid, Some(own_stamp)));

        // Case 1: already dead when first attempt fails -> no backoff, no retry.
        let machine: &'static DesktopState = Box::leak(Box::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
        let att = Arc::clone(&attempts);
        let started = Instant::now();
        assert!(
            !machine.feed("dead-now", dead_pid, Duration::from_secs(2), move |ready| {
                run_subscribe_loop(
                    dead_pid,
                    ready,
                    RetryBackoff {
                        initial: Duration::from_secs(60),
                        max: Duration::from_secs(60),
                    },
                    |_| false,
                    || true,
                    || true,
                    || panic!("must not retry a dead pid"),
                    move |_, _, ready| {
                        att.fetch_add(1, Ordering::AcqRel);
                        SubscribeAttempt::Retryable {
                            ready,
                            stage: "add_notification",
                            notification: Some("AXFocusedWindowChanged"),
                            error: Some(bindings::kAXErrorInvalidUIElement),
                            elapsed_ms: 0,
                        }
                    },
                );
                let _ = exited_tx.try_send(());
            },)
        );
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(started.elapsed() < Duration::from_millis(500));
        assert_eq!(attempts.load(Ordering::Acquire), 1);
        assert!(!machine.snapshot().connected);

        // Case 2: exits during backoff sleep -> deterministic transition via
        // check counter (first check enters backoff, second check after wake
        // reports exited) so preemption cannot cause a second attempt.
        let alive_checks = Arc::new(AtomicUsize::new(0));
        let attempts = Arc::new(AtomicUsize::new(0));
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
        let checks_ref = Arc::clone(&alive_checks);
        let att = Arc::clone(&attempts);
        assert!(!machine.feed(
            "dead-later",
            999_001,
            Duration::from_secs(2),
            move |ready| {
                run_subscribe_loop(
                    999_001,
                    ready,
                    RetryBackoff {
                        initial: Duration::from_millis(10),
                        max: Duration::from_millis(10),
                    },
                    move |_| checks_ref.fetch_add(1, Ordering::AcqRel) == 0,
                    || true,
                    || true,
                    || panic!("must not retry after pid exits during backoff"),
                    move |_, _, ready| {
                        att.fetch_add(1, Ordering::AcqRel);
                        SubscribeAttempt::Retryable {
                            ready,
                            stage: "add_notification",
                            notification: Some("AXWindowCreated"),
                            error: Some(bindings::kAXErrorCannotComplete),
                            elapsed_ms: 1000,
                        }
                    },
                );
                let _ = exited_tx.try_send(());
            },
        ));
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(alive_checks.load(Ordering::Acquire), 2);
        assert_eq!(attempts.load(Ordering::Acquire), 1);
        assert!(!machine.snapshot().connected);
    }

    #[test]
    fn subscribe_loop_exits_promptly_when_stopped_during_backoff_or_permanent_error() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
        let att = Arc::clone(&attempts);
        let started = Instant::now();
        assert!(!machine.feed(
            "long-backoff",
            55_001,
            Duration::from_secs(2),
            move |ready| {
                run_subscribe_loop(
                    55_001,
                    ready,
                    RetryBackoff {
                        initial: Duration::from_secs(60),
                        max: Duration::from_secs(60),
                    },
                    |_| true,
                    || true,
                    || true,
                    || panic!("stopped before retry"),
                    move |_, _, ready| {
                        att.fetch_add(1, Ordering::AcqRel);
                        SubscribeAttempt::Retryable {
                            ready,
                            stage: "attach",
                            notification: None,
                            error: None,
                            elapsed_ms: 500,
                        }
                    },
                );
                let _ = exited_tx.try_send(());
            },
        ));
        assert!(started.elapsed() < Duration::from_millis(500));

        let stop_started = Instant::now();
        assert!(!machine.feed("stop", 0, Duration::from_secs(2), |_| {}));
        assert!(
            stop_started.elapsed() < Duration::from_millis(500),
            "teardown during backoff must exit promptly: {:?}",
            stop_started.elapsed()
        );
        assert!(exited_rx.try_recv().is_ok());
        assert_eq!(attempts.load(Ordering::Acquire), 1);

        // Permanent failures never enter backoff.
        let (perm_tx, perm_rx) = mpsc::sync_channel::<()>(1);
        let perm_started = Instant::now();
        assert!(
            !machine.feed("perm", 55_002, Duration::from_secs(2), move |ready| {
                run_subscribe_loop(
                    55_002,
                    ready,
                    RetryBackoff {
                        initial: Duration::from_secs(60),
                        max: Duration::from_secs(60),
                    },
                    |_| true,
                    || true,
                    || true,
                    || panic!("must not retry permanent failure"),
                    |_, _, _ready| SubscribeAttempt::Permanent,
                );
                let _ = perm_tx.try_send(());
            })
        );
        perm_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(perm_started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn subscribe_loop_stays_in_backoff_while_main_queue_stalled_and_exits_when_unpumped() {
        let machine: &'static DesktopState = Box::leak(Box::default());
        let attempts = Arc::new(AtomicUsize::new(0));
        let on_retry_calls = Arc::new(AtomicUsize::new(0));
        let ready_checks = Arc::new(AtomicUsize::new(0));
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);

        let att = Arc::clone(&attempts);
        let retries = Arc::clone(&on_retry_calls);
        let checks = Arc::clone(&ready_checks);
        let backoff = RetryBackoff {
            initial: Duration::from_millis(10),
            max: Duration::from_millis(15),
        };
        // Main queue is pumped, but transiently stalled/finalizer-pending for
        // the first 3 readiness checks. Must stay in Backoff without calling
        // `attempt_subscribe` or `on_retry`, then connect once it clears.
        assert!(!machine.feed(
            "stalled-then-ready",
            55_003,
            Duration::from_secs(2),
            move |ready| {
                run_subscribe_loop(
                    55_003,
                    ready,
                    backoff,
                    |_| true,
                    || true,
                    move || checks.fetch_add(1, Ordering::AcqRel) >= 3,
                    move || {
                        retries.fetch_add(1, Ordering::AcqRel);
                    },
                    move |_, attempt, ready| {
                        let n = att.fetch_add(1, Ordering::AcqRel) + 1;
                        assert_eq!(attempt, 1);
                        assert_eq!(n, 1);
                        let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
                        if ready.up(true, move || {
                            let _ = stop_tx.try_send(());
                        }) {
                            let _ = stop_rx.recv();
                        }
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
        assert_eq!(on_retry_calls.load(Ordering::Acquire), 1);
        assert!(ready_checks.load(Ordering::Acquire) >= 4);
        assert!(!machine.feed("stop", 0, Duration::from_secs(2), |_| {}));
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // While stuck in Backoff behind a stalled/pending finalizer, flipping
        // `is_main_queue_pumped` to `false` exits permanently without invoking
        // `attempt_subscribe` or `on_retry`.
        let pumped_checks = Arc::new(AtomicUsize::new(0));
        let ready_checks = Arc::new(AtomicUsize::new(0));
        let (exited_tx, exited_rx) = mpsc::sync_channel::<()>(1);
        let p_checks = Arc::clone(&pumped_checks);
        let r_checks = Arc::clone(&ready_checks);
        assert!(!machine.feed(
            "stalled-then-unpumped",
            55_004,
            Duration::from_secs(2),
            move |ready| {
                run_subscribe_loop(
                    55_004,
                    ready,
                    backoff,
                    |_| true,
                    // Stay pumped through initial checks and 2 backoff ticks,
                    // then report unpumped.
                    move || p_checks.fetch_add(1, Ordering::AcqRel) < 4,
                    move || {
                        r_checks.fetch_add(1, Ordering::AcqRel);
                        false
                    },
                    || panic!("must not call on_retry while main queue is stalled"),
                    |_, _, _| panic!("must not call attempt_subscribe while main queue is stalled"),
                );
                let _ = exited_tx.try_send(());
            },
        ));
        exited_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(ready_checks.load(Ordering::Acquire) >= 3);
        assert!(!machine.snapshot().connected);
    }

    #[test]
    fn process_identity_rejects_mismatch_zombie_dead_and_eperm() {
        let own_pid = std::process::id();
        let ProcessIdentityProbe::Live(stamp) = probe_process_identity(own_pid) else {
            panic!("current process must be Live");
        };
        assert!(is_same_live_process(own_pid, Some(stamp)));
        assert!(!is_same_live_process(
            own_pid,
            Some((stamp.0.wrapping_sub(1), stamp.1))
        ));
        assert!(!is_same_live_process(
            own_pid,
            Some((stamp.0, stamp.1.wrapping_add(1)))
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

        // Un-reaped zombie child must be rejected as DeadOrZombie before wait().
        let mut child = std::process::Command::new("/usr/bin/true")
            .spawn()
            .expect("spawn /usr/bin/true");
        let zombie_pid = child.id();
        let deadline = Instant::now() + Duration::from_secs(2);
        while probe_process_identity(zombie_pid) != ProcessIdentityProbe::DeadOrZombie {
            assert!(
                Instant::now() < deadline,
                "exited child did not transition to zombie/dead in time"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Confirm the child is still un-reaped (kill(pid, 0) == 0) and rejected.
        assert_eq!(unsafe { libc::kill(zombie_pid as i32, 0) }, 0);
        assert!(!is_same_live_process(zombie_pid, Some(stamp)));
        let _ = child.wait();
        assert_eq!(
            probe_process_identity(zombie_pid),
            ProcessIdentityProbe::DeadOrZombie
        );

        // Cross-user PID (launchd = 1) when running unprivileged yields
        // PermissionDenied and refuses retry identity verification.
        if unsafe { libc::geteuid() } != 0
            && unsafe { libc::kill(1, 0) } != 0
            && std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
        {
            assert_eq!(
                probe_process_identity(1),
                ProcessIdentityProbe::PermissionDenied
            );
            assert!(!is_same_live_process(1, None));
        }
    }

    #[test]
    fn optional_notifications_abort_early_on_timeout_fatal_or_supersession() {
        // Unsupported / not-implemented optional notifications do not stop the loop.
        let mut registered = Vec::new();
        let mut flags = OptionalRegistrations::default();
        let mut visited = Vec::new();
        let stopped = register_optional_notifications(
            OPTIONAL_NOTIFICATIONS,
            &mut registered,
            &mut flags,
            || true,
            |name| {
                visited.push(name);
                match name {
                    "AXSheetCreated" => bindings::kAXErrorNotificationUnsupported,
                    "AXMenuOpened" => bindings::kAXErrorNotImplemented,
                    _ => bindings::kAXErrorSuccess,
                }
            },
        );
        assert_eq!(stopped, None);
        assert_eq!(visited.len(), OPTIONAL_NOTIFICATIONS.len());
        assert!(!flags.sheet_created);
        assert!(!flags.menu_opened);
        assert!(
            flags.focused_element
                && flags.main_window
                && flags.deactivated
                && flags.miniaturized
                && flags.deminiaturized
                && flags.menu_closed
        );
        assert!(registered.contains(&"AXMoved"));
        assert!(registered.contains(&"AXResized"));
        assert!(registered.contains(&"AXValueChanged"));
        assert!(registered.contains(&"AXSelectedChildrenChanged"));
        assert!(registered.contains(&"AXSelectedRowsChanged"));
        assert!(registered.contains(&"AXTitleChanged"));

        // Timeout or fatal error aborts immediately on the failing notification.
        for fatal in [
            bindings::kAXErrorCannotComplete,
            bindings::kAXErrorAPIDisabled,
            bindings::kAXErrorInvalidUIElement,
        ] {
            let mut registered = Vec::new();
            let mut flags = OptionalRegistrations::default();
            let mut visited = Vec::new();
            let stopped = register_optional_notifications(
                OPTIONAL_NOTIFICATIONS,
                &mut registered,
                &mut flags,
                || true,
                |name| {
                    visited.push(name);
                    if name == "AXMainWindowChanged" {
                        fatal
                    } else {
                        bindings::kAXErrorSuccess
                    }
                },
            );
            assert_eq!(stopped, Some(("AXMainWindowChanged", fatal)));
            assert_eq!(
                visited,
                vec!["AXFocusedUIElementChanged", "AXMainWindowChanged"]
            );
            assert_eq!(registered, vec!["AXFocusedUIElementChanged"]);
            assert!(flags.focused_element);
            assert!(!flags.main_window);
            assert!(!flags.deactivated);
            assert!(!flags.miniaturized);
            assert!(!registered.contains(&"AXMoved"));
        }

        // Superseded `Ready` stops before invoking the next notification.
        let mut registered = Vec::new();
        let mut flags = OptionalRegistrations::default();
        let calls = std::cell::Cell::new(0usize);
        let stopped = register_optional_notifications(
            OPTIONAL_NOTIFICATIONS,
            &mut registered,
            &mut flags,
            || calls.get() < 2,
            |_name| {
                calls.set(calls.get() + 1);
                bindings::kAXErrorSuccess
            },
        );
        assert_eq!(stopped, None);
        assert_eq!(calls.get(), 2);
        assert_eq!(registered.len(), 2);
        assert!(!flags.deactivated);
        assert!(!registered.contains(&"AXApplicationActivated"));
    }

    #[test]
    fn merge_seed_open_windows_preserves_newer_adopted_window_and_skips_stale_target() {
        let pid = 777u32;
        let machine = DesktopState::default();

        // Initial watch adopts stale window 1; during backoff window 1 is
        // forgotten, window 2 is adopted, and a menu is muted.
        machine.seed([(Window { pid, id: 1 }, Some((0, 0, 100, 100)))]);
        machine.adopt(Window { pid, id: 2 }, Some((10, 10, 200, 200)));
        machine.mute_menu(2, 3);
        machine.forget(1);
        machine.publish(Event::Connected);
        let listed_epoch = machine.snapshot().windows_epoch;
        machine.list(listed_epoch, [2]);

        // Current on-screen list contains newly observed window 3, an unrelated
        // process's window 4, and a non-layer-0 window 5 (window 2 absent).
        let mut fresh = described(3, pid as i32);
        fresh.bounds = crate::windows::WindowBounds {
            x: 20.0,
            y: 30.0,
            width: 400.0,
            height: 300.0,
        };
        let other = described(4, 888);
        let mut floating = described(5, pid as i32);
        floating.layer = 3;

        merge_seed_open_windows(&machine, pid, &[fresh, other, floating]);
        assert!(!machine.is_open(1), "stale initial window must not return");
        assert!(
            machine.is_open(2),
            "window adopted during backoff must stay"
        );
        assert!(machine.is_open(3), "fresh on-screen window must be merged");
        assert!(!machine.is_open(4), "other pid window must be ignored");
        assert!(!machine.is_open(5), "non-layer-0 window must be ignored");
        assert!(machine.unmute_menu(2, 3), "muted menu must stay preserved");
        assert!(
            machine.listed(listed_epoch).is_none(),
            "cached window list must be cleared on retry reseed"
        );
    }

    #[test]
    fn retry_stage_timeout_ms_and_rate_limiting() {
        assert_eq!(retry_stage_timeout_ms("attach"), Some(500));
        assert_eq!(retry_stage_timeout_ms("add_notification"), Some(1000));
        assert_eq!(retry_stage_timeout_ms("create"), None);
        assert_eq!(retry_stage_timeout_ms("app_element"), None);
        assert_eq!(retry_stage_timeout_ms("runloop_source"), None);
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
        assert_eq!(limiter.record(k1, t0 + Duration::from_secs(3)), None);
        assert_eq!(limiter.record(k2, t0 + Duration::from_secs(4)), Some(2));
        assert_eq!(limiter.record(k2, t0 + Duration::from_secs(10)), None);
        assert_eq!(limiter.record(k2, t0 + Duration::from_secs(64)), Some(1));
    }
}
