// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The buttonless branch of `click`. An overlay move never presses a button.

use super::click::ClickTool;
use super::impl_::resolve_cursor_key;
use cua_driver_core::{
    action_record::{ActionExecutionRecord, ActionTransport},
    protocol::ToolResult,
    tool_args::ArgsExt,
};
use serde_json::Value;

impl ClickTool {
    pub(super) async fn hover(&self, args: Value) -> ToolResult {
        let (x, y) = match cua_driver_core::tool_args::hover_point(&args) {
            Ok(point) => point,
            Err(error) => return error,
        };
        if args.get("scope").and_then(Value::as_str) == Some("desktop") {
            return match crate::input::mouse::move_cursor_desktop(x as i32, y as i32) {
                Ok(()) => ToolResult::text(format!(
                    "Moved the OS pointer to ({x:.1}, {y:.1}) (scope:desktop)."
                ))
                .with_action_record(ActionExecutionRecord::cursor_move(
                    ActionTransport::WindowsSetCursorPos,
                    &args,
                )),
                Err(error) => ToolResult::error(error.to_string()),
            };
        }
        let (x, y) = if args.get("window_id").is_some() {
            let target = args.require_u32("pid").and_then(|pid| {
                self.window_point(&args, pid, args.require_u64("window_id")?, (x, y), None)
            });
            match target {
                Ok((sx, sy)) => (f64::from(sx), f64::from(sy)),
                Err(refusal) => return refusal,
            }
        } else {
            (x, y)
        };
        // The trusted dispatch boundary always supplies a lifecycle key,
        // including for an unnamed implicit session.
        let cursor_key = resolve_cursor_key(&args);
        if !cursor_key.is_empty() {
            self.state
                .cursor_registry
                .update_position(&cursor_key, x, y);
        }
        crate::overlay::send_command(cursor_key.clone(), cursor_overlay::OverlayCommand::Unpin);
        crate::overlay::animate_cursor_to(cursor_key.clone(), x, y).await;
        let shown = if cursor_key.is_empty() {
            "default"
        } else {
            cursor_key.as_str()
        };
        ToolResult::text(format!("Agent cursor '{shown}' moved to ({x:.1}, {y:.1})."))
            .with_action_record(ActionExecutionRecord::cursor_move(
                ActionTransport::AgentCursorOverlay,
                &args,
            ))
    }
}
