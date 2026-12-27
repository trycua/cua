// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::proc_fs::{process_exit_observation, read_process_stat};
use cua_driver_core::os_backend::{wait_for_effect, KillFault, SignalToken, Terminated};
use std::os::fd::{AsRawFd, OwnedFd};
use std::time::Duration;

pub(crate) fn terminate(pid: u32) -> Result<Terminated, KillFault> {
    // The instance as it was before the signal tells its exit from a later
    // process that reused the pid.
    let before = read_process_stat(pid)
        .map_err(|error| KillFault::Unverifiable(error.to_string()))?
        .ok_or(KillFault::NotFound)?;
    // An accepted signal is not an exit: a sandbox (gVisor) can accept
    // SIGKILL for a process that keeps running.
    wait_for_effect(
        ExitSignal(crate::tty::pidfd_open(pid)),
        // SAFETY: thin syscall wrapper.
        |_| match unsafe { libc::kill(pid as i32, libc::SIGKILL) } {
            0 => Ok(()),
            _ => Err(KillFault::Rejected(
                std::io::Error::last_os_error().to_string(),
            )),
        },
        |_| process_exit_observation(before, read_process_stat(pid).ok()?),
        CONFIRM,
    )?
    .map(Terminated::Observed)
    .ok_or(KillFault::StillRunning(CONFIRM))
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

impl SignalToken for ExitSignal {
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
        let ended = terminate(child.id());
        assert_eq!(ended, Ok(Terminated::Observed("zombie")));
        child.wait().unwrap();
        assert_eq!(terminate(child.id()), Err(KillFault::NotFound));
    }
}
