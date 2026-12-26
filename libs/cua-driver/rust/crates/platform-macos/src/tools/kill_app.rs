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

use cua_driver_core::{desktop_state::check_abort, protocol::ToolResult};

pub(super) async fn kill(pid: u32) -> ToolResult {
    let pid_i = pid as i32;
    if let Err(stopped) = check_abort() {
        return ToolResult::error(format!("kill_app: {stopped}"));
    }
    // libc::kill is fast and synchronous; no need to spawn_blocking.
    // Returns 0 on success, -1 on error (errno).
    // SAFETY: SIGKILL (9) is the standard force-kill signal; libc::kill
    // is a thin syscall wrapper with no thread-safety concerns.
    let rc = unsafe { libc::kill(pid_i, libc::SIGKILL) };
    if rc == 0 {
        ToolResult::text(format!("✅ Sent SIGKILL to pid {pid_i}."))
    } else {
        // Capture errno before any allocation that might overwrite it.
        let err = std::io::Error::last_os_error();
        ToolResult::error(format!(
            "kill_app: kill(pid={pid_i}, SIGKILL) failed: {err}. \
                 The process may not exist, or the daemon lacks permission to signal it \
                 (cross-user or root-owned processes will return EPERM)."
        ))
    }
}
