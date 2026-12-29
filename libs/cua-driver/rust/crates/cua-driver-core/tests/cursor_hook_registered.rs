// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Behaviour of the cursor hook once an embedder has registered one.
//!
//! Separate binary from `cursor_hook_inert.rs` because `set_cursor_hook_fn`
//! backs onto a process-wide `OnceLock`: registration is irreversible, so the
//! registered and unregistered contracts cannot be asserted in one process.
//!
//! The single `#[test]` below is deliberate for the same reason. Rust runs the
//! tests in a binary on parallel threads; splitting these assertions into
//! several tests would race over the one-shot registration and the shared sink.

use cua_driver_core::cursor_hook::{cursor_hook_enabled, set_cursor_hook_fn, CursorHookEvent};
use cua_driver_os_api::cursor_hook::push_cursor_event;
use std::sync::{Arc, Mutex};

#[test]
fn the_first_registered_hook_keeps_the_stream() {
    let sink: Arc<Mutex<Vec<CursorHookEvent>>> = Arc::new(Mutex::new(Vec::new()));

    assert!(
        !cursor_hook_enabled(),
        "precondition: nothing registered yet in this process"
    );

    let recorder = Arc::clone(&sink);
    assert!(
        set_cursor_hook_fn(move |ev| recorder.lock().unwrap().push(ev)),
        "the first registration in a process must report that it took effect"
    );

    assert!(
        cursor_hook_enabled(),
        "after registration the hot-path check must report enabled"
    );

    // ── Re-registration is ignored, not honoured ──────────────────────────
    // Documented as "call once at startup". If a second registration silently
    // replaced the first, a library initialising late would steal the host's
    // cursor stream and the host would go blind with no error.
    let hijack = Arc::new(Mutex::new(0usize));
    let hijack_probe = Arc::clone(&hijack);
    assert!(
        !set_cursor_hook_fn(move |_| {
            *hijack_probe.lock().unwrap() += 1;
        }),
        "a second registration must REPORT that it did not take effect. \
         Silently returning as though it had is how a host ends up rendering \
         no pointers with no way to discover why it owns no stream"
    );
    // A platform adapter using the OS API must reach the hook registered through core.
    push_cursor_event(CursorHookEvent {
        cursor_id: "after-second-register".into(),
        x: 0.0,
        y: 0.0,
        pressed: false,
    });
    assert_eq!(
        *hijack.lock().unwrap(),
        0,
        "a second set_cursor_hook_fn must be ignored"
    );
    assert_eq!(
        sink.lock().unwrap().len(),
        1,
        "the originally registered hook must keep receiving events"
    );
}
