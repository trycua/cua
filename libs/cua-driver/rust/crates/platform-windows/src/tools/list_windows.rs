// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{protocol::ToolResult, window_target::z_index_from_front_to_back};
use serde_json::json;

#[cfg(test)]
use super::impl_::exact_window_ownership_result;

use cua_driver_core::os_backend::{WindowFilter, WindowList};

pub(super) fn windows(filter: WindowFilter) -> Result<WindowList, ToolResult> {
    let filter_pid = filter.pid;
    let on_screen_only = filter.on_screen_only;
    let mut windows = crate::win32::list_windows(filter_pid);
    let pid_to_name: std::collections::HashMap<_, _> = crate::win32::list_processes()
        .into_iter()
        .map(|p| (p.pid, p.name))
        .collect();
    if on_screen_only {
        windows.retain(|w| w.is_on_screen);
    }
    drop_own_windows(&mut windows, std::process::id());
    if let Some(filter) = filter.app {
        windows.retain(|w| {
            let app_name = pid_to_name.get(&w.pid).map(String::as_str).unwrap_or("");
            cua_driver_core::tool_args::app_filter_matches(&filter, &[app_name], None)
        });
    }

    // Swift surfaces a warning when a pid filter matches nothing.
    let missing_pid_warning = if let Some(fp) = filter_pid {
        if windows.is_empty() {
            use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
            use windows::Win32::UI::WindowsAndMessaging::GetWindowThreadProcessId;
            let fg_pid = unsafe {
                let fg = GetForegroundWindow();
                let mut p = 0u32;
                let _ = GetWindowThreadProcessId(fg, Some(&mut p));
                p
            };
            let fg_name = pid_to_name.get(&fg_pid).map(|s| s.as_str()).unwrap_or("?");
            Some(format!(
                "⚠️ No windows found for pid {fp}. The pid may be wrong or the app may not \
                     have created a window yet. The current frontmost app appears to be \
                     \"{fg_name}\" (pid {fg_pid})."
            ))
        } else {
            None
        }
    } else {
        None
    };

    // z_index: list_windows returns EnumWindows' top-to-bottom z-order
    // first, then the immersive shell windows EnumWindows skips, which
    // have no canonical Win32 ordering and land at the bottom. Swift
    // convention: higher z_index = closer to front, so invert the index.
    let n = windows.len();
    let records: Vec<serde_json::Value> = windows
        .iter()
        .enumerate()
        .map(|(i, w)| {
            let app_name = pid_to_name.get(&w.pid).cloned().unwrap_or_default();
            let z_index = z_index_from_front_to_back(n, i) as i64;
            json!({
                "window_id":  w.hwnd,
                "pid":        w.pid,
                "app_name":   app_name,
                "title":      w.title,
                "bounds":     { "x": w.x, "y": w.y, "width": w.width, "height": w.height },
                "layer":      0,
                "z_index":    z_index,
                "is_on_screen": w.is_on_screen,
                "minimized":    w.minimized,
            })
        })
        .collect();

    Ok(WindowList {
        records,
        notes: missing_pid_warning.into_iter().collect(),
        ..Default::default()
    })
}

fn drop_own_windows(windows: &mut Vec<crate::win32::WindowInfo>, own_pid: u32) {
    windows.retain(|w| w.pid != own_pid);
}

#[cfg(test)]
mod list_windows_z_index_tests {
    use super::{drop_own_windows, exact_window_ownership_result, z_index_from_front_to_back};
    use crate::win32::WindowInfo;

    #[test]
    fn explicit_pid_hwnd_guard_refuses_wrong_or_stale_owners() {
        assert!(exact_window_ownership_result(42, 7, Some(42)).is_ok());

        let wrong = exact_window_ownership_result(42, 7, Some(99)).unwrap_err();
        assert_eq!(wrong.is_error, Some(true));
        assert_eq!(
            wrong.structured_content.as_ref().unwrap()["code"],
            "window_target_mismatch"
        );
        assert_eq!(wrong.structured_content.as_ref().unwrap()["owner_pid"], 99);

        let stale = exact_window_ownership_result(42, 7, None).unwrap_err();
        assert_eq!(
            stale.structured_content.as_ref().unwrap()["code"],
            "window_target_not_found"
        );
    }

    fn window(hwnd: u64, pid: u32) -> WindowInfo {
        WindowInfo {
            hwnd,
            pid,
            title: format!("window {hwnd}"),
            x: 0,
            y: 0,
            width: 1280,
            height: 800,
            is_on_screen: true,
            minimized: false,
        }
    }

    #[test]
    fn the_drivers_own_windows_are_dropped_and_the_rest_keep_contiguous_z() {
        let mut windows = vec![window(1, 7), window(2, 42), window(3, 7), window(4, 9)];
        drop_own_windows(&mut windows, 7);
        assert_eq!(windows.iter().map(|w| w.hwnd).collect::<Vec<_>>(), [2, 4]);
        let z: Vec<_> = (0..windows.len())
            .map(|i| z_index_from_front_to_back(windows.len(), i))
            .collect();
        assert_eq!(z, [1, 0]);
    }
}
