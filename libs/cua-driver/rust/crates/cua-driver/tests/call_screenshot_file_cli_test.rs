// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver call <tool> --screenshot-out-file <path>` must not exit 0
//! without having written the file.

use std::path::Path;
use std::process::{Command, Output, Stdio};

use cua_driver_testkit::CliDriver;

fn call(socket: &str, tool: &str, args: &str, file: Option<&Path>) -> Output {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cua-driver"));
    command
        .args(["call", tool, args, "--socket", socket])
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .stdin(Stdio::null());
    if let Some(file) = file {
        command.arg("--screenshot-out-file").arg(file);
    }
    command.output().expect("run cua-driver call")
}

#[test]
fn a_call_that_saved_no_screenshot_fails_and_still_prints_its_result() {
    let driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let socket = driver.daemon_socket().expect("test daemon socket");
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("shot.png");
    // A screenshot of an earlier run, which a script would read as this one's.
    std::fs::write(&file, "earlier").unwrap();

    // `get_config` succeeds on any host and never returns an image.
    let plain = call(socket, "get_config", "{}", None);
    assert!(plain.status.success(), "{plain:?}");

    let output = call(socket, "get_config", "{}", Some(&file));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("'get_config' ran"), "{stderr}");
    assert!(stderr.contains("the result has no image"), "{stderr}");
    assert_eq!(output.stdout, plain.stdout);
    assert_eq!(std::fs::read(&file).unwrap(), b"earlier");
}

#[test]
fn a_failed_tool_reports_only_its_own_error() {
    let driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let socket = driver.daemon_socket().expect("test daemon socket");
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("shot.png");

    let args = r#"{"image.quality":1000}"#;
    let plain = call(socket, "set_config", args, None);
    let output = call(socket, "set_config", args, Some(&file));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!output.status.success(), "{stderr}");
    assert_eq!(output.status.code(), plain.status.code());
    assert!(!stderr.contains("--screenshot-out-file"), "{stderr}");
    assert!(!file.exists());
}
