// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! CoreGraphics sources for synthetic input, and marking the driver's own
//! events.
//!
//! Two things live here:
//!
//! 1. [`agent_event_source`] — the tagged source for posted events. It also
//!    turns off the default suppression of local input after each post, but
//!    only for events created from it: routes that need a NULL source get the
//!    tag alone, from [`stamp_agent_event`].
//! 2. The tagging gate the human-preemption listener ([`super::preemption`])
//!    turns on. While it is listening, every event the driver hands to the OS
//!    carries [`AGENT_EVENT_SOURCE_USER_DATA`] in `kCGEventSourceUserData`, a
//!    field the system reserves for the poster and does not interpret. That is
//!    how the listener tells the person's input from the driver's own.

use std::sync::atomic::{AtomicBool, Ordering};

use core_graphics::{
    event::{CGEvent, CGEventTapLocation, EventField},
    event_source::{CGEventSource, CGEventSourceStateID},
    sys::CGEventSourceRef,
};
use foreign_types::ForeignType;

/// Passive listeners can identify driver events by `kCGEventSourceUserData`.
///
/// The value lives in the core crate: the macOS listener and the core state
/// machine must agree on it, so there is one definition.
pub use cua_driver_core::preemption::AGENT_EVENT_SOURCE_USER_DATA;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: CGEventSourceRef, seconds: f64);
    fn CGEventSourceSetUserData(source: CGEventSourceRef, data: i64);
}

/// Whether outgoing events are tagged. Off until a listener runs, so a
/// process that does not listen posts exactly the events it posted before.
static TAGGING: AtomicBool = AtomicBool::new(false);

/// Start tagging outgoing events. Called once the listener is running.
pub(super) fn enable_tagging() {
    TAGGING.store(true, Ordering::Release);
}

/// Tagged source for posted events. It also turns off the default suppression
/// of local input after each post, but only for events created from it: routes
/// that need a NULL source get the tag alone, from [`stamp_agent_event`].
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

/// Tag an event created from a NULL source, which some routes need for its
/// combined-session state. This sets only the tag: the suppression interval
/// belongs to the source, so these events keep the system default.
pub(super) fn stamp_agent_event(event: &CGEvent) {
    event.set_integer_value_field(
        EventField::EVENT_SOURCE_USER_DATA,
        AGENT_EVENT_SOURCE_USER_DATA,
    );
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

/// Post `event` to the global HID queue, tagged as the driver's.
pub(crate) fn post_hid(event: &CGEvent) {
    tag_outgoing(event);
    event.post(CGEventTapLocation::HID);
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::{
        event::{CGEventType, CGMouseButton, ScrollEventUnit},
        geometry::CGPoint,
    };

    extern "C" {
        fn CGEventSourceGetLocalEventsSuppressionInterval(source: CGEventSourceRef) -> f64;
        fn CGEventSourceGetUserData(source: CGEventSourceRef) -> i64;
    }

    #[test]
    fn synthetic_source_disables_suppression_and_tags_unposted_events() {
        let source = agent_event_source().expect("event source");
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
    }

    #[test]
    fn the_tag_spells_cua_agnt() {
        assert_eq!(
            AGENT_EVENT_SOURCE_USER_DATA,
            i64::from_be_bytes(*b"CUA_AGNT")
        );
    }

    /// Read the tag the way the listener does: through the raw field, not a
    /// `CGEvent` wrapper.
    fn carries_the_tag(event: &CGEvent) -> bool {
        event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA)
            == AGENT_EVENT_SOURCE_USER_DATA
    }

    #[test]
    fn a_stamped_event_of_every_class_reads_back_as_the_drivers() {
        // The source is not `Copy`, so each event gets its own.
        let key = CGEvent::new_keyboard_event(
            CGEventSource::new(CGEventSourceStateID::Private).expect("event source"),
            0,
            true,
        )
        .expect("key event");
        let mouse = CGEvent::new_mouse_event(
            CGEventSource::new(CGEventSourceStateID::Private).expect("event source"),
            CGEventType::MouseMoved,
            CGPoint::new(10.0, 20.0),
            CGMouseButton::Left,
        )
        .expect("mouse event");
        let scroll = CGEvent::new_scroll_event(
            CGEventSource::new(CGEventSourceStateID::Private).expect("event source"),
            ScrollEventUnit::LINE,
            1,
            1,
            0,
            0,
        )
        .expect("scroll event");
        for event in [key, mouse, scroll] {
            assert!(!carries_the_tag(&event), "a fresh event is untagged");
            stamp_agent_event(&event);
            assert!(carries_the_tag(&event));
        }
    }

    #[test]
    fn events_are_left_alone_while_nothing_listens() {
        let event = CGEvent::new_keyboard_event(
            CGEventSource::new(CGEventSourceStateID::Private).expect("event source"),
            0,
            true,
        )
        .expect("key event");
        tag_when(false, &event);
        assert!(!carries_the_tag(&event));
        tag_when(true, &event);
        assert!(carries_the_tag(&event));
    }

    #[test]
    fn the_tag_survives_a_copy_of_the_event() {
        let event = CGEvent::new_keyboard_event(
            CGEventSource::new(CGEventSourceStateID::Private).expect("event source"),
            0,
            true,
        )
        .expect("key event");
        stamp_agent_event(&event);
        assert!(carries_the_tag(&event.clone()));
    }
}
