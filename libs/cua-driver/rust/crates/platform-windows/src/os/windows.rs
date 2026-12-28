// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::win32::{self, WindowInfo};
use cua_driver_core::{
    accessibility::Frame,
    os_backend::{Pid, WindowDetail, WindowId, WindowInventory, WindowRecord, WindowScope},
    window_target::z_index_from_front_to_back,
};
use std::collections::HashMap;
use windows::Win32::UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId};

/// The record of a window of `app`. Its place in the stacking order is not
/// something one window can tell.
pub(crate) fn record(window: WindowInfo, app: String) -> WindowRecord {
    WindowRecord {
        id: WindowId(window.hwnd),
        pid: Some(Pid(window.pid)),
        app,
        title: window.title,
        frame: Frame::Pixels(
            window.x,
            window.y,
            window.width.max(0) as u32,
            window.height.max(0) as u32,
        ),
        on_screen: window.is_on_screen,
        z_index: None,
        native: WindowDetail::Windows {
            minimized: window.minimized,
        },
    }
}

fn process_names() -> HashMap<u32, String> {
    let processes = win32::list_processes().into_iter();
    processes.map(|p| (p.pid, p.name)).collect()
}

/// `EnumWindows` reports front to back. The shell's immersive windows, which it
/// skips and which have no order, follow at the bottom.
pub(crate) fn list(scope: WindowScope<'_>) -> WindowInventory {
    let windows = win32::list_windows(scope.pid);
    let names = process_names();
    let total = windows.len();
    let ranked = windows.into_iter().enumerate().map(|(slot, window)| {
        let app = names.get(&window.pid).cloned().unwrap_or_default();
        WindowRecord {
            z_index: Some(z_index_from_front_to_back(total, slot)),
            ..record(window, app)
        }
    });
    WindowInventory {
        windows: ranked.collect(),
        ..Default::default()
    }
}

pub(crate) fn front_app() -> (Pid, String) {
    let mut pid = 0;
    unsafe { GetWindowThreadProcessId(GetForegroundWindow(), Some(&mut pid)) };
    let name = process_names().remove(&pid);
    (Pid(pid), name.unwrap_or_else(|| "?".to_owned()))
}
