// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Permission policy must shape the MCP tool roster as well as invocation.

#![cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]

use std::collections::HashSet;

use cua_driver_testkit::{Driver, McpDriver, RawDriver, ToolResponse};
use serde_json::{json, Value};

#[test]
fn tools_list_hides_policy_denied_tools_and_calls_stay_denied() {
    let directory = tempfile::tempdir().expect("temporary policy directory");
    let policy_path = directory.path().join("policy.json");
    // Conditional rules still appear in discovery even when empty arguments would fail.
    std::fs::write(
        &policy_path,
        json!({"rules":[
            {"tool":"get_config","decision":"allow"},
            {"tool":"get_window_state","constraints":{"window_id":{"allowed":[0]}},"decision":"allow"},
            {"tool":"list_apps","decision":"deny"}
        ]}).to_string(),
    )
    .expect("write permission policy");
    let policy = policy_path.display().to_string();

    let mut driver = RawDriver::spawn_with_env(&[("CUA_DRIVER_POLICY_FILE", &policy)])
        .expect("start the policy daemon");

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
    let policy_path = directory.path().join("policy.json");
    std::fs::write(
        &policy_path,
        json!({"rules":[
            {"tool":"list_windows","decision":"deny","constraints":{"pid":{"optional":true,"allowed":[]}}},
            {"tool":"list_windows","decision":"allow"}
        ]}).to_string(),
    )
    .expect("write permission policy");
    let policy = policy_path.display().to_string();
    let mut driver = RawDriver::spawn_with_env(&[("CUA_DRIVER_POLICY_FILE", &policy)])
        .expect("start the policy daemon");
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
    let file = dir.path().join("managed.json");
    let screenshot = dir.path().join("never-published.png");
    std::fs::write(&file, json!({"rules":[{"tool":"*","decision":"allow"}],"excluded_apps":{"password_managers":true}}).to_string()).unwrap();
    let path = file.display().to_string();
    let mut driver = RawDriver::spawn_with_env(&[("CUA_DRIVER_MANAGED_POLICY_FILE", &path)])
        .expect("start the policy daemon");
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

    for damaged in [Some(r#"{"excluded_apps": ["#), None] {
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

fn denied(reply: ToolResponse) {
    assert!(reply.is_error(), "{}", reply.raw);
    permission_denied(reply.structured());
}

fn permission_denied(data: &Value) {
    assert_eq!(
        data.get("refusal").unwrap_or(data)["code"],
        "permission_denied",
        "{data}"
    );
}

fn approved<'a>(mode: &'a str, path: &'a std::path::Path) -> [(&'static str, &'a str); 4] {
    [
        ("CUA_DRIVER_PERMISSION_MODE", mode),
        (
            "CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS",
            if mode == "unrestricted" { "1" } else { "0" },
        ),
        (
            "CUA_DRIVER_CAPABILITY_MANIFEST_FILE",
            path.to_str().unwrap(),
        ),
        ("CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED", "1"),
    ]
}

#[test]
fn approved_files_remain_ceilings_on_both_launch_paths() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("launch.yaml");
    let session = json!({"session":"upgrade"});
    let start = |mode, source: &str| {
        std::fs::write(&path, source).unwrap();
        let mut driver = McpDriver::spawn_with_env(&approved(mode, &path))
            .expect("start isolated daemon with approved file");
        let reply = driver.call("start_session", session.clone());
        assert!(!reply.is_error(), "{mode}: {}", reply.raw);
        driver
    };
    for mode in ["bounded", "unrestricted"] {
        // The two resource examples from the 0.91.1 permissions guide.
        for source in [
            include_str!("fixtures/permissions/editor.yaml"),
            include_str!("fixtures/permissions/browser.yaml"),
            r#"{"version":3,"ttl":60,"idle_timeout":30,"rules":[{"tool":"start_session","decision":"allow"}]}"#,
        ] {
            let mut driver = start(
                mode,
                &source.replace("/data/", if cfg!(windows) { "C:/data/" } else { "/data/" }),
            );
            denied(driver.call("get_config", session.clone()));
            denied(driver.call(
                "launch_app",
                json!({"session":"upgrade","bundle_id":"org.example.Unlisted"}),
            ));
            denied(driver.call(
                "get_desktop_state",
                json!({"session":"upgrade","metadata_only":"display"}),
            ));
        }
        let mut driver = start(
            mode,
            r#"
version: 3
expires_after: 1h
idle_timeout: 5m
resources: {desktop: {display: false}}
allow:
  tools: [{tool: start_session, constraints: {session: {allowed: [upgrade]}}}]
  rules: [{tool: '*', constraints: {session: {pattern: '^upgrade$'}}}]
deny:
  rules: [{tool: list_sessions, constraints: {session: {allowed: [upgrade]}}}]
"#,
        );
        let ok = driver.call("get_config", session.clone());
        assert!(!ok.is_error(), "{}", ok.raw);
        denied(driver.call("start_session", json!({"session":"other"})));
        denied(driver.call("get_config", json!({"session":"other"})));
        denied(driver.call("list_sessions", session.clone()));
        denied(driver.call(
            "get_desktop_state",
            json!({"session":"upgrade","metadata_only":"display"}),
        ));
    }
}

#[test]
fn legacy_yaml_floors_apply_immediately_to_the_same_connection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.yaml");
    for key in ["CUA_DRIVER_POLICY_FILE", "CUA_DRIVER_MANAGED_POLICY_FILE"] {
        std::fs::write(&path, include_str!("fixtures/permissions/policy.yaml")).unwrap();
        let mut driver = McpDriver::spawn_with_env(&[(key, path.to_str().unwrap())]).unwrap();
        let call = |driver: &mut McpDriver| driver.call("get_config", json!({}));
        let denied_launch = |driver: &mut McpDriver| {
            denied(driver.call("launch_app", json!({"bundle_id":"org.example.Unlisted"})))
        };
        denied_launch(&mut driver);
        denied(call(&mut driver));
        std::fs::write(&path, "allow: [get_config]\ndeny: [launch_app]").unwrap();
        let reply = call(&mut driver);
        if key == "CUA_DRIVER_POLICY_FILE" {
            assert!(!reply.is_error(), "{}", reply.raw);
            std::fs::write(&path, "allow: ['*']\ndeny: [get_config, launch_app]").unwrap();
            denied(call(&mut driver));
        } else {
            denied(reply);
        }
        denied_launch(&mut driver);
    }
}

