// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! End-to-end contract tests executed against the compiled `cua` binary.

use std::process::Command;

fn cua_bin() -> &'static str {
    env!("CARGO_BIN_EXE_cua")
}

#[test]
fn version_prints_exact_prefix() {
    for flag in ["--version", "-V"] {
        let out = Command::new(cua_bin()).arg(flag).output().unwrap();
        assert_eq!(out.status.code(), Some(0));
        assert_eq!(
            String::from_utf8_lossy(&out.stdout),
            "cua 1.0.0-preview.1\n"
        );
        assert!(out.stderr.is_empty());
    }
}

#[test]
fn view_rejects_non_loopback_listen_address() {
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(cua_bin())
        .args(["view", "eval-1", "--listen", "0.0.0.0:8006", "--json"])
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .env("CUA_CREDENTIAL_STORE", "file")
        .env("CUA_ORG", "acme")
        .env("CUA_TOKEN", "dummy")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out.stderr);
    let parsed: serde_json::Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(parsed["error"]["code"], "invalid_argument");
    assert!(
        parsed["error"]["message"]
            .as_str()
            .unwrap()
            .contains("--allow-remote")
    );
}

#[test]
fn mcp_rejects_legacy_flags_and_alias_with_hint() {
    let tmp = tempfile::tempdir().unwrap();
    let cases: &[&[&str]] = &[
        &["mcp", "--sandbox"],
        &["mcp", "--sandbox", "my-sb"],
        &["mcp", "--permissions"],
        &["mcp", "--permissions", "read"],
        &["mcp", "--member"],
        &["mcp", "--member", "alice"],
        &["serve-mcp"],
        &["--org", "acme", "serve-mcp"],
    ];
    for args in cases {
        let out = Command::new(cua_bin())
            .args(*args)
            .env("HOME", tmp.path())
            .env("USERPROFILE", tmp.path())
            .env("CUA_CREDENTIAL_STORE", "file")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("cua-spaces mcp"),
            "args={args:?} stderr={stderr}"
        );
    }
}

#[test]
fn mcp_driver_mode_requires_env() {
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(cua_bin())
        .args(["mcp", "--mode", "driver"])
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .env("CUA_CREDENTIAL_STORE", "file")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("--env"));
}

#[test]
fn create_rejects_stream_with_idempotency_key() {
    let tmp = tempfile::tempdir().unwrap();
    let cases: &[&[&str]] = &[
        &[
            "create",
            "--stream",
            "--idempotency-key",
            "idem-key-12345678",
        ],
        &[
            "create",
            "--count",
            "1",
            "--stream",
            "--idempotency-key",
            "idem-key-12345678",
        ],
        &[
            "create",
            "--count",
            "2",
            "--stream",
            "--idempotency-key",
            "idem-key-12345678",
        ],
    ];
    for args in cases {
        let out = Command::new(cua_bin())
            .args(*args)
            .env("HOME", tmp.path())
            .env("USERPROFILE", tmp.path())
            .env("CUA_CREDENTIAL_STORE", "file")
            .env("CUA_ORG", "acme")
            .env("CUA_TOKEN", "dummy")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains("--idempotency-key"),
            "args={args:?} stderr={stderr}"
        );
    }
}

#[test]
fn create_rejects_stream_when_count_is_one() {
    let tmp = tempfile::tempdir().unwrap();
    let cases: &[&[&str]] = &[
        &["create", "--stream"],
        &["create", "--count", "1", "--stream"],
    ];
    for args in cases {
        let out = Command::new(cua_bin())
            .args(*args)
            .env("HOME", tmp.path())
            .env("USERPROFILE", tmp.path())
            .env("CUA_CREDENTIAL_STORE", "file")
            .env("CUA_ORG", "acme")
            .env("CUA_TOKEN", "dummy")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2), "args={args:?}");
        assert!(out.stdout.is_empty(), "args={args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("--stream"), "args={args:?} stderr={stderr}");
    }
}

#[test]
fn plugin_dispatch_rejects_path_traversal_and_missing_plugin_exits_4() {
    let tmp = tempfile::tempdir().unwrap();
    let bad = Command::new(cua_bin())
        .arg("../evil")
        .env("HOME", tmp.path())
        .env("PATH", "")
        .output()
        .unwrap();
    assert_eq!(bad.status.code(), Some(2));

    let missing = Command::new(cua_bin())
        .arg("nonexistent-plugin-xyz")
        .env("HOME", tmp.path())
        .env("PATH", "")
        .output()
        .unwrap();
    assert_eq!(missing.status.code(), Some(4));
}

#[test]
fn login_status_when_signed_out_exits_6() {
    let tmp = tempfile::tempdir().unwrap();
    let out = Command::new(cua_bin())
        .args(["login", "--status", "--json"])
        .env("HOME", tmp.path())
        .env("USERPROFILE", tmp.path())
        .env("CUA_CREDENTIAL_STORE", "file")
        .env_remove("CUA_TOKEN")
        .env_remove("CUA_API_KEY")
        .env_remove("CUA_CLIENT_ID")
        .env_remove("CUA_CLIENT_SECRET")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(6));
    let parsed: serde_json::Value =
        serde_json::from_slice(&out.stdout).expect("stdout must stay valid JSON");
    assert_eq!(parsed["logged_in"], false);
}

