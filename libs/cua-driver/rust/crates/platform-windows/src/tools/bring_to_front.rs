// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{os_backend::ActivateWindow, protocol::ToolResult};
use serde_json::json;

impl super::backend::Native {
    pub(super) async fn bring_to_front(&self, target: ActivateWindow) -> ToolResult {
        let pid = target.pid;
        let hwnd = match super::impl_::input_window(pid, target.window_id).await {
            Ok(hwnd) => hwnd,
            Err(error) => return error,
        };
        let outcome = cua_driver_core::desktop_state::spawn_blocking(
            move || -> Result<(u64, u64, bool, bool), String> {
                use windows::Win32::Foundation::HWND;
                use windows::Win32::Graphics::Dwm::DwmFlush;
                use windows::Win32::UI::WindowsAndMessaging::{
                    GetForegroundWindow, IsIconic, IsWindow, SetWindowPos, ShowWindowAsync,
                    HWND_NOTOPMOST, HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE,
                    SW_RESTORE,
                };

                let target = HWND(hwnd as *mut _);
                if !unsafe { IsWindow(Some(target)) }.as_bool() {
                    return Err(format!("hwnd 0x{hwnd:x} is not a valid window"));
                }

                let prev_fg = unsafe { GetForegroundWindow() };
                let prev_fg_addr = prev_fg.0 as u64;

                // Iconic windows have no rendered pixels and live at the sentinel
                // (-32000, -32000) position. Restore before changing z-order so
                // bring_to_front is also the advertised recovery path for capture.
                let was_minimized = unsafe { IsIconic(target) }.as_bool();
                if was_minimized {
                    let _ = unsafe { ShowWindowAsync(target, SW_RESTORE) };
                    let ms = std::time::Duration::from_millis;
                    let deadline = std::time::Instant::now() + ms(500);
                    // The restore moves the window back from its iconic
                    // position, which the feed reports.
                    let restored = cua_driver_core::desktop_state::desktop().await_fact(
                        deadline,
                        ms(25),
                        ms(50),
                        || (!unsafe { IsIconic(target) }.as_bool()).then_some(()),
                    );
                    if restored.is_none() {
                        return Err(format!(
                            "restore request did not complete for minimized hwnd 0x{hwnd:x}"
                        ));
                    }
                }

                // Lock-free z-order raise FIRST: bring the window to the top of the
                // normal band (the HWND_TOPMOST→HWND_NOTOPMOST force-to-front trick)
                // so it's brought to the VISIBLE front even when the foreground-lock
                // denies focus. SWP_NOACTIVATE → no focus steal; SetWindowPos z-order
                // is not gated by the foreground-lock / UIAccess. This is the same
                // technique the delivery_mode:"foreground" pointer path uses.
                let raised = unsafe {
                    let a = SetWindowPos(
                        target,
                        Some(HWND_TOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    )
                    .is_ok();
                    let b = SetWindowPos(
                        target,
                        Some(HWND_NOTOPMOST),
                        0,
                        0,
                        0,
                        0,
                        SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE,
                    )
                    .is_ok();
                    a && b
                };

                // The caller explicitly requested a visible transition, so the
                // shared foreground helper may claim the most-recent-input token.
                let _ = unsafe { crate::input::force_foreground_assisted(target) };
                let now_fg = unsafe { GetForegroundWindow() };

                // A restored HWND can stop reporting iconic before its compositor
                // surface is painted. Flush DWM before returning, but do not make
                // the restore operation depend on any particular capture backend.
                // Capture has its own WGC fallback for freshly restored surfaces.
                if was_minimized {
                    let _ = unsafe { DwmFlush() };
                }
                Ok((prev_fg_addr, now_fg.0 as u64, raised, was_minimized))
            },
        )
        .await;

        match outcome {
            Ok(Ok((prev, now, raised, restored))) => {
                let focused = now == hwnd;
                let msg = if focused {
                    format!("✅ bring_to_front: pid {pid} hwnd 0x{hwnd:x} is now foreground (was 0x{prev:x}).")
                } else if raised {
                    format!(
                        "bring_to_front: exact target hwnd 0x{hwnd:x} was raised in z-order, but \
                         Windows kept foreground on hwnd 0x{now:x}; foreground activation failed. \
                         Act by element_token in the background, or ask the user to bring it to \
                         the front."
                    )
                } else {
                    format!(
                        "bring_to_front could neither focus nor raise target 0x{hwnd:x} (current \
                         foreground 0x{now:x}). Act by element_token in the background, or ask \
                         the user to bring it to the front."
                    )
                };
                let structured = if focused {
                    json!({
                        "previous_fg_hwnd": format!("0x{prev:x}"),
                        "now_fg_hwnd": format!("0x{now:x}"),
                        "target_hwnd": format!("0x{hwnd:x}"),
                        "landed_on_target": true,
                        "raised": raised,
                        "restored": restored,
                    })
                } else {
                    json!({
                        "code": "foreground_unavailable",
                        "effect": "refused",
                        "pid": pid,
                        "window_id": hwnd,
                        "actual_foreground_window_id": now,
                        "previous_fg_hwnd": format!("0x{prev:x}"),
                        "now_fg_hwnd": format!("0x{now:x}"),
                        "target_hwnd": format!("0x{hwnd:x}"),
                        "landed_on_target": false,
                        "raised": raised,
                        "restored": restored,
                    })
                };
                if focused {
                    ToolResult::text(msg).with_structured(structured)
                } else {
                    ToolResult::error(msg).with_structured(structured)
                }
            }
            Ok(Err(e)) => ToolResult::error(format!("bring_to_front: {e}")),
            Err(join) => {
                ToolResult::error(format!("bring_to_front: blocking-task join error: {join}"))
            }
        }
    }
}
