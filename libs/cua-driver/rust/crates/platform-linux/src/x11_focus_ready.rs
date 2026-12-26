// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure X11 foreground keyboard focus-readiness policy and state machine.
//!
//! Confirming `_NET_ACTIVE_WINDOW` and `GetInputFocus` only proves the X server
//! and window manager switched focus; the target client (for example GTK4 under
//! Mutter) may still have `FocusIn` / `XI_FocusIn` / `WM_TAKE_FOCUS` /
//! `_NET_WM_STATE` unread in its socket or queued in its toolkit main loop, and
//! its input method (such as IBus) activates asynchronously over D-Bus.
//!
//! Kept free of X11 I/O so every transition and timeout boundary is unit-tested
//! on every host, not only on Linux.

use std::time::Duration;

/// Maximum time to wait for `_NET_WM_STATE_FOCUSED` on the target after
/// `_NET_ACTIVE_WINDOW` and `GetInputFocus` agree (only when the WM advertises
/// `_NET_WM_STATE_FOCUSED` in `_NET_SUPPORTED`).
pub(crate) const FOCUSED_STATE_WAIT: Duration = Duration::from_millis(250);

/// Maximum time allowed for one `_NET_WM_PING` client round-trip (further
/// bounded by the caller's remaining activation deadline).
pub(crate) const CLIENT_PING_TIMEOUT: Duration = Duration::from_secs(1);

/// Settle window after `_NET_WM_PING` succeeds on a freshly activated window so
/// asynchronous out-of-band input-method activation (such as IBus `FocusIn`
/// over D-Bus) and deferred toolkit focus handlers finish before XTest keys
/// are injected.
pub(crate) const POST_FOCUS_SETTLE: Duration = Duration::from_millis(50);

/// Fallback settle window for a freshly activated client that does not declare
/// `_NET_WM_PING` in `WM_PROTOCOLS` (matches `settle_pointer_enter`).
pub(crate) const UNSUPPORTED_FOCUS_SETTLE: Duration = Duration::from_millis(60);

/// Maximum readiness sync passes when focus shifts to another window inside the
/// target or transiently parks on a window-manager helper window.
pub(crate) const MAX_READINESS_ATTEMPTS: usize = 2;

/// Outcome of one `_NET_WM_PING` client round-trip.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PingOutcome {
    /// The client echoed the ping matching our serial and window.
    Confirmed,
    /// Neither the focused window nor its same-client ancestors advertise
    /// `_NET_WM_PING` in `WM_PROTOCOLS`.
    Unsupported,
    /// The client advertises `_NET_WM_PING` but did not reply within the budget
    /// (or the X11 connection failed).
    Unanswered,
}

/// Instantaneous focus observation relative to the target window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum FocusCheck {
    /// Focus sits inside the target (and `_NET_ACTIVE_WINDOW` matches when
    /// required), holding this core-focus window id.
    Held(u32),
    /// Focus is transiently unset (`None` / `PointerRoot`) or parked on a
    /// window owned by the window manager (such as Mutter's `no_focus_window`)
    /// without moving to another client.
    Parked,
    /// Focus or active window moved to another client.
    Lost,
}

/// Why a keyboard target could not be confirmed ready to accept input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReadinessError {
    /// The activation deadline expired before readiness could be confirmed.
    DeadlineElapsed,
    /// A client declaring `_NET_WM_PING` failed to reply within its budget.
    Unresponsive { elapsed: Duration },
    /// The target lost active/input focus while waiting to settle.
    FocusLost,
}

/// Platform operations driven by [`ensure_keyboard_ready`].
pub(crate) trait ReadinessHost {
    /// Remaining budget until the activation deadline.
    fn remaining(&mut self) -> Duration;

    /// Wait up to `budget` for `_NET_WM_STATE_FOCUSED` when advertised by the
    /// WM. Returns immediately when unsupported or already set.
    fn wait_focused_state(&mut self, budget: Duration);

    /// Read whether focus is held inside the target, transiently parked, or
    /// lost to another client.
    fn check_focus(&mut self) -> FocusCheck;

