// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua-vnc` sends no input that it has not logged.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::Path;
use std::process::Command;

fn vnc(home: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_cua-vnc"));
    command.env("HOME", home).env("USERPROFILE", home);
    for name in ["SERVER", "USER", "PASSWORD", "LOG"] {
        command.env_remove(format!("CUA_VNC_{name}"));
    }
    command
}

/// Accept one VNC client on a 1x1 screen without authentication, answer one
/// screenshot request, and return everything the client sent after that.
fn vnc_desktop(listener: TcpListener) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let timeout = std::time::Duration::from_secs(20);
        stream.set_read_timeout(Some(timeout)).unwrap();
        stream.write_all(b"RFB 003.008\n").unwrap();
        stream.read_exact(&mut [0; 12]).unwrap();
        stream.write_all(&[1, 1]).unwrap();
        stream.read_exact(&mut [0; 1]).unwrap();
        stream.write_all(&[0; 4]).unwrap();
        stream.read_exact(&mut [0; 1]).unwrap();
        // ServerInit: 1x1, a pixel format and an empty name.
        let mut init = [0; 24];
        (init[1], init[3]) = (1, 1);
        stream.write_all(&init).unwrap();
        // SetPixelFormat and SetEncodings.
        stream.read_exact(&mut [0; 32]).unwrap();
        let mut input = Vec::new();
        let mut kind = [0; 1];
        while stream.read(&mut kind).unwrap() == 1 {
            if kind[0] == 3 {
                stream.read_exact(&mut [0; 9]).unwrap();
                let mut update = [0; 20];
                (update[3], update[9], update[11]) = (1, 1, 1);
                stream.write_all(&update).unwrap();
            } else {
                input.push(kind[0]);
                stream.read_to_end(&mut input).unwrap();
            }
        }
        input
    })
}

#[cfg(unix)]
fn assert_private(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "{}", path.display());
}

#[cfg(not(unix))]
fn assert_private(_: &Path) {}

#[test]
fn saves_a_private_screenshot_and_logs_each_input() {
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let server = listener.local_addr().unwrap().to_string();
        let desktop = vnc_desktop(listener);
        let output = vnc(home.path())
            .args(args)
            .env("CUA_VNC_SERVER", &server)
            .env("VM_PASSWORD", "hq")
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {stderr}");
        let stdout = String::from_utf8(output.stdout).unwrap();
        (server, stdout, desktop.join().unwrap())
    };

    // An existing file is made private too.
    let shot = home.path().join("shot.png");
    std::fs::write(&shot, b"old").unwrap();
    let (_, _, input) = run(&["shot", shot.to_str().unwrap()]);
    assert!(input.is_empty(), "{input:?}");
    assert!(std::fs::read(&shot).unwrap().starts_with(b"\x89PNG"));
    assert_private(&shot);

    let (clicked, _, input) = run(&["click", "0", "0", "--label", "CuaDriver: Accessibility"]);
    assert_eq!(
        input,
        [5, 0, 0, 0, 0, 0, 5, 1, 0, 0, 0, 0, 5, 0, 0, 0, 0, 0]
    );
    let (typed, stdout, input) = run(&["type-env", "VM_PASSWORD"]);
    assert_eq!(input.len(), 6 * 8, "h, q and Return, each down and up");
    assert!(!stdout.contains("hq"), "{stdout}");

    let log = home.path().join(".cache/cua-driver/vnc-approvals.log");
    let lines = std::fs::read_to_string(&log).unwrap();
    let entries: Vec<_> = lines
        .lines()
        .map(|line| line.split_once(' ').unwrap())
        .inspect(|(time, _)| assert!(time.ends_with('Z') && time.len() == 20, "{time}"))
        .map(|(_, entry)| entry.to_owned())
        .collect();
    assert_eq!(
        entries,
        [
            format!("{clicked} click 0,0 CuaDriver: Accessibility"),
            format!("{typed} type $VM_PASSWORD (value not logged)"),
        ]
    );
    assert_private(&log);
}

#[test]
fn logs_input_that_did_not_go_through() {
    let home = tempfile::tempdir().unwrap();
    let log = home.path().join("approvals.log");
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let server = listener.local_addr().unwrap().to_string();
    let desktop = vnc_desktop(listener);
    let output = vnc(home.path())
        .args([
            "click",
            "5",
            "5",
            "--label",
            "CuaDriver",
            "--server",
            &server,
        ])
        .env("CUA_VNC_LOG", &log)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(desktop.join().unwrap().is_empty());
    let lines = std::fs::read_to_string(&log).unwrap();
    let mut lines = lines.lines();
    assert!(lines.next().unwrap().ends_with("click 5,5 CuaDriver"));
    let failure = lines.next().unwrap();
    assert!(
        failure.contains("failed: ") && failure.contains("outside the 1x1 screen"),
        "{failure}"
    );
}

#[test]
fn refuses_before_connecting() {
    let home = tempfile::tempdir().unwrap();
    let blocker = home.path().join("file");
    std::fs::write(&blocker, b"").unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let server = listener.local_addr().unwrap().to_string();
    let cases: [(&[&str], &str, &str); 3] = [
        (
            &["click", "0", "0", "--label", "x"],
            &server,
            "cannot open the approval log",
        ),
        (
            &["type-env", "CUA_TEST_UNSET"],
            &server,
            "environment variable CUA_TEST_UNSET is not set",
        ),
        (&["shot", "s.png"], " ", "set CUA_VNC_SERVER"),
    ];
    for (args, server, message) in cases {
        let output = vnc(home.path())
            .args(args)
            .env("CUA_VNC_SERVER", server)
            .env("CUA_VNC_LOG", blocker.join("approvals.log"))
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {stderr}");
        assert!(stderr.contains(message), "{args:?}: {stderr}");
    }
    let error = listener.accept().map(|_| ()).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::WouldBlock);
}
