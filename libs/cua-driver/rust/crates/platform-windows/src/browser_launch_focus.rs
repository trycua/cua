// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure foreground-guard state machine for isolated Windows browser launches.
//!
//! Kept free of Win32 APIs so its unit tests run on every host.

use cua_driver_core::browser::IsolatedLaunchForeground;

/// Live Windows foreground window identified by both HWND and owning PID so a
/// recycled handle never authorizes restoring the wrong window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ForegroundWindow {
    pub hwnd: u64,
    pub pid: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LaunchFocusStep {
    /// Foreground remained on the prior window (or is transiently absent).
    KeepWatching,
    /// Foreground moved to the launched browser; attempt to restore `prior`.
    Restore,
    /// Foreground moved to an unrelated window (or the prior window cannot be
    /// restored). Disarm restoration so the user's new foreground is preserved.
    StandDown,
}

/// One-shot foreground state tracked across a single isolated browser launch.
#[derive(Debug, Clone)]
pub(crate) struct LaunchFocusGuard {
    prior: Option<ForegroundWindow>,
    child_pid: u32,
    browser_pids: Vec<u32>,
    unrelated_pids: Vec<u32>,
    came_forward: bool,
    restored_frontmost: bool,
    stood_down: bool,
    prior_unrestorable: bool,
}

impl LaunchFocusGuard {
    pub(crate) fn new(prior: Option<ForegroundWindow>, child_pid: u32) -> Self {
        let prior = prior.filter(|window| window.hwnd != 0 && window.pid != 0);
        let browser_pids = if child_pid != 0 {
            vec![child_pid]
        } else {
            Vec::new()
        };
        Self {
            prior,
            child_pid,
            browser_pids,
            unrelated_pids: Vec::new(),
            came_forward: false,
            restored_frontmost: false,
            stood_down: false,
            prior_unrestorable: false,
        }
    }

    pub(crate) fn child_pid(&self) -> u32 {
        self.child_pid
    }

    pub(crate) fn prior(&self) -> Option<ForegroundWindow> {
        self.prior
    }

    pub(crate) fn came_forward(&self) -> bool {
        self.came_forward
    }

    pub(crate) fn restored_frontmost(&self) -> bool {
        self.restored_frontmost
    }

    pub(crate) fn stood_down(&self) -> bool {
        self.stood_down
    }

    pub(crate) fn is_prior(&self, window: ForegroundWindow) -> bool {
        self.prior == Some(window)
    }

    pub(crate) fn is_browser_pid(&self, pid: u32) -> bool {
        pid != 0 && self.browser_pids.contains(&pid)
    }

    pub(crate) fn browser_pids(&self) -> Vec<u32> {
        self.browser_pids.clone()
    }

    pub(crate) fn add_browser_pid(&mut self, pid: u32) {
        if pid != 0 && !self.browser_pids.contains(&pid) {
            self.browser_pids.push(pid);
        }
    }

    /// Register the attested runtime browser PID after a launcher-stub handoff.
    /// If that exact PID was the sole intervening window (for example because
    /// an intermediate launcher exited before process-tree lookup), reclassify
    /// it as the launched browser so startup restoration still runs.
    pub(crate) fn promote_runtime_pid(&mut self, pid: u32) {
        if pid == 0 {
            return;
        }
        self.add_browser_pid(pid);
        if self.unrelated_pids.as_slice() == [pid] && !self.prior_unrestorable {
            self.unrelated_pids.clear();
            self.stood_down = false;
            self.came_forward = true;
            self.restored_frontmost = false;
        }
    }

    /// Return the owning PID of `current` when the caller should check whether
    /// it is a descendant of `child_pid` before calling [`Self::observe`].
    pub(crate) fn needs_descendant_check(&self, current: Option<ForegroundWindow>) -> Option<u32> {
        let window = current?;
        if window.hwnd == 0
            || window.pid == 0
            || self.is_prior(window)
            || self.is_browser_pid(window.pid)
            || self.unrelated_pids.contains(&window.pid)
            || self.prior.is_some_and(|prior| prior.pid == window.pid)
        {
            return None;
        }
        Some(window.pid)
    }

