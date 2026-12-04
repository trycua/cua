// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Hermetic integration tests for `cua-driver policy check` (offline validation,
//! argument-scoped `deny.rules`, managed + user intersection, JSON output, and
//! exit codes).

use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn run_policy(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(args)
        .stdin(Stdio::null())
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
        .env("CUA_DRIVER_RS_HOME", home)
        .env("HOME", home)
        .output()
        .expect("run cua-driver policy")
}

#[test]
fn policy_check_validates_yaml_and_rejects_invalid_or_missing_files() {
    let dir = tempfile::tempdir().expect("temp dir");
    let valid_path = dir.path().join("policy.yaml");
    fs::write(
        &valid_path,
        r#"
allow:
  tools: [browser_navigate, hotkey]
deny:
  tools: [shell_execute]
  rules:
    - tool: browser_navigate
      reason: "local file URLs are blocked"
      constraints:
        url: { pattern: "^file://" }
"#,
    )
    .unwrap();

    let ok = run_policy(
        dir.path(),
        &["policy", "check", valid_path.to_str().unwrap()],
    );
    assert_eq!(ok.status.code(), Some(0), "{:?}", ok);
    let stdout = String::from_utf8(ok.stdout).unwrap();
    assert!(stdout.contains("VALID yaml policy"), "{stdout}");
    assert!(stdout.contains("allow: 2 tools, 0 rules"), "{stdout}");
    assert!(stdout.contains("deny:  1 tools, 1 rules"), "{stdout}");

    let ok_json = run_policy(
        dir.path(),
        &["policy", "check", valid_path.to_str().unwrap(), "--json"],
    );
    assert_eq!(ok_json.status.code(), Some(0));
    let parsed: serde_json::Value = serde_json::from_slice(&ok_json.stdout).unwrap();
    assert_eq!(parsed["status"], "valid");
    assert_eq!(parsed["layers"][0]["format"], "yaml");
    assert_eq!(parsed["layers"][0]["allow_tools"], 2);
    assert_eq!(parsed["layers"][0]["deny_tools"], 1);
    assert_eq!(parsed["layers"][0]["deny_rules"], 1);

    // Invalid YAML (empty constraints on a deny rule) exits 1 with clear error.
    let invalid_path = dir.path().join("invalid.yaml");
    fs::write(
        &invalid_path,
        r#"
allow:
  tools: [browser_navigate]
deny:
  rules:
    - tool: browser_navigate
"#,
    )
    .unwrap();
    let bad = run_policy(
        dir.path(),
        &["policy", "check", invalid_path.to_str().unwrap()],
    );
    assert_eq!(bad.status.code(), Some(1));
    let stderr = String::from_utf8(bad.stderr).unwrap();
    assert!(
        stderr.contains("must define at least one constraint"),
        "{stderr}"
    );

    // Missing file exits 1 with clear error.
    let missing = dir.path().join("does-not-exist.yaml");
    let missing_out = run_policy(dir.path(), &["policy", "check", missing.to_str().unwrap()]);
    assert_eq!(missing_out.status.code(), Some(1));
    let missing_stderr = String::from_utf8(missing_out.stderr).unwrap();
    assert!(
        missing_stderr.contains("does not exist"),
        "{missing_stderr}"
    );
}

#[test]
fn policy_check_evaluates_deny_rules_and_managed_intersection() {
    let dir = tempfile::tempdir().expect("temp dir");
    let managed = dir.path().join("managed.yaml");
    let user = dir.path().join("user.yaml");

    fs::write(
        &managed,
        r#"
allow:
  tools: [browser_navigate, hotkey, launch_app]
deny:
  rules:
    - tool: browser_navigate
      reason: "local file URLs are blocked by managed policy"
      constraints:
        url: { pattern: "^file://" }
"#,
    )
    .unwrap();

    fs::write(
        &user,
        r#"
allow:
  tools: [browser_navigate, hotkey]
deny:
  rules:
    - tool: hotkey
      reason: "quit shortcut is disabled"
      constraints:
        keys:
          allowed:
            - [cmd, q]
"#,
    )
    .unwrap();

    // Allowed navigation passes both layers (exit 0).
    let allow = run_policy(
        dir.path(),
        &[
            "policy",
            "check",
            user.to_str().unwrap(),
            "--managed",
            managed.to_str().unwrap(),
            "--tool",
            "browser_navigate",
            "--args",
            r#"{"url":"https://docs.cua.ai"}"#,
        ],
    );
    assert_eq!(allow.status.code(), Some(0));
    let allow_stdout = String::from_utf8(allow.stdout).unwrap();
    assert!(allow_stdout.starts_with("ALLOW\n"), "{allow_stdout}");
    assert!(allow_stdout.contains("managed: ALLOW"), "{allow_stdout}");
    assert!(allow_stdout.contains("user:    ALLOW"), "{allow_stdout}");

    // Managed deny rule blocks file:// even though user allows browser_navigate (exit 1).
    let managed_deny = run_policy(
        dir.path(),
        &[
            "policy",
            "check",
            user.to_str().unwrap(),
            "--managed",
            managed.to_str().unwrap(),
            "--tool",
            "browser_navigate",
            "--args",
            r#"{"url":"file:///etc/passwd"}"#,
            "--json",
        ],
    );
    assert_eq!(managed_deny.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&managed_deny.stdout).unwrap();
    assert_eq!(report["allowed"], false);
    assert_eq!(report["decision"]["outcome"], "deny");
    assert!(report["decision"]["reason"]
        .as_str()
        .unwrap()
        .contains("managed policy: local file URLs are blocked by managed policy"));
    assert_eq!(report["layer_results"][0]["layer"], "managed");
    assert_eq!(report["layer_results"][0]["allowed"], false);
    assert_eq!(report["layer_results"][1]["layer"], "user");
    assert_eq!(report["layer_results"][1]["allowed"], true);

    // User deny rule blocks ["cmd", "q"] while allowing ["cmd", "c"].
    let user_deny = run_policy(
        dir.path(),
        &[
            "policy",
            "check",
            user.to_str().unwrap(),
            "--tool",
            "hotkey",
            "--args",
            r#"{"keys":["cmd","q"]}"#,
        ],
    );
    assert_eq!(user_deny.status.code(), Some(1));
    let deny_stdout = String::from_utf8(user_deny.stdout).unwrap();
    assert_eq!(deny_stdout.trim(), "DENY: quit shortcut is disabled");

    let user_allow = run_policy(
        dir.path(),
        &[
            "policy",
            "check",
            user.to_str().unwrap(),
            "--tool",
            "hotkey",
            "--args",
            r#"{"keys":["cmd","c"]}"#,
        ],
    );
    assert_eq!(user_allow.status.code(), Some(0));
    assert_eq!(
        String::from_utf8(user_allow.stdout).unwrap().trim(),
        "ALLOW"
    );
}

#[test]
fn policy_check_usage_errors_exit_64() {
    let dir = tempfile::tempdir().expect("temp dir");
    let policy = dir.path().join("policy.yaml");
    fs::write(&policy, "allow:\n  tools: [wait]\n").unwrap();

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
            "wait",
            "--args",
            "not-json",
        ][..],
        &[
            "policy",
            "check",
            policy.to_str().unwrap(),
            "--tool",
            "wait",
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
