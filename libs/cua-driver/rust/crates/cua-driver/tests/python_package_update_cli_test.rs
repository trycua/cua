// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The driver inside the `cua-driver` Python package updates with pip. Its
//! update and channel commands must refuse instead of running the standalone
//! installer, which would report success and leave this copy unchanged.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const GUIDANCE: &str = "python -m pip install --upgrade cua-driver";

fn driver_in(dir: &Path) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let driver = dir.join(format!("cua-driver{}", std::env::consts::EXE_SUFFIX));
    // `std::fs::copy` writes, copies permissions, and closes the destination
    // file descriptor before returning; `run` still retries `ETXTBSY` in case
    // a concurrent test thread forked while that descriptor was open.
    std::fs::copy(env!("CARGO_BIN_EXE_cua-driver"), &driver).unwrap();
    driver
}

fn run(driver: &Path, home: &Path, args: &[&str]) -> Output {
    cua_driver_testkit::retry_executable_file_busy(|| {
        Command::new(driver)
            .args(args)
            .env("HOME", home)
            .env("USERPROFILE", home)
            .env("CUA_DRIVER_RS_HOME", home)
            .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "0")
            .output()
    })
    .unwrap()
}

#[test]
fn python_package_driver_refuses_update_and_channel_with_pip_guidance() {
    let root = tempfile::tempdir().unwrap();
    let package = root.path().join("site-packages").join("cua_driver");
    let driver = driver_in(&package.join("bin"));
    std::fs::write(package.join("__init__.py"), "").unwrap();

    // The check comes first: on a build without the guard it fails here,
    // before `--apply` could start the real installer.
    for args in [
        &["check-update", "--json"][..],
        &["update", "--json"],
        &["update", "--apply", "--json"],
    ] {
        let output = run(&driver, root.path(), args);
        assert!(!output.status.success(), "{args:?}");
        let state: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(state["update_available"], false, "{args:?}: {state}");
        assert!(state["install_command"].is_null(), "{args:?}: {state}");
        assert!(
            state["error"].as_str().unwrap().contains(GUIDANCE),
            "{args:?}: {state}"
        );
    }
    let channel = run(&driver, root.path(), &["channel", "set", "nightly"]);
    assert!(!channel.status.success());
    assert!(String::from_utf8_lossy(&channel.stderr).contains(GUIDANCE));
    assert!(!root.path().join("release-channel").exists());
}

#[test]
fn a_cua_driver_folder_that_is_not_a_python_package_is_unmanaged() {
    let root = tempfile::tempdir().unwrap();
    let driver = driver_in(&root.path().join("cua_driver").join("bin"));
    let output = run(&driver, root.path(), &["channel", "set", "stable"]);
    assert!(output.status.success(), "{output:?}");
    assert!(root.path().join("release-channel").exists());
}
