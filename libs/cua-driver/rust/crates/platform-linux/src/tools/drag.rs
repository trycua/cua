// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    os_backend::{DeliveryOutcome, Refusal},
};
use serde_json::json;

use super::impl_::{
    admit_chromium_background, admit_desktop_keys, admit_keys, admit_synthetic_pointer_background,
    admit_wayland_focused_input_background, admit_webkit_background, desktop_frame_unmapped,
    desktop_input_space, desktop_refusal, desktop_to_window_local, foreground_budget,
    input_refusal, parse_mouse_button, press_x11_drag_start, resolve_cursor_key, screenshot_scale,
    spawn_blocking_bounded, synthetic_pointer_is_dropped, window_local_to_screen, worked,
    PointerRoute,
};
use super::seat_input;
use crate::input::delivery::{background_unavailable_error, BackgroundUnavailable};
use crate::wayland::agent_seat::{
    self, Action,
    DeliveryRoute::{Background, Foreground},
};
use cursor_overlay::{OverlayCommand, OVERLAY};

/// Typed refusal for a modified drag on native Wayland. The Wayland pointer
/// routes (virtual pointer, libei, and the nested cua-compositor socket) do not
/// hold keyboard modifier state across a pointer gesture, so the drag is
/// refused before any input is dispatched rather than degraded to an
/// unmodified drag. The stable `code` lets callers branch without parsing text.
fn wayland_modified_drag_refusal() -> Refusal {
    const DETAIL: &str = "the pointer route cannot carry keyboard modifier state";
    Refusal::other(
        "modified_pointer_unavailable",
        format!(
            "modified drags are unavailable on native Wayland: {DETAIL}. Drag without the modifier, or \
             use the app's menu item or keyboard shortcut."
        ),
        json!({ "effect": "refused", "verified": false, "detail": DETAIL }),
    )
}

/// Both ends of a window-local drag in screen coordinates.
async fn drag_on_screen(
    xid: u64,
    from: (f64, f64),
    to: (f64, f64),
) -> Result<((f64, f64), (f64, f64)), Refusal> {
    let ends = spawn_blocking(move || {
        anyhow::Ok((
            window_local_to_screen(xid, from.0, from.1)?,
            window_local_to_screen(xid, to.0, to.1)?,
        ))
    });
    Ok(ends.await.map_err(Refusal::task)??)
}

