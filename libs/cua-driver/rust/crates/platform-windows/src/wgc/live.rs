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
use windows::{Foundation::TypedEventHandler, Graphics::Capture::Direct3D11CaptureFramePool};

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
    arrived: i64,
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
    // Health check only. FrameArrived owns all frame delivery.
    pub const PERIOD: Duration = Duration::from_secs(1);

    pub fn tick(&mut self) -> bool {
        matches(self.hwnd, self.pid)
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        let _ = self.capture.pool.RemoveFrameArrived(self.arrived);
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
    let open = |kind| -> Result<(WindowCapture, i64)> {
        check_target()?;
        // SAFETY: COM is initialized and the HWND was just checked.
        let capture = unsafe { create_capture(&item, kind, true)? };
        check_target()?;
        let updates = paint.clone();
        let handler = TypedEventHandler::<Direct3D11CaptureFramePool, _>::new(move |pool, _| {
            if let Ok(frame) = pool.ok()?.TryGetNextFrame() {
                let _ = frame.Close();
                if matches(HWND(window as *mut _), pid) {
                    cua_driver_core::desktop_state::desktop()
                        .publish(cua_driver_core::desktop_state::Event::Paint(window));
                    updates.send_modify(|n| *n += 1);
                }
            }
            Ok(())
        });
        let arrived = capture.pool.FrameArrived(&handler)?;
        capture.session.StartCapture()?;
        Ok((capture, arrived))
    };
    let (capture, arrived) =
        open(D3D_DRIVER_TYPE_HARDWARE).or_else(|_| open(D3D_DRIVER_TYPE_WARP))?;
    Ok(Surface {
        hwnd,
        pid,
        capture,
        arrived,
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
