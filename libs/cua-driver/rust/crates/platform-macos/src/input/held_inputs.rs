// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the driver is holding down on the global HID queue, and how to let go
//! of all of it at once.
//!
//! A key or a mouse button held on the HID queue is held for the person too: a
//! stuck Command turns their next keystroke into a shortcut. Each gesture
//! releases what it pressed when it ends or fails. This is the second line for
//! the kill switch: the gesture's thread may be asleep between two events when
//! the person presses Escape twice, so the listener releases everything itself,
//! at once.
//!
//! A press, a drag and a release each happen under the tracker's lock, together
//! with the change to what is tracked. So a release-all only ever lets go of
//! what really went down, and whoever releases an input first is the only one
//! to post its up: a second one could lift a key the person now holds.
//!
//! Only HID-queue holds are tracked. Input posted to one process is not held
//! for anyone else, and its gesture stops at its next event.

use std::sync::{Mutex, MutexGuard, OnceLock};

use core_graphics::event::{CGEvent, CGEventFlags, CGEventType, CGMouseButton};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldMouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum HeldInput {
    /// A button and the last point it was at.
    Button(HeldMouseButton, (f64, f64)),
    /// A virtual keycode.
    Key(u16),
}

impl HeldInput {
    fn is_same_control(self, other: Self) -> bool {
        match (self, other) {
            (Self::Button(a, _), Self::Button(b, _)) => a == b,
            (Self::Key(a), Self::Key(b)) => a == b,
            _ => false,
        }
    }
}

/// Where release events go. The live one posts to the HID queue; tests record.
pub trait ReleasePoster {
    fn mouse_up(&self, button: HeldMouseButton, point: (f64, f64));
    fn key_up(&self, key_code: u16);
}

#[derive(Debug, Default)]
struct Held {
    last_id: u64,
    /// In the order they were pressed.
    holds: Vec<(u64, HeldInput)>,
}

#[derive(Debug, Default)]
pub struct HeldInputsTracker {
    held: Mutex<Held>,
}

impl HeldInputsTracker {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        self.held
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Admit and post one down, and track it from then on. An error from either
    /// means nothing is held.
    pub fn press(
        &self,
        input: HeldInput,
        admit: impl FnOnce() -> anyhow::Result<()>,
        post: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<Hold<'_>> {
        let mut held = self.lock();
        admit()?;
        post()?;
        held.last_id += 1;
        let id = held.last_id;
        held.holds.push((id, input));
        Ok(Hold { tracker: self, id })
    }

    /// Everything held right now, in the order it was pressed.
    pub fn snapshot(&self) -> Vec<HeldInput> {
        self.lock().holds.iter().map(|(_, input)| *input).collect()
    }

    /// Let go of everything, the last pressed first and each control once, with
    /// a button at the point it was last at. Returns what was released.
    pub fn release_all_with(&self, poster: &impl ReleasePoster) -> Vec<HeldInput> {
        let mut held = self.lock();
        let mut released: Vec<HeldInput> = Vec::new();
        for (_, input) in std::mem::take(&mut held.holds).into_iter().rev() {
            if released.iter().any(|done| done.is_same_control(input)) {
                continue;
            }
            match input {
                HeldInput::Button(button, point) => poster.mouse_up(button, point),
                HeldInput::Key(key_code) => poster.key_up(key_code),
            }
            released.push(input);
        }
        released
    }
}

/// One input a gesture holds down. Dropping it stops tracking the input without
/// posting anything.
#[must_use = "the input stops being tracked when this is dropped"]
pub struct Hold<'a> {
    tracker: &'a HeldInputsTracker,
    id: u64,
}

impl Hold<'_> {
    /// Post a drag to `point` with the button still down. Fails, posting
    /// nothing, once the button was released.
    pub fn drag(
        &self,
        point: (f64, f64),
        post: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut held = self.tracker.lock();
        let Some((_, HeldInput::Button(_, last))) =
            held.holds.iter_mut().find(|(id, _)| *id == self.id)
        else {
            anyhow::bail!("input interrupted: the button was already released");
        };
        post()?;
        *last = point;
        Ok(())
    }

    /// Post this input's up, unless it was already released.
    pub fn release(&self, post: impl FnOnce() -> anyhow::Result<()>) -> anyhow::Result<()> {
        let mut held = self.tracker.lock();
        let Some(index) = held.holds.iter().position(|(id, _)| *id == self.id) else {
            return Ok(());
        };
        post()?;
        held.holds.remove(index);
        Ok(())
    }
}

