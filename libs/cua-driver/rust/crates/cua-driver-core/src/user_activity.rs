// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Defer an action that would take the screen from the user until the user is idle.
//!
//! Some actions cannot avoid showing the target's window above the user's for
//! a frame or two (macOS: a SwiftUI `Menu` pressed in an app that sits behind
//! another app's window), and some take it for longer: a foreground delivery
//! fronts the target and moves keyboard focus, a desktop-scope or foreground
//! pixel action moves the real pointer. That is acceptable only when it cannot
//! interrupt the user. So the action first waits, for a short bounded time,
//! until the user has stopped using the mouse and keyboard, reads the input
//! state once more right before acting, and goes ahead then. It is never refused for that: if the user is still busy when the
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

/// How long the user must have been without a button, key, modifier or
/// scroll event before a flash may happen. Three seconds, not one: the repo's
/// own "the user may have just done this" window (`USER_SWITCH_WINDOW_S`, 1 s)
/// is enough to tell that a hand is on the keyboard, but a typist composing a
/// sentence pauses longer than a second between bursts, and a flash then lands
/// in the middle of the sentence. Three seconds is also the span chat apps use
/// to decide that someone has stopped typing (a convention, not something
/// measured here). The no-model gesture control keeps its user "mid-gesture"
/// for 3 s after the last key, and a single idle check at one second let the
/// press through while that user was still in the gesture.
pub const IDLE_THRESHOLD: Duration = Duration::from_secs(3);

/// How long the pointer must have been still. A pointer that has just moved
/// means a hand on the mouse, and typing or a click usually follows it; ordinary
/// pointer motion is not a gesture to wait out for seconds, so this is much
/// shorter than [`IDLE_THRESHOLD`].
pub const POINTER_THRESHOLD: Duration = Duration::from_millis(500);

/// How long after the last mouse button event (press, release or drag sample)
/// the user counts as still using the mouse, for the actions that take the
/// foreground or the pointer ([`Policy::ACTION`]). A held button is busy for as
/// long as it is held, so a user who is dragging is busy until the button comes
/// up, plus this. It is the pointer threshold: a click or a drop ends a gesture
/// the way a pointer at rest does, unlike a keystroke, after which the next one
/// is usually under three seconds away. The menu-raise policy ([`Policy::DEFAULT`])
/// keeps buttons at [`IDLE_THRESHOLD`], as shipped.
pub const BUTTON_RELEASE_THRESHOLD: Duration = Duration::from_millis(500);

// The thresholds in one place, by what the user is doing:
//
//
// | the user | busy until | where |
// |---|---|---|
// | holds a mouse button (drag, long press) | the button is up, plus [`BUTTON_RELEASE_THRESHOLD`] | [`Policy::ACTION`] |
// | types (key, modifier) or scrolls | [`IDLE_THRESHOLD`] after the last event | both |
// | moves the pointer | [`POINTER_THRESHOLD`] after the last motion | both |
// | clicks (button down/up, no drag) | [`BUTTON_RELEASE_THRESHOLD`] after, [`IDLE_THRESHOLD`] for a menu raise | see above |
//
// The residual race, kept honest: the check reads the user's input right
// before the first thing the action does, and again [`SETTLE`] later when the
// user was active recently. A user who reaches for the mouse or keyboard in
// the milliseconds between that reading and the action's own events is not
// seen; the action itself is short (tens of milliseconds for a click, a
// fronted window for a typed text), and no check of this kind can be tighter
// than the input sampling it reads.

/// After the first idle reading, wait this long and read again right before the
/// press. A user who starts to type or reach for the mouse in that moment is
/// caught by the second reading instead of by the flash.
pub const SETTLE: Duration = Duration::from_millis(150);

/// How long a call waits for the user to go idle: a typing burst of a few
/// seconds plus [`IDLE_THRESHOLD`] fits, and it stays under the 12 s an input
/// call waits for the desktop lane (`STALE_LANE_WAIT`), so a call never
/// outlasts the budget of the call behind it. A user still busy after it is
/// told so and the agent retries.
pub const WAIT_BOUND: Duration = Duration::from_secs(8);

