// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `debug_window_info`: a process's top-level windows as the daemon sees them,
//! which decides between posted messages and UI Automation patterns.
//!
//! Built for CUA-543: that choice depends on what the OS actually reports for
//! modern XAML / UWP / WinUI3 targets. SSH-side PowerShell probes from
//! Session 0 see nothing (cross-session HWNDs return empty class names); this
//! gives the same view from inside the daemon process.

use super::blocking;
use crate::input::{self, keyboard};
use cua_driver_core::os_backend::{
    ExtraAnswer, Refusal, ReportedWindow, ToolkitEvidence, WindowReport,
};
use windows::{
    core::BOOL,
    Win32::{
        Foundation::{HWND, LPARAM, TRUE},
        System::RemoteDesktop::ProcessIdToSessionId,
        UI::WindowsAndMessaging::{
            EnumWindows, GetClassNameW, GetWindow, GetWindowTextW, GetWindowThreadProcessId,
            IsWindowVisible, GW_OWNER,
        },
    },
};

pub(super) async fn read(pid: u32) -> Result<ExtraAnswer, Refusal> {
    let report = blocking(move || report(pid)).await;
    Ok(ExtraAnswer::WindowReport(Box::new(report?)))
}

fn report(pid: u32) -> WindowReport {
    let exe_path = crate::win32::apps::process_executable_path(pid);
    let exe_basename = exe_path.as_deref().and_then(|path| {
        let name = std::path::Path::new(path).file_name()?;
        Some(name.to_string_lossy().to_ascii_lowercase())
    });
    let focused_element = crate::uia::focused_element::read();
    // Use the router's own helpers so this report matches its routing.
    let owned = top_level_windows(pid);
    let windows: Vec<ReportedWindow> = owned.iter().map(|&hwnd| window(hwnd)).collect();
    let packaged_path = exe_path
        .as_deref()
        .is_some_and(keyboard::is_packaged_exe_path);
    let xaml_descendant_class = windows.iter().any(|window| window.xaml_descendant_match);
    // An unambiguous UWP basename decides alone; an ambiguous one
    // (`notepad.exe`) needs corroboration — see `AMBIGUOUS_XAML_HOST_EXES`.
    let exe_xaml_match = exe_path
        .as_deref()
        .is_some_and(|path| keyboard::exe_path_routes_as_xaml(path, || xaml_descendant_class));
    let daemon_pid = std::process::id();
    WindowReport {
        pid,
        session_id: session_of(pid),
        daemon_pid,
        daemon_session_id: session_of(daemon_pid),
        exe_path,
        exe_basename,
        exe_xaml_match,
        exe_xaml_evidence: ToolkitEvidence {
            packaged_path,
            xaml_descendant_class,
        },
        windows,
        focused_element,
        // The exe verdict also covers a process with no visible window.
        xaml_routing_recommended: exe_xaml_match
            || owned.iter().any(|&hwnd| input::is_xaml_host_hwnd(hwnd)),
    }
}

fn session_of(pid: u32) -> u32 {
    let mut session = 0;
    let _ = unsafe { ProcessIdToSessionId(pid, &mut session) };
    session
}

fn window(hwnd: u64) -> ReportedWindow {
    let mut class = [0u16; 256];
    let mut title = [0u16; 512];
    let native = HWND(hwnd as *mut _);
    let text = |buffer: &[u16], length: i32| {
        (length > 0).then(|| String::from_utf16_lossy(&buffer[..length as usize]))
    };
    let length = unsafe { GetClassNameW(native, &mut class) };
    let class_name = text(&class, length);
    let length = unsafe { GetWindowTextW(native, &mut title) };
    ReportedWindow {
        hwnd: hwnd as i64,
        title: text(&title, length),
        xaml_class_match: class_name
            .as_deref()
            .is_some_and(keyboard::is_xaml_host_class),
        xaml_descendant_match: input::has_xaml_descendant_window(hwnd),
        class_name,
    }
}

/// The visible windows of `pid` that no other window owns.
fn top_level_windows(pid: u32) -> Vec<u64> {
    struct Search {
        pid: u32,
        found: Vec<u64>,
    }
    extern "system" fn visit(hwnd: HWND, search: LPARAM) -> BOOL {
        unsafe {
            let search = &mut *(search.0 as *mut Search);
            let mut owner = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut owner));
            let top_level = || GetWindow(hwnd, GW_OWNER).unwrap_or_default().is_invalid();
            if owner == search.pid && IsWindowVisible(hwnd).as_bool() && top_level() {
                search.found.push(hwnd.0 as u64);
            }
        }
        TRUE
    }
    let mut search = Search {
        pid,
        found: Vec::new(),
    };
    let _ = unsafe { EnumWindows(Some(visit), LPARAM(&mut search as *mut Search as isize)) };
    search.found
}
