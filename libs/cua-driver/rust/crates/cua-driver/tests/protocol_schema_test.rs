// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure `tools/list` schema-shape assertions.
//!
//! These never invoke a tool — they only inspect the advertised schemas: that
//! every tool keeps its top-level schema provider-compatible, that every
//! advertised `enum` is string-only, the `list_windows.on_screen_only` knob,
//! element targeting by token only, and delivery and scope enums. Every advertised top-level parameter
//! must carry a non-empty description: the generated Cua Driver MCP reference
//! renders it verbatim.

#![cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]

use cua_driver_testkit::RawDriver;
use std::collections::BTreeSet;

/// Gemini function calling accepts `enum` only on string schemas and rejects
/// the whole request otherwise, so one boolean or numeric enum in any
/// advertised schema breaks every call from that client (#4220).
fn assert_string_enums(value: &serde_json::Value, path: &str) {
    match value {
        serde_json::Value::Object(map) => {
            if let Some(values) = map.get("enum") {
                let values = values
                    .as_array()
                    .unwrap_or_else(|| panic!("{path}.enum must be an array: {values}"));
                for (index, item) in values.iter().enumerate() {
                    assert!(
                        item.is_string(),
                        "{path}.enum[{index}] must be a string for Gemini-compatible clients: {item}"
                    );
                }
            }
            for (key, child) in map {
                assert_string_enums(child, &format!("{path}.{key}"));
            }
        }
        serde_json::Value::Array(items) => {
            for (index, item) in items.iter().enumerate() {
                assert_string_enums(item, &format!("{path}[{index}]"));
            }
        }
        _ => {}
    }
}

