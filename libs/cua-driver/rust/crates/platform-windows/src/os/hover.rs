// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `hover`: a pointer move without a button press. Only a desktop hover moves
//! the real pointer; an app sees nothing of the others.

use super::{backend::Native, target::resolve_cursor_key};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::ActionTransport,
    os_backend::{DeliveryOutcome, Hover, Input, Note, Perform, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};

#[async_trait]
impl Perform<Hover> for Native {
    /// Where the drawn cursor goes, on the screen.
    type Aim = (f64, f64);

    async fn on_screen(&self, input: Input<Self, Hover>) -> Result<DeliveryOutcome, Refusal> {
        let (x, y) = input.point.unwrap_or_default();
        crate::input::mouse::move_cursor_desktop(x as i32, y as i32)?;
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::WindowsSetCursorPos,
        ))
    }

    async fn aim(&self, input: &Input<Self, Hover>) -> Result<(f64, f64), Refusal> {
        let point = input.point.unwrap_or_default();
        let Some(window) = input.window_id else {
            return Ok(point);
        };
        let (x, y) = self.window_point(&input.call, input.pid, window, point)?;
        Ok((f64::from(x), f64::from(y)))
    }

    async fn show(&self, input: &Input<Self, Hover>, &(x, y): &(f64, f64)) {
        // The trusted dispatch boundary always supplies a lifecycle key,
        // including for an unnamed implicit session.
        let cursor = resolve_cursor_key(&input.call);
        OVERLAY.send(&cursor, OverlayCommand::Unpin);
        self.state.cursor_registry.aim(&cursor, x, y);
    }

    async fn behind(
        &self,
        _input: Input<Self, Hover>,
        (x, y): (f64, f64),
    ) -> Result<DeliveryOutcome, Refusal> {
        let shown = DeliveryOutcome::untargeted(ActionTransport::AgentCursorOverlay);
        Ok(shown.at(x, y).note(Note::HoverNeedsDesktop))
    }

    /// Windows has no hover of its own in either mode.
    async fn in_front(
        &self,
        input: Input<Self, Hover>,
        aim: (f64, f64),
    ) -> Result<DeliveryOutcome, Refusal> {
        self.behind(input, aim).await
    }
}
