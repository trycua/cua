// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS `kill_app` tool — force-terminate a process by pid via SIGKILL.
//!
//! Cross-platform mirror of the Windows `kill_app` tool (which calls
//! `TerminateProcess`). On macOS the canonical force-terminate is
//! `kill(pid, SIGKILL)` — same semantics as `kill -9 <pid>`.
//!
//! Used as the escalation path when the cooperative quit-app flow
//! (`press_key cmd+q` / sending an `NSWorkspaceTerminate` Apple Event)
//! doesn't actually exit the target — e.g. an app that has caught the
//! quit handler and is showing a "save before quitting?" dialog the
//! agent can't interact with.

use cua_driver_core::os_backend::{Answer, Refusal};
use serde_json::Value;

pub(super) async fn kill(pid: u32) -> Result<Answer, Refusal> {
    let pid_i = pid as i32;
    // libc::kill is fast and synchronous; no need to spawn_blocking.
    // Returns 0 on success, -1 on error (errno).
    // SAFETY: SIGKILL (9) is the standard force-kill signal; libc::kill
    // is a thin syscall wrapper with no thread-safety concerns.
    let rc = unsafe { libc::kill(pid_i, libc::SIGKILL) };
    if rc == 0 {
        let summary = format!("✅ Sent SIGKILL to pid {pid_i}.");
        Ok(Answer::new(summary, Value::Null))
    } else {
        // Capture errno before any allocation that might overwrite it.
        let err = std::io::Error::last_os_error();
        Err(Refusal::failed(format!(
            "kill_app: kill(pid={pid_i}, SIGKILL) failed: {err}. \
                 The process may not exist, or the daemon lacks permission to signal it \
                 (cross-user or root-owned processes will return EPERM)."
        )))
    }
}
