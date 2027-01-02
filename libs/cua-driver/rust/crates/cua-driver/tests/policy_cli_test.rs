// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Hermetic integration tests for `cua-driver policy check` (offline validation,
//! argument-scoped `deny.rules`, managed + user intersection, JSON output, and
//! exit codes).

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run_policy(home: &Path, args: &[&str]) -> Output {
    // A fresh telemetry home has no pending summary. Even with telemetry
    // enabled, offline checks must leave it untouched on every exit path.
    let telemetry = home.join("telemetry");
    let output = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(args)
        .stdin(Stdio::null())
        .env_remove("DO_NOT_TRACK")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "1")
        .env("CUA_DRIVER_TELEMETRY_HOME", &telemetry)
        .env("CUA_DRIVER_RS_HOME", home)
        .env("HOME", home)
        .output()
        .expect("run cua-driver policy");
    assert!(!telemetry.exists(), "policy wrote telemetry for {args:?}");
    output
}

fn write(dir: &Path, name: &str, contents: &str) -> String {
    let path = dir.join(name);
    fs::write(&path, contents).unwrap();
    path.to_str().unwrap().to_owned()
}

fn stdout(output: Output) -> String {
    String::from_utf8(output.stdout).unwrap()
}

#[test]
fn policy_check_validates_a_file_and_rejects_invalid_or_missing_ones() {
    let dir = tempfile::tempdir().expect("temp dir");
    let valid = write(
        dir.path(),
        "policy.yaml",
        r#"
allow:
  tools: [type_text, press_key]
ask: [launch_app]
deny:
  tools: [clipboard_read]
  rules:
    - tool: type_text
      constraints:
        text: { pattern: "sudo" }
"#,
    );

    let ok = run_policy(dir.path(), &["policy", "check", &valid]);
    assert_eq!(ok.status.code(), Some(0), "{ok:?}");
    let text = stdout(ok);
    for line in [
        "VALID user policy (sha256: ",
        "  allow: 2 tools, 0 rules\n",
        "  ask:   1 tools, 0 rules\n",
        "  deny:  1 tools, 1 rules\n",
    ] {
        assert!(text.contains(line), "{line}: {text}");
    }

    let ok_json = run_policy(dir.path(), &["policy", "check", &valid, "--json"]);
    assert_eq!(ok_json.status.code(), Some(0));
    let parsed: serde_json::Value = serde_json::from_slice(&ok_json.stdout).unwrap();
    assert_eq!(parsed["status"], "valid");
    let layer = &parsed["layers"][0];
    assert_eq!(layer["layer"], "user");
    assert_eq!(layer["sha256"].as_str().unwrap().len(), 64);
    assert_eq!(layer["deny"], serde_json::json!({ "tools": 1, "rules": 1 }));

    let empty_constraint = write(
        dir.path(),
        "invalid.yaml",
        "allow: [type_text]\ndeny:\n  rules:\n    - tool: type_text\n      constraints: { text: {} }\n",
    );
    let rego = write(dir.path(), "policy.rego", "package cua.policy\n");
    let missing = dir.path().join("does-not-exist.yaml");
    for (path, reason) in [
        (
            empty_constraint.as_str(),
            "invalid policy rule or constraint",
        ),
        (rego.as_str(), "expected a YAML or JSON policy file"),
        (missing.to_str().unwrap(), "does not exist"),
    ] {
        let bad = run_policy(dir.path(), &["policy", "check", path]);
        assert_eq!(bad.status.code(), Some(1), "{path}");
        let stderr = String::from_utf8(bad.stderr).unwrap();
        assert!(stderr.contains(reason), "{reason}: {stderr}");
    }
}

#[test]
fn policy_check_evaluates_deny_rules_and_managed_intersection() {
    let dir = tempfile::tempdir().expect("temp dir");
    let managed = write(
        dir.path(),
        "managed.yaml",
        r#"
allow: [type_text, press_key, launch_app]
deny:
  rules:
    - tool: type_text
      constraints:
        text: { pattern: "sudo" }
"#,
    );
    let user = write(
        dir.path(),
        "user.yaml",
        r#"
allow: [type_text, press_key]
ask: [launch_app]
deny:
  rules:
    - tool: press_key
      constraints:
        key: { allowed: [delete] }
"#,
    );
    let check = |managed: Option<&str>, tool: &str, args: &str, json: bool| {
        let mut argv = vec!["policy", "check", &user, "--tool", tool, "--args", args];
        if let Some(managed) = managed {
            argv.extend(["--managed", managed]);
        }
        if json {
            argv.push("--json");
        }
        run_policy(dir.path(), &argv)
    };

    let allow = check(Some(&managed), "type_text", r#"{"text":"hello"}"#, false);
    assert_eq!(allow.status.code(), Some(0));
    assert_eq!(stdout(allow), "ALLOW\n  managed: ALLOW\n  user:    ALLOW\n");

    // The managed deny rule wins although the user policy allows the tool.
    let denied = check(Some(&managed), "type_text", r#"{"text":"sudo ls"}"#, true);
    assert_eq!(denied.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&denied.stdout).unwrap();
    let reason = "Permission denied: tool 'type_text' denied by policy";
    assert_eq!(
        report,
        serde_json::json!({
            "tool": "type_text",
            "allowed": false,
            "decision": { "outcome": "deny", "reason": reason },
            "layer_results": [
                { "layer": "managed", "decision": { "outcome": "deny", "reason": reason } },
                { "layer": "user", "decision": { "outcome": "allow" } },
            ],
        })
    );

    for (tool, args, code, expected) in [
        ("press_key", r#"{"key":"return"}"#, 0, "ALLOW\n"),
        (
            "press_key",
            r#"{"key":"delete"}"#,
            1,
            "DENY: Permission denied: tool 'press_key' denied by policy\n",
        ),
        // A call that needs approval is not an allowed call.
        ("launch_app", r#"{"name":"Safari"}"#, 1, "ASK\n"),
    ] {
        let output = check(None, tool, args, false);
        assert_eq!(output.status.code(), Some(code), "{tool} {args}");
        assert_eq!(stdout(output), expected, "{tool} {args}");
    }
}

#[test]
fn policy_check_usage_errors_exit_64() {
    let dir = tempfile::tempdir().expect("temp dir");
    let policy = dir.path().join("policy.yaml");
    fs::write(&policy, "allow:\n  tools: [click]\n").unwrap();

    for argv in [
        &["policy"][..],
        &["policy", "unknown"][..],
        &["policy", "check"][..],
        &["policy", "check", policy.to_str().unwrap(), "--args", "{}"][..],
        &[
            "policy",
            "check",
            policy.to_str().unwrap(),
            "--tool",
            "click",
            "--args",
            "not-json",
        ][..],
        &[
            "policy",
            "check",
            policy.to_str().unwrap(),
            "--tool",
            "click",
            "--args",
            "[1,2]",
        ][..],
        &[
            "policy",
            "check",
            policy.to_str().unwrap(),
            "--unknown-flag",
        ][..],
    ] {
        let out = run_policy(dir.path(), argv);
        assert_eq!(
            out.status.code(),
            Some(64),
            "expected exit 64 for {argv:?}, got {:?}: {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    // Help for `policy` and `policy check` works cleanly.
    let help = run_policy(dir.path(), &["policy", "check", "--help"]);
    assert_eq!(help.status.code(), Some(0));
    let help_text = String::from_utf8(help.stdout).unwrap();
    assert!(
        help_text.contains("Usage: cua-driver policy check [OPTIONS] <policy-file>"),
        "{help_text}"
    );
}
