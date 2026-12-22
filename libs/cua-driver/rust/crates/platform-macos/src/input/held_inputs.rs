// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the driver is holding down on the global HID queue, and how to let go
//! of all of it at once.
//!
//! A modifier or a mouse button held on the HID queue is held for the person
//! too: a stuck Command turns their next keystroke into a shortcut. Each
//! gesture already releases what it pressed when it ends or fails. This is the
//! second line for the kill switch: the gesture's thread may be asleep between
//! two events when the person presses Escape twice, so the listener releases
//! everything itself, at once, and the gesture's own release afterwards is a
//! harmless repeat.
//!
//! Only HID-queue holds are tracked. Input posted to one process is not held
//! for anyone else, and its gesture stops at its next event.

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard, OnceLock};

use core_graphics::event::{CGEvent, CGEventFlags, CGEventType, CGMouseButton};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HeldMouseButton {
    Left,
    Right,
    Middle,
}

/// What [`HeldInputsTracker::release_all_with`] let go of.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ReleasedInputs {
    /// Each button with the last point it was known to be at.
    pub buttons: Vec<(HeldMouseButton, (f64, f64))>,
    /// Modifier virtual keycodes.
    pub modifiers: Vec<u16>,
    /// Release events the OS accepted.
    pub posted: usize,
}

impl ReleasedInputs {
    pub fn is_empty(&self) -> bool {
        self.buttons.is_empty() && self.modifiers.is_empty()
    }
}

/// Where release events go. The live one posts to the HID queue; tests record.
pub trait ReleasePoster {
    fn mouse_up(&self, button: HeldMouseButton, point: (f64, f64)) -> bool;
    fn modifier_up(&self, key_code: u16) -> bool;
}

#[derive(Debug, Default)]
struct Held {
    /// Advances on every release-all. A guard made before one owns nothing
    /// afterwards, so it cannot take a newer gesture's hold away.
    generation: u64,
    /// Hold count and last known point, per button.
    buttons: BTreeMap<HeldMouseButton, (usize, (f64, f64))>,
    /// Hold count per modifier keycode.
    modifiers: BTreeMap<u16, usize>,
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

    /// Track modifiers for as long as the returned guard lives.
    pub fn hold_modifiers(&self, key_codes: impl IntoIterator<Item = u16>) -> HeldInputsGuard<'_> {
        let mut modifiers: Vec<u16> = Vec::new();
        let mut held = self.lock();
        for key_code in key_codes {
            if !modifiers.contains(&key_code) {
                *held.modifiers.entry(key_code).or_insert(0) += 1;
                modifiers.push(key_code);
            }
        }
        HeldInputsGuard {
            tracker: self,
            generation: held.generation,
            button: None,
            modifiers,
        }
    }

    /// Track a mouse button for as long as the returned guard lives.
    pub fn hold_button(&self, button: HeldMouseButton, point: (f64, f64)) -> HeldInputsGuard<'_> {
        let mut held = self.lock();
        let entry = held.buttons.entry(button).or_insert((0, point));
        entry.0 += 1;
        entry.1 = point;
        HeldInputsGuard {
            tracker: self,
            generation: held.generation,
            button: Some(button),
            modifiers: Vec::new(),
        }
    }

    /// Buttons and modifier keycodes held right now.
    pub fn snapshot(&self) -> (Vec<HeldMouseButton>, Vec<u16>) {
        let held = self.lock();
        (
            held.buttons.keys().copied().collect(),
            held.modifiers.keys().copied().collect(),
        )
    }

    /// Let go of everything: buttons first, at the point each was last at,
    /// then modifiers. The tracker is empty afterwards, so a second call and
    /// the guards still alive post nothing more.
    pub fn release_all_with(&self, poster: &impl ReleasePoster) -> ReleasedInputs {
        let (buttons, modifiers) = {
            let mut held = self.lock();
            held.generation += 1;
            (
                std::mem::take(&mut held.buttons),
                std::mem::take(&mut held.modifiers),
            )
        };
        let mut released = ReleasedInputs::default();
        for (button, (_, point)) in buttons {
            released.posted += usize::from(poster.mouse_up(button, point));
            released.buttons.push((button, point));
        }
        for key_code in modifiers.into_keys() {
            released.posted += usize::from(poster.modifier_up(key_code));
            released.modifiers.push(key_code);
        }
        released
    }
}