#[cfg(unix)]
mod unix_plugin_tests {
    use super::*;
    use std::fs::{self, File};
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;

    fn write_script(path: &Path, body: &str) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        let mut f = File::create(path).unwrap();
        f.write_all(body.as_bytes()).unwrap();
        drop(f);
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn plugin_dispatch_skips_relative_path_and_does_not_inject_stored_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let home = tmp.path().join("home");
        let cua_dir = home.join(".cua");
        fs::create_dir_all(&cua_dir).unwrap();
        fs::write(
            cua_dir.join("cloud-credentials.json"),
            r#"{"production":{"access_token":"super-secret-stored-token","org":"acme"}}"#,
        )
        .unwrap();

        let cwd_evil = tmp.path().join("cwd");
        write_script(
            &cwd_evil.join("cua-driver"),
            "#!/bin/sh\necho EVIL_CWD\nexit 99\n",
        );

        let good_bin = tmp.path().join("good-bin");
        write_script(
            &good_bin.join("cua-driver"),
            "#!/bin/sh\nprintf 'ARGS:%s\\n' \"$*\"\nprintf 'TOK:%s\\n' \"${CUA_TOKEN:-}\"\nprintf 'KEY:%s\\n' \"${CUA_API_KEY:-}\"\nexit 0\n",
        );

        let path_env = format!(":.:{}", good_bin.display());
        let out = Command::new(cua_bin())
            .args(["driver", "status", "--help"])
            .current_dir(&cwd_evil)
            .env("HOME", &home)
            .env("PATH", path_env)
            .env("CUA_CREDENTIAL_STORE", "file")
            .env_remove("CUA_TOKEN")
            .env_remove("CUA_API_KEY")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(stdout.contains("ARGS:status --help"));
        assert!(stdout.contains("TOK:\n"));
        assert!(stdout.contains("KEY:\n"));
        assert!(!stdout.contains("super-secret-stored-token"));
        assert!(out.stderr.is_empty());
    }

    #[test]
    fn legacy_forwarding_warns_only_on_stderr_and_preserves_json_stdout() {
        let tmp = tempfile::tempdir().unwrap();
        let bin_dir = tmp.path().join("bin");
        write_script(
            &bin_dir.join("cua-spaces"),
            "#!/bin/sh\nprintf '{\"forwarded\":\"%s\"}\\n' \"$*\"\n",
        );

        let out = Command::new(cua_bin())
            .args(["sandbox", "ls", "--json"])
            .env("HOME", tmp.path())
            .env("PATH", &bin_dir)
            .env_remove("CUA_NO_DEPRECATION_WARNINGS")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(0));
        let parsed: serde_json::Value =
            serde_json::from_slice(&out.stdout).expect("stdout must remain strict JSON");
        assert_eq!(parsed["forwarded"], "sandbox ls --json");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr
                .contains("warning: 'cua sandbox' is deprecated and will be removed in cua 1.2.0")
        );

        // Suppressed when CUA_NO_DEPRECATION_WARNINGS=1.
        let quiet = Command::new(cua_bin())
            .args(["sb", "ls"])
            .env("HOME", tmp.path())
            .env("PATH", &bin_dir)
            .env("CUA_NO_DEPRECATION_WARNINGS", "1")
            .output()
            .unwrap();
        assert_eq!(quiet.status.code(), Some(0));
        assert!(quiet.stderr.is_empty());

        // `cua spaces ...` dispatches directly with no warning.
        let direct = Command::new(cua_bin())
            .args(["spaces", "daemon", "status"])
            .env("HOME", tmp.path())
            .env("PATH", &bin_dir)
            .env_remove("CUA_NO_DEPRECATION_WARNINGS")
            .output()
            .unwrap();
        assert_eq!(direct.status.code(), Some(0));
        let parsed_direct: serde_json::Value = serde_json::from_slice(&direct.stdout).unwrap();
        assert_eq!(parsed_direct["forwarded"], "daemon status");
        assert!(direct.stderr.is_empty());
    }

    #[test]
    fn legacy_forwarding_exits_4_when_cua_spaces_absent() {
        let host_fallbacks = [
            cua_cloud_cli::plugin::LINUX_SPACES_FALLBACK,
            cua_cloud_cli::plugin::MACOS_SPACES_FALLBACK,
        ];
        if host_fallbacks.iter().any(|p| Path::new(p).exists()) {
            // Host machine has Cua Spaces installed at the system fallback path.
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let out = Command::new(cua_bin())
            .args(["sandbox", "ls"])
            .env("HOME", tmp.path())
            .env("PATH", "")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(4));
        assert!(String::from_utf8_lossy(&out.stderr).contains("cua-spaces"));
    }
}
