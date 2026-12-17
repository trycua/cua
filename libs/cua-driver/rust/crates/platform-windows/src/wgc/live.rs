// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep one WGC pool on a dedicated COM thread. Drain frames as repaint
//! signals only. No CPU readback, desktop capture or capture indicator
//! override. All delivered pixels still come from the authorized SDK path.

use super::{
    capture_item, create_capture, WindowCapture, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP,
    HWND,
};
use anyhow::{ensure, Result};
use std::sync::mpsc;
use std::time::Duration;
use tokio::sync::{oneshot, watch};
use windows::Win32::{
    System::Com::{CoInitializeEx, CoUninitialize, COINIT_MULTITHREADED},
    UI::WindowsAndMessaging::{GetWindowThreadProcessId, IsIconic, IsWindowVisible},
};

struct Apartment;
impl Drop for Apartment {
    fn drop(&mut self) {
        // SAFETY: the worker creates and drops the apartment on one thread.
        unsafe { CoUninitialize() };
    }
}

pub struct Surface {
    hwnd: HWND,
    pid: u32,
    capture: WindowCapture,
    paint: watch::Sender<u64>,
    // Release the graphics objects before leaving the apartment.
    _apartment: Apartment,
}

fn matches(hwnd: HWND, pid: u32) -> bool {
    let mut owner = 0;
    // SAFETY: the HWND is an opaque identifier, owner is writable for this call.
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut owner)) != 0
            && pid != 0
            && owner == pid
            && IsWindowVisible(hwnd).as_bool()
            && !IsIconic(hwnd).as_bool()
    }
}

impl Surface {
    pub const NAME: &'static str = "Windows Graphics Capture";
    pub const PERIOD: Duration = Duration::from_millis(40);

    pub fn tick(&mut self) -> bool {
        if !matches(self.hwnd, self.pid) {
            return false;
        }
        if let Ok(frame) = self.capture.pool.TryGetNextFrame() {
            let _ = frame.Close();
            self.paint.send_modify(|n| *n += 1);
        }
        true
    }
}

pub fn subscribe(
    pid: u32,
    window: u64,
    paint: watch::Sender<u64>,
    _stop: mpsc::SyncSender<()>,
    ready: &oneshot::Sender<()>,
) -> Result<Surface> {
    let hwnd = HWND(usize::try_from(window)? as *mut _);
    ensure!(matches(hwnd, pid), "window unavailable");
    // SAFETY: initialization and cleanup are paired on this dedicated thread.
    unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
    let apartment = Apartment;
    let check_target = || -> Result<()> {
        ensure!(!ready.is_closed(), "capture startup cancelled");
        ensure!(matches(hwnd, pid), "window changed");
        Ok(())
    };
    // CreateForWindow is independent of the graphics adapter. Bind the
    // item once so a device fallback cannot pick up a recycled HWND.
    check_target()?;
    let item = unsafe { capture_item(hwnd)? };
    let open = |kind| -> Result<WindowCapture> {
        check_target()?;
        // SAFETY: COM is initialized and the HWND was just checked.
        let capture = unsafe { create_capture(&item, kind, true)? };
        check_target()?;
        capture.session.StartCapture()?;
        Ok(capture)
    };
    let capture = open(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| open(D3D_DRIVER_TYPE_WARP))?;
    Ok(Surface {
        hwnd,
        pid,
        capture,
        paint,
        _apartment: apartment,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unbound_window_is_refused_before_graphics_initialization() {
        let error = subscribe(
            0,
            0,
            watch::channel(0).0,
            mpsc::sync_channel(1).0,
            &oneshot::channel().0,
        )
        .err()
        .unwrap();
        assert_eq!(error.to_string(), "window unavailable");
    }
}
