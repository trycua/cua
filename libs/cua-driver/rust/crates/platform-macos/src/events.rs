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
    main_thread::{dispatch_main_uncancellable, main_queue_available},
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
        atomic::{AtomicBool, AtomicU64, Ordering},
        mpsc, Arc, Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

const WATCH_WAIT_TIMEOUT: Duration = Duration::from_millis(1000);
const AX_SUBSCRIBE_TIMEOUT_SECONDS: f32 = 0.25;
const AX_TEARDOWN_TIMEOUT_SECONDS: f32 = 0.25;
const MAIN_QUEUE_ATTACH_TIMEOUT: Duration = Duration::from_millis(500);
const MAIN_QUEUE_DETACH_TIMEOUT: Duration = Duration::from_millis(500);
const DISPATCH_QUEUE_CAPACITY: usize = 1024;
const OVERFLOW_WARN_INTERVAL: Duration = Duration::from_secs(5);
const OVERFLOW_COALESCE_BATCH: usize = 64;

const NOTIFICATIONS: &[&str] = &[
    "AXFocusedWindowChanged",
    "AXFocusedUIElementChanged",
    "AXMainWindowChanged",
    "AXApplicationActivated",
    "AXApplicationDeactivated",
    "AXWindowMiniaturized",
    "AXWindowDeminiaturized",
    "AXMoved",
    "AXResized",
    "AXWindowCreated",
    "AXSheetCreated",
    "AXUIElementDestroyed",
    "AXMenuOpened",
    "AXMenuClosed",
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
static DISPATCH_OVERFLOW_DROPPED: AtomicU64 = AtomicU64::new(0);
static FINALIZED_ON_MAIN_COUNT: AtomicU64 = AtomicU64::new(0);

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

/// `(pid, generation)` of the currently active, attached, subscribed
/// `AXObserver` when it registered every stacking notification required to
/// invalidate confirmed overlay pins (`AXWindowCreated`,
/// `AXUIElementDestroyed`, and `AXFocusedWindowChanged` via `subscribed`, plus
/// `AXMainWindowChanged`, `AXWindowMiniaturized`, `AXWindowDeminiaturized`,
/// and `AXSheetCreated`), or `None` otherwise.
pub(crate) fn current_stacking_observer() -> Option<(u32, u64)> {
    let guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .filter(|active| {
            active.subscribed
                && active.attached
                && active.main_window_registered
                && active.miniaturized_registered
                && active.deminiaturized_registered
                && active.sheet_created_registered
                && is_current_generation(active.generation)
        })
        .map(|active| (active.pid, active.generation))
}

/// Generation of the active, attached, subscribed `AXObserver` for `pid` when
/// it registered every stacking notification required to invalidate confirmed
/// overlay pins, or `None` otherwise.
pub(crate) fn active_stacking_observer_generation(pid: u32) -> Option<u64> {
    current_stacking_observer()
        .filter(|&(active_pid, _)| active_pid == pid)
        .map(|(_, generation)| generation)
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
}

impl OverflowReporter {
    fn new() -> Self {
        Self {
            last_warn: None,
            suppressed: 0,
        }
    }

    /// Record `dropped` newly observed overflow drops at `now`. Returns
    /// `Some(total_since_last_warn)` when a rate-limited warning should emit.
    fn record(&mut self, dropped: u64, now: Instant) -> Option<u64> {
        let total = self.suppressed.saturating_add(dropped);
        let should_warn = self
            .last_warn
            .is_none_or(|prev| now.saturating_duration_since(prev) >= OVERFLOW_WARN_INTERVAL);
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
                        crate::windows::invalidate_window_description_cache();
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

fn invalidate_cache_for_ax_notification(name: &str, window_id: u64, is_non_window_role: bool) {
    match name {
        "AXMoved"
        | "AXResized"
        | "AXWindowMiniaturized"
        | "AXWindowDeminiaturized"
        | "AXUIElementDestroyed"
        | "AXWindowCreated" => {
            if is_non_window_role {
                return;
            }
            let invalidates_parent = matches!(name, "AXUIElementDestroyed" | "AXWindowCreated");
            if let Ok(wid) = u32::try_from(window_id) {
                if wid != 0 {
                    crate::windows::invalidate_window_description(wid);
                    if invalidates_parent {
                        crate::capture::invalidate_window_parent(wid);
                    }
                } else {
                    crate::windows::invalidate_window_description_cache();
                    if invalidates_parent {
                        crate::capture::invalidate_window_parent_cache();
                    }
                }
            }
        }
        "AXSheetCreated" => {
            crate::windows::invalidate_window_description_cache();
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
        if let Some(tx) = dispatch_sender() {
            try_enqueue_event(tx, event, &DISPATCH_OVERFLOW_DROPPED, || {
                invalidate_focused_ui_element_epoch();
                crate::windows::invalidate_window_description_cache();
                crate::input::skylight::invalidate_primed_key_windows();
                crate::cursor::overlay::invalidate_confirmed_pin();
            });
        } else {
            invalidate_focused_ui_element_epoch();
            crate::windows::invalidate_window_description_cache();
            crate::input::skylight::invalidate_primed_key_windows();
            crate::cursor::overlay::invalidate_confirmed_pin();
        }
    }));
}

/// Apply synchronous, non-IPC invalidations on `CFRunLoopGetMain()` so focus
/// changes and primed-window invalidations do not wait behind queued blocking
/// events on `cua-ax-dispatch`. Returns `true` when the notification is fully
/// handled here and should not be enqueued (`AXFocusedUIElementChanged`).
fn note_ax_notification_in_callback(pid: u32, name: &str) -> bool {
    let own = pid == std::process::id();
    if name == "AXFocusedUIElementChanged" {
        if !own {
            invalidate_focused_ui_element_epoch();
        }
        return true;
    }
    if !own {
        if !matches!(name, "AXMoved" | "AXResized") {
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
    }
    false
}

/// Ignore AX events for `cua-driver`'s own process or registered cursor-overlay
/// windows so ordering/updating the overlay never bumps `DesktopState` epochs
/// or flushes `WindowDescriptionCache`.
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

/// Invalidate only the cached descriptions of windows that are gone, and
/// hand each close to `publish`.
fn apply_id_less_destroy(pid: u32, outcome: IdLessDestroy, publish: impl Fn(Window)) {
    match outcome {
        IdLessDestroy::Churn => {}
        IdLessDestroy::Vanished(ids) => {
            crate::input::skylight::invalidate_primed_key_windows();
            for id in ids {
                if let Ok(window_id) = u32::try_from(id) {
                    crate::windows::invalidate_window_description(window_id);
                }
                publish(Window { pid, id });
            }
        }
        IdLessDestroy::Unresolved => {
            crate::windows::invalidate_window_description_cache();
            crate::input::skylight::invalidate_primed_key_windows();
            publish(Window { pid, id: 0 });
        }
    }
}

fn seed_and_adopt_from_cache(
    target_desktop: &cua_driver_core::desktop_state::DesktopState,
    target: Window,
) {
    let pid = target.pid as i32;
    target_desktop.seed(
        crate::windows::cached_descriptions_for_pid(pid)
            .into_iter()
            .filter(|w| w.layer == 0 && w.is_on_screen)
            .map(|w| {
                let window = Window {
                    pid: target.pid,
                    id: w.window_id.into(),
                };
                (window, Some(rounded(&w.bounds)))
            }),
    );
    if target.id != 0 {
        let cached = crate::windows::cached_window_description(target.id as u32)
            .as_ref()
            .and_then(rounded_bounds);
        target_desktop.adopt(target, cached);
    }
}

fn watch_on_desktop(
    target_desktop: &'static cua_driver_core::desktop_state::DesktopState,
    target: Window,
    has_main_queue: fn() -> bool,
    run_subscribe: fn(u32, Ready),
) {
    let pid = target.pid;
    target_desktop.feed("cua-ax-events", pid, WATCH_WAIT_TIMEOUT, move |ready| {
        if !has_main_queue() {
            return;
        }
        crate::window_change_detector::invalidate_known_windows();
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
    watch_on_desktop(desktop(), target, main_queue_available, subscribe);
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
    let (done_tx, done_rx) = mpsc::sync_channel::<()>(1);
    dispatch_main_uncancellable(move || {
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

/// Manages one `AXObserver` lifecycle on `cua-ax-events`, attaching its run-loop
/// source exclusively to `CFRunLoopGetMain()` via `_dispatch_main_q` FIFO
/// barriers.
fn subscribe(pid: u32, ready: Ready) {
    if !main_queue_available() {
        return;
    }

    let mut raw_observer = std::ptr::null();
    if unsafe { AXObserverCreate(pid as i32, changed, &mut raw_observer) } != 0
        || raw_observer.is_null()
    {
        return;
    }
    let observer = OwnedObserver(raw_observer);

    let Some(app) = Ax::app(pid as i32) else {
        drop(observer);
        return;
    };

    let mut subscribed = true;
    let mut deactivated_registered = false;
    let mut sheet_created_registered = false;
    let mut miniaturized_registered = false;
    let mut deminiaturized_registered = false;
    let mut main_window_registered = false;
    let mut menu_opened_registered = false;
    let mut menu_closed_registered = false;
    let mut moved_registered = false;
    let mut resized_registered = false;
    let mut focused_element_registered = false;
    let mut registered = Vec::with_capacity(NOTIFICATIONS.len());
    {
        let _timeout = unsafe { ScopedMessagingTimeout::new(*app, AX_SUBSCRIBE_TIMEOUT_SECONDS) };
        for &name in NOTIFICATIONS {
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
                match name {
                    "AXApplicationDeactivated" => deactivated_registered = true,
                    "AXSheetCreated" => sheet_created_registered = true,
                    "AXWindowMiniaturized" => miniaturized_registered = true,
                    "AXWindowDeminiaturized" => deminiaturized_registered = true,
                    "AXMainWindowChanged" => main_window_registered = true,
                    "AXMenuOpened" => menu_opened_registered = true,
                    "AXMenuClosed" => menu_closed_registered = true,
                    "AXMoved" => moved_registered = true,
                    "AXResized" => resized_registered = true,
                    "AXFocusedUIElementChanged" => focused_element_registered = true,
                    _ => {}
                }
            }
            if matches!(
                name,
                "AXWindowCreated" | "AXUIElementDestroyed" | "AXFocusedWindowChanged"
            ) {
                subscribed &= status == bindings::kAXErrorSuccess;
            }
        }
    }

    let Some(source) =
        (unsafe { RetainedRunLoopSource::retain(AXObserverGetRunLoopSource(observer.as_ptr())) })
    else {
        drop(ready);
        teardown_observer(None, app, observer, &registered, None);
        return;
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
    // until both `CFRunLoopAddSource` and `ready.up(subscribed, ...)` succeed.
    *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
        observer_addr,
        generation,
        pid,
        subscribed,
        attached: false,
        deactivated_registered,
        sheet_created_registered,
        miniaturized_registered,
        deminiaturized_registered,
        main_window_registered,
        menus_registered: menu_opened_registered && menu_closed_registered,
        geometry_registered: moved_registered && resized_registered,
        focused_element_registered,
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

    if attached {
        let stopped = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stopped);
        let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
        if ready.up(subscribed, move || {
            stop_flag.store(true, Ordering::Release);
            let _ = stop_tx.try_send(());
        }) {
            if subscribed && !stopped.load(Ordering::Acquire) {
                invalidate_focused_ui_element_epoch();
                crate::input::skylight::invalidate_primed_key_windows();
                mark_active_observer_attached(observer_addr, generation);
            }
            let _ = stop_rx.recv();
        }
    } else {
        drop(ready);
    }

    // Strict teardown (always runs on normal stop, when `ready.up` returns
    // `false`, or when attaching the source timed out).
    teardown_observer(Some(source), app, observer, &registered, Some(&aborted));
}

/// Test hook for integration tests running without an Accessibility TCC grant
/// so they can still exercise the real `AXObserver` lifecycle on
/// `CFRunLoopGetMain()`.
#[doc(hidden)]
pub fn subscribe_for_test(pid: u32, ready: Ready) {
    subscribe(pid, ready);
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

    /// Content churn leaves the window description cache alone, every
    /// candidate is checked in one lookup, and a failed lookup fails closed.
    #[test]
    fn id_less_destroy_churn_keeps_cache_and_checks_all_windows_in_one_lookup() {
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
    fn overflow_reporter_rate_limits_and_accumulates_drops() {
        let mut reporter = OverflowReporter::new();
        let t0 = Instant::now();
        assert_eq!(reporter.record(4, t0), Some(4));
        assert_eq!(reporter.record(7, t0 + Duration::from_secs(1)), None);
        assert_eq!(reporter.record(3, t0 + Duration::from_secs(2)), None);
        assert_eq!(reporter.record(2, t0 + OVERFLOW_WARN_INTERVAL), Some(12));
    }

    #[test]
    fn watch_seeds_from_cache_without_windowserver_ipc_or_blocking_on_stalled_prior() {
        let _guard = TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _cache_guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::windows::invalidate_window_description_cache();
        crate::windows::record_window_description_for_test(crate::windows::WindowDescription {
            window_id: 0x7FFF_0201,
            pid: 55,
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
        });
        crate::windows::record_window_description_for_test(crate::windows::WindowDescription {
            window_id: 0x7FFF_0202,
            pid: 99,
            app_name: "Other".into(),
            title: "Other".into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 200.0,
                height: 200.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        });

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
            "watch caller thread must not invoke CGWindowListCopyWindowInfo or describe_window"
        );
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            *WORKER_COUNTERS.get().unwrap().lock().unwrap(),
            Some((0, 0)),
            "cua-ax-events thread must not invoke CGWindowListCopyWindowInfo or describe_window"
        );
        assert!(machine.is_open(0x7FFF_0201));
        assert!(!machine.is_open(0x7FFF_0202));
        // Matching Configure is suppressed when exact rounded bounds were seeded.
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

        // Uncached window id is adopted open without invoking describe_window.
        crate::windows::reset_thread_ipc_counters_for_test();
        watch_on_desktop(
            machine,
            Window {
                pid: 56,
                id: 0x7FFF_0299,
            },
            || false,
            |_, _| panic!("must not subscribe without main queue"),
        );
        assert_eq!(crate::windows::thread_ipc_counters_for_test(), (0, 0));
        assert!(machine.is_open(0x7FFF_0299));

        // Even with a stalled prior setup thread (no `stop` callback), watch_on_desktop returns immediately.
        let (stalled_tx, stalled_rx) = mpsc::sync_channel::<()>(1);
        let (unstall_tx, unstall_rx) = mpsc::sync_channel::<()>(1);
        assert!(
            !machine.feed("stalled", 70, Duration::from_millis(20), move |ready| {
                let _ = stalled_tx.send(());
                let _ = unstall_rx.recv_timeout(Duration::from_secs(2));
                let _ = ready.up(true, || {});
            })
        );
        stalled_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let started = Instant::now();
        watch_on_desktop(machine, Window { pid: 70, id: 0 }, || false, |_, _| {});
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "watch must not block on stalled prior setup thread: {:?}",
            started.elapsed()
        );
        let _ = unstall_tx.send(());
    }

    #[test]
    fn ax_notifications_invalidate_window_description_cache() {
        let _cache_guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let seed = |id: u32| {
            crate::windows::record_window_description_for_test(crate::windows::WindowDescription {
                window_id: id,
                pid: 123,
                app_name: "Demo".into(),
                title: "Win".into(),
                bounds: crate::windows::WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 300.0,
                    height: 200.0,
                },
                layer: 0,
                is_on_screen: true,
                alpha: 1.0,
            });
        };

        // Non-window child destroy leaves the window entry intact.
        seed(0x7FFF_0301);
        invalidate_cache_for_ax_notification("AXUIElementDestroyed", 0x7FFF_0301, true);
        assert!(crate::windows::cached_window_description(0x7FFF_0301).is_some());

        for name in [
            "AXMoved",
            "AXResized",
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

        // AXSheetCreated clears the cache.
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
        let _cache_guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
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
            geometry_registered: true,
            focused_element_registered: true,
        };

        // Unattached (before CFRunLoopAddSource + ready.up) returns None for all helpers.
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            attached: false,
            ..full
        });
        assert_eq!(active_primed_observer_generation(42), None);
        assert_eq!(active_stacking_observer_generation(42), None);
        assert_eq!(current_stacking_observer(), None);
        assert_eq!(active_geometry_observer_generation(42), None);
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
        assert_eq!(active_stacking_observer_generation(42), None);
        assert_eq!(current_stacking_observer(), None);
        assert_eq!(active_geometry_observer_generation(42), None);
        assert_eq!(active_focused_element_observer_state(42), None);

        // Subscribed + mark_active_observer_attached activates all helpers.
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            attached: false,
            ..full
        });
        mark_active_observer_attached(1, generation);
        assert_eq!(active_primed_observer_generation(42), Some(generation));
        assert_eq!(active_primed_observer_generation(43), None);
        assert_eq!(active_stacking_observer_generation(42), Some(generation));
        assert_eq!(active_stacking_observer_generation(43), None);
        assert_eq!(current_stacking_observer(), Some((42, generation)));
        assert_eq!(active_geometry_observer_generation(42), Some(generation));
        assert_eq!(current_geometry_observer(), Some((42, generation)));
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
            assert_eq!(active_geometry_observer_generation(42), Some(generation));
        }

        // Clearing geometry or focused_element flags disables only their respective helper.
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

        // Clearing any single stacking notification disables stacking observer helpers.
        for missing in [
            ActiveObserver {
                main_window_registered: false,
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
                sheet_created_registered: false,
                ..full
            },
        ] {
            *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(missing);
            assert_eq!(active_stacking_observer_generation(42), None);
            assert_eq!(current_stacking_observer(), None);
        }

        // Non-stacking optional flags do not disable stacking observer helpers.
        for optional_missing in [
            ActiveObserver {
                deactivated_registered: false,
                ..full
            },
            ActiveObserver {
                menus_registered: false,
                ..full
            },
            ActiveObserver {
                geometry_registered: false,
                ..full
            },
            ActiveObserver {
                focused_element_registered: false,
                ..full
            },
        ] {
            *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(optional_missing);
            assert_eq!(active_stacking_observer_generation(42), Some(generation));
            assert_eq!(current_stacking_observer(), Some((42, generation)));
        }
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(full);

        // Advancing CURRENT_GENERATION invalidates all helpers immediately.
        CURRENT_GENERATION.fetch_add(1, Ordering::AcqRel);
        assert_eq!(active_primed_observer_generation(42), None);
        assert_eq!(active_stacking_observer_generation(42), None);
        assert_eq!(current_stacking_observer(), None);
        assert_eq!(active_geometry_observer_generation(42), None);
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
}
