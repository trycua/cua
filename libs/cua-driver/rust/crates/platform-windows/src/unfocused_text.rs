// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Routing and refusal contract for untargeted background `type_text` on an
//! unfocused Windows window.
//!
//! When a window has no keyboard focus on its UI threads (for example after
//! `SW_SHOWNOACTIVATE`), posting `WM_CHAR` to the top-level frame is silently
//! dropped unless the frame itself handles text input. If the window is not a
//! Chromium/WebView host and contains exactly one visible, enabled, writable
//! native text control, `type_text` posts directly to that control. Otherwise
//! it refuses with `background_unavailable` instead of posting to the frame
//! and reporting characters as sent.
//!
//! Kept free of Win32 types so the routing and contract unit tests run on
//! every host.

use cua_driver_core::delivery::background_unavailable_result_with_suggestion;
use cua_driver_core::protocol::ToolResult;
use serde_json::json;

/// Observation of a target window's UI-thread focus state and usable native
/// text controls for untargeted background `type_text`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnfocusedTextProbe {
    /// Focus could not be queried reliably (null/invalid HWND, destroyed
    /// child, or `GetGUIThreadInfo` failure). Keep the existing route so the
    /// normal Win32 path handles or errors on it.
    Unknown,
    /// The target frame itself or one of its descendant windows holds keyboard
    /// focus on its UI thread.
    FocusedInWindow,
    /// Neither the target frame nor any descendant holds focus, while another
    /// window on one of the frame's UI threads (a sibling window, owned
    /// dialog, or popup menu) currently holds keyboard focus.
    FocusedElsewhereOnThread,
    /// No UI thread of the frame or its descendants holds focus, and the frame
    /// itself is a visible, enabled, writable text control belonging to the
    /// target process.
    FrameIsTextControl,
    /// No UI thread holds focus, and exactly one descendant is a usable text
    /// control belonging to the target process.
    SoleControl(u64),
    /// No UI thread holds focus, and two or more descendants are usable text
    /// controls belonging to the target process.
    MultipleControls(usize),
    /// No UI thread holds focus, the frame is not a usable text control, and
    /// zero descendants are usable text controls belonging to the target
    /// process.
    NoControl,
}

/// Reason untargeted background `type_text` cannot safely post to the frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UntargetedTextRefusal {
    NoTextControl,
    MultipleControls(usize),
    FocusedElsewhereOnThread,
    ChromiumHostUnfocused,
}

/// Chosen dispatch path for background `type_text`'s `WM_CHAR` stage.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UntargetedTextRoute {
    /// Keep the existing `post_type_text_with_delay(hwnd, ...)` route and
    /// focused-element read-back.
    UseFrame,
    /// Post directly to this unfocused text control (the sole usable
    /// descendant, or the frame itself when it is a usable text control) and
    /// skip pid-scoped focused-element read-back so another window's focus is
    /// never read as this control's value.
    DirectUnfocusedControl(u64),
    /// Refuse with `background_unavailable` before posting any message.
    Refuse(UntargetedTextRefusal),
}

/// Decide how background `type_text` should route text during its `WM_CHAR`
/// stage.
///
/// Calls that already name an element (`element_token`) or point (`x,y`) keep
/// the existing route without probing. Windows hosting Chromium/WebView
/// content are never routed to a lone native edit beside the page (such as an
/// address bar), and are refused when nothing in the window holds focus so
/// text is not silently dropped on the outer host frame.
pub(crate) fn decide_untargeted_background_text_route(
    targeted: bool,
    frame_hwnd: u64,
    hosts_chromium: impl FnOnce() -> bool,
    probe: impl FnOnce() -> UnfocusedTextProbe,
) -> UntargetedTextRoute {
    if targeted {
        return UntargetedTextRoute::UseFrame;
    }
    match probe() {
        UnfocusedTextProbe::Unknown | UnfocusedTextProbe::FocusedInWindow => {
            UntargetedTextRoute::UseFrame
        }
        UnfocusedTextProbe::FocusedElsewhereOnThread => {
            UntargetedTextRoute::Refuse(UntargetedTextRefusal::FocusedElsewhereOnThread)
        }
        UnfocusedTextProbe::FrameIsTextControl => {
            UntargetedTextRoute::DirectUnfocusedControl(frame_hwnd)
        }
        other => {
            if hosts_chromium() {
                return UntargetedTextRoute::Refuse(UntargetedTextRefusal::ChromiumHostUnfocused);
            }
            match other {
                UnfocusedTextProbe::SoleControl(control) => {
                    UntargetedTextRoute::DirectUnfocusedControl(control)
                }
                UnfocusedTextProbe::MultipleControls(count) => {
                    UntargetedTextRoute::Refuse(UntargetedTextRefusal::MultipleControls(count))
                }
                UnfocusedTextProbe::NoControl => {
                    UntargetedTextRoute::Refuse(UntargetedTextRefusal::NoTextControl)
                }
                UnfocusedTextProbe::Unknown
                | UnfocusedTextProbe::FocusedInWindow
                | UnfocusedTextProbe::FocusedElsewhereOnThread
                | UnfocusedTextProbe::FrameIsTextControl => unreachable!(),
            }
        }
    }
}

