// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The live facts about one exact window, from the window server and the
//! accessibility tree.

use super::Asked;
use crate::{
    ax::{
        exact_target::{gather_background_facts_with_cache_within, AxWindowId, GATE_PHASE_INIT},
        responsiveness::AxIpcStop,
    },
    windows::WindowDescription,
};
use cua_driver_core::{
    background_input::{
        BackgroundAction, BackgroundTargetFacts, ElementAncestry, FactSource, RetryPolicy,
        WindowServerOwnership,
    },
    desktop_state::{desktop, DesktopSnapshot},
};
use std::{
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc,
    },
    time::{Duration, Instant},
};

/// What the waiting call and the worker that gathers tell each other.
pub(in crate::os) struct Probe {
    /// Nobody waits for the answer any more.
    pub(in crate::os) cancel: AtomicBool,
    /// The kind of native call under way ([`GATE_PHASE_INIT`] and its peers).
    pub(in crate::os) phase: AtomicU8,
    /// A gather found that the app does not answer.
    pub(in crate::os) unresponsive: AtomicBool,
    /// Why the latest gather is incomplete.
    lock_timed_out: AtomicBool,
    ax_timed_out: AtomicBool,
}

impl Default for Probe {
    fn default() -> Self {
        Self {
            cancel: AtomicBool::new(false),
            phase: AtomicU8::new(GATE_PHASE_INIT),
            unresponsive: AtomicBool::new(false),
            lock_timed_out: AtomicBool::new(false),
            ax_timed_out: AtomicBool::new(false),
        }
    }
}

impl Probe {
    pub(super) fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Acquire)
    }

    pub(super) fn lock_timed_out(&self) -> bool {
        self.lock_timed_out.load(Ordering::Acquire)
    }

    pub(super) fn ax_timed_out(&self) -> bool {
        self.ax_timed_out.load(Ordering::Acquire)
    }

    pub(super) fn incomplete(&self, lock_timed_out: bool, ax_timed_out: bool) {
        self.lock_timed_out.store(lock_timed_out, Ordering::Release);
        self.ax_timed_out.store(ax_timed_out, Ordering::Release);
    }

    /// Why the final gather is incomplete, for the log.
    pub(super) fn label(&self, facts: &BackgroundTargetFacts) -> Option<&'static str> {
        if facts.app_unresponsive || facts.screen_locked {
            None
        } else if self.lock_timed_out() {
            Some("hard_timeout_lock")
        } else {
            self.ax_timed_out().then_some("ax_timeout")
        }
    }
}

/// Facts from the real desktop on the real clock. Blocks; the addressed
/// element, if any, must stay retained.
pub(super) struct LiveFacts {
    asked: Asked,
    element: Option<usize>,
    probe: Arc<Probe>,
    started: Instant,
    deadline: Instant,
    /// The window as the caller, then the latest gather, described it.
    pub(super) window: Option<WindowDescription>,
    gathered: bool,
    window_same_pid: bool,
    pub(super) focused_window: Option<AxWindowId>,
    pub(super) ax_target_exact: bool,
    /// The desktop right before the latest gather.
    pub(super) desktop: DesktopSnapshot,
    pub(super) ax_ms: u64,
    pub(super) lock_ms: u64,
}

impl LiveFacts {
    pub(super) fn new_anchored(
        asked: Asked,
        element: Option<usize>,
        window: Option<WindowDescription>,
        probe: Arc<Probe>,
        anchor: Instant,
    ) -> Self {
        let started = anchor.min(Instant::now());
        let policy = RetryPolicy::DEFAULT;
        let budget = policy.unresponsive_budget.max(policy.unproven_budget);
        Self {
            asked,
            element,
            probe,
            started,
            deadline: started + budget,
            window,
            gathered: false,
            window_same_pid: false,
            focused_window: None,
            ax_target_exact: false,
            desktop: DesktopSnapshot::default(),
            ax_ms: 0,
            lock_ms: 0,
        }
    }
}

/// Whether a retry can keep the window's description: nothing moved, and the window was the
/// target's.
fn still_described(same_pid: bool, before: &DesktopSnapshot, now: &DesktopSnapshot) -> bool {
    same_pid
        && before.connected
        && now.connected
        && before.epoch == now.epoch
        && before.windows_epoch == now.windows_epoch
}

