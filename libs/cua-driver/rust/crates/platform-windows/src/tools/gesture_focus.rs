// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Unlike a launch, a pointer gesture has an exact target HWND. A sibling
//! window or a popup in the same process may legitimately take focus (#8813).

pub(super) struct GestureFocus {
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
            // comes back later during the polling interval.
            Action::Stop
        }
    }

    #[cfg(target_os = "windows")]
    pub(super) fn capture(target: u64, pid: u32) -> Self {
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
        Self {
            prior: unsafe { GetForegroundWindow() }.0 as u64,
            target,
            pid,
        }
    }

    #[cfg(target_os = "windows")]
    pub(super) fn restore_after_gesture(self) {
        use std::time::{Duration, Instant};
        use windows::Win32::Foundation::HWND;
        use windows::Win32::UI::WindowsAndMessaging::{
            GetForegroundWindow, IsWindow, SetForegroundWindow,
        };

        if !self.needs_guard() {
            return;
        }
        tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(3);
            while Instant::now() < deadline {
                let foreground = unsafe { GetForegroundWindow() }.0 as u64;
                let owner = crate::win32::window_owner_pid(foreground);
                match self.action(foreground, owner) {
                    Action::Stop => return,
                    Action::Restore => {
                        let prior = HWND(self.prior as *mut _);
                        unsafe {
                            if IsWindow(Some(prior)).as_bool()
                                && GetForegroundWindow().0 as u64 == self.target
                            {
                                let _ = SetForegroundWindow(prior);
                            }
                        }
                        return;
                    }
                    Action::Wait => tokio::time::sleep(Duration::from_millis(100)).await,
                }
            }
        });
    }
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
}
