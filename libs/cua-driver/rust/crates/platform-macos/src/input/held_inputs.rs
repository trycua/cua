// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the driver is holding down on the global HID queue, and how to let go
//! of all of it at once.
//!
//! A key or a mouse button held on the HID queue is held for the person too: a
//! stuck Command turns their next keystroke into a shortcut. Each gesture
//! releases what it pressed when it ends or fails, but its thread may be asleep
//! between two events when the person presses Escape twice. So the listener
//! releases everything itself, at once. Both releases claim the same [`Hold`]
//! under one lock, so each down gets exactly one up.
//!
//! Nothing is tracked unless the kill switch is armed. Only HID-queue holds
//! are: input posted to one process is not held for anyone else, and its
//! gesture stops at its next event. An interactive session is the person's own
//! input and is not tracked either.

use std::sync::{Mutex, MutexGuard};

use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation};
use core_graphics::geometry::CGPoint;
use cua_driver_core::interactive_input::PointerButton;

use super::{
    mouse::{self, PointerKind},
    source::agent_event_source,
};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum HeldInput {
    /// A mouse button and the last point it was posted at.
    Button(PointerButton, (f64, f64)),
    /// A virtual keycode.
    Key(u16),
}

#[derive(Debug)]
struct Held {
    next_id: u64,
    /// In the order they went down.
    inputs: Vec<(u64, HeldInput)>,
}

#[derive(Debug)]
pub(super) struct HeldInputs(Mutex<Held>);

static HID_QUEUE: HeldInputs = HeldInputs::new();

/// The inputs held on the global HID queue, when a kill switch could need them.
pub(super) fn tracker() -> Option<&'static HeldInputs> {
    cua_driver_core::preemption::armed().map(|_| &HID_QUEUE)
}

impl HeldInputs {
    pub(super) const fn new() -> Self {
        Self(Mutex::new(Held {
            next_id: 0,
            inputs: Vec::new(),
        }))
    }

    fn lock(&self) -> MutexGuard<'_, Held> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Let go of everything with `up`: buttons first, where each was last at,
    /// then keys, last pressed first. Returns what was held.
    pub(super) fn release_all_with(&self, mut up: impl FnMut(HeldInput)) -> Vec<HeldInput> {
        let mut held = self.lock();
        let (mut released, keys): (Vec<_>, Vec<_>) = std::mem::take(&mut held.inputs)
            .into_iter()
            .rev()
            .map(|(_, input)| input)
            .partition(|input| matches!(input, HeldInput::Button(..)));
        released.extend(keys);
        released.iter().copied().for_each(&mut up);
        released
    }
}

/// Post the down of `input` once `admit` allows it, and track it from then on.
///
/// `admit` and `post` run under the tracker's lock. A stop is on record before
/// the listener releases anything, so a down is either posted in time to be
/// released or refused.
pub(super) fn press<'a>(
    tracker: Option<&'a HeldInputs>,
    input: HeldInput,
    admit: impl FnOnce() -> anyhow::Result<()>,
    post: impl FnOnce() -> anyhow::Result<()>,
) -> anyhow::Result<Hold<'a>> {
    let mut held = tracker.map(|tracker| (tracker, tracker.lock()));
    admit()?;
    post()?;
    Ok(Hold(held.as_mut().map(|(tracker, held)| {
        let id = held.next_id;
        held.next_id += 1;
        held.inputs.push((id, input));
        (*tracker, id)
    })))
}

/// One input that is down. Whoever pressed it calls [`Hold::release`].
#[must_use = "a hold that is not released leaves its input down"]
pub(super) struct Hold<'a>(Option<(&'a HeldInputs, u64)>);

impl Hold<'_> {
    /// Post a move of the held button to `point`, unless it was let go of.
    pub(super) fn drag(
        &self,
        point: (f64, f64),
        admit: impl FnOnce() -> anyhow::Result<()>,
        post: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let Some((tracker, id)) = self.0 else {
            admit()?;
            return post();
        };
        let mut held = tracker.lock();
        admit()?;
        let Some((_, HeldInput::Button(_, at))) =
            held.inputs.iter_mut().find(|(held, _)| *held == id)
        else {
            anyhow::bail!("the button was already released");
        };
        post()?;
        *at = point;
        Ok(())
    }

    /// Post the up, unless the kill switch already did.
    pub(super) fn release<T>(self, post: impl FnOnce() -> T) -> Option<T> {
        let Some((tracker, id)) = self.0 else {
            return Some(post());
        };
        let mut held = tracker.lock();
        let index = held.inputs.iter().position(|(held, _)| *held == id)?;
        held.inputs.remove(index);
        Some(post())
    }
}