impl Drop for Hold<'_> {
    fn drop(&mut self) {
        self.tracker.lock().holds.retain(|(id, _)| *id != self.id);
    }
}

/// The tracker for the global HID queue.
pub fn global_held_inputs() -> &'static HeldInputsTracker {
    static TRACKER: OnceLock<HeldInputsTracker> = OnceLock::new();
    TRACKER.get_or_init(HeldInputsTracker::new)
}

/// Posts tagged releases to the HID queue, so the listener that asked for them
/// does not take them for the person's.
struct HidReleasePoster;

impl ReleasePoster for HidReleasePoster {
    fn mouse_up(&self, button: HeldMouseButton, point: (f64, f64)) {
        let (event_type, cg_button) = match button {
            HeldMouseButton::Left => (CGEventType::LeftMouseUp, CGMouseButton::Left),
            HeldMouseButton::Right => (CGEventType::RightMouseUp, CGMouseButton::Right),
            HeldMouseButton::Middle => (CGEventType::OtherMouseUp, CGMouseButton::Center),
        };
        let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
            return;
        };
        let point = CGPoint::new(point.0, point.1);
        if let Ok(event) = CGEvent::new_mouse_event(source, event_type, point, cg_button) {
            post_release(&event);
        }
    }

    fn key_up(&self, key_code: u16) {
        let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
            return;
        };
        if let Ok(event) = CGEvent::new_keyboard_event(source, key_code, false) {
            post_release(&event);
        }
    }
}

/// Whether the event was posted.
fn post_release(event: &CGEvent) -> bool {
    // A unit test must never put input on the desktop it runs on.
    if cfg!(test) {
        return false;
    }
    event.set_flags(CGEventFlags::CGEventFlagNull);
    super::source::stamp_agent_event(event);
    event.post(core_graphics::event::CGEventTapLocation::HID);
    true
}

