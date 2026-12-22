// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;

use super::impl_::{foreground_hyprland_refusal, plugin_action};

// ── bring_to_front (Linux) ───────────────────────────────────────────────────

pub struct BringToFrontTool;

static BTF_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for BringToFrontTool {
    fn def(&self) -> &ToolDef {
        BTF_DEF.get_or_init(|| ToolDef {
            name: "bring_to_front".into(),
            description:
                "Persistently activate a window so subsequent input lands on it. \
                 This deliberately breaks the no-foreground contract and is not part \
                 of the normal input ladder. For an ordinary `background_unavailable` \
                 response, retry only the refused action with \
                 `delivery_mode:\"foreground\"`; the input tool performs its own \
                 activate, act, and restore sequence. Use `bring_to_front` only for a \
                 focus-proxy surface that must remain foreground across multiple calls, \
                 such as a remote desktop session, or when repeated action-scoped \
                 activation prevents the remote surface from accepting input. \
                 X11: EWMH _NET_ACTIVE_WINDOW activation (the `wmctrl -a` equivalent, \
                 with proper timestamp handling to beat focus-stealing prevention). \
                 Wayland: activates through a target-addressable compositor adapter \
                 (wlroots foreign-toplevel or the GNOME Shell helper) and refuses \
                 when the compositor offers no safe adapter. Matches the macOS / \
                 Windows bring_to_front rung."
                .into(),
            input_schema: serde_json::json!({
                "type":"object","required":["pid"],"properties":{
                    "pid":{"type":"integer","description":"Process ID of the app to activate."},
                    "window_id":{"type":"integer","description":"X11 window id (xid) to activate. If omitted, the first window of `pid` is used."}
                },"additionalProperties":false
            }),
            read_only: false, destructive: false, idempotent: true, open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let pid = args.u64_or("pid", 0) as u32;
        use crate::interaction::{Gesture, Planned};
        let plan = Planned::new(
            Gesture::BringToFront,
            crate::input::delivery::DeliveryMode::Foreground,
        )
        .admit();
        let window_id = match args.opt_u64("window_id") {
            Some(id) => id,
            None if plan.plugin_foreground() => {
                return foreground_hyprland_refusal("an exact window_id is required")
            }
            None => match crate::inventory::for_pid(pid) {
                Ok(record) => record.key.id,
                Err(error) => return ToolResult::error(format!("bring_to_front: {error:#}")),
            },
        };
        if plan.plugin_foreground() {
            return plugin_action(
                plan,
                &args,
                pid,
                window_id,
                crate::wayland::hyprland_input::Action::Activate,
            )
            .await;
        }
        match super::impl_::spawn_blocking_bounded(
            "bring_to_front",
            super::impl_::foreground_budget(0),
            move || plan.bring_to_front(pid, window_id),
        )
        .await
        {
            Ok(Ok((transport, prior))) => crate::interaction::recorded(
                ToolResult::text(format!("Brought window {window_id} to front.")).with_structured(
                    serde_json::json!({
                        "window_id":window_id, "prior_active":prior, "platform":"linux"
                    }),
                ),
                "bring_to_front",
                &args,
                transport,
                cua_driver_core::action_record::ActualDelivery::Foreground,
            ),
            Ok(Err(error)) => ToolResult::error(format!("bring_to_front: {error:#}")),
            Err(error) => ToolResult::error(format!("Task error: {error}")),
        }
    }
}
