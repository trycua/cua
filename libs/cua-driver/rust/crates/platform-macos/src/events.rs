// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One AX subscription for the authorized native target. NSWorkspace handles
//! process changes, including activation of an unrelated application. No
//! window contents leave the observer.

use crate::ax::bindings::{self, AXUIElementRef};
use core_foundation::{
    base::{CFRelease, CFTypeRef, TCFType},
    runloop::{kCFRunLoopDefaultMode, CFRunLoop, CFRunLoopSource, CFRunLoopSourceRef},
    string::{CFString, CFStringRef},
};
use cua_driver_core::desktop_state::{desktop, Event, Window};
use std::{
    ffi::c_void,
    sync::{mpsc, Mutex},
    time::Duration,
};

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
    desktop().publish(match name.as_str() {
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
        // reflowing while typing in Electron) to their enclosing window id.
        // Only top-level window moves/resizes invalidate window geometry.
        "AXMoved" | "AXResized" if is_window() => Event::Configure(window),
        "AXWindowCreated"
            if unsafe { bindings::copy_bool_attr(element, "AXModal") } == Some(true) =>
        {
            Event::Modal(window)
        }
        "AXWindowCreated" => Event::Open(window),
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
        _ => return,
    });
}

pub(crate) fn watch(target: Window) {
    static ACTIVE: Mutex<Option<(u32, CFRunLoop)>> = Mutex::new(None);
    crate::focus_steal::FocusStealPreventer::shared();
    let pid = target.pid;
    if pid == 0 || pid > i32::MAX as u32 || !unsafe { bindings::AXIsProcessTrusted() } {
        return;
    }
    let mut current = ACTIVE.lock().unwrap_or_else(|p| p.into_inner());
    if current.as_ref().is_some_and(|(active, _)| *active == pid) {
        return;
    }
    if let Some((_, previous)) = current.take() {
        previous.stop();
    }
    let (ready, started) = mpsc::sync_channel(0);
    let _ = std::thread::Builder::new()
        .name("cua-ax-events".into())
        .spawn(move || {
            // All AX references and the run-loop source stay on their owner
            // thread. Removing the source precedes releasing the observer.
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
                    let source =
                        CFRunLoopSource::wrap_under_get_rule(AXObserverGetRunLoopSource(observer));
                    let run_loop = CFRunLoop::get_current();
                    run_loop.add_source(&source, kCFRunLoopDefaultMode);
                    if ready.send((run_loop.clone(), subscribed)).is_ok() {
                        CFRunLoop::run_current();
                    }
                    run_loop.remove_source(&source, kCFRunLoopDefaultMode);
                    CFRelease(app.cast());
                }
                CFRelease(observer);
            }
        });
    let source = started.recv_timeout(Duration::from_millis(250)).ok();
    let subscribed = source.as_ref().is_some_and(|(_, ready)| *ready);
    *current = source.map(|(rl, _)| (pid, rl));
    if subscribed != desktop().snapshot().connected {
        desktop().publish(if subscribed {
            Event::Connected
        } else {
            Event::Disconnected
        });
    }
}
