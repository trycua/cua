// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Transport axis: CLI `set_config` visibility across daemon-backed shell
//! processes.
//!
//! `CliDriver` starts a fresh shell process for each call, but all calls go
//! through one test-owned daemon, so a `set_config` in one process must be
//! visible to the next. MCP in-session visibility is owned by
//! `protocol_tools_call_test::get_config_and_check_permissions`.
//!
//! The image test shares a temporary home across daemon restarts. The older
//! `max_image_dimension` probe saves and restores its prior value. Run it with
//!   cargo test -p cua-driver --test transport_config_persistence_test -- --ignored --nocapture

use cua_driver_testkit::{CliDriver, Driver};

const KEY: &str = "max_image_dimension";
/// A distinctive probe value unlikely to be the current setting.
const PROBE: u64 = 1234;

fn config_max_dim(structured: &serde_json::Value) -> Option<u64> {
    structured[KEY].as_u64()
}

/// CLI: a `set_config` in one shell process is observed by a separate
/// `get_config` process through their shared daemon.
#[test]
#[ignore]
fn cli_set_config_visible_across_daemon_backed_invocations() {
    let mut cli = CliDriver::new();
    if !cli.available() {
        eprintln!("[transport] driver binary not built — skipping");
        return;
    }

    // Save the current value so we can restore it.
    let original = config_max_dim(cli.call("get_config", serde_json::json!({})).structured());

    let set = cli.call(
        "set_config",
        serde_json::json!({ "key": KEY, "value": PROBE }),
    );
    assert!(!set.is_error(), "CLI set_config errored: {}", set.text());

    // A fresh shell process must see the daemon-owned value.
    let after = cli.call("get_config", serde_json::json!({}));
    assert_eq!(
        config_max_dim(after.structured()),
        Some(PROBE),
        "CLI set_config was not visible across daemon-backed invocations: {}",
        after.text()
    );

    // Restore.
    if let Some(orig) = original {
        let _ = cli.call(
            "set_config",
            serde_json::json!({ "key": KEY, "value": orig }),
        );
    }
}

#[test]
fn packed_image_preferences_validate_persist_and_reset_through_the_cli() {
    let home = tempfile::tempdir().unwrap();
    let start = || CliDriver::with_daemon_env(&[("HOME", home.path().to_str().unwrap())]);
    let config = |driver: &CliDriver, args: &[&str], ok: bool| {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_cua-driver"))
            .args(["config", "--socket", driver.daemon_socket().unwrap()])
            .args(args)
            .env("HOME", home.path())
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
            .output()
            .unwrap();
        assert_eq!(result.status.success(), ok, "{args:?}: {result:?}");
        String::from_utf8(if ok { result.stdout } else { result.stderr })
            .unwrap()
            .trim()
            .to_owned()
    };
    let first = start();
    assert_eq!(config(&first, &["get", "image.format"], true), "png");
    assert_eq!(config(&first, &["get", "image.quality"], true), "85");
    config(&first, &["set", "image.format", "jpeg"], true);
    config(&first, &["set", "image.quality", "75"], true);
    for (key, value) in [
        ("image.format", "webp"),
        ("image.quality", "96"),
        ("image.quality", "0"),
        ("image.quality", "1.5"),
    ] {
        let error = config(&first, &["set", key, value], false);
        assert!(error.contains(key), "{error}");
    }
    drop(first);
    let second = start();
    assert_eq!(config(&second, &["get", "image.format"], true), "jpeg");
    assert_eq!(config(&second, &["get", "image.quality"], true), "75");
    config(&second, &["set", "image.format", "default"], true);
    assert_eq!(config(&second, &["get", "image.format"], true), "png");
    assert_eq!(config(&second, &["get", "image.quality"], true), "75");
    config(&second, &["set", "image.format", "jpeg"], true);
    config(&second, &["reset"], true);
    assert_eq!(config(&second, &["get", "image.format"], true), "png");
    assert_eq!(config(&second, &["get", "image.quality"], true), "85");
}
