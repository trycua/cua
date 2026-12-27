// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::protocol::ToolResult;
use serde_json::json;
use std::os::fd::OwnedFd;
use std::time::Duration;
use tokio::io::{unix::AsyncFd, Interest};

pub(super) async fn kill(pid: u32) -> ToolResult {
    let pid_i = pid as i32;
    // Read the instance before signaling so the confirmation below can
    // tell its exit from a later process that reused the pid.
    let before = match crate::proc_fs::read_process_stat(pid_i as u32) {
        Ok(Some(before)) => before,
        Ok(None) => {
            return kill_app_failure(
                pid_i,
                "process_not_found",
                format!("kill_app: pid {pid_i} does not exist; no signal was sent."),
            )
        }
        Err(error) => {
            return kill_app_failure(
                pid_i,
                "process_identity_unavailable",
                format!(
                    "kill_app: cannot read /proc/{pid_i}/stat to verify termination: \
                         {error}; no signal was sent."
                ),
            )
        }
    };
    let mut exit = ExitWatch::new(pid_i as u32);
    // SAFETY: libc::kill is a thin syscall wrapper, no thread-safety concerns.
    let rc = unsafe { libc::kill(pid_i, libc::SIGKILL) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        return kill_app_failure(
            pid_i,
            "signal_failed",
            format!(
                "kill_app: kill(pid={pid_i}, SIGKILL) failed: {err}. \
                     The process may not exist, or the daemon lacks permission to signal it."
            ),
        );
    }
    // An accepted signal is not an exit: a sandbox (gVisor) can accept
    // SIGKILL for a process that keeps running. Report success only once
    // the same instance is gone.
    let deadline = tokio::time::Instant::now() + KILL_CONFIRM_TIMEOUT;
    loop {
        let now = crate::proc_fs::read_process_stat(pid_i as u32);
        if let Some(observation) = now
            .as_ref()
            .ok()
            .and_then(|now| crate::proc_fs::process_exit_observation(before, *now))
        {
            return ToolResult::text(format!(
                "✅ Terminated pid {pid_i} with SIGKILL (confirmed: {observation})."
            ))
            .with_structured(json!({
                "status": "terminated",
                "effect": "confirmed",
                "pid": pid_i,
                "terminated": true,
                "observation": observation,
            }));
        }
        if tokio::time::Instant::now() >= deadline {
            let detail = match now {
                Err(error) => format!("/proc/{pid_i}/stat became unreadable: {error}"),
                Ok(_) => format!(
                    "the same process was still alive {} ms later",
                    KILL_CONFIRM_TIMEOUT.as_millis()
                ),
            };
            let mut result = kill_app_failure(
                pid_i,
                "termination_unconfirmed",
                format!("kill_app: SIGKILL was accepted for pid {pid_i}, but {detail}."),
            );
            if let Some(structured) = result.structured_content.as_mut() {
                structured["effect"] = json!("suspected_noop");
            }
            return result;
        }
        exit.pause().await;
    }
}

/// The kernel's notice that a process exited.
struct ExitWatch(Option<AsyncFd<OwnedFd>>);

impl ExitWatch {
    /// Longest trust in the notice. A sandbox may not send it.
    const MISSED: Duration = Duration::from_millis(100);

    fn new(pid: u32) -> Self {
        let process = crate::tty::pidfd_open(pid);
        Self(process.and_then(|fd| AsyncFd::with_interest(fd, Interest::READABLE).ok()))
    }

    /// Pause between two looks at the process, until it exits. Its exit is
    /// told once. After that, or when it cannot be watched, the pause is
    /// [`KILL_CONFIRM_INTERVAL`].
    async fn pause(&mut self) {
        let Some(process) = &self.0 else {
            return tokio::time::sleep(KILL_CONFIRM_INTERVAL).await;
        };
        let exited = tokio::time::timeout(Self::MISSED, process.readable()).await;
        if exited.is_ok() {
            self.0 = None;
        }
    }
}

/// How long `kill_app` waits for the signaled process to exit, and how often
/// it re-reads `/proc/<pid>/stat` when the exit cannot be watched.
const KILL_CONFIRM_TIMEOUT: Duration = Duration::from_secs(2);
const KILL_CONFIRM_INTERVAL: Duration = Duration::from_millis(10);

fn kill_app_failure(pid: i32, code: &str, message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(json!({
        "status": "failed",
        "pid": pid,
        "terminated": false,
        "code": code,
        "message": message,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn an_exit_ends_the_pause_and_is_told_once() {
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let mut exit = ExitWatch::new(child.id());
        assert!(exit.0.is_some(), "this kernel has pidfds");
        // A live process: the pause is bounded and keeps watching.
        let started = std::time::Instant::now();
        exit.pause().await;
        assert!(started.elapsed() >= ExitWatch::MISSED);
        assert!(exit.0.is_some());

        child.kill().unwrap();
        while exit.0.is_some() {
            exit.pause().await;
        }
        // Not reaped yet, so the notice came from the exit itself.
        assert!(child.try_wait().unwrap().is_some());
        // A told exit must not make a caller spin.
        let started = std::time::Instant::now();
        exit.pause().await;
        assert!(started.elapsed() >= KILL_CONFIRM_INTERVAL);
    }
}