/// Only keys that go to the process, not to one window, can land in another.
fn counts_competing_keyboard(action: BackgroundAction) -> bool {
    matches!(
        action,
        BackgroundAction::InsertText | BackgroundAction::GenericKey
    )
}

pub(super) fn nothing_known(has_element: bool) -> BackgroundTargetFacts {
    BackgroundTargetFacts {
        window_server: WindowServerOwnership::NotFound,
        ax_window_present: false,
        target_minimized: None,
        app_hidden: None,
        competing_keyboard_destinations: 0,
        element: if has_element {
            ElementAncestry::Unproven
        } else {
            ElementAncestry::NotAddressed
        },
        screen_locked: false,
        locked_on_screen_siblings: None,
        app_unresponsive: false,
    }
}

impl FactSource for LiveFacts {
    fn gather(&mut self) -> BackgroundTargetFacts {
        self.probe.incomplete(false, false);
        self.ax_target_exact = false;
        if self.probe.cancelled() {
            return nothing_known(self.element.is_some());
        }
        let now = desktop().snapshot();
        let known = self.window.take().filter(|_| {
            !self.gathered || still_described(self.window_same_pid, &self.desktop, &now)
        });
        let found = gather_background_facts_with_cache_within(
            self.asked.pid,
            self.asked.window_id,
            self.element,
            counts_competing_keyboard(self.asked.action),
            self.asked.locked_input,
            known,
            self.asked.allow_cached_window && !self.gathered,
            Some(self.deadline),
            Some(&self.probe.cancel),
            Some(&self.probe.phase),
        );
        self.gathered = true;
        self.desktop = now;
        self.window = found.window;
        self.window_same_pid = found.facts.window_server == WindowServerOwnership::SamePid;
        self.focused_window = found.focused_window;
        self.ax_target_exact = found.ax_target_exact;
        self.ax_ms = self.ax_ms.saturating_add(found.ax_ms);
        self.lock_ms = self.lock_ms.saturating_add(found.lock_ms);
        self.probe.incomplete(
            found.lock_probe_timed_out,
            found.ipc_stop == Some(AxIpcStop::Timeout),
        );
        if found.facts.app_unresponsive {
            self.probe.unresponsive.store(true, Ordering::Release);
        }
        found.facts
    }

    fn elapsed(&mut self) -> Duration {
        self.started.elapsed()
    }

    fn pause(&mut self, duration: Duration) {
        let end = (Instant::now() + duration).min(self.deadline);
        while !self.probe.cancelled() {
            let left = end.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return;
            }
            std::thread::sleep(left.min(Duration::from_millis(25)));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_retry_keeps_the_window_only_while_nothing_changed() {
        let before = DesktopSnapshot {
            connected: true,
            epoch: 3,
            windows_epoch: 2,
            ..DesktopSnapshot::default()
        };
        assert!(still_described(true, &before, &before));
        assert!(!still_described(false, &before, &before));
        for changed in [
            DesktopSnapshot { epoch: 4, ..before },
            DesktopSnapshot {
                windows_epoch: 3,
                ..before
            },
            DesktopSnapshot {
                connected: false,
                ..before
            },
        ] {
            assert!(!still_described(true, &before, &changed));
            assert!(!still_described(true, &changed, &before));
        }
    }

    #[test]
    fn only_process_wide_keys_count_the_other_windows() {
        use BackgroundAction::{
            AxSemantic, ExactWindowKeys, GenericKey, InsertText, WindowPointer,
        };
        for action in [InsertText, GenericKey] {
            assert!(counts_competing_keyboard(action), "{action:?}");
        }
        for action in [AxSemantic, WindowPointer, ExactWindowKeys] {
            assert!(!counts_competing_keyboard(action), "{action:?}");
        }
    }

    #[test]
    fn a_cancelled_gather_and_pause_end_at_once() {
        let probe = Arc::<Probe>::default();
        probe.cancel.store(true, Ordering::Release);
        let asked = Asked::new(42, 7, BackgroundAction::WindowPointer);
        let mut source = LiveFacts::new_anchored(asked, None, None, probe, Instant::now());
        assert_eq!(source.gather(), nothing_known(false));
        let started = Instant::now();
        source.pause(Duration::from_secs(5));
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