impl super::backend::Native {
    pub(super) async fn deliver_drag(
        &self,
        drag: cua_driver_core::os_backend::Drag,
    ) -> Result<DeliveryOutcome, Refusal> {
        let cua_driver_core::os_backend::Drag {
            call,
            pid,
            window_id,
            points,
            button: button_str,
            modifiers,
            duration_ms,
            steps,
        } = drag;
        let delivery = call.delivery;
        let [(from_x, from_y), (to_x, to_y)] = points;
        let cursor_id = resolve_cursor_key(&call);
        let button = parse_mouse_button(&button_str);
        let Some(pid) = pid else {
            let wayland = crate::wayland::is_wayland();
            if wayland && !modifiers.is_empty() {
                return Err(wayland_modified_drag_refusal());
            }
            if !modifiers.is_empty() {
                admit_desktop_keys().await?;
            }
            let transport = if wayland {
                ActionTransport::LinuxWaylandVirtualPointer
            } else {
                ActionTransport::LinuxXTest
            };
            let space = desktop_input_space().await?;
            // The overlay draws in layout coordinates, like the input below.
            let overlay_point = |x: f64, y: f64| {
                let (lx, ly) = space.to_layout(x.round() as i32, y.round() as i32);
                (f64::from(lx), f64::from(ly))
            };
            let (overlay_from, overlay_to) =
                (overlay_point(from_x, from_y), overlay_point(to_x, to_y));
            let result = spawn_blocking_bounded(
                "desktop drag",
                foreground_budget(steps) + std::time::Duration::from_millis(duration_ms),
                move |req| {
                    let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    crate::desktop::desktop().drag_desktop(
                        req,
                        &space,
                        crate::routes::DesktopDrag {
                            from: (from_x.round() as i32, from_y.round() as i32),
                            to: (to_x.round() as i32, to_y.round() as i32),
                            steps,
                            duration_ms,
                            button,
                            modifiers: &modifier_refs,
                        },
                    )
                },
            );
            self.state.cursor_registry.show(&cursor_id);
            let visual_drag = self.state.cursor_registry.drag(
                &cursor_id,
                overlay_from,
                overlay_to,
                duration_ms,
                steps,
            );
            let (result, ()) = tokio::join!(result, visual_drag);
            result.map_err(Refusal::task)?.map_err(desktop_refusal)?;
            return Ok(DeliveryOutcome::untargeted(
                transport,
                "Dragged on the desktop.",
            ));
        };
        let xid = window_id.ok_or_else(|| Refusal::failed("window_id is required on Linux."))?;
        if delivery.is_foreground() && !modifiers.is_empty() {
            admit_keys(pid, xid).await?;
        }
        let seat = seat_input::route(delivery);
        let gtk3_drag = !delivery.is_foreground()
            && modifiers.is_empty()
            && button_str == "left"
            && crate::input::gtk3_drag_available()
            && crate::input::targeted::synthetic_input_ignored_by(pid) == Some("GTK3");
        if seat != Some(Background) {
            if crate::wayland::is_wayland() && !modifiers.is_empty() {
                return Err(wayland_modified_drag_refusal());
            }
            admit_chromium_background(pid, delivery)?;
            admit_webkit_background(pid, delivery)?;
            if !gtk3_drag {
                admit_synthetic_pointer_background(pid, delivery)?;
            }
            admit_wayland_focused_input_background(delivery, true)?;
        }

        let desktop_frame = call.desktop_frame;
        let scale = if desktop_frame {
            1.0
        } else {
            screenshot_scale(&self.state, &call, pid, Some(xid))?
        };

        let [(mut from_x, mut from_y), (mut to_x, mut to_y)] =
            cua_driver_core::os_backend::scale_points(points, scale);
        if desktop_frame {
            let mapped = spawn_blocking(move || {
                anyhow::Ok((
                    desktop_to_window_local(xid, from_x, from_y)?,
                    desktop_to_window_local(xid, to_x, to_y)?,
                ))
            });
            ((from_x, from_y), (to_x, to_y)) = mapped
                .await
                .map_err(Refusal::task)?
                .map_err(|error| desktop_frame_unmapped(xid, error))?;
        }

        if let Some(route) = seat {
            if button_str != "left" || !modifiers.is_empty() {
                return Err(seat_input::refusal(
                    route,
                    match route {
                        Foreground => "foreground drag supports only an unmodified left button",
                        Background => "isolated drag supports only an unmodified left button",
                    },
                ));
            }
            if route == Foreground {
                seat_input::foreground_available()?;
            }
            let owner = call.named_cursor().map(str::to_owned);
            let on_screen = |x: f64, y: f64| {
                crate::wayland::window_local_to_output(xid, x.round() as i32, y.round() as i32)
                    .map(|aimed| (f64::from(aimed.point.0), f64::from(aimed.point.1)))
            };
            let from = on_screen(from_x, from_y).map_err(input_refusal)?;
            let to = on_screen(to_x, to_y).map_err(input_refusal)?;
            let drag = Action::Drag {
                from: (from_x, from_y),
                to: (to_x, to_y),
                duration_ms,
            };
            let (started, acknowledged) = tokio::sync::oneshot::channel();
            let (_cancellation, mut dispatch) = seat_input::spawn(&call, route, move |cancel| {
                agent_seat::execute(owner, (pid, xid), drag.into(), route, Some(started), cancel)
            })?;
            // Do not animate a drag that was refused. The compositor starts
            // the overlay clock only after accepting and pressing the button.
            let acknowledged = acknowledged.await.is_ok();
            let result = if acknowledged {
                self.state.cursor_registry.show(&cursor_id);
                self.state
                    .cursor_registry
                    .follow(&cursor_id, from.0, from.1);
                tokio::select! {
                    result = &mut dispatch => result,
                    () = self.state.cursor_registry.drag(&cursor_id, from, to, duration_ms, steps) => {
                        dispatch.await
                    }
                }
            } else {
                dispatch.await
            };
            return seat_input::finished(route, result, acknowledged);
        }

        OVERLAY.send(&cursor_id, OverlayCommand::PinAbove(xid));
        let wayland_points = crate::wayland::is_wayland()
            .then(|| {
                crate::wayland::window_local_to_output(
                    xid,
                    from_x.round() as i32,
                    from_y.round() as i32,
                )
                .and_then(|from| {
                    crate::wayland::window_local_to_output(
                        xid,
                        to_x.round() as i32,
                        to_y.round() as i32,
                    )
                    .map(|to| (from, to))
                })
            })
            .transpose()
            .map_err(input_refusal)?;
        let screen_from = if let Some((from, _)) = wayland_points {
            Some((from.point.0 as f64, from.point.1 as f64))
        } else {
            spawn_blocking(move || window_local_to_screen(xid, from_x, from_y))
                .await
                .ok()
                .and_then(|result| result.ok())
        };
        if let Some((sx_from, sy_from)) = screen_from {
            let cursors = &self.state.cursor_registry;
            cursors.show(&cursor_id);
            cursors.follow(&cursor_id, sx_from, sy_from);
            cursors.click(&cursor_id, sx_from, sy_from);
        }
        // Native Wayland: emit press + interpolated motion + release as one
        // virtual-pointer (wlroots) or libei (GNOME/KDE) sequence, output-relative
        // coords. Returns early so we don't fall into the X11 XSendEvent loop below.
        if crate::wayland::is_wayland() {
            let steps_u32 = steps as u32;
            let inject = crate::wayland::is_inject_mode();
            let (from_aimed, to_aimed) = wayland_points.unwrap_or_else(|| {
                (
                    (from_x.round() as i32, from_y.round() as i32).into(),
                    (to_x.round() as i32, to_y.round() as i32).into(),
                )
            });
            let drag_result = spawn_blocking_bounded(
                "drag",
                foreground_budget(steps) + std::time::Duration::from_millis(duration_ms),
                move |req| {
                    if inject {
                        return crate::wayland::inject_drag(
                            req,
                            pid,
                            (from_x, from_y),
                            (to_x, to_y),
                            duration_ms,
                            steps,
                            button,
                        );
                    }
                    crate::interaction::with_target_foreground(
                        req,
                        pid,
                        xid,
                        crate::interaction::session_policy().gesture,
                        |req| {
                            crate::wayland::drag(
                                req,
                                xid,
                                from_aimed,
                                to_aimed,
                                steps_u32,
                                duration_ms,
                                button,
                            )
                        },
                    )
                },
            );
            let ((from_output_x, from_output_y), (to_output_x, to_output_y)) =
                (from_aimed.point, to_aimed.point);
            self.state.cursor_registry.show(&cursor_id);
            let visual_drag = self.state.cursor_registry.drag(
                &cursor_id,
                (f64::from(from_output_x), f64::from(from_output_y)),
                (f64::from(to_output_x), f64::from(to_output_y)),
                duration_ms,
                steps,
            );
            let (drag_result, ()) = tokio::join!(drag_result, visual_drag);
            worked(drag_result)?;
            let (transport, mode) = if inject {
                let nested = ActionTransport::LinuxCuaCompositorInject;
                (nested, ActualDelivery::Unknown)
            } else {
                let pointer = ActionTransport::LinuxWaylandVirtualPointer;
                (pointer, ActualDelivery::Foreground)
            };
            return Ok(DeliveryOutcome::sent(
                transport,
                mode,
                format!(
                    "✅ Posted drag ({button_str}) to pid {pid} \
                     from ({from_x:.0}, {from_y:.0}) → ({to_x:.0}, {to_y:.0}) \
                     in {duration_ms}ms / {steps} steps."
                ),
            ));
        }

        if delivery.is_foreground() {
            let (screen_from, screen_to) =
                drag_on_screen(xid, (from_x, from_y), (to_x, to_y)).await?;
            let drag_result = spawn_blocking_bounded(
                "foreground drag",
                foreground_budget(steps) + std::time::Duration::from_millis(duration_ms),
                move |req| {
                    let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                    crate::interaction::with_x11_foreground(
                        req,
                        xid,
                        crate::input::ForegroundOptions::pointer(),
                        crate::interaction::session_policy().gesture,
                        |req| {
                            crate::input::send_drag_xtest_desktop_with_modifiers(
                                req,
                                screen_from.0.round() as i32,
                                screen_from.1.round() as i32,
                                screen_to.0.round() as i32,
                                screen_to.1.round() as i32,
                                button,
                                duration_ms,
                                steps,
                                &modifier_refs,
                            )
                        },
                    )
                    .map(|(value, _report)| value)
                },
            );
            self.state.cursor_registry.show(&cursor_id);
            let visual_drag = self.state.cursor_registry.drag(
                &cursor_id,
                screen_from,
                screen_to,
                duration_ms,
                steps,
            );
            let (drag_result, ()) = tokio::join!(drag_result, visual_drag);
            worked(drag_result)?;
            return Ok(DeliveryOutcome::sent(
                ActionTransport::LinuxXTest,
                ActualDelivery::Foreground,
                format!(
                    "Dragged ({button_str}) to pid {pid} from ({from_x:.0}, {from_y:.0}) \
                     to ({to_x:.0}, {to_y:.0}) in {duration_ms}ms / {steps} steps \
                     (delivery_mode=foreground)."
                ),
            ));
        }

        // Both X11 routes use a separate master pointer. Xorg uses a
        // uinput slave. GTK3 on a supported Xvfb desktop can instead read
        // XI2-only events from that master's own XTEST slave.
        if gtk3_drag || crate::input::real_pointer_input_available() {
            let ((sfx, sfy), (stx, sty)) =
                drag_on_screen(xid, (from_x, from_y), (to_x, to_y)).await?;
            OVERLAY.send(&cursor_id, OverlayCommand::SetPressed(true));
            let cursor_id_for_task = cursor_id.clone();
            let drag_result = spawn_blocking_bounded(
                "drag",
                foreground_budget(steps) + std::time::Duration::from_millis(duration_ms),
                move |req| {
                    let (outcome, guard) =
                        crate::input::focus_guard::guarded(req, Some(pid), || {
                            let drag = crate::input::VirtualPointerDrag {
                                target_window: xid,
                                button,
                                path: vec![
                                    (sfx.round() as i32, sfy.round() as i32),
                                    (stx.round() as i32, sty.round() as i32),
                                ],
                                duration_ms,
                                steps,
                            };
                            Ok(if gtk3_drag {
                                crate::input::send_gtk3_drag(req, pid, &cursor_id_for_task, &drag)
                            } else {
                                crate::input::send_virtual_pointer_drag(
                                    req,
                                    &cursor_id_for_task,
                                    &drag,
                                )
                            })
                        })?;
                    outcome.map(|mut effect| {
                        effect.focus_guard = guard;
                        effect
                    })
                },
            )
            .await;
            OVERLAY.send(&cursor_id, OverlayCommand::SetPressed(false));
            if matches!(&drag_result, Ok(Ok(_))) {
                self.state.cursor_registry.follow(&cursor_id, stx, sty);
            }
            let route = PointerRoute::Mpx(worked(drag_result)?);
            let text = format!(
                "Dragged ({button_str}) pid {pid} from ({from_x:.0}, {from_y:.0}) to \
                 ({to_x:.0}, {to_y:.0}) in {duration_ms}ms / {steps} steps with a real \
                 held pointer gesture {}",
                route.text_suffix("background")
            );
            return Ok(route.outcome(delivery, text));
        }

        // Legacy target-addressed XSendEvent gesture (headless servers / no
        // uinput): only core-protocol toolkits accept it.
        if synthetic_pointer_is_dropped(pid) {
            return Err(background_unavailable_error(
                BackgroundUnavailable::FocusedInputOnly,
            ));
        }
        OVERLAY.send(&cursor_id, OverlayCommand::SetPressed(true));
        let press_result = press_x11_drag_start(
            foreground_budget(0),
            move |req| {
                crate::input::send_button_down(
                    req,
                    xid,
                    from_x.round() as i32,
                    from_y.round() as i32,
                    button,
                )
            },
            move |req| {
                crate::input::send_button_up(
                    req,
                    xid,
                    from_x.round() as i32,
                    from_y.round() as i32,
                    button,
                )
            },
        )
        .await;
        let mut result: anyhow::Result<()> = match press_result {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e),
            Err(e) => Err(anyhow::anyhow!("Task error: {e}")),
        };

