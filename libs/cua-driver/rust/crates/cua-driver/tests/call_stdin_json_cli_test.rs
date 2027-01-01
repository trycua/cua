// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver call <tool>` with its JSON arguments piped on stdin.

use std::io::Write as _;
use std::process::{Command, Output, Stdio};

use cua_driver_testkit::CliDriver;

fn call_with_stdin(socket: &str, tool: &str, input: &[u8]) -> Output {
    let mut child = Command::new(env!("CARGO_BIN_EXE_cua-driver"))
        .args(["call", tool, "--socket", socket])
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn cua-driver call");
    let mut stdin = child.stdin.take().expect("piped stdin");
    stdin.write_all(input).expect("write stdin");
    drop(stdin);
    child.wait_with_output().expect("wait for cua-driver call")
}

#[test]
fn unreadable_piped_arguments_never_run_the_tool_without_them() {
    let driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let socket = driver.daemon_socket().expect("test daemon socket");

    // `get_config` needs no arguments, so it succeeds if the call goes out.
    for input in [
        &br#"{"session":"a",}"#[..],
        br#"{"session":"a""#,
        b"{session:a}",
        b"{\"session\":\"\xff\"}",
        // UTF-16, as some Windows shells write files.
        b"\xff\xfe{\0}\0",
    ] {
        let shown = String::from_utf8_lossy(input);
        let output = call_with_stdin(socket, "get_config", input);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{shown}: {stderr}");
        assert!(output.stdout.is_empty(), "{shown}: the tool ran");
        assert!(stderr.contains("JSON arguments on stdin"), "{stderr}");
    }
}

#[test]
fn empty_stdin_still_means_no_arguments() {
    let driver = CliDriver::new();
    assert!(driver.available(), "test daemon failed to start");
    let socket = driver.daemon_socket().expect("test daemon socket");

    for input in [&b""[..], b" \r\n", b"\xef\xbb\xbf\r\n", b"{}\n"] {
        let output = call_with_stdin(socket, "get_config", input);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{input:?}: {stderr}");
        assert!(!output.stdout.is_empty(), "{input:?}");
    }
}
