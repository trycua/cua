// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which session separate `cua-driver call` processes share. Each test runs
//! its calls in a shell with its own pty, or with no controlling terminal.

#![cfg(unix)]

use std::os::fd::{FromRawFd as _, OwnedFd};
use std::os::unix::process::CommandExt as _;
use std::process::{Command, Output, Stdio};

use cua_driver_testkit::CliDriver;
use serde_json::Value;

const DRIVER: &str = env!("CARGO_BIN_EXE_cua-driver");

fn open_pty() -> (OwnedFd, OwnedFd) {
    let (mut controller, mut terminal) = (-1, -1);
    // SAFETY: openpty fills both descriptors, and nothing else owns them.
    unsafe {
        let status = libc::openpty(
            &mut controller,
            &mut terminal,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        );
        assert_eq!(status, 0, "{}", std::io::Error::last_os_error());
        (
            OwnedFd::from_raw_fd(controller),
            OwnedFd::from_raw_fd(terminal),
        )
    }
}

/// Run `script` as the leader of a new process session. `$0` is the driver and
/// `$1` the daemon's socket.
fn shell(script: &str, driver: &CliDriver, in_terminal: bool) -> Output {
    let socket = driver.daemon_socket().expect("test daemon socket");
    let pty = in_terminal.then(open_pty);
    let (_controller, stdin) = match pty {
        Some((controller, terminal)) => (Some(controller), Stdio::from(terminal)),
        None => (None, Stdio::null()),
    };
    let mut command = Command::new("/bin/sh");
    command
        .args(["-c", script, DRIVER, socket])
        .env_remove("CUA_DRIVER_SESSION")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .stdin(stdin);
    // SAFETY: the hook only makes async-signal-safe calls.
    unsafe {
        command.pre_exec(move || {
            if libc::setsid() == -1
                || (in_terminal && libc::ioctl(0, libc::TIOCSCTTY as _, 0) == -1)
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command.output().expect("run the shell")
}

/// The JSON documents a script printed, in order.
fn printed(output: &Output) -> Vec<Value> {
    serde_json::Deserializer::from_slice(&output.stdout)
        .into_iter()
        .collect::<Result<_, _>>()
        .unwrap_or_else(|error| {
            panic!(
                "{error}: {}{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            )
        })
}

const START_THEN_GET: &str =
    r#""$0" call start_session --socket "$1"; "$0" call get_session --socket "$1""#;

#[test]
fn unnamed_calls_in_one_terminal_share_a_session() {
    let driver = CliDriver::with_binary(DRIVER);
    assert!(driver.available(), "test daemon failed to start");

    let first = printed(&shell(START_THEN_GET, &driver, true));
    let name = first[0]["session"].as_str().expect("session name");
    assert!(name.starts_with("terminal-"), "{first:?}");
    assert_eq!(first[1]["session"], name, "{first:?}");
    assert_eq!(first[1]["implicit"], false, "{first:?}");

    let second = printed(&shell(START_THEN_GET, &driver, true));
    assert_ne!(second[0]["session"], name, "another terminal: {second:?}");
    assert_eq!(second[1]["session"], second[0]["session"], "{second:?}");
}

#[test]
fn unnamed_calls_without_a_terminal_share_nothing() {
    let driver = CliDriver::with_binary(DRIVER);
    assert!(driver.available(), "test daemon failed to start");

    let calls = printed(&shell(START_THEN_GET, &driver, false));
    assert_eq!(calls[0]["session"], "", "{calls:?}");
    assert_eq!(calls[1]["code"], "session_not_started", "{calls:?}");

    let output = shell(r#""$0" sessions get --socket "$1""#, &driver, false);
    assert_eq!(output.status.code(), Some(64));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("--session") && stderr.contains("CUA_DRIVER_SESSION"),
        "{stderr}"
    );
}

#[test]
fn a_generated_session_serves_later_calls_until_it_is_ended() {
    let driver = CliDriver::with_binary(DRIVER);
    assert!(driver.available(), "test daemon failed to start");

    let script = r#"
        set -e
        CUA_DRIVER_SESSION="$("$0" session start --socket "$1")"
        export CUA_DRIVER_SESSION
        "$0" call get_session --socket "$1"
        "$0" session get --json --socket "$1"
        "$0" session end --json --socket "$1"
        ! "$0" call get_config --socket "$1"
    "#;
    // The environment also wins over the terminal.
    let output = shell(script, &driver, true);
    assert!(output.status.success(), "{output:?}");
    let calls = printed(&output);
    let name = calls[0]["session"].as_str().expect("session name");
    assert!(name.starts_with("session-"), "{calls:?}");
    assert_eq!(calls[1]["session"], name, "{calls:?}");
    assert_eq!(
        calls[2],
        serde_json::json!({"session": name, "active": false})
    );
    assert_eq!(calls[3]["refusal"]["code"], "session_ended", "{calls:?}");
}
