// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep a click and what surrounds it in the order the caller sent them.
//!
//! A posted event returns before the app has handled it, and an app does not
//! handle all events in one queue. The fixed waits inside a background click
//! used to hide this. For a click sent without them:
//!
//! - Keys wait until the clicked text field reports the focus. Sent earlier,
//!   they lose their first letters or go to the field focused before.
//! - Where no state can be read, the two actions keep the distance in time
//!   that the fixed waits gave them: a click after keys or wheel events, and
//!   a wheel event, a screenshot, a tree read, or keys for anything but a text
//!   field after a click.
//! - Any other background action starts no sooner than a click used to return.
//!
//! Only the action that needs a wait pays for it.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cua_driver_core::pacing::{fixed_waits, poll_until};

use crate::ax::bindings::{copy_bool_attr, copy_string_attr, element_at_screen_position};

/// A click older than this has been handled or never will be.
const RECENT: Duration = Duration::from_secs(2);
/// Longest wait for the field. One that never takes the focus costs this once
/// per click.
const FOCUS_WAIT: Duration = Duration::from_millis(500);
const FOCUS_POLL: Duration = Duration::from_millis(2);

#[derive(Clone, Copy, Debug, PartialEq)]
struct Press {
    window_id: u32,
    point: (f64, f64),
    at: Instant,
    /// A later click or action may have moved the focus.
    superseded: bool,
}

/// The last click per process that no key has followed yet.
static PRESSES: Mutex<Option<HashMap<i32, Press>>> = Mutex::new(None);

/// Remember the point of a left click just posted to `pid` without its fixed
/// waits.
pub(crate) fn note_click(pid: i32, window_id: u32, point: (f64, f64)) {
    let at = Instant::now();
    let press = Press {
        window_id,
        point,
        at,
        superseded: false,
    };
    let mut presses = PRESSES.lock().unwrap_or_else(|e| e.into_inner());
    let presses = presses.get_or_insert_with(HashMap::new);
    presses.retain(|_, old| at.duration_since(old.at) < RECENT);
    presses.insert(pid, press);
}

/// Stop waiting for the field of the last left click in `pid`, or in every
/// app: a later click or accessibility action can move the focus elsewhere.
/// Keys still keep their distance from the click.
pub(crate) fn supersede_click(pid: Option<i32>) {
    let mut presses = PRESSES.lock().unwrap_or_else(|e| e.into_inner());
    for (app, press) in presses.iter_mut().flatten() {
        if pid.is_none_or(|pid| *app == pid) {
            press.superseded = true;
        }
    }
}

/// The click that keys sent to `pid` follow.
#[derive(Debug, PartialEq)]
enum Follows {
    /// None, or one whose field was already waited for.
    Nothing,
    /// One in the window of the keys. It is waited for once.
    Click(Press),
    /// One whose field the keys do not go to: they go to another window, or
    /// something came between. They keep their distance.
    Elsewhere,
}

/// What keys for `window_id`, or for any window of `pid`, follow.
fn follows(pid: i32, window_id: Option<u32>, now: Instant) -> Follows {
    let mut presses = PRESSES.lock().unwrap_or_else(|e| e.into_inner());
    let presses = presses.get_or_insert_with(HashMap::new);
    match presses.get(&pid).copied() {
        Some(press) if now.duration_since(press.at) >= RECENT => Follows::Nothing,
        Some(press) if !press.superseded && window_id.is_none_or(|wid| press.window_id == wid) => {
            presses.remove(&pid);
            Follows::Click(press)
        }
        Some(_) => Follows::Elsewhere,
        None => Follows::Nothing,
    }
}

/// Wait until the text field that the last background click hit has the focus,
/// before keys for the same window (`None`: any window of the app) are sent.
/// Keys that follow no such click only keep [`SETTLE`].
pub(crate) fn await_field(pid: i32, window_id: Option<u32>) {
    if fixed_waits() {
        return;
    }
    FAST_CLICK.settle();
    let press = match follows(pid, window_id, Instant::now()) {
        Follows::Nothing => return,
        Follows::Elsewhere => return FAST_CLICK.keep_distance(),
        Follows::Click(press) => press,
    };
    // Ends on the focus, or when no text field is there to wait for.
    let field = answer_within(FOCUS_WAIT, move || {
        poll_until(FOCUS_WAIT, FOCUS_POLL, || {
            let focused = field_has_focus(pid, press);
            (focused != Some(false)).then_some(focused)
        })
    });
    if field == Some(Some(None)) {
        FAST_CLICK.keep_distance();
    }
}

