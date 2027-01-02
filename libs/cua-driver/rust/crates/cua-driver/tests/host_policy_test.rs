// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The host's policy document: a bad one stops the driver before it opens an
//! endpoint, and a good one limits every call behind that endpoint.

use cua_driver_testkit::{DaemonDriver, Driver, RawDriver};
use serde_json::{json, Value};
use std::process::{Command, Output, Stdio};

/// `serve` exits with this code when its policy is rejected. Each OS keeps the
/// code it has always used.
const STARTUP_POLICY_EXIT: i32 = if cfg!(target_os = "macos") { 64 } else { 1 };
const POLICY: &str = "CUA_DRIVER_POLICY_FILE";
const MANAGED: &str = "CUA_DRIVER_MANAGED_POLICY_FILE";

/// Start a daemon or a direct MCP server that must refuse its configuration.
fn rejected(args: &[&str], (name, value): (&str, &str)) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(args)
        .stdin(Stdio::null())
        .env("CUA_DRIVER_RS_PERMISSIONS_GATE", "0")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .env(name, value)
        .output()
        .expect("run a rejected cua-driver configuration")
}

fn socket(directory: &tempfile::TempDir) -> String {
    if cfg!(windows) {
        format!(r"\\.\pipe\cua-driver-rejected-{}", std::process::id())
    } else {
        directory.path().join("d.sock").display().to_string()
    }
}

#[test]
fn a_policy_that_cannot_be_read_stops_every_server_before_it_serves() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("policy.yaml");
    let path = file.display().to_string();
    let socket = socket(&directory);
    for contents in [
        None,
        Some(""),
        Some("desktop: maybe"),
        Some("dekstop: false"),
        Some(r#"{"excluded_apps":null}"#),
        Some(r#"{"excluded_apps":{"exclude_pids":[]}}"#),
        Some(r#"{"excluded_apps":{"password_managers":true},"excluded_apps":{}}"#),
        // The format of the removed permission engine. Reading past it would
        // drop a limit somebody relies on.
        Some("allow:\n  tools: [click]\n"),
        Some("deny: [kill_app]\n"),
    ] {
        if let Some(text) = contents {
            std::fs::write(&file, text).unwrap();
        }
        for variable in [POLICY, MANAGED] {
            for (args, code) in [
                (&["mcp", "--direct"][..], 1),
                (
                    &["serve", "--socket", &socket, "--no-overlay"],
                    STARTUP_POLICY_EXIT,
                ),
            ] {
                let output = rejected(args, (variable, &path));
                let error = String::from_utf8_lossy(&output.stderr);
                assert_eq!(output.status.code(), Some(code), "{contents:?}: {error}");
                assert!(output.stdout.is_empty(), "{contents:?}");
                assert!(error.contains("policy.yaml"), "{contents:?}: {error}");
                assert!(!std::path::Path::new(&socket).exists(), "{contents:?}");
            }
        }
    }
}

/// A launcher that still sets one of these expects protection this version
/// does not have.
#[test]
fn a_retired_limit_stops_the_driver_instead_of_being_ignored() {
    for setting in [
        ("CUA_DRIVER_CAPABILITY_MANIFEST_FILE", "/tmp/manifest.yaml"),
        ("CUA_DRIVER_DISABLE_UNRESTRICTED", "1"),
        ("CUA_DRIVER_PERMISSION_MODE", "bounded"),
    ] {
        let output = rejected(&["mcp", "--direct"], setting);
        let error = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{setting:?}: {error}");
        assert!(
            error.contains(setting.0) && error.contains(POLICY),
            "{error}"
        );
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn a_disabled_primitive_is_neither_listed_nor_run() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("policy.yaml");
    std::fs::write(&file, "disabled_tools: [list_apps, browser_cdp]").unwrap();
    let path = file.display().to_string();
    let mut driver = DaemonDriver::spawn_with_env(&[(POLICY, &path)]).expect("test daemon");
    let list = driver.list_raw();
    let names: Vec<_> = list["result"]["tools"]
        .as_array()
        .expect("primitives")
        .iter()
        .map(|tool| tool["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"get_config") && !names.contains(&"list_apps"));
    let denied = driver.call("list_apps", json!({}));
    assert!(denied.is_error(), "{:?}", denied.raw);
    assert!(!driver.call("get_config", json!({})).is_error());

    // `browser` is built on that primitive, so an agent is not offered it.
    let mut mcp = RawDriver::spawn_with_env(&[(POLICY, &path)]).expect("test daemon");
    mcp.send(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    mcp.recv();
    mcp.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let list = mcp.recv();
    let tools = list["result"]["tools"].as_array().unwrap();
    let names: Vec<_> = tools.iter().map(|tool| &tool["name"]).collect();
    assert_eq!(names, ["apps", "computer"]);
}

/// A host that says its hook is required gets no input without it. Reads of
/// the driver itself still answer, so the host can see why.
#[test]
fn a_required_hook_that_is_absent_refuses_actions() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("policy.yaml");
    std::fs::write(&file, "require_hook: true").unwrap();
    let path = file.display().to_string();
    let mut driver = DaemonDriver::spawn_with_env(&[(POLICY, &path)]).expect("test daemon");
    let denied = driver.call("kill_app", json!({"pid":i32::MAX}));
    assert!(denied.is_error());
    assert_eq!(
        denied.structured()["refusal"]["code"],
        "denied_by_host",
        "{:?}",
        denied.raw
    );
    let status = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(["status", "--socket", driver.socket()])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&status.stdout);
    assert!(text.contains("policy: host decides"), "{text}");
    assert!(text.contains("policy host: not attached"), "{text}");
}

#[test]
fn a_damaged_exclusion_document_stops_pixels_and_input_on_an_open_connection() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("managed.yaml");
    let screenshot = dir.path().join("never-published.png");
    std::fs::write(&file, "excluded_apps: {password_managers: true}").unwrap();
    let path = file.display().to_string();
    let mut driver = DaemonDriver::spawn_with_env(&[(MANAGED, &path)]).expect("test daemon");
    let mut call = |name: &str, arguments: Value| driver.call_raw(name, arguments)["result"].take();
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

/// Only an app that owns the permission prompts may raise them through the
/// driver.
#[cfg(target_os = "macos")]
#[test]
fn a_client_cannot_raise_the_permission_prompts() {
    let mut driver = DaemonDriver::spawn().expect("test daemon");
    let reply = driver.call("check_permissions", json!({"prompt": true}));
    assert!(reply.is_error());
    assert_eq!(
        reply.structured()["refusal"]["code"],
        "os_permission_prompt_requires_trusted_host",
        "{:?}",
        reply.raw
    );
}