/// Release every mouse button and key the driver holds on the HID queue.
pub fn release_all_held_inputs() -> Vec<HeldInput> {
    global_held_inputs().release_all_with(&HidReleasePoster)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    const COMMAND: HeldInput = HeldInput::Key(55);
    const SHIFT: HeldInput = HeldInput::Key(56);

    fn left(x: f64, y: f64) -> HeldInput {
        HeldInput::Button(HeldMouseButton::Left, (x, y))
    }

    fn press(tracker: &HeldInputsTracker, input: HeldInput) -> Hold<'_> {
        tracker.press(input, || Ok(()), || Ok(())).unwrap()
    }

    #[derive(Default)]
    struct Recorder(RefCell<Vec<HeldInput>>);

    impl ReleasePoster for Recorder {
        fn mouse_up(&self, button: HeldMouseButton, point: (f64, f64)) {
            self.0.borrow_mut().push(HeldInput::Button(button, point));
        }
        fn key_up(&self, key_code: u16) {
            self.0.borrow_mut().push(HeldInput::Key(key_code));
        }
    }

    #[test]
    fn a_gesture_that_ends_normally_leaves_nothing_to_release() {
        let tracker = HeldInputsTracker::new();
        let posted = Cell::new(0);
        {
            let command = press(&tracker, COMMAND);
            let button = press(&tracker, left(1.0, 2.0));
            assert_eq!(tracker.snapshot(), vec![COMMAND, left(1.0, 2.0)]);
            for hold in [&button, &command] {
                hold.release(|| {
                    posted.set(posted.get() + 1);
                    Ok(())
                })
                .unwrap();
            }
        }
        assert_eq!(posted.get(), 2, "the gesture posts its own releases");
        let recorder = Recorder::default();
        assert!(tracker.release_all_with(&recorder).is_empty());
        assert!(recorder.0.borrow().is_empty());
    }

    #[test]
    fn release_lets_go_of_the_button_where_it_last_was_then_the_modifiers() {
        let tracker = HeldInputsTracker::new();
        let _shift = press(&tracker, SHIFT);
        let _command = press(&tracker, COMMAND);
        let button = press(&tracker, left(10.0, 20.0));
        button.drag((55.0, 66.0), || Ok(())).unwrap();
        // A move the OS never took does not count.
        assert!(button
            .drag((70.0, 80.0), || anyhow::bail!("not posted"))
            .is_err());

        let recorder = Recorder::default();
        let released = tracker.release_all_with(&recorder);
        assert_eq!(released, vec![left(55.0, 66.0), COMMAND, SHIFT]);
        assert_eq!(*recorder.0.borrow(), released);
    }

    #[test]
    fn a_second_release_and_the_gestures_own_cleanup_post_nothing_more() {
        let tracker = HeldInputsTracker::new();
        let command = press(&tracker, COMMAND);
        let button = press(&tracker, left(1.0, 1.0));
        let recorder = Recorder::default();
        assert_eq!(tracker.release_all_with(&recorder).len(), 2);

        // The gesture carries on for a moment before it notices.
        assert!(button
            .drag((9.0, 9.0), || panic!("dragged a released button"))
            .is_err());
        button.release(|| panic!("a second button up")).unwrap();
        command.release(|| panic!("a second key up")).unwrap();
        assert!(tracker.release_all_with(&recorder).is_empty());
        assert_eq!(recorder.0.borrow().len(), 2);
    }

    #[test]
    fn an_input_is_tracked_only_once_its_down_was_posted() {
        let tracker = HeldInputsTracker::new();
        assert!(tracker
            .press(
                COMMAND,
                || anyhow::bail!("stopped"),
                || panic!("posted after a veto")
            )
            .is_err());
        assert!(tracker
            .press(COMMAND, || Ok(()), || anyhow::bail!("not posted"))
            .is_err());
        assert!(tracker.release_all_with(&Recorder::default()).is_empty());
    }

    #[test]
    fn a_modifier_two_gestures_hold_stays_held_until_both_end() {
        let tracker = HeldInputsTracker::new();
        let first = press(&tracker, COMMAND);
        let second = press(&tracker, COMMAND);
        drop(first);
        assert_eq!(tracker.snapshot(), vec![COMMAND]);
        let third = press(&tracker, COMMAND);
        let recorder = Recorder::default();
        tracker.release_all_with(&recorder);
        assert_eq!(*recorder.0.borrow(), vec![COMMAND], "one up per key");
        drop((second, third));
        assert!(tracker.snapshot().is_empty());
    }

    #[test]
    fn a_hold_from_before_a_release_does_not_drop_a_newer_one() {
        let tracker = HeldInputsTracker::new();
        let stale = press(&tracker, COMMAND);
        tracker.release_all_with(&Recorder::default());
        let _current = press(&tracker, COMMAND);
        stale.release(|| panic!("lifted a newer hold")).unwrap();
        drop(stale);
        let recorder = Recorder::default();
        tracker.release_all_with(&recorder);
        assert_eq!(*recorder.0.borrow(), vec![COMMAND]);
    }

    #[test]
    fn the_live_poster_never_posts_from_a_unit_test() {
        let source = CGEventSource::new(CGEventSourceStateID::Private).expect("event source");
        let event = CGEvent::new_keyboard_event(source, 55, false).expect("key event");
        assert!(!post_release(&event));
    }

    #[test]
    fn a_release_waits_for_a_down_that_is_being_posted() {
        let tracker = HeldInputsTracker::new();
        std::thread::scope(|threads| {
            let (posting, started) = std::sync::mpsc::channel();
            let tracker = &tracker;
            let gesture = threads.spawn(move || {
                tracker
                    .press(
                        COMMAND,
                        || Ok(()),
                        || {
                            posting.send(()).unwrap();
                            std::thread::sleep(std::time::Duration::from_millis(30));
                            Ok(())
                        },
                    )
                    .map(std::mem::forget)
            });
            started.recv().unwrap();
            assert_eq!(
                tracker.release_all_with(&Recorder::default()),
                vec![COMMAND]
            );
            gesture.join().unwrap().unwrap();
        });
    }
}
