// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `hover`: a pointer move without a button press. Only a desktop hover moves
//! the real pointer; an app sees nothing of the others.

use super::{backend::Native, target::cursor_key};
use crate::focus::Front;
use async_trait::async_trait;
use cua_driver_core::{
    action_record::ActionTransport,
    os_backend::{notes, Aimed, DeliveryOutcome, Hover, Hovers, Input, Perform, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};

#[async_trait]
impl Perform<Hover> for Native {
    /// Where the drawn cursor goes, on the screen.
    type Aim = (f64, f64);

    async fn on_screen(&self, input: Input<Self, Hover>) -> Result<DeliveryOutcome, Refusal> {
        let (x, y) = input.point.unwrap_or_default();
        crate::input::mouse::move_cursor_desktop(x as i32, y as i32)?;
        let route = ActionTransport::WindowsSetCursorPos;
        Ok(DeliveryOutcome::untargeted(route))
    }

    async fn aim(&self, input: &Input<Self, Hover>) -> Result<(f64, f64), Refusal> {
        let Some(window) = input.window_id else {
            return Ok(input.point.unwrap_or_default());
        };
        let (x, y) = self.window_point(input, window)?;
        Ok((x.into(), y.into()))
    }

    async fn show(&self, act: &Aimed<Self, Hover>) {
        let (cursor, (x, y)) = (cursor_key(&act.input.call), act.aim);
        OVERLAY.send(&cursor, OverlayCommand::Unpin);
        self.state.cursor_registry.aim(&cursor, x, y);
    }

    /// Windows has no hover of its own in either mode.
    fn front(&self, _act: &Aimed<Self, Hover>) -> Option<Front> {
        None
    }
}

#[async_trait]
impl Hovers for Native {
    async fn bg_hover(&self, act: Aimed<Self, Hover>) -> Result<DeliveryOutcome, Refusal> {
        let shown = DeliveryOutcome::untargeted(ActionTransport::AgentCursorOverlay);
        Ok(shown.at(act.aim.0, act.aim.1).note(notes::CURSOR_ONLY))
    }
}
