// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Opt-in event provenance test. Posts only a modifier-state notification with
//! unchanged flags: no key characters, mouse clicks, or app activations.
#![cfg(target_os = "macos")]

use core_graphics::event::{CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, EventField};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use platform_macos::focus_arbiter::UndoWatch;
use std::time::Duration;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn AXIsProcessTrusted() -> bool;
    fn CGEventSourceFlagsState(state: i32) -> u64;
}

fn unchanged_modifier_notice() {
    assert!(
        unsafe { AXIsProcessTrusted() },
        "native fixture requires Accessibility"
    );
    let event = CGEvent::new(CGEventSource::new(CGEventSourceStateID::Private).unwrap()).unwrap();
    event.set_type(CGEventType::FlagsChanged);
    let flags =
        unsafe { CGEventSourceFlagsState(CGEventSourceStateID::CombinedSessionState as i32) };
    event.set_flags(CGEventFlags::from_bits_truncate(flags));
    assert_eq!(
        event.get_integer_value_field(EventField::EVENT_SOURCE_UNIX_PROCESS_ID),
        i64::from(std::process::id())
    );
    event.post(CGEventTapLocation::Session);
}

#[test]
#[ignore = "helper for native provenance test; posts a modifier notification"]
fn external_modifier_notice() {
    unchanged_modifier_notice();
}

#[test]
#[ignore = "native Accessibility/event-tap test; run on a quiet disposable desktop"]
fn native_watch_distinguishes_driver_input_and_retains_delayed_external_input() {
    assert!(
        unsafe { AXIsProcessTrusted() },
        "native fixture requires Accessibility"
    );
    // Initialize before the quiet period, so a prior click cannot be confused
    // with the activity injected by this fixture.
    let _ = UndoWatch::arm();
    for delayed in [false, true] {
        std::thread::sleep(Duration::from_millis(1200));
        let watch = UndoWatch::arm();
        assert!(
            watch.is_armed(),
            "observer unavailable or desktop was not quiet"
        );
        unchanged_modifier_notice();
        std::thread::sleep(Duration::from_millis(100));
        assert!(
            watch.is_armed(),
            "driver's own event must not suppress correction"
        );
        let cloned = watch.clone();
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "external_modifier_notice",
                "--ignored",
                "--nocapture",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        if delayed {
            // Do not consult the watch until the old one-second rule would
            // have forgotten the input entirely.
            std::thread::sleep(Duration::from_millis(1300));
        }
        assert!(
            !watch.is_armed(),
            "external input must disarm even the first delayed decision"
        );
        assert!(
            !cloned.is_armed(),
            "all action clones must leave the switch alone"
        );
    }
}

#[test]
#[ignore = "requires two disposable AppKit sentinel apps and Accessibility"]
fn native_restoration_preserves_user_selected_app() {
    use platform_macos::focus_steal::FocusStealPreventer;
    use platform_macos::input::skylight;
    let root = std::path::PathBuf::from(
        std::env::var_os("CUA_FOCUS_FIXTURE_ROOT").expect("start disposable AppKit fixture"),
    );
    let status = |role: &str| -> serde_json::Value {
        serde_json::from_slice(&std::fs::read(root.join(format!("{role}.json"))).unwrap()).unwrap()
    };
    let a = status("A")["pid"].as_i64().unwrap() as i32;
    let b = status("B")["pid"].as_i64().unwrap() as i32;
    let activate =
        |role: &str| std::fs::write(root.join(format!("{role}.command")), "activate").unwrap();
    let wait_front = |pid: i32| {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while status("A")["front"].as_i64() != Some(i64::from(pid)) {
            assert!(
                std::time::Instant::now() < deadline,
                "independent fixture did not observe foreground pid {pid}"
            );
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    let external = || {
        assert!(std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "external_modifier_notice", "--ignored"])
            .status()
            .unwrap()
            .success());
    };
    let _ = UndoWatch::arm();
    activate("A");
    wait_front(a);
    std::thread::sleep(Duration::from_millis(1200));
    let a_window = skylight::key_window_of_pid(a).expect("A has a key window");
    let control = UndoWatch::arm();
    assert!(
        control.is_armed(),
        "observer unavailable or desktop not quiet"
    );
    activate("B");
    wait_front(b);
    let b_window = skylight::key_window_of_pid(b).expect("B has a key window");
    assert!(platform_macos::key_focus_guard::revert_now(b, a, &control));
    wait_front(a);
    // Exercise the same window IDs and posting route while the watch is valid.
    assert!(skylight::restore_focus_after_without_raise(
        a,
        Some(a_window),
        b,
        b_window,
        &control
    ));
    for delayed in [false, true] {
        std::thread::sleep(Duration::from_millis(1200));
        let watch = UndoWatch::arm();
        assert!(watch.is_armed());
        let lease = FocusStealPreventer::begin_suppression_for(
            None,
            a,
            "native focus fixture",
            watch.clone(),
        );
        external();
        if delayed {
            std::thread::sleep(Duration::from_millis(1300));
        }
        activate("B");
        wait_front(b);
        // A pending window lookup or queued pixel action can finish after
        // the switch. Even valid window IDs must not authorize stale input.
        assert_eq!(skylight::key_window_of_pid(b), Some(b_window));
        assert!(!skylight::return_key_to(a, a_window, &watch));
        assert!(!skylight::restore_focus_after_without_raise(
            a,
            Some(a_window),
            b,
            b_window,
            &watch
        ));
        // Neither the immediate target guard nor the asynchronous activation
        // observer may put A back after external switch input.
        assert!(!platform_macos::key_focus_guard::revert_now(b, a, &watch));
        std::thread::sleep(Duration::from_millis(1200));
        assert_eq!(status("A")["front"].as_i64(), Some(i64::from(b)));
        drop(lease);
        activate("A");
        wait_front(a);
    }
}
