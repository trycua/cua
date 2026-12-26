// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Unlike a launch, a pointer gesture has an exact target HWND. A sibling
//! window or a popup in the same process may legitimately take focus (#8813).

// A user may select the background target itself while a delayed
// activation is in flight. Only compare a per-session time stamp. Unknown
// activity cannot authorize changing focus on a passive reaction.
pub(crate) fn last_input() -> Option<u32> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetLastInputInfo(&mut info) }
        .as_bool()
        .then_some(info.dwTime)
}

pub(crate) fn begin(
    target: windows::Win32::Foundation::HWND,
    previous: windows::Win32::Foundation::HWND,
    activate: bool,
) -> anyhow::Result<cua_driver_core::desktop_state::Worker> {
    use cua_driver_core::desktop_state::{desktop, Mode, Release, Window, Worker};
    use std::time::{Duration, Instant};
    use windows::Win32::{
        Foundation::HWND,
        UI::{Input::KeyboardAndMouse::IsWindowEnabled, WindowsAndMessaging::*},
    };
    if cua_driver_core::desktop_state::DesktopMode::foreground() {
        return Worker::direct();
    }
    let identify = |hwnd: HWND| {
        let id = hwnd.0 as u64;
        Window {
            id,
            pid: crate::win32::window_owner_pid(id).unwrap_or_default(),
        }
    };
    let prior = identify(previous);
    let target = identify(target);
    anyhow::ensure!(target.pid != 0, "target HWND disappeared");
    let mode = if !activate {
        Mode::Background
    } else if prior.id == 0 || prior.id == target.id {
        Mode::Active
    } else {
        Mode::Borrowed
    };
    let activity = (!activate).then(last_input).flatten();
    Worker::begin(target, prior, mode, move |release| {
        // No HWND alone authorizes a restore after reuse. Leave an owned
        // popup, a disabled parent or a third party's activation untouched.
        let prior_hwnd = HWND(prior.id as *mut _);
        let before = desktop().snapshot();
        unsafe {
            let current = GetForegroundWindow();
            let now = identify(current);
            if !target.can_restore(prior, now)
                || identify(prior_hwnd) != prior
                || !IsWindowEnabled(prior_hwnd).as_bool()
            {
                return Ok(());
            }
            let mut info = GUITHREADINFO {
                cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
                ..Default::default()
            };
            let tid = GetWindowThreadProcessId(current, None);
            if tid == 0
                || GetGUIThreadInfo(tid, &mut info).is_err()
                || (info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE)).0 != 0
                || (release == Release::LateReaction
                    && (activity.is_none() || last_input() != activity))
                || GetForegroundWindow() != current
            {
                return Ok(());
            }
            let _ = SetForegroundWindow(prior_hwnd);
            anyhow::ensure!(
                desktop().confirm_focus(
                    before,
                    prior,
                    Instant::now() + Duration::from_millis(100),
                    || identify(GetForegroundWindow()) == prior
                ),
                "Windows did not confirm the previous foreground window"
            );
        }
        Ok(())
    })
}

pub(crate) fn pointer(
    target: windows::Win32::Foundation::HWND,
    previous: windows::Win32::Foundation::HWND,
    activate: bool,
) -> anyhow::Result<cua_driver_core::desktop_state::Worker> {
    use crate::foreground_error::refuse_foreground;
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let worker = begin(target, previous, activate)?;
    let expected = if activate { target } else { previous };
    if activate && worker.first && previous != target {
        unsafe { crate::input::force_foreground_assisted(target) };
    }
    worker.validate(|| {
        if unsafe { GetForegroundWindow() } != expected {
            refuse_foreground!("Windows did not confirm the expected HWND before pointer input");
        }
        Ok(())
    })?;
    Ok(worker)
}
