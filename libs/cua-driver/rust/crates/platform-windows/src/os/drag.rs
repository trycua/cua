// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One press, an ordered path in screen pixels and one release.

use super::{
    blocking, in_front, on_desktop,
    target::{bitmap_to_screen, cursor_key, Target},
    Native,
};
use crate::focus::{Front, Fronted, Purpose};
use crate::input::{
    delivery::{self, Event},
    inject, mouse,
};
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    drag_path::DragPath,
    os::{Aimed, DeliveryOutcome, Drag, Input, Refusal},
};
use std::future::Future;

pub(crate) struct Aim {
    target: Target,
    /// Ordered waypoints on the screen (always at least 2).
    path: DragPath,
    /// Whether the window reads a posted stroke.
    posted: bool,
}

type Act = Aimed<Native, Drag, Aim>;

fn pixels((x, y): (f64, f64)) -> (i32, i32) {
    (x as i32, y as i32)
}

fn screen_path(path: &DragPath, scale: f64, project: impl Fn(i32, i32) -> (i32, i32)) -> DragPath {
    path.map_points(|(x, y)| {
        let (px, py) = pixels((x * scale, y * scale));
        let (sx, sy) = project(px, py);
        (sx.into(), sy.into())
    })
}

impl Native {
    pub(super) async fn send_drag(&self, input: Input<Self, Drag>) -> Sent {
        if input.desktop {
            return self.drag_screen(input).await;
        }
        let act = Aimed::prepare(self, input, Self::drag_aim, Self::drag_show).await?;
        act.deliver_with(
            self,
            Self::drag_front,
            Self::bg_drag,
            Self::fg_drag,
            |os, act| os.trail(&act.input, &act.aim.path),
        )
        .await
    }

    async fn drag_screen(&self, input: Input<Self, Drag>) -> Result<DeliveryOutcome, Refusal> {
        let path = input.action.path.map_points(|p| {
            let (x, y) = input.call.desktop_pixel(p, f64::trunc);
            (x.into(), y.into())
        });
        let (x, y) = pixels(path.start());
        let hwnd = mouse::window_root_at_point(x, y)?;
        let follow = self.trail(&input, &path);
        let drag = input.action;
        let stroke = blocking(move || mouse::drag_desktop(hwnd, &path, &drag));
        tokio::join!(stroke, follow).0??;
        Ok(on_desktop())
    }

    async fn drag_aim(&self, input: &Input<Self, Drag>) -> Result<Aim, Refusal> {
        let background = input.call.delivery.is_background();
        if background && !input.action.modifiers.is_empty() {
            return Err(Refusal::background(
                "background drags carry no modifier keys",
            ));
        }
        let ratio = self.screenshot_scale(input, input.window_id)?;
        let target = Target::of(input).await?;
        let hwnd = target.hwnd;
        let mut aim = Aim {
            target,
            path: screen_path(&input.action.path, ratio, |x, y| {
                bitmap_to_screen(hwnd, x, y)
            }),
            posted: true,
        };
        if !background {
            let (path, button) = (aim.path.clone(), input.action.button.clone());
            blocking(move || mouse::refuse_drag_outside(hwnd, &path, &button)).await??;
            return Ok(aim);
        }
        // A WinUI3 content island reads only real system-queue pointer input,
        // which the pen/touch injector delivers at the cost of click-activating
        // the frame (8/8 foreground steals); UIA has no drag analogue. A Slider
        // can still be set with set_value.
        if delivery::is_winui3_target_window(hwnd) {
            return Err(delivery::dropped(hwnd, Event::Drag));
        }
        aim.posted = delivery::posted_input_reaches(hwnd, Event::Drag);
        if !aim.posted {
            return Ok(aim);
        }
        // A caption/border drag is handled by the OS's interactive move/resize
        // modal loop, which only real pointer input can drive: the posted
        // WM_MOUSEMOVE stream would be discarded.
        let (x, y) = pixels(aim.path.start());
        let hit = spawn_blocking(move || mouse::non_client_move_resize_hit(hwnd, x, y));
        if let Some(region) = hit.await.ok().flatten() {
            return Err(Refusal::background(format!(
                "the drag starts on the window's {region}, and only real input moves or resizes a \
                 window"
            )));
        }
        Ok(aim)
    }

    async fn drag_show(&self, act: &Act) {
        self.pin(&act.input.call, act.aim.target.hwnd);
        if act.input.call.delivery.is_background() {
            self.glide(&act.input.call, pixels(act.aim.path.start()));
        }
    }

    fn drag_front(&self, act: &Act) -> Option<Front> {
        act.aim.target.front(Purpose::Pointer)
    }
}

impl Native {
    async fn bg_drag(&self, act: Act) -> Result<DeliveryOutcome, Refusal> {
        let Aimed { input, aim } = act;
        aim.target.refuse_blocked()?;
        self.pulse(&input.call, pixels(aim.path.start()));
        let follow = self.trail(&input, &aim.path);
        let (hwnd, posted) = (aim.target.hwnd, aim.posted);
        let (drag, path) = (input.action, aim.path);
        let (x, y) = path.start();
        let stroke = blocking(move || {
            if posted {
                return mouse::post_drag(hwnd, &path, &drag);
            }
            // Chromium/WPF/GTK canvas content reads the mouse from the system
            // input queue, not the per-window queue.
            inject::inject_drag(hwnd, &path, &drag)
        });
        let sent = tokio::join!(stroke, follow).0?;
        if posted {
            sent?;
        } else {
            sent.map_err(delivery::undelivered)?;
        }
        let route = ActionTransport::WindowsTargetedInjection;
        Ok(DeliveryOutcome::sent(route, ActualDelivery::Unknown).at(x, y))
    }

    /// Required for WPF Slider thumbs and any framework that polls GetKeyState
    /// during its drag handler: posted messages don't update it.
    fn fg_drag(&self, front: &Fronted, act: &Act) -> Result<DeliveryOutcome, Refusal> {
        mouse::drag(front, &act.aim.path, &act.input.action)?;
        let (x, y) = act.aim.path.start();
        Ok(in_front().at(x, y))
    }
}

impl Native {
    /// The agent cursor on the path of the native stroke.
    fn trail(
        &self,
        input: &Input<Self, Drag>,
        path: &DragPath,
    ) -> impl Future<Output = ()> + Send + 'static {
        let cursors = self.state.cursor_registry.clone();
        let cursor = cursor_key(&input.call);
        let path = path.clone();
        let ms = input.action.duration_ms;
        async move { cursors.drag_path(&cursor, &path, ms).await }
    }
}

#[cfg(test)]
mod tests {
    use cua_driver_core::wire::Operation;
    use serde_json::json;

    #[test]
    fn projection_keeps_the_entire_stroke_and_step_budget() {
        let path = super::DragPath::through(vec![(1., 2.), (5.5, 11.), (8., 2.)], 9);
        let screen = super::screen_path(&path, 2., |x, y| (x - 90, y + 10));
        assert_eq!(screen.waypoints(), &[(-88., 14.), (-79., 32.), (-74., 14.)]);
        assert_eq!(screen.step_count(), 9);
        assert!(screen.points().any(|p| p == (-79., 32.)));
    }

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
