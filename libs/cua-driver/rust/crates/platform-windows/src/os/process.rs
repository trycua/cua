// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::os_backend::{Refusal, Terminated};
use windows::core::Owned;
use windows::Win32::System::Threading::{
    OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE,
};

/// End a process as `taskkill /F` does. A packaged app answers a closed window
/// by suspending itself, so asking politely leaves it running (CUA-541).
pub(crate) fn terminate(pid: u32) -> Result<Terminated, Refusal> {
    let rejected = |call: &'static str| {
        move |error| Refusal::failed(format!("{call}: {error}")).reason("signal_failed")
    };
    // SAFETY: the handle is closed when it is dropped, after its last use.
    unsafe {
        let process = Owned::new(
            OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid)
                .map_err(rejected("OpenProcess"))?,
        );
        TerminateProcess(*process, 1).map_err(rejected("TerminateProcess"))?;
        // An accepted request always ends the process. The wait lets the next
        // `list_apps` see it gone.
        WaitForSingleObject(*process, 2000);
    }
    Ok(Terminated::Ended)
}
