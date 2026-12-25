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
    main_thread::{main_queue_available, run_on_main_queue},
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
use cua_driver_core::desktop_state::{desktop, Bounds, Event, Ready, Window};
use std::{
    ffi::c_void,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Mutex, OnceLock,
    },
    time::Duration,
};

const WATCH_WAIT_TIMEOUT: Duration = Duration::from_millis(1000);
const AX_SUBSCRIBE_TIMEOUT_SECONDS: f32 = 0.25;
const AX_TEARDOWN_TIMEOUT_SECONDS: f32 = 0.25;
const MAIN_QUEUE_ATTACH_TIMEOUT: Duration = Duration::from_millis(500);
const MAIN_QUEUE_DETACH_TIMEOUT: Duration = Duration::from_millis(500);
const DISPATCH_QUEUE_CAPACITY: usize = 1024;

const NOTIFICATIONS: &[&str] = &[
    "AXFocusedWindowChanged",
    "AXApplicationActivated",
    "AXApplicationDeactivated",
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
}

static ACTIVE_OBSERVER: Mutex<Option<ActiveObserver>> = Mutex::new(None);
static CURRENT_GENERATION: AtomicU64 = AtomicU64::new(0);

fn is_current_generation(generation: u64) -> bool {
    CURRENT_GENERATION.load(Ordering::Acquire) == generation
}

fn lookup_active_observer(observer_addr: usize) -> Option<ActiveObserver> {
    let guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    guard.filter(|active| active.observer_addr == observer_addr)
}

fn clear_active_observer(observer_addr: usize) {
    let mut guard = ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some_and(|active| active.observer_addr == observer_addr) {
        *guard = None;
    }
}

struct OwnedObserver(CFTypeRef);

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