/// What `read` answers, or `None` when it takes longer than `cap`. It asks the
/// app several questions, and each could wait out the messaging timeout of a
/// hung app; such a read ends on its own thread and holds nobody up.
fn answer_within<T: Send + 'static>(
    cap: Duration,
    read: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let (answer, answered) = std::sync::mpsc::sync_channel(1);
    std::thread::spawn(move || answer.send(read()));
    answered.recv_timeout(cap).ok()
}

/// Whether the enabled text field under the click has the focus; `None` when
/// none is there. The hit-test also makes a web page bring its tree up to date.
fn field_has_focus(pid: i32, press: Press) -> Option<bool> {
    let element = element_at_screen_position(pid, press.point.0, press.point.1)?;
    // SAFETY: the element is live until this function returns.
    unsafe {
        let is_field = copy_string_attr(*element, "AXRole")
            .is_some_and(|role| crate::tools::click::is_text_entry_role(&role))
            && copy_bool_attr(*element, "AXEnabled") != Some(false)
            && crate::ax::exact_target::element_window_id(*element)
                .is_some_and(|window| window.is(press.window_id));
        is_field.then(|| copy_bool_attr(*element, "AXFocused") == Some(true))
    }
}

/// What the fixed waits of a background click add up to (50 + 15 + 100 ms).
pub(crate) const DISTANCE: Duration = Duration::from_millis(165);

/// How long a background click used to wait after its last event.
pub(crate) const SETTLE: Duration = Duration::from_millis(50);

/// Until when the actions after an event wait.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Post {
    /// Until when any input waits.
    settled: Instant,
    /// Until when reads, wheel events and keys keep their distance.
    until: Instant,
}

impl Post {
    /// An event at `at` that follows `earlier`. It never ends the waits after
    /// `earlier` sooner.
    fn after(earlier: Option<Self>, at: Instant, distance: Duration) -> Self {
        let post = Self {
            settled: at + distance.min(SETTLE),
            until: at + distance,
        };
        earlier.map_or(post, |earlier| Self {
            settled: earlier.settled.max(post.settled),
            until: earlier.until.max(post.until),
        })
    }

    fn distance_left(self, now: Instant) -> Duration {
        self.until.saturating_duration_since(now)
    }

    fn settle_left(self, now: Instant) -> Duration {
        self.settled.saturating_duration_since(now)
    }
}

/// When the driver last posted an event of one kind, to any app.
pub(crate) struct LastPost(Mutex<Option<Post>>);

/// Key and wheel events.
pub(crate) static KEY_OR_WHEEL: LastPost = LastPost(Mutex::new(None));
/// Clicks sent without their fixed waits. Post through [`note_fast_click`].
pub(crate) static FAST_CLICK: LastPost = LastPost(Mutex::new(None));
/// The same clicks per app, for reads: they run beside actions on other apps,
/// and must not wait for those.
static FAST_CLICKS: Mutex<Vec<(i32, Post)>> = Mutex::new(Vec::new());

/// Remember a click just posted to `pid` without its fixed waits. `distance`
/// is what those waits gave the next action: [`DISTANCE`] for a left click, the
/// move and hold (40 ms by default) for a right or middle click, and [`SETTLE`]
/// for handing the focus back after any gesture.
pub(crate) fn note_fast_click(pid: i32, distance: Duration) {
    let now = Instant::now();
    FAST_CLICK.note_at(now, distance);
    let mut clicks = FAST_CLICKS.lock().unwrap_or_else(|e| e.into_inner());
    let earlier = clicks.iter().find(|(app, _)| *app == pid);
    let post = Post::after(earlier.map(|(_, post)| *post), now, distance);
    clicks.retain(|(app, old)| *app != pid && !old.distance_left(now).is_zero());
    clicks.push((pid, post));
}

/// Wait, without blocking a thread, until a click just posted to `pid` is as
/// old as its distance, before that app is read.
pub(crate) async fn before_read(pid: i32) {
    let left = read_wait(pid, Instant::now());
    if !left.is_zero() {
        tokio::time::sleep(left).await;
    }
}

fn read_wait(pid: i32, now: Instant) -> Duration {
    let clicks = FAST_CLICKS.lock().unwrap_or_else(|e| e.into_inner());
    let click = clicks.iter().find(|(app, _)| *app == pid);
    click.map_or(Duration::ZERO, |(_, post)| post.distance_left(now))
}

impl LastPost {
    /// Remember that such an event was just posted.
    pub(crate) fn note(&self) {
        self.note_at(Instant::now(), DISTANCE);
    }

    fn note_at(&self, at: Instant, distance: Duration) {
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        *last = Some(Post::after(*last, at, distance));
    }

