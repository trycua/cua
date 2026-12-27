// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::os_backend::{Refusal, Terminated};

pub(crate) fn terminate(pid: u32) -> Result<Terminated, Refusal> {
    // SAFETY: thin syscall wrapper.
    if unsafe { libc::kill(pid as i32, libc::SIGKILL) } == 0 {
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
