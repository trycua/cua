// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Marking the driver's own input events.
//!
//! The human-preemption listener ([`super::preemption`]) has to tell the
//! person's input from the driver's. While it is listening, every event the
//! driver hands to the OS carries [`AGENT_EVENT_SOURCE_USER_DATA`] in
//! `kCGEventSourceUserData`, a field the system reserves for the poster and
//! does not interpret.
//!
//! Events are tagged only while the listener runs. A process that does not
//! listen posts exactly the events it posted before.

use std::sync::atomic::{AtomicBool, Ordering};

use std::mem::ManuallyDrop;

use core_graphics::event::{CGEvent, CGEventTapLocation, EventField};
use foreign_types::ForeignType;

pub use cua_driver_core::preemption::AGENT_EVENT_SOURCE_USER_DATA;

static TAGGING: AtomicBool = AtomicBool::new(false);

/// Start tagging outgoing events. Called once the listener is running.
pub(super) fn enable_tagging() {
    TAGGING.store(true, Ordering::Release);
}

/// Put the driver's tag on `event`.
pub fn stamp_agent_event(event: &CGEvent) {
    event.set_integer_value_field(
        EventField::EVENT_SOURCE_USER_DATA,
        AGENT_EVENT_SOURCE_USER_DATA,
    );
}

/// Whether `event` carries the driver's tag.
pub fn is_agent_event(event: &CGEvent) -> bool {
    event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA)
        == AGENT_EVENT_SOURCE_USER_DATA
}

fn tag_when(tagging: bool, event: &CGEvent) {
    if tagging {
        stamp_agent_event(event);
    }
}

/// Tag an event that is about to be posted, when the listener is running.
/// Every post path calls this as its last step before the OS.
pub(crate) fn tag_outgoing(event: &CGEvent) {
    tag_when(TAGGING.load(Ordering::Acquire), event);
}

/// [`tag_outgoing`] for a `CGEventRef` the caller keeps.
///
/// # Safety
/// `event` must be a live `CGEventRef`.
pub(crate) unsafe fn tag_outgoing_raw(event: *mut std::ffi::c_void) {
    tag_outgoing(&ManuallyDrop::new(CGEvent::from_ptr(event.cast())));
}

/// Post `event` to the global HID queue, tagged as the driver's.
pub(crate) fn post_hid(event: &CGEvent) {
    tag_outgoing(event);
    event.post(CGEventTapLocation::HID);
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::event::{CGEventType, CGMouseButton, ScrollEventUnit};
    use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
    use core_graphics::geometry::CGPoint;

    fn source() -> CGEventSource {
        CGEventSource::new(CGEventSourceStateID::Private).expect("event source")
    }

    #[test]
    fn the_tag_spells_cua_agnt() {
        assert_eq!(
            AGENT_EVENT_SOURCE_USER_DATA,
            i64::from_be_bytes(*b"CUA_AGNT")
        );
    }

    #[test]
    fn a_stamped_event_of_every_class_reads_back_as_the_drivers() {
        let key = CGEvent::new_keyboard_event(source(), 0, true).expect("key event");
        let mouse = CGEvent::new_mouse_event(
            source(),
            CGEventType::MouseMoved,
            CGPoint::new(10.0, 20.0),
            CGMouseButton::Left,
        )
        .expect("mouse event");
        let scroll = CGEvent::new_scroll_event(source(), ScrollEventUnit::LINE, 1, 1, 0, 0)
            .expect("scroll event");
        for event in [key, mouse, scroll] {
            assert!(!is_agent_event(&event), "a fresh event is untagged");
            stamp_agent_event(&event);
            assert!(is_agent_event(&event));
        }
    }

    #[test]
    fn events_are_left_alone_while_nothing_listens() {
        let event = CGEvent::new_keyboard_event(source(), 0, true).expect("key event");
        tag_when(false, &event);
        assert!(!is_agent_event(&event));
        tag_when(true, &event);
        assert!(is_agent_event(&event));
    }

    #[test]
    fn the_tag_survives_a_copy_of_the_event() {
        let event = CGEvent::new_keyboard_event(source(), 0, true).expect("key event");
        stamp_agent_event(&event);
        assert!(is_agent_event(&event.clone()));
    }
}
