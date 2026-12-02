// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What `set_value` may claim after a UIA `ValuePattern.SetValue` write.
//!
//! The write goes through the accessibility channel, not the control's input
//! path. A Win32 or WinForms edit then holds the new text, but the app gets no
//! `EN_CHANGE` / `TextChanged`, so validation, dirty flags and auto-save never
//! run (#7496); a WPF provider does raise `TextChanged`. A read-back can show
//! the text was written; nothing the driver can observe shows the app
//! processed it, so `change_notified` reports what the driver sent: nothing. The result therefore stays
//! `unverifiable` with `change_notified: false`, like the non-native combo
//! route, and names the input path that does notify the app.
//! Pure, so the table test runs on every host.

use serde_json::{json, Value};

/// The next step when the app has to react to the new value: keystrokes
/// reach the control's own input handling, a UIA value write does not.
pub(crate) const CHANGE_NOTIFICATION_HINT: &str =
    "The driver sent the app no change notification, and a Win32 or WinForms edit raises \
     none for a UIA value write (no EN_CHANGE or TextChanged), so validation, dirty flags and \
     auto-save may not run. If the app has to react to this value, focus the field and enter \
     it with type_text (delivery_mode \"foreground\" when background keystrokes do not reach \
     it).";

/// Text and structured result for a `ValuePattern` write on element `idx`.
/// `readback` is the element's `CurrentValue` right after the write, `None`
/// when it could not be read.
pub(crate) fn value_pattern_set_result(
    idx: usize,
    requested: &str,
    readback: Option<&str>,
) -> (String, Value) {
    let written = readback == Some(requested);
    let text = match readback {
        Some(seen) if written => format!(
            "Wrote '{seen}' to [{idx}] via UIA ValuePattern; it reads back '{seen}'. \
             {CHANGE_NOTIFICATION_HINT}"
        ),
        Some(seen) => format!(
            "Sent '{requested}' to [{idx}] via UIA ValuePattern, but it reads back '{seen}' \
             (the provider may publish its value later; check with get_window_state). \
             {CHANGE_NOTIFICATION_HINT}"
        ),
        None => format!(
            "Sent '{requested}' to [{idx}] via UIA ValuePattern; its value could not be read \
             back. Check with get_window_state. {CHANGE_NOTIFICATION_HINT}"
        ),
    };
    let structured = json!({
        "path": "ax",
        "verified": false,
        "effect": "unverifiable",
        "written": written,
        "value_readback": readback,
        "change_notified": false,
        "hint": CHANGE_NOTIFICATION_HINT,
    });
    (text, structured)
}

#[cfg(test)]
mod tests {
    use super::value_pattern_set_result;

    #[test]
    fn a_value_pattern_write_never_claims_the_app_was_notified() {
        for (readback, written) in [(Some("hello"), true), (Some("stale"), false), (None, false)] {
            let (text, structured) = value_pattern_set_result(3, "hello", readback);
            assert_eq!(structured["verified"], false, "{readback:?}");
            assert_eq!(structured["effect"], "unverifiable", "{readback:?}");
            assert_eq!(structured["change_notified"], false, "{readback:?}");
            assert_eq!(structured["written"], written, "{readback:?}");
            assert_eq!(structured["path"], "ax");
            assert_eq!(
                structured["value_readback"],
                serde_json::json!(readback),
                "{readback:?}"
            );
            assert!(
                structured["hint"].as_str().unwrap().contains("type_text"),
                "{readback:?}"
            );
            assert!(text.contains("type_text"), "{text}");
            assert!(!text.starts_with('✅'), "{text}");
        }
    }
}
