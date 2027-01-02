// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Public tool transports must fail closed when no daemon is reachable.

#[cfg(not(target_os = "macos"))]
use std::io::Write as _;
use std::process::Command;

use cua_driver_testkit::IsolatedStateRoot;

fn missing_socket() -> (String, Option<tempfile::TempDir>) {
    #[cfg(unix)]
    {
        let directory = tempfile::Builder::new()
            .prefix("cua-missing-")
            .tempdir_in("/tmp")
            .expect("temporary socket directory");
        let socket = directory.path().join("missing.sock").display().to_string();
        (socket, Some(directory))
    }
    #[cfg(target_os = "windows")]
    {
        (
            format!(r"\\.\pipe\cua-driver-missing-{}", std::process::id()),
            None,
        )
    }
    #[cfg(not(any(unix, target_os = "windows")))]
    {
        (format!("cua-driver-missing-{}", std::process::id()), None)
    }
}

#[test]
fn a_command_does_not_execute_without_daemon() {
    let (socket, _directory) = missing_socket();
    let home = IsolatedStateRoot::new().expect("isolated driver home");
    let output = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .envs(home.env())
        .env_remove(cua_driver_core::EMBEDDED_ENV)
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .args(["apps", "--socket", &socket])
        .output()
        .expect("run cua-driver apps");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(output.stdout.is_empty(), "unexpected tool output");
    #[cfg(target_os = "macos")]
    let start = "open -n -g /Applications/CuaDriver.app --args serve";
    #[cfg(not(target_os = "macos"))]
    let start = "cua-driver serve";
    assert!(
        stderr.contains(&format!(
            "Cua Driver daemon is not running on {socket}.\n\
             Start it with: {start} --socket {socket}"
        )),
        "unexpected stderr: {stderr}"
    );
}

#[test]
fn embedded_mcp_does_not_fall_back_without_daemon() {
    let (socket, _directory) = missing_socket();
    let output = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(["mcp", "--embedded", "--socket", &socket])
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .output()
        .expect("run cua-driver mcp");

    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("no Cua Driver daemon listening"),
        "unexpected stderr: {stderr}"
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn default_mcp_owns_a_runtime_without_a_daemon() {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .arg("mcp")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn direct MCP");
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": "2024-11-05",
            "clientInfo": {"name": "direct-runtime-test", "version": "0"}
        }
    });
    writeln!(
        child.stdin.as_mut().expect("direct MCP stdin"),
        "{}",
        request
    )
    .expect("write initialize");
    drop(child.stdin.take());
    let output = child.wait_with_output().expect("wait for direct MCP EOF");
    assert!(
        output.status.success(),
        "direct MCP failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let response: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("initialize response JSON");
    assert_eq!(response["result"]["serverInfo"]["name"], "cua-driver");
}

#[test]
fn embedded_mcp_without_private_endpoint_fails_closed() {
    let output = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(["mcp", "--embedded"])
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .output()
        .expect("run embedded MCP without endpoint");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("must provide their private service endpoint"),
        "unexpected stderr: {stderr}"
    );
}