fn dispatch_sender() -> Option<&'static mpsc::SyncSender<RawAxEvent>> {
    static DISPATCH_TX: OnceLock<Option<mpsc::SyncSender<RawAxEvent>>> = OnceLock::new();
    DISPATCH_TX
        .get_or_init(|| {
            let (tx, rx) = mpsc::sync_channel::<RawAxEvent>(DISPATCH_QUEUE_CAPACITY);
            match std::thread::Builder::new()
                .name("cua-ax-dispatch".into())
                .spawn(move || {
                    for raw in rx {
                        handle_raw_event(raw);
                    }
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
    if observer.is_null() || name.is_null() {
        return;
    }
    let Some(active) = lookup_active_observer(observer as usize) else {
        return;
    };
    let element = unsafe { Ax::retain(element) };
    let name = unsafe { CFString::wrap_under_get_rule(name) }.to_string();
    let event = RawAxEvent {
        generation: active.generation,
        pid: active.pid,
        element,
        name,
    };
    if let Some(tx) = dispatch_sender() {
        let _ = tx.try_send(event);
    }
}

fn handle_raw_event(raw: RawAxEvent) {
    if !is_current_generation(raw.generation) {
        return;
    }
    let pid = raw.pid;
    let element = raw.element;
    let _timeout = element
        .as_deref()
        .map(|el| unsafe { ScopedMessagingTimeout::new(*el, AX_READ_TIMEOUT_SECONDS) });
    let id = element
        .as_deref()
        .and_then(|el| unsafe { bindings::ax_get_window_id(*el) })
        .unwrap_or_default()
        .into();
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
            Event::Focus(Window { pid, id })
        }
        "AXFocusedWindowChanged" | "AXApplicationActivated" | "AXApplicationDeactivated" => {
            Event::Configure(Window { pid, id: 0 })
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
                Event::Modal(window)
            } else {
                let window_id = id as u32;
                let Some(info) = (window_id != 0)
                    .then(|| crate::windows::describe_window(window_id))
                    .flatten()
                else {
                    return;
                };
                let Some(rect) = rounded_bounds(&info) else {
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
                if is_current_generation(raw.generation) {
                    desktop().notice(Event::Open(window), Some(rect));
                }
                return;
            }
        }
        // Destroyed child elements also carry the parent window's id; ignore
        // them while the window itself still exists in WindowServer.
        "AXUIElementDestroyed" => {
            if element
                .as_deref()
                .and_then(|el| unsafe { bindings::copy_string_attr(*el, "AXRole") })
                .as_deref()
                .is_some_and(|role| role != "AXWindow")
                || (id != 0 && crate::windows::describe_window(id as u32).is_some())
            {
                return;
            }
            Event::Close(window)
        }
        "AXMenuOpened" => Event::Menu(window, true),
        "AXMenuClosed" => Event::Menu(window, false),
        // Attached sheets (such as NSAlert) can raise their parent window
        // without emitting AXWindowCreated. Publish a stacking/inventory wake
        // so watchers re-read native state promptly without emitting an
        // unpaired Modal/Open (AXUIElementDestroyed drops non-AXWindow roles)
        // or revoking an active focus loan.
        "AXSheetCreated" => Event::WindowList,
        _ => return,
    };
    if is_current_generation(raw.generation) {
        desktop().notice(event, None);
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
    desktop().feed("cua-ax-events", pid, WATCH_WAIT_TIMEOUT, move |ready| {
        if !main_queue_available() {
            return;
        }
        desktop().seed(
            crate::windows::visible_windows()
                .into_iter()
                .filter(|w| w.pid == pid as i32)
                .map(|w| (w.window_id.into(), Some(rounded(&w.bounds)))),
        );
        subscribe(pid, ready);
    });
    if target.id != 0 {
        desktop().adopt(target.id, window_bounds(target.id));
    }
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
        remove_notifications(&observer, &app, &registered);
        let _ = run_on_main_queue(MAIN_QUEUE_DETACH_TIMEOUT, main_queue_available(), || {});
        drop(app);
        drop(observer);
        return;
    };

    // Warm the single dispatch worker off the main thread before attaching.
    let _ = dispatch_sender();

    let observer_addr = observer.as_ptr() as usize;
    let generation = CURRENT_GENERATION
        .fetch_add(1, Ordering::AcqRel)
        .wrapping_add(1);
    *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
        observer_addr,
        generation,
        pid,
    });

    // FIFO ordering on `_dispatch_main_q` guarantees every
    // `___AXObserverAddNotificationAndCheckRemote_block_invoke` enqueued above
    // completes before `CFRunLoopAddSource` attaches the source.
    let attach_source = source.clone();
    let attached = run_on_main_queue(
        MAIN_QUEUE_ATTACH_TIMEOUT,
        main_queue_available(),
        move || unsafe {
            CFRunLoopAddSource(
                CFRunLoopGetMain(),
                attach_source.as_ptr(),
                kCFRunLoopCommonModes,
            );
        },
    )
    .is_ok();

    if attached {
        let (stop_tx, stop_rx) = mpsc::sync_channel::<()>(1);
        if ready.up(subscribed, move || {
            let _ = stop_tx.try_send(());
        }) {
            let _ = stop_rx.recv();
        }
    } else {
        drop(ready);
    }

    // Strict teardown (always runs on stop, when `ready.up` returns `false`,
    // or when attaching the source failed/timed out):
    // 1. Invalidate the generation and detach the source on `_dispatch_main_q`
    //    (with a direct fallback if the main queue is stalled or exited).
    CURRENT_GENERATION.fetch_add(1, Ordering::AcqRel);
    let remove_source = source.clone();
    let detached = run_on_main_queue(
        MAIN_QUEUE_DETACH_TIMEOUT,
        main_queue_available(),
        move || {
            clear_active_observer(observer_addr);
            unsafe {
                CFRunLoopRemoveSource(
                    CFRunLoopGetMain(),
                    remove_source.as_ptr(),
                    kCFRunLoopCommonModes,
                );
            }
        },
    )
    .is_ok();
    if !detached {
        clear_active_observer(observer_addr);
        unsafe {
            CFRunLoopRemoveSource(CFRunLoopGetMain(), source.as_ptr(), kCFRunLoopCommonModes);
        }
    }

    // 2. Explicitly unregister every notification added above.
    remove_notifications(&observer, &app, &registered);

    // 3. Drain `_dispatch_main_q` so every
    //    `___AXObserverRemoveNotificationAndCheckRemote_block_invoke` finishes
    //    mutating `remoteNotificationDict` before invalidation and release.
    let _ = run_on_main_queue(MAIN_QUEUE_DETACH_TIMEOUT, main_queue_available(), || {});

    // 4. Invalidate and release in strict order: source, app, observer.
    source.invalidate();
    drop(source);
    drop(app);
    drop(observer);
}

/// Test hook for integration tests running without an Accessibility TCC grant
/// so they can still exercise the real `AXObserver` lifecycle on
/// `CFRunLoopGetMain()`.
#[doc(hidden)]
pub fn subscribe_for_test(pid: u32, ready: Ready) {
    subscribe(pid, ready);
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::desktop_state::DesktopState;
    use std::time::Instant;

    static TEST_LOCK: Mutex<()> = Mutex::new(());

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
        *ACTIVE_OBSERVER.lock().unwrap_or_else(|e| e.into_inner()) = Some(ActiveObserver {
            observer_addr: 0x1234,
            generation,
            pid: 42,
        });

        assert_eq!(
            lookup_active_observer(0x1234),
            Some(ActiveObserver {
                observer_addr: 0x1234,
                generation,
                pid: 42,
            })
        );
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
}