        if result.is_ok() {
            let step_delay_ms = if steps > 1 {
                duration_ms / steps as u64
            } else {
                duration_ms
            };
            for i in 1..=steps {
                let t = i as f64 / steps.max(1) as f64;
                let ix = from_x + (to_x - from_x) * t;
                let iy = from_y + (to_y - from_y) * t;
                let motion_result =
                    spawn_blocking_bounded("drag", foreground_budget(0), move |req| {
                        crate::input::send_motion(
                            req,
                            xid,
                            ix.round() as i32,
                            iy.round() as i32,
                            Some(button),
                        )
                    })
                    .await;
                match motion_result {
                    Ok(Ok(())) => {
                        if let Ok(Ok((sx, sy))) =
                            spawn_blocking(move || window_local_to_screen(xid, ix, iy)).await
                        {
                            self.state.cursor_registry.follow(&cursor_id, sx, sy);
                        }
                        if step_delay_ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(step_delay_ms))
                                .await;
                        }
                    }
                    Ok(Err(e)) => {
                        result = Err(e);
                        break;
                    }
                    Err(e) => {
                        result = Err(anyhow::anyhow!("Task error: {e}"));
                        break;
                    }
                }
            }
        }

        // XSendEvent does not read the call's action, so the release still
        // goes out if the call ends first.
        let release_result = spawn_blocking_bounded("drag", foreground_budget(0), move |req| {
            crate::input::send_button_up(req, xid, to_x.round() as i32, to_y.round() as i32, button)
        })
        .await;
        if result.is_ok() {
            result = match release_result {
                Ok(Ok(())) => Ok(()),
                Ok(Err(e)) => Err(e),
                Err(e) => Err(anyhow::anyhow!("Task error: {e}")),
            };
        }
        OVERLAY.send(&cursor_id, OverlayCommand::SetPressed(false));

        if result.is_ok() {
            if let Ok(Ok((sx_to, sy_to))) =
                spawn_blocking(move || window_local_to_screen(xid, to_x, to_y)).await
            {
                self.state.cursor_registry.follow(&cursor_id, sx_to, sy_to);
            }
        }

        result.map_err(input_refusal)?;
        let route = PointerRoute::Synthetic;
        let text = format!(
            "Posted drag ({button_str}) to pid {pid} \
             from ({from_x:.0}, {from_y:.0}) → ({to_x:.0}, {to_y:.0}) \
             in {duration_ms}ms / {steps} steps {}",
            route.text_suffix("background")
        );
        Ok(route.outcome(delivery, text))
    }
}

#[cfg(test)]
mod held_app_tests {
    use crate::tools::impl_::ToolState;
    use cua_driver_core::tool::Tool;
    use serde_json::json;

    #[tokio::test]
    async fn a_foreground_gesture_with_modifiers_is_refused_while_an_action_runs() {
        let pid = u32::MAX - 40;
        let (end, ended) = tokio::sync::oneshot::channel::<()>();
        crate::atspi::native::hold_app(pid, async move {
            let _ = ended.await;
        });
        let state = ToolState::new();
        let click = state
            .tool(cua_driver_core::os_backend::Operation::Click)
            .invoke(json!({
                "pid": pid, "window_id": 1, "x": 1, "y": 1,
                "modifier": ["shift"], "delivery_mode": "foreground",
            }))
            .await;
        let drag = state
            .tool(cua_driver_core::os_backend::Operation::Drag)
            .invoke(json!({
                "pid": pid, "window_id": 1, "from_x": 1, "from_y": 1, "to_x": 2, "to_y": 2,
                "modifier": ["shift"], "delivery_mode": "foreground",
            }))
            .await;
        drop(end);
        for refused in [click, drag] {
            assert_eq!(
                refused.structured_content.unwrap()["code"],
                "app_running_element_action"
            );
        }
    }
}
