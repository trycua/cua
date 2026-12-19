// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one gate in front of everything the driver does that takes the screen
//! from the user: fronting a window (foreground delivery, `bring_to_front`) and
//! moving the real pointer (desktop-scope click, scroll, drag and move,
//! foreground pixel input).
//!
//! The gate waits, for a bounded time, until the user has stopped using the
//! mouse and keyboard (`cua_driver_core::user_activity`, [`Policy::ACTION`]),
//! and returns the retryable `user_busy` if they have not: the action is
//! deferred, never refused. An idle user pays nothing.
//!
//! Two rules keep it from fighting the driver itself:
//!
//! - **The driver's own HID events are not the user's.** Foreground and
//!   desktop actions post at the HID tap, and the HID system state counts
//!   them, so a second foreground call right after the first would wait out
//!   the idle threshold for the driver's own click. Every HID post is noted
//!   here ([`note_hid_post`]); a reading counts only events newer than the
//!   driver's last post of the same kind, and a user event seen before the
//!   post is remembered, not erased by it.
//! - **A nested action passes.** A foreground turn is gated once, at its start;
//!   the pointer primitives it calls inside do not wait again.
//!
//! Residual race: the gate reads the user's input right before the action's
//! first event and, when the user was active a moment ago, once more
//! [`user_activity::SETTLE`] later. A user who starts between that reading and
//! the action's events is not seen; and a user event inside
//! [`OWN_EVENT_SLACK`] after one of the driver's own posts is read as the
//! driver's. Both are bounded by the length of the action itself.

use std::cell::Cell;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cua_driver_core::protocol::ToolResult;
use cua_driver_core::user_activity::{self, Activity, Outcome, Policy};

/// What the action would take from the user, for the `user_busy` text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Takes {
    /// Fronts a window and moves keyboard focus.
    Window,
    /// Moves the real pointer.
    Pointer,
}

impl Takes {
    fn consequence(self) -> &'static str {
        match self {
            Self::Window => "bring that window to the front and take the keyboard from them",
            Self::Pointer => "move their real pointer",
        }
    }
}

/// The user stayed busy for the whole wait. Carried in an `anyhow::Error`
/// chain and turned into the retryable result by [`tool_result`].
#[derive(Debug)]
pub struct UserBusy {
    doing: String,
    takes: Takes,
    waited: Duration,
}

impl std::fmt::Display for UserBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "user_busy: the user was still using the mouse or keyboard after {:.1} s",
            self.waited.as_secs_f64()
        )
    }
}

impl std::error::Error for UserBusy {}

impl UserBusy {
    pub fn result(&self) -> ToolResult {
        user_activity::busy_result_for(
            &self.doing,
            self.takes.consequence(),
            self.waited,
            &Policy::ACTION,
        )
    }
}

/// The `user_busy` result an error carries, if that is why the action did not
/// run.
pub fn tool_result(error: &anyhow::Error) -> Option<ToolResult> {
    error
        .chain()
        .find_map(|cause| cause.downcast_ref::<UserBusy>())
        .map(UserBusy::result)
}

thread_local! {
    /// This thread is inside a foreground turn that passed the gate.
    static IN_GATED_TURN: Cell<bool> = const { Cell::new(false) };
}

/// Mark the current thread as inside a gated foreground turn (see
/// `skylight::foreground_turn`); the guard clears it.
pub(crate) fn enter_gated_turn() -> GatedTurn {
    let was = IN_GATED_TURN.with(|flag| flag.replace(true));
    GatedTurn { was }
}

pub(crate) struct GatedTurn {
    was: bool,
}

impl Drop for GatedTurn {
    fn drop(&mut self) {
        IN_GATED_TURN.with(|flag| flag.set(self.was));
    }
}

/// Wait until the user is idle, then let the action go ahead; `Err(UserBusy)`
/// when they stay busy for [`user_activity::WAIT_BOUND`]. Blocking: call it
/// from a blocking thread, before the action sends anything.
pub fn await_idle(doing: &str, takes: Takes) -> Result<(), UserBusy> {
    if IN_GATED_TURN.with(Cell::get) {
        return Ok(());
    }
    // Unit tests never read the machine's input; the wait itself is tested
    // through `await_idle_with`.
    #[cfg(test)]
    {
        let _ = (doing, takes);
        Ok(())
    }
    #[cfg(not(test))]
    await_idle_with(doing, takes, &Policy::ACTION, read)
}

