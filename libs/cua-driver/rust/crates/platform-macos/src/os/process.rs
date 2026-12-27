// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::os_backend::{KillFault, Terminated};

pub(crate) fn terminate(pid: u32) -> Result<Terminated, KillFault> {
    // SAFETY: thin syscall wrapper.
    match unsafe { libc::kill(pid as i32, libc::SIGKILL) } {
        0 => Ok(Terminated::Requested),
        _ => Err(KillFault::Rejected(
            std::io::Error::last_os_error().to_string(),
        )),
    }
}
