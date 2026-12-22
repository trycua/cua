// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Secure Event Input is session-wide, not a TCC grant or a property of a PID.

use cua_driver_core::protocol::ToolResult;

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

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum SecureInputError {
    #[error(
        "Secure Event Input is active. Wait until it ends before sending synthetic keystrokes."
    )]
    Active,
    #[error(
        "Could not verify Secure Event Input state. Retry when the main thread is responsive."
    )]
    Unavailable,
}

impl SecureInputError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            Self::Active => "secure_event_input_active",
            Self::Unavailable => "secure_event_input_unavailable",
        }
    }

    pub(crate) fn result(self, path: &str) -> ToolResult {
        ToolResult::error(self.to_string()).with_structured(serde_json::json!({
            "code": self.code(), "path": path, "effect": "refused",
            "delivery": "not_sent", "dispatched": false,
            "secure_event_input_enabled": (self == Self::Active).then_some(true),
        }))
    }
}

#[cfg(test)]
thread_local! {
    // Scoped to the keyboard test sink; never depend on the host's password fields.
    pub(super) static TEST_SECURE_INPUT: std::cell::Cell<Option<bool>> = const { std::cell::Cell::new(None) };
}

pub(crate) fn check_keystrokes() -> Result<(), SecureInputError> {
    #[cfg(test)]
    if let Some(enabled) = TEST_SECURE_INPUT.get() {
        return keystroke_policy(Some(enabled));
    }
    keystroke_policy(secure_event_input_enabled())
}

fn keystroke_policy(enabled: Option<bool>) -> Result<(), SecureInputError> {
    match enabled {
        Some(false) => Ok(()),
        Some(true) => Err(SecureInputError::Active),
        None => Err(SecureInputError::Unavailable),
    }
}

/// Preserve both structured refusals through the keyboard primitives' errors.
pub(crate) fn keyboard_refusal(error: &anyhow::Error, path: &str) -> Option<ToolResult> {
    error
        .downcast_ref::<SecureInputError>()
        .map(|e| e.result(path))
        .or_else(|| crate::security_prompt::tool_result(error))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_known_inactive_allows_keystrokes() {
        assert_eq!(keystroke_policy(Some(false)), Ok(()));
        assert_eq!(keystroke_policy(None), Err(SecureInputError::Unavailable));
        let error = anyhow::Error::new(keystroke_policy(Some(true)).unwrap_err()).context("typing");
        let refusal = keyboard_refusal(&error, "hid").unwrap();
        assert_eq!(refusal.is_error, Some(true));
        let data = refusal.structured_content.unwrap();
        assert_eq!(data["code"], "secure_event_input_active");
        assert_eq!(data["secure_event_input_enabled"], true);
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["delivery"], "not_sent");
        assert_eq!(data["dispatched"], false);
    }
}
