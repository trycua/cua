// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `hover`: a pointer move without a button press. Only a desktop hover moves
//! the real pointer; an app sees nothing of the others.

use super::{blocking, target::cursor_key, Native};
use crate::input::mouse::{
    is_winui_popup_at_point, move_cursor_desktop_popup, set_cursor_pos_desktop, DesktopPointerMove,
};
use cua_driver_core::{
    action_record::{ActionAttempt, ActionFallback, ActionTransport, ActualDelivery},
    os::{notes, Aimed, DeliveryOutcome, Hover, Input, Refusal, Sent},
};
use cursor_overlay::{OverlayCommand, OVERLAY};

type Act = Aimed<Native, Hover, (f64, f64)>;

fn desktop_hover_outcome(moved: DesktopPointerMove) -> DeliveryOutcome {
    use ActionTransport::{WindowsSendInput, WindowsSetCursorPos};

    match moved {
        DesktopPointerMove::SetCursorPos => DeliveryOutcome::untargeted(WindowsSetCursorPos),
        DesktopPointerMove::SendInput => DeliveryOutcome::untargeted(WindowsSendInput),
        DesktopPointerMove::SetCursorPosFallback => {
            let reason = "SendInput pointer move did not reach the requested pixel";
            let mut sent = DeliveryOutcome::untargeted(WindowsSetCursorPos);
            sent.record.attempts.push(ActionAttempt {
                transport: WindowsSendInput,
                delivery: ActualDelivery::NotApplicable,
                detail: Some(reason.into()),
            });
            sent.record.fallbacks.push(ActionFallback {
                from: WindowsSendInput,
                to: WindowsSetCursorPos,
                reason: reason.into(),
            });
            sent
        }
    }
}

impl Native {
    pub(super) async fn send_hover(&self, input: Input<Self, Hover>) -> Sent {
        if input.desktop {
            return self.hover_screen(input).await;
        }
        let act = Aimed::prepare(self, input, Self::hover_aim, Self::hover_show).await?;
        self.bg_hover(act).await
    }

    async fn hover_screen(&self, input: Input<Self, Hover>) -> Result<DeliveryOutcome, Refusal> {
        let (x, y) = input
            .call
            .desktop_pixel(input.point.unwrap_or_default(), f64::trunc);
        let moved = if is_winui_popup_at_point(x, y) {
            blocking(move || move_cursor_desktop_popup(x, y)).await??
        } else {
            set_cursor_pos_desktop(x, y)?;
            DesktopPointerMove::SetCursorPos
        };
        Ok(desktop_hover_outcome(moved))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_hover_records_the_successful_move_without_a_fallback() {
        for (moved, transport) in [
            (
                DesktopPointerMove::SetCursorPos,
                ActionTransport::WindowsSetCursorPos,
            ),
            (
                DesktopPointerMove::SendInput,
                ActionTransport::WindowsSendInput,
            ),
        ] {
            let record = desktop_hover_outcome(moved).record;
            assert_eq!(record.transport, transport);
            assert_eq!(record.actual_delivery, Some(ActualDelivery::NotApplicable));
            assert!(record.attempts.is_empty());
            assert!(record.fallbacks.is_empty());
        }
    }

    #[test]
    fn desktop_hover_records_the_failed_move_before_set_cursor_pos() {
        let record = desktop_hover_outcome(DesktopPointerMove::SetCursorPosFallback).record;
        let reason = "SendInput pointer move did not reach the requested pixel";
        assert_eq!(record.transport, ActionTransport::WindowsSetCursorPos);
        assert_eq!(record.actual_delivery, Some(ActualDelivery::NotApplicable));
        assert_eq!(
            record.attempts,
            [ActionAttempt {
                transport: ActionTransport::WindowsSendInput,
                delivery: ActualDelivery::NotApplicable,
                detail: Some(reason.into()),
            }]
        );
        assert_eq!(
            record.fallbacks,
            [ActionFallback {
                from: ActionTransport::WindowsSendInput,
                to: ActionTransport::WindowsSetCursorPos,
                reason: reason.into(),
            }]
        );
    }
}
