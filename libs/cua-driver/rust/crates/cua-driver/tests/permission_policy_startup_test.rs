// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Explicit permission-policy configuration must fail before a daemon exposes
//! an action endpoint.

use std::process::{Command, Stdio};

/// `serve` exits with this code when startup authorization or configuration
/// is rejected. Each OS keeps the code it has always used.
const STARTUP_AUTHORIZATION_EXIT: i32 = if cfg!(target_os = "macos") { 64 } else { 1 };

fn test_socket(directory: &tempfile::TempDir, suffix: &str) -> String {
    #[cfg(not(unix))]
    let _ = directory;
    #[cfg(unix)]
    {
        directory
            .path()
            .join(format!("{suffix}.sock"))
            .display()
            .to_string()
    }
    #[cfg(target_os = "windows")]
    {
        format!(r"\\.\pipe\cua-driver-{suffix}-{}", std::process::id())
    }
}

type Env<'a> = &'a [(&'a str, &'a str)];

/// Start a daemon or a direct MCP server that must refuse its configuration.
fn rejected(args: &[&str], env: Env) -> std::process::Output {
    Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(args)
        .stdin(Stdio::null())
        .env("CUA_DRIVER_RS_PERMISSIONS_GATE", "0")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .envs(env.iter().copied())
        .output()
        .expect("run a rejected cua-driver configuration")
}

/// The exit status and the hint a user of the real command sees. Which options
/// are refused is covered by the parser's own tests.
#[test]
fn mcp_rejects_serve_only_authorization_flags() {
    let output = rejected(&["mcp", "--direct", "--permission-mode", "bounded"], &[]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(64), "{stderr}");
    for expected in [
        "unexpected argument '--permission-mode' found",
        "CUA_DRIVER_PERMISSION_MODE",
        "mcp --socket",
    ] {
        assert!(stderr.contains(expected), "{expected}: {stderr}");
    }
}

/// A server that owns its runtime checks the same configuration before it
/// writes any protocol output.
#[test]
fn direct_mcp_refuses_invalid_authorization_before_requests() {
    let cases: [(Env, &str); 3] = [
        (
            &[("CUA_DRIVER_PERMISSION_MODE", "bounded")],
            "requires --capability-manifest",
        ),
        (
            &[
                ("CUA_DRIVER_PERMISSION_MODE", "unrestricted"),
                ("CUA_DRIVER_DANGEROUSLY_BYPASS_APPROVALS", "1"),
                ("CUA_DRIVER_DISABLE_UNRESTRICTED", "1"),
            ],
            "unrestricted is disabled",
        ),
        (
            &[("CUA_DRIVER_POLICY_FILE", "/nonexistent/cua-policy.yaml")],
            "configured permission policy path does not exist",
        ),
    ];
    for (env, reason) in cases {
        let output = rejected(&["mcp", "--direct"], env);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{reason}: {stderr}");
        assert!(stderr.contains(reason), "{reason}: {stderr}");
        assert!(output.stdout.is_empty(), "{reason}");
    }
}

