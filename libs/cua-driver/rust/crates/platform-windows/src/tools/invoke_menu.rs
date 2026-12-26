// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::protocol::ToolResult;

/// The longest a window that just came forward may take to update its menu.
const ACTIVATION_SETTLE: std::time::Duration = std::time::Duration::from_millis(100);

/// Activate a window for a visible native-menu operation. Windows may reject
/// the first foreground request after the test/user session has been idle even
/// when we attach to the current foreground thread. A reserved no-name key has
/// no application meaning but makes this process the owner of the most recent
/// input, allowing a bounded retry without sending a real shortcut or text to
/// whichever application currently has focus.
fn activate_window_for_menu(hwnd: windows::Win32::Foundation::HWND) -> Result<bool, String> {
    let (activated, assisted) = unsafe { crate::input::force_foreground_assisted(hwnd) };
    if activated {
        Ok(assisted)
    } else {
        Err("invoke_menu: target window could not be activated".to_owned())
    }
}

use cua_driver_core::os_backend::menu_refusal;
pub(super) async fn menu(menu: cua_driver_core::os_backend::Menu) -> ToolResult {
    use cua_driver_core::action_record::{
        ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
        EvidenceKind, RequestedDelivery,
    };
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowThreadProcessId, IsWindow,
    };

    let path = menu.path;
    let hwnd_value = menu.window_id;
    let hwnd = HWND(hwnd_value as usize as *mut _);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return menu_refusal(
            "invoke_menu: window_id is closed, stale, or invalid; call list_windows for a \
             current one"
                .into(),
        );
    }
    let mut owner_pid = 0_u32;
    unsafe { GetWindowThreadProcessId(hwnd, Some(&mut owner_pid)) };
    if owner_pid != menu.pid {
        return menu_refusal(
            "invoke_menu: window_id does not belong to pid; call list_windows for a current pair"
                .into(),
        );
    }

    let outcome = cua_driver_core::desktop_state::spawn_blocking(move || {
        // `HWND` wraps a raw pointer and is intentionally not `Send`.
        // Move the integer handle into the blocking worker and rebuild the
        // process-local wrapper there instead of carrying it across threads.
        let hwnd = HWND(hwnd_value as usize as *mut _);
        let prior = unsafe { GetForegroundWindow() };
        let needs_activation = prior != hwnd;
        let used_activation_retry = if needs_activation {
            activate_window_for_menu(hwnd)?
        } else {
            false
        };
        let mut settled_by = std::time::Instant::now();
        if needs_activation {
            settled_by += ACTIVATION_SETTLE;
            crate::input::settle_activation(hwnd, ACTIVATION_SETTLE);
        }
        let result = crate::uia::invoke_menu_path(hwnd_value, &path, settled_by);
        if needs_activation && !prior.0.is_null() {
            let _ = unsafe { crate::input::force_foreground_attached(prior) };
        }
        result.map(|()| used_activation_retry)
    })
    .await;

    match outcome {
            Ok(Ok(used_activation_retry)) => ToolResult::text(
                "Resolved the live native menu path and dispatched its final accessibility action; verify the command's semantic effect from fresh state.",
            )
            .with_action_record(
                ActionExecutionRecord::builder(
                    ActionEffect::Unverifiable,
                    ActionTransport::WindowsUiaInvoke,
                    RequestedDelivery::Foreground,
                )
                .actual_delivery(ActualDelivery::Foreground)
                .evidence(ActionEvidence {
                    kind: EvidenceKind::NativeApiResult,
                    detail: "Every menu hop resolved uniquely and UI Automation accepted the final action"
                        .into(),
                })
                .detail(if used_activation_retry {
                    "target activation required a bounded reserved-key foreground-lock retry"
                } else {
                    "target was already foreground or activated without a foreground-lock retry"
                })
                .build()
                .expect("invoke_menu record is valid"),
            ),
            Ok(Err(error)) => menu_refusal(error),
            Err(error) => menu_refusal(format!("invoke_menu: blocking task failed: {error}")),
        }
}
