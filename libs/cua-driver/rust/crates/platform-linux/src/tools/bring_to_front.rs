// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    desktop_state::spawn_blocking,
    os_backend::{ActivateWindow, Answer, Refusal},
};
use serde_json::{json, Value};

use super::seat_input;
use crate::wayland::agent_seat::{self, Action, DeliveryRoute::Foreground};

impl super::backend::Native {
    pub(super) async fn bring_to_front(&self, target: ActivateWindow) -> Result<Answer, Refusal> {
        let ActivateWindow {
            pid,
            window_id,
            call,
        } = target;
        if crate::wayland::is_wayland() {
            if agent_seat::serves_session() {
                let window_id = window_id.ok_or_else(|| {
                    seat_input::refusal(Foreground, "an exact window_id is required")
                })?;
                let raised =
                    seat_input::send_action(&call, pid, window_id, Foreground, Action::Activate)
                        .await?;
                // Only an app the user admitted has more to say.
                let admitted = raised.record.detail.is_some();
                let facts = admitted.then(|| json!({"ok": true, "admission": "user"}));
                return Ok(Answer::new(raised.summary, facts.unwrap_or(Value::Null)));
            }
            let window_id = match window_id {
                Some(window_id) => window_id,
                None => {
                    let windows = crate::wayland::list_windows_dispatch(Some(pid));
                    let window = windows.first().ok_or_else(|| {
                        Refusal::failed(format!(
                            "bring_to_front: no window_id given and no Wayland windows found for pid {pid}."
                        ))
                    })?;
                    window.xid
                }
            };
            spawn_blocking(move || crate::wayland::activate_window(window_id, Some(pid)))
                .await
                .map_err(Refusal::task)??;
            return Ok(Answer::new(
                format!("Brought Wayland window {window_id} to front."),
                json!({
                    "window_id": window_id,
                    "platform": "linux",
                    "session": "wayland",
                }),
            ));
        }

        // X11: resolve the target xid (window_id, else first window for pid).
        let xid = match window_id {
            Some(x) => x,
            None => {
                let windows = spawn_blocking(move || crate::x11::list_windows(Some(pid)))
                    .await
                    .unwrap_or_default();
                let window = windows.first().ok_or_else(|| {
                    Refusal::failed(format!(
                        "bring_to_front: no window_id given and no windows found for pid {pid}."
                    ))
                })?;
                window.xid
            }
        };
        let prior = spawn_blocking(move || -> anyhow::Result<Option<u64>> {
            let was_focused = crate::input::foreground::is_active_and_focused(xid);
            let prior = crate::input::x11_activate_window_persistent(xid)?;
            crate::input::foreground::confirm_persistent_activation(xid, prior, was_focused)?;
            Ok(prior)
        })
        .await
        .map_err(Refusal::task)?
        .map_err(|e| Refusal::failed(format!("bring_to_front failed: {e}")))?;
        Ok(Answer::new(
            format!("✅ Brought window {xid} to front (X11 _NET_ACTIVE_WINDOW)."),
            json!({
                "window_id": xid,
                "prior_active": prior,
                "platform": "linux",
            }),
        ))
    }
}