/// Keeps inputs tracked while a gesture holds them. Dropping it after
/// [`HeldInputsTracker::release_all_with`] already ran changes nothing.
#[must_use = "the inputs stop being tracked when this is dropped"]
pub struct HeldInputsGuard<'a> {
    tracker: &'a HeldInputsTracker,
    generation: u64,
    button: Option<HeldMouseButton>,
    modifiers: Vec<u16>,
}

impl HeldInputsGuard<'_> {
    /// The held button moved. Ignored once it was released.
    pub fn update_point(&self, point: (f64, f64)) {
        if let Some(button) = self.button {
            let mut held = self.tracker.lock();
            if held.generation != self.generation {
                return;
            }
            if let Some(entry) = held.buttons.get_mut(&button) {
                entry.1 = point;
            }
        }
    }
}

impl Drop for HeldInputsGuard<'_> {
    fn drop(&mut self) {
        let mut held = self.tracker.lock();
        if held.generation != self.generation {
            return;
        }
        if let Some(button) = self.button {
            if let Some(entry) = held.buttons.get_mut(&button) {
                entry.0 -= 1;
                if entry.0 == 0 {
                    held.buttons.remove(&button);
                }
            }
        }
        for key_code in &self.modifiers {
            if let Some(count) = held.modifiers.get_mut(key_code) {
                *count -= 1;
                if *count == 0 {
                    held.modifiers.remove(key_code);
                }
            }
        }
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
    fn mouse_up(&self, button: HeldMouseButton, point: (f64, f64)) -> bool {
        let (event_type, cg_button) = match button {
            HeldMouseButton::Left => (CGEventType::LeftMouseUp, CGMouseButton::Left),
            HeldMouseButton::Right => (CGEventType::RightMouseUp, CGMouseButton::Right),
            HeldMouseButton::Middle => (CGEventType::OtherMouseUp, CGMouseButton::Center),
        };
        let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
            return false;
        };
        let point = CGPoint::new(point.0, point.1);
        let Ok(event) = CGEvent::new_mouse_event(source, event_type, point, cg_button) else {
            return false;
        };
        event.set_flags(CGEventFlags::CGEventFlagNull);
        post_release(&event)
    }

    fn modifier_up(&self, key_code: u16) -> bool {
        let Ok(source) = CGEventSource::new(CGEventSourceStateID::HIDSystemState) else {
            return false;
        };
        let Ok(event) = CGEvent::new_keyboard_event(source, key_code, false) else {
            return false;
        };
        event.set_flags(CGEventFlags::CGEventFlagNull);
        post_release(&event)
    }
}

fn post_release(event: &CGEvent) -> bool {
    // A unit test must never put input on the desktop it runs on.
    if cfg!(test) {
        return false;
    }
    super::source::stamp_agent_event(event);
    event.post(core_graphics::event::CGEventTapLocation::HID);
    true
}

