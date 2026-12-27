// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    desktop_state::{desktop, spawn_blocking},
    os_backend::{ActivateWindow, Activation, Refusal},
};
use std::time::{Duration, Instant};
use windows::Win32::{
    Foundation::HWND,
    Graphics::Dwm::DwmFlush,
    UI::WindowsAndMessaging::{
        GetForegroundWindow, IsIconic, IsWindow, SetWindowPos, ShowWindowAsync, HWND_NOTOPMOST,
        HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SW_RESTORE,
    },
};

pub(crate) async fn acquire(target: &ActivateWindow) -> Result<Activation, Refusal> {
    let window = crate::tools::impl_::input_window(target.pid, target.window_id).await?;
    spawn_blocking(move || activate(window))
        .await
        .map_err(Refusal::task)?
        .map_err(|error| Refusal::failed(format!("bring_to_front: {error}")))
}

fn activate(window: u64) -> Result<Activation, String> {
    let target = HWND(window as *mut _);
    let foreground = || unsafe { GetForegroundWindow() }.0 as u64;
    let minimized = || unsafe { IsIconic(target) }.as_bool();
    if !unsafe { IsWindow(Some(target)) }.as_bool() {
        return Err(format!("hwnd 0x{window:x} is not a valid window"));
    }
    let before = foreground();
    // A minimized window has no pixels, so this is also how a client gets one
    // it can capture.
    let restored = minimized();
    if restored {
        let _ = unsafe { ShowWindowAsync(target, SW_RESTORE) };
        let ms = Duration::from_millis;
        // The feed reports the move back from the iconic position.
        desktop()
            .await_fact(Instant::now() + ms(500), ms(25), ms(50), || {
                (!minimized()).then_some(())
            })
            .ok_or_else(|| {
                format!("restore request did not complete for minimized hwnd 0x{window:x}")
            })?;
    }
    // The foreground lock can deny the focus, not the z-order: raise first, so
    // the window is seen either way.
    let place = |after| {
        let flags = SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE;
        unsafe { SetWindowPos(target, Some(after), 0, 0, 0, 0, flags) }.is_ok()
    };
    let topmost = place(HWND_TOPMOST);
    let raised = place(HWND_NOTOPMOST) && topmost;
    // The caller asked for a visible change, so this may claim the
    // most-recent-input token.
    let _ = unsafe { crate::input::force_foreground_assisted(target) };
    let now = foreground();
    if restored {
        // It can stop reporting iconic before its surface is painted.
        let _ = unsafe { DwmFlush() };
    }
    Ok(Activation::Win32 {
        window,
        before,
        now,
        raised,
        restored,
    })
}
