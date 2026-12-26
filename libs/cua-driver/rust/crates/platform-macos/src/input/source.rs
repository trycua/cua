// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! CoreGraphics sources for synthetic input, independent of keyboard layout.

use core_graphics::{
    event::{CGEvent, EventField},
    event_source::{CGEventSource, CGEventSourceStateID},
    sys::CGEventSourceRef,
};
use foreign_types::ForeignType;

/// Passive listeners can identify driver events by `kCGEventSourceUserData`.
/// Human preemption reads the same tag, so the core crate defines it.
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

/// Tag an event created from a NULL source, which some routes need for its
/// combined-session state. This sets only the tag: the suppression interval
/// belongs to the source, so these events keep the system default.
pub(super) fn stamp_agent_event(event: &CGEvent) {
    event.set_integer_value_field(
        EventField::EVENT_SOURCE_USER_DATA,
        AGENT_EVENT_SOURCE_USER_DATA,
    );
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
