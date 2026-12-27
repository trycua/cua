// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `drag`: hold a button from one point to another.

use super::{
    backend::Native,
    target::{
        bitmap_to_screen, input_window, pin_overlay_above, refuse_blocked_window,
        resolve_cursor_key,
    },
};
use crate::foreground_error::foreground_input_error;
use crate::input::{delivery, inject, mouse};
use async_trait::async_trait;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    os_backend::{DeliveryOutcome, Drag, Event, Injection, Input, NoBackground, Perform, Refusal},
};

/// Both ends on the screen.
pub(crate) struct Aim {
    hwnd: u64,
    from: (i32, i32),
    to: (i32, i32),
    /// Whether the window reads a posted stroke.
    posted: bool,
}

#[async_trait]
impl Perform<Drag> for Native {
    type Aim = Aim;

    async fn on_screen(&self, input: Input<Self, Drag>) -> Result<DeliveryOutcome, Refusal> {
        let [from, to] = input.ends(1.0).map(|(x, y)| (x as i32, y as i32));
        let hwnd = mouse::window_root_at_point(from.0, from.1)?;
        let drag = input.action.clone();
        let stroke = move || {
            let modifiers: Vec<&str> = drag.modifiers.iter().map(String::as_str).collect();
            let (ms, steps) = (drag.duration_ms, drag.steps);
            let ((x, y), (to_x, to_y)) = (from, to);
            mouse::send_drag_synthesized(
                hwnd,
                x,
                y,
                to_x,
                to_y,
                ms,
                steps,
                &drag.button,
                &modifiers,
            )
        };
        self.stroke(&input, (from, to), stroke).await??;
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::WindowsSendInput,
        ))
    }

    async fn aim(&self, input: &Input<Self, Drag>) -> Result<Aim, Refusal> {
        let background = input.call.delivery.is_background();
        if background && !input.action.modifiers.is_empty() {
            return Err(NoBackground::Modifiers { event: Event::Drag }.into());
        }
        let ratio = self.screenshot_scale(&input.call, input.pid, input.window_id)?;
        let hwnd = input_window(input.pid, input.window_id).await?;
        // Compute screen-coord endpoints. Same correction as the click
        // tools — bitmap pixels are anchored to the DWM-frame top-left,
        // not the client area top-left (see `bitmap_to_screen` doc).
        let [from, to] = input
            .ends(ratio)
            .map(|(x, y)| bitmap_to_screen(hwnd, x as i32, y as i32));
        let mut aim = Aim {
            hwnd,
            from,
            to,
            posted: true,
        };
        if !background {
            return Ok(aim);
        }

        // delivery_mode:"background" on WinUI3: a pointer drag can't both land and
        // hold the contract — the content island only consumes real
        // system-queue pointer input (which the pen/touch injector delivers but
        // at the cost of click-activating the frame: 8/8 foreground steals) and
        // ignores posted WM_* drag messages; UIA has no drag analogue. Return
        // the structured error so the caller retries with delivery_mode:foreground
        // (a WinUI3 Slider can also be set with the set_value tool, which uses
        // UIA RangeValuePattern and holds the contract).
        let is_winui3 = spawn_blocking(move || delivery::is_winui3_target_window(hwnd));
        if is_winui3.await.unwrap_or(false) {
            return Err(delivery::dropped(hwnd, Event::Drag));
        }
        aim.posted = delivery::posted_input_reaches(hwnd, Event::Drag);
        if !aim.posted {
            return Ok(aim);
        }

        // Background posted-message drags cannot move or resize a top-level
        // window: a caption/border drag is handled by the OS's interactive
        // move/resize modal loop, which only real pointer input can drive —
        // the posted WM_MOUSEMOVE stream is discarded and the "success" is a
        // verified no-op. Hit-test the start point and refuse with the
        // structured background_unavailable error so callers escalate to
        // delivery_mode:"foreground" per the documented ladder instead of
        // trusting a drag that did nothing.
        let hit = spawn_blocking(move || mouse::non_client_move_resize_hit(hwnd, from.0, from.1));
        if let Some(region) = hit.await.ok().flatten() {
            return Err(NoBackground::Injection {
                class: delivery::read_class_name(hwnd),
                event: Event::Drag,
                cause: format!(
                    "the drag starts on the window's {region} (WM_NCHITTEST), and moving \
                     or resizing a top-level window requires the OS interactive \
                     move/resize loop, which posted mouse messages cannot drive"
                ),
                why: Injection::Failed,
                begun: false,
            }
            .into());
        }
        Ok(aim)
    }

    /// Pin the agent-cursor overlay above the drag target so the synthetic
    /// cursor stays sandwiched at z+1 of the dragged window for the full
    /// path. Drag stays within a single HWND, so one pin at the start is
    /// sufficient — the 80 ms z-order tick keeps it asserted thereafter.
    async fn show(&self, input: &Input<Self, Drag>, aim: &Aim) {
        let cursor = resolve_cursor_key(&input.call);
        pin_overlay_above(&cursor, aim.hwnd);
        if input.call.delivery.is_background() {
            let (x, y) = aim.from;
            self.state.cursor_registry.aim(&cursor, x.into(), y.into());
        }
    }

    async fn behind(&self, input: Input<Self, Drag>, aim: Aim) -> Result<DeliveryOutcome, Refusal> {
        let Aim {
            hwnd,
            from,
            to,
            posted,
        } = aim;
        refuse_blocked_window(input.pid, hwnd, None, "drag")?;
        let cursor = resolve_cursor_key(&input.call);
        let (x, y) = from;
        self.state
            .cursor_registry
            .click(&cursor, x.into(), y.into());
        let Drag {
            button,
            duration_ms,
            steps,
            ..
        } = input.action.clone();
        let sent = self.stroke(&input, (from, to), move || {
            if posted {
                // Screen-coord, deepest-child variant: routes the gesture to the
                // child control under the start point (e.g. a WinForms Panel),
                // not the top-level frame that would ignore it.
                return mouse::post_drag_screen(
                    hwnd,
                    x,
                    y,
                    to.0,
                    to.1,
                    duration_ms,
                    steps,
                    &button,
                );
            }
            // A posted drag would silently drop (Chromium/WPF/GTK canvas
            // content reads mouse from the system input queue, not the
            // per-window queue), so use coordinate-routed synthetic-pen drag
            // injection. No foreground swap, no cursor move; the target is
            // held non-activatable + cloaked for the stroke (mirrors the click
            // pen path).
            inject::inject_drag_screen(hwnd, x, y, to.0, to.1, steps.max(8), &button)
        });
        sent.await?.map_err(|error| {
            if posted {
                error.into()
            } else {
                delivery::injection_failed(hwnd, Event::Drag, &error)
            }
        })?;
        Ok(DeliveryOutcome::sent(
            ActionTransport::WindowsTargetedInjection,
            ActualDelivery::Unknown,
        )
        .at(x.into(), y.into()))
    }

    /// SendInput-based drag. Required for WPF Slider thumbs (and any framework
    /// that polls GetKeyState during its drag handler — PostMessage doesn't
    /// update per-thread input state, so those targets see a button-up world
    /// during the drag and never start tracking). Like the foreground click,
    /// it activates the target and refuses rather than drag in a window that
    /// covers it.
    async fn in_front(
        &self,
        input: Input<Self, Drag>,
        aim: Aim,
    ) -> Result<DeliveryOutcome, Refusal> {
        let Aim { hwnd, from, to, .. } = aim;
        let drag = input.action.clone();
        let stroke = move || {
            let modifiers: Vec<&str> = drag.modifiers.iter().map(String::as_str).collect();
            let (ms, steps) = (drag.duration_ms, drag.steps);
            let ((x, y), (to_x, to_y)) = (from, to);
            mouse::send_drag_synthesized_active(
                hwnd,
                x,
                y,
                to_x,
                to_y,
                ms,
                steps,
                &drag.button,
                &modifiers,
            )
        };
        self.stroke(&input, (from, to), stroke)
            .await?
            .map_err(|error| foreground_input_error(error, hwnd))?;
        let sent = DeliveryOutcome::sent(ActionTransport::WindowsSendInput, input.call.delivery);
        Ok(sent.at(from.0.into(), from.1.into()))
    }
}

