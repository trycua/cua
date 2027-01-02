// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A host app updates the driver it embeds, wherever the executable is. The
//! update and channel commands must refuse before they ask upstream or run
//! the standalone installer.

use std::process::{Command, Output};

fn run(home: &std::path::Path, bundle_id: Option<&str>, args: &[&str]) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cua-driver"));
    command
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("CUA_DRIVER_RS_HOME", home)
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
        .env("CUA_DRIVER_EMBEDDED", "1")
        .env_remove("CUA_DRIVER_HOST_BUNDLE_ID");
    if let Some(id) = bundle_id {
        command.env("CUA_DRIVER_HOST_BUNDLE_ID", id);
    }
    command.output().unwrap()
}

#[test]
fn an_embedded_driver_leaves_updates_to_its_host() {
    let home = tempfile::tempdir().unwrap();
    for (bundle_id, owner) in [
        (Some("com.example.host"), "part of com.example.host and"),
        (None, "part of the app that embeds it and"),
    ] {
        // The checks come first: without the guard they fail here, before
        // `--apply` could start the real installer.
        for args in [
            &["check-update", "--json"][..],
            &["update", "--json"],
            &["update", "--apply", "--json"],
        ] {
            let output = run(home.path(), bundle_id, args);
            assert!(!output.status.success(), "{args:?}");
            let state: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert!(state["latest_version"].is_null(), "{args:?}: {state}");
            assert!(state["install_command"].is_null(), "{args:?}: {state}");
            let error = state["error"].as_str().unwrap();
            assert!(error.contains(owner), "{args:?}: {state}");
        }
        let channel = run(home.path(), bundle_id, &["channel", "set", "nightly"]);
        assert!(!channel.status.success());
        assert!(String::from_utf8_lossy(&channel.stderr).contains(owner));
    }
    assert!(!home.path().join("release-channel").exists());
}
