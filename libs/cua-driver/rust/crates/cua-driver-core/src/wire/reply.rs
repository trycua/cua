// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::protocol::{Content, ToolResult};
use serde_json::Value;
pub(super) fn checked_action(
    result: &ToolResult,
) -> Result<cua_driver_contract::ActionResult, String> {
    let action = result
        .action_record
        .as_ref()
        .ok_or_else(|| "successful action omitted its internal execution record".to_owned())?;
    let mut public = action
        .public_result()
        .map_err(|error| format!("invalid internal execution record: {error:?}"))?;
    // Some MCP clients (Claude Code among them) hand the model only
    // `structuredContent` when it is present and drop the text blocks. The
    // producer's text is the only place the resolved points, the element hit,
    // popups, focus outcome and follow-up calls are spelled out, so the
    // closed contract carries it as `summary`.
    public.summary = result.content.iter().find_map(|content| match content {
        Content::Text { text, .. } if !text.trim().is_empty() => Some(text.clone()),
        _ => None,
    });
    public
        .validate_invariants()
        .map_err(|error| format!("invalid public projection: {error}"))?;
    Ok(public)
}

pub(crate) fn publish_action_result(result: &mut ToolResult) -> Result<(), String> {
    let public = checked_action(result)?;
    let structured =
        serde_json::to_value(public).map_err(|error| format!("projection failed: {error}"))?;
    // The breaking contract narrows machine-readable structured content. Keep
    // the outer ToolResult text/images intact for human diagnostics, refusal
    // messages, recording, and clients that intentionally degrade to
    // raw content.
    result.structured_content = Some(structured);
    Ok(())
}

pub(crate) fn restore_public_runtime_result(result: &mut ToolResult, runtime_prefix: &str) {
    for content in &mut result.content {
        if let Content::Text { text, .. } = content {
            *text = text.replace(runtime_prefix, "");
        }
    }
    let mut key_collision = false;
    if let Some(structured) = result.structured_content.as_mut() {
        key_collision = restore_public_runtime_value(structured, runtime_prefix);
    }
    if key_collision {
        *result = ToolResult::error(
            "internal runtime namespace restoration produced a duplicate output key",
        )
        .with_structured(serde_json::json!({
            "code": "runtime_output_key_collision",
        }));
    }
}

pub(crate) fn restore_public_runtime_value(value: &mut Value, runtime_prefix: &str) -> bool {
    match value {
        Value::String(text) => {
            *text = text.replace(runtime_prefix, "");
            false
        }
        Value::Array(values) => {
            let mut collision = false;
            for value in values {
                collision |= restore_public_runtime_value(value, runtime_prefix);
            }
            collision
        }
        Value::Object(values) => {
            let original = std::mem::take(values);
            let mut collision = false;
            for (key, mut value) in original {
                collision |= restore_public_runtime_value(&mut value, runtime_prefix);
                collision |= values
                    .insert(key.replace(runtime_prefix, ""), value)
                    .is_some();
            }
            collision
        }
        _ => false,
    }
}

pub fn session_ended_refusal(public_label: Option<&str>) -> ToolResult {
    let message = match public_label {
        Some(label) => format!(
            "session '{label}' has ended; call start_session with session '{label}' to start it again, or use a new session label"
        ),
        None => "this transport's unnamed session has ended; call start_session without a session label to start a new one".to_owned(),
    };
    protected_refusal("session_ended", &message)
}

/// The refusal for a late call from a transport that has closed, on a label.
pub(crate) fn transport_closed_refusal() -> ToolResult {
    protected_refusal(
        "session_unavailable",
        "session is not available to this transport",
    )
}

/// The refusal for a call on a session that is live but held by another
/// transport, such as a label a `cua-driver mcp` process started and a
/// `cua-driver call` then names. The session has not ended, so the
/// `session_ended` recovery (`start_session` with the same label) would be
/// refused too.
pub(crate) fn session_owned_by_other_transport_refusal(
    public_label: Option<&str>,
    holder: crate::session::SessionTransport,
) -> ToolResult {
    let holder = holder.as_str();
    let message = match public_label {
        Some(label) => format!(
            "session '{label}' is live on another connection ({holder}); make this call from that connection, or use a new session label here"
        ),
        None => format!(
            "this session is live on another connection ({holder}); make this call from that connection"
        ),
    };
    let mut result = protected_refusal("session_owned_by_other_transport", &message);
    if let Some(refusal) = result
        .structured_content
        .as_mut()
        .and_then(|structured| structured.get_mut("refusal"))
        .and_then(Value::as_object_mut)
    {
        refusal.insert("owner_transport".to_owned(), Value::from(holder));
    }
    result
}

/// The refusal for a call its context or its session does not admit.
pub(crate) fn protected_refusal(code: &str, message: &str) -> ToolResult {
    ToolResult::error(message).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": {
            "code": code,
            "message": message,
        }
    }))
}

pub(crate) fn is_existing_profile_prepare(tool_name: &str, args: &Value) -> bool {
    tool_name == "browser_prepare"
        && args
            .get("strategy")
            .and_then(|strategy| strategy.get("kind"))
            .and_then(Value::as_str)
            == Some("existing_profile")
}

pub(crate) fn recording_args_for(tool_name: &str, args: &Value) -> Value {
    // CDP parameters can contain credentials, executable code, or page data.
    if tool_name == "browser_cdp" {
        return serde_json::json!({"method": args["method"]});
    }
    let mut redacted = args.clone();
    if let Some(arguments) = redacted.as_object_mut() {
        match tool_name {
            "browser_prepare" => {
                arguments.remove("_transport_session_id");
            }
            "clipboard_write" => {
                for field in ["text", "image_path", "file_path"] {
                    if arguments.contains_key(field) {
                        arguments.insert(field.to_owned(), Value::String("[redacted]".to_owned()));
                    }
                }
            }
            _ => {}
        }
    }
    redacted
}
