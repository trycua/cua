// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{os_backend::ActivateWindow, protocol::ToolResult};

use super::seat_input;
use crate::wayland::agent_seat::{self, Action, DeliveryRoute::Foreground};

impl super::backend::Native {
    pub(super) async fn bring_to_front(&self, target: ActivateWindow) -> ToolResult {
        let ActivateWindow {
            pid,
            window_id,
            call,
        } = target;
        if crate::wayland::is_wayland() {
            if agent_seat::serves_session() {
                let Some(window_id) = window_id else {
                    return seat_input::refusal(Foreground, "an exact window_id is required");
                };
                return seat_input::send_action(
                    &call,
                    pid,
                    window_id,
                    Foreground,
                    Action::Activate,
                )
                .await;
            }
            let window_id = match window_id {
                Some(window_id) => window_id,
                None => match crate::wayland::list_windows_dispatch(Some(pid)).first() {
                    Some(window) => window.xid,
                    None => {
                        return ToolResult::error(format!(
                            "bring_to_front: no window_id given and no Wayland windows found for pid {pid}."
                        ))
                    }
                },
            };
            let result = cua_driver_core::desktop_state::spawn_blocking(move || {
                crate::wayland::activate_window(window_id, Some(pid))
            })
            .await;
            return match result {
                Ok(Ok(())) => {
                    ToolResult::text(format!("Brought Wayland window {window_id} to front."))
                        .with_structured(serde_json::json!({
                            "window_id": window_id,
                            "platform": "linux",
                            "session": "wayland",
                        }))
                }
                Ok(Err(error)) => ToolResult::error(error.to_string()),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }

        // X11: resolve the target xid (window_id, else first window for pid).
        let xid = match window_id {
            Some(x) => x,
            None => {
                let windows = cua_driver_core::desktop_state::spawn_blocking(move || {
                    crate::x11::list_windows(Some(pid))
                })
                .await
                .unwrap_or_default();
                match windows.first() {
                    Some(w) => w.xid,
                    None => {
                        return ToolResult::error(format!(
                        "bring_to_front: no window_id given and no windows found for pid {pid}."
                    ))
                    }
                }
            }
        };
        let r = cua_driver_core::desktop_state::spawn_blocking(
            move || -> anyhow::Result<Option<u64>> {
                let was_focused = crate::input::foreground::is_active_and_focused(xid);
                let prior = crate::input::x11_activate_window_persistent(xid)?;
                crate::input::foreground::confirm_persistent_activation(xid, prior, was_focused)?;
                Ok(prior)
            },
        )
        .await;
        match r {
            Ok(Ok(prior)) => ToolResult::text(format!(
                "✅ Brought window {xid} to front (X11 _NET_ACTIVE_WINDOW)."
            ))
            .with_structured(serde_json::json!({
                "window_id": xid,
                "prior_active": prior,
                "platform": "linux",
            })),
            Ok(Err(e)) => ToolResult::error(format!("bring_to_front failed: {e}")),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}
