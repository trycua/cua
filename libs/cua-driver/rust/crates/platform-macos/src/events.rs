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
    collections::{HashMap, HashSet},
    ffi::c_void,
    sync::{mpsc, Mutex, OnceLock},
    time::Duration,
};

type RoundedBounds = (i32, i32, i32, i32);

#[derive(Default)]
struct FilterState {
    bounds: HashMap<u32, RoundedBounds>,
    known_windows: HashSet<u32>,
}

impl FilterState {
    fn reset(&mut self, initial: impl IntoIterator<Item = (u32, Option<RoundedBounds>)>) {
        self.bounds.clear();
        self.known_windows.clear();
        for (id, rect) in initial {
            if id != 0 {
                self.known_windows.insert(id);
                if let Some(rect) = rect {
                    self.bounds.insert(id, rect);
                }
            }
        }
    }

    /// Return `true` only when a window's WindowServer bounds actually changed
    /// since the last observation (filtering spurious AXMoved/AXResized fired by
    /// Chromium/Electron during DOM text reflow or focus changes).
    fn record_geometry(&mut self, id: u32, current: Option<RoundedBounds>) -> bool {
        let Some(rect) = current else {
            return true;
        };
        match self.bounds.insert(id, rect) {
            Some(prev) => prev != rect,
            None => true,
        }
    }

    /// Return `true` only when a newly reported visible window was not already
    /// open for this process (filtering lazy AXWindowCreated emitted for an
    /// existing main window or offscreen/zero-size helper windows).
    fn record_open(&mut self, id: u32, rect: Option<RoundedBounds>) -> bool {
        if id == 0 {
            return false;
        }
        let Some(rect) = rect else {
            return false;
        };
        if rect.2 < 2 || rect.3 < 2 {
            return false;
        }
        if !self.known_windows.insert(id) {
            return false;
        }
        self.bounds.insert(id, rect);
        true
    }

    fn record_close(&mut self, id: u32) {
        self.known_windows.remove(&id);
        self.bounds.remove(&id);
    }
}

fn filter_state() -> &'static Mutex<FilterState> {
    static STATE: OnceLock<Mutex<FilterState>> = OnceLock::new();
    STATE.get_or_init(|| Mutex::new(FilterState::default()))
}

fn rounded_window_bounds(id: u32) -> Option<RoundedBounds> {
    let info = crate::windows::describe_window(id)?;
    if !info.is_on_screen {
        return None;
    }
    Some((
        info.bounds.x.round() as i32,
        info.bounds.y.round() as i32,
        info.bounds.width.round() as i32,
        info.bounds.height.round() as i32,
    ))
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
        // reflowing while typing in Electron) to their enclosing window id,
        // and Chromium can emit spurious AXMoved/AXResized notifications on
        // the window itself without changing its WindowServer bounds.
        "AXMoved" | "AXResized" if id != 0 && is_window() => {
            let rect = rounded_window_bounds(id as u32);
            let moved = filter_state()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_geometry(id as u32, rect);
            if !moved {
                return;
            }
            Event::Configure(window)
        }
        "AXWindowCreated"
            if unsafe { bindings::copy_bool_attr(element, "AXModal") } == Some(true) =>
        {
            Event::Modal(window)
        }
        // Ignore offscreen/zero-size helper windows and lazy AXWindowCreated
        // notifications emitted for windows that were already open.
        "AXWindowCreated" => {
            let rect = (id != 0)
                .then(|| rounded_window_bounds(id as u32))
                .flatten();
            let opened = filter_state()
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .record_open(id as u32, rect);
            if !opened {
                return;
            }
            Event::Open(window)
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
            if id != 0 {
                filter_state()
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .record_close(id as u32);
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
        if target.id != 0 {
            let rect = rounded_window_bounds(target.id as u32);
            let mut filter = filter_state().lock().unwrap_or_else(|p| p.into_inner());
            filter.known_windows.insert(target.id as u32);
            if let Some(rect) = rect {
                filter.bounds.entry(target.id as u32).or_insert(rect);
            }
        }
        return;
    }
    if let Some((_, previous)) = current.take() {
        previous.stop();
    }
    {
        let mut initial: Vec<(u32, Option<RoundedBounds>)> = crate::windows::visible_windows()
            .into_iter()
            .filter(|w| w.pid == pid as i32)
            .map(|w| {
                (
                    w.window_id,
                    Some((
                        w.bounds.x.round() as i32,
                        w.bounds.y.round() as i32,
                        w.bounds.width.round() as i32,
                        w.bounds.height.round() as i32,
                    )),
                )
            })
            .collect();
        if target.id != 0 && !initial.iter().any(|(id, _)| *id == target.id as u32) {
            initial.push((target.id as u32, rounded_window_bounds(target.id as u32)));
        }
        filter_state()
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reset(initial);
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

#[cfg(test)]
mod tests {
    use super::FilterState;

    #[test]
    fn filter_state_suppresses_non_geometric_moves_and_duplicate_opens() {
        let mut filter = FilterState::default();
        filter.reset([(100, Some((84, 31, 940, 680)))]);

        // Unchanged WindowServer bounds do not publish a Configure invalidation.
        assert!(!filter.record_geometry(100, Some((84, 31, 940, 680))));
        // Actual move or resize publishes Configure and updates cached bounds.
        assert!(filter.record_geometry(100, Some((120, 31, 940, 680))));
        assert!(!filter.record_geometry(100, Some((120, 31, 940, 680))));

        // Lazy AXWindowCreated for an already-known window or offscreen/tiny
        // helper window does not publish Open.
        assert!(!filter.record_open(100, Some((120, 31, 940, 680))));
        assert!(!filter.record_open(0, Some((0, 0, 400, 300))));
        assert!(!filter.record_open(201, None));
        assert!(!filter.record_open(202, Some((0, 0, 1, 1))));

        // A genuinely new visible window publishes Open once, then suppresses duplicates.
        assert!(filter.record_open(203, Some((200, 200, 400, 300))));
        assert!(!filter.record_open(203, Some((200, 200, 400, 300))));

        // Closing removes it so a later window reusing that id publishes Open again.
        filter.record_close(203);
        assert!(filter.record_open(203, Some((200, 200, 400, 300))));
    }
}
