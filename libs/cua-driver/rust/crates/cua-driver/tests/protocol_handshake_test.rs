// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! MCP JSON-RPC tools/list roster and tool-error surface tests.
//!
//! The registered-tools roster and the unknown-tool / unknown-action error
//! surfaces. The initialize envelope, version fields, and unknown-method error
//! are owned by `compatibility_contract_test`; per-tool capability and
//! annotation fields by `schema_consistency_test`. Split out of the old
//! monolithic `mcp_protocol_test.rs`; mac/windows pairs are merged into one fn
//! that branches only where the platforms genuinely differ.

#![cfg(any(target_os = "macos", target_os = "windows"))]

use cua_driver_testkit::RawDriver;

#[test]
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn all_expected_tools_registered() {
    //! Verify that all tools from the reference implementation are registered.
    //! Adding a new tool to the reference requires adding it to this list.
    let Some(mut d) = RawDriver::spawn() else {
        return;
    };

    d.send(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    d.recv();

    d.send(&serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let resp = d.recv();
    let tools = resp["result"]["tools"].as_array().expect("tools array");
    let names: std::collections::HashSet<&str> =
        tools.iter().filter_map(|t| t["name"].as_str()).collect();

    // Baseline roster that must be registered on every platform.
    let expected: &[&str] = &[
        "list_apps",
        "list_windows",
        "get_window_state",
        "launch_app",
        "click",
        "hover",
        "type_text",
        "press_key",
        "set_value",
        "scroll",
        "get_desktop_state",
        "set_agent_cursor",
        "get_agent_cursor_state",
        "check_permissions",
        "get_config",
        "set_config",
        "start_recording",
        "stop_recording",
        "get_recording_state",
        "run_steps",
    ];
    for removed in [
        "page",
        "double_click",
        "right_click",
        "hotkey",
        "mouse_button_down",
        "mouse_button_up",
        "mouse_drag",
        "zoom",
        "get_screen_size",
        "get_cursor_position",
        "move_cursor",
        "get_guide",
        "set_agent_cursor_enabled",
        "set_agent_cursor_motion",
        "set_agent_cursor_badge",
        "set_agent_cursor_theme",
    ] {
        assert!(!names.contains(&removed), "obsolete tool {removed}");
    }
    for name in expected {
        assert!(
            names.contains(name),
            "Missing tool: {name}  (registered: {names:?})"
        );
    }
}

#[test]
#[cfg(any(target_os = "macos", target_os = "windows"))]
fn tools_call_unknown_tool() {
    let Some(mut d) = RawDriver::spawn() else {
        return;
    };

    d.send(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    d.recv();

    d.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": { "name": "nonexistent_tool", "arguments": {} }
    }));
    let resp = d.recv();
    // Error should be in the content with isError=true, not a protocol error.
    let is_error = resp["result"]["isError"].as_bool().unwrap_or(false);
    assert!(is_error, "Expected isError=true for unknown tool");
    assert_eq!(
        resp["result"]["content"][0]["text"],
        "Unknown tool: nonexistent_tool"
    );
}
