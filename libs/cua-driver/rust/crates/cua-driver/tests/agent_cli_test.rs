// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-driver apps`, `computer`, `browser` and `session` against a real
//! daemon. Nothing here selects an app, reads a screen or sends input.

use cua_driver_testkit::DaemonDriver;
use serde_json::{json, Value};
use std::io::Write as _;
use std::process::{Command, Output, Stdio};

fn daemon() -> DaemonDriver {
    DaemonDriver::spawn_with_binary(env!("CARGO_BIN_EXE_cua-driver")).expect("test daemon")
}

fn command(socket: &str, args: &[&str]) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cua-driver"));
    command
        .args(args)
        .args(["--socket", socket])
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .env_remove("CUA_DRIVER_SESSION")
        .stdin(Stdio::null());
    command
}

fn run(socket: &str, args: &[&str]) -> Output {
    command(socket, args).output().expect("run cua-driver")
}

fn json_of(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| panic!("{error}: {output:?}"))
}

/// The result of one tool call, as `cua-driver mcp` gives it to a client.
fn mcp_result(socket: &str, tool: &str, args: &Value) -> Value {
    let mut child = command(socket, &["mcp", "--allow-desktop"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn cua-driver mcp");
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
    let mut ask = |request: Value| -> Value {
        use std::io::BufRead as _;
        writeln!(stdin, "{request}").unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str(&line).unwrap()
    };
    ask(json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}));
    let mut reply = ask(json!({"jsonrpc":"2.0","id":2,"method":"tools/call",
        "params":{"name":tool,"arguments":args}}));
    drop(stdin);
    assert!(child.wait().unwrap().success());
    reply["result"].take()
}

/// The time a call took is the one thing that differs between two runs of it.
fn without_timing(mut result: Value) -> Value {
    if let Some(timeline) = result.pointer_mut("/_meta/ai.cua~1live/timeline") {
        timeline["duration_ms"].take();
    }
    result
}

