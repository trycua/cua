// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver permissions` CLI contract tests (usage errors and `--socket`).

use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run_permissions(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(args)
        .stdin(Stdio::null())
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("LOCALAPPDATA", home)
        .env("XDG_STATE_HOME", home)
        .env("CUA_DRIVER_HOME", home)
        .env("CUA_DRIVER_LOCAL_HOME", home)
        .env("CUA_DRIVER_RS_HOME", home)
        .env("CUA_DRIVER_RS_PERMISSIONS_GATE", "0")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
        .output()
        .expect("run cua-driver permissions")
}

#[cfg(unix)]
fn missing_socket_endpoint() -> (Option<tempfile::TempDir>, String) {
    let dir = tempfile::Builder::new()
        .prefix("cua-perm-")
        .tempdir_in("/tmp")
        .expect("create temporary socket directory");
    let path = dir.path().join("missing.sock").display().to_string();
    (Some(dir), path)
}

#[cfg(not(unix))]
fn missing_socket_endpoint() -> (Option<tempfile::TempDir>, String) {
    (
        None,
        format!(r"\\.\pipe\cua-perm-missing-{}", std::process::id()),
    )
}

#[test]
fn permissions_unknown_subcommand_is_a_usage_error() {
    let home = tempfile::tempdir().unwrap();
    let output = run_permissions(home.path(), &["permissions", "bogus"]);
    assert_eq!(output.status.code(), Some(64));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unknown permissions subcommand 'bogus'"),
        "stderr={stderr}"
    );
    assert!(
        stderr.contains("Valid: status, grant, vnc."),
        "stderr={stderr}"
    );
}

#[test]
fn permissions_status_missing_explicit_socket_reports_unavailable() {
    let home = tempfile::tempdir().unwrap();
    let (_guard, socket) = missing_socket_endpoint();
    let socket_eq = format!("--socket={socket}");
    let cases: [&[&str]; 3] = [
        &["permissions", "status", "--socket", &socket, "--json"],
        &["permissions", "--socket", &socket, "--json"],
        &[&socket_eq, "permissions", "status", "--json"],
    ];
    for argv in cases {
        let output = run_permissions(home.path(), argv);
        assert_eq!(
            output.status.code(),
            Some(0),
            "{argv:?}: stderr={}",
            String::from_utf8_lossy(&output.stderr)
        );
        let payload: serde_json::Value =
            serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
                panic!(
                    "{argv:?}: invalid json ({error}): stdout={}",
                    String::from_utf8_lossy(&output.stdout)
                )
            });
        assert_eq!(payload["daemon_running"], false, "{argv:?}: {payload}");
        assert_eq!(payload["status"], "unknown", "{argv:?}: {payload}");
        let reason = payload["reason"].as_str().unwrap_or("");
        assert!(reason.contains(&socket), "{argv:?}: {payload}");
        assert!(
            payload.get("accessibility").is_none(),
            "{argv:?}: {payload}"
        );
        assert!(
            payload.get("screen_recording").is_none(),
            "{argv:?}: {payload}"
        );
    }
}

#[test]
fn permissions_grant_and_vnc_reject_socket_option() {
    let home = tempfile::tempdir().unwrap();
    let (_guard, socket) = missing_socket_endpoint();
    let cases: [&[&str]; 4] = [
        &["permissions", "grant", "--socket", &socket],
        &["permissions", "--socket", &socket, "grant"],
        &["permissions", "vnc", "--socket", &socket],
        &["permissions", "vnc", "shot", "out.png", "--socket", &socket],
    ];
    for argv in cases {
        let output = run_permissions(home.path(), argv);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(64), "{argv:?}: stderr={stderr}");
        assert!(
            stderr.contains("unknown option '--socket'"),
            "{argv:?}: stderr={stderr}"
        );
    }

    let missing_value = run_permissions(home.path(), &["permissions", "status", "--socket"]);
    let stderr = String::from_utf8_lossy(&missing_value.stderr);
    assert_eq!(missing_value.status.code(), Some(64), "stderr={stderr}");
    assert!(
        stderr.contains("option '--socket' needs a value"),
        "stderr={stderr}"
    );
}

#[test]
fn permissions_status_help_lists_socket_option() {
    let home = tempfile::tempdir().unwrap();
    let output = run_permissions(home.path(), &["permissions", "status", "--help"]);
    assert_eq!(output.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("--socket <string>"), "stdout={stdout}");
    assert!(stdout.contains("--json"), "stdout={stdout}");
}