fn await_idle_with(
    doing: &str,
    takes: Takes,
    policy: &Policy,
    probe: impl FnMut() -> Activity,
) -> Result<(), UserBusy> {
    match user_activity::wait_until_idle(policy, probe) {
        Outcome::Idle { .. } => Ok(()),
        Outcome::Busy { waited } => Err(UserBusy::new(doing, takes, waited)),
    }
}

impl UserBusy {
    fn new(doing: &str, takes: Takes, waited: Duration) -> Self {
        Self {
            doing: doing.to_owned(),
            takes,
            waited,
        }
    }
}

// ---------------------------------------------------------------------------
// The user's input, without the driver's

/// The kinds of input the gate tells apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// Key down/up and modifier changes.
    Key,
    /// Scroll wheel.
    Scroll,
    /// Mouse button down/up and drag samples.
    Button,
    /// Pointer motion with no button down.
    Motion,
}

impl Kind {
    const ALL: [Self; 4] = [Self::Key, Self::Scroll, Self::Button, Self::Motion];

    fn index(self) -> usize {
        self as usize
    }

    /// The `CGEventType` numbers of the kind.
    fn event_types(self) -> &'static [u32] {
        match self {
            Self::Key => &[10, 11, 12],
            Self::Scroll => &[22],
            Self::Button => &[1, 2, 3, 4, 6, 7, 25, 26, 27],
            Self::Motion => &[5],
        }
    }

    /// The kind of a `CGEventType`, `None` for types the gate ignores.
    pub fn of_event_type(event_type: u32) -> Option<Self> {
        Self::ALL
            .into_iter()
            .find(|kind| kind.event_types().contains(&event_type))
    }
}

/// How far after the driver's own post a later HID event must be to count as
/// something else's: the event timestamp and the driver's clock can disagree
/// by this much.
pub const OWN_EVENT_SLACK: Duration = Duration::from_millis(25);

#[derive(Clone, Copy, Default)]
struct Clock {
    /// When the driver last posted an event of this kind at the HID tap.
    last_own: Option<Instant>,
    /// When the last event NOT posted by the driver was seen.
    last_user: Option<Instant>,
}

impl Clock {
    /// Fold in the HID system state's last event of this kind (`last_hid`).
    fn observe(&mut self, last_hid: Option<Instant>) {
        let Some(last_hid) = last_hid else { return };
        let newer_than_own = self
            .last_own
            .is_none_or(|own| last_hid > own + OWN_EVENT_SLACK);
        if newer_than_own && self.last_user.is_none_or(|seen| last_hid > seen) {
            self.last_user = Some(last_hid);
        }
    }
}

static CLOCKS: Mutex<[Clock; 4]> = Mutex::new(
    [Clock {
        last_own: None,
        last_user: None,
    }; 4],
);

fn clocks() -> std::sync::MutexGuard<'static, [Clock; 4]> {
    CLOCKS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// When the HID system state last saw an event of `kind`.
fn last_hid_event(kind: Kind, now: Instant) -> Option<Instant> {
    const HID_SYSTEM_STATE: i32 = 1;
    kind.event_types()
        .iter()
        .map(|event_type| unsafe {
            CGEventSourceSecondsSinceLastEventType(HID_SYSTEM_STATE, *event_type)
        })
        .filter(|since| since.is_finite() && *since >= 0.0)
        .min_by(f64::total_cmp)
        .and_then(|since| now.checked_sub(Duration::from_secs_f64(since)))
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventSourceSecondsSinceLastEventType(state: i32, event_type: u32) -> f64;
    fn CGEventSourceButtonState(state: i32, button: u32) -> bool;
}

/// Record that the driver is about to post an event of `event_type` at the HID
/// tap. Call it right before the post, from every HID post site, so the gate
/// does not take the driver's own input for the user's.
pub fn note_hid_post(event_type: u32) {
    let Some(kind) = Kind::of_event_type(event_type) else {
        return;
    };
    let now = Instant::now();
    let last_hid = last_hid_event(kind, now);
    let mut clocks = clocks();
    let clock = &mut clocks[kind.index()];
    // An event the user made before this post must not be lost under it.
    clock.observe(last_hid);
    clock.last_own = Some(now + Duration::from_millis(5));
}

