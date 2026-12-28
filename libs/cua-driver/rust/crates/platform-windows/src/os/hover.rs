// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `hover`: a pointer move without a button press. Only a desktop hover moves
//! the real pointer; an app sees nothing of the others.

use super::{backend::Native, target::cursor_key};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::ActionTransport,
    os::{notes, Aimed, DeliveryOutcome, Hover, Input, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};

type Act = Aimed<Native, Hover, (f64, f64)>;

impl Native {
    pub(super) async fn send_hover(&self, input: Input<Self, Hover>) -> Sent {
        if input.desktop {
            return self.hover_screen(input).await;
        }
        let act = Aimed::prepare(self, input, Self::hover_aim, Self::hover_show).await?;
        self.bg_hover(act).await
    }

    /// Where the drawn cursor goes, on the screen.

    async fn hover_screen(&self, input: Input<Self, Hover>) -> Result<DeliveryOutcome, Refusal> {
        let (x, y) = input.point.unwrap_or_default();
        crate::input::mouse::move_cursor_desktop(x as i32, y as i32)?;
        let route = ActionTransport::WindowsSetCursorPos;
        Ok(DeliveryOutcome::untargeted(route))
    }

    async fn hover_aim(&self, input: &Input<Self, Hover>) -> Result<(f64, f64), Refusal> {
        let Some(window) = input.window_id else {
            return Ok(input.point.unwrap_or_default());
        };
        let (x, y) = self.window_point(input, window)?;
        Ok((x.into(), y.into()))
    }

    async fn hover_show(&self, act: &Act) {
        let (cursor, (x, y)) = (cursor_key(&act.input.call), act.aim);
        OVERLAY.send(&cursor, OverlayCommand::Unpin);
        self.state.cursor_registry.aim(&cursor, x, y);
    }
}

impl Native {
    async fn bg_hover(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let shown = DeliveryOutcome::untargeted(ActionTransport::AgentCursorOverlay);
        Ok(shown.at(act.aim.0, act.aim.1).note(notes::CURSOR_ONLY))
    }
}
