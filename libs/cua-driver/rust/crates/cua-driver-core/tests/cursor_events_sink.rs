// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Behaviour of the process-wide cursor-event sink slot.
//!
//! Separate test binary on purpose: `install_cursor_event_sink` and
//! `clear_cursor_event_sink` mutate a process-wide `RwLock` shared with every
//! `begin_tool` / `end_tool` call. Keeping sink-slot coverage out of the
//! `--lib` binary prevents parallel dispatch unit tests from leaking events
//! into the installed sink.
//!
//! The single `#[test]` below is deliberate for the same reason. Rust runs the
//! tests in a binary on parallel threads; splitting install, replacement, and
//! clear assertions into several tests would race over the shared slot.

use cua_driver_core::cursor_events::{
    begin_tool, clear_cursor_event_sink, end_tool, install_cursor_event_sink, CursorEvent,
    CursorEventPhase, CursorEventSink,
};
use serde_json::json;
use std::sync::{Arc, Mutex};

struct ClearSinkOnDrop;

impl Drop for ClearSinkOnDrop {
    fn drop(&mut self) {
        clear_cursor_event_sink();
    }
}

fn recording_sink() -> (Arc<Mutex<Vec<CursorEvent>>>, Arc<dyn CursorEventSink>) {
    let events = Arc::new(Mutex::new(Vec::new()));
    let captured = Arc::clone(&events);
    let sink = Arc::new(move |event| {
        captured
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(event);
    });
    (events, sink)
}

fn snapshot(events: &Mutex<Vec<CursorEvent>>) -> Vec<CursorEvent> {
    events
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

#[test]
fn global_sink_delivers_replaces_and_clears() {
    let _guard = ClearSinkOnDrop;

    let (first_events, first_sink) = recording_sink();
    install_cursor_event_sink(first_sink);

    let active = begin_tool("click", &json!({"session": "first", "x": 1, "y": 2}));
    assert!(
        active.is_some(),
        "click with an explicit session must start a cursor action"
    );
    end_tool(active);

    let first_before_replace = snapshot(&first_events);
    assert_eq!(
        first_before_replace.len(),
        2,
        "installed sink must receive both begin and end events"
    );
    assert!(matches!(
        &first_before_replace[0],
        CursorEvent::Action {
            session,
            phase: CursorEventPhase::Begin,
            ..
        } if session == "first"
    ));
    assert!(matches!(
        &first_before_replace[1],
        CursorEvent::Action {
            session,
            phase: CursorEventPhase::End,
            ..
        } if session == "first"
    ));

    // Reinstalling replaces the previous sink so the old sink receives nothing further.
    let (second_events, second_sink) = recording_sink();
    install_cursor_event_sink(second_sink);

    let active = begin_tool("click", &json!({"session": "second", "x": 3, "y": 4}));
    assert!(
        active.is_some(),
        "click with an explicit session must still start a cursor action after replacement"
    );
    end_tool(active);

    assert_eq!(
        snapshot(&first_events).len(),
        2,
        "replaced sink must not receive events emitted after reinstallation"
    );
    let second_before_clear = snapshot(&second_events);
    assert_eq!(
        second_before_clear.len(),
        2,
        "replacement sink must receive both begin and end events"
    );
    assert!(matches!(
        &second_before_clear[0],
        CursorEvent::Action {
            session,
            phase: CursorEventPhase::Begin,
            ..
        } if session == "second"
    ));
    assert!(matches!(
        &second_before_clear[1],
        CursorEvent::Action {
            session,
            phase: CursorEventPhase::End,
            ..
        } if session == "second"
    ));

    // Clearing the slot stops delivery completely.
    clear_cursor_event_sink();

    let active = begin_tool("click", &json!({"session": "after-clear", "x": 5, "y": 6}));
    assert!(
        active.is_some(),
        "click with an explicit session must still succeed after clearing the sink"
    );
    end_tool(active);

    assert_eq!(
        snapshot(&first_events).len(),
        2,
        "replaced sink must remain quiet after clear_cursor_event_sink"
    );
    assert_eq!(
        snapshot(&second_events).len(),
        2,
        "cleared sink must not receive events emitted after clear_cursor_event_sink"
    );
}