fn since(kind: Kind, clocks: &[Clock; 4], now: Instant) -> Option<Duration> {
    clocks[kind.index()]
        .last_user
        .map(|seen| now.saturating_duration_since(seen))
}

/// Whether the user moved the pointer or pressed a button since `t` (the
/// driver's own events do not count).
pub fn user_pointer_input_since(t: Instant) -> bool {
    let now = Instant::now();
    let mut clocks = clocks();
    [Kind::Motion, Kind::Button].into_iter().any(|kind| {
        let last_hid = last_hid_event(kind, now);
        clocks[kind.index()].observe(last_hid);
        clocks[kind.index()].last_user.is_some_and(|seen| seen > t)
    })
}

/// What the user is doing with the real hardware right now, without the
/// driver's own HID events (see the module docs).
pub fn read() -> Activity {
    const HID_SYSTEM_STATE: i32 = 1;
    let now = Instant::now();
    let button_held =
        (0..3).any(|button| unsafe { CGEventSourceButtonState(HID_SYSTEM_STATE, button) });
    let mut clocks = clocks();
    for kind in Kind::ALL {
        let last_hid = last_hid_event(kind, now);
        clocks[kind.index()].observe(last_hid);
    }
    let key = since(Kind::Key, &clocks, now);
    let scroll = since(Kind::Scroll, &clocks, now);
    Activity {
        button_held,
        since_last_input: match (key, scroll) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        },
        since_button: since(Kind::Button, &clocks, now),
        since_pointer_motion: since(Kind::Motion, &clocks, now),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[test]
    fn the_drivers_own_event_is_not_the_users() {
        let base = Instant::now();
        let mut clock = Clock {
            last_own: Some(at(base, 100)),
            ..Clock::default()
        };
        // The HID state's last event is the driver's own, a few ms after it
        // was noted: nothing from the user.
        clock.observe(Some(at(base, 110)));
        assert_eq!(clock.last_user, None);
        // A later event, past the slack, is somebody else's.
        clock.observe(Some(at(base, 400)));
        assert_eq!(clock.last_user, Some(at(base, 400)));
    }

    #[test]
    fn a_user_event_before_the_drivers_post_survives_it() {
        let base = Instant::now();
        let mut clock = Clock::default();
        // The user typed at 50 ms; the driver is about to post at 100 ms.
        clock.observe(Some(at(base, 50)));
        clock.last_own = Some(at(base, 100));
        // Later readings see the driver's event as the last one, and still
        // remember the user's earlier one.
        clock.observe(Some(at(base, 105)));
        assert_eq!(clock.last_user, Some(at(base, 50)));
    }

    #[test]
    fn event_types_map_to_one_kind() {
        assert_eq!(Kind::of_event_type(10), Some(Kind::Key));
        assert_eq!(Kind::of_event_type(12), Some(Kind::Key));
        assert_eq!(Kind::of_event_type(22), Some(Kind::Scroll));
        assert_eq!(Kind::of_event_type(1), Some(Kind::Button));
        assert_eq!(Kind::of_event_type(6), Some(Kind::Button));
        assert_eq!(Kind::of_event_type(5), Some(Kind::Motion));
        assert_eq!(Kind::of_event_type(0), None);
    }

    #[test]
    fn a_busy_user_makes_the_gate_return_the_retryable_result() {
        let quick = Policy {
            bound: Duration::from_millis(30),
            poll: Duration::from_millis(5),
            ..Policy::ACTION
        };
        let held = || Activity {
            button_held: true,
            ..Activity::IDLE
        };
        let error: anyhow::Error = await_idle_with("clicking it", Takes::Window, &quick, held)
            .map_err(anyhow::Error::from)
            .unwrap_err();
        let result = tool_result(&error).expect("user_busy");
        let data = result.structured_content.expect("structured");
        assert_eq!(data["code"], "user_busy");
        assert_eq!(data["retryable"], true);
        assert_eq!(data["button_threshold_ms"], 500);
        assert!(await_idle_with("x", Takes::Window, &quick, || Activity::IDLE).is_ok());
    }

    #[test]
    fn a_thread_inside_a_gated_turn_is_never_made_to_wait() {
        let _turn = enter_gated_turn();
        assert!(await_idle("clicking it", Takes::Pointer).is_ok());
    }
}
