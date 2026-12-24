// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::desktop_state::spawn_blocking;
use cua_driver_core::protocol::ToolResult;
use serde_json::json;

#[cfg(test)]
use super::impl_::ToolState;
use super::impl_::{
    bitmap_to_screen, overlay_glide_to, pin_overlay_above, resolve_cursor_key, screenshot_scale,
};

async fn track_overlay_drag(
    key: String,
    from: (f64, f64),
    to: (f64, f64),
    duration_ms: u64,
    steps: usize,
) {
    if key.is_empty() || !crate::overlay::is_enabled(&key) {
        return;
    }
    crate::overlay::send_command(
        key.clone(),
        cursor_overlay::OverlayCommand::SetPressed(true),
    );
    let steps = steps.max(1);
    let step_delay = std::time::Duration::from_millis(duration_ms / steps as u64);
    for index in 0..=steps {
        let t = index as f64 / steps as f64;
        let x = from.0 + (to.0 - from.0) * t;
        let y = from.1 + (to.1 - from.1) * t;
        crate::overlay::send_command(key.clone(), cursor_overlay::track_pointer_command(x, y));
        if index < steps && !step_delay.is_zero() {
            tokio::time::sleep(step_delay).await;
        }
    }
    crate::overlay::send_command(key, cursor_overlay::OverlayCommand::SetPressed(false));
}

