// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Unlike a launch, a pointer gesture has an exact target HWND. A sibling
//! window or a popup in the same process may legitimately take focus (#8813).

struct GestureFocus {
    prior: u64,
    target: u64,
    pid: u32,
}

#[derive(Debug, PartialEq, Eq)]
enum Action {
    Wait,
    Restore,
    Stop,
}

impl GestureFocus {
    fn needs_guard(&self) -> bool {
        self.prior != 0 && self.target != 0 && self.prior != self.target && self.pid != 0
    }

    fn action(&self, foreground: u64, owner: Option<u32>) -> Action {
        if !self.needs_guard() {
            return Action::Stop;
        }
        if foreground == 0 || foreground == self.prior {
            // A renderer may activate the target asynchronously.
            Action::Wait
        } else if foreground == self.target && owner == Some(self.pid) {
            Action::Restore
        } else {
            // Retire the guard on any other activation, even if the target
            // comes back later during the watch interval.
            Action::Stop
        }
    }
}

/// Decide whether a follow-up tap (`i > 0`) of a multi-click background burst
/// may continue after `Dispatch::admit` failed solely because click 1 caused
/// the guarded target itself to emit a foreground notification (e.g. WebView2 /
/// Tauri or Chromium child `EVENT_SYSTEM_FOREGROUND` normalized to the target
/// root, whether Win32 foreground briefly switched to `target_root` or stayed
/// on `prior_fg` under `WS_EX_NOACTIVATE`).
///
/// Any other interruption — request cancellation, target close, modal/menu
/// opening, or a switch to a third window in either live Win32 state or
/// `DesktopState` — must still abort the burst.
pub(crate) fn allow_target_self_activated_followup(
    err: &anyhow::Error,
    target_alive: bool,
    foreground_id: u64,
    snapshot_focus_id: Option<u64>,
    target_root_id: u64,
    prior_fg_id: u64,
    menu_open: bool,
) -> bool {
    let allowed_window =
        |id: u64| id != 0 && (id == target_root_id || (prior_fg_id != 0 && id == prior_fg_id));
    target_alive
        && !menu_open
        && allowed_window(foreground_id)
        && snapshot_focus_id.is_some_and(allowed_window)
        && err
            .to_string()
            .contains("focus moved away from the guarded window")
}

// A user may select the background target itself while a delayed
// activation is in flight. Only compare a per-session time stamp. Unknown
// activity cannot authorize changing focus on a passive reaction.
#[cfg(target_os = "windows")]
fn last_input() -> Option<u32> {
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        ..Default::default()
    };
    unsafe { GetLastInputInfo(&mut info) }
        .as_bool()
        .then_some(info.dwTime)
}

#[cfg(target_os = "windows")]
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
    let guard = GestureFocus {
        prior: prior.id,
        target: target.id,
        pid: target.pid,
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
            if guard.action(now.id, Some(now.pid)) != Action::Restore
                || prior.pid == 0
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

#[cfg(target_os = "windows")]
pub(crate) fn pointer(
    target: windows::Win32::Foundation::HWND,
    previous: windows::Win32::Foundation::HWND,
    activate: bool,
) -> anyhow::Result<cua_driver_core::desktop_state::Worker> {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let worker = begin(target, previous, activate)?;
    let expected = if activate { target } else { previous };
    if activate && worker.first && previous != target {
        unsafe { crate::input::force_foreground_assisted(target) };
    }
    worker.validate(|| {
        anyhow::ensure!(unsafe { GetForegroundWindow() } == expected,
            "foreground_unavailable: Windows did not confirm the expected HWND before pointer input");
        Ok(())
    })?;
    Ok(worker)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gesture_restores_only_its_own_activation() {
        let click = GestureFocus {
            prior: 1,
            target: 1,
            pid: 42,
        };
        // Clicking foreground A must leave a subsequent switch to B alone.
        assert_eq!(click.action(2, Some(42)), Action::Stop);
        assert_eq!(click.action(1, Some(42)), Action::Stop);

        let drag = GestureFocus { prior: 3, ..click };
        assert_eq!(drag.action(3, Some(7)), Action::Wait);
        assert_eq!(drag.action(0, None), Action::Wait);
        assert_eq!(drag.action(1, Some(42)), Action::Restore);
        assert_eq!(drag.action(2, Some(42)), Action::Stop);
        assert_eq!(drag.action(1, Some(7)), Action::Stop);
    }

    #[test]
    fn self_activated_followup_only_allows_guarded_target_focus_loss() {
        let focus_moved =
            anyhow::anyhow!("input interrupted: focus moved away from the guarded window");
        const TARGET: u64 = 100;
        const PRIOR: u64 = 200;
        const THIRD: u64 = 300;
        assert!(
            allow_target_self_activated_followup(
                &focus_moved,
                true,
                TARGET,
                Some(TARGET),
                TARGET,
                PRIOR,
                false,
            ),
            "target self-activated to foreground"
        );
        assert!(
            allow_target_self_activated_followup(
                &focus_moved,
                true,
                PRIOR,
                Some(TARGET),
                TARGET,
                PRIOR,
                false,
            ),
            "WS_EX_NOACTIVATE kept Win32 foreground on prior while target fired EVENT_SYSTEM_FOREGROUND"
        );
        assert!(
            !allow_target_self_activated_followup(
                &focus_moved,
                true,
                THIRD,
                Some(TARGET),
                TARGET,
                PRIOR,
                false,
            ),
            "live Win32 foreground on a third window must abort"
        );
        assert!(
            !allow_target_self_activated_followup(
                &focus_moved,
                true,
                PRIOR,
                Some(THIRD),
                TARGET,
                PRIOR,
                false,
            ),
            "DesktopState focus on a third window must abort"
        );
        assert!(
            !allow_target_self_activated_followup(
                &focus_moved,
                true,
                0,
                Some(TARGET),
                TARGET,
                PRIOR,
                false,
            ),
            "missing live foreground window must abort"
        );
        assert!(
            !allow_target_self_activated_followup(
                &focus_moved,
                true,
                TARGET,
                None,
                TARGET,
                PRIOR,
                false,
            ),
            "missing DesktopState focus must abort"
        );
        assert!(
            !allow_target_self_activated_followup(
                &focus_moved,
                false,
                TARGET,
                Some(TARGET),
                TARGET,
                PRIOR,
                false,
            ),
            "closed or occluded target must abort"
        );
        assert!(
            !allow_target_self_activated_followup(
                &focus_moved,
                true,
                TARGET,
                Some(TARGET),
                TARGET,
                PRIOR,
                true,
            ),
            "open menu must abort"
        );
        for other_err in [
            "input interrupted: request interrupted",
            "input interrupted: target opened a modal window",
            "input interrupted: target opened a menu",
            "input interrupted: target closed",
            "input interrupted: desktop event stream disconnected",
        ] {
            assert!(
                !allow_target_self_activated_followup(
                    &anyhow::anyhow!(other_err),
                    true,
                    TARGET,
                    Some(TARGET),
                    TARGET,
                    PRIOR,
                    false,
                ),
                "non-focus interruption must abort: {other_err}"
            );
        }
    }
}
