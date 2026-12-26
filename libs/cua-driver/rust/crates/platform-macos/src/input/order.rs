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
}

/// The last click per process that no key has followed yet.
static PRESSES: Mutex<Option<HashMap<i32, Press>>> = Mutex::new(None);

/// Remember a click just posted to `pid`.
pub(crate) fn note_click(pid: i32, window_id: u32, point: (f64, f64)) {
    let at = Instant::now();
    let press = Press {
        window_id,
        point,
        at,
    };
    let mut presses = PRESSES.lock().unwrap_or_else(|e| e.into_inner());
    let presses = presses.get_or_insert_with(HashMap::new);
    presses.retain(|_, old| at.duration_since(old.at) < RECENT);
    presses.insert(pid, press);
}

/// The click that keys for `window_id`, or for any window of `pid`, follow;
/// once.
fn take(pid: i32, window_id: Option<u32>, now: Instant) -> Option<Press> {
    let mut presses = PRESSES.lock().unwrap_or_else(|e| e.into_inner());
    presses.as_mut()?.remove(&pid).filter(|press| {
        window_id.is_none_or(|wid| press.window_id == wid) && now.duration_since(press.at) < RECENT
    })
}

/// Wait until the text field that the last background click hit has the focus,
/// before keys for the same window (`None`: any window of the app) are sent.
/// Returns at once when there was no such click.
pub(crate) fn await_field(pid: i32, window_id: Option<u32>) {
    if fixed_waits() {
        return;
    }
    let Some(press) = take(pid, window_id, Instant::now()) else {
        return;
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

/// An event, and the distance that reads, wheel events and keys keep from it.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Post {
    at: Instant,
    distance: Duration,
}

impl Post {
    /// What is left of `distance`, or of the event's own if that is shorter.
    fn left(self, distance: Duration, now: Instant) -> Duration {
        let distance = distance.min(self.distance);
        distance.saturating_sub(now.duration_since(self.at))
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
/// is what those waits gave the next action: [`DISTANCE`] for a left click or a
/// drag, [`SETTLE`] for a right or middle click.
pub(crate) fn note_fast_click(pid: i32, distance: Duration) {
    let now = Instant::now();
    let post = Post { at: now, distance };
    *FAST_CLICK.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(post);
    let mut clicks = FAST_CLICKS.lock().unwrap_or_else(|e| e.into_inner());
    clicks.retain(|(app, old)| *app != pid && !old.left(DISTANCE, now).is_zero());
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
    click.map_or(Duration::ZERO, |(_, post)| post.left(DISTANCE, now))
}

impl LastPost {
    /// Remember that such an event was just posted.
    pub(crate) fn note(&self) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(Post {
            at: Instant::now(),
            distance: DISTANCE,
        });
    }

    /// Sleep for what is left of [`DISTANCE`] since the last such event.
    pub(crate) fn keep_distance(&self) {
        self.sleep_until(DISTANCE);
    }

    /// Sleep for what is left of [`SETTLE`] since the last such event.
    pub(crate) fn settle(&self) {
        self.sleep_until(SETTLE);
    }

    fn sleep_until(&self, distance: Duration) {
        let last = *self.0.lock().unwrap_or_else(|e| e.into_inner());
        let left = last.map_or(Duration::ZERO, |post| post.left(distance, Instant::now()));
        if !left.is_zero() {
            std::thread::sleep(left);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_click_is_waited_for_once_and_only_in_its_own_window() {
        let now = Instant::now;
        // Pids no process has, so parallel tests cannot meet.
        note_click(-71, 5, (1.0, 2.0));
        assert_eq!(take(-72, Some(5), now()), None);
        assert_eq!(take(-71, Some(5), now()).map(|p| p.point), Some((1.0, 2.0)));
        assert_eq!(take(-71, Some(5), now()), None);
        note_click(-71, 5, (1.0, 2.0));
        assert_eq!(take(-71, Some(6), now()), None);
        note_click(-71, 5, (1.0, 2.0));
        assert!(take(-71, None, now()).is_some(), "keys sent to the app");
        note_click(-71, 5, (1.0, 2.0));
        assert_eq!(take(-71, Some(5), now() + RECENT), None);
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
        let at = Instant::now();
        let ms = Duration::from_millis;
        let left = Post {
            at,
            distance: DISTANCE,
        };
        assert_eq!(left.left(DISTANCE, at), ms(165));
        assert_eq!(left.left(DISTANCE, at + ms(100)), ms(65));
        assert_eq!(left.left(DISTANCE, at + ms(500)), ms(0));
        assert_eq!(left.left(SETTLE, at), ms(50));
        let right = Post {
            at,
            distance: SETTLE,
        };
        assert_eq!(
            right.left(DISTANCE, at),
            ms(50),
            "a right click settles sooner"
        );
    }
}
