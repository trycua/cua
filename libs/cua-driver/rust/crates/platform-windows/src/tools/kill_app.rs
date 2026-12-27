// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::os_backend::{Answer, Refusal};
use serde_json::Value;

// ── kill_app ──────────────────────────────────────────────────────────────────
//
// Force-terminate a process by pid. Background:
//   * Win32 / GDI apps respond cleanly to `WM_CLOSE` (Alt+F4 via PostMessage),
//     so `click` on the X button or a hand-rolled hotkey gesture suffices.
//   * UWP / WinUI3 apps (Calculator, Photos, modern Settings, Win11 Notepad)
//     have backgrounding semantics — they accept `WM_CLOSE` but route it
//     into a "minimize to suspended" path instead of exiting. Cooperative
//     close-button automation produces orphan processes that survive every
//     polite eviction attempt. See CUA-541 for the live repro from
//     WINDOWS_CLAUDE_CODE_TEST_PLAN.md Test G (3 leftover CalculatorApp.exe).
//
// `kill_app` is the force-terminate escalation — `taskkill /F` equivalent —
// keyed on pid. Marked `destructive: true` so MCP clients with permission
// gating prompt before invoking.

pub(super) async fn kill(pid: u32) -> Result<Answer, Refusal> {
    let pid_v = pid;
    // Run the syscalls on a blocking thread — TerminateProcess + the
    // WaitForSingleObject confirmation are both blocking, and we don't
    // want to stall the tokio reactor.
    let outcome = tokio::task::spawn_blocking(move || -> Result<(), String> {
        use windows::Win32::Foundation::{CloseHandle, WAIT_OBJECT_0};
        use windows::Win32::System::Threading::{
            OpenProcess, TerminateProcess, WaitForSingleObject, PROCESS_SYNCHRONIZE,
            PROCESS_TERMINATE,
        };

        // SAFETY: OpenProcess returns a Result<HANDLE> in windows-rs;
        // PROCESS_TERMINATE | PROCESS_SYNCHRONIZE lets us both kill the
        // target AND wait for the OS to fully reap it (so the caller's
        // follow-up list_apps reflects the change immediately).
        let h = unsafe { OpenProcess(PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, false, pid_v) }
            .map_err(|e| {
                format!(
                    "OpenProcess(pid={pid_v}, PROCESS_TERMINATE|PROCESS_SYNCHRONIZE) failed: {e}. \
                     The process may not exist, or the daemon lacks the right to terminate it. \
                     Try listing processes first to confirm the pid is correct."
                )
            })?;

        let term_result = unsafe { TerminateProcess(h, 1) };

        // WaitForSingleObject so the caller can assume the process is
        // really gone on return. 2-second cap — TerminateProcess is
        // synchronous in practice but the OS still needs a moment to
        // reap kernel structures. WAIT_TIMEOUT is treated as a soft
        // success (the kill request landed; the process may take a
        // little longer to disappear from list_apps).
        let wait_status = unsafe { WaitForSingleObject(h, 2000) };
        let _ = unsafe { CloseHandle(h) };

        match (term_result, wait_status) {
            (Ok(()), s) if s == WAIT_OBJECT_0 => Ok(()),
            (Ok(()), _) => Ok(()), // killed, wait timed out — caller can re-check
            (Err(e), _) => Err(format!(
                "TerminateProcess(pid={pid_v}) failed: {e}. The handle was opened \
                     successfully but the kill itself was rejected; this is unusual for \
                     PROCESS_TERMINATE rights and may indicate a protected-process target \
                     (PPL, e.g. csrss / system services)."
            )),
        }
    })
    .await;

    match outcome {
        Ok(Ok(())) => Ok(Answer::new(
            format!("✅ Terminated pid {pid_v}."),
            Value::Null,
        )),
        Ok(Err(e)) => Err(Refusal::failed(format!("kill_app: {e}"))),
        Err(join_err) => Err(Refusal::failed(format!(
            "kill_app: blocking-task join error: {join_err}"
        ))),
    }
}