/// Build the structured `background_unavailable` refusal returned when an
/// unfocused window has no unambiguous native text target for untargeted
/// background `type_text`.
pub(crate) fn unfocused_text_refusal_result(
    hwnd: u64,
    target_class: &str,
    refusal: UntargetedTextRefusal,
) -> ToolResult {
    let (reason, message, suggestion, escalation_reason, usable_count) = match refusal {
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
    };
    let mut fields = json!({
        "window_id": hwnd,
        "target_class": target_class,
        "event_kind": "text_input",
        "reason": reason,
    });
    if let Some(count) = usable_count {
        fields["usable_text_controls"] = json!(count);
    }
    background_unavailable_result_with_suggestion(
        message,
        "background_unavailable",
        escalation_reason,
        fields,
        suggestion,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_contract::ActionEffect;
    use cua_driver_core::action_record::ActionExecutionRecord;
    use cua_driver_core::protocol::Content;
    use cua_driver_core::recovery_hint::{annotate, Seed};

    const FRAME: u64 = 0x100;
    const EDIT: u64 = 0x200;

    #[test]
    fn targeted_calls_keep_existing_route_without_probing() {
        let route = decide_untargeted_background_text_route(
            true,
            FRAME,
            || panic!("targeted call must not check chromium host"),
            || panic!("targeted call must not probe focus"),
        );
        assert_eq!(route, UntargetedTextRoute::UseFrame);
    }

    #[test]
    fn focused_or_unreadable_windows_keep_existing_route() {
        for probe in [
            UnfocusedTextProbe::FocusedInWindow,
            UnfocusedTextProbe::Unknown,
        ] {
            let route = decide_untargeted_background_text_route(
                false,
                FRAME,
                || panic!("must not inspect chromium host when probe is {probe:?}"),
                || probe,
            );
            assert_eq!(route, UntargetedTextRoute::UseFrame, "{probe:?}");
        }
    }

    #[test]
    fn unfocused_sole_editor_and_frame_editor_route_directly() {
        assert_eq!(
            decide_untargeted_background_text_route(
                false,
                FRAME,
                || false,
                || UnfocusedTextProbe::SoleControl(EDIT),
            ),
            UntargetedTextRoute::DirectUnfocusedControl(EDIT)
        );
        assert_eq!(
            decide_untargeted_background_text_route(
                false,
                FRAME,
                || panic!("a usable text-control frame does not check chromium"),
                || UnfocusedTextProbe::FrameIsTextControl,
            ),
            UntargetedTextRoute::DirectUnfocusedControl(FRAME)
        );
    }

    #[test]
    fn unfocused_window_without_sole_editor_refuses_with_specific_reason() {
        assert_eq!(
            decide_untargeted_background_text_route(
                false,
                FRAME,
                || false,
                || UnfocusedTextProbe::NoControl,
            ),
            UntargetedTextRoute::Refuse(UntargetedTextRefusal::NoTextControl)
        );
        assert_eq!(
            decide_untargeted_background_text_route(
                false,
                FRAME,
                || false,
                || UnfocusedTextProbe::MultipleControls(2),
            ),
            UntargetedTextRoute::Refuse(UntargetedTextRefusal::MultipleControls(2))
        );
        assert_eq!(
            decide_untargeted_background_text_route(
                false,
                FRAME,
                || panic!("focus elsewhere refuses without checking chromium"),
                || UnfocusedTextProbe::FocusedElsewhereOnThread,
            ),
            UntargetedTextRoute::Refuse(UntargetedTextRefusal::FocusedElsewhereOnThread)
        );
    }

    #[test]
    fn unfocused_chromium_host_refuses_instead_of_picking_native_edit_or_dropping() {
        for probe in [
            UnfocusedTextProbe::SoleControl(EDIT),
            UnfocusedTextProbe::MultipleControls(2),
            UnfocusedTextProbe::NoControl,
        ] {
            assert_eq!(
                decide_untargeted_background_text_route(false, FRAME, || true, || probe),
                UntargetedTextRoute::Refuse(UntargetedTextRefusal::ChromiumHostUnfocused),
                "{probe:?}"
            );
        }
    }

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
            let mut result = unfocused_text_refusal_result(FRAME, "CuaEditTest", refusal);
            assert_eq!(result.is_error, Some(true), "{refusal:?}");
            let structured = result
                .structured_content
                .as_ref()
                .expect("structured refusal");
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
            let suggestion = structured["suggestion"]
                .as_str()
                .expect("suggestion")
                .to_owned();
            assert!(suggestion.contains("element_token"), "{suggestion}");
            assert!(
                suggestion.contains("delivery_mode:\"foreground\""),
                "{suggestion}"
            );

            let record = ActionExecutionRecord::from_legacy("type_text", &args, structured)
                .expect("refusal normalizes");
            let public = record.public_result().expect("public ActionResult");
            assert_eq!(public.effect, ActionEffect::Refused);
            assert_eq!(
                public.error.map(|e| e.code),
                Some("background_unavailable".to_owned())
            );

            annotate("type_text", &Seed::default(), &mut result);
            let annotated = result.structured_content.as_ref().expect("annotated");
            assert!(annotated.get("hint").and_then(|v| v.as_str()).is_some());
            assert_eq!(annotated["suggestion"], suggestion);
            let Content::Text { text, .. } = &result.content[0] else {
                panic!("expected text content");
            };
            assert!(text.contains("No input was sent."), "{text}");
            assert!(!text.contains("Sent "), "{text}");
        }
    }
}