    pub(crate) fn mark_unrelated_pid(&mut self, pid: u32) {
        if pid != 0 && !self.unrelated_pids.contains(&pid) && self.unrelated_pids.len() < 64 {
            self.unrelated_pids.push(pid);
        }
    }

    pub(crate) fn observe(&mut self, current: Option<ForegroundWindow>) -> LaunchFocusStep {
        let Some(window) = current.filter(|window| window.hwnd != 0 && window.pid != 0) else {
            return LaunchFocusStep::KeepWatching;
        };
        if self.is_browser_pid(window.pid) {
            self.came_forward = true;
            self.restored_frontmost = false;
            let can_restore = !self.stood_down
                && self
                    .prior
                    .is_some_and(|prior| !self.is_browser_pid(prior.pid));
            return if can_restore {
                LaunchFocusStep::Restore
            } else {
                LaunchFocusStep::KeepWatching
            };
        }
        if self.is_prior(window) {
            return LaunchFocusStep::KeepWatching;
        }
        self.mark_unrelated_pid(window.pid);
        self.stood_down = true;
        LaunchFocusStep::StandDown
    }

    pub(crate) fn record_restore(&mut self, succeeded: bool) {
        self.restored_frontmost = succeeded;
    }

    pub(crate) fn mark_prior_unrestorable(&mut self) {
        self.restored_frontmost = false;
        self.prior_unrestorable = true;
        self.stood_down = true;
    }

