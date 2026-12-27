// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Why background `type_text` that names no field is refused in a window that
//! holds no keyboard focus. Characters posted to a top-level frame are
//! silently dropped unless the frame itself handles text input, so native code
//! posts them only where exactly one field can take them.

/// Reason untargeted background `type_text` cannot safely post to the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UntargetedTextRefusal {
    NoTextControl,
    MultipleControls(usize),
    FocusedElsewhereOnThread,
    ChromiumHostUnfocused,
}

/// The published words of a background `type_text` that names no field in an
/// unfocused window without an unambiguous native text target: the reason, the
/// message, what to do, why the foreground would work, and how many fields
/// there are, if they were counted.
pub(crate) fn unfocused_text_words(
    target_class: &str,
    refusal: UntargetedTextRefusal,
) -> (
    &'static str,
    String,
    &'static str,
    &'static str,
    Option<usize>,
) {
    match refusal {
        UntargetedTextRefusal::NoTextControl => (
            "unfocused_no_text_control",
            format!(
                "Background type_text refused: window class '{target_class}' has no focused \
                 control and no single writable native text control, so posting to the \
                 top-level frame would drop the text. No input was sent. Pass element_token \
                 (from get_window_state) or x,y, click a field first, or retry with \
                 delivery_mode:\"foreground\"."
            ),
            "Pass element_token (from get_window_state) or x,y to target a field, click a \
             field first, or retry with delivery_mode:\"foreground\".",
            "no control in the target window holds keyboard focus and no writable native text \
             control could be inferred; target a field or retry with delivery_mode:\"foreground\".",
            Some(0usize),
        ),
        UntargetedTextRefusal::MultipleControls(count) => (
            "unfocused_multiple_text_controls",
            format!(
                "Background type_text refused: window class '{target_class}' has no focused \
                 control and contains {count} writable native text controls, so the target \
                 field is ambiguous and posting to the top-level frame would drop the text. \
                 No input was sent. Pass element_token (from get_window_state) or x,y to \
                 choose a field, or retry with delivery_mode:\"foreground\"."
            ),
            "Pass element_token (from get_window_state) or x,y to choose one of the text \
             fields, or retry with delivery_mode:\"foreground\".",
            "no control in the target window holds keyboard focus and multiple writable native \
             text controls exist; pass element_token or x,y, or retry with \
             delivery_mode:\"foreground\".",
            Some(count),
        ),
        UntargetedTextRefusal::FocusedElsewhereOnThread => (
            "focus_on_other_window",
            format!(
                "Background type_text refused: window class '{target_class}' has no focused \
                 control because another window on its UI thread currently holds keyboard \
                 focus, so posting to this frame would drop the text. No input was sent. \
                 Pass element_token (from get_window_state) or x,y for the control in this \
                 window, or retry with delivery_mode:\"foreground\"."
            ),
            "Pass element_token (from get_window_state) or x,y to target a control in this \
             window, or retry with delivery_mode:\"foreground\".",
            "another window on the target's UI thread holds keyboard focus; pass element_token \
             or x,y, or retry with delivery_mode:\"foreground\".",
            None,
        ),
        UntargetedTextRefusal::ChromiumHostUnfocused => (
            "unfocused_chromium_host",
            format!(
                "Background type_text refused: window class '{target_class}' hosts embedded \
                 web content and has no focused control, so posting to the outer frame would \
                 drop the text. No input was sent. Pass element_token (from \
                 get_window_state) or x,y to focus the field, or retry with \
                 delivery_mode:\"foreground\"."
            ),
            "Pass element_token (from get_window_state) or x,y to focus the target field, or \
             retry with delivery_mode:\"foreground\".",
            "the window hosts embedded web content and has no focused control; pass \
             element_token or x,y, or retry with delivery_mode:\"foreground\".",
            None,
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action_record::ActionExecutionRecord;
    use crate::os_backend::{NoBackground, Refusal};
    use cua_driver_contract::ActionEffect;
    use serde_json::json;

    const FRAME: u64 = 0x100;
    #[test]
    fn refusal_results_carry_background_unavailable_contract_and_next_step() {
        let args = json!({"pid": 42, "window_id": FRAME, "text": "hello"});
        let cases = [
            (
                UntargetedTextRefusal::NoTextControl,
                "unfocused_no_text_control",
                Some(0),
            ),
            (
                UntargetedTextRefusal::MultipleControls(3),
                "unfocused_multiple_text_controls",
                Some(3),
            ),
            (
                UntargetedTextRefusal::FocusedElsewhereOnThread,
                "focus_on_other_window",
                None,
            ),
            (
                UntargetedTextRefusal::ChromiumHostUnfocused,
                "unfocused_chromium_host",
                None,
            ),
        ];
        for (refusal, expected_reason, expected_count) in cases {
            let result = Refusal::from(NoBackground::UnfocusedText {
                window: FRAME,
                class: "CuaEditTest".into(),
                why: refusal,
            });
            let text = result.to_string();
            let structured = result.fields();
            assert_eq!(structured["code"], "background_unavailable");
            assert_eq!(structured["effect"], "refused");
            assert_eq!(structured["event_kind"], "text_input");
            assert_eq!(structured["window_id"], FRAME);
            assert_eq!(structured["target_class"], "CuaEditTest");
            assert_eq!(structured["reason"], expected_reason);
            assert_eq!(
                structured
                    .get("usable_text_controls")
                    .and_then(|v| v.as_u64()),
                expected_count
            );
            assert_eq!(structured["escalation"]["recommended"], "foreground");
            let suggestion = structured["suggestion"].as_str().expect("suggestion");
            assert!(suggestion.contains("element_token"), "{suggestion}");
            assert!(
                suggestion.contains("delivery_mode:\"foreground\""),
                "{suggestion}"
            );

            let record = ActionExecutionRecord::from_legacy("type_text", &args, &structured)
                .expect("refusal normalizes");
            let public = record.public_result().expect("public ActionResult");
            assert_eq!(public.effect, ActionEffect::Refused);
            assert_eq!(
                public.error.map(|e| e.code),
                Some("background_unavailable".to_owned())
            );

            assert!(text.contains("No input was sent."), "{text}");
            assert!(text.contains("element_token"), "{text}");
            assert!(!text.contains("Sent "), "{text}");
        }
    }
}