/// Post the up of `input` to the HID queue, tagged as the driver's, so the
/// listener that asked for it does not take it for the person's.
fn post_up(input: HeldInput) {
    // A unit test must never put input on the desktop it runs on.
    if cfg!(test) {
        return;
    }
    let Ok(source) = agent_event_source() else {
        return;
    };
    let event = match input {
        HeldInput::Button(button, (x, y)) => CGEvent::new_mouse_event(
            source,
            mouse::event_type(button, PointerKind::Up),
            CGPoint::new(x, y),
            mouse::cg_button(button),
        ),
        HeldInput::Key(key_code) => CGEvent::new_keyboard_event(source, key_code, false),
    };
    if let Ok(event) = event {
        event.set_flags(CGEventFlags::CGEventFlagNull);
        event.post(CGEventTapLocation::HID);
    }
}

/// Release every key and mouse button the driver holds on the HID queue.
pub(super) fn release_all() -> Vec<HeldInput> {
    HID_QUEUE.release_all_with(post_up)
}

#[cfg(test)]
mod tests {
    use super::*;
    use HeldInput::{Button, Key};

    const COMMAND: HeldInput = Key(55);
    const SHIFT: HeldInput = Key(56);

    fn down(tracker: &HeldInputs, input: HeldInput) -> Hold<'_> {
        press(Some(tracker), input, || Ok(()), || Ok(())).unwrap()
    }

    fn release_all(tracker: &HeldInputs) -> Vec<HeldInput> {
        let mut ups = Vec::new();
        let released = tracker.release_all_with(|input| ups.push(input));
        assert_eq!(released, ups);
        ups
    }

    #[test]
    fn each_hold_gets_one_up_whoever_releases_first() {
        // The gesture first.
        let tracker = HeldInputs::new();
        let hold = down(&tracker, COMMAND);
        assert!(hold.release(|| ()).is_some());
        assert_eq!(release_all(&tracker), []);

        // The kill switch first.
        let hold = down(&tracker, COMMAND);
        assert_eq!(release_all(&tracker), [COMMAND]);
        assert!(hold.release(|| ()).is_none(), "posted a second up");
        assert_eq!(release_all(&tracker), []);
    }

    #[test]
    fn a_hold_from_before_a_release_does_not_drop_a_newer_one() {
        let tracker = HeldInputs::new();
        let stale = down(&tracker, COMMAND);
        release_all(&tracker);
        let _current = down(&tracker, COMMAND);
        assert!(stale.release(|| ()).is_none());
        assert_eq!(release_all(&tracker), [COMMAND]);
    }

    #[test]
    fn a_down_that_was_not_posted_is_not_held() {
        let tracker = HeldInputs::new();
        let refused = press(
            Some(&tracker),
            COMMAND,
            || anyhow::bail!("stopped"),
            || panic!("posted a refused down"),
        );
        assert!(refused.is_err());
        let failed = press(
            Some(&tracker),
            COMMAND,
            || Ok(()),
            || anyhow::bail!("no event"),
        );
        assert!(failed.is_err());
        assert_eq!(release_all(&tracker), []);
    }

    #[test]
    fn buttons_go_up_where_they_last_were_and_before_the_keys() {
        let tracker = HeldInputs::new();
        let _shift = down(&tracker, SHIFT);
        let _command = down(&tracker, COMMAND);
        let button = down(&tracker, Button(PointerButton::Left, (10.0, 20.0)));
        button.drag((55.0, 66.0), || Ok(()), || Ok(())).unwrap();
        assert!(button
            .drag((99.0, 99.0), || anyhow::bail!("stopped"), || Ok(()))
            .is_err());
        assert_eq!(
            release_all(&tracker),
            [Button(PointerButton::Left, (55.0, 66.0)), COMMAND, SHIFT]
        );
        assert!(button
            .drag(
                (1.0, 1.0),
                || Ok(()),
                || panic!("dragged a released button")
            )
            .is_err());
    }

    #[test]
    fn an_unarmed_hold_always_posts_its_own_up() {
        let hold = press(None, COMMAND, || Ok(()), || Ok(())).unwrap();
        assert!(hold.release(|| ()).is_some());
    }
}
