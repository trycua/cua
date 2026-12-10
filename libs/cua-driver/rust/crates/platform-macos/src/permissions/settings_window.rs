// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Find the System Settings window the permission guide docks under.
//!
//! Reads only window-server metadata (`CGWindowListCopyWindowInfo`: owner
//! pid, layer, bounds), which needs no permission, so the guide can follow
//! System Settings before Accessibility or Screen Recording is on. System
//! Settings is matched by bundle identifier, never by its name, which macOS
//! translates.

use objc2::runtime::AnyObject;
use objc2::{class, msg_send};
use objc2_foundation::NSRect;

use super::dock::{self, Rect, Screen};
use crate::windows::WindowInfo;

const SETTINGS_BUNDLE_ID: &str = "com.apple.systempreferences";
/// Smaller windows (sheets, popovers, the drag image) are not the main
/// window.
const MIN_SIDE: f64 = 200.0;

/// The frontmost on-screen System Settings window, in AppKit coordinates,
/// or `None` when System Settings has no such window.
pub fn frame() -> Option<Rect> {
    let primary_height = screens().first()?.frame.height;
    settings_pids().into_iter().find_map(|pid| {
        frontmost_main(&crate::windows::pid_on_screen_windows_any_layer(pid)).map(|w| {
            dock::from_window_server(
                Rect::new(w.bounds.x, w.bounds.y, w.bounds.width, w.bounds.height),
                primary_height,
            )
        })
    })
}

/// The frontmost main window: layer 0, at least `MIN_SIDE` on each side.
/// A higher `z_index` is nearer the front.
fn frontmost_main(windows: &[WindowInfo]) -> Option<&WindowInfo> {
    windows
        .iter()
        .filter(|w| w.layer == 0 && w.bounds.width >= MIN_SIDE && w.bounds.height >= MIN_SIDE)
        .max_by_key(|w| w.z_index)
}

/// Every display, the primary (menu bar) one first, as AppKit lists them.
pub fn screens() -> Vec<Screen> {
    let mut out = Vec::new();
    unsafe {
        let screens: *mut AnyObject = msg_send![class!(NSScreen), screens];
        for screen in objects(screens) {
            let frame: NSRect = msg_send![screen, frame];
            let visible: NSRect = msg_send![screen, visibleFrame];
            out.push(Screen {
                frame: rect(frame),
                visible: rect(visible),
            });
        }
    }
    out
}

/// The elements of an `NSArray`, through its enumerator: AppKit may hand
/// back a Swift-bridged array whose `count` is typed `Int`, not
/// `NSUInteger`, which the runtime type check of `msg_send!` rejects.
unsafe fn objects(array: *mut AnyObject) -> Vec<*mut AnyObject> {
    let mut out = Vec::new();
    if array.is_null() {
        return out;
    }
    let enumerator: *mut AnyObject = msg_send![array, objectEnumerator];
    if enumerator.is_null() {
        return out;
    }
    loop {
        let item: *mut AnyObject = msg_send![enumerator, nextObject];
        if item.is_null() {
            return out;
        }
        out.push(item);
    }
}

fn rect(r: NSRect) -> Rect {
    Rect::new(r.origin.x, r.origin.y, r.size.width, r.size.height)
}

fn settings_pids() -> Vec<i32> {
    let mut pids = Vec::new();
    unsafe {
        let owned = std::ffi::CString::new(SETTINGS_BUNDLE_ID).unwrap_or_default();
        let bundle_id: *mut AnyObject =
            msg_send![class!(NSString), stringWithUTF8String: owned.as_ptr()];
        let apps: *mut AnyObject = msg_send![
            class!(NSRunningApplication),
            runningApplicationsWithBundleIdentifier: bundle_id
        ];
        for app in objects(apps) {
            let terminated: bool = msg_send![app, isTerminated];
            let pid: i32 = msg_send![app, processIdentifier];
            if pid > 0 && !terminated {
                pids.push(pid);
            }
        }
    }
    pids
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::WindowBounds;

    fn window(window_id: u32, layer: i32, side: f64, z_index: usize) -> WindowInfo {
        WindowInfo {
            window_id,
            pid: 1,
            app_name: "System Settings".into(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: side,
                height: side,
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
    fn the_frontmost_main_window_wins_over_sheets_and_back_windows() {
        let windows = [
            window(1, 0, 120.0, 3),
            window(2, 0, 700.0, 2),
            window(3, 0, 700.0, 0),
            window(4, 3, 700.0, 1),
        ];
        assert_eq!(frontmost_main(&windows).map(|w| w.window_id), Some(2));
        assert!(frontmost_main(&windows[..1]).is_none());
    }
}
