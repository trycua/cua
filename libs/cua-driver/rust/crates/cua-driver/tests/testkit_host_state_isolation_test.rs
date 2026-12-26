// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Regression coverage for #4094: testkit-owned daemons must not inherit the
//! developer's installed-product state.
//!
//! This binary contains exactly one test so it can safely point its own
//! `HOME` (and the platform state variables) at a temporary directory before
//! any daemon starts. The real user's files are never touched.

use cua_driver_testkit::{
    driver_binary, ensure_driver_binary, CliDriver, Driver, McpDriver, RawDriver, SHARE_HOST_STATE,
};

fn temporary_host_home() -> tempfile::TempDir {
    let home = tempfile::Builder::new()
        .prefix("cua host home-")
        .tempdir()
        .expect("temporary host home");
    // Only this single-test binary's process environment changes; it runs
    // before any thread or child exists.
    std::env::set_var("HOME", home.path());
    std::env::set_var("CUA_DRIVER_RS_HOME", home.path().join(".cua-driver"));
    if cfg!(target_os = "windows") {
        std::env::set_var("USERPROFILE", home.path());
        std::env::set_var("APPDATA", home.path().join("AppData").join("Roaming"));
        std::env::set_var("LOCALAPPDATA", home.path().join("AppData").join("Local"));
    } else if !cfg!(target_os = "macos") {
        std::env::set_var("XDG_STATE_HOME", home.path().join(".local").join("state"));
    }
    home
}

fn configured_dimension(driver: &mut impl Driver) -> u64 {
    let config = driver.call("get_config", serde_json::json!({}));
    assert!(!config.is_error(), "{}", config.text());
    config.structured()["max_image_dimension"]
        .as_u64()
        .expect("get_config reports the long-edge limit")
}

#[test]
fn testkit_daemons_have_independent_state_roots() {
    if !ensure_driver_binary(&driver_binary()) {
        return;
    }
    let host_home = temporary_host_home();
    let package_home = host_home.path().join(".cua-driver");
    std::fs::create_dir_all(&package_home).unwrap();
    let host_dimension = 1193;
    std::fs::write(
        package_home.join("config.json"),
        serde_json::json!({"max_image_dimension": host_dimension}).to_string(),
    )
    .unwrap();

    let mut shared = McpDriver::spawn_with_env(&[SHARE_HOST_STATE]).expect("shared test daemon");
    assert!(shared.state_root().is_none());
    assert_eq!(configured_dimension(&mut shared), host_dimension);

    let mut mcp = McpDriver::spawn().expect("isolated MCP daemon");
    assert_ne!(configured_dimension(&mut mcp), host_dimension);
    let mcp_root = mcp.state_root().expect("MCP daemon uses an isolated root");
    assert!(!mcp_root.starts_with(host_home.path()));

    let raw = RawDriver::spawn().expect("isolated raw daemon");
    let raw_root = raw.state_root().expect("raw daemon uses an isolated root");
    assert_ne!(raw_root, mcp_root, "each daemon owns its own state root");

    let mut cli = CliDriver::new();
    assert!(cli.available());
    assert_ne!(configured_dimension(&mut cli), host_dimension);
    let cli_root = cli.state_root().expect("isolated CLI daemon");
    assert_ne!(cli_root, mcp_root);
    assert_ne!(cli_root, raw_root);
}
