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
    // `zoom` is conditionally allowed via `allow.rules` with a
    // constraint.  Both must appear in `tools/list` because `tools/list`
    // should not hide tools that are *potentially* allowed.
    // `list_apps` is explicitly denied and must be absent.
    std::fs::write(
        &policy_path,
        "allow:\n  tools: [get_config]\n  rules:\n    - tool: zoom\n      constraints:\n        window_id: {\"allowed\": [0]}\ndeny:\n  tools: [list_apps]\n",
    )
    .expect("write permission policy");
    let policy = policy_path.display().to_string();

    let Some(mut driver) = RawDriver::spawn_with_env(&[("CUA_DRIVER_POLICY_FILE", &policy)]) else {
        return;
    };

    driver.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    driver.recv();

    driver.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{"profile":"full"}}));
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
        names.contains("zoom"),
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

/// The lean default list is an advertisement only: a tool it leaves out is
/// still callable by name, and the permission policy decides that call exactly
/// as it does for a listed tool.
#[test]
fn lean_default_list_leaves_hidden_tools_callable_and_policy_checked() {
    let directory = tempfile::tempdir().expect("temporary policy directory");
    let policy_path = directory.path().join("policy.yaml");
    std::fs::write(&policy_path, "deny:\n  tools: [get_cursor_position]\n")
        .expect("write permission policy");
    let policy = policy_path.display().to_string();
    let Some(mut driver) = RawDriver::spawn_with_env(&[("CUA_DRIVER_POLICY_FILE", &policy)]) else {
        return;
    };
    driver.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    driver.recv();

    driver.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let lean = driver.recv();
    assert_eq!(lean["result"]["profile"], "lean");
    let listed: HashSet<&str> = lean["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .filter_map(|tool| tool["name"].as_str())
        .collect();
    let hidden: HashSet<&str> = lean["result"]["hidden_tools"]
        .as_array()
        .expect("hidden_tools array")
        .iter()
        .filter_map(|name| name.as_str())
        .collect();
    assert!(listed.contains("get_window_state") && listed.contains("run_steps"));
    assert!(
        hidden.contains("get_config") && !listed.contains("get_config"),
        "a rare tool is hidden from the default list"
    );
    assert!(
        !hidden.contains("get_cursor_position"),
        "a policy-denied tool is not named either"
    );
    assert!(
        listed.len() < 40 && hidden.len() > 5,
        "lean list: {} listed, {} hidden",
        listed.len(),
        hidden.len()
    );

    driver.send(&json!({"jsonrpc":"2.0","id":3,"method":"tools/list","params":{"profile":"full"}}));
    let full = driver.recv();
    assert!(full["result"]["tools"]
        .as_array()
        .expect("tools array")
        .iter()
        .any(|tool| tool["name"] == "get_config" && tool.get("outputSchema").is_some()));

    // Hidden, allowed: still callable by name.
    driver.send(&json!({
        "jsonrpc":"2.0","id":4,"method":"tools/call",
        "params":{"name":"get_config","arguments":{}}
    }));
    let allowed = driver.recv();
    assert_ne!(allowed["result"]["isError"], true, "{allowed}");

    // Hidden, denied: the policy still refuses it.
    driver.send(&json!({
        "jsonrpc":"2.0","id":5,"method":"tools/call",
        "params":{"name":"get_cursor_position","arguments":{}}
    }));
    let denied = driver.recv();
    assert_eq!(denied["result"]["isError"], true);
    assert!(
        denied["result"]["content"][0]["text"]
            .as_str()
            .is_some_and(|message| message.contains("Permission denied")),
        "{denied}"
    );
}
