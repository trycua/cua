// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery},
    desktop_state::spawn_blocking,
    os_backend::{DeliveryOutcome, Refusal},
};

use super::impl_::{
    admit_chromium_background, admit_synthetic_pointer_background,
    admit_wayland_focused_input_background, admit_webkit_background, desktop_frame_unmapped,
    desktop_input_space, desktop_refusal, desktop_to_window_local, explicit_keyboard_cursor_target,
    foreground_budget, input_refusal, input_window, is_webkitgtk_embedder, keyboard_window_center,
    prove_token_element, resolve_cursor_key, resolve_element_local_coords,
    reveal_pointer_action_for, screenshot_scale, spawn_blocking_bounded, stale_observed_element,
    synthetic_pointer_is_dropped, window_local_to_screen, window_screen_center, worked,
};
use super::seat_input;
use crate::input::delivery::{background_unavailable_error, BackgroundUnavailable, DeliveryMode};
use crate::wayland::agent_seat::{self, DeliveryRoute::Background};
use cursor_overlay::{OverlayCommand, OVERLAY};

/// Wheel detents for a compositor scroll: one per line, and per page as many
/// as the compositor takes for one.
fn wheel_ticks(amount: usize, by: cua_driver_contract::ScrollBy, page_detents: usize) -> u32 {
    let detents = match by {
        cua_driver_contract::ScrollBy::Page => amount * page_detents,
        cua_driver_contract::ScrollBy::Line => amount,
    };
    detents as u32
}

#[cfg(test)]
#[test]
fn a_niri_page_scroll_sends_more_than_one_detent_per_page() {
    // `by: "page"` used to send `amount` detents, the same as lines: two
    // pages moved a WebKitGTK scroller 80 px under niri, less than its
    // 128 px viewport.
    use cua_driver_contract::ScrollBy;
    let niri = crate::wayland::agent_seat::PAGE_WHEEL_DETENTS;
    assert_eq!(wheel_ticks(2, ScrollBy::Line, niri), 2);
    assert_eq!(wheel_ticks(2, ScrollBy::Page, niri), 2 * niri as u32);
    // Sway, KWin and GNOME keep their earlier page scroll.
    assert_eq!(wheel_ticks(2, ScrollBy::Page, 1), 2);
}

/// What the AT-SPI scroll actions did. One that stopped early may have moved
/// the view, so nobody may send it again unread.
fn atspi_scroll(
    progress: crate::atspi::ScrollProgress,
    delivery: DeliveryMode,
) -> Result<DeliveryOutcome, Refusal> {
    let count = progress.acknowledged;
    let sent = |mode, text: String| {
        let outcome = DeliveryOutcome::sent(ActionTransport::LinuxAtSpiAction, mode, &text);
        let outcome = outcome.detail(text);
        if count > 0 {
            outcome.counted(count)
        } else {
            outcome
        }
    };
    if progress.complete {
        return Ok(sent(
            delivery.into(),
            format!("AT-SPI acknowledged {count} scroll action(s); effect remains unverified."),
        ));
    }
    let stopped = sent(
        ActualDelivery::Unknown,
        format!(
            "AT-SPI scroll stopped after {count} acknowledged action(s): {}. Refresh state before another action.",
            progress.detail.as_deref().unwrap_or("unknown outcome")
        ),
    );
    Err(if count > 0 {
        stopped.effect(ActionEffect::Partial).lost()
    } else {
        stopped.lost()
    })
}

#[test]
fn atspi_scroll_outcomes_preserve_uncertainty_and_acknowledged_count() {
    use serde_json::json;
    let scroll = |complete, acknowledged| {
        let progress = crate::atspi::ScrollProgress {
            acknowledged,
            complete,
            detail: None,
        };
        atspi_scroll(progress, DeliveryMode::BackgroundPreferred)
    };
    let record = scroll(true, 2).unwrap().record;
    assert_eq!(record.effect, ActionEffect::Unverifiable);
    assert_eq!(record.actual_delivery, Some(ActualDelivery::Background));
    assert_eq!(record.delivered_count, Some(2));
    for (acknowledged, effect, delivery) in [
        (0, "unverifiable", json!({"mode": "unknown"})),
        (
            1,
            "partial",
            json!({"mode": "unknown", "delivered_count": 1}),
        ),
    ] {
        let stopped = scroll(false, acknowledged).unwrap_err();
        assert_eq!(stopped.fields()["effect"], effect);
        assert_eq!(stopped.fields()["delivery"], delivery);
    }
}

