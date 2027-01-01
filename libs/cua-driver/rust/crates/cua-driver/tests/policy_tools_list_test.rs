// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Permission policy must shape the MCP tool roster as well as invocation.

#![cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]

use std::collections::HashSet;

use cua_driver_testkit::RawDriver;
use serde_json::json;

#[test]
fn tools_list_hides_policy_denied_tools_and_calls_stay_denied() {
    let directory = tempfile::tempdir().expect("temporary policy directory");
    let policy_path = directory.path().join("policy.yaml");
    // `get_config` is unconditionally allowed via `allow.tools`.
    // `get_window_state` is conditionally allowed via `allow.rules` with a
    // constraint.  Both must appear in `tools/list` because `tools/list`
    // should not hide tools that are *potentially* allowed.
    // `list_apps` is explicitly denied and must be absent.
    std::fs::write(
        &policy_path,
        "allow:\n  tools: [get_config]\n  rules:\n    - tool: get_window_state\n      constraints:\n        window_id: {\"allowed\": [0]}\ndeny:\n  tools: [list_apps]\n",
    )
    .expect("write permission policy");
    let policy = policy_path.display().to_string();

    let Some(mut driver) = RawDriver::spawn_with_env(&[("CUA_DRIVER_POLICY_FILE", &policy)]) else {
        return;
    };

    driver.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    driver.recv();

    driver.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let response = driver.recv();
    let names: HashSet<&str> = response["result"]["tools"]
        .as_array()
        .expect("tools/list tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    assert!(
        names.contains("get_config"),
        "unconditionally allowed tool must remain listed"
    );
    assert!(
        names.contains("get_window_state"),
        "rule-conditionally allowed tool must remain listed even though empty-arg evaluation would deny it"
    );
    assert!(
        !names.contains("list_apps"),
        "policy-denied tool must not be advertised"
    );

    driver.send(&json!({
        "jsonrpc":"2.0",
        "id":3,
        "method":"tools/call",
        "params":{"name":"list_apps","arguments":{}}
    }));
    let response = driver.recv();
    assert_eq!(response["result"]["isError"], true);
    assert!(
        response["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|message| message.contains("Permission denied")),
        "policy-denied invocation must remain rejected: {response}"
    );
}

/// Sending `null` for an argument must not get past a rule that denies calls
/// without it: the tool would run exactly as if it had been left out.
#[test]
fn a_null_argument_does_not_escape_a_rule_for_calls_without_it() {
    let directory = tempfile::tempdir().expect("temporary policy directory");
    let policy_path = directory.path().join("policy.yaml");
    std::fs::write(
        &policy_path,
        "allow: [list_windows]\ndeny:\n  rules:\n    - tool: list_windows\n      constraints:\n        pid: {optional: true, allowed: []}\n",
    )
    .expect("write permission policy");
    let policy = policy_path.display().to_string();
    let Some(mut driver) = RawDriver::spawn_with_env(&[("CUA_DRIVER_POLICY_FILE", &policy)]) else {
        return;
    };
    driver.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    driver.recv();

    for (id, arguments) in [(2, json!({})), (3, json!({"pid": null}))] {
        driver.send(&json!({
            "jsonrpc":"2.0",
            "id":id,
            "method":"tools/call",
            "params":{"name":"list_windows","arguments":arguments}
        }));
        let response = driver.recv();
        assert!(
            response["result"]["isError"] == true
                && response["result"]["content"][0]["text"]
                    .as_str()
                    .is_some_and(|message| message.contains("Permission denied")),
            "{arguments}: {response}"
        );
    }
}

#[test]
fn damaged_exclusion_document_stops_pixels_and_input_on_an_open_mcp_connection() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("managed.yaml");
    let screenshot = dir.path().join("never-published.png");
    std::fs::write(&file, "excluded_apps: {password_managers: true}").unwrap();
    let path = file.display().to_string();
    let Some(mut driver) = RawDriver::spawn_with_env(&[("CUA_DRIVER_MANAGED_POLICY_FILE", &path)])
    else {
        return;
    };
    driver.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    driver.recv();
    let mut id = 1;
    let mut call = |name: &str, arguments: serde_json::Value| {
        id += 1;
        driver.send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call",
            "params":{"name":name,"arguments":arguments}}));
        driver.recv()["result"].take()
    };
    let context = call("active_context", json!({}));
    assert!(context["structuredContent"]["excluded"].is_boolean());
    let lock = call("screen_lock", json!({}));
    assert!(lock["structuredContent"]["screen_locked"].is_boolean());

    for damaged in [Some("excluded_apps: ["), None] {
        if let Some(doc) = damaged {
            std::fs::write(&file, doc).unwrap();
        } else {
            std::fs::remove_file(&file).unwrap();
        }
        for (name, args) in [
            (
                "get_desktop_state",
                json!({"screenshot_out_file":screenshot}),
            ),
            ("get_window_state", json!({"pid":i32::MAX,"window_id":1})),
            (
                "type_text",
                json!({"pid":i32::MAX,"window_id":1,"text":"undelivered"}),
            ),
            (
                "click",
                json!({"target":{"kind":"window","pid":i32::MAX,"window_id":1},"x":1,"y":1}),
            ),
        ] {
            let result = call(name, args);
            assert_eq!(result["isError"], true, "{name}");
            let denial = &result["structuredContent"];
            assert_eq!(denial["code"], "permission_denied", "{name}: {denial}");
            assert_eq!(denial["reason"], "exclusion_policy_unavailable");
            assert!(denial.get("capture_id").is_none());
            assert!(result["content"]
                .as_array()
                .unwrap()
                .iter()
                .all(|block| block["type"] != "image"));
            assert!(!screenshot.exists());
        }
        // A read-only recovery signal remains available.
        assert!(call("screen_lock", json!({}))["structuredContent"]["state"].is_string());
    }
}
