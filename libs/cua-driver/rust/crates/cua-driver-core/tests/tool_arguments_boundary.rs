// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Regression coverage for the canonical dispatch boundary's handling of
//! malformed `arguments` values.
//!
//! The MCP contract types `arguments` as an object and `Request::tool_call`
//! substitutes `{}` when it is absent, but a client can still send any JSON
//! value. Found by the `registry_invoke` fuzz target: a non-object value for a
//! session-selecting tool reached an index assignment inside
//! `Wire::invoke_authorized` and panicked the dispatcher.

use cua_driver_core::protocol::ToolResult;
use cua_driver_core::restrictions::PermissionMode;

use cua_driver_core::wire::{ToolDef, Wire};
use serde_json::json;
use std::sync::Arc;

fn registry_with(name: &str) -> Arc<Wire> {
    let mut registry = Wire::new();
    registry.mode = PermissionMode::Unrestricted;
    registry.register_handler(
        ToolDef {
            name: name.to_owned(),
            description: "stub".to_owned(),
            input_schema: if name == "get_window_state" {
                json!({
                    "type": "object",
                    "properties": {
                        "pid": {"type": "integer"},
                        "window_id": {"type": "integer"},
                        "max_image_dimension": {"type": "integer", "minimum": 0}
                    },
                    "additionalProperties": false
                })
            } else {
                json!({"type": "object", "properties": {}})
            },
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        },
        |_args| async move { ToolResult::text("stub") },
    );
    Arc::new(registry)
}

#[tokio::test]
async fn window_state_rejects_invalid_screenshot_limits_before_dispatch() {
    let registry = registry_with("get_window_state");
    for invalid in [
        json!(-1),
        json!(1.5),
        json!(true),
        json!("bad"),
        json!(u64::from(u32::MAX) + 1),
    ] {
        let args = json!({"pid": 42, "window_id": 7, "max_image_dimension": invalid});
        let result = registry.invoke("get_window_state", args.clone()).await;
        assert_eq!(result.is_error, Some(true), "accepted {args}");
        let refusal = result.structured_content.expect("structured refusal");
        assert_eq!(refusal["code"], "invalid_arguments", "{args}");
        assert_eq!(refusal["tool"], "get_window_state");
        assert!(refusal["detail"]
            .as_str()
            .unwrap()
            .contains("max_image_dimension"));
    }
}

#[tokio::test]
async fn window_state_accepts_valid_caps_and_native_resolution_override() {
    let registry = registry_with("get_window_state");
    for cap in [
        None,
        Some(json!(0)),
        Some(json!(1)),
        Some(json!(1024)),
        Some(json!(u32::MAX)),
    ] {
        let mut args = json!({"pid": 42, "window_id": 7});
        if let Some(cap) = cap {
            args["max_image_dimension"] = cap;
        }
        let result = registry.invoke("get_window_state", args.clone()).await;
        assert_eq!(
            serde_json::to_value(result).unwrap(),
            serde_json::to_value(ToolResult::text("stub")).unwrap(),
            "valid arguments did not reach the backend: {args}"
        );
    }
}

#[tokio::test]
async fn non_object_arguments_for_a_session_selecting_tool_are_rejected_not_panicked() {
    let registry = registry_with("get_session");
    for arguments in [
        json!(true),
        json!(null),
        json!(7),
        json!("s"),
        json!([1, 2]),
    ] {
        let result = registry.invoke("get_session", arguments.clone()).await;
        assert_eq!(
            result.is_error,
            Some(true),
            "arguments {arguments} were accepted"
        );
        let structured = result.structured_content.expect("structured refusal");
        assert_eq!(
            structured["code"], "invalid_arguments",
            "arguments {arguments}"
        );
        assert_eq!(structured["tool"], "get_session");
    }
}

#[tokio::test]
async fn non_object_arguments_for_an_ordinary_tool_are_rejected_before_dispatch() {
    let registry = registry_with("get_desktop_state");
    let result = registry.invoke("get_desktop_state", json!("nope")).await;
    assert_eq!(result.is_error, Some(true));
    assert_eq!(
        result.structured_content.unwrap()["code"],
        "invalid_arguments"
    );
}

#[tokio::test]
async fn unknown_tool_still_wins_over_malformed_arguments() {
    let registry = registry_with("get_desktop_state");
    let result = registry.invoke("no_such_tool", json!(true)).await;
    assert_eq!(result.is_error, Some(true));
    let text = serde_json::to_string(&result.content).unwrap();
    assert!(text.contains("Unknown tool"), "{text}");
}