impl Native {
    /// Run the native stroke while the agent cursor follows the same path.
    async fn stroke(
        &self,
        input: &Input<Self, Drag>,
        (from, to): ((i32, i32), (i32, i32)),
        native: impl FnOnce() -> anyhow::Result<()> + Send + 'static,
    ) -> Result<anyhow::Result<()>, Refusal> {
        let cursor = resolve_cursor_key(&input.call);
        let shown = self.state.cursor_registry.drag(
            &cursor,
            (from.0.into(), from.1.into()),
            (to.0.into(), to.1.into()),
            input.action.duration_ms,
            input.action.steps,
        );
        let (sent, ()) = tokio::join!(spawn_blocking(native), shown);
        sent.map_err(Refusal::task)
    }
}

#[cfg(test)]
mod drag_modifier_tests {
    use cua_driver_core::{os_backend::Operation, tool::Tool};
    use serde_json::json;

    // A background drag posts mouse messages or injects pen input, neither of
    // which carries live modifier-key state. The refusal comes before any window
    // lookup or input, so an unknown pid never reaches the OS.
    #[tokio::test]
    async fn background_drag_with_modifiers_is_refused_before_input() {
        let tool = super::Native::for_test().tool(Operation::Drag);
        for delivery in [json!(null), json!("background")] {
            let mut args = json!({
                "pid": 0x7fff_fff0_i64,
                "from_x": 10, "from_y": 10, "to_x": 50, "to_y": 10,
                "modifier": ["ctrl"]
            });
            if !delivery.is_null() {
                args["delivery_mode"] = delivery;
            }
            let result = tool.invoke(args).await;
            assert_eq!(
                result.is_error,
                Some(true),
                "modified background drag was not refused"
            );
            let structured = result.structured_content.expect("structured refusal");
            assert_eq!(structured["code"], "background_unavailable");
            assert_eq!(structured["effect"], "refused");
            assert_eq!(structured["escalation"]["recommended"], "foreground");
        }
    }
}
