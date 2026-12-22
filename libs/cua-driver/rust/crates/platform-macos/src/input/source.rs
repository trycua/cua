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
pub const AGENT_EVENT_SOURCE_USER_DATA: i64 = i64::from_be_bytes(*b"CUA_AGNT");

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventSourceSetLocalEventsSuppressionInterval(source: CGEventSourceRef, seconds: f64);
    fn CGEventSourceSetUserData(source: CGEventSourceRef, data: i64);
}

pub(crate) fn agent_event_source() -> anyhow::Result<CGEventSource> {
    let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
        .map_err(|_| anyhow::anyhow!("CGEventSource::new failed"))?;
    // SAFETY: the freshly created source is live and confined to this thread.
    unsafe {
        // Don't suppress local input for the default 250 ms after each post.
        CGEventSourceSetLocalEventsSuppressionInterval(source.as_ptr(), 0.0);
        CGEventSourceSetUserData(source.as_ptr(), AGENT_EVENT_SOURCE_USER_DATA);
    }
    Ok(source)
}

/// Preserve the default combined-session state on paths that require a NULL source.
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