impl super::backend::Native {
    pub(super) async fn deliver_drag(&self, drag: cua_driver_core::os_backend::Drag) -> ToolResult {
        let cua_driver_core::os_backend::Drag {
            args,
            pid,
            window_id,
            points,
            button: button_str,
            modifiers,
            duration_ms,
            steps,
            delivery,
        } = drag;
        let [(from_x, from_y), (to_x, to_y)] = points;
        use crate::input::delivery::{DeliveryMode, EventKind};
        let cursor_key = resolve_cursor_key(&args);
        let button = button_str;
        let Some(pid) = pid else {
            let (from_x, from_y, to_x, to_y) =
                (from_x as i32, from_y as i32, to_x as i32, to_y as i32);
            let hwnd = match crate::input::mouse::window_root_at_point(from_x, from_y) {
                Ok(hwnd) => hwnd,
                Err(error) => return ToolResult::error(error.to_string()),
            };
            let native_drag = spawn_blocking(move || {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::mouse::send_drag_synthesized(
                    hwnd,
                    from_x,
                    from_y,
                    to_x,
                    to_y,
                    duration_ms,
                    steps,
                    &button,
                    &modifier_refs,
                )
            });
            let visual_drag = track_overlay_drag(
                cursor_key.clone(),
                (f64::from(from_x), f64::from(from_y)),
                (f64::from(to_x), f64::from(to_y)),
                duration_ms,
                steps,
            );
            let (native_drag, ()) = tokio::join!(native_drag, visual_drag);
            return match native_drag {
                Ok(Ok(())) => ToolResult::text(format!(
                    "Dragged from ({from_x}, {from_y}) to ({to_x}, {to_y}) (scope:desktop)."
                ))
                .with_structured(json!({
                    "scope": "desktop", "path": "SendInput",
                    "from": {"x": from_x, "y": from_y}, "to": {"x": to_x, "y": to_y},
                    "effect": "unverifiable"
                })),
                Ok(Err(error)) => ToolResult::error(error.to_string()),
                Err(error) => ToolResult::error(format!("desktop drag task failed: {error}")),
            };
        };
        if !modifiers.is_empty() && delivery != DeliveryMode::Foreground {
            return ToolResult::error(
                "drag modifiers require delivery_mode:\"foreground\" on Windows; posted \
                 messages and pen injection cannot carry live modifier-key state",
            )
            .with_structured(json!({
                "code": "background_unavailable",
                "effect": "refused",
                "escalation": {
                    "recommended": "foreground",
                    "reason": "Windows modifier drags require SendInput so the target observes live modifier state"
                }
            }));
        }

        let ratio = match screenshot_scale(&self.state, &args, pid, window_id) {
            Ok(scale) => scale,
            Err(refusal) => return refusal,
        };
        let [(from_x, from_y), (to_x, to_y)] =
            cua_driver_core::os_backend::scale_points(points, ratio);
        let hwnd = match super::impl_::input_window(pid, window_id).await {
            Ok(hwnd) => hwnd,
            Err(error) => return error,
        };
        // Compute screen-coord endpoints. Same correction as the click
        // tools — bitmap pixels are anchored to the DWM-frame top-left,
        // not the client area top-left (see `bitmap_to_screen` doc).
        let (sx_from, sy_from) = bitmap_to_screen(hwnd, from_x as i32, from_y as i32);
        let (sx_to, sy_to) = bitmap_to_screen(hwnd, to_x as i32, to_y as i32);

        // delivery_mode:"background" on WinUI3: a pointer drag can't both land and
        // hold the contract — the content island only consumes real
        // system-queue pointer input (which the pen/touch injector delivers but
        // at the cost of click-activating the frame: 8/8 foreground steals) and
        // ignores posted WM_* drag messages; UIA has no drag analogue. Return
        // the structured error so the caller retries with delivery_mode:foreground
        // (a WinUI3 Slider can also be set with the set_value tool, which uses
        // UIA RangeValuePattern and holds the contract).
        // The refusal names the drag's own event kind (mouse_move), not the
        // click kind the shared click/double-click gate reports.
        if delivery.is_background() {
            let is_winui3 =
                spawn_blocking(move || crate::input::delivery::is_winui3_target_window(hwnd))
                    .await
                    .unwrap_or(false);
            if is_winui3 {
                return crate::input::delivery::background_unavailable_error(
                    hwnd,
                    EventKind::MouseMove,
                );
            }
        }

        // delivery_mode:"background" — if a PostMessage drag would silently drop
        // (Chromium/WPF/GTK canvas content reads mouse from the system input
        // queue, not the per-window queue), fall back to coordinate-routed
        // synthetic-pen drag injection instead of refusing. No foreground swap,
        // no cursor move; the target is held non-activatable + cloaked for the
        // stroke (mirrors the click pen path).
        if delivery.is_background()
            && crate::input::delivery::would_be_silently_dropped(hwnd, EventKind::MouseMove)
        {
            let target = hwnd;
            let btn = button.clone();
            pin_overlay_above(&cursor_key, hwnd);
            overlay_glide_to(&cursor_key, sx_from as f64, sy_from as f64).await;
            if let Some(refusal) = super::impl_::refuse_blocked_window(pid, hwnd, None, "drag") {
                return refusal;
            }
            crate::overlay::send_command(
                cursor_key.clone(),
                cursor_overlay::OverlayCommand::ClickPulse {
                    x: sx_from as f64,
                    y: sy_from as f64,
                },
            );
            let inj = spawn_blocking(move || {
                crate::input::inject::inject_drag_screen(
                    target,
                    sx_from,
                    sy_from,
                    sx_to,
                    sy_to,
                    steps.max(8),
                    &btn,
                )
            });
            let visual_drag = track_overlay_drag(
                cursor_key.clone(),
                (f64::from(sx_from), f64::from(sy_from)),
                (f64::from(sx_to), f64::from(sy_to)),
                duration_ms,
                steps,
            );
            let (inj, ()) = tokio::join!(inj, visual_drag);
            return match inj {
                Ok(Ok(())) => ToolResult::text(format!(
                    "✅ Sent drag via synthetic-pen injection on pid {pid} \
                         from screen ({sx_from},{sy_from}) → ({sx_to},{sy_to}) \
                         (delivery_mode:background, PostMessage would have been dropped)."
                )),
                Ok(Err(e)) => crate::input::delivery::background_injection_error(
                    hwnd,
                    EventKind::MouseMove,
                    &e,
                ),
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }
        // delivery_mode:"foreground" — SendInput-based drag. Required for WPF
        // Slider thumbs (and any framework that polls GetKeyState during
        // its drag handler — PostMessage doesn't update per-thread input
        // state, so those targets see a button-up world during the drag
        // and never start tracking). Like the foreground click, it activates
        // the target and refuses rather than drag in a window that covers it.
        if delivery == DeliveryMode::Foreground {
            let btn_fg = button.clone();
            pin_overlay_above(&cursor_key, hwnd);
            let send_result = spawn_blocking(move || {
                let modifier_refs: Vec<&str> = modifiers.iter().map(String::as_str).collect();
                crate::input::mouse::send_drag_synthesized_active(
                    hwnd,
                    sx_from,
                    sy_from,
                    sx_to,
                    sy_to,
                    duration_ms,
                    steps,
                    &btn_fg,
                    &modifier_refs,
                )
            });
            let visual_drag = track_overlay_drag(
                cursor_key.clone(),
                (f64::from(sx_from), f64::from(sy_from)),
                (f64::from(sx_to), f64::from(sy_to)),
                duration_ms,
                steps,
            );
            let (send_result, ()) = tokio::join!(send_result, visual_drag);
            let button_suffix = if button == "left" {
                String::new()
            } else {
                format!(" ({} button)", button)
            };
            return match send_result {
                Ok(Ok(())) => ToolResult::text(format!(
                    "✅ Sent drag{button_suffix} via SendInput on pid {pid} \
                     from screen ({sx_from},{sy_from}) → ({sx_to},{sy_to}) \
                     in {duration_ms}ms / {steps} steps (delivery_mode:foreground)."
                )),
                Ok(Err(e)) => {
                    let message = e.to_string();
                    if message.starts_with("foreground_unavailable:") {
                        // Nothing was sent; give callers the structured code
                        // and its recovery hint rather than bare text.
                        ToolResult::error(message).with_structured(json!({
                            "code": "foreground_unavailable",
                            "effect": "refused",
                            "pid": pid,
                            "window_id": hwnd,
                        }))
                    } else {
                        ToolResult::error(message)
                    }
                }
                Err(e) => ToolResult::error(format!("Task error: {e}")),
            };
        }

        // Background posted-message drags cannot move or resize a top-level
        // window: a caption/border drag is handled by the OS's interactive
        // move/resize modal loop, which only real pointer input can drive —
        // the posted WM_MOUSEMOVE stream is discarded and the "success" is a
        // verified no-op. Hit-test the start point and refuse with the
        // structured background_unavailable error so callers escalate to
        // delivery_mode:"foreground" per the documented ladder instead of
        // trusting a drag that did nothing.
        let nc_hit = spawn_blocking(move || {
            crate::input::mouse::non_client_move_resize_hit(hwnd, sx_from, sy_from)
        })
        .await
        .ok()
        .flatten();
        if let Some(region) = nc_hit {
            return crate::input::delivery::background_unavailable_error_with_cause(
                hwnd,
                EventKind::MouseMove,
                format!(
                    "the drag starts on the window's {region} (WM_NCHITTEST), and moving \
                     or resizing a top-level window requires the OS interactive \
                     move/resize loop, which posted mouse messages cannot drive. \
                     Re-issue the same drag with delivery_mode:\"foreground\"."
                ),
            );
        }

        // Pin the agent-cursor overlay above the drag target so the synthetic
        // cursor stays sandwiched at z+1 of the dragged window for the full
        // path. Drag stays within a single HWND, so one pin at the start is
        // sufficient — the 80 ms z-order tick keeps it asserted thereafter.
        pin_overlay_above(&cursor_key, hwnd);

        // Move the agent cursor to the drag-start, show the press state, and
        // track the same interpolated step count and duration while the
        // posted-message drag runs.
        overlay_glide_to(&cursor_key, sx_from as f64, sy_from as f64).await;
        if let Some(refusal) = super::impl_::refuse_blocked_window(pid, hwnd, None, "drag") {
            return refusal;
        }
        crate::overlay::send_command(
            cursor_key.clone(),
            cursor_overlay::OverlayCommand::ClickPulse {
                x: sx_from as f64,
                y: sy_from as f64,
            },
        );

        let button_c = button.clone();
        let result = spawn_blocking(move || {
            // Screen-coord, deepest-child variant: routes the gesture to the
            // child control under the start point (e.g. a WinForms Panel),
            // not the top-level frame that would ignore it.
            crate::input::mouse::post_drag_screen(
                hwnd,
                sx_from,
                sy_from,
                sx_to,
                sy_to,
                duration_ms,
                steps,
                &button_c,
            )
        });
        let visual_drag = track_overlay_drag(
            cursor_key.clone(),
            (f64::from(sx_from), f64::from(sy_from)),
            (f64::from(sx_to), f64::from(sy_to)),
            duration_ms,
            steps,
        );
        let (result, ()) = tokio::join!(result, visual_drag);

        match result {
            Ok(Ok(())) => {
                // Match Swift's text format verbatim.
                let button_suffix = if button == "left" {
                    String::new()
                } else {
                    format!(" ({} button)", button)
                };
                ToolResult::text(format!(
                    "✅ Posted drag{button_suffix} to pid {pid} \
                     from window-pixel ({}, {}) → ({}, {}), \
                     screen ({sx_from}, {sy_from}) → ({sx_to}, {sy_to}) \
                     in {duration_ms}ms / {steps} steps.",
                    from_x as i32, from_y as i32, to_x as i32, to_y as i32,
                ))
            }
            Ok(Err(e)) => ToolResult::error(e.to_string()),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

#[cfg(test)]
mod drag_modifier_tests {
    use cua_driver_core::tool::Tool;
    use serde_json::json;

    // A background drag posts mouse messages or injects pen input, neither of
    // which carries live modifier-key state. The refusal comes before any window
    // lookup or input, so an unknown pid never reaches the OS.
    #[tokio::test]
    async fn background_drag_with_modifiers_is_refused_before_input() {
        let tool = super::ToolState::new(None).tool(cua_driver_core::os_backend::Operation::Drag);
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
