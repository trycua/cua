// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::input::action::{plugin_action, WindowCommand};
use crate::input::delivery::foreground_hyprland_refusal;
use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;

// ── bring_to_front (Linux) ───────────────────────────────────────────────────

pub struct BringToFrontTool;

static BTF_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for BringToFrontTool {
    fn def(&self) -> &ToolDef {
        BTF_DEF.get_or_init(|| ToolDef {
            name: "bring_to_front".into(),
            description: "Activate a specific window and leave it focused. Use this when the next calls require persistent \
                focus, such as a remote desktop. For an authorized one-off foreground action, request \
                `delivery_mode:\"foreground\"` on that action instead. Native Wayland requires a compositor that \
                can target and confirm this window.".into(),
            input_schema: serde_json::json!({
                "type":"object","required":["pid"],"properties":{
                    "pid":{"type":"integer","description":"Process ID of the app to activate."},
                    "window_id":{"type":"integer","description":"ID from list_windows. Required for the Hyprland plugin or when the target is ambiguous."}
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
            return plugin_action(plan, &args, pid, window_id, WindowCommand::Activate).await;
        }
        match super::impl_::spawn_blocking_bounded(
            "bring_to_front",
            crate::input::action::foreground_budget(0),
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
