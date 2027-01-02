// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::proc_fs::{process_exit_observation, read_process_stat};
use cua_driver_core::{
    host_process::signal_pid,
    os::{wait_for_effect, Refusal, Terminated},
};
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Duration;

pub(crate) fn terminate(pid: u32) -> Result<Terminated, Refusal> {
    let process = signal_pid(pid)?;
    // The instance as it was before the signal tells its exit from a later
    // process that reused the pid.
    let before = read_process_stat(pid)
        .map_err(|error| Refusal::failed(error.to_string()).reason("process_identity_unavailable"))?
        .ok_or_else(|| Refusal::failed("no such process").reason("process_not_found"))?;
    // An accepted signal is not an exit: a sandbox (gVisor) can accept
    // SIGKILL for a process that keeps running.
    let mut exit = ExitSignal(crate::tty::pidfd_open(pid));
    wait_for_effect(
        |limit| exit.wait(limit),
        // SAFETY: a positive pid, so the signal goes to this one process.
        |_| match unsafe { libc::kill(process, libc::SIGKILL) } {
            0 => Ok(()),
            _ => {
                let error = std::io::Error::last_os_error();
                Err(Refusal::failed(format!("SIGKILL: {error}")).reason("signal_failed"))
            }
        },
        |_| process_exit_observation(before, read_process_stat(pid).ok()?),
        CONFIRM,
    )?
    .map(Terminated::Observed)
    .ok_or_else(|| {
        let detail = format!("the process still ran {CONFIRM:?} after SIGKILL");
        Refusal::uncertain(detail).reason("termination_unconfirmed")
    })
}

const CONFIRM: Duration = Duration::from_secs(2);

/// The kernel's notice that a process exited, until it is told.
struct ExitSignal(Option<OwnedFd>);

impl ExitSignal {
    /// Longest trust in the notice. A sandbox may not send it.
    const MISSED: Duration = Duration::from_millis(100);
    /// Pause between looks at a process whose exit is not announced (any more).
    const UNTOLD: Duration = Duration::from_millis(10);
}

impl ExitSignal {
    fn wait(&mut self, limit: Duration) {
        let Some(process) = &self.0 else {
            return std::thread::sleep(limit.min(Self::UNTOLD));
        };
        let mut exit = libc::pollfd {
            fd: process.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let limit = limit.min(Self::MISSED).as_millis() as i32;
        // SAFETY: one valid pollfd that outlives the call.
        if unsafe { libc::poll(&mut exit, 1, limit) } != 0 {
            self.0 = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn an_exit_ends_the_wait_and_is_told_once() {
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let mut exit = ExitSignal(crate::tty::pidfd_open(child.id()));
        assert!(exit.0.is_some(), "this kernel has pidfds");
        // A live process: the wait is bounded and keeps watching.
        let started = Instant::now();
        exit.wait(CONFIRM);
        assert!(started.elapsed() >= ExitSignal::MISSED);
        assert!(exit.0.is_some());

        child.kill().unwrap();
        while exit.0.is_some() {
            exit.wait(CONFIRM);
        }
        // Not reaped yet, so the notice came from the exit itself.
        assert!(child.try_wait().unwrap().is_some());
        // A told exit must not make a caller spin.
        let started = Instant::now();
        exit.wait(CONFIRM);
        assert!(started.elapsed() >= ExitSignal::UNTOLD);
    }

    #[test]
    fn a_killed_process_is_seen_to_end() {
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let ended = terminate(child.id()).unwrap();
        assert_eq!(ended, Terminated::Observed("zombie"));
        child.wait().unwrap();
        let gone = terminate(child.id()).unwrap_err();
        assert_eq!(gone.fault().unwrap().reason, Some("process_not_found"));
    }
}
