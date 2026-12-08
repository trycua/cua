// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Defer a background action that would flash a window until the user is idle.
//!
//! Some background actions cannot avoid showing the target's window above the
//! user's for a frame or two (macOS: a SwiftUI `Menu` pressed in an app that
//! sits behind another app's window). That is acceptable only when it cannot
//! interrupt the user. So the action first waits, for a short bounded time,
//! until the user has stopped using the mouse and keyboard, and goes ahead
//! then. It is never refused for that: if the user is still busy when the
//! bound ends, the call returns the retryable `user_busy` result and sends
//! nothing, and the agent tries again.
//!
//! This module holds the platform-neutral part: the thresholds, the decision,
//! the bounded wait and the result. The adapter only reads the user's input
//! state ([`Activity`]) from its OS. Events the driver itself posts are not the
//! user's; whether an adapter's reading excludes them is the adapter's
//! contract (macOS: events posted to a pid do not move the HID system state).

use std::time::{Duration, Instant};

use serde_json::json;

use crate::protocol::ToolResult;

/// The code of the result returned when the user stayed busy for the whole
/// wait. It is retryable: nothing was sent and nothing changed.
pub const USER_BUSY_CODE: &str = "user_busy";

/// How long the user must have been without input before a flash may happen.
/// One second is the repo's existing "the user may have just done this"
/// window (`USER_SWITCH_WINDOW_S` in the macOS focus arbiter), it is longer
/// than the pause between keystrokes of ordinary typing (well under a second)
/// and than the gap inside a double click, and it matches AppKit's
/// type-select interval.
pub const IDLE_THRESHOLD: Duration = Duration::from_secs(1);

/// How long a call waits for the user to go idle. It covers a drag or a burst
/// of typing (a few seconds) without holding the target's per-process lease
/// for long, and it stays under the 12 s an input call waits for the desktop
/// lane (`STALE_LANE_WAIT`), so a call never outlasts the budget of the call
/// behind it. A user still busy after it is told so and the agent retries.
pub const WAIT_BOUND: Duration = Duration::from_secs(5);

/// How often the wait re-reads the user's input state.
pub const POLL: Duration = Duration::from_millis(50);

/// What an adapter reads of the user's input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Activity {
    /// A mouse button is physically down (a drag or a long press in progress).
    pub button_held: bool,
    /// Time since the most recent real input event (button, key, modifier,
    /// scroll), or `None` when the OS reports none.
    pub since_last_input: Option<Duration>,
}

impl Activity {
    pub const IDLE: Self = Self {
        button_held: false,
        since_last_input: None,
    };
}

/// The thresholds in force. [`Policy::DEFAULT`] is what ships; the type exists
/// so the wait can be exercised with short durations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub idle_threshold: Duration,
    pub bound: Duration,
    pub poll: Duration,
}

impl Policy {
    pub const DEFAULT: Self = Self {
        idle_threshold: IDLE_THRESHOLD,
        bound: WAIT_BOUND,
        poll: POLL,
    };
}

/// What to do next, given one reading and how long the call has waited.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// The user is idle: do the action now.
    Proceed,
    /// The user is busy and the bound has not passed: read again later.
    Wait,
    /// The user is still busy at the end of the bound: return `user_busy`.
    GiveUp,
}

/// The whole decision, with no clock and no OS in it.
pub fn decide(activity: Activity, waited: Duration, policy: &Policy) -> Step {
    let busy = activity.button_held
        || activity
            .since_last_input
            .is_some_and(|since| since < policy.idle_threshold);
    match (busy, waited >= policy.bound) {
        (false, _) => Step::Proceed,
        (true, false) => Step::Wait,
        (true, true) => Step::GiveUp,
    }
}

/// How a wait ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The user was idle (immediately, or after `waited`).
    Idle { waited: Duration },
    /// The user was still busy after `waited`.
    Busy { waited: Duration },
}

/// Read the user's input until it is idle or the bound passes. Blocking: call
/// it from a blocking thread. `probe` reads the OS; it is called at least once.
pub fn wait_until_idle(policy: &Policy, mut probe: impl FnMut() -> Activity) -> Outcome {
    let started = Instant::now();
    loop {
        let waited = started.elapsed();
        match decide(probe(), waited, policy) {
            Step::Proceed => return Outcome::Idle { waited },
            Step::GiveUp => return Outcome::Busy { waited },
            Step::Wait => std::thread::sleep(policy.poll),
        }
    }
}

