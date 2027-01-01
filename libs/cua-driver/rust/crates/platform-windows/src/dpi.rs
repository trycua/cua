// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! DPI context for threads owned by an embedded Cua Driver runtime.
//!
//! The standalone driver executable declares Per-Monitor V2 awareness in its
//! manifest. An in-process SDK cannot rely on the importing application to do
//! the same, so Cua-owned threads opt into the physical-pixel context used by
//! Windows capture and input code. A thread's context applies only to that
//! thread: the host process and its own threads keep theirs.

use windows::core::BOOL;
use windows::Win32::Foundation::{LPARAM, RECT};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{
    AreDpiAwarenessContextsEqual, GetDpiForMonitor, GetThreadDpiAwarenessContext,
    SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

/// Configure the current Cua-owned thread to use the physical-pixel coordinate
/// contract expected by the Windows backend.
///
/// Windows rejects the context only when the OS does not support Per-Monitor
/// V2, and a compatibility override can leave a different context in place.
/// Callers that provide the physical-pixel desktop contract must not continue
/// in either case, because Windows would virtualize capture and input
/// coordinates.
pub fn use_per_monitor_v2_for_current_thread() -> Result<(), String> {
    let previous =
        unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    if previous.0.is_null() {
        return Err(format!(
            "SetThreadDpiAwarenessContext(PER_MONITOR_AWARE_V2) failed: {}",
            std::io::Error::last_os_error()
        ));
    }
    if !current_thread_uses_per_monitor_v2() {
        return Err("the thread did not enter the PER_MONITOR_AWARE_V2 DPI context".into());
    }
    Ok(())
}

/// Wrap the body of an explicitly spawned Windows thread so it runs under
/// Per-Monitor V2. New threads start in the process default context, which in
/// an embedded host is usually DPI-unaware. The body does not run when the
/// context is rejected.
pub fn owned_thread<F, T>(work: F) -> impl FnOnce() -> Result<T, String> + Send + 'static
where
    F: FnOnce() -> T + Send + 'static,
    T: Send + 'static,
{
    move || {
        use_per_monitor_v2_for_current_thread()?;
        Ok(work())
    }
}

/// Report whether the current thread is running with the Cua Windows DPI
/// contract.
pub fn current_thread_uses_per_monitor_v2() -> bool {
    unsafe {
        AreDpiAwarenessContextsEqual(
            GetThreadDpiAwarenessContext(),
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        )
        .as_bool()
    }
}

/// One display monitor in physical pixels.
pub(crate) struct Monitor {
    pub(crate) name: String,
    pub(crate) primary: bool,
    /// Left, top, right, bottom.
    pub(crate) bounds: (i32, i32, i32, i32),
    /// Physical pixels per logical pixel.
    pub(crate) scale: f64,
}

/// Every monitor of the desktop.
pub(crate) fn monitors() -> Vec<Monitor> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _hdc: HDC,
        rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let monitors = &mut *(data.0 as *mut Vec<Monitor>);
        if let Some(rect) = rect.as_ref() {
            // Use the device name, never the enumeration index. Two monitors
            // can have the same resolution and can exchange places.
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
            let described = GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool();
            let len = info
                .szDevice
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(info.szDevice.len());
            let (name, primary) = if described && len > 0 {
                (
                    String::from_utf16_lossy(&info.szDevice[..len]),
                    info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
                )
            } else {
                (
                    format!("display-{}", monitor.0 as usize),
                    rect.left == 0 && rect.top == 0,
                )
            };
            let (mut dpi, mut dpi_y) = (0, 0);
            let known = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y);
            monitors.push(Monitor {
                name,
                primary,
                bounds: (rect.left, rect.top, rect.right, rect.bottom),
                scale: if known.is_ok() && dpi > 0 {
                    f64::from(dpi) / 96.0
                } else {
                    1.0
                },
            });
        }
        BOOL(1)
    }

    let mut monitors: Vec<Monitor> = Vec::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut monitors as *mut Vec<Monitor> as isize),
        );
    }
    monitors
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn owned_thread_uses_per_monitor_v2_without_changing_the_spawning_thread() {
        // A fresh OS thread models a host thread; the test harness thread may
        // already have been changed by another test.
        std::thread::spawn(|| {
            let host_dpi = unsafe { GetThreadDpiAwarenessContext() };
            let child = std::thread::spawn(owned_thread(current_thread_uses_per_monitor_v2))
                .join()
                .unwrap();
            assert_eq!(child, Ok(true));
            assert!(unsafe {
                AreDpiAwarenessContextsEqual(host_dpi, GetThreadDpiAwarenessContext()).as_bool()
            });
        })
        .join()
        .unwrap();
    }
}
