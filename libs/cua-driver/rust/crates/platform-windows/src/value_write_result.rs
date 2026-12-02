// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What `set_value` may claim after a UIA `ValuePattern.SetValue` write.
//!
//! The write goes through the accessibility channel, not the control's input
//! path, and the driver sends the app no change notification of its own.
//! Whether the app's change handlers run is up to the control's UIA provider:
//! #7496 measured a multiline WinForms TextBox (.NET Framework) whose text
//! changed with no `TextChanged`, so its validation, dirty flags and auto-save
//! never ran, while a WPF TextBox does raise `TextChanged`. A read-back shows
//! whether the text was written; nothing the driver can observe shows the app
//! processed it. The result therefore stays `unverifiable`, like the
//! non-native combo route, `change_notified: false` says the driver sent none,
//! and the hint names the input path that reaches the control's own handlers.
//!
//! A password field's value is never echoed, requested or read back, matching
//! the snapshot redaction in `uia::redact_password_value`. When the
//! `IsPassword` query fails the status is unknown, and that redacts too.
//! Pure, so the table test runs on every host.

use serde_json::{json, Value};

/// The next step when the app has to react to the new value: keystrokes
/// reach the control's own input handling, a UIA value write may not.
pub(crate) const CHANGE_NOTIFICATION_HINT: &str =
    "The driver sent the app no change notification for this UIA value write, and some \
     controls raise none for it (a multiline WinForms TextBox on .NET Framework did not \
     raise TextChanged), so the app's validation, dirty flags or auto-save may not run. If the app has to \
     react to this value, focus the field and enter it with type_text (delivery_mode \
     \"foreground\" when background keystrokes do not reach it).";

/// Text and structured result for a `ValuePattern` write on element `idx`.
/// `readback` is the element's `CurrentValue` right after the write, `None`
/// when it could not be read. `is_password` is the element's `IsPassword`,
/// `None` when the query failed. Neither value appears in the result unless
/// the element said it is not a password field: an unknown status redacts.
pub(crate) fn value_pattern_set_result(
    idx: usize,
    requested: &str,
    readback: Option<&str>,
    is_password: Option<bool>,
) -> (String, Value) {
    let written = readback == Some(requested);
    let redact = is_password != Some(false);
    let text = if redact {
        let outcome = match readback {
            _ if written => "it reads back the value sent",
            Some(_) => "it reads back a different value (check with get_window_state)",
            None => "its value could not be read back (check with get_window_state)",
        };
        format!(
            "Sent a value to [{idx}] via UIA ValuePattern; {outcome}. The value is not shown \
             because the field is, or may be, a password field. {CHANGE_NOTIFICATION_HINT}"
        )
    } else {
        match readback {
            Some(seen) if written => format!(
                "Wrote '{seen}' to [{idx}] via UIA ValuePattern; it reads back '{seen}'. \
                 {CHANGE_NOTIFICATION_HINT}"
            ),
            Some(seen) => format!(
                "Sent '{requested}' to [{idx}] via UIA ValuePattern, but it reads back \
                 '{seen}' (the provider may publish its value later; check with \
                 get_window_state). {CHANGE_NOTIFICATION_HINT}"
            ),
            None => format!(
                "Sent '{requested}' to [{idx}] via UIA ValuePattern; its value could not be \
                 read back. Check with get_window_state. {CHANGE_NOTIFICATION_HINT}"
            ),
        }
    };
    let mut structured = json!({
        "path": "ax",
        "verified": false,
        "effect": "unverifiable",
        "written": written,
        "value_readback": if redact { None } else { readback },
        "change_notified": false,
        "hint": CHANGE_NOTIFICATION_HINT,
    });
    if redact {
        structured["value_redacted"] = json!(true);
    }
    (text, structured)
}

#[cfg(test)]
mod tests {
    use super::value_pattern_set_result;

    #[test]
    fn a_value_pattern_write_never_claims_the_app_was_notified() {
        for is_password in [Some(false), Some(true), None] {
            for (readback, written) in
                [(Some("hello"), true), (Some("stale"), false), (None, false)]
            {
                let case = format!("{readback:?} password={is_password:?}");
                let (text, structured) =
                    value_pattern_set_result(3, "hello", readback, is_password);
                assert_eq!(structured["verified"], false, "{case}");
                assert_eq!(structured["effect"], "unverifiable", "{case}");
                assert_eq!(structured["change_notified"], false, "{case}");
                assert_eq!(structured["written"], written, "{case}");
                assert_eq!(structured["path"], "ax", "{case}");
                assert!(
                    structured["hint"].as_str().unwrap().contains("type_text"),
                    "{case}"
                );
                assert!(text.contains("type_text"), "{text}");
                assert!(!text.starts_with('✅'), "{text}");
                if is_password != Some(false) {
                    // Neither the requested secret nor the read-back leaks,
                    // also when the IsPassword query failed.
                    let rendered = format!("{text}{structured}");
                    assert!(!rendered.contains("hello"), "{rendered}");
                    assert!(!rendered.contains("stale"), "{rendered}");
                    assert_eq!(structured["value_readback"], serde_json::Value::Null);
                    assert_eq!(structured["value_redacted"], true);
                } else {
                    assert_eq!(
                        structured["value_readback"],
                        serde_json::json!(readback),
                        "{case}"
                    );
                    assert!(structured.get("value_redacted").is_none(), "{case}");
                }
            }
        }
    }
}