#[test]
fn json_output_is_the_mcp_tool_result() {
    let daemon = daemon();
    let socket = daemon.socket();
    for (words, tool, args) in [
        (&["computer"][..], "computer", json!({})),
        (
            &["computer", "click", "--point", "3,4"],
            "computer",
            json!({"actions":[{"click":{"point":[3,4]}}]}),
        ),
        (
            &["computer", "--args", r#"{"query":"Save"}"#],
            "computer",
            json!({"query":"Save"}),
        ),
        (
            &["apps", "--args", r#"{"focus":true}"#],
            "apps",
            json!({"focus":true}),
        ),
        // This process has no window to select.
        (&["apps", "select", "1"], "apps", json!({"select":1})),
    ] {
        let output = run(socket, &[words, &["--json"]].concat());
        let result = json_of(&output);
        assert_eq!(result["isError"], true, "{words:?}: {result}");
        assert_eq!(output.status.code(), Some(1), "{words:?}");
        assert_eq!(
            without_timing(result.clone()),
            without_timing(mcp_result(socket, tool, &args)),
            "{words:?}"
        );
        // Without --json a person reads the same text.
        let plain = run(socket, words);
        let content = result["content"].as_array().unwrap().iter();
        let text: Vec<_> = content.filter_map(|item| item["text"].as_str()).collect();
        assert_eq!(
            String::from_utf8_lossy(&plain.stdout).trim_end(),
            text.join("\n")
        );
    }
    // What the tool cannot parse never becomes a result.
    for bad in [r#"{"script":"1"}"#, r#"{"steps":[]}"#] {
        let output = run(socket, &["browser", "--args", bad, "--json"]);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{stderr}");
        assert!(output.stdout.is_empty());
        assert!(stderr.contains("Invalid browser request"), "{stderr}");
    }
}

#[test]
fn tool_arguments_come_from_options_or_json_and_never_both() {
    let daemon = daemon();
    let socket = daemon.socket();
    for args in [
        &["computer", "--query", "x", "--args", "{}"][..],
        &["computer", "--args", "[]"],
        &["computer", "--args", "{"],
        &["computer", "click"],
        &["computer", "type", "x", "--replace"],
        &["call", "list_apps"],
        &["list_apps"],
        &["grant"],
        &["revoke", "--all"],
        &["perception", "status"],
        &["permissions", "vnc", "shot", "a.png"],
    ] {
        let output = run(socket, args);
        assert_eq!(output.status.code(), Some(64), "{args:?}: {output:?}");
        assert!(output.stdout.is_empty(), "{args:?}");
    }
    // PowerShell puts a byte order mark before what it pipes.
    let mut child = command(socket, &["computer", "--args", "-", "--json"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    write!(
        child.stdin.take().unwrap(),
        "\u{feff}{{\"query\":\"Save\"}}"
    )
    .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(json_of(&output).to_string().contains("No app selected"));
}

fn sessions(socket: &str) -> Vec<String> {
    let list = json_of(&run(socket, &["session", "list", "--json"]));
    let rows = list["sessions"].as_array().expect("sessions").clone();
    rows.iter()
        .map(|row| row["session"].as_str().unwrap().to_owned())
        .collect()
}

#[test]
fn a_named_session_is_opened_by_use_and_ended_by_stop() {
    let daemon = daemon();
    let socket = daemon.socket();
    assert!(sessions(socket).is_empty());
    run(socket, &["computer", "--session", "mail"]);
    run(socket, &["computer", "--session", "mail"]);
    assert_eq!(sessions(socket), ["mail"]);
    command(socket, &["computer"])
        .env("CUA_DRIVER_SESSION", "notes")
        .output()
        .unwrap();
    // The option is more specific than the variable.
    command(socket, &["computer", "--session", "mail"])
        .env("CUA_DRIVER_SESSION", "other")
        .output()
        .unwrap();
    assert_eq!(sessions(socket), ["mail", "notes"]);

    let started = json_of(&run(socket, &["session", "start", "work", "--json"]));
    assert_eq!(started, json!({"session":"work", "started":true}));
    for stopped in [true, false] {
        let reply = json_of(&run(socket, &["session", "stop", "work", "--json"]));
        assert_eq!(reply, json!({"session":"work", "stopped":stopped}));
    }
    assert_eq!(sessions(socket), ["mail", "notes"]);
    // A session without a name is not one.
    assert!(!run(socket, &["computer", "--session", " "])
        .status
        .success());
}

/// Run `script` in a shell of its own terminal.
#[cfg(unix)]
fn in_new_terminal(script: &str) {
    use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
    use std::os::unix::process::CommandExt as _;
    let (mut master, mut terminal) = (-1, -1);
    // SAFETY: openpty fills both descriptors, and nothing else owns them.
    let (_master, terminal) = unsafe {
        let none = std::ptr::null_mut();
        assert_eq!(
            libc::openpty(&mut master, &mut terminal, none, none.cast(), none.cast()),
            0
        );
        (OwnedFd::from_raw_fd(master), OwnedFd::from_raw_fd(terminal))
    };
    let fd = terminal.as_raw_fd();
    let mut shell = Command::new("/bin/sh");
    shell
        .args(["-c", script])
        .env_remove("CUA_DRIVER_SESSION")
        .env("CUA_DRIVER_RS_TELEMETRY_ENABLED", "false")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // SAFETY: setsid and ioctl are async-signal-safe.
    unsafe {
        shell.pre_exec(move || {
            if libc::setsid() < 0 || libc::ioctl(fd, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    // The commands fail, having nothing selected. Only the shell must run.
    shell.status().expect("run a shell in a terminal");
}

/// Two commands typed in one terminal share a session, whatever pipes or
/// scripts they run in. Another terminal has its own.
#[cfg(unix)]
#[test]
fn unnamed_commands_share_one_session_per_terminal() {
    let daemon = daemon();
    let socket = daemon.socket();
    let look = format!(
        "{} computer --socket {socket}",
        env!("CARGO_BIN_EXE_cua-driver")
    );
    in_new_terminal(&format!("{look}; {look} | cat; (sh -c '{look}'; true)"));
    let first = sessions(socket);
    assert_eq!(first.len(), 1, "{first:?}");
    assert!(first[0].starts_with("tty-"), "{first:?}");
    in_new_terminal(&look);
    let both = sessions(socket);
    assert_eq!(both.len(), 2, "{both:?}");
    assert!(both.contains(&first[0]) && both[0] != both[1]);
}
