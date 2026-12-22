// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! CoreGraphics sources for synthetic input, independent of keyboard layout,
//! and the mark that tells the driver's events from the person's.
//!
//! Events created from [`agent_event_source`] always carry
//! [`AGENT_EVENT_SOURCE_USER_DATA`] in `kCGEventSourceUserData`, a field the
//! system reserves for the poster and does not interpret. Events built another
//! way, such as those AppKit makes, are tagged as they are posted, and only
//! while the human-preemption listener ([`super::preemption`]) runs: it must
//! never take one of the driver's events for the person's.

use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicBool, Ordering};

use core_graphics::{
    event::{CGEvent, CGEventTapLocation, EventField},
    event_source::{CGEventSource, CGEventSourceStateID},
    sys::CGEventSourceRef,
};
use foreign_types::ForeignType;

/// Passive listeners can identify driver events by `kCGEventSourceUserData`.
pub use cua_driver_core::preemption::AGENT_EVENT_SOURCE_USER_DATA;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: CGEventSourceRef, seconds: f64);
    fn CGEventSourceSetUserData(source: CGEventSourceRef, data: i64);
}

/// Tagged source for posted events. It also turns off the default suppression of
/// local input after each post, but only for events created from it: routes that
/// need a NULL source get the tag alone, from [`stamp_agent_event`].
pub(crate) fn agent_event_source() -> anyhow::Result<CGEventSource> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
    // SAFETY: the freshly created source is live and confined to this thread.
    unsafe {
        // The default is 250 ms.
        CGEventSourceSetLocalEventsSuppressionInterval(source.as_ptr(), 0.0);
        CGEventSourceSetUserData(source.as_ptr(), AGENT_EVENT_SOURCE_USER_DATA);
    }
    Ok(source)
}

static TAGGING: AtomicBool = AtomicBool::new(false);

/// Start tagging every outgoing event. Called once the listener is running.
pub(super) fn enable_tagging() {
    TAGGING.store(true, Ordering::Release);
}

/// Tag an event created from a NULL source, which some routes need for its
/// combined-session state. This sets only the tag: the suppression interval
/// belongs to the source, so these events keep the system default.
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
    use core_graphics::geometry::CGPoint;

    extern "C" {
        fn CGEventSourceGetLocalEventsSuppressionInterval(source: CGEventSourceRef) -> f64;
        fn CGEventSourceGetUserData(source: CGEventSourceRef) -> i64;
    }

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

    #[test]
    fn synthetic_source_disables_suppression_and_tags_unposted_events() {
        let source = agent_event_source().unwrap();
        unsafe {
            assert_eq!(
                CGEventSourceGetLocalEventsSuppressionInterval(source.as_ptr()),
                0.0
            );
            assert_eq!(
                CGEventSourceGetUserData(source.as_ptr()),
                AGENT_EVENT_SOURCE_USER_DATA
            );
        }
        for event in [
            CGEvent::new_keyboard_event(source.clone(), 0, true).unwrap(),
            CGEvent::new_mouse_event(
                source.clone(),
                CGEventType::MouseMoved,
                CGPoint::new(1.0, 2.0),
                CGMouseButton::Left,
            )
            .unwrap(),
            CGEvent::new_scroll_event(source, ScrollEventUnit::LINE, 2, 1, 0, 0).unwrap(),
        ] {
            assert_eq!(
                event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA),
                AGENT_EVENT_SOURCE_USER_DATA
            );
        }
    }
}