#[test]
fn both_floors_and_the_approved_manifest_intersect_on_one_connection() {
    let dir = tempfile::tempdir().unwrap();
    let managed = dir.path().join("managed.yaml");
    let user = dir.path().join("user.yaml");
    let manifest = dir.path().join("manifest.yaml");
    let five = "version: 3\nexpires_after: 1h\nidle_timeout: 5m\nallow: [start_session, end_session, get_config, get_session, list_sessions]";
    let wildcard = "version: 3\nexpires_after: 1h\nidle_timeout: 5m\nallow: ['*']\nresources: {desktop: {display: false}}";
    let editor = include_str!("fixtures/permissions/editor.yaml");
    std::fs::write(
        &managed,
        "allow: [start_session, get_config, list_sessions, launch_app, get_desktop_state]",
    )
    .unwrap();
    for mode in ["bounded", "unrestricted"] {
        for (source, before, after) in [
            (
                five,
                vec!["get_config", "start_session"],
                vec!["list_sessions", "start_session"],
            ),
            (
                editor,
                vec!["start_session"],
                vec!["launch_app", "start_session"],
            ),
            (
                wildcard,
                vec!["get_config", "start_session"],
                vec!["launch_app", "list_sessions", "start_session"],
            ),
        ] {
            std::fs::write(
                &manifest,
                source.replace("/data/", if cfg!(windows) { "C:/data/" } else { "/data/" }),
            )
            .unwrap();
            std::fs::write(
                &user,
                "allow: [start_session, end_session, get_config, get_desktop_state]",
            )
            .unwrap();
            let mut env = approved(mode, &manifest).to_vec();
            env.extend([
                ("CUA_DRIVER_MANAGED_POLICY_FILE", managed.to_str().unwrap()),
                ("CUA_DRIVER_POLICY_FILE", user.to_str().unwrap()),
            ]);
            let mut driver =
                RawDriver::spawn_with_env(&env).expect("start with all three policies");
            let mut id = 0;
            let mut request = |method: &str, params: Value| {
                id += 1;
                driver.send(&json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
                let mut reply = driver.recv();
                assert!(reply["result"].is_object(), "{mode} {method}: {reply}");
                reply["result"].take()
            };
            request("initialize", json!({}));
            for (reload, expected) in [(false, before), (true, after)] {
                if reload {
                    std::fs::write(&user, "allow: ['*']\ndeny: [get_config]").unwrap();
                }
                let result = request("tools/list", json!({}));
                let mut names: Vec<_> = result["tools"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|tool| tool["name"].as_str().unwrap())
                    .collect();
                names.sort_unstable();
                assert_eq!(names, expected, "{mode} reload={reload}: {source}");
                for tool in [
                    "start_session",
                    "get_config",
                    "list_sessions",
                    "end_session",
                    "launch_app",
                    "get_desktop_state",
                ] {
                    if reload && tool == "start_session" {
                        continue;
                    }
                    let mut args = json!({"session":"upgrade"});
                    if tool == "launch_app" {
                        args["bundle_id"] = json!("org.example.Unlisted");
                    }
                    if tool == "get_desktop_state" {
                        args["metadata_only"] = json!("display");
                    }
                    let reply = request("tools/call", json!({"name":tool,"arguments":args}));
                    // A listed launch_app still requires a matching app grant.
                    let allowed = expected.contains(&tool) && tool != "launch_app";
                    assert_eq!(reply["isError"] == true, !allowed, "{mode} {tool}: {reply}");
                    if !allowed {
                        permission_denied(&reply["structuredContent"]);
                    }
                }
            }
        }
    }
}
