// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a double Escape holds back outside the input events. The controller is
//! armed for the whole process, so this has its own test binary. It listens to
//! nothing, and sends nothing to any app or to the desktop.
#![cfg(target_os = "macos")]

use core_foundation::{base::TCFType, string::CFString};
use cua_driver_core::desktop_state::outside_stop;
use cua_driver_core::preemption::{
    self, monotonic_now_ms, PhysicalEventKind, PhysicalInputEvent, PreemptionController,
    MACOS_KEYCODE_ESCAPE,
};
use platform_macos::apple_events::run_script;
use platform_macos::apps::nsworkspace::{open_application, LaunchError, OpenConfig};
use platform_macos::ax::bindings::{
    kAXErrorAPIDisabled, perform_action, set_bool_attr_true, AXUIElementRef,
};
use std::sync::Arc;
use std::time::Duration;

fn double_escape(controller: &PreemptionController) {
    for _ in 0..2 {
        controller.record_physical_event(PhysicalInputEvent {
            kind: PhysicalEventKind::KeyDown {
                keycode: MACOS_KEYCODE_ESCAPE,
                is_autorepeat: false,
            },
            source_user_data: 0,
            timestamp_ms: monotonic_now_ms(),
        });
    }
}

#[test]
fn a_double_escape_holds_back_accessibility_scripts_and_launches_but_not_cleanup() {
    let controller = Arc::new(PreemptionController::default());
    preemption::arm(controller.clone());
    // Accessibility itself refuses a string as an element, with another error
    // than the one a stop gives.
    let string = CFString::new("not an element");
    let element = string.as_concrete_TypeRef() as AXUIElementRef;
    let ax = || unsafe {
        [
            perform_action(element, "AXPress"),
            set_bool_attr_true(element, "AXFocused"),
        ]
        .map(|error| error == kAXErrorAPIDisabled)
    };
    let script = || {
        run_script(
            "on run argv\nreturn item 1 of argv\nend run",
            &["ran"],
            Duration::from_secs(10),
        )
    };
    assert_eq!(ax(), [false, false]);
    assert_eq!(script().as_deref(), Ok("ran"));

    double_escape(&controller);
    assert_eq!(ax(), [true, true]);
    assert_eq!(script().unwrap_err().code, "double_escape_abort");
    let launched = open_application("/nonexistent/Nothing.app", &OpenConfig::default());
    assert!(
        matches!(launched, Err(LaunchError::Stopped(_))),
        "{launched:?}"
    );

    assert_eq!(outside_stop(ax), [false, false]);
    assert_eq!(outside_stop(script).as_deref(), Ok("ran"));
    preemption::disarm();
}