/// The window-local centre of the element a wheel event must land over.
async fn element_point(
    pid: u32,
    xid: u64,
    element: crate::atspi::TokenElement,
) -> Result<(f64, f64), Refusal> {
    let idx = element.index;
    let (_, x, y) = spawn_blocking(move || resolve_element_local_coords(pid, &element, Some(xid)))
        .await
        .map_err(|error| {
            Refusal::failed(format!("Scroll element coordinate task failed: {error}"))
        })?
        .map_err(|error| {
            Refusal::failed(format!(
                "Could not resolve scroll element [{idx}] coordinates: {error}"
            ))
        })?;
    Ok((x, y))
}

impl super::backend::Native {
    pub(super) async fn deliver_scroll(
        &self,
        input: cua_driver_core::os_backend::Input<Self, cua_driver_core::os_backend::Scroll>,
    ) -> Result<DeliveryOutcome, Refusal> {
        use cua_driver_core::os_backend::{Input, Scroll};
        let Input {
            call,
            action,
            desktop,
            pid,
            window_id,
            element: resolved,
            point,
        } = input;
        let delivery = call.delivery;
        let Scroll {
            direction,
            by,
            amount,
        } = action;
        let cursor_id = resolve_cursor_key(&call);
        use cua_driver_contract::ScrollDirection;
        let button = match direction {
            ScrollDirection::Up => 4,
            ScrollDirection::Down => 5,
            ScrollDirection::Left => 6,
            ScrollDirection::Right => 7,
        };
        let direction = direction.as_str();
        if desktop {
            let (x, y) = point.expect("desktop scroll requires a point");
            let x = x.round() as i32;
            let y = y.round() as i32;

            let ticks = wheel_ticks(amount, by, crate::wayland::compositor::page_detents());
            let transport = if crate::wayland::is_wayland() {
                ActionTransport::LinuxWaylandVirtualPointer
            } else {
                ActionTransport::LinuxXTest
            };
            let space = desktop_input_space().await?;
            if call.named_cursor().is_some() {
                let (overlay_x, overlay_y) = space.to_layout(x, y);
                reveal_pointer_action_for(
                    &self.state,
                    &cursor_id,
                    f64::from(overlay_x),
                    f64::from(overlay_y),
                    false,
                );
            }
            spawn_blocking_bounded(
                "desktop scroll",
                foreground_budget(ticks as usize),
                move |req| {
                    crate::desktop::desktop().scroll_desktop(
                        req,
                        &space,
                        (x, y),
                        direction,
                        ticks,
                        amount,
                    )
                },
            )
            .await
            .map_err(Refusal::task)?
            .map_err(desktop_refusal)?;
            return Ok(DeliveryOutcome::untargeted(
                transport,
                format!("Scrolled desktop {direction} × {amount}."),
            ));
        }
        let token = prove_token_element(pid, &resolved, "scroll").await?;
        let xid_opt = window_id;
        let (pid, xid) = input_window(pid, xid_opt).await?;
        let seat = seat_input::route(delivery);
        let pixel_target = match point {
            Some((x, y)) if call.desktop_frame => {
                // Desktop-frame pixels (from get_desktop_state) against a named
                // window: map into the window-local frame the pipeline expects.
                let local = spawn_blocking(move || desktop_to_window_local(xid, x, y))
                    .await
                    .map_err(Refusal::task)?
                    .map_err(|error| desktop_frame_unmapped(xid, error))?;
                Some(local)
            }
            Some((x, y)) => {
                // Pixel targets use the latest screenshot's coordinate frame.
                // Apply the same buffer-to-window ratio as click/drag before
                // positioning either the agent cursor or the input device.
                // An unsupported native background delivery refuses first:
                // native Wayland may legitimately withhold the screenshot
                // (`surface_identity_unproven`) that the frame needs.
                if seat != Some(Background) {
                    admit_wayland_focused_input_background(delivery, true)?;
                }
                let ratio = screenshot_scale(&self.state, &call, pid, Some(xid))?;
                Some((x * ratio, y * ratio))
            }
            None => None,
        };
        if call.named_cursor().is_some() {
            let element = token.clone();
            let visual_target = spawn_blocking(move || {
                explicit_keyboard_cursor_target(pid, xid, element.as_ref(), pixel_target)
                    .or_else(|| keyboard_window_center(xid))
            })
            .await
            .ok()
            .flatten();
            if let Some((sx, sy)) = visual_target {
                OVERLAY.send(&cursor_id, OverlayCommand::PinAbove(xid));
                reveal_pointer_action_for(&self.state, &cursor_id, sx, sy, false);
            }
        }

        if let Some(element) = token.clone() {
            let idx = element.index;
            // WebKitGTK acknowledges the AT-SPI scroll action without moving
            // the DOM scroller. On native Wayland, use a real compositor wheel
            // event at the resolved element instead of reporting a silent
            // success. Other AX targets keep their semantic route before any
            // coordinate-based compositor fallback.
            if !(crate::wayland::is_wayland() && is_webkitgtk_embedder(pid)) {
                let ax_result = spawn_blocking(move || {
                    crate::atspi::scroll_token(pid, &element, direction, amount, by)
                })
                .await;
                match ax_result {
                    Ok(Ok(progress)) => return atspi_scroll(progress, delivery),
                    // The observed element is gone: nothing was scrolled.
                    Ok(Err(error)) => {
                        if let Some(stale) = stale_observed_element("scroll", idx, &error) {
                            return Err(stale);
                        }
                    }
                    Err(error) => {
                        return atspi_scroll(
                            crate::atspi::ScrollProgress {
                                acknowledged: 0,
                                complete: false,
                                detail: Some(error.to_string()),
                            },
                            delivery,
                        )
                    }
                }
            }
        }
        // The AT-SPI element route above is focus-free, as click's is; the
        // Chromium refusal guards only the raw pointer and wheel input below.
        if seat != Some(Background) {
            admit_chromium_background(pid, delivery)?;
        }
        // `by: "page"` is the documented 3-detent approximation, not an exact
        // viewport; large requests become several wheel packets.
        if let Some(route) = seat {
            if xid_opt.is_none() {
                return Err(seat_input::refusal(
                    route,
                    "an exact window_id or window-bound element token is required",
                ));
            }
            let element = token.clone();
            let locate = move || match element {
                Some(element) => resolve_element_local_coords(pid, &element, Some(xid))
                    .map(|(_, x, y)| Some((x, y))),
                None => Ok(pixel_target),
            };
            if route == Background {
                let scroll = move || agent_seat::Input::scroll(locate()?, direction, amount, by);
                return seat_input::send(&call, pid, xid, route, scroll).await;
            }
            let Ok(Ok(point)) = spawn_blocking(locate).await else {
                return Err(seat_input::refusal(
                    route,
                    "could not resolve exact element coordinates",
                ));
            };
            let input = agent_seat::Input::scroll(point, direction, amount, by)
                .map_err(|error| seat_input::refusal(route, error.to_string()))?;
            return seat_input::send(&call, pid, xid, route, move || Ok(input)).await;
        }

        if crate::wayland::is_inject_mode() {
            let Some((x, y)) = pixel_target else {
                return Err(background_unavailable_error(
                    BackgroundUnavailable::FocusedInputOnly,
                ));
            };
            spawn_blocking(move || {
                crate::wayland::inject_scroll(
                    crate::input::Request::default(),
                    pid,
                    x,
                    y,
                    direction,
                    amount as u32,
                )
            })
            .await
            .map_err(Refusal::task)??;
            return Ok(DeliveryOutcome::sent(
                ActionTransport::LinuxCuaCompositorInject,
                delivery,
                format!("Scrolled {direction} {amount} ticks (focus-free via cua-compositor)."),
            ));
        }

        if crate::wayland::is_wayland() {
            admit_wayland_focused_input_background(delivery, false)?;
            let local_point = match (pixel_target, token) {
                (None, Some(element)) => Some(element_point(pid, xid, element).await?),
                (point, _) => point,
            };
            let output_point = local_point
                .map(|(x, y)| {
                    crate::wayland::window_local_to_output(xid, x.round() as i32, y.round() as i32)
                })
                .transpose()
                .map_err(input_refusal)?;
            let ticks = wheel_ticks(amount, by, crate::wayland::compositor::page_detents());
            spawn_blocking_bounded("scroll", foreground_budget(ticks as usize), move |req| {
                crate::interaction::with_target_foreground(
                    req,
                    pid,
                    xid,
                    crate::interaction::session_policy().gesture,
                    |req| crate::wayland::scroll_at(req, xid, output_point, direction, ticks),
                )
            })
            .await
            .map_err(Refusal::task)??;
            return Ok(DeliveryOutcome::sent(
                ActionTransport::LinuxWaylandVirtualPointer,
                ActualDelivery::Foreground,
                format!("Scrolled {direction} {ticks} ticks (delivery_mode=foreground)."),
            ));
        }

        admit_webkit_background(pid, delivery)?;
        admit_synthetic_pointer_background(pid, delivery)?;

        // An element-addressed scroll must land over the element. The old
        // fallback used (0, 0) in the window, which can report success while
        // Chromium/GTK routes the wheel to the toplevel instead of the
        // requested scroll region.
        let local = match token {
            Some(element) => Some(element_point(pid, xid, element).await?),
            None => pixel_target,
        };
        let element_point = local.map(|local| {
            let screen = window_local_to_screen(xid, local.0, local.1).ok();
            (local, screen)
        });

        // X11 scroll buttons: 4=up, 5=down, 6=left, 7=right
        // Note: "page" scroll is still per-click on X11; send more ticks for page.
        let cursor_id_for_task = cursor_id.clone();
        let amount_u32 = amount as u32;
        let result = spawn_blocking_bounded(
            "scroll",
            foreground_budget(amount_u32 as usize),
            move |req| -> anyhow::Result<()> {
                if crate::wayland::is_wayland() {
                    return crate::interaction::with_target_foreground(
                        req,
                        pid,
                        xid,
                        crate::interaction::session_policy().gesture,
                        |req| crate::wayland::scroll(req, xid, direction, amount_u32),
                    );
                }
                // foreground: activate the window, then scroll, then restore — for
                // surfaces that only route wheel events to the active window.
                let x11_scroll = || -> anyhow::Result<()> {
                    // X11: synthetic Button4-7 XSendEvents are dropped by XInput2
                    // toolkits (GTK never scrolls). On a real Xorg host, drive a real
                    // wheel detent through the MPX uinput pointer over the window's
                    // center — libinput turns it into the XI2 smooth-scroll GTK reads —
                    // without stealing focus. Falls back to the legacy XSendEvent
                    // Button4-7 path on Xvfb / unsupported servers.
                    // Button → axis/sign: 4=up(+v) 5=down(-v) 6=left(-h) 7=right(+h).
                    if crate::input::real_pointer_input_available() {
                        let pointer_point = element_point
                            .and_then(|(_, screen)| screen)
                            .map(|(x, y)| (x as i32, y as i32))
                            .or_else(|| window_screen_center(xid).ok());
                        if let Some((cx, cy)) = pointer_point {
                            let horizontal = matches!(button, 6 | 7);
                            let ticks = match button {
                                4 | 7 => amount as i32,
                                _ => -(amount as i32), // 5 (down) and 6 (left)
                            };
                            match crate::input::send_virtual_pointer_scroll(
                                req,
                                &cursor_id_for_task,
                                &crate::input::VirtualPointerScroll {
                                    target_window: xid,
                                    x: cx,
                                    y: cy,
                                    horizontal,
                                    ticks,
                                },
                            ) {
                                Ok(()) => return Ok(()),
                                Err(error) if crate::input::is_uinput_unavailable(&error) => {
                                    return Err(error)
                                }
                                // GTK, Qt and VCL drop the synthetic Button4-7
                                // fallback: report the failed wheel instead of
                                // a scroll that moved nothing (#7369).
                                Err(error) if synthetic_pointer_is_dropped(pid) => {
                                    return Err(error.context(
                                        "the agent pointer's wheel was not delivered, and this \
                                         app drops synthetic wheel events",
                                    ))
                                }
                                Err(e) => tracing::warn!("MPX scroll fell back to XSendEvent: {e}"),
                            }
                        }
                    }
                    let (local_x, local_y) =
                        element_point.map(|(local, _)| local).unwrap_or((0.0, 0.0));
                    crate::input::send_click(
                        req,
                        xid,
                        local_x as i32,
                        local_y as i32,
                        amount,
                        button,
                    )
                };
                if delivery.is_foreground() {
                    let point = element_point
                        .and_then(|(_, screen)| screen)
                        .or_else(|| {
                            window_screen_center(xid)
                                .ok()
                                .map(|(x, y)| (x as f64, y as f64))
                        })
                        .ok_or_else(|| {
                            anyhow::anyhow!("could not resolve foreground scroll point")
                        })?;
                    crate::interaction::with_x11_foreground(
                        req,
                        xid,
                        crate::input::ForegroundOptions::pointer(),
                        crate::interaction::session_policy().gesture,
                        |req| {
                            crate::input::send_click_xtest_desktop(
                                req,
                                point.0 as i32,
                                point.1 as i32,
                                button,
                                amount,
                            )
                        },
                    )
                    .map(|(value, _report)| value)
                } else {
                    crate::input::focus_guard::guarded(req, Some(pid), x11_scroll).map(|((), _)| ())
                }
            },
        )
        .await;
        worked(result)?;
        // One transport for both modes: a background wheel does not say
        // whether it fell back to synthetic events.
        Ok(DeliveryOutcome::sent(
            ActionTransport::LinuxXTest,
            delivery,
            format!(
                "Sent {amount} wheel detent(s) {direction} (delivery_mode={}); the \
                 scroll position is not verified, so confirm it from fresh state.",
                delivery.label()
            ),
        ))
    }
}
