// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `hover`: a pointer move without a button press. An overlay move never presses a button.

use super::backend::Native;
use super::impl_::resolve_cursor_key;
use cua_driver_core::{
    action_record::{ActionExecutionRecord, ActionTransport},
    protocol::ToolResult,
};

impl Native {
    pub(super) async fn move_pointer(
        &self,
        hover: cua_driver_core::os_backend::Hover,
    ) -> ToolResult {
        let cua_driver_core::os_backend::Hover {
            call,
            point: (x, y),
            desktop,
            window,
            ..
        } = hover;
        if desktop {
            return match crate::input::mouse::move_cursor_desktop(x as i32, y as i32) {
                Ok(()) => ToolResult::text(format!(
                    "Moved the OS pointer to ({x:.1}, {y:.1}) (scope:desktop)."
                ))
                .with_action_record(ActionExecutionRecord::cursor_move(
                    ActionTransport::WindowsSetCursorPos,
                    &call,
                )),
                Err(error) => ToolResult::error(error.to_string()),
            };
        }
        let (x, y) = if let Some(window) = window {
            match self.window_point(&call, window.pid, window.id, (x, y), None) {
                Ok((sx, sy)) => (f64::from(sx), f64::from(sy)),
                Err(refusal) => return refusal,
            }
        } else {
            (x, y)
        };
        // The trusted dispatch boundary always supplies a lifecycle key,
        // including for an unnamed implicit session.
        let cursor_key = resolve_cursor_key(&call);
        if !cursor_key.is_empty() {
            self.state
                .cursor_registry
                .remember_position(&cursor_key, x, y);
        }
        crate::overlay::send_command(cursor_key.clone(), cursor_overlay::OverlayCommand::Unpin);
        crate::overlay::animate_cursor_to(cursor_key.clone(), x, y, None);
        let shown = if cursor_key.is_empty() {
            "default"
        } else {
            cursor_key.as_str()
        };
        ToolResult::text(format!("Agent cursor '{shown}' moved to ({x:.1}, {y:.1})."))
            .with_action_record(ActionExecutionRecord::cursor_move(
                ActionTransport::AgentCursorOverlay,
                &call,
            ))
    }
}