#[test]
fn tools_list_schema_shape() {
    let mut d = RawDriver::spawn().expect("spawn source-built driver for schema test");
    d.send(&serde_json::json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    d.recv();

    d.send(&serde_json::json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}));
    let list_resp = d.recv();
    let tools = list_resp["result"]["tools"]
        .as_array()
        .expect("tools array");
    assert!(!tools.is_empty(), "tools/list must not be empty");
    assert!(
        list_resp["result"]["nextCursor"].is_null(),
        "unread tool page"
    );
    let names: BTreeSet<&str> = tools
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert_eq!(names.len(), tools.len(), "duplicate tool name");
    assert!(
        names.contains("run_steps"),
        "runtime-only batch tool missing"
    );
    assert!(
        names.contains("check_for_update"),
        "host update tool missing"
    );
    let platform = if cfg!(target_os = "macos") {
        cua_driver_contract::Platform::Macos
    } else if cfg!(target_os = "windows") {
        cua_driver_contract::Platform::Windows
    } else {
        cua_driver_contract::Platform::Linux
    };
    for tool in cua_driver_contract::manifest().tools {
        if tool.platforms.contains(&platform) {
            assert!(
                names.contains(tool.name.as_str()),
                "missing portable tool {}",
                tool.name
            );
        }
    }
    eprintln!("linted {} live tool input schemas", tools.len());

    let properties = |name: &str| {
        &tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} not found in tools/list"))["inputSchema"]
            ["properties"]
    };
    let mut undocumented = Vec::new();
    for tool in tools {
        let name = tool["name"].as_str().expect("tool name");
        let schema = &tool["inputSchema"];
        assert_eq!(
            schema["type"], "object",
            "{name} must advertise a plain object input schema"
        );
        if let Some(params) = schema["properties"].as_object() {
            for (param, param_schema) in params {
                let described = param_schema["description"]
                    .as_str()
                    .is_some_and(|text| !text.trim().is_empty());
                if !described {
                    undocumented.push(format!("{name}.{param}"));
                }
            }
        }
        for unsupported in ["anyOf", "oneOf", "allOf"] {
            assert!(
                schema.get(unsupported).is_none(),
                "{name} top-level {unsupported} is rejected by Bedrock: {schema}"
            );
        }
        assert_string_enums(&tool["outputSchema"], &format!("{name}.outputSchema"));
        let violations = cua_driver_testkit::vertex::input_schema_violations(schema);
        assert!(
            violations.is_empty(),
            "{name} inputSchema is outside the Vertex AI Schema object (#4798):\n{}",
            violations.join("\n")
        );
    }
    assert!(
        undocumented.is_empty(),
        "advertised parameters without a description (add one at the tool's schema source): {}",
        undocumented.join(", ")
    );
    let enum_contains = |schema: &serde_json::Value, expected: &str| {
        schema["enum"]
            .as_array()
            .map(|values| values.iter().any(|value| value.as_str() == Some(expected)))
            .unwrap_or(false)
    };

    let mut browser_names: Vec<_> = tools
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .filter(|name| {
            name.starts_with("browser_")
                || matches!(*name, "get_browser_state" | "select_browser_tab")
        })
        .collect();
    browser_names.sort_unstable();
    assert_eq!(
        browser_names,
        [
            "browser_cdp",
            "browser_prepare",
            "browser_window_tabs",
            "get_browser_state",
            "select_browser_tab",
        ]
    );
    let native = tools
        .iter()
        .find(|tool| tool["name"] == "browser_window_tabs")
        .unwrap();
    assert_eq!(native["annotations"]["readOnlyHint"], true);
    assert_eq!(
        native["inputSchema"]["required"],
        serde_json::json!(["pid", "window_id"])
    );
    let browser_state = tools
        .iter()
        .find(|tool| tool["name"] == "get_browser_state")
        .expect("get_browser_state not found in tools/list");
    assert_eq!(
        browser_state["annotations"]["readOnlyHint"], true,
        "get_browser_state must remain side-effect free"
    );
    let fields = [
        "pid",
        "window_id",
        "refresh_target_id",
        "session",
        "tab_id",
        "include_snapshot",
        "query",
        "include_screenshot",
        "region",
    ];
    for opt_in in ["include_snapshot", "include_screenshot"] {
        assert_eq!(properties("get_browser_state")[opt_in]["default"], false);
    }
    for tool in ["get_window_state", "get_desktop_state", "get_browser_state"] {
        let region = &properties(tool)["region"];
        assert_eq!(region["additionalProperties"], false);
        assert_eq!(
            region["required"],
            serde_json::json!(["x", "y", "width", "height"])
        );
    }
    assert_eq!(
        properties("click")["hold"]["enum"],
        serde_json::json!(["down", "up"])
    );
    assert_eq!(
        browser_state["inputSchema"]["properties"]
            .as_object()
            .unwrap()
            .len(),
        fields.len()
    );
    assert_eq!(
        browser_state["inputSchema"]["required"],
        serde_json::json!(["pid", "window_id"])
    );
    for field in fields {
        assert!(
            browser_state["inputSchema"]["properties"][field].is_object(),
            "get_browser_state schema missing {field}"
        );
    }
    for (name, required) in [
        ("browser_prepare", &[][..]),
        ("browser_cdp", &["target_id", "tab_id", "method"][..]),
        ("select_browser_tab", &["pid", "window_id", "tab_ref"][..]),
    ] {
        let tool = tools
            .iter()
            .find(|tool| tool["name"] == name)
            .unwrap_or_else(|| panic!("{name} not found in tools/list"));
        assert_eq!(
            tool["annotations"]["readOnlyHint"], false,
            "{name} must remain a mutation"
        );
        assert!(
            tool["inputSchema"]["properties"]["session"].is_object(),
            "{name} schema must expose the public session field"
        );
        let advertised = tool["inputSchema"]["required"]
            .as_array()
            .unwrap_or_else(|| panic!("{name} required fields missing"));
        for field in required {
            assert!(
                advertised.iter().any(|value| value.as_str() == Some(field)),
                "{name} schema missing required field {field}: {advertised:?}"
            );
        }
    }
    const DELIVERY_MODE_TOOLS: &[&str] = &[
        "click",
        "hover",
        "drag",
        "type_text",
        "press_key",
        "scroll",
        // Foreground may activate the window and open menus (Linux).
        "invoke_menu",
        // Trusted browser input may activate the browser window (Linux
        // Chromium); foreground accepts that.
        "browser_cdp",
        // Existing-profile attachment that would bring the browser forward
        // (macOS Chrome); foreground accepts that.
        "browser_prepare",
        // The batch's default for its steps' own delivery_mode.
        "run_steps",
        // macOS set_value has no delivery ladder.
        #[cfg(any(target_os = "linux", target_os = "windows"))]
        "set_value",
    ];
    for tool in DELIVERY_MODE_TOOLS {
        let delivery = &properties(tool)["delivery_mode"];
        assert!(
            enum_contains(delivery, "background") && enum_contains(delivery, "foreground"),
            "{tool}.delivery_mode should advertise background and foreground: {delivery:?}"
        );
    }
    let schema_tools: BTreeSet<&str> = tools
        .iter()
        .filter(|tool| tool["inputSchema"]["properties"]["delivery_mode"].is_object())
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    let expected_tools: BTreeSet<&str> = DELIVERY_MODE_TOOLS.iter().copied().collect();
    // The matching `input.delivery_mode` capability claim is owned by
    // `schema_consistency_test::registered_tool_contracts_match_on_active_backend`.
    assert_eq!(
        schema_tools, expected_tools,
        "unexpected delivery_mode schema set"
    );
    for action in ["click", "hover", "type_text", "press_key", "scroll", "drag"] {
        assert_eq!(
            properties(action)["capture_id"]["type"],
            "string",
            "{action}"
        );
        let scope = &properties(action)["scope"];
        assert!(
            enum_contains(scope, "window") && enum_contains(scope, "desktop"),
            "{action}.scope should advertise window and desktop: {scope:?}"
        );
    }

    // list_windows schema has on_screen_only.
    let lw = tools
        .iter()
        .find(|t| t["name"] == "list_windows")
        .expect("list_windows not found in tools/list");
    assert!(
        lw["inputSchema"]["properties"]["on_screen_only"].is_object(),
        "list_windows schema missing on_screen_only: {:?}",
        lw["inputSchema"]["properties"]
    );

    // Actions address an element by its opaque token only, never by an index
    // into a snapshot that may have changed.
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        let input = &tool["inputSchema"]["properties"];
        assert!(
            input["element_index"].is_null() && input["snapshot_id"].is_null(),
            "{name} accepts a mutable element reference"
        );
    }
    for tool in ["click", "scroll", "type_text", "press_key", "set_value"] {
        assert_eq!(
            properties(tool)["element_token"]["type"],
            "string",
            "{tool}"
        );
    }
    assert!(properties("invoke_menu")["path"].is_object());
    assert!(properties("invoke_menu")["element_token"].is_null());
}

