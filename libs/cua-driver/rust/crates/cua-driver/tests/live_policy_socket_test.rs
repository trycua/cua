// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The actual serve binary and its private socket or named pipe. Decline
//! every prompt so the test never enumerates or interacts with host windows.
use cua_driver_core::daemon::{send_request, DaemonRequest};
use cua_driver_sdk::{
    AskReply, AskRequest, CuaDriver, DriverError, PermissionUI, Policy, PolicyDecision, PolicyRule,
};
use cua_driver_testkit::CliDriver;
use serde_json::{json, Value};
use std::sync::{
    atomic::{AtomicUsize, Ordering::SeqCst},
    Arc,
};

#[derive(Default)]
struct DenyUi(AtomicUsize);

#[async_trait::async_trait]
impl PermissionUI for DenyUi {
    async fn show_prompt(&self, request: AskRequest) -> AskReply {
        assert_eq!(request.tool, "list_windows");
        self.0.fetch_add(1, SeqCst);
        AskReply::Deny
    }
}

fn policy() -> Policy {
    Policy {
        rules: vec![
            PolicyRule {
                tool: "list_windows".into(),
                decision: PolicyDecision::Ask,
                ..Default::default()
            },
            PolicyRule {
                tool: "*".into(),
                decision: PolicyDecision::Allow,
                ..Default::default()
            },
        ],
        ..Default::default()
    }
}

