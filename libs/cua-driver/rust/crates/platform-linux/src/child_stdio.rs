// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Children that must not share the driver's standard streams. In
//! private-worker mode stdin and stdout are the JSON-RPC channel to the SDK: an
//! app that writes there corrupts a reply, and one that reads takes a request.

use std::process::{Command, Stdio};

/// `command` cut off from this process's standard streams.
pub(crate) fn silent(command: &mut Command) -> &mut Command {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
}

/// `program`, such as `xdg-open`, opening `target`. It can become the app that
/// handles the target, so it is as cut off as an app started directly.
pub(crate) fn opener(program: &str, target: &str) -> Command {
    let mut command = Command::new(program);
    silent(command.arg(target));
    command
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const TARGET: &str = "CUA_TEST_OPENER_TARGET";

    /// Runs only in the child process of the test below: a private worker that
    /// opens something.
    #[test]
    fn opener_child() {
        if let Some(target) = std::env::var_os(TARGET) {
            let status = opener("/bin/sh", target.to_str().unwrap()).status();
            assert!(status.unwrap().success());
        }
    }

    #[test]
    fn an_opened_app_neither_reads_requests_nor_writes_replies() {
        let dir = tempfile::tempdir().unwrap();
        let app = dir.path().join("app.sh");
        std::fs::write(&app, "echo app-log; echo app-log >&2; cat\n").unwrap();
        let mut worker = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "child_stdio::tests::opener_child", "--nocapture"])
            .env(TARGET, &app)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // The worker may exit without reading it.
        let _ = worker.stdin.take().unwrap().write_all(b"sdk-request\n");
        let output = worker.wait_with_output().unwrap();
        let said = [output.stdout, output.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(output.status.success(), "{said}");
        assert!(said.contains("1 passed"), "{said}");
        assert!(!said.contains("app-log"), "the app wrote a reply: {said}");
        assert!(!said.contains("sdk-request"), "the app read: {said}");
    }
}