fn update_cursor(mut driver: RawDriver) -> serde_json::Value {
    driver.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {}
    }));
    driver.recv();

    driver.send(&serde_json::json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "tools/call",
        "params": {
            "name": "set_agent_cursor",
            "arguments": {
                "session": "schema-cursor",
                "enabled": false,
                "badge": {"show_session_label": false}
            }
        }
    }));
    driver.recv()
}

#[test]
fn live_cursor_settings_require_a_renderer() {
    let response = update_cursor(RawDriver::spawn().expect("spawn source-built driver"));
    assert_eq!(response["result"]["isError"], true);
    let refusal = &response["result"]["structuredContent"];
    assert_eq!(refusal["code"], "facility_unavailable");
    assert_eq!(refusal["reason"], "not_enabled_by_host");
}

#[test]
#[ignore = "host desktop: requires a running overlay on an isolated display"]
fn cursor_settings_are_applied() {
    let response = update_cursor(
        RawDriver::spawn_with_overlay_and_env(&[]).expect("spawn driver with overlay"),
    );
    assert!(
        !response["result"]["isError"].as_bool().unwrap_or(false),
        "cursor update failed: {response:?}"
    );
    let structured = &response["result"]["structuredContent"];
    assert_eq!(structured["session"].as_str(), Some("schema-cursor"));
    assert_eq!(structured["enabled"].as_bool(), Some(false));
    assert_eq!(
        structured["badge"]["show_session_label"].as_bool(),
        Some(false)
    );
}