    /// Send one `_NET_WM_PING` round-trip to `focused` (falling back to the
    /// target toplevel when `focused` is a descendant without ping support).
    fn ping(&mut self, focused: u32, budget: Duration) -> (PingOutcome, Duration);

    /// Sleep for a non-zero `duration` already capped by [`Self::remaining`].
    fn sleep(&mut self, duration: Duration);

    /// Wait up to `budget` for a transiently parked focus to return inside the
    /// target. Returns `true` only when focus is confirmed back inside the
    /// target (returns `false` early if focus moves to another client).
    fn wait_for_focus_return(&mut self, budget: Duration) -> bool;
}

/// Number of consecutive `_NET_WM_PING` barriers required before sending keys.
///
/// A freshly activated window needs two round-trips: toolkits such as GTK4
/// answer `_NET_WM_PING` while translating X11 events into an internal queue
/// before dispatching the `GdkFocusEvent` to `GtkWindow` and `GtkIMContext`,
/// so the first ping guarantees the `FocusIn` was read from the socket and the
/// second guarantees the toolkit completed a full dispatch turn. An already
/// active window needs only one ping to confirm it is responsive and drained.
pub(crate) fn required_pings(already_active: bool) -> usize {
    if already_active {
        1
    } else {
        2
    }
}

/// Post-ping settle pause for a keyboard activation.
///
/// Already-active windows pay no extra settle pause, and unresponsive clients
/// refuse immediately without sleeping.
pub(crate) fn post_ping_settle(already_active: bool, outcome: PingOutcome) -> Duration {
    if already_active {
        return Duration::ZERO;
    }
    match outcome {
        PingOutcome::Confirmed => POST_FOCUS_SETTLE,
        PingOutcome::Unsupported => UNSUPPORTED_FOCUS_SETTLE,
        PingOutcome::Unanswered => Duration::ZERO,
    }
}

/// Cap `remaining` at `cap`.
pub(crate) fn bounded_budget(remaining: Duration, cap: Duration) -> Duration {
    remaining.min(cap)
}

/// Whether `supported` (`_NET_SUPPORTED`) advertises `focused_atom`.
pub(crate) fn wm_advertises_focused_state(supported: &[u32], focused_atom: u32) -> bool {
    focused_atom != 0 && supported.contains(&focused_atom)
}

/// Whether `states` (`_NET_WM_STATE`) includes `focused_atom`.
pub(crate) fn window_has_focused_state(states: &[u32], focused_atom: u32) -> bool {
    focused_atom != 0 && states.contains(&focused_atom)
}

/// Whether a persistent activation (`bring_to_front`) found `target` already
/// active and holding core focus before requesting activation.
pub(crate) fn is_already_active_for_persistent(
    require_active: bool,
    prior: Option<u64>,
    target: u64,
    focused_within: bool,
) -> bool {
    focused_within && (!require_active || prior == Some(target))
}

/// Format a structured `foreground_unavailable` error message for a failed
/// keyboard readiness check.
pub(crate) fn format_readiness_error(
    code: &str,
    xid: u64,
    error: ReadinessError,
    focus_holder: Option<&str>,
    mention_no_input: bool,
) -> String {
    let suffix = if mention_no_input {
        "; no input was sent"
    } else {
        ""
    };
    match error {
        ReadinessError::Unresponsive { elapsed } => format!(
            "{code}: window 0x{xid:x} is the active, focused window, but did not answer \
             _NET_WM_PING within {elapsed:?} to confirm it processed the focus change{suffix}"
        ),
        ReadinessError::DeadlineElapsed => format!(
            "{code}: window 0x{xid:x} became the active, focused window, but the activation \
             deadline elapsed before its readiness for keyboard input could be confirmed{suffix}"
        ),
        ReadinessError::FocusLost => {
            let holder = focus_holder.unwrap_or("unknown");
            format!(
                "{code}: window 0x{xid:x} lost active focus while waiting for it to process the \
                 focus change (input focus: {holder}){suffix}"
            )
        }
    }
}

