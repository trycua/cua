// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Read-only state of Secure Event Input, which is session-wide, not a TCC
//! grant or a property of a PID.
//!
//! While any app has it on (a focused password field turns it on), macOS hides
//! key presses from event taps and other listeners. It does not gate posting,
//! so report it and never use it to refuse input.

/// Carbon marks this query as not thread safe. Use the same main-queue or
/// serialized CLI execution as the other HIToolbox calls. Never cache it:
/// focusing a password field can change the answer between two calls.
pub fn secure_event_input_enabled() -> Option<bool> {
    #[link(name = "Carbon", kind = "framework")]
    extern "C" {
        fn IsSecureEventInputEnabled() -> u8;
    }
    super::input_source::run(|| unsafe { IsSecureEventInputEnabled() != 0 })
}
