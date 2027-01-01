// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver recording start` names a directory in the caller's terms, and
//! the daemon that writes it runs in another working directory.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use cua_driver_testkit::CliDriver;

fn recording(socket: &str, cwd: &Path, home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .arg("recording")
        .args(args)
        .args(["--socket", socket])
        .current_dir(cwd)
        .env("HOME", home)
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .output()
        .expect("run cua-driver recording")
}

/// Start a recording in `dir` from `cwd`, stop it, and return what it printed.
fn record(socket: &str, cwd: &Path, home: &Path, dir: &str) -> String {
    let started = recording(socket, cwd, home, &["start", dir]);
    let stderr = String::from_utf8_lossy(&started.stderr);
    assert!(started.status.success(), "{dir}: {stderr}");
    let stopped = recording(socket, cwd, home, &["stop"]);
    let stderr = String::from_utf8_lossy(&stopped.stderr);
    assert!(stopped.status.success(), "{dir}: {stderr}");
    String::from_utf8(started.stdout).unwrap()
}

#[test]
fn a_recording_lands_in_the_directory_the_caller_named() {
    let driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let socket = driver.daemon_socket().expect("test daemon socket");
    let root = tempfile::tempdir().unwrap();
    // Unix reports a working directory with links resolved. Windows resolves to
    // a verbatim path, which cannot be a working directory.
    let root = if cfg!(unix) {
        root.path().canonicalize().unwrap()
    } else {
        root.path().to_owned()
    };
    let (cwd, home) = (root.join("work"), root.join("home"));
    std::fs::create_dir_all(&cwd).unwrap();
    std::fs::create_dir_all(&home).unwrap();

    let absolute = root.join("absolute");
    let cases: [(&str, PathBuf); 4] = [
        ("relative-demo", cwd.join("relative-demo")),
        ("nested/demo", cwd.join("nested").join("demo")),
        ("~/tilde-demo", home.join("tilde-demo")),
        (absolute.to_str().unwrap(), absolute.clone()),
    ];
    for (named, expected) in cases {
        let printed = record(socket, &cwd, &home, named);
        // The daemon writes this file; the CLI only makes the directory.
        assert!(
            expected.join("session.json").is_file(),
            "{named}: nothing was recorded in {}",
            expected.display()
        );
        assert!(
            printed.contains(expected.to_str().unwrap()),
            "{named}: {printed}"
        );
    }
}

#[test]
fn a_start_over_an_earlier_recording_is_refused_and_keeps_it() {
    let driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let socket = driver.daemon_socket().expect("test daemon socket");
    let root = tempfile::tempdir().unwrap();
    let demo = root.path().join("demo");
    std::fs::create_dir_all(demo.join("turn-00001")).unwrap();
    let kept = [
        demo.join("turn-00001").join("action.json"),
        demo.join("session.json"),
    ];
    for path in &kept {
        std::fs::write(path, "earlier").unwrap();
    }

    let started = recording(socket, root.path(), root.path(), &["start", "demo"]);
    let stderr = String::from_utf8_lossy(&started.stderr);
    assert_eq!(started.status.code(), Some(1), "{stderr}");
    assert!(stderr.contains("already holds a recording"), "{stderr}");
    for path in &kept {
        assert_eq!(std::fs::read_to_string(path).unwrap(), "earlier");
    }
}

/// The daemon answers a refused tool with a result marked as an error.
#[test]
fn a_recording_the_daemon_refused_is_not_reported_as_started() {
    let root = tempfile::tempdir().unwrap();
    let manifest = root.path().join("manifest.yaml");
    std::fs::write(&manifest, "version: 3\nallow:\n  tools: [get_config]\n").unwrap();
    let driver = CliDriver::with_daemon_env(&[
        ("CUA_DRIVER_PERMISSION_MODE", "standard"),
        (
            "CUA_DRIVER_CAPABILITY_MANIFEST_FILE",
            manifest.to_str().unwrap(),
        ),
        ("CUA_DRIVER_CAPABILITY_MANIFEST_APPROVED", "1"),
    ]);
    assert!(driver.available(), "test daemon failed to start");
    let socket = driver.daemon_socket().expect("test daemon socket");

    let out = root.path().join("demo");
    for args in [&["start", out.to_str().unwrap()][..], &["stop"]] {
        let output = recording(socket, root.path(), root.path(), args);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stdout}{stderr}");
        assert!(stdout.is_empty(), "{args:?}: {stdout}");
        assert!(stderr.contains("capability manifest"), "{args:?}: {stderr}");
    }
}