/// Confirm that an X11 window that holds server-side focus has processed the
/// focus transition and is ready to receive keyboard input.
pub(crate) fn ensure_keyboard_ready(
    host: &mut impl ReadinessHost,
    already_active: bool,
) -> Result<(), ReadinessError> {
    let mut active_before_call = already_active;
    for attempt in 0..MAX_READINESS_ATTEMPTS {
        let can_retry = attempt + 1 < MAX_READINESS_ATTEMPTS;
        let state_budget = bounded_budget(host.remaining(), FOCUSED_STATE_WAIT);
        if !state_budget.is_zero() {
            host.wait_focused_state(state_budget);
        }

        let initial_focused = match host.check_focus() {
            FocusCheck::Held(window) => window,
            FocusCheck::Parked if can_retry => {
                let wait = host.remaining();
                if wait.is_zero() || !host.wait_for_focus_return(wait) {
                    return Err(ReadinessError::FocusLost);
                }
                active_before_call = false;
                continue;
            }
            FocusCheck::Parked | FocusCheck::Lost => return Err(ReadinessError::FocusLost),
        };

        let pings = required_pings(active_before_call);
        let mut last_outcome = PingOutcome::Confirmed;
        for _ in 0..pings {
            let ping_budget = bounded_budget(host.remaining(), CLIENT_PING_TIMEOUT);
            if ping_budget.is_zero() {
                return Err(ReadinessError::DeadlineElapsed);
            }
            let (outcome, elapsed) = host.ping(initial_focused, ping_budget);
            last_outcome = outcome;
            match outcome {
                PingOutcome::Confirmed => {}
                PingOutcome::Unsupported => break,
                PingOutcome::Unanswered => {
                    return Err(ReadinessError::Unresponsive { elapsed });
                }
            }
        }

        let settle = post_ping_settle(active_before_call, last_outcome);
        if !settle.is_zero() {
            let wait = bounded_budget(host.remaining(), settle);
            if wait.is_zero() {
                return Err(ReadinessError::DeadlineElapsed);
            }
            host.sleep(wait);
        }

        match host.check_focus() {
            FocusCheck::Held(now) if now == initial_focused || !can_retry => return Ok(()),
            FocusCheck::Held(_) => {
                // Focus moved to a different window inside the target (for
                // example, WM_TAKE_FOCUS focused a descendant or embedded
                // plug). Sync once with the new focus window before typing.
                active_before_call = false;
            }
            FocusCheck::Parked if can_retry => {
                let wait = host.remaining();
                if wait.is_zero() || !host.wait_for_focus_return(wait) {
                    return Err(ReadinessError::FocusLost);
                }
                active_before_call = false;
            }
            FocusCheck::Parked | FocusCheck::Lost => return Err(ReadinessError::FocusLost),
        }
    }
    Err(ReadinessError::FocusLost)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    struct FakeHost {
        remaining: Duration,
        state_wait_cost: Duration,
        state_wait_budgets: Vec<Duration>,
        focus_reads: VecDeque<FocusCheck>,
        ping_results: VecDeque<(PingOutcome, Duration)>,
        ping_calls: Vec<(u32, Duration)>,
        sleeps: Vec<Duration>,
        return_results: VecDeque<(bool, Duration)>,
        return_calls: Vec<Duration>,
    }

    impl FakeHost {
        fn new(remaining: Duration) -> Self {
            Self {
                remaining,
                state_wait_cost: Duration::ZERO,
                state_wait_budgets: Vec::new(),
                focus_reads: VecDeque::new(),
                ping_results: VecDeque::new(),
                ping_calls: Vec::new(),
                sleeps: Vec::new(),
                return_results: VecDeque::new(),
                return_calls: Vec::new(),
            }
        }
    }

    impl ReadinessHost for FakeHost {
        fn remaining(&mut self) -> Duration {
            self.remaining
        }

        fn wait_focused_state(&mut self, budget: Duration) {
            self.state_wait_budgets.push(budget);
            let cost = self.state_wait_cost.min(budget);
            self.remaining = self.remaining.saturating_sub(cost);
        }

        fn check_focus(&mut self) -> FocusCheck {
            self.focus_reads
                .pop_front()
                .expect("unexpected check_focus call")
        }

        fn ping(&mut self, focused: u32, budget: Duration) -> (PingOutcome, Duration) {
            self.ping_calls.push((focused, budget));
            let (outcome, cost) = self.ping_results.pop_front().expect("unexpected ping call");
            self.remaining = self.remaining.saturating_sub(cost);
            (outcome, cost)
        }

        fn sleep(&mut self, duration: Duration) {
            self.sleeps.push(duration);
            self.remaining = self.remaining.saturating_sub(duration);
        }

        fn wait_for_focus_return(&mut self, budget: Duration) -> bool {
            self.return_calls.push(budget);
            let (returned, cost) = self
                .return_results
                .pop_front()
                .expect("unexpected wait_for_focus_return call");
            self.remaining = self.remaining.saturating_sub(cost);
            returned
        }
    }

    #[test]
    fn freshly_activated_ping_client_runs_two_barriers_and_settle() {
        let mut host = FakeHost::new(Duration::from_millis(1500));
        host.focus_reads = VecDeque::from([FocusCheck::Held(0x100), FocusCheck::Held(0x100)]);
        host.ping_results = VecDeque::from([
            (PingOutcome::Confirmed, Duration::from_millis(4)),
            (PingOutcome::Confirmed, Duration::from_millis(2)),
        ]);

        assert_eq!(ensure_keyboard_ready(&mut host, false), Ok(()));
        assert_eq!(host.state_wait_budgets, vec![FOCUSED_STATE_WAIT]);
        assert_eq!(host.ping_calls.len(), 2);
        assert_eq!(host.ping_calls[0].0, 0x100);
        assert_eq!(host.ping_calls[0].1, CLIENT_PING_TIMEOUT);
        assert_eq!(host.ping_calls[1].0, 0x100);
        assert_eq!(host.ping_calls[1].1, CLIENT_PING_TIMEOUT);
        assert_eq!(host.sleeps, vec![POST_FOCUS_SETTLE]);
    }

    #[test]
    fn already_active_ping_client_runs_one_barrier_without_settle() {
        let mut host = FakeHost::new(Duration::from_millis(1500));
        host.focus_reads = VecDeque::from([FocusCheck::Held(0x200), FocusCheck::Held(0x200)]);
        host.ping_results = VecDeque::from([(PingOutcome::Confirmed, Duration::from_millis(1))]);

        assert_eq!(ensure_keyboard_ready(&mut host, true), Ok(()));
        assert_eq!(host.ping_calls.len(), 1);
        assert!(host.sleeps.is_empty());
    }

    #[test]
    fn unsupported_client_falls_back_to_settle_only_when_newly_activated() {
        let mut fresh = FakeHost::new(Duration::from_millis(1500));
        fresh.focus_reads = VecDeque::from([FocusCheck::Held(0x300), FocusCheck::Held(0x300)]);
        fresh.ping_results = VecDeque::from([(PingOutcome::Unsupported, Duration::from_millis(1))]);
        assert_eq!(ensure_keyboard_ready(&mut fresh, false), Ok(()));
        assert_eq!(fresh.ping_calls.len(), 1);
        assert_eq!(fresh.sleeps, vec![UNSUPPORTED_FOCUS_SETTLE]);

        let mut active = FakeHost::new(Duration::from_millis(1500));
        active.focus_reads = VecDeque::from([FocusCheck::Held(0x300), FocusCheck::Held(0x300)]);
        active.ping_results =
            VecDeque::from([(PingOutcome::Unsupported, Duration::from_millis(1))]);
        assert_eq!(ensure_keyboard_ready(&mut active, true), Ok(()));
        assert_eq!(active.ping_calls.len(), 1);
        assert!(active.sleeps.is_empty());
    }

    #[test]
    fn unresponsive_client_refuses_immediately_without_sleeping() {
        let mut host = FakeHost::new(Duration::from_millis(1500));
        host.focus_reads = VecDeque::from([FocusCheck::Held(0x400)]);
        host.ping_results = VecDeque::from([(PingOutcome::Unanswered, Duration::from_secs(1))]);

        assert_eq!(
            ensure_keyboard_ready(&mut host, false),
            Err(ReadinessError::Unresponsive {
                elapsed: Duration::from_secs(1),
            })
        );
        assert_eq!(host.ping_calls.len(), 1);
        assert!(host.sleeps.is_empty());
    }

    #[test]
    fn unanswered_second_ping_also_refuses_without_sleeping() {
        let mut host = FakeHost::new(Duration::from_millis(1500));
        host.focus_reads = VecDeque::from([FocusCheck::Held(0x401)]);
        host.ping_results = VecDeque::from([
            (PingOutcome::Confirmed, Duration::from_millis(3)),
            (PingOutcome::Unanswered, Duration::from_millis(900)),
        ]);

        assert_eq!(
            ensure_keyboard_ready(&mut host, false),
            Err(ReadinessError::Unresponsive {
                elapsed: Duration::from_millis(900),
            })
        );
        assert_eq!(host.ping_calls.len(), 2);
        assert!(host.sleeps.is_empty());
    }

    #[test]
    fn zero_remaining_before_ping_or_settle_reports_deadline_elapsed() {
        let mut host = FakeHost::new(Duration::ZERO);
        host.focus_reads = VecDeque::from([FocusCheck::Held(0x500)]);
        assert_eq!(
            ensure_keyboard_ready(&mut host, false),
            Err(ReadinessError::DeadlineElapsed)
        );
        assert!(host.state_wait_budgets.is_empty());
        assert!(host.ping_calls.is_empty());

        let mut drained = FakeHost::new(Duration::from_millis(10));
        drained.focus_reads = VecDeque::from([FocusCheck::Held(0x500)]);
        drained.ping_results =
            VecDeque::from([(PingOutcome::Unsupported, Duration::from_millis(10))]);
        assert_eq!(
            ensure_keyboard_ready(&mut drained, false),
            Err(ReadinessError::DeadlineElapsed)
        );
        assert!(drained.sleeps.is_empty());
    }

    #[test]
    fn ping_and_settle_budgets_clamp_to_remaining_deadline() {
        let mut host = FakeHost::new(Duration::from_millis(30));
        host.focus_reads = VecDeque::from([FocusCheck::Held(0x600), FocusCheck::Held(0x600)]);
        host.ping_results = VecDeque::from([(PingOutcome::Unsupported, Duration::from_millis(10))]);

        assert_eq!(ensure_keyboard_ready(&mut host, false), Ok(()));
        assert_eq!(host.state_wait_budgets, vec![Duration::from_millis(30)]);
        assert_eq!(host.ping_calls, vec![(0x600, Duration::from_millis(30))]);
        assert_eq!(host.sleeps, vec![Duration::from_millis(20)]);
    }

    #[test]
    fn focus_lost_to_another_client_refuses_without_waiting() {
        let mut host = FakeHost::new(Duration::from_millis(1500));
        host.focus_reads = VecDeque::from([FocusCheck::Held(0x700), FocusCheck::Lost]);
        host.ping_results = VecDeque::from([(PingOutcome::Confirmed, Duration::from_millis(2))]);

        assert_eq!(
            ensure_keyboard_ready(&mut host, true),
            Err(ReadinessError::FocusLost)
        );
        assert!(host.return_calls.is_empty());
    }

    #[test]
    fn transiently_parked_focus_retries_once_and_resyncs() {
        let mut host = FakeHost::new(Duration::from_millis(1500));
        host.focus_reads = VecDeque::from([
            FocusCheck::Held(0x800),
            FocusCheck::Parked,
            FocusCheck::Held(0x800),
            FocusCheck::Held(0x800),
        ]);
        host.ping_results = VecDeque::from([
            (PingOutcome::Confirmed, Duration::from_millis(2)),
            (PingOutcome::Confirmed, Duration::from_millis(2)),
            (PingOutcome::Confirmed, Duration::from_millis(2)),
        ]);
        host.return_results = VecDeque::from([(true, Duration::from_millis(15))]);

        assert_eq!(ensure_keyboard_ready(&mut host, true), Ok(()));
        assert_eq!(host.return_calls.len(), 1);
        // Attempt 0 ran 1 ping (already_active), parked, returned, then attempt
        // 1 ran the full 2 pings + settle because focus transitioned again.
        assert_eq!(host.ping_calls.len(), 3);
        assert_eq!(host.sleeps, vec![POST_FOCUS_SETTLE]);
    }

    #[test]
    fn permanently_parked_focus_refuses_after_retry_or_wait_failure() {
        let mut failed_wait = FakeHost::new(Duration::from_millis(500));
        failed_wait.focus_reads = VecDeque::from([FocusCheck::Parked]);
        failed_wait.return_results = VecDeque::from([(false, Duration::from_millis(100))]);
        assert_eq!(
            ensure_keyboard_ready(&mut failed_wait, false),
            Err(ReadinessError::FocusLost)
        );

        let mut still_parked = FakeHost::new(Duration::from_millis(1500));
        still_parked.focus_reads = VecDeque::from([FocusCheck::Parked, FocusCheck::Parked]);
        still_parked.return_results = VecDeque::from([(true, Duration::from_millis(10))]);
        assert_eq!(
            ensure_keyboard_ready(&mut still_parked, false),
            Err(ReadinessError::FocusLost)
        );
    }

    #[test]
    fn focus_moving_to_descendant_window_resyncs_new_window_once() {
        let mut host = FakeHost::new(Duration::from_millis(1500));
        host.focus_reads = VecDeque::from([
            FocusCheck::Held(0x900),
            FocusCheck::Held(0x901),
            FocusCheck::Held(0x901),
            FocusCheck::Held(0x902),
        ]);
        host.ping_results = VecDeque::from([
            (PingOutcome::Confirmed, Duration::from_millis(1)),
            (PingOutcome::Confirmed, Duration::from_millis(1)),
            (PingOutcome::Confirmed, Duration::from_millis(1)),
        ]);

        assert_eq!(ensure_keyboard_ready(&mut host, true), Ok(()));
        let targets: Vec<u32> = host.ping_calls.iter().map(|(w, _)| *w).collect();
        assert_eq!(targets, vec![0x900, 0x901, 0x901]);
    }

    #[test]
    fn atom_and_persistent_helpers_handle_boundaries() {
        assert!(!wm_advertises_focused_state(&[1, 2, 3], 0));
        assert!(!wm_advertises_focused_state(&[1, 2, 3], 4));
        assert!(wm_advertises_focused_state(&[1, 2, 3], 2));

        assert!(!window_has_focused_state(&[10, 20], 0));
        assert!(!window_has_focused_state(&[10, 20], 30));
        assert!(window_has_focused_state(&[10, 20], 20));

        assert!(is_already_active_for_persistent(true, Some(7), 7, true));
        assert!(!is_already_active_for_persistent(true, Some(7), 7, false));
        assert!(!is_already_active_for_persistent(true, Some(8), 7, true));
        assert!(!is_already_active_for_persistent(true, None, 7, true));
        assert!(is_already_active_for_persistent(false, None, 7, true));
        assert!(!is_already_active_for_persistent(false, None, 7, false));
    }

    #[test]
    fn readiness_error_messages_carry_code_and_context() {
        let unresponsive = format_readiness_error(
            "foreground_unavailable",
            0x42,
            ReadinessError::Unresponsive {
                elapsed: Duration::from_millis(250),
            },
            None,
            true,
        );
        assert!(unresponsive.starts_with("foreground_unavailable:"));
        assert!(unresponsive.contains("0x42"));
        assert!(unresponsive.contains("_NET_WM_PING"));
        assert!(unresponsive.ends_with("; no input was sent"));

        let elapsed = format_readiness_error(
            "foreground_unavailable",
            0x42,
            ReadinessError::DeadlineElapsed,
            None,
            false,
        );
        assert!(elapsed.contains("deadline elapsed"));
        assert!(!elapsed.contains("no input was sent"));

        let lost = format_readiness_error(
            "foreground_unavailable",
            0x42,
            ReadinessError::FocusLost,
            Some("0x99 (Other)"),
            true,
        );
        assert!(lost.contains("0x99 (Other)"));
        assert!(lost.ends_with("; no input was sent"));
    }
}