async fn admission(client: &CuaDriver, pid: u32) -> String {
    match client
        .call_tool("list_windows".into(), json!({"pid":pid}).to_string())
        .await
    {
        Ok(reply) => {
            let raw: Value = serde_json::from_str(&reply.raw_json).unwrap();
            if raw["structuredContent"]["reason"] == "app_excluded" {
                assert_eq!(raw["structuredContent"]["code"], "permission_denied");
                return "app_excluded".to_owned();
            }
            raw["structuredContent"]["refusal"]["code"]
                .as_str()
                .unwrap_or_else(|| panic!("{raw}"))
                .to_owned()
        }
        Err(DriverError::Tool {
            error_code,
            message,
            ..
        }) => {
            assert_eq!(error_code, "1");
            assert_eq!(
                message,
                "Permission denied: tool 'list_windows' denied by policy"
            );
            "permission_denied".into()
        }
        Err(e) => panic!("{e}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disk_floor_reaches_open_sdk_clients_before_the_next_call() {
    let dir = tempfile::tempdir().unwrap();
    let user = dir.path().join("driver-policy.json");
    let managed = dir.path().join("managed.yaml");
    // Same length, no sleeps. A timestamp-only cache would miss this edit.
    let pid = 2_000_000_001u32;
    let document = |pid| json!({"excluded_apps":{"exclude_pids":[pid]}}).to_string();
    std::fs::write(&user, document(pid + 1)).unwrap();
    std::fs::write(&managed, "disabled_tools: [get_config]").unwrap();
    let cli = CliDriver::with_daemon_env(&[
        ("CUA_DRIVER_POLICY_FILE", user.to_str().unwrap()),
        ("CUA_DRIVER_MANAGED_POLICY_FILE", managed.to_str().unwrap()),
    ]);
    let path = cli
        .daemon_socket()
        .expect("isolated test daemon")
        .to_owned();
    let ui = Arc::new(DenyUi::default());
    let open =
        || CuaDriver::connect_with_permission_ui(Some(path.clone()), Some(ui.clone())).unwrap();
    let a = open();
    let b = open();
    let status = a.daemon_status().await.unwrap();
    assert_ne!(status.pid, std::process::id());
    assert_eq!(status.version, env!("CARGO_PKG_VERSION"));
    for client in [&a, &b] {
        client.set_policy(policy()).await.unwrap();
        assert_eq!(admission(client, pid).await, "authorization_required");
    }
    assert_eq!(ui.0.load(SeqCst), 2);

    std::fs::write(&user, document(pid)).unwrap();
    assert_eq!(admission(&a, pid).await, "app_excluded");
    b.set_policy(policy()).await.unwrap();
    assert_eq!(admission(&b, pid).await, "app_excluded");
    assert_eq!(ui.0.load(SeqCst), 2);

    std::fs::write(&user, document(pid + 1)).unwrap();
    assert_eq!(admission(&b, pid).await, "authorization_required");
    assert_eq!(ui.0.load(SeqCst), 3);
    assert_eq!(status, b.daemon_status().await.unwrap());
    // An untrusted socket callback may never answer a machine prompt.
    std::fs::write(&user, r#"{"default_decision":"ask"}"#).unwrap();
    assert_eq!(admission(&a, pid).await, "authorization_required");
    assert_eq!(ui.0.load(SeqCst), 3);
    std::fs::write(&user, document(pid + 1)).unwrap();
    // The user file is live, while the managed floor is immutable.
    std::fs::write(&managed, "default_decision: allow").unwrap();
    let error = a
        .call_tool("get_config".into(), "{}".into())
        .await
        .unwrap_err();
    assert!(
        matches!(error, DriverError::Tool { message, error_code, .. }
        if message == "Permission denied: tool 'get_config' denied by policy" && error_code == "1")
    );

    let auth = send_request(&path, &DaemonRequest::authorization_status())
        .unwrap()
        .result
        .unwrap();
    assert_eq!(auth["permission_mode"], "standard");
    assert_eq!(auth["user_policy_valid"], true);
    a.shutdown().await.unwrap();
    b.shutdown().await.unwrap();
}

/// A coding agent keeps the same stdio process and daemon socket while the
/// operator changes the floor. A machine Ask keeps the probe off the desktop.
#[test]
fn legacy_mcp_proxy_and_grant_cli_observe_the_same_running_daemon() {
    use cua_driver_testkit::{IsolatedStateRoot, RawDriver};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("policy.json");
    let pid = 2_000_000_002u32;
    let update = |excluded| {
        let document = json!({
            "rules":[{"tool":"list_windows","decision":"ask"}],
            "excluded_apps":{"exclude_pids":[excluded]}
        });
        std::fs::write(&path, document.to_string()).unwrap();
    };
    update(pid + 1);
    let cli = CliDriver::with_daemon_env(&[("CUA_DRIVER_POLICY_FILE", path.to_str().unwrap())]);
    let socket = cli.daemon_socket().expect("test-owned endpoint");
    let metadata = || {
        send_request(socket, &DaemonRequest::metadata())
            .unwrap()
            .result
            .unwrap()
    };
    let original = metadata();
    let mut mcp = RawDriver::spawn_mcp(&["--legacy-mcp", "--socket", socket]).unwrap();
    mcp.send(
        &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
            "protocolVersion":"2025-06-18","capabilities":{},
            "clientInfo":{"name":"fixture","version":"1"}
        }}),
    );
    assert!(mcp.recv()["result"]["protocolVersion"].is_string());
    mcp.send(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}));
    mcp.send(&json!({"jsonrpc":"2.0","id":2,"method":"tools/list"}));
    let list = mcp.recv();
    let tools = list["result"]["tools"].as_array().unwrap();
    assert!(tools.iter().any(|t| t["name"] == "get_config"));
    assert!(tools.iter().all(|t| !matches!(
        t["name"].as_str(),
        Some("set_policy" | "answer_prompt" | "status")
    )));
    let mut id = 2;
    let mut call = |name: &str, arguments: Value| {
        id += 1;
        mcp.send(&json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":arguments}}));
        let response = mcp.recv();
        assert_eq!(response["id"], id, "{response}");
        response["result"].clone()
    };
    let config = call("get_config", json!({}));
    assert_ne!(config["isError"], true, "{config}");
    assert!(config["content"].is_array());
    let pending = call("list_windows", json!({"pid":pid}));
    assert_eq!(
        pending["structuredContent"]["refusal"]["code"], "authorization_required",
        "{pending}"
    );
    update(pid);
    let blocked = call("list_windows", json!({"pid":pid}));
    assert_eq!(
        blocked["structuredContent"]["reason"], "app_excluded",
        "{blocked}"
    );
    assert_eq!(metadata()["pid"], original["pid"]);

    // Discovery and admission must agree after both tightening and
    // restoring the document, including for an already running proxy.
    let describe = || {
        let mut request = DaemonRequest::new("describe");
        request.name = Some("get_config".into());
        send_request(socket, &request).unwrap()
    };
    std::fs::write(&path, r#"{"disabled_tools":["get_config"]}"#).unwrap();
    assert_eq!(describe().exit_code, Some(64));
    update(pid);
    assert_eq!(describe().result.unwrap()["name"], "get_config");

    let root = IsolatedStateRoot::new().unwrap();
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(["grant", "--socket", socket, "--json"])
        .envs(root.env())
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let grants: Value = serde_json::from_slice(&output.stdout).unwrap();
    let status = send_request(socket, &DaemonRequest::authorization_status())
        .unwrap()
        .result
        .unwrap();
    for key in ["permission_mode", "launch_grants", "active_grants"] {
        assert_eq!(grants[key], status[key], "{key}");
        assert!(grants.get(key).is_some(), "{key}");
    }
}
