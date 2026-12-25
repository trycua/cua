// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One AX subscription for the authorized native target. NSWorkspace handles
//! process changes, including activation of an unrelated application. No
//! window contents leave the observer.

use crate::ax::bindings::{self, AXUIElementRef};
use crate::window_kind::AX_READ_TIMEOUT_SECONDS;
use core_foundation::{
    base::{CFRelease, CFTypeRef, TCFType},
    runloop::{kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopSource, CFRunLoopSourceRef},
    string::{CFString, CFStringRef},
};
use cua_driver_core::desktop_state::{desktop, Bounds, Event, Ready, Window};
use std::{ffi::c_void, time::Duration};

/// Restores an `AXUIElementRef` to the process/system default messaging timeout
/// (`0.0`) on drop so a short probe budget never leaks past this callback.
struct ScopedMessagingTimeout {
    element: AXUIElementRef,
}

impl ScopedMessagingTimeout {
    /// # Safety
    ///
    /// `element` must remain a valid `AXUIElementRef` until the guard drops.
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
    fn AXObserverGetRunLoopSource(observer: CFTypeRef) -> CFRunLoopSourceRef;
}

unsafe extern "C" fn changed(
    _: CFTypeRef,
    element: AXUIElementRef,
    name: CFStringRef,
    data: *mut c_void,
) {
    // The refcon is the pid value, never a pointer to a request.
    let pid = data as usize as u32;
    let name = unsafe { CFString::wrap_under_get_rule(name) }.to_string();
    let id = unsafe { bindings::ax_get_window_id(element) }
        .unwrap_or_default()
        .into();
    let window = Window { pid, id };
    let is_window =
        || unsafe { bindings::copy_string_attr(element, "AXRole") }.as_deref() == Some("AXWindow");
    let event = match name.as_str() {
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
            return desktop().notice(Event::Configure(window), window_bounds(id));
        }
        // Ignore offscreen/zero-size helper windows, lazy AXWindowCreated
        // notifications emitted for windows that were already open, and
        // non-focus-taking auxiliary popups (such as Chrome's omnibox
        // suggestion dropdown) while another window of the same app stays
        // focused. Read AXModal once under a short messaging timeout so modal
        // windows still publish Event::Modal and unreadable AXModal fails
        // closed into Event::Open.
        "AXWindowCreated" => {
            let _timeout = unsafe { ScopedMessagingTimeout::new(element, AX_READ_TIMEOUT_SECONDS) };
            let ax_modal = unsafe { bindings::copy_bool_attr(element, "AXModal") };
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
                if unsafe { crate::window_kind::opens_passively(element, pid as i32, &info) } {
                    return desktop().ignore_popup(id);
                }
                return desktop().notice(Event::Open(window), Some(rect));
            }
        }
        // Destroyed child elements also carry the parent window's id; ignore
        // them while the window itself still exists in WindowServer.
        "AXUIElementDestroyed" => {
            if unsafe { bindings::copy_string_attr(element, "AXRole") }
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
    desktop().notice(event, None);
}

pub(crate) fn watch(target: Window) {
    crate::focus_steal::observe();
    let pid = target.pid;
    if pid == 0 || pid > i32::MAX as u32 || !unsafe { bindings::AXIsProcessTrusted() } {
        return;
    }
    desktop().feed(
        "cua-ax-events",
        pid,
        Duration::from_millis(250),
        move |ready| {
            desktop().seed(
                crate::windows::visible_windows()
                    .into_iter()
                    .filter(|w| w.pid == pid as i32)
                    .map(|w| (w.window_id.into(), Some(rounded(&w.bounds)))),
            );
            subscribe(pid, ready);
        },
    );
    if target.id != 0 {
        desktop().adopt(target.id, window_bounds(target.id));
    }
}

/// All AX references and the run-loop source stay on this thread. Removing the
/// source precedes releasing the observer.
fn subscribe(pid: u32, ready: Ready) {
    unsafe {
        let mut observer = std::ptr::null();
        if AXObserverCreate(pid as i32, changed, &mut observer) != 0 {
            return;
        }
        let app = bindings::AXUIElementCreateApplication(pid as i32);
        if !app.is_null() {
            let mut subscribed = true;
            for name in [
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
            ] {
                let status = AXObserverAddNotification(
                    observer,
                    app,
                    CFString::new(name).as_concrete_TypeRef(),
                    pid as usize as *mut c_void,
                );
                if matches!(
                    name,
                    "AXWindowCreated" | "AXUIElementDestroyed" | "AXFocusedWindowChanged"
                ) {
                    subscribed &= status == 0;
                }
            }
            let source = CFRunLoopSource::wrap_under_get_rule(AXObserverGetRunLoopSource(observer));
            let run_loop = CFRunLoop::get_current();
            run_loop.add_source(&source, kCFRunLoopDefaultMode);
            let stop = run_loop.clone();
            if ready.up(subscribed, move || stop.stop()) {
                CFRunLoop::run_current();
            }
            run_loop.remove_source(&source, kCFRunLoopDefaultMode);
            CFRelease(app.cast());
        }
        CFRelease(observer);
    }
}
