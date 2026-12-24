// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::protocol::ToolResult;
use serde_json::{json, Value};

use super::impl_::{
    desktop_frame_requested, desktop_frame_unmapped, desktop_input_space, desktop_to_window_local,
    explicit_keyboard_cursor_target, foreground_budget, foreground_hyprland_refusal,
    hyprland_foreground, hyprland_input_result, input_error_result, is_webkitgtk_embedder,
    isolated_hyprland_background, isolated_hyprland_refusal, isolated_hyprland_result,
    isolated_hyprland_task_error, keyboard_window_center, named_session_cursor_key,
    prove_token_element, resolve_cursor_key, resolve_element_local_coords,
    reveal_pointer_action_for, screenshot_scale, spawn_blocking_bounded, spawn_isolated_hyprland,
    stale_observed_element, synthetic_pointer_is_dropped, unavailable_chromium_background,
    unavailable_synthetic_pointer_background, unavailable_wayland_focused_input_background,
    unavailable_webkit_background, window_local_to_screen, window_screen_center,
};

/// Wheel detents for a compositor scroll: one per line. On niri a page is
/// the detent approximation the Hyprland route documents; other compositors
/// keep one detent per page, which no run has measured against.
fn wheel_ticks(amount: usize, by: cua_driver_contract::ScrollBy, niri: bool) -> u32 {
    let detents = match by {
        cua_driver_contract::ScrollBy::Page if niri => {
            amount * crate::wayland::hyprland_input::PAGE_WHEEL_DETENTS
        }
        _ => amount,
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
    assert_eq!(wheel_ticks(2, ScrollBy::Line, true), 2);
    assert_eq!(
        wheel_ticks(2, ScrollBy::Page, true),
        2 * crate::wayland::hyprland_input::PAGE_WHEEL_DETENTS as u32
    );
    // Sway, KWin and GNOME keep their earlier page scroll.
    assert_eq!(wheel_ticks(2, ScrollBy::Page, false), 2);
}

/// Pixel scroll shares click and drag's refusal order: an unsupported native
/// background delivery must report `background_unavailable` before the
/// screenshot frame is consulted, because native Wayland may legitimately
/// withhold the screenshot (`surface_identity_unproven`) that the frame needs.
fn coordinate_scroll_scale(
    native_refusal: Option<ToolResult>,
    resolve_scale: impl FnOnce() -> Result<f64, ToolResult>,
) -> Result<f64, ToolResult> {
    if let Some(refusal) = native_refusal {
        return Err(refusal);
    }
    resolve_scale()
}

async fn foreground_hyprland_scroll(
    args: &Value,
    pid: u32,
    xid: u64,
    actions: Vec<crate::wayland::hyprland_input::Action>,
) -> ToolResult {
    if !crate::wayland::hyprland_input::enabled() {
        return foreground_hyprland_refusal("production Hyprland input plugin is unavailable");
    }
    let owner = named_session_cursor_key(args);
    let (_cancellation, dispatch) = match spawn_isolated_hyprland(args, move |cancellation| {
        crate::wayland::hyprland_input::execute_foreground_scroll(
            owner,
            pid,
            xid,
            actions,
            cancellation,
        )
    }) {
        Ok(dispatch) => dispatch,
        Err(_) => return foreground_hyprland_refusal("authenticated admitted lifecycle required"),
    };
    hyprland_input_result(
        match dispatch.await {
            Ok(result) => result,
            Err(error) => Err(crate::wayland::hyprland_input::unknown_dispatch(
                error.into(),
                0,
            )),
        },
        true,
    )
}

#[cfg(test)]
#[test]
fn coordinate_scroll_keeps_wayland_background_refusal_ahead_of_screenshot_context() {
    use std::sync::atomic::{AtomicBool, Ordering};

    let resolved = AtomicBool::new(false);
    let native_refusal = crate::input::delivery::background_unavailable_error(
        crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
    );
    let result = coordinate_scroll_scale(Some(native_refusal), || {
        resolved.store(true, Ordering::SeqCst);
        Err(ToolResult::error(
            "screenshot context must not be consulted",
        ))
    })
    .expect_err("unsupported Wayland background delivery must refuse pixel scroll");

    assert_eq!(
        result.structured_content.as_ref().unwrap()["code"],
        "background_unavailable"
    );
    assert!(
        !resolved.load(Ordering::SeqCst),
        "scroll snapshot context must not be consulted before the native refusal"
    );
    assert_eq!(coordinate_scroll_scale(None, || Ok(1.5)).unwrap(), 1.5);

    let source = include_str!("scroll.rs");
    let invoke = source
        .rsplit_once("pub(super) async fn deliver_scroll(")
        .unwrap()
        .1;
    let (before_scale, _) = invoke
        .split_once("coordinate_scroll_scale(native_refusal")
        .expect("pixel scroll must resolve its frame through the refusal-first helper");
    assert!(
        before_scale.contains("unavailable_wayland_focused_input_background(delivery, true)"),
        "pixel scroll must compute the native Wayland refusal before its frame"
    );
    assert!(
        !before_scale.contains("screenshot_scale("),
        "pixel scroll must not consult the screenshot frame before the native refusal"
    );
}

fn atspi_scroll_result(progress: crate::atspi::ScrollProgress, foreground: bool) -> ToolResult {
    use cua_driver_core::action_record::{
        ActionEffect, ActionExecutionRecord, ActionTransport, ActualDelivery, RequestedDelivery,
    };
    let effect = if !progress.complete && progress.acknowledged > 0 {
        ActionEffect::Partial
    } else {
        ActionEffect::Unverifiable
    };
    let mut record = ActionExecutionRecord::builder(
        effect,
        ActionTransport::LinuxAtSpiAction,
        if foreground {
            RequestedDelivery::Foreground
        } else {
            RequestedDelivery::Background
        },
    )
    .actual_delivery(if !progress.complete {
        ActualDelivery::Unknown
    } else if foreground {
        ActualDelivery::Foreground
    } else {
        ActualDelivery::Background
    });
    if progress.acknowledged > 0 {
        record = record.delivered_count(progress.acknowledged);
    }
    let text = if progress.complete {
        format!(
            "AT-SPI acknowledged {} scroll action(s); effect remains unverified.",
            progress.acknowledged
        )
    } else {
        format!("AT-SPI scroll stopped after {} acknowledged action(s): {}. Refresh state before another action.", progress.acknowledged, progress.detail.as_deref().unwrap_or("unknown outcome"))
    };
    let record = record
        .detail(text.clone())
        .build()
        .expect("AT-SPI scroll preserves acknowledged progress");
    let public = serde_json::to_value(record.public_result().unwrap()).unwrap();
    let result = if progress.complete {
        ToolResult::text(text)
    } else {
        ToolResult::error(text)
    };
    result.with_structured(public).with_action_record(record)
}

#[test]
fn atspi_scroll_outcomes_preserve_uncertainty_and_acknowledged_count() {
    use cua_driver_core::action_record::ActionEffect;
    for (complete, acknowledged, effect) in [
        (false, 0, ActionEffect::Unverifiable),
        (false, 1, ActionEffect::Partial),
        (true, 2, ActionEffect::Unverifiable),
    ] {
        let result = atspi_scroll_result(
            crate::atspi::ScrollProgress {
                acknowledged,
                complete,
                detail: None,
            },
            false,
        );
        let record = result.action_record.unwrap();
        assert_eq!(record.effect, effect);
        let public = serde_json::to_value(record.public_result().unwrap()).unwrap();
        assert_eq!(
            public["delivery"]["mode"],
            if complete { "background" } else { "unknown" }
        );
        assert_eq!(
            public["delivery"]["delivered_count"],
            if acknowledged == 0 {
                Value::Null
            } else {
                json!(acknowledged)
            }
        );
    }
}

impl super::backend::Native {
    pub(super) async fn deliver_scroll(
        &self,
        input: cua_driver_core::os_backend::Input<Self, cua_driver_core::os_backend::Scroll>,
    ) -> ToolResult {
        use cua_driver_core::os_backend::{Input, Scroll};
        let Input {
            args,
            action,
            desktop,
            pid,
            window_id,
            element: resolved,
            point,
            delivery,
        } = input;
        let Scroll {
            direction,
            by,
            amount,
        } = action;
        let cursor_id = resolve_cursor_key(&args);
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

            let ticks = wheel_ticks(amount, by, crate::wayland::niri::is_session());
            let wayland = crate::wayland::is_wayland();
            let path = if wayland { "wayland_desktop" } else { "xtest" };
            let space = match desktop_input_space().await {
                Ok(space) => space,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            if named_session_cursor_key(&args).is_some() {
                let (overlay_x, overlay_y) = space.to_layout(x, y);
                reveal_pointer_action_for(
                    &self.state,
                    &cursor_id,
                    f64::from(overlay_x),
                    f64::from(overlay_y),
                    false,
                )
                .await;
            }
            let result = spawn_blocking_bounded(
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
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!("Scrolled desktop {direction} × {amount}."))
                    .with_structured(
                        json!({"scope":"desktop","path":path,"effect":"unverifiable"}),
                    ),
                Ok(Err(error)) if crate::input::foreground::error_code(&error).is_some() => {
                    input_error_result(error)
                }
                Ok(Err(error)) => ToolResult::error(error.to_string()),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }
        let token = match prove_token_element(pid, &resolved, "scroll").await {
            Ok(token) => token,
            Err(refusal) => return refusal,
        };
        let xid_opt = window_id;
        let (pid, xid) = match super::impl_::input_window(pid, xid_opt).await {
            Ok(target) => target,
            Err(error) => return error,
        };
        let isolated_background = isolated_hyprland_background(delivery);
        let pixel_target = match point {
            Some((x, y)) if desktop_frame_requested(&args) => {
                // Desktop-frame pixels (from get_desktop_state) against a named
                // window: map into the window-local frame the pipeline expects.
                match cua_driver_core::desktop_state::spawn_blocking(move || {
                    desktop_to_window_local(xid, x, y)
                })
                .await
                {
                    Ok(Ok(local)) => Some(local),
                    Ok(Err(e)) => return desktop_frame_unmapped(xid, e),
                    Err(e) => return ToolResult::error(format!("Task error: {e}")),
                }
            }
            Some((x, y)) => {
                // Pixel targets use the latest screenshot's coordinate frame.
                // Apply the same buffer-to-window ratio as click/drag before
                // positioning either the agent cursor or the input device.
                // An unsupported native background delivery refuses first.
                let native_refusal = (!isolated_background)
                    .then(|| unavailable_wayland_focused_input_background(delivery, true))
                    .flatten();
                let ratio = match coordinate_scroll_scale(native_refusal, || {
                    screenshot_scale(&self.state, &args, pid, Some(xid))
                }) {
                    Ok(ratio) => ratio,
                    Err(refusal) => return refusal,
                };
                Some((x * ratio, y * ratio))
            }
            None => None,
        };
        if named_session_cursor_key(&args).is_some() {
            let element = token.clone();
            let visual_target = cua_driver_core::desktop_state::spawn_blocking(move || {
                explicit_keyboard_cursor_target(pid, xid, element.as_ref(), pixel_target)
                    .or_else(|| keyboard_window_center(xid))
            })
            .await
            .ok()
            .flatten();
            if let Some((sx, sy)) = visual_target {
                crate::overlay::send_command_for(
                    cursor_id.clone(),
                    cursor_overlay::OverlayCommand::PinAbove(xid),
                );
                reveal_pointer_action_for(&self.state, &cursor_id, sx, sy, false).await;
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
                let ax_result = cua_driver_core::desktop_state::spawn_blocking(move || {
                    crate::atspi::scroll_token(pid, &element, direction, amount, by)
                })
                .await;
                if let Ok(Err(error)) = &ax_result {
                    // The observed element is gone: nothing was scrolled.
                    if let Some(stale) = stale_observed_element("scroll", idx, error) {
                        return stale;
                    }
                }
                match ax_result {
                    Ok(Ok(progress)) => {
                        return atspi_scroll_result(progress, delivery.is_foreground())
                    }
                    Err(error) => {
                        return atspi_scroll_result(
                            crate::atspi::ScrollProgress {
                                acknowledged: 0,
                                complete: false,
                                detail: Some(error.to_string()),
                            },
                            delivery.is_foreground(),
                        )
                    }
                    Ok(Err(_)) => {}
                }
            }
        }
        // The AT-SPI element route above is focus-free, as click's is; the
        // Chromium refusal guards only the raw pointer and wheel input below.
        if !isolated_background {
            if let Some(refusal) = unavailable_chromium_background(pid, delivery) {
                return refusal;
            }
        }
        if hyprland_foreground(delivery) {
            if xid_opt.is_none() {
                return foreground_hyprland_refusal(
                    "an exact window_id or window-bound element token is required",
                );
            }
            let point = if let Some(element) = token.clone() {
                match cua_driver_core::desktop_state::spawn_blocking(move || {
                    resolve_element_local_coords(pid, &element, Some(xid))
                })
                .await
                {
                    Ok(Ok((_, x, y))) => Some((x, y)),
                    _ => {
                        return foreground_hyprland_refusal(
                            "could not resolve exact element coordinates",
                        )
                    }
                }
            } else {
                pixel_target
            };
            // `by: "page"` is the documented 3-detent approximation, not an
            // exact viewport; large requests become several wheel packets.
            let actions = match crate::wayland::hyprland_input::scroll_actions(
                point, direction, amount, by,
            ) {
                Ok(actions) => actions,
                Err(error) => return foreground_hyprland_refusal(error.to_string()),
            };
            return foreground_hyprland_scroll(&args, pid, xid, actions).await;
        }
        if isolated_background {
            if xid_opt.is_none() {
                return isolated_hyprland_refusal(
                    "an exact window_id or window-bound element token is required",
                );
            }
            let owner = named_session_cursor_key(&args);
            let element = token.clone();
            let (_cancellation, dispatch) =
                match spawn_isolated_hyprland(&args, move |cancellation| {
                    let point = if let Some(element) = &element {
                        let (_, x, y) = resolve_element_local_coords(pid, element, Some(xid))?;
                        Some((x, y))
                    } else {
                        pixel_target
                    };
                    let actions = crate::wayland::hyprland_input::scroll_actions(
                        point, direction, amount, by,
                    )?;
                    crate::wayland::hyprland_input::execute_scroll(
                        owner,
                        pid,
                        xid,
                        actions,
                        cancellation,
                    )
                }) {
                    Ok(dispatch) => dispatch,
                    Err(refusal) => return refusal,
                };
            return match dispatch.await {
                Ok(result) => isolated_hyprland_result(result),
                Err(error) => isolated_hyprland_task_error(error, false),
            };
        }

        if crate::wayland::is_inject_mode() {
            let Some((x, y)) = pixel_target else {
                return crate::input::delivery::background_unavailable_error(
                    crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                );
            };
            let result = cua_driver_core::desktop_state::spawn_blocking(move || {
                crate::wayland::inject_scroll(
                    crate::input::Request::default(),
                    pid,
                    x,
                    y,
                    direction,
                    amount as u32,
                )
            })
            .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Scrolled {direction} {amount} ticks (focus-free via cua-compositor)."
                ))
                .with_structured(json!({
                    "verified": false,
                    "delivery_mode": if delivery.is_foreground() { "foreground" } else { "background" },
                    "route": "cua_compositor_inject"
                })),
                Ok(Err(error)) => ToolResult::error(error.to_string()),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }

        if crate::wayland::is_wayland() {
            if let Some(refusal) = unavailable_wayland_focused_input_background(delivery, false) {
                return refusal;
            }
            let local_point = match (pixel_target, token.clone()) {
                (Some(point), _) => Some(point),
                (None, Some(element)) => {
                    let idx = element.index;
                    match cua_driver_core::desktop_state::spawn_blocking(move || {
                        resolve_element_local_coords(pid, &element, Some(xid))
                    })
                    .await
                    {
                        Ok(Ok((_resolved_xid, x, y))) => Some((x, y)),
                        Ok(Err(error)) => {
                            return ToolResult::error(format!(
                                "Could not resolve scroll element [{idx}] coordinates: {error}"
                            ))
                        }
                        Err(error) => {
                            return ToolResult::error(format!(
                                "Scroll element coordinate task failed: {error}"
                            ))
                        }
                    }
                }
                (None, None) => None,
            };
            let output_point = match local_point
                .map(|(x, y)| {
                    crate::wayland::window_local_to_output(xid, x.round() as i32, y.round() as i32)
                })
                .transpose()
            {
                Ok(point) => point,
                Err(error) => return input_error_result(error),
            };
            let ticks = wheel_ticks(amount, by, crate::wayland::niri::is_session());
            let result =
                spawn_blocking_bounded("scroll", foreground_budget(ticks as usize), move |req| {
                    crate::interaction::with_target_foreground(
                        req,
                        pid,
                        xid,
                        crate::interaction::session_policy().gesture,
                        |req| crate::wayland::scroll_at(req, xid, output_point, direction, ticks),
                    )
                })
                .await;
            return match result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Scrolled {direction} {ticks} ticks (delivery_mode=foreground)."
                ))
                .with_structured(json!({ "verified": false, "delivery_mode": "foreground" })),
                Ok(Err(error)) => ToolResult::error(error.to_string()),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }

        if let Some(refusal) = unavailable_webkit_background(pid, delivery) {
            return refusal;
        }
        if let Some(refusal) = unavailable_synthetic_pointer_background(pid, delivery) {
            return refusal;
        }

        // An element-addressed scroll must land over the element. The old
        // fallback used (0, 0) in the window, which can report success while
        // Chromium/GTK routes the wheel to the toplevel instead of the
        // requested scroll region.
        let element_point = match token {
            Some(element) => {
                let idx = element.index;
                match cua_driver_core::desktop_state::spawn_blocking(move || {
                    resolve_element_local_coords(pid, &element, Some(xid))
                })
                .await
                {
                    Ok(Ok((_resolved_xid, local_x, local_y))) => {
                        let screen = window_local_to_screen(xid, local_x, local_y).ok();
                        Some(((local_x, local_y), screen))
                    }
                    Ok(Err(e)) => {
                        return ToolResult::error(format!(
                            "Could not resolve scroll element [{idx}] coordinates: {e}"
                        ))
                    }
                    Err(e) => {
                        return ToolResult::error(format!(
                            "Scroll element coordinate task failed: {e}"
                        ))
                    }
                }
            }
            None => pixel_target.map(|local| {
                let screen = window_local_to_screen(xid, local.0, local.1).ok();
                (local, screen)
            }),
        };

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
        let mode_label = if delivery.is_foreground() {
            "foreground"
        } else {
            "background"
        };
        match result {
            Ok(Ok(())) => ToolResult::text(format!(
                "Sent {amount} wheel detent(s) {direction} (delivery_mode={mode_label}); the \
                 scroll position is not verified, so confirm it from fresh state."
            ))
            .with_structured(json!({
                "verified": false,
                "effect": "unverifiable",
                "delivery_mode": mode_label,
            })),
            Ok(Err(e)) => input_error_result(e),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}