/// How often the wait re-reads the user's input state.
pub const POLL: Duration = Duration::from_millis(50);

/// What an adapter reads of the user's input.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Activity {
    /// A mouse button is physically down (a drag or a long press in progress).
    pub button_held: bool,
    /// Time since the most recent real key, modifier or scroll event, or `None`
    /// when the OS reports none.
    pub since_last_input: Option<Duration>,
    /// Time since the most recent real mouse button event (press, release,
    /// drag sample), or `None` when the OS reports none.
    pub since_button: Option<Duration>,
    /// Time since the pointer last moved, or `None` when the OS reports none.
    pub since_pointer_motion: Option<Duration>,
}

impl Activity {
    pub const IDLE: Self = Self {
        button_held: false,
        since_last_input: None,
        since_button: None,
        since_pointer_motion: None,
    };
}

/// The thresholds in force. [`Policy::DEFAULT`] is what ships; the type exists
/// so the wait can be exercised with short durations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Policy {
    pub idle_threshold: Duration,
    /// After a button event; see [`BUTTON_RELEASE_THRESHOLD`].
    pub button_threshold: Duration,
    pub pointer_threshold: Duration,
    pub settle: Duration,
    pub bound: Duration,
    pub poll: Duration,
}

impl Policy {
    /// A flash of the target's window (the menu raise): buttons count like keys.
    pub const DEFAULT: Self = Self {
        idle_threshold: IDLE_THRESHOLD,
        button_threshold: IDLE_THRESHOLD,
        pointer_threshold: POINTER_THRESHOLD,
        settle: SETTLE,
        bound: WAIT_BOUND,
        poll: POLL,
    };

    /// An action that takes the foreground or moves the real pointer: a drag
    /// ends half a second after the button comes up.
    pub const ACTION: Self = Self {
        button_threshold: BUTTON_RELEASE_THRESHOLD,
        ..Self::DEFAULT
    };

