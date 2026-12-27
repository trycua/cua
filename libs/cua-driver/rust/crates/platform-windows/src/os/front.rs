// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::blocking;
use cua_driver_core::{
    desktop_state::desktop,
    os_backend::{ActivateWindow, Activation, Effect, Refusal, RefusalCode},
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

pub(crate) async fn bring(target: &ActivateWindow) -> Result<Activation, Refusal> {
    let window = super::target::window_of(target.pid, target.window_id).await?;
    let pid = target.pid;
    let done = blocking(move || activate(pid, window));
    done.await?
}

fn activate(pid: u32, window: u64) -> Result<Activation, Refusal> {
    let target = HWND(window as *mut _);
    let foreground = || unsafe { GetForegroundWindow() }.0 as u64;
    let minimized = || unsafe { IsIconic(target) }.as_bool();
    if !unsafe { IsWindow(Some(target)) }.as_bool() {
        return Err(super::observe::not_of(pid, window, None));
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
                let detail = "the minimized window did not restore in time";
                let refusal = Refusal::new(RefusalCode::ForegroundUnavailable, detail);
                refusal.effect(Effect::Uncertain).target(pid, window)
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
    crate::focus::force_foreground_assisted(target);
    let now = foreground();
    if restored {
        // It can stop reporting iconic before its surface is painted.
        let _ = unsafe { DwmFlush() };
    }
    let landed = now == window;
    let mut unmet = Vec::new();
    if !landed {
        unmet.push("foreground");
        if !raised {
            unmet.push("raised");
        }
    }
    let seen = |window: u64| Some(window).filter(|window| *window != 0);
    Ok(Activation {
        pid,
        window: Some(window),
        path: "set_foreground_window",
        accepted: landed || raised,
        landed,
        restored,
        previous: seen(before),
        now: seen(now),
        unmet,
        note: None,
    })
}
