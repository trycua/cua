// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `hover`: a pointer move without a button press. An overlay move never presses a button.

use super::backend::Native;
use super::impl_::resolve_cursor_key;
use cua_driver_core::{
    action_record::ActionTransport,
    os_backend::{DeliveryOutcome, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};

impl Native {
    pub(super) async fn move_pointer(
        &self,
        hover: cua_driver_core::os_backend::Hover,
    ) -> Result<DeliveryOutcome, Refusal> {
        let cua_driver_core::os_backend::Hover {
            call,
            point: (x, y),
            desktop,
            window,
            ..
        } = hover;
        if desktop {
            return match crate::input::mouse::move_cursor_desktop(x as i32, y as i32) {
                Ok(()) => Ok(DeliveryOutcome::untargeted(
                    ActionTransport::WindowsSetCursorPos,
                    format!("Moved the OS pointer to ({x:.1}, {y:.1}) (scope:desktop)."),
                )),
                Err(error) => Err(Refusal::failed(error.to_string())),
            };
        }
        let (x, y) = if let Some(window) = window {
            let (sx, sy) = self.window_point(&call, window.pid, window.id, (x, y), None)?;
            (f64::from(sx), f64::from(sy))
        } else {
            (x, y)
        };
        // The trusted dispatch boundary always supplies a lifecycle key,
        // including for an unnamed implicit session.
        let cursor_key = resolve_cursor_key(&call);
        OVERLAY.send(&cursor_key, OverlayCommand::Unpin);
        self.state.cursor_registry.aim(&cursor_key, x, y);
        let shown = if cursor_key.is_empty() {
            "default"
        } else {
            cursor_key.as_str()
        };
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::AgentCursorOverlay,
            format!("Agent cursor '{shown}' moved to ({x:.1}, {y:.1})."),
        ))
    }
}