    /// Whether the user looks recently active enough that a second reading
    /// [`Self::settle`] later is worth its delay: any signal younger than twice
    /// its threshold. A user idle for longer is read once, so an idle user
    /// adds no latency.
    fn recently_active(&self, a: Activity) -> bool {
        a.button_held
            || a.since_last_input
                .is_some_and(|d| d < self.idle_threshold * 2)
            || a.since_button
                .is_some_and(|d| d < self.button_threshold * 2)
            || a.since_pointer_motion
                .is_some_and(|d| d < self.pointer_threshold * 2)
    }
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
            .is_some_and(|since| since < policy.idle_threshold)
        || activity
            .since_button
            .is_some_and(|since| since < policy.button_threshold)
        || activity
            .since_pointer_motion
            .is_some_and(|since| since < policy.pointer_threshold);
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
/// it from a blocking thread. `probe` reads the OS; it is called at least twice
/// on the way to `Idle`: once to find the user idle and once more
/// [`Policy::settle`] later, right before the caller acts, so a user who starts
/// in between is seen.
pub fn wait_until_idle(policy: &Policy, mut probe: impl FnMut() -> Activity) -> Outcome {
    let started = Instant::now();
    loop {
        let waited = started.elapsed();
        let reading = probe();
        match decide(reading, waited, policy) {
            Step::GiveUp => return Outcome::Busy { waited },
            Step::Wait => std::thread::sleep(policy.poll),
            Step::Proceed => {
                if !policy.recently_active(reading) {
                    // Idle for a long time: nothing to settle, no added latency.
                    return Outcome::Idle { waited };
                }
                std::thread::sleep(policy.settle);
                let waited = started.elapsed();
                match decide(probe(), waited, policy) {
                    Step::Proceed => return Outcome::Idle { waited },
                    Step::GiveUp => return Outcome::Busy { waited },
                    Step::Wait => std::thread::sleep(policy.poll),
                }
            }
        }
    }
}

/// The retryable result for a user who stayed busy. `doing` names the action
/// ("pressing [2] AXMenuButton \"Create\""). The menu raise's wording.
pub fn busy_result(doing: &str, waited: Duration, policy: &Policy) -> ToolResult {
    busy_result_for(doing, "flash a window over theirs", waited, policy)
}

/// [`busy_result`] with what the action would do to the user: `consequence`
/// completes "`doing` would ..." ("bring that window to the front and take the
/// keyboard", "move the real pointer").
pub fn busy_result_for(
    doing: &str,
    consequence: &str,
    waited: Duration,
    policy: &Policy,
) -> ToolResult {
    let suggestion = "Retry the same action; if the user is still busy, do other work first.";
    ToolResult::error(format!(
        "Not done: the user was still using the mouse or keyboard after {:.1} s, and {doing} would \
         {consequence}, so nothing was sent. This is temporary. {suggestion}",
        waited.as_secs_f64()
    ))
    .with_structured(json!({
        "code": USER_BUSY_CODE,
        "effect": "refused",
        "retryable": true,
        "waited_ms": waited.as_millis() as u64,
        "idle_threshold_ms": policy.idle_threshold.as_millis() as u64,
        "button_threshold_ms": policy.button_threshold.as_millis() as u64,
        "pointer_threshold_ms": policy.pointer_threshold.as_millis() as u64,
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
            since_button: None,
            since_pointer_motion: None,
        }
    }

    fn button(ms: u64) -> Activity {
        Activity {
            since_button: Some(Duration::from_millis(ms)),
            ..Activity::IDLE
        }
    }

    fn pointer(ms: u64) -> Activity {
        Activity {
            since_pointer_motion: Some(Duration::from_millis(ms)),
            ..Activity::IDLE
        }
    }

    #[test]
    fn a_held_button_is_busy_however_old_the_last_event_is() {
        let held = Activity {
            button_held: true,
            since_last_input: Some(Duration::from_secs(60)),
            since_button: Some(Duration::from_secs(60)),
            since_pointer_motion: None,
        };
        assert_eq!(decide(held, Duration::ZERO, &P), Step::Wait);
        assert_eq!(decide(held, P.bound, &P), Step::GiveUp);
    }

    #[test]
    fn input_younger_than_the_threshold_is_busy_and_older_is_idle() {
        assert_eq!(decide(since(2999), Duration::ZERO, &P), Step::Wait);
        assert_eq!(decide(since(3000), Duration::ZERO, &P), Step::Proceed);
        assert_eq!(decide(Activity::IDLE, Duration::ZERO, &P), Step::Proceed);
    }

    #[test]
    fn a_pointer_that_just_moved_is_busy_for_a_shorter_time_than_a_key() {
        assert_eq!(decide(pointer(499), Duration::ZERO, &P), Step::Wait);
        assert_eq!(decide(pointer(500), Duration::ZERO, &P), Step::Proceed);
        // Motion 1 s ago is not a reason to wait, though a key 1 s ago is.
        assert_eq!(decide(pointer(1000), Duration::ZERO, &P), Step::Proceed);
        assert_eq!(decide(since(1000), Duration::ZERO, &P), Step::Wait);
    }

    #[test]
    fn a_dragging_user_is_busy_until_the_button_is_up_and_half_a_second_after() {
        let a = Policy::ACTION;
        let held = Activity {
            button_held: true,
            since_button: Some(Duration::ZERO),
            ..Activity::IDLE
        };
        assert_eq!(decide(held, Duration::ZERO, &a), Step::Wait);
        // Released 499 ms ago: still busy; 500 ms: the drag is over.
        assert_eq!(decide(button(499), Duration::ZERO, &a), Step::Wait);
        assert_eq!(decide(button(500), Duration::ZERO, &a), Step::Proceed);
        // Typing is a longer gesture than a click.
        assert_eq!(decide(since(2999), Duration::ZERO, &a), Step::Wait);
        // The menu raise keeps its shipped three seconds after a button event.
        assert_eq!(decide(button(2999), Duration::ZERO, &P), Step::Wait);
        assert_eq!(decide(button(3000), Duration::ZERO, &P), Step::Proceed);
    }

    #[test]
    fn the_bound_gives_up_only_while_the_user_is_busy() {
        let just_inside = P.bound - Duration::from_millis(1);
        assert_eq!(decide(since(0), just_inside, &P), Step::Wait);
        assert_eq!(decide(since(0), P.bound, &P), Step::GiveUp);
        // An idle user proceeds even after the bound: never refuse an idle user.
        assert_eq!(decide(since(60_000), P.bound * 2, &P), Step::Proceed);
    }

    #[test]
    fn the_shipped_thresholds_are_the_evidenced_ones() {
        assert_eq!(IDLE_THRESHOLD, Duration::from_secs(3));
        assert_eq!(POINTER_THRESHOLD, Duration::from_millis(500));
        assert_eq!(SETTLE, Duration::from_millis(150));
        assert_eq!(WAIT_BOUND, Duration::from_secs(8));
        // Room for a burst of typing plus the idle threshold, inside the 12 s
        // an input call waits for the desktop lane.
        assert!(WAIT_BOUND > IDLE_THRESHOLD + SETTLE);
        assert!(WAIT_BOUND < Duration::from_secs(12));
    }

    fn quick() -> Policy {
        Policy {
            idle_threshold: Duration::from_millis(20),
            button_threshold: Duration::from_millis(10),
            pointer_threshold: Duration::from_millis(10),
            settle: Duration::from_millis(15),
            bound: Duration::from_millis(200),
            poll: Duration::from_millis(5),
        }
    }

    fn held() -> Activity {
        Activity {
            button_held: true,
            ..Activity::IDLE
        }
    }

    #[test]
    fn a_user_idle_for_a_long_time_is_read_once_and_adds_no_latency() {
        let mut reads = 0;
        let started = Instant::now();
        let outcome = wait_until_idle(&quick(), || {
            reads += 1;
            Activity::IDLE
        });
        assert_eq!(reads, 1);
        assert!(started.elapsed() < quick().settle);
        assert!(matches!(outcome, Outcome::Idle { .. }));
    }

    #[test]
    fn a_user_who_has_only_just_stopped_is_read_twice_around_the_settle() {
        let mut reads = 0;
        let started = Instant::now();
        // Typed 25 ms ago against a 20 ms threshold: idle, but not for long.
        let outcome = wait_until_idle(&quick(), || {
            reads += 1;
            Activity {
                since_last_input: Some(Duration::from_millis(25)),
                ..Activity::IDLE
            }
        });
        assert_eq!(reads, 2, "the second reading is right before the press");
        assert!(started.elapsed() >= quick().settle);
        assert!(matches!(outcome, Outcome::Idle { waited } if waited >= quick().settle));
    }

    #[test]
    fn a_user_who_starts_during_the_settle_is_caught_by_the_second_reading() {
        let mut reads = 0;
        let outcome = wait_until_idle(&quick(), || {
            reads += 1;
            // Just idle at first, typing by the second reading, idle again later.
            if reads == 2 {
                held()
            } else {
                Activity {
                    since_last_input: Some(Duration::from_millis(25)),
                    ..Activity::IDLE
                }
            }
        });
        assert_eq!(reads, 4, "idle, busy, idle, idle");
        assert!(matches!(outcome, Outcome::Idle { .. }));
    }

    #[test]
    fn the_wait_proceeds_once_the_user_goes_idle() {
        let mut reads = 0;
        let outcome = wait_until_idle(&quick(), || {
            reads += 1;
            if reads < 4 {
                held()
            } else {
                Activity::IDLE
            }
        });
        assert_eq!(reads, 4, "three busy readings, then idle for good");
        assert!(matches!(outcome, Outcome::Idle { waited } if waited >= Duration::from_millis(15)));
    }

    #[test]
    fn a_user_who_stays_busy_ends_the_wait_at_the_bound() {
        let Outcome::Busy { waited } = wait_until_idle(&quick(), held) else {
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
        let result = busy_result("pressing it", Duration::from_millis(8012), &P);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.expect("structured");
        assert_eq!(data["code"], "user_busy");
        assert_eq!(data["retryable"], true);
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["waited_ms"], 8012);
        assert_eq!(data["idle_threshold_ms"], 3000);
        assert_eq!(data["button_threshold_ms"], 3000);
        assert_ne!(data["code"], "background_unavailable");
        assert_ne!(data["code"], "input_busy");
    }
}
