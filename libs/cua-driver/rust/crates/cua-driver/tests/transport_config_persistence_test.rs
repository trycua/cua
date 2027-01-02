// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver config` settings are validated, shared between shell processes
//! through their daemon, and kept across a daemon restart.

use cua_driver_testkit::DaemonDriver;

#[test]
fn packed_image_preferences_validate_persist_and_reset_through_the_cli() {
    let home = tempfile::tempdir().unwrap();
    let start = || {
        DaemonDriver::spawn_with_env(&[("HOME", home.path().to_str().unwrap())])
            .expect("test daemon")
    };
    let config = |driver: &DaemonDriver, args: &[&str], ok: bool| {
        let result = std::process::Command::new(env!("CARGO_BIN_EXE_cua-driver"))
            .args(["config", "--socket", driver.socket()])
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

/// The screenshot size cap is the one numeric setting saved without a section,
/// and each platform has its own built-in cap.
#[test]
fn a_screenshot_size_cap_is_refused_or_saved_and_reset_restores_the_built_in_one() {
    const KEY: &str = "max_image_dimension";
    let home = tempfile::tempdir().unwrap();
    let start = || {
        DaemonDriver::spawn_with_env(&[("HOME", home.path().to_str().unwrap())])
            .expect("test daemon")
    };
    let config = |driver: &DaemonDriver, args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_cua-driver"))
            .args(["config", "--socket", driver.socket()])
            .args(args)
            .env("HOME", home.path())
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
            .output()
            .unwrap()
    };
    let cap = |driver: &DaemonDriver| {
        let result = config(driver, &["get", KEY]);
        assert!(result.status.success(), "{result:?}");
        String::from_utf8(result.stdout).unwrap().trim().to_owned()
    };
    let change = |driver: &DaemonDriver, args: &[&str]| {
        let result = config(driver, args);
        assert!(result.status.success(), "{args:?}: {result:?}");
    };

    let first = start();
    let built_in = cap(&first);
    assert_ne!(built_in, "0", "the built-in cap is not native size");

    change(&first, &["set", KEY, "800"]);
    for value in ["-1", "1.5", "4294967296", "large", "null", "true"] {
        let result = config(&first, &["set", KEY, value]);
        let error = String::from_utf8_lossy(&result.stderr);
        assert_eq!(result.status.code(), Some(1), "{value}: {result:?}");
        assert!(result.stdout.is_empty(), "{value}: {result:?}");
        assert!(error.contains(KEY), "{value}: {error}");
        assert_eq!(cap(&first), "800", "{value}");
    }

    change(&first, &["set", KEY, "default"]);
    assert_eq!(cap(&first), built_in);
    change(&first, &["set", KEY, "0"]);
    assert_eq!(cap(&first), "0");
    change(&first, &["reset"]);
    assert_eq!(cap(&first), built_in);
    drop(first);

    assert_eq!(cap(&start()), built_in, "after a daemon restart");
}