    pub(crate) fn report(
        &self,
        current: Option<ForegroundWindow>,
        allow_core_restore: bool,
    ) -> IsolatedLaunchForeground {
        let browser_now = current.is_some_and(|window| self.is_browser_pid(window.pid));
        let came_forward = self.came_forward || browser_now;
        let restored_frontmost = self.restored_frontmost && !browser_now;
        let may_restore = allow_core_restore && !self.stood_down && self.prior.is_some();
        IsolatedLaunchForeground {
            came_forward,
            restored_frontmost,
            may_restore,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PRIOR: ForegroundWindow = ForegroundWindow { hwnd: 10, pid: 99 };
    const BROWSER: ForegroundWindow = ForegroundWindow { hwnd: 20, pid: 500 };
    const CHILD_BROWSER: ForegroundWindow = ForegroundWindow { hwnd: 21, pid: 501 };
    const THIRD: ForegroundWindow = ForegroundWindow { hwnd: 30, pid: 77 };

    #[test]
    fn prior_preserved_reports_no_foreground_change() {
        let mut guard = LaunchFocusGuard::new(Some(PRIOR), BROWSER.pid);
        assert_eq!(guard.observe(Some(PRIOR)), LaunchFocusStep::KeepWatching);
        assert_eq!(guard.observe(None), LaunchFocusStep::KeepWatching);
        assert_eq!(guard.observe(Some(PRIOR)), LaunchFocusStep::KeepWatching);
        assert_eq!(
            guard.report(Some(PRIOR), false),
            IsolatedLaunchForeground {
                came_forward: false,
                restored_frontmost: false,
                may_restore: false,
            }
        );
    }

    #[test]
    fn steal_and_restore_reports_both_flags_true_and_resets_on_resteal() {
        let mut guard = LaunchFocusGuard::new(Some(PRIOR), BROWSER.pid);
        assert_eq!(guard.observe(Some(BROWSER)), LaunchFocusStep::Restore);
        guard.record_restore(true);
        assert_eq!(
            guard.report(Some(PRIOR), false),
            IsolatedLaunchForeground {
                came_forward: true,
                restored_frontmost: true,
                may_restore: false,
            }
        );

        // Browser steals focus again and restore fails.
        assert_eq!(guard.observe(Some(BROWSER)), LaunchFocusStep::Restore);
        guard.record_restore(false);
        assert_eq!(
            guard.report(Some(BROWSER), false),
            IsolatedLaunchForeground {
                came_forward: true,
                restored_frontmost: false,
                may_restore: false,
            }
        );
    }

    #[test]
    fn third_window_stands_down_permanently_even_if_browser_later_steals() {
        let mut guard = LaunchFocusGuard::new(Some(PRIOR), BROWSER.pid);
        assert_eq!(guard.needs_descendant_check(Some(THIRD)), Some(THIRD.pid));
        guard.mark_unrelated_pid(THIRD.pid);
        assert_eq!(guard.observe(Some(THIRD)), LaunchFocusStep::StandDown);
        assert_eq!(guard.needs_descendant_check(Some(THIRD)), None);

        // A later browser activation is recorded for honesty without restoring
        // the old window the user already left.
        assert_eq!(guard.observe(Some(BROWSER)), LaunchFocusStep::KeepWatching);
        assert_eq!(
            guard.report(Some(BROWSER), true),
            IsolatedLaunchForeground {
                came_forward: true,
                restored_frontmost: false,
                may_restore: false,
            }
        );
    }

    #[test]
    fn switching_to_another_window_of_the_prior_pid_stands_down() {
        let mut guard = LaunchFocusGuard::new(Some(PRIOR), BROWSER.pid);
        let sibling = ForegroundWindow {
            hwnd: 11,
            pid: PRIOR.pid,
        };
        assert_eq!(guard.needs_descendant_check(Some(sibling)), None);
        assert_eq!(guard.observe(Some(sibling)), LaunchFocusStep::StandDown);
        assert_eq!(guard.observe(Some(BROWSER)), LaunchFocusStep::KeepWatching);
    }

    #[test]
    fn descendant_and_promoted_runtime_pid_are_recognized_as_browser() {
        let mut guard = LaunchFocusGuard::new(Some(PRIOR), BROWSER.pid);
        assert_eq!(
            guard.needs_descendant_check(Some(CHILD_BROWSER)),
            Some(CHILD_BROWSER.pid)
        );
        guard.add_browser_pid(CHILD_BROWSER.pid);
        assert_eq!(guard.observe(Some(CHILD_BROWSER)), LaunchFocusStep::Restore);
        assert!(guard.browser_pids().contains(&CHILD_BROWSER.pid));

        // Missed intermediate launcher: the promoted PID was initially recorded
        // as the sole unrelated window, then reclassified once attested.
        let mut handoff = LaunchFocusGuard::new(Some(PRIOR), BROWSER.pid);
        assert_eq!(
            handoff.observe(Some(CHILD_BROWSER)),
            LaunchFocusStep::StandDown
        );
        handoff.promote_runtime_pid(CHILD_BROWSER.pid);
        assert!(!handoff.stood_down());
        assert!(handoff.came_forward());
        assert_eq!(
            handoff.observe(Some(CHILD_BROWSER)),
            LaunchFocusStep::Restore
        );

        // If a genuine third window also intervened, promotion keeps stand-down.
        let mut mixed = LaunchFocusGuard::new(Some(PRIOR), BROWSER.pid);
        assert_eq!(mixed.observe(Some(THIRD)), LaunchFocusStep::StandDown);
        mixed.promote_runtime_pid(CHILD_BROWSER.pid);
        assert!(mixed.stood_down());
        assert_eq!(
            mixed.observe(Some(CHILD_BROWSER)),
            LaunchFocusStep::KeepWatching
        );
    }

    #[test]
    fn missing_or_unrestorable_prior_reports_steal_without_restoring() {
        let mut guard = LaunchFocusGuard::new(None, BROWSER.pid);
        assert_eq!(guard.observe(Some(BROWSER)), LaunchFocusStep::KeepWatching);
        assert_eq!(
            guard.report(Some(BROWSER), true),
            IsolatedLaunchForeground {
                came_forward: true,
                restored_frontmost: false,
                may_restore: false,
            }
        );

        let mut dead_prior = LaunchFocusGuard::new(Some(PRIOR), BROWSER.pid);
        assert_eq!(dead_prior.observe(Some(BROWSER)), LaunchFocusStep::Restore);
        dead_prior.mark_prior_unrestorable();
        assert_eq!(
            dead_prior.observe(Some(BROWSER)),
            LaunchFocusStep::KeepWatching
        );
        dead_prior.promote_runtime_pid(CHILD_BROWSER.pid);
        assert!(dead_prior.stood_down());
        assert_eq!(
            dead_prior.report(Some(BROWSER), true),
            IsolatedLaunchForeground {
                came_forward: true,
                restored_frontmost: false,
                may_restore: false,
            }
        );
    }
}
