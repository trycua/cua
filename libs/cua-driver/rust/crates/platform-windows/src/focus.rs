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
pub(crate) enum Action {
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

/// A launch has no target HWND, so the guard attributes the new foreground
/// to the launch only on process evidence (#9223).
#[derive(Clone, Copy)]
pub(crate) struct LaunchFocus {
    pub(crate) prior: u64,
    pub(crate) spawned_pid: u32,
    /// The launch target is `explorer.exe`, whose stub hands the request to
    /// the running shell.
    pub(crate) explorer_target: bool,
}

/// The current foreground as the launch guard observed it.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct LaunchForeground {
    pub(crate) hwnd: u64,
    pub(crate) owner: u32,
    /// Absent from a usable pre-launch snapshot.
    pub(crate) is_new: bool,
    pub(crate) descendant: bool,
    pub(crate) shell_owner: bool,
    pub(crate) cabinet_class: bool,
}

impl LaunchFocus {
    pub(crate) fn action(
        &self,
        foreground: LaunchForeground,
        input_changed: bool,
        prior_valid: bool,
    ) -> Action {
        if self.prior == 0 || self.spawned_pid == 0 || input_changed {
            return Action::Stop;
        }
        if foreground.hwnd == 0 || foreground.hwnd == self.prior || foreground.owner == 0 {
            return Action::Wait;
        }
        let handoff = foreground.is_new
            && (foreground.descendant
                || (self.explorer_target && foreground.shell_owner && foreground.cabinet_class));
        if foreground.owner != self.spawned_pid && !handoff {
            // Another process took the foreground; it is not ours to undo.
            Action::Wait
        } else if !prior_valid {
            Action::Stop
        } else {
            Action::Restore
        }
    }
}

/// A failed or empty snapshot proves nothing about which windows are new.
pub(crate) fn is_new_window(before: Option<&std::collections::HashSet<u64>>, hwnd: u64) -> bool {
    hwnd != 0 && before.is_some_and(|before| !before.is_empty() && !before.contains(&hwnd))
}

pub(crate) fn is_explorer_target(target: &str) -> bool {
    let lower = target.trim().to_ascii_lowercase();
    let basename = lower.rsplit(['\\', '/']).next().unwrap_or("");
    basename.strip_suffix(".exe").unwrap_or(basename) == "explorer"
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

    fn launch(explorer_target: bool) -> LaunchFocus {
        LaunchFocus {
            prior: 1,
            spawned_pid: 42,
            explorer_target,
        }
    }

    fn shown(hwnd: u64, owner: u32) -> LaunchForeground {
        LaunchForeground {
            hwnd,
            owner,
            ..Default::default()
        }
    }

    #[test]
    fn launch_restores_a_window_of_the_spawned_pid() {
        // Kept even when the HWND existed before the launch.
        assert_eq!(
            launch(false).action(shown(2, 42), false, true),
            Action::Restore
        );
        assert_eq!(
            launch(false).action(shown(1, 42), false, true),
            Action::Wait
        );
        assert_eq!(launch(false).action(shown(0, 0), false, true), Action::Wait);
    }

    #[test]
    fn launch_restores_a_new_window_of_a_descendant() {
        let child = LaunchForeground {
            is_new: true,
            descendant: true,
            ..shown(2, 77)
        };
        assert_eq!(launch(false).action(child, false, true), Action::Restore);
        let old = LaunchForeground {
            is_new: false,
            ..child
        };
        assert_eq!(launch(false).action(old, false, true), Action::Wait);
    }

    #[test]
    fn launch_restores_an_explorer_shell_handoff() {
        let cabinet = LaunchForeground {
            is_new: true,
            shell_owner: true,
            cabinet_class: true,
            ..shown(2, 900)
        };
        assert_eq!(launch(true).action(cabinet, false, true), Action::Restore);
        // Only an explorer launch hands off to the shell.
        assert_eq!(launch(false).action(cabinet, false, true), Action::Wait);
        let other_class = LaunchForeground {
            cabinet_class: false,
            ..cabinet
        };
        assert_eq!(launch(true).action(other_class, false, true), Action::Wait);
    }

    #[test]
    fn launch_ignores_a_new_window_of_an_unrelated_process() {
        let unrelated = LaunchForeground {
            is_new: true,
            ..shown(2, 77)
        };
        assert_eq!(launch(true).action(unrelated, false, true), Action::Wait);
        let unknown_owner = LaunchForeground {
            is_new: true,
            descendant: true,
            shell_owner: true,
            cabinet_class: true,
            ..shown(2, 0)
        };
        assert_eq!(
            launch(true).action(unknown_owner, false, true),
            Action::Wait
        );
    }

    #[test]
    fn launch_ignores_a_pre_existing_shell_window() {
        let existing: std::collections::HashSet<u64> = [1, 2].into();
        let cabinet = LaunchForeground {
            is_new: is_new_window(Some(&existing), 2),
            shell_owner: true,
            cabinet_class: true,
            ..shown(2, 900)
        };
        assert!(!cabinet.is_new);
        assert_eq!(launch(true).action(cabinet, false, true), Action::Wait);
    }

    #[test]
    fn launch_ignores_new_windows_without_a_usable_snapshot() {
        let empty = std::collections::HashSet::new();
        let existing: std::collections::HashSet<u64> = [1].into();
        assert!(!is_new_window(None, 2));
        assert!(!is_new_window(Some(&empty), 2));
        assert!(!is_new_window(Some(&existing), 0));
        assert!(is_new_window(Some(&existing), 2));
        let child = LaunchForeground {
            is_new: is_new_window(None, 2),
            descendant: true,
            ..shown(2, 77)
        };
        assert_eq!(launch(false).action(child, false, true), Action::Wait);
    }

    #[test]
    fn launch_stops_after_input() {
        assert_eq!(launch(false).action(shown(2, 42), true, true), Action::Stop);
        assert_eq!(launch(false).action(shown(1, 42), true, true), Action::Stop);
    }

    #[test]
    fn launch_stops_when_the_prior_window_is_gone() {
        assert_eq!(
            launch(false).action(shown(2, 42), false, false),
            Action::Stop
        );
        let no_prior = LaunchFocus {
            prior: 0,
            ..launch(false)
        };
        assert_eq!(no_prior.action(shown(2, 42), false, true), Action::Stop);
    }

    #[test]
    fn detects_explorer_targets() {
        for target in [
            "explorer",
            "Explorer.EXE",
            r"C:\Windows\explorer.exe",
            "C:/Windows/explorer",
        ] {
            assert!(is_explorer_target(target), "{target}");
        }
        for target in [
            "notepad.exe",
            "iexplorer.exe",
            r"C:\explorer\notepad.exe",
            "",
        ] {
            assert!(!is_explorer_target(target), "{target}");
        }
    }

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