/// Release every mouse button and modifier the driver holds on the HID queue.
pub fn release_all_held_inputs() -> ReleasedInputs {
    global_held_inputs().release_all_with(&HidReleasePoster)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    const COMMAND: u16 = 55;
    const SHIFT: u16 = 56;

    #[derive(Debug, PartialEq)]
    enum Posted {
        MouseUp(HeldMouseButton, (f64, f64)),
        ModifierUp(u16),
    }

    #[derive(Default)]
    struct Recorder(RefCell<Vec<Posted>>);

    impl ReleasePoster for Recorder {
        fn mouse_up(&self, button: HeldMouseButton, point: (f64, f64)) -> bool {
            self.0.borrow_mut().push(Posted::MouseUp(button, point));
            true
        }
        fn modifier_up(&self, key_code: u16) -> bool {
            self.0.borrow_mut().push(Posted::ModifierUp(key_code));
            true
        }
    }

    #[test]
    fn a_gesture_that_ends_normally_leaves_nothing_to_release() {
        let tracker = HeldInputsTracker::new();
        {
            let _modifiers = tracker.hold_modifiers([COMMAND, SHIFT]);
            let _button = tracker.hold_button(HeldMouseButton::Left, (1.0, 2.0));
            assert_eq!(
                tracker.snapshot(),
                (vec![HeldMouseButton::Left], vec![COMMAND, SHIFT])
            );
        }
        assert_eq!(tracker.snapshot(), (vec![], vec![]));
        let recorder = Recorder::default();
        let released = tracker.release_all_with(&recorder);
        assert!(released.is_empty());
        assert_eq!(released.posted, 0);
        assert!(recorder.0.borrow().is_empty());
    }

    #[test]
    fn release_lets_go_of_the_button_where_it_last_was_then_the_modifiers() {
        let tracker = HeldInputsTracker::new();
        let _modifiers = tracker.hold_modifiers([SHIFT, COMMAND, SHIFT]);
        let button = tracker.hold_button(HeldMouseButton::Left, (10.0, 20.0));
        button.update_point((55.0, 66.0));

        let recorder = Recorder::default();
        let released = tracker.release_all_with(&recorder);
        assert_eq!(
            *recorder.0.borrow(),
            vec![
                Posted::MouseUp(HeldMouseButton::Left, (55.0, 66.0)),
                Posted::ModifierUp(COMMAND),
                Posted::ModifierUp(SHIFT),
            ]
        );
        assert_eq!(
            released.buttons,
            vec![(HeldMouseButton::Left, (55.0, 66.0))]
        );
        assert_eq!(released.modifiers, vec![COMMAND, SHIFT]);
        assert_eq!(released.posted, 3);
    }

    #[test]
    fn a_second_release_and_the_gestures_own_cleanup_post_nothing_more() {
        let tracker = HeldInputsTracker::new();
        let modifiers = tracker.hold_modifiers([COMMAND]);
        let button = tracker.hold_button(HeldMouseButton::Right, (1.0, 1.0));
        let recorder = Recorder::default();
        tracker.release_all_with(&recorder);
        assert_eq!(recorder.0.borrow().len(), 2);

        // The gesture carries on for a moment before it notices.
        button.update_point((9.0, 9.0));
        drop(button);
        drop(modifiers);
        assert_eq!(tracker.snapshot(), (vec![], vec![]));
        assert!(tracker.release_all_with(&recorder).is_empty());
        assert_eq!(recorder.0.borrow().len(), 2);
    }

    #[test]
    fn a_modifier_two_gestures_hold_stays_held_until_both_end() {
        let tracker = HeldInputsTracker::new();
        let first = tracker.hold_modifiers([COMMAND]);
        let second = tracker.hold_modifiers([COMMAND]);
        drop(first);
        assert_eq!(tracker.snapshot().1, vec![COMMAND]);
        drop(second);
        assert!(tracker.snapshot().1.is_empty());
    }

    #[test]
    fn a_guard_from_before_a_release_does_not_drop_a_newer_hold() {
        let tracker = HeldInputsTracker::new();
        let stale = tracker.hold_modifiers([COMMAND]);
        tracker.release_all_with(&Recorder::default());
        let _current = tracker.hold_modifiers([COMMAND]);
        drop(stale);
        let recorder = Recorder::default();
        tracker.release_all_with(&recorder);
        assert_eq!(*recorder.0.borrow(), vec![Posted::ModifierUp(COMMAND)]);
    }

    #[test]
    fn the_live_poster_never_posts_from_a_unit_test() {
        let tracker = HeldInputsTracker::new();
        let _modifiers = tracker.hold_modifiers([COMMAND]);
        let _button = tracker.hold_button(HeldMouseButton::Left, (0.0, 0.0));
        let released = tracker.release_all_with(&HidReleasePoster);
        assert_eq!(released.modifiers, vec![COMMAND]);
        assert_eq!(released.buttons.len(), 1);
        assert_eq!(released.posted, 0);
    }
}
