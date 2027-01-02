// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    host_process::signal_pid,
    os::{Refusal, Terminated},
};

pub(crate) fn terminate(pid: u32) -> Result<Terminated, Refusal> {
    let process = signal_pid(pid)?;
    // SAFETY: a positive pid, so the signal goes to this one process.
    if unsafe { libc::kill(process, libc::SIGKILL) } == 0 {
        return Ok(Terminated::Requested);
    }
    let error = std::io::Error::last_os_error();
    let gone = error.raw_os_error() == Some(libc::ESRCH);
    Err(
        Refusal::failed(format!("SIGKILL to pid {pid} failed: {error}"))
            .reason(if gone {
                "process_not_found"
            } else {
                "signal_failed"
            })
            .target(pid, None),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::os::RefusalCode;

    /// Signal 0 would be harmless, SIGKILL to -1 is not: these must stop
    /// before the system call.
    #[test]
    fn a_pid_that_kill_reads_as_a_group_never_reaches_it() {
        for pid in [0, 1, u32::MAX, i32::MAX as u32 + 1] {
            let refused = signal_pid(pid).unwrap_err();
            assert!(refused.is(RefusalCode::InvalidArguments), "{pid}");
        }
    }

    #[test]
    fn one_process_ends() {
        let mut child = std::process::Command::new("sleep")
            .arg("600")
            .spawn()
            .unwrap();
        assert_eq!(terminate(child.id()).unwrap(), Terminated::Requested);
        child.wait().unwrap();
    }
}
