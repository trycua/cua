// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Running the macOS tools the probes ask, with a time limit.

use std::io::Read;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Run `program args…`: its stdout when it exits 0 within the limit, else why
/// not. Probes take one as an argument, so tests never ask the real system.
pub type Run<'a> = &'a dyn Fn(&str, &[&str], Duration) -> Result<String, String>;

/// The [`Run`] that starts the program. The reason for a failure is its
/// stderr, when it printed any.
pub fn run_program(program: &str, args: &[&str], timeout: Duration) -> Result<String, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| format!("failed to start {program}: {error}"))?;
    let stdout = read_all(child.stdout.take());
    let stderr = read_all(child.stderr.take());
    let status = cua_driver_core::process::wait_or_kill(
        &mut child,
        Instant::now() + timeout,
        Duration::from_millis(50),
    )
    .map_err(|error| format!("failed waiting for {program}: {error}"))?
    .ok_or_else(|| format!("{program} timed out after {}s", timeout.as_secs()))?;
    if status.success() {
        return Ok(stdout.join().unwrap_or_default());
    }
    let stderr = stderr.join().unwrap_or_default();
    Err(match (stderr.trim(), status.code()) {
        ("", Some(code)) => format!("{program} exited with status {code}"),
        ("", None) => format!("{program} terminated by signal"),
        (reason, _) => reason.to_owned(),
    })
}

/// Drain a pipe on its own thread, so a full one never blocks the child.
fn read_all(pipe: Option<impl Read + Send + 'static>) -> std::thread::JoinHandle<String> {
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut bytes);
        }
        String::from_utf8_lossy(&bytes).into_owned()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_program_returns_stdout_only_for_a_zero_exit_within_the_timeout() {
        // `/bin/sh` is the only absolute path every host has, including the
        // Nix build sandbox. Only shell builtins run here, so a missing tool
        // cannot fake a failure.
        let sh = |script, timeout| run_program("/bin/sh", &["-c", script], timeout);
        let soon = Duration::from_secs(5);
        assert_eq!(sh("echo hi", soon).as_deref(), Ok("hi\n"));
        assert_eq!(
            sh("echo denied >&2; exit 2", soon),
            Err("denied".to_owned())
        );
        assert_eq!(
            sh("echo hi; exit 3", soon),
            Err("/bin/sh exited with status 3".to_owned())
        );
        assert!(sh("while :; do :; done", Duration::from_millis(100))
            .unwrap_err()
            .contains("timed out"));
        assert!(run_program("/missing/program", &[], soon)
            .unwrap_err()
            .starts_with("failed to start /missing/program"));
    }
}
