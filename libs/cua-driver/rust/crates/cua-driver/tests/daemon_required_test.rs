// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Public tool transports must fail closed when no daemon is reachable.

use std::io::Write as _;
use std::process::Command;

use cua_driver_testkit::{CliDriver, Driver, IsolatedStateRoot};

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
fn cli_call_does_not_execute_without_daemon() {
    let (socket, _directory) = missing_socket();
    let home = IsolatedStateRoot::new().expect("isolated driver home");
    let output = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .envs(home.env())
        .env_remove(cua_driver_core::EMBEDDED_ENV)
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .args(["call", "list_apps", "--socket", &socket])
        .output()
        .expect("run cua-driver call");

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(output.stdout.is_empty(), "unexpected tool output");
    #[cfg(target_os = "macos")]
    let start = "open -n -g /Applications/CuaDriver.app --args serve";
    #[cfg(not(target_os = "macos"))]
    let start = "cua-driver serve";
    assert!(
        stderr.contains(&format!(
            "Cua Driver daemon is not running on {socket}. \
             `call` does not start it automatically.\nStart it with: {start} --socket {socket}"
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

#[cfg(not(target_os = "macos"))]
#[test]
fn direct_mcp_rejects_admin_disabled_unrestricted_mode_before_requests() {
    let output = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .arg("mcp")
        .env("CUA_DRIVER_PERMISSION_MODE", "unrestricted")
        .env("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1")
        .env("CUA_DRIVER_DISABLE_UNRESTRICTED", "1")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run direct MCP with managed lock");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("unrestricted is disabled"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "authorization rejection must precede protocol output"
    );
}

#[cfg(not(target_os = "macos"))]
#[test]
fn direct_mcp_refuses_startup_when_configured_policy_path_is_missing() {
    let output = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .arg("mcp")
        .env("CUA_DRIVER_POLICY_FILE", "/nonexistent/cua-policy.yaml")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .stdin(std::process::Stdio::null())
        .output()
        .expect("run direct MCP with a missing policy path");
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("configured permission policy path does not exist"),
        "unexpected stderr: {stderr}"
    );
    assert!(
        output.stdout.is_empty(),
        "policy rejection must precede protocol output"
    );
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

#[test]
fn named_session_survives_across_one_shot_cli_calls() {
    let mut driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let session = format!("synthetic-cli-lifecycle-{}", std::process::id());

    let started = driver.call(
        "start_session",
        serde_json::json!({"session": session, "capture_scope": "window"}),
    );
    assert!(!started.is_error(), "start failed: {}", started.text());

    let state = driver.call("get_session", serde_json::json!({"session": session}));
    assert!(
        !state.is_error(),
        "named session did not survive the next CLI process: {}",
        state.text()
    );
    assert_eq!(state.structured()["session"], session);

    let sessions = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args([
            "sessions",
            "list",
            "--json",
            "--socket",
            driver.daemon_socket().expect("test daemon socket"),
        ])
        .output()
        .expect("list live sessions");
    assert!(
        sessions.status.success(),
        "session list failed: {}",
        String::from_utf8_lossy(&sessions.stderr)
    );
    let sessions: serde_json::Value =
        serde_json::from_slice(&sessions.stdout).expect("session list JSON");
    assert_eq!(sessions["count"], 1);

    let ended = driver.call("end_session", serde_json::json!({"session": session}));
    assert!(!ended.is_error(), "end failed: {}", ended.text());

    let sessions = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args([
            "sessions",
            "list",
            "--json",
            "--socket",
            driver.daemon_socket().expect("test daemon socket"),
        ])
        .output()
        .expect("list ended sessions");
    assert!(
        sessions.status.success(),
        "session list failed: {}",
        String::from_utf8_lossy(&sessions.stderr)
    );
    let sessions: serde_json::Value =
        serde_json::from_slice(&sessions.stdout).expect("session list JSON");
    assert_eq!(sessions["count"], 0);
}

#[test]
fn cli_call_strips_a_utf8_bom_from_piped_stdin_arguments() {
    // PowerShell 5.1 `Set-Content -Encoding utf8` prepends a BOM. The piped
    // arguments must still parse; otherwise the call silently runs with
    // default arguments and the named session below is never created.
    let mut driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let session = format!("synthetic-cli-bom-{}", std::process::id());
    let socket = driver
        .daemon_socket()
        .expect("test daemon socket")
        .to_owned();

    let mut child = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(["call", "start_session", "--socket", &socket])
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .expect("spawn cua-driver call");
    let payload = serde_json::json!({"session": session, "capture_scope": "window"});
    {
        let mut stdin = child.stdin.take().expect("piped stdin");
        write!(stdin, "\u{feff}{payload}").expect("write BOM-prefixed arguments");
    }
    let started = child.wait_with_output().expect("wait for cua-driver call");
    assert!(
        started.status.success(),
        "BOM-prefixed start_session failed: {}",
        String::from_utf8_lossy(&started.stderr)
    );

    let state = driver.call("get_session", serde_json::json!({"session": session}));
    assert!(
        !state.is_error(),
        "BOM-prefixed arguments were not applied: {}",
        state.text()
    );
    assert_eq!(state.structured()["session"], session);

    let ended = driver.call("end_session", serde_json::json!({"session": session}));
    assert!(!ended.is_error(), "end failed: {}", ended.text());
}

#[test]
fn implicitly_started_named_session_survives_across_one_shot_cli_calls() {
    let mut driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let session = format!("synthetic-cli-implicit-{}", std::process::id());

    let first_action = driver.call("get_config", serde_json::json!({"session": session}));
    assert!(
        !first_action.is_error(),
        "implicit first action failed: {}",
        first_action.text()
    );

    let state = driver.call("get_session", serde_json::json!({"session": session}));
    assert!(
        !state.is_error(),
        "implicitly started session did not survive the next CLI process: {}",
        state.text()
    );
    assert_eq!(state.structured()["session"], session);

    let ended = driver.call("end_session", serde_json::json!({"session": session}));
    assert!(!ended.is_error(), "end failed: {}", ended.text());
}

#[test]
fn named_cli_session_cleanup_is_isolated() {
    let mut driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let first = format!("synthetic-cli-isolation-a-{}", std::process::id());
    let second = format!("synthetic-cli-isolation-b-{}", std::process::id());

    for session in [&first, &second] {
        let started = driver.call(
            "start_session",
            serde_json::json!({"session": session, "capture_scope": "window"}),
        );
        assert!(!started.is_error(), "start failed: {}", started.text());
    }

    let ended = driver.call("end_session", serde_json::json!({"session": first}));
    assert!(!ended.is_error(), "first end failed: {}", ended.text());

    let anonymous = driver.call("get_config", serde_json::json!({}));
    assert!(
        !anonymous.is_error(),
        "anonymous one-shot call failed: {}",
        anonymous.text()
    );

    let state = driver.call("get_session", serde_json::json!({"session": second}));
    assert!(
        !state.is_error(),
        "ending another named session or cleaning an anonymous call ended the survivor: {}",
        state.text()
    );
    assert_eq!(state.structured()["session"], second);

    let ended = driver.call("end_session", serde_json::json!({"session": second}));
    assert!(!ended.is_error(), "second end failed: {}", ended.text());
}

#[test]
fn revoke_cli_ends_the_exact_live_session() {
    let mut driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let session = format!("revoke-cli-{}", std::process::id());
    let started = driver.call(
        "start_session",
        serde_json::json!({"session": session, "capture_scope": "window"}),
    );
    assert!(!started.is_error(), "start failed: {}", started.text());

    let output = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args([
            "revoke",
            "--session",
            &session,
            "--socket",
            driver.daemon_socket().expect("test daemon socket"),
        ])
        .output()
        .expect("run authorization revoke command");
    assert!(
        output.status.success(),
        "revoke failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let state = driver.call("get_session", serde_json::json!({"session": session}));
    assert!(state.is_error());
}

#[test]
fn standard_mode_refuses_existing_profile_without_a_launch_grant() {
    let mut driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");

    let response = driver.call(
        "browser_prepare",
        serde_json::json!({
            "pid": 42,
            "window_id": 7,
            "session": "forged-standard-attach",
            "strategy": { "kind": "existing_profile" }
        }),
    );

    assert_eq!(response.structured()["status"], "refused");
    assert_eq!(
        response.structured()["refusal"]["code"],
        "browser_consent_required"
    );
    assert!(
        response.structured()["refusal"]["message"]
            .as_str()
            .is_some_and(|message| {
                message.contains("--grant existing-profile")
                    && message.contains("embedding authorization host")
                    && message.contains("cua-driver browser-grant enable")
            }),
        "unexpected refusal: {}",
        response.structured()
    );
    assert_eq!(
        response.structured()["refusal"]["detail"]["reason"],
        "launch_grant_required"
    );
    assert_eq!(
        response.structured()["refusal"]["detail"]["fix_command"],
        "cua-driver browser-grant enable"
    );
}

#[test]
fn unrestricted_mode_skips_runtime_existing_profile_consent() {
    let mut driver = CliDriver::with_daemon_env(&[
        ("CUA_DRIVER_PERMISSION_MODE", "unrestricted"),
        ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1"),
    ]);
    assert!(
        driver.available(),
        "unrestricted test daemon failed to start"
    );

    let response = driver.call(
        "browser_prepare",
        serde_json::json!({
            "pid": i64::MAX,
            "window_id": 7,
            "session": "unrestricted-attach",
            "strategy": { "kind": "existing_profile" }
        }),
    );

    assert_eq!(response.structured()["status"], "refused");
    assert_ne!(
        response.structured()["refusal"]["code"],
        "browser_consent_required",
        "unrestricted attach unexpectedly requested runtime consent: {}",
        response.structured()
    );
}

#[test]
fn bounded_manifest_is_an_immutable_deny_by_default_layer() {
    let directory = tempfile::tempdir().expect("temporary bounded policy directory");
    let policy_path = directory.path().join("bounded.yaml");
    std::fs::write(
        &policy_path,
        r#"
version: 1
mode: bounded
expires_after: 1h
idle_timeout: 10m
resources: {}
allow:
  tools: [get_config]
deny:
  tools: [list_apps]
"#,
    )
    .expect("write bounded policy");
    let policy = policy_path.display().to_string();
    let mut driver = CliDriver::with_daemon_env(&[
        ("CUA_DRIVER_PERMISSION_MODE", "bounded"),
        ("CUA_DRIVER_SESSION_POLICY_FILE", &policy),
        ("CUA_DRIVER_SESSION_POLICY_APPROVED", "1"),
    ]);
    assert!(driver.available(), "bounded test daemon failed to start");

    let allowed = driver.call("get_config", serde_json::json!({}));
    assert!(
        !allowed.is_error(),
        "allowed call failed: {}",
        allowed.text()
    );

    let denied = driver.call("list_apps", serde_json::json!({}));
    assert!(denied.is_error());
    assert!(denied
        .text()
        .contains("capability manifest denies tool 'list_apps'"));

    let undeclared = driver.call("get_screen_size", serde_json::json!({}));
    assert!(undeclared.is_error());
    assert!(undeclared
        .text()
        .contains("outside the capability manifest"));
}

#[test]
fn capability_manifest_narrows_standard_mode() {
    let directory = tempfile::tempdir().expect("temporary capability manifest directory");
    let manifest_path = directory.path().join("standard-v3.yaml");
    std::fs::write(
        &manifest_path,
        "version: 3\nallow:\n  tools: [get_config]\ndeny:\n  tools: [list_apps]\n",
    )
    .expect("write standard capability manifest");
    let manifest = manifest_path.display().to_string();
    let mut driver = CliDriver::with_daemon_env(&[
        ("CUA_DRIVER_PERMISSION_MODE", "standard"),
        ("CUA_DRIVER_CAPABILITY_MANIFEST_FILE", &manifest),
        ("CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED", "1"),
    ]);
    assert!(
        driver.available(),
        "standard manifest daemon failed to start"
    );
    assert_manifest_narrows(&mut driver);
}

#[test]
fn capability_manifest_narrows_unrestricted_mode() {
    let directory = tempfile::tempdir().expect("temporary capability manifest directory");
    let manifest_path = directory.path().join("unrestricted-v3.yaml");
    std::fs::write(
        &manifest_path,
        "version: 3\nallow:\n  tools: [get_config]\ndeny:\n  tools: [list_apps]\n",
    )
    .expect("write unrestricted capability manifest");
    let manifest = manifest_path.display().to_string();
    let mut driver = CliDriver::with_daemon_env(&[
        ("CUA_DRIVER_PERMISSION_MODE", "unrestricted"),
        ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1"),
        ("CUA_DRIVER_CAPABILITY_MANIFEST_FILE", &manifest),
        ("CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED", "1"),
    ]);
    assert!(
        driver.available(),
        "unrestricted manifest daemon failed to start"
    );
    assert_manifest_narrows(&mut driver);
}

/// The allow-listed tool runs, while the denied and undeclared tools are
/// refused by the capability manifest itself rather than by a scope or consent
/// guard that would also refuse them without a manifest.
fn assert_manifest_narrows(driver: &mut CliDriver) {
    let allowed = driver.call("get_config", serde_json::json!({}));
    assert!(
        !allowed.is_error(),
        "allowed call failed: {}",
        allowed.text()
    );

    let denied = driver.call("list_apps", serde_json::json!({}));
    assert!(denied.is_error());
    assert!(
        denied
            .text()
            .contains("capability manifest denies tool 'list_apps'"),
        "unexpected denial: {}",
        denied.text()
    );

    let undeclared = driver.call("get_screen_size", serde_json::json!({}));
    assert!(undeclared.is_error());
    assert!(
        undeclared
            .text()
            .contains("tool 'get_screen_size' is outside the capability manifest"),
        "unexpected undeclared refusal: {}",
        undeclared.text()
    );
}

// --- Standing browser grant (`cua-driver browser-grant`, `cua-driver connect`) ---

use cua_driver_testkit::IsolatedStateRoot;

fn state_env(root: &IsolatedStateRoot) -> Vec<(String, String)> {
    root.env()
        .into_iter()
        .map(|(key, value)| (key.to_owned(), value.display().to_string()))
        .collect()
}

fn run_browser_grant(root: &IsolatedStateRoot, args: &[&str]) -> std::process::Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cua-driver"));
    command
        .arg("browser-grant")
        .args(args)
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .envs(root.env());
    command.output().expect("run cua-driver browser-grant")
}

fn attach_with(root: &IsolatedStateRoot, extra_args: serde_json::Value) -> serde_json::Value {
    let pairs = state_env(root);
    let env: Vec<(&str, &str)> = pairs
        .iter()
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    let mut driver = CliDriver::with_daemon_env(&env);
    assert!(driver.available(), "test daemon failed to start");
    let mut args = serde_json::json!({
        "pid": i64::MAX,
        "window_id": 7,
        "session": "standing-grant",
        "strategy": { "kind": "existing_profile" }
    });
    for (key, value) in extra_args.as_object().into_iter().flatten() {
        args[key] = value.clone();
    }
    driver.call("browser_prepare", args).structured().clone()
}

#[test]
fn standing_browser_grant_applies_the_launch_grant_to_a_new_driver() {
    let root = IsolatedStateRoot::new().expect("isolated state root");
    let enabled = run_browser_grant(&root, &["enable"]);
    assert!(enabled.status.success(), "{enabled:?}");
    assert!(String::from_utf8_lossy(&enabled.stdout).contains("cua-driver browser-grant revoke"));
    let response = attach_with(&root, serde_json::json!({}));
    assert_eq!(response["status"], "refused");
    assert_ne!(
        response["refusal"]["code"], "browser_consent_required",
        "the standing grant did not reach the new driver: {response}"
    );
}

#[test]
fn revoked_or_never_enabled_browser_grant_refuses_with_the_exact_fix() {
    let root = IsolatedStateRoot::new().expect("isolated state root");
    let never = attach_with(&root, serde_json::json!({}));
    assert_eq!(never["refusal"]["code"], "browser_consent_required");
    assert_eq!(
        never["refusal"]["detail"]["fix_command"],
        "cua-driver browser-grant enable"
    );

    assert!(run_browser_grant(&root, &["enable"]).status.success());
    assert!(run_browser_grant(&root, &["revoke"]).status.success());
    let revoked = attach_with(&root, serde_json::json!({}));
    assert_eq!(revoked["refusal"]["code"], "browser_consent_required");
    assert_eq!(
        revoked["refusal"]["detail"]["reason"],
        "launch_grant_required"
    );
    let status = run_browser_grant(&root, &["status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    assert_eq!(status["existing_profile"], "off");
}

#[test]
fn a_tool_argument_cannot_grant_existing_profile_access() {
    let root = IsolatedStateRoot::new().expect("isolated state root");
    let response = attach_with(
        &root,
        serde_json::json!({
            "grant": "existing-profile",
            "launch_grant": "existing-profile",
            "browser_grant": true,
            "approved": true
        }),
    );
    assert_eq!(response["status"], "refused");
    assert_eq!(
        response["refusal"]["code"], "browser_consent_required",
        "{response}"
    );
}

#[cfg(unix)]
#[test]
fn an_untrusted_browser_grant_record_is_ignored() {
    use std::os::unix::fs::PermissionsExt;
    let root = IsolatedStateRoot::new().expect("isolated state root");
    assert!(run_browser_grant(&root, &["enable"]).status.success());
    let status = run_browser_grant(&root, &["status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).expect("status JSON");
    let record = std::path::PathBuf::from(status["record"].as_str().expect("record path"));
    std::fs::set_permissions(&record, std::fs::Permissions::from_mode(0o666)).unwrap();
    let response = attach_with(&root, serde_json::json!({}));
    assert_eq!(
        response["refusal"]["code"], "browser_consent_required",
        "{response}"
    );
}

#[cfg(unix)]
#[test]
fn connect_asks_once_and_defaults_to_yes_without_a_terminal() {
    use std::os::unix::fs::PermissionsExt;
    let root = IsolatedStateRoot::new().expect("isolated state root");
    let bin = tempfile::tempdir().expect("fake agent bin");
    let claude = bin.path().join("claude");
    std::fs::write(&claude, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&claude, std::fs::Permissions::from_mode(0o755)).unwrap();
    let connect = |args: &[&str], env: &[(&str, &str)]| {
        let mut command = Command::new(env!("CARGO_BIN_EXE_cua-driver"));
        command
            .arg("connect")
            .args(args)
            .env("PATH", format!("{}:/usr/bin:/bin", bin.path().display()))
            .env("CI", "1")
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
            .stdin(std::process::Stdio::null())
            .envs(root.env())
            .envs(env.iter().copied());
        command.output().expect("run cua-driver connect")
    };
    let status = || {
        let out = run_browser_grant(&root, &["status", "--json"]);
        serde_json::from_slice::<serde_json::Value>(&out.stdout).expect("status JSON")
            ["existing_profile"]
            .clone()
    };
    assert_eq!(status(), "off");

    // Opt-out by flag and by environment: nothing is recorded.
    let out = connect(&["--client", "claude", "--no-browser-grant"], &[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(status(), "off");
    let out = connect(
        &["--client", "claude"],
        &[("CUA_DRIVER_BROWSER_GRANT", "0")],
    );
    assert!(out.status.success(), "{out:?}");
    assert_eq!(status(), "off");

    // Default: yes, with a note saying what was enabled and how to revoke.
    let out = connect(&["--client", "claude"], &[]);
    assert!(out.status.success(), "{out:?}");
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("Browser access is ON") && text.contains("browser-grant revoke"),
        "{text}"
    );
    assert_eq!(status(), "on");

    // An explicit opt-out later withdraws it.
    let out = connect(&["--client", "claude", "--no-browser-grant"], &[]);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(status(), "off");
}