/// The retryable result for a user who stayed busy. `doing` names the action
/// ("pressing [2] AXMenuButton \"Create\"").
pub fn busy_result(doing: &str, waited: Duration, policy: &Policy) -> ToolResult {
    let suggestion = "Retry the same action; if the user is still busy, do other work first.";
    ToolResult::error(format!(
        "Not done: the user was still using the mouse or keyboard after {:.1} s, and {doing} would \
         flash a window over theirs, so nothing was sent. This is temporary. {suggestion}",
        waited.as_secs_f64()
    ))
    .with_structured(json!({
        "code": USER_BUSY_CODE,
        "effect": "refused",
        "retryable": true,
        "waited_ms": waited.as_millis() as u64,
        "idle_threshold_ms": policy.idle_threshold.as_millis() as u64,
        "suggestion": suggestion,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    const P: Policy = Policy::DEFAULT;

    fn since(ms: u64) -> Activity {
        Activity {
            button_held: false,
            since_last_input: Some(Duration::from_millis(ms)),
        }
    }

    #[test]
    fn a_held_button_is_busy_however_old_the_last_event_is() {
        let held = Activity {
            button_held: true,
            since_last_input: Some(Duration::from_secs(60)),
        };
        assert_eq!(decide(held, Duration::ZERO, &P), Step::Wait);
        assert_eq!(decide(held, P.bound, &P), Step::GiveUp);
    }

    #[test]
    fn input_younger_than_the_threshold_is_busy_and_older_is_idle() {
        assert_eq!(decide(since(999), Duration::ZERO, &P), Step::Wait);
        assert_eq!(decide(since(1000), Duration::ZERO, &P), Step::Proceed);
        assert_eq!(decide(Activity::IDLE, Duration::ZERO, &P), Step::Proceed);
    }

    #[test]
    fn the_bound_gives_up_only_while_the_user_is_busy() {
        let just_inside = P.bound - Duration::from_millis(1);
        assert_eq!(decide(since(0), just_inside, &P), Step::Wait);
        assert_eq!(decide(since(0), P.bound, &P), Step::GiveUp);
        // An idle user proceeds even after the bound: never refuse an idle user.
        assert_eq!(decide(since(5_000), P.bound * 2, &P), Step::Proceed);
    }

    #[test]
    fn the_shipped_thresholds_are_the_evidenced_ones() {
        assert_eq!(IDLE_THRESHOLD, Duration::from_secs(1));
        assert_eq!(WAIT_BOUND, Duration::from_secs(5));
        assert!(WAIT_BOUND > IDLE_THRESHOLD);
    }

    fn quick() -> Policy {
        Policy {
            idle_threshold: Duration::from_millis(20),
            bound: Duration::from_millis(200),
            poll: Duration::from_millis(5),
        }
    }

    #[test]
    fn an_idle_user_is_not_delayed() {
        let mut reads = 0;
        let outcome = wait_until_idle(&quick(), || {
            reads += 1;
            Activity::IDLE
        });
        assert_eq!(reads, 1);
        assert!(matches!(outcome, Outcome::Idle { waited } if waited < Duration::from_millis(50)));
    }

    #[test]
    fn the_wait_proceeds_once_the_user_goes_idle() {
        let mut reads = 0;
        let outcome = wait_until_idle(&quick(), || {
            reads += 1;
            if reads < 4 {
                Activity {
                    button_held: true,
                    since_last_input: None,
                }
            } else {
                Activity::IDLE
            }
        });
        assert_eq!(reads, 4);
        assert!(matches!(outcome, Outcome::Idle { waited } if waited >= Duration::from_millis(10)));
    }

    #[test]
    fn a_user_who_stays_busy_ends_the_wait_at_the_bound() {
        let busy = Activity {
            button_held: true,
            since_last_input: None,
        };
        let Outcome::Busy { waited } = wait_until_idle(&quick(), || busy) else {
            panic!("a held button must not become idle");
        };
        assert!(waited >= quick().bound, "{waited:?}");
        assert!(
            waited < quick().bound + Duration::from_millis(150),
            "{waited:?}"
        );
    }

    #[test]
    fn the_busy_result_is_the_distinct_retryable_code() {
        let result = busy_result("pressing it", Duration::from_millis(5012), &P);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.expect("structured");
        assert_eq!(data["code"], "user_busy");
        assert_eq!(data["retryable"], true);
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["waited_ms"], 5012);
        assert_eq!(data["idle_threshold_ms"], 1000);
        assert_ne!(data["code"], "background_unavailable");
        assert_ne!(data["code"], "input_busy");
    }
}