    /// Sleep for what is left of the distance to the last such event.
    pub(crate) fn keep_distance(&self) {
        self.sleep(Post::distance_left);
    }

    /// Sleep for what is left of [`SETTLE`] since the last such event, or of its
    /// own distance if that is shorter.
    pub(crate) fn settle(&self) {
        self.sleep(Post::settle_left);
    }

    fn sleep(&self, left: fn(Post, Instant) -> Duration) {
        let last = *self.0.lock().unwrap_or_else(|e| e.into_inner());
        let left = last.map_or(Duration::ZERO, |post| left(post, Instant::now()));
        if !left.is_zero() {
            std::thread::sleep(left);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The default waits of a right click.
    const RIGHT: Duration = Duration::from_millis(40);

    #[test]
    fn a_click_is_waited_for_once_and_only_in_its_own_window() {
        let now = Instant::now;
        let clicked = |follows| matches!(follows, Follows::Click(p) if p.point == (1.0, 2.0));
        // Pids no process has, so parallel tests cannot meet.
        note_click(-71, 5, (1.0, 2.0));
        assert_eq!(follows(-72, Some(5), now()), Follows::Nothing);
        assert_eq!(follows(-71, Some(6), now()), Follows::Elsewhere);
        assert!(clicked(follows(-71, Some(5), now())), "still waited for");
        assert_eq!(follows(-71, Some(5), now()), Follows::Nothing);
        note_click(-71, 5, (1.0, 2.0));
        assert!(clicked(follows(-71, None, now())), "keys sent to the app");
        note_click(-71, 5, (1.0, 2.0));
        assert_eq!(follows(-71, Some(5), now() + RECENT), Follows::Nothing);
    }

    #[test]
    fn a_later_action_in_the_app_ends_the_wait_for_the_field() {
        note_click(-77, 5, (1.0, 2.0));
        note_click(-78, 5, (1.0, 2.0));
        supersede_click(Some(-77));
        let now = Instant::now();
        assert_eq!(
            follows(-77, Some(5), now),
            Follows::Elsewhere,
            "keys still keep their distance"
        );
        assert!(matches!(follows(-78, Some(5), now), Follows::Click(_)));
    }

    #[test]
    fn a_read_waits_only_for_a_click_in_its_own_app() {
        note_fast_click(-73, DISTANCE);
        let now = Instant::now();
        assert!(!read_wait(-73, now).is_zero());
        assert!(read_wait(-74, now).is_zero(), "another app is read at once");
        assert!(read_wait(-73, now + DISTANCE).is_zero());
        note_fast_click(-74, DISTANCE);
        assert!(!read_wait(-73, now).is_zero(), "a later click elsewhere");
    }

    #[test]
    fn keys_without_a_window_settle_after_a_right_click() {
        let clicked = Instant::now();
        note_fast_click(-76, RIGHT);
        await_field(-76, None);
        assert!(fixed_waits() || clicked.elapsed() >= RIGHT);
    }

    #[test]
    fn a_hung_read_ends_with_the_focus_wait() {
        let started = Instant::now();
        let ms = Duration::from_millis;
        assert_eq!(answer_within(ms(5000), || 7), Some(7));
        let hung = || std::thread::sleep(Duration::from_secs(5));
        assert_eq!(answer_within(ms(20), hung), None);
        assert!(started.elapsed() < ms(4000));
    }

    #[test]
    fn the_distance_counts_from_the_last_event() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let left = Post::after(None, start, DISTANCE);
        assert_eq!(left.distance_left(start), ms(165));
        assert_eq!(left.distance_left(start + ms(100)), ms(65));
        assert_eq!(left.distance_left(start + ms(500)), ms(0));
        assert_eq!(left.settle_left(start), ms(50));
        let right = Post::after(None, start, RIGHT);
        assert_eq!(right.distance_left(start), ms(40));
        assert_eq!(right.settle_left(start), ms(40));
    }

    #[test]
    fn a_right_click_does_not_end_the_distance_to_a_left_click() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let left = Post::after(None, start, DISTANCE);
        let soon = start + ms(60);
        let right = Post::after(Some(left), soon, RIGHT);
        assert_eq!(right.distance_left(soon), ms(105));
        assert_eq!(right.settle_left(soon), ms(40), "as after any right click");
        let late = start + ms(150);
        assert_eq!(
            Post::after(Some(left), late, RIGHT).distance_left(late),
            ms(40)
        );

        note_fast_click(-75, DISTANCE);
        note_fast_click(-75, RIGHT);
        assert!(read_wait(-75, Instant::now()) > SETTLE);
    }
}
