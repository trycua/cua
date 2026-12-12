// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AX-only editing. Never dispatch the corresponding key or menu equivalent.

use crate::ax::{
    bindings::{
        copy_bool_attr, copy_string_attr, is_attribute_settable, kAXErrorSuccess, set_string_attr,
        AXUIElementRef,
    },
    exact_target::focused_element_in_window,
    snapshot::RetainedElement,
};
use core_foundation::base::CFRelease;
use cua_driver_core::{
    action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    },
    background_input::BackgroundAction,
    protocol::ToolResult,
    session_clipboard::{refusal, Edit, Selection, SessionClipboard},
    tool_args::ArgsExt,
};
use serde_json::{json, Value};

pub(super) async fn invoke(state: &super::ToolState, args: &Value, edit: Edit) -> ToolResult {
    match run(state, args, edit).await {
        Ok(()) => ToolResult::text("Session clipboard operation confirmed.").with_structured(json!({
            "path":"session_clipboard", "verified":true, "effect":"confirmed"
        })).with_action_record(ActionExecutionRecord::builder(
            ActionEffect::Confirmed, ActionTransport::MacosAxValue, RequestedDelivery::Background
        ).actual_delivery(ActualDelivery::Background).evidence(ActionEvidence {
            kind: EvidenceKind::AccessibilityReadback,
            detail: "AX selection matched the value and any edit was verified on the same element".into(),
        }).build().expect("verified AX edit")),
        Err(result) => result,
    }
}

async fn run(state: &super::ToolState, args: &Value, edit: Edit) -> Result<(), ToolResult> {
    if edit == Edit::Invalid {
        return Err(refusal("session_clipboard_invalid_chord"));
    }
    if args["scope"] == "desktop"
        || args["delivery_mode"] == "foreground"
        || args.get("x").is_some()
        || args.get("y").is_some()
    {
        return Err(refusal("session_clipboard_requires_background_target"));
    }
    let clipboard = SessionClipboard::for_call(args)
        .ok_or_else(|| refusal("session_clipboard_requires_session"))?;
    let pid = super::target_pid(state, args)?;
    let (_, window, element) = state
        .snapshots
        .resolve(pid, args)?
        .into_parts(args.opt_u64("window_id"));
    let window = super::native_window_id(window)?
        .ok_or_else(|| refusal("session_clipboard_requires_background_target"))?;
    let lease = super::gate_background_window_action(
        pid,
        window,
        element.as_ref().map(|e| e.as_ptr()),
        BackgroundAction::AxSemantic,
    )
    .await?;
    tokio::task::spawn_blocking(move || {
        let _lease = lease;
        let element = match element {
            Some(element) => element,
            None => unsafe {
                let focused =
                    focused_element_in_window(pid, window).ok_or("session_clipboard_no_focus")?;
                let retained = RetainedElement::retain(focused as usize);
                CFRelease(focused as _);
                retained
            },
        };
        if edit != Edit::Copy
            && (crate::terminal::is_terminal_pid(pid)
                || !super::type_text::ax_selected_text_insert_is_safe(
                    crate::input::pointer_toolkit::detect(pid),
                ))
        {
            return Err("session_clipboard_not_editable");
        }
        // The retained reference spans the entire read, write and verification.
        let target = element.as_ptr() as AXUIElementRef;
        let read = |name: &str| unsafe { copy_string_attr(target, name) };
        if !plain_text_target(
            read("AXRole").as_deref(),
            read("AXSubrole").as_deref(),
            read("AXDOMTag").as_deref(),
        ) || unsafe { copy_bool_attr(target, "AXProtectedContent") } == Some(true)
        {
            return Err("session_clipboard_unsupported_target");
        }
        let range = || unsafe { super::type_text::selected_range(target) };
        let (start_utf16, length_utf16) = range().ok_or("session_clipboard_invalid_selection")?;
        let value = read("AXValue").ok_or("session_clipboard_unsupported_target")?;
        let selected = if length_utf16 == 0 {
            String::new()
        } else {
            read("AXSelectedText").ok_or("session_clipboard_no_selection")?
        };
        let field = Selection {
            value,
            selected,
            start_utf16,
            length_utf16,
        };
        clipboard.apply(edit, field, |replacement, before| {
            if !unsafe { is_attribute_settable(target, "AXSelectedText") } {
                return Err("session_clipboard_not_editable");
            }
            if read("AXValue").as_ref() != Some(&before.value)
                || range() != Some((start_utf16, length_utf16))
            {
                return Err("session_clipboard_invalid_selection");
            }
            if unsafe { set_string_attr(target, "AXSelectedText", replacement) } != kAXErrorSuccess
            {
                return Err("session_clipboard_unverified");
            }
            read("AXValue").ok_or("session_clipboard_unverified")
        })
    })
    .await
    .map_err(|_| refusal("session_clipboard_unverified"))?
    .map_err(refusal)
}

// AXTextArea also represents rich documents and terminal grids. Require
// positive evidence of a plain multiline control before editing one.
fn plain_text_target(role: Option<&str>, subrole: Option<&str>, tag: Option<&str>) -> bool {
    subrole != Some("AXSecureTextField")
        && (matches!(role, Some("AXTextField" | "AXSearchField"))
            || (role == Some("AXTextArea")
                && tag.is_some_and(|s| s.eq_ignore_ascii_case("textarea"))))
}

#[cfg(test)]
#[test]
fn session_clipboard_requires_a_plain_text_control() {
    assert!(plain_text_target(Some("AXTextField"), None, None));
    assert!(plain_text_target(
        Some("AXTextArea"),
        None,
        Some("TEXTAREA")
    ));
    assert!(!plain_text_target(
        Some("AXTextField"),
        Some("AXSecureTextField"),
        None
    ));
    assert!(!plain_text_target(Some("AXTextArea"), None, None));
    assert!(!plain_text_target(Some("AXWebArea"), None, None));
}
