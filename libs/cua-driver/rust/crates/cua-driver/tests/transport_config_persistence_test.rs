// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver config` settings are validated, shared between shell processes
//! through their daemon, and kept across a daemon restart.

use cua_driver_testkit::CliDriver;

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