/// Every contradictory, incomplete or unapproved configuration stops `serve`
/// before it binds an action endpoint.
#[test]
fn serve_refuses_invalid_authorization_before_bind() {
    let directory = tempfile::tempdir().expect("temporary policy test directory");
    let write = |name: &str, contents: &str| {
        let path = directory.path().join(name);
        std::fs::write(&path, contents).expect("write capability manifest");
        path.display().to_string()
    };
    let valid = write(
        "valid.yaml",
        "version: 3\nexpires_after: 1h\nidle_timeout: 10m\nresources: {}\nallow:\n  tools: [start_session, get_session, end_session]\ndeny:\n  tools: [browser_cdp]\n",
    );
    let no_lifetime = write(
        "no-lifetime.yaml",
        "version: 3\nresources: {}\nallow:\n  tools: [start_session]\n",
    );
    // One path where the format takes a list. Skipping it would leave the
    // denied directory open.
    let unreadable_deny = write(
        "unreadable-deny.yaml",
        "version: 3\nexpires_after: 1h\nidle_timeout: 10m\nresources:\n  files:\n    deny: /data/secrets\nallow:\n  tools: [start_session]\n",
    );
    let missing = directory.path().join("missing.yaml").display().to_string();
    let missing_policy = "configured permission policy path does not exist";
    let cases: [(&[&str], Env, &str); 11] = [
        (&[], &[("CUA_DRIVER_POLICY_FILE", &missing)], missing_policy),
        (
            &[],
            &[("CUA_DRIVER_MANAGED_POLICY_FILE", &missing)],
            missing_policy,
        ),
        (
            &["--permission-mode", "unrestricted"],
            &[],
            "requires --dangerously-bypass-approvals",
        ),
        (
            &[
                "--permission-mode",
                "standard",
                "--dangerously-bypass-approvals",
            ],
            &[],
            "cannot be combined with a non-unrestricted --permission-mode",
        ),
        // The flag alone selects unrestricted mode, which an administrator
        // can disable.
        (
            &["--dangerously-bypass-approvals"],
            &[("CUA_DRIVER_DISABLE_UNRESTRICTED", "1")],
            "unrestricted is disabled by managed startup configuration",
        ),
        (
            &["--permission-mode", "bounded"],
            &[],
            "requires --capability-manifest",
        ),
        (
            &[
                "--permission-mode",
                "bounded",
                "--capability-manifest",
                &valid,
            ],
            &[],
            "requires --approve-capability-manifest",
        ),
        (
            &[
                "--permission-mode",
                "bounded",
                "--capability-manifest",
                &no_lifetime,
                "--approve-capability-manifest",
            ],
            &[],
            "requires capability manifest expires_after and idle_timeout",
        ),
        (
            &[
                "--permission-mode",
                "bounded",
                "--capability-manifest",
                &unreadable_deny,
                "--approve-capability-manifest",
            ],
            &[],
            "resources.files.deny",
        ),
        (
            &[
                "--permission-mode",
                "standard",
                "--capability-manifest",
                &valid,
            ],
            &[],
            "requires --approve-capability-manifest",
        ),
        (
            &[
                "--permission-mode",
                "standard",
                "--approve-capability-manifest",
            ],
            &[],
            "requires --capability-manifest",
        ),
    ];
    for (index, (options, env, reason)) in cases.into_iter().enumerate() {
        let socket = test_socket(&directory, &format!("rejected-{index}"));
        let mut args = vec!["serve", "--socket", &socket];
        args.extend(["--no-overlay", "--no-permissions-gate"]);
        args.extend(options);
        let output = rejected(&args, env);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(
            output.status.code(),
            Some(STARTUP_AUTHORIZATION_EXIT),
            "{options:?} {env:?}: {stderr}"
        );
        assert!(stderr.contains(reason), "{options:?} {env:?}: {stderr}");
        #[cfg(unix)]
        assert!(
            !std::path::Path::new(&socket).exists(),
            "{options:?} {env:?} bound its socket first"
        );
    }
}

#[test]
fn invalid_app_exclusions_never_start_a_direct_server() {
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("exclusions.json");
    let path = file.display().to_string();
    for contents in [
        None,
        Some(r#"{"excluded_apps":null}"#),
        Some(r#"{"excluded_apps":{"exclude_pids":[]}}"#),
        Some(r#"{"excluded_apps":{"password_managers":true},}"#),
        Some(r#"{"excluded_apps":{"password_managers":true},"excluded_apps":{}}"#),
    ] {
        if let Some(doc) = contents {
            std::fs::write(&file, doc).unwrap();
        }
        for variable in ["CUA_DRIVER_POLICY_FILE", "CUA_DRIVER_MANAGED_POLICY_FILE"] {
            let output = rejected(&["mcp", "--direct"], &[(variable, &path)]);
            let error = String::from_utf8_lossy(&output.stderr);
            assert!(!output.status.success(), "{variable} {contents:?}");
            assert!(output.stdout.is_empty());
            assert!(error.contains("exclusions.json"), "{error}");
        }
    }
}
