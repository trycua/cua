// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop command-line helpers (`hyprctl`, `grim`, `wl-paste`, `plutil`, …)
//! run with a deadline and a cap on their output. A compositor that stopped
//! answering must fail the call, not hold its thread and leave the helper
//! running.

use std::io::{Error, ErrorKind, Read, Result, Write};
use std::process::{Child, Command, ExitStatus, Output, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

/// Runs `command` without input and collects at most `max_output` bytes of
/// each output stream.
pub(crate) fn output(
    command: &mut Command,
    timeout: Duration,
    max_output: usize,
) -> Result<Output> {
    let deadline = Instant::now() + timeout;
    let child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut child = Reaped(child);
    let stdout = collect(child.0.stdout.take(), max_output);
    let stderr = collect(child.0.stderr.take(), max_output);
    let stdout = receive(&stdout, deadline)?;
    let stderr = receive(&stderr, deadline)?;
    Ok(Output {
        status: child.wait_until(deadline)?,
        stdout,
        stderr,
    })
}

/// Runs `command` with `input` on its standard input and no output. The
/// command may leave a process behind (`wl-copy` does): only the command
/// itself is waited for.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn feed(command: &mut Command, input: &str, timeout: Duration) -> Result<ExitStatus> {
    let deadline = Instant::now() + timeout;
    let child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut child = Reaped(child);
    let (sender, written) = mpsc::channel();
    if let Some(mut stdin) = child.0.stdin.take() {
        let input = input.to_owned();
        std::thread::spawn(move || {
            let _ = sender.send(stdin.write_all(input.as_bytes()));
        });
    }
    receive(&written, deadline)?;
    child.wait_until(deadline)
}

/// A child that is stopped and reaped however its call ends.
struct Reaped(Child);

impl Reaped {
    fn wait_until(&mut self, deadline: Instant) -> Result<ExitStatus> {
        let mut pause = Duration::from_millis(1);
        loop {
            if let Some(status) = self.0.try_wait()? {
                return Ok(status);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(timed_out());
            }
            std::thread::sleep(pause.min(left));
            pause = (pause * 2).min(Duration::from_millis(20));
        }
    }
}

impl Drop for Reaped {
    fn drop(&mut self) {
        // Both do nothing for a child that has been waited for.
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn collect(
    stream: Option<impl Read + Send + 'static>,
    max_output: usize,
) -> mpsc::Receiver<Result<Vec<u8>>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let read = stream.map_or(Ok(0), |stream| {
            stream.take(max_output as u64 + 1).read_to_end(&mut bytes)
        });
        let _ = sender.send(match read {
            Ok(_) if bytes.len() > max_output => Err(Error::new(
                ErrorKind::InvalidData,
                "the command produced too much output",
            )),
            Ok(_) => Ok(bytes),
            Err(error) => Err(error),
        });
    });
    receiver
}

fn receive<T>(from: &mpsc::Receiver<Result<T>>, deadline: Instant) -> Result<T> {
    from.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .map_err(|_| timed_out())?
}

fn timed_out() -> Error {
    Error::new(ErrorKind::TimedOut, "the command did not finish in time")
}

#[cfg(test)]
mod tests {
    use super::*;

    const SOON: Duration = Duration::from_millis(300);
    const LATER: Duration = Duration::from_secs(20);

    fn sh(script: &str) -> Command {
        let mut command = Command::new("/bin/sh");
        command.args(["-c", script]);
        command
    }

    #[test]
    fn output_and_status_are_returned() {
        let output = output(&mut sh("echo out; echo err >&2; exit 3"), LATER, 1024).unwrap();
        assert_eq!(output.stdout, b"out\n");
        assert_eq!(output.stderr, b"err\n");
        assert_eq!(output.status.code(), Some(3));
    }

    /// The hung helper is gone when the call returns, not left behind.
    #[test]
    fn a_hung_command_is_stopped_and_reaped() {
        let pid_file = std::env::temp_dir().join(crate::grpc::random_id("helper"));
        let script = format!("echo $$ > {}; exec sleep 30", pid_file.display());
        let started = Instant::now();
        let error = output(&mut sh(&script), Duration::from_secs(2), 1024).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        std::fs::remove_file(&pid_file).unwrap();
        // Signal 0 only asks whether the process exists.
        let exists = format!("kill -0 {} 2>/dev/null", pid.trim());
        let exists = sh(&exists).status().unwrap().success();
        assert!(!exists, "the command is still there");
    }

    #[test]
    fn endless_output_is_cut_off() {
        let started = Instant::now();
        let error = output(&mut sh("exec cat /dev/zero"), LATER, 64 * 1024).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::InvalidData);
        assert!(started.elapsed() < LATER);
    }

    #[test]
    fn input_is_delivered_and_a_command_that_ignores_it_ends_the_call() {
        let text = "x".repeat(1024 * 1024);
        let count = format!("test $(wc -c) -eq {}", text.len());
        assert!(feed(&mut sh(&count), &text, LATER).unwrap().success());
        assert!(feed(&mut sh("exec sleep 30"), &text, SOON).is_err());
        assert!(feed(&mut sh("exit 0"), &text, LATER).is_err());
    }
}
