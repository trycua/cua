// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::MoveCursorInput;
use cua_driver_core::{
    action_record::{ActionExecutionRecord, ActionTransport},
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_projection,
};
use serde_json::{json, Value};
use std::sync::Arc;

use crate::routes::LinuxPointer as _;

use super::impl_::{
    foreground_budget, input_error_result, isolated_hyprland_background, named_session_cursor_key,
    resolve_cursor_key, reveal_pointer_action_for, screenshot_scale, spawn_blocking_bounded,
    spawn_isolated_hyprland, ToolState,
};

// ── move_cursor ───────────────────────────────────────────────────────────────

pub struct MoveCursorTool {
    pub(crate) state: Arc<ToolState>,
}

static MCURSOR_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CursorControlScope {
    Agent,
    Desktop,
}

fn cursor_control_scope(args: &Value) -> CursorControlScope {
    match args.get("scope").and_then(Value::as_str) {
        Some("desktop") => CursorControlScope::Desktop,
        _ => CursorControlScope::Agent,
    }
}

#[async_trait]
impl Tool for MoveCursorTool {
    fn def(&self) -> &ToolDef {
        MCURSOR_DEF.get_or_init(|| ToolDef {
            name: "move_cursor".into(),
            description: "Move the synthetic agent cursor without changing the user's pointer. With target {kind: \"window\", pid, window_id}, x/y are window screenshot pixels (as for click); the background app is also hovered through a pointer of Cua's own, so hover styles, hover-only controls and tooltips appear while the user's pointer stays put (on X11 a second XInput2 master pointer; on Hyprland Cua's input seat), and the result says whether the app saw the hover (hover_delivered). On X11 the call is atomic: it moves, waits dwell_ms and returns what the hover caused (tooltip text and pixels, popups, focus, changed region), so no later call depends on where a pointer was left; follow with get_window_state and act by element token. Wayland compositors other than Hyprland have no per-window hover: the result says hover_delivered=false with code hover_unavailable; On X11, scope=desktop with dwell_ms moves the user's real pointer, waits and returns the same observation (the only way to see a GTK3 tooltip). Without a target, x/y are screen coordinates for the overlay only. Only an explicit scope=desktop request moves the real OS pointer in get_desktop_state coordinates.".into(),
            input_schema: json!({"type":"object","required":["x","y"],"properties":{
                "x":{"type":"number","description":"Destination X. Window target: window screenshot pixels. No target: screen coordinates of the agent cursor overlay. Desktop scope: get_desktop_state screenshot pixels."},
                "y":{"type":"number","description":"Destination Y, in the same space as x."},
                "session": cua_driver_core::tool_schema::session_schema(),
                "cursor_id":{"type":"string","description":"Cursor instance to move. Default: 'default'."},
                "scope":{"type":"string","enum":["window","desktop"],"default":"window","description":"\"window\" (default) moves only the agent cursor overlay; \"desktop\" moves the real OS pointer."},
                "dwell_ms":{"type":"integer","minimum":50,"maximum":5000,"description":"X11 only (window target, or scope=desktop): how long to wait for the app to react (tooltips need about 500-700 ms) before the call reads the result. Default 900. The call returns as soon as a tooltip has appeared and painted."}
            },"additionalProperties":false}),
            read_only: false, destructive: false, idempotent: true, open_world: false,
        })
    }
    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        if cursor_control_scope(&args) == CursorControlScope::Desktop {
            let input = match parse_typed_projection::<MoveCursorInput>("move_cursor", &args) {
                Ok(input) => input,
                Err(result) => return result,
            };
            let (x, y) = (input.x, input.y);
            let xi = x.round() as i32;
            let yi = y.round() as i32;
            let wayland = crate::wayland::is_wayland();
            // X11 with dwell_ms: move the user's real pointer, wait, and return
            // what the hover caused (the only way to see a GTK3 tooltip).
            if !wayland {
                if let Some(dwell) = args.get("dwell_ms").and_then(Value::as_u64) {
                    return self.desktop_hover_x11(&args, (xi, yi), dwell).await;
                }
            }
            let result = spawn_blocking_bounded("move_cursor", foreground_budget(0), move || {
                // Only the Wayland routes read the input space.
                let space = if wayland {
                    crate::wayland::DesktopInputSpace::current()?
                } else {
                    crate::wayland::DesktopInputSpace::default()
                };
                crate::routes::routes().move_cursor_desktop(&space, (xi, yi))
            })
            .await;
            return match result {
                Ok(Ok(transport)) => {
                    ToolResult::text(format!("Moved the real desktop pointer to ({xi}, {yi})."))
                        .with_action_record(ActionExecutionRecord::cursor_move(transport, &args))
                }
                Ok(Err(error)) if crate::input::foreground::error_code(&error).is_some() => {
                    input_error_result(error)
                }
                Ok(Err(error)) => ToolResult::error(error.to_string()),
                Err(error) => ToolResult::error(format!("Task error: {error}")),
            };
        }
        if let (Some(pid), Some(xid)) = (args.opt_u64("pid"), args.opt_u64("window_id")) {
            let Ok(pid) = u32::try_from(pid) else {
                return ToolResult::error("move_cursor: pid out of range");
            };
            return self.move_over_window(&args, pid, xid).await;
        }
        let x = args.f64_or("x", 0.0);
        let y = args.f64_or("y", 0.0);
        let cursor_id = resolve_cursor_key(&args);
        crate::overlay::send_command_for(cursor_id.clone(), cursor_overlay::OverlayCommand::Unpin);
        // End pointing upper-left (45°) — matches Swift's
        // `AgentCursor.animateAndWait(endAngleDegrees: 45)` convention so the
        // overlay arrow settles to the natural macOS-style pose.
        // Use the acknowledged animation path so a first-ever move seeds and
        // displays the session cursor just as reliably as a coordinate click.
        reveal_pointer_action_for(&self.state, &cursor_id, x, y, false).await;
        ToolResult::text(format!(
            "Agent cursor '{cursor_id}' moved to ({x:.1}, {y:.1}); the user pointer was unchanged."
        ))
        .with_action_record(ActionExecutionRecord::cursor_move(
            ActionTransport::AgentCursorOverlay,
            &args,
        ))
    }
}

impl MoveCursorTool {
    /// `target: {kind: "window", pid, window_id}`: x/y are window screenshot
    /// pixels, as for `click`. Moves the agent cursor over that point and, on
    /// Hyprland, hovers the app there through the lane's agent seat (`HOVER`),
    /// which never touches the user's pointer, focus or stacking.
    async fn move_over_window(&self, args: &Value, pid: u32, xid: u64) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let (mut x, mut y) = match (args.require_f64("x"), args.require_f64("y")) {
            (Ok(x), Ok(y)) => (x, y),
            (Err(error), _) | (_, Err(error)) => return error,
        };
        let (shot_x, shot_y) = (x, y);
        match screenshot_scale(&self.state, args, pid, Some(xid)) {
            Ok(scale) => {
                x *= scale;
                y *= scale;
            }
            Err(refusal) => return refusal,
        }
        let screen = if crate::wayland::is_wayland() {
            let (lx, ly) = (x.round() as i32, y.round() as i32);
            match tokio::task::spawn_blocking(move || {
                crate::wayland::window_local_to_output(xid, lx, ly)
            })
            .await
            {
                Ok(Ok(aimed)) => Some((aimed.point.0 as f64, aimed.point.1 as f64)),
                Ok(Err(error)) => return input_error_result(error),
                Err(error) => return ToolResult::error(format!("Task error: {error}")),
            }
        } else {
            tokio::task::spawn_blocking(move || super::impl_::window_local_to_screen(xid, x, y))
                .await
                .ok()
                .and_then(Result::ok)
        };
        let cursor_id = resolve_cursor_key(args);
        crate::overlay::send_command_for(
            cursor_id.clone(),
            cursor_overlay::OverlayCommand::PinAbove(xid),
        );
        if let Some((sx, sy)) = screen {
            reveal_pointer_action_for(&self.state, &cursor_id, sx, sy, false).await;
        }
        let moved = format!(
            "Agent cursor '{cursor_id}' moved over window {xid} at ({shot_x:.0}, {shot_y:.0})"
        );
        let delivery = crate::input::delivery::DeliveryMode::from_args(args);
        if !crate::wayland::is_wayland() {
            if let Some((sx, sy)) = screen {
                return self
                    .hover_x11(args, pid, xid, (shot_x, shot_y), (sx, sy), &moved)
                    .await;
            }
        }
        if !isolated_hyprland_background(delivery) {
            return window_hover_result(&moved, args, HoverOutcome::Unavailable);
        }
        let owner = named_session_cursor_key(args);
        let action = crate::wayland::hyprland_input::Action::Hover { x, y };
        let (_cancellation, dispatch) = match spawn_isolated_hyprland(args, move |cancellation| {
            crate::wayland::hyprland_input::execute(owner, pid, xid, action, cancellation)
        }) {
            Ok(dispatch) => dispatch,
            Err(_) => return window_hover_result(&moved, args, HoverOutcome::Unavailable),
        };
        let outcome = match dispatch.await {
            Ok(Ok(reply)) if reply["ok"] == true => HoverOutcome::Delivered,
            Ok(Ok(_)) => HoverOutcome::Unavailable,
            Ok(Err(error)) => HoverOutcome::Unknown(error.to_string()),
            Err(error) => HoverOutcome::Unknown(error.to_string()),
        };
        window_hover_result(&moved, args, outcome)
    }

    /// `scope: "desktop"` with `dwell_ms` on X11: a real-pointer hover with the
    /// same atomic observation as the background hover.
    async fn desktop_hover_x11(&self, args: &Value, at: (i32, i32), dwell_ms: u64) -> ToolResult {
        let hover = crate::input::VirtualPointerHover {
            target_window: 0,
            x: at.0,
            y: at.1,
            dwell_ms: crate::input::clamp_hover_dwell(Some(dwell_ms)),
        };
        let budget = foreground_budget(0) + std::time::Duration::from_millis(hover.dwell_ms);
        let observed = spawn_blocking_bounded("move_cursor_hover", budget, move || {
            crate::input::send_real_pointer_hover(&hover)
        })
        .await;
        match observed {
            Ok(Ok(obs)) => {
                let moved = format!("Moved the real desktop pointer to ({}, {})", at.0, at.1);
                x11_hover_result(
                    &moved,
                    args,
                    (f64::from(at.0), f64::from(at.1)),
                    (f64::from(at.0), f64::from(at.1)),
                    &obs,
                    &[],
                )
            }
            Ok(Err(error)) => hover_error_result(error, "desktop hover"),
            Err(error) => ToolResult::error(format!("Task error: {error}")),
        }
    }

    /// X11: hover through a second XInput2 master pointer (background) or the
    /// user's real pointer (foreground), dwell, and return what it caused.
    #[allow(clippy::too_many_arguments)]
    async fn hover_x11(
        &self,
        args: &Value,
        pid: u32,
        xid: u64,
        shot: (f64, f64),
        screen: (f64, f64),
        moved: &str,
    ) -> ToolResult {
        let hover = crate::input::VirtualPointerHover {
            target_window: xid,
            x: screen.0.round() as i32,
            y: screen.1.round() as i32,
            dwell_ms: crate::input::clamp_hover_dwell(args.get("dwell_ms").and_then(Value::as_u64)),
        };
        let cursor_id = resolve_cursor_key(args);
        let dwell = hover.dwell_ms;
        let observed = spawn_blocking_bounded(
            "move_cursor_hover",
            foreground_budget(0) + std::time::Duration::from_millis(dwell),
            move || crate::input::send_virtual_pointer_hover(&cursor_id, &hover),
        )
        .await;
        let obs = match observed {
            Ok(Ok(obs)) => obs,
            Ok(Err(error)) => return hover_error_result(error, moved),
            Err(error) => return ToolResult::error(format!("Task error: {error}")),
        };
        // Tooltip text from the accessibility tree, when a popup appeared.
        let texts = if obs.popups.is_empty() {
            Vec::new()
        } else {
            tokio::task::spawn_blocking(move || crate::atspi::tooltip_texts(pid))
                .await
                .unwrap_or_default()
        };
        x11_hover_result(moved, args, shot, screen, &obs, &texts)
    }
}

#[derive(Debug, PartialEq)]
enum HoverOutcome {
    /// The app received pointer enter and motion on Cua's agent seat.
    Delivered,
    /// No background hover route on this desktop (not Hyprland with the
    /// Cua plugin, or a foreground request), or the route refused before
    /// sending anything.
    Unavailable,
    /// The route failed after it may have sent input.
    Unknown(String),
}

/// What to tell the agent after a window-target move. An app that saw no
/// hover must be named as such: the 6 Nov Omarchy run showed agents trusting
/// an overlay-only move and clicking without the hover the task needed.
fn window_hover_result(moved: &str, args: &Value, outcome: HoverOutcome) -> ToolResult {
    let delivered = match &outcome {
        HoverOutcome::Delivered => Some(true),
        HoverOutcome::Unavailable => Some(false),
        HoverOutcome::Unknown(_) => None,
    };
    let (text, transport) = match outcome {
        HoverOutcome::Delivered => (
            format!(
                "{moved}, and hovered the app there through Cua's own input seat; the user's \
                 pointer, focus and windows did not change. Hover styles, hover-only controls \
                 and tooltips react to it. Call get_window_state to see them."
            ),
            ActionTransport::LinuxHyprlandIsolatedInput,
        ),
        HoverOutcome::Unknown(error) => (
            format!(
                "{moved}. The background hover may or may not have reached the app ({error}); \
                 read the window again before relying on it."
            ),
            ActionTransport::LinuxHyprlandIsolatedInput,
        ),
        HoverOutcome::Unavailable => (
            format!("{moved}; the user's pointer did not move.{NO_HOVER_NOTE}"),
            ActionTransport::AgentCursorOverlay,
        ),
    };
    let structured = match delivered {
        Some(true) => json!({"ok": true, "hover_delivered": true}),
        Some(false) => json!({
            "ok": true,
            "hover_delivered": false,
            "code": "hover_unavailable",
            "hint": "No background hover route on this desktop: only the drawn agent cursor moved. Read hover-only controls with get_window_state and act by element token, or, on X11, move_cursor scope=desktop with dwell_ms (moves the user's pointer)."
        }),
        None => json!({"ok": true, "hover_delivered": null}),
    };
    ToolResult::text(text)
        .with_structured(structured)
        .with_action_record(ActionExecutionRecord::cursor_move(transport, args))
}

/// Refusals of the X11 hover keep the click route's codes: an occluded or
/// out-of-window point is refused before any input is sent.
fn hover_error_result(error: anyhow::Error, moved: &str) -> ToolResult {
    let mut result = super::impl_::linux_input_error(error);
    if let Some(structured) = result.structured_content.as_mut() {
        structured["hover_delivered"] = json!(false);
        structured["moved_overlay"] = json!(moved);
    } else {
        result = result.with_structured(json!({"hover_delivered": false, "code": "hover_failed"}));
    }
    result
}

/// What the agent reads after an X11 hover: one atomic observation, so no
/// later call has to assume where a pointer was left.
fn x11_hover_result(
    moved: &str,
    args: &Value,
    shot: (f64, f64),
    screen: (f64, f64),
    obs: &crate::input::HoverObservation,
    tooltip_text: &[String],
) -> ToolResult {
    use cua_driver_core::protocol::Content;
    let foreground = obs.hover_device_id.is_none();
    let popups: Vec<Value> = obs
        .popups
        .iter()
        .map(|hover| hover.popup.to_json())
        .collect();
    let real_pointer_moved_by_driver = foreground;
    let mut text = if foreground {
        format!(
            "{moved}; moved the user's REAL pointer there (scope desktop) and waited {} ms.",
            obs.dwelled_ms
        )
    } else {
        format!(
            "{moved}, and hovered the app there through Cua's own second pointer, then waited {} ms; \
             the user's pointer, focus and windows did not change.",
            obs.dwelled_ms
        )
    };
    if tooltip_text.is_empty() && obs.popups.is_empty() {
        text.push_str(" No tooltip or popup appeared.");
        if !foreground {
            text.push_str(
                " [code hover_tooltip_not_shown] Enter, leave and motion reached the app (hover \
                 styles and hover-only controls react), but GTK3 shows a tooltip only for the \
                 user's own pointer, so a hover tooltip cannot appear for this background \
                 pointer. To read a tooltip, repeat as move_cursor {scope:\"desktop\", x, y, dwell_ms} \
                 (desktop screenshot pixels): it moves the user's real pointer for dwell_ms \
                 and returns the tooltip's pixels.",
            );
        }
    } else if !tooltip_text.is_empty() {
        text.push_str(&format!(
            " Tooltip text: {}.",
            tooltip_text
                .iter()
                .map(|t| format!("\"{t}\""))
                .collect::<Vec<_>>()
                .join(", ")
        ));
    } else {
        text.push_str(&format!(
            " {} appeared (its pixels are attached).",
            obs.popups
                .iter()
                .map(|p| p.popup.describe())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if let Some(pct) = obs.effect.region_diff_pct {
        text.push_str(&format!(
            " {pct:.1}% of the pixels around the point changed."
        ));
        if obs.popups.is_empty() && tooltip_text.is_empty() && pct < 0.5 {
            text.push_str(" Nothing visible reacted; hover-only controls may need get_window_state to confirm.");
        }
    }
    text.push_str(
        " This pointer is not held for you: a later click or type call must carry its own target \
         (element_token or x/y); read hover-revealed controls with get_window_state now.",
    );
    let mut structured = json!({
        "ok": true,
        "hover_delivered": true,
        "path": obs.path,
        "hover_pointer": if foreground { Value::Null } else { json!(obs.hover_device_id) },
        "real_pointer_moved_by_driver": real_pointer_moved_by_driver,
        "user_pointer_before": obs.core_pointer_before.map(|p| json!([p.0, p.1])),
        "user_pointer_after": obs.core_pointer_after.map(|p| json!([p.0, p.1])),
        "dwell_ms": obs.dwelled_ms,
        "focus_unchanged": obs.effect.focus_unchanged,
        "region_changed_pct": obs.effect.region_diff_pct,
        "popups": popups,
        "tooltip_text": tooltip_text,
        "window_point": [shot.0.round() as i64, shot.1.round() as i64],
        "screen_point": [screen.0.round() as i64, screen.1.round() as i64],
    });
    if obs.effect.focus_unchanged {
        structured["focus_changed"] = json!(false);
    }
    let transport = if foreground {
        ActionTransport::LinuxXTest
    } else {
        ActionTransport::LinuxX11MpxUinput
    };
    let mut result = ToolResult::text(text).with_structured(structured);
    use base64::Engine as _;
    for popup in &obs.popups {
        if let Some(png) = &popup.png {
            result.content.push(Content::image_png(
                base64::engine::general_purpose::STANDARD.encode(png),
            ));
        }
    }
    result.with_action_record(ActionExecutionRecord::cursor_move(transport, args))
}

/// What a window-target move that delivered no hover means for the agent.
const NO_HOVER_NOTE: &str = " The app saw no hover: only the drawn agent cursor moved. To \
     reveal hover-only controls, read them with get_window_state and act on their element \
     tokens; for a web page use the browser tools. A desktop-scope move_cursor moves the user's \
     real pointer, so use it only when nobody is using this screen.";

#[cfg(test)]
mod x11_hover_result_tests {
    use super::x11_hover_result;
    use crate::input::{HoverObservation, HoverPopup, PopupWindow};
    use serde_json::json;

    fn observation(foreground: bool) -> HoverObservation {
        HoverObservation {
            popups: vec![HoverPopup {
                popup: PopupWindow {
                    window: 7,
                    x: 1,
                    y: 2,
                    width: 30,
                    height: 10,
                    title: String::new(),
                    pid: Some(5),
                },
                png: Some(vec![1, 2, 3]),
            }],
            dwelled_ms: 620,
            hover_device_id: (!foreground).then_some(14),
            path: if foreground {
                crate::input::REAL_HOVER_PATH
            } else {
                crate::input::MPX_HOVER_PATH
            },
            ..Default::default()
        }
    }

    fn text(result: &cua_driver_core::protocol::ToolResult) -> String {
        serde_json::to_string(&result.content).unwrap()
    }

    #[test]
    fn background_hover_reports_tooltip_text_and_never_the_users_pointer() {
        let args = json!({"pid": 1, "window_id": 9, "x": 10, "y": 20});
        let result = x11_hover_result(
            "moved",
            &args,
            (10.0, 20.0),
            (110.0, 220.0),
            &observation(false),
            &["AB-1234".to_owned()],
        );
        let text = text(&result);
        assert!(text.contains("Tooltip text: \\\"AB-1234"), "{text}");
        assert!(text.contains("did not change"), "{text}");
        assert!(text.contains("must carry its own target"), "{text}");
        assert!(!text.contains("REAL pointer"), "{text}");
        // The popup's pixels ride along as an image.
        assert!(text.contains("\"image\""), "{text}");
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["real_pointer_moved_by_driver"], false);
        assert_eq!(structured["path"], crate::input::MPX_HOVER_PATH);
    }

    #[test]
    fn foreground_hover_says_it_moved_the_real_pointer() {
        let args = json!({"pid": 1, "window_id": 9, "x": 10, "y": 20});
        let result = x11_hover_result(
            "moved",
            &args,
            (10.0, 20.0),
            (110.0, 220.0),
            &observation(true),
            &[],
        );
        assert!(text(&result).contains("REAL pointer"));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["real_pointer_moved_by_driver"], true);
    }
}

#[cfg(test)]
mod window_hover_result_tests {
    use super::{window_hover_result, HoverOutcome};
    use cua_driver_core::action_record::{ActionExecutionRecord, ActionTransport};
    use serde_json::json;

    fn text(outcome: HoverOutcome, transport: ActionTransport) -> String {
        let args = json!({"pid": 1, "window_id": 9, "x": 10, "y": 20});
        let result = window_hover_result("moved", &args, outcome);
        assert_eq!(
            result.action_record,
            Some(ActionExecutionRecord::cursor_move(transport, &args))
        );
        serde_json::to_string(&result.content).unwrap()
    }

    #[test]
    fn delivered_hover_names_its_route() {
        let text = text(
            HoverOutcome::Delivered,
            ActionTransport::LinuxHyprlandIsolatedInput,
        );
        assert!(text.contains("through Cua's own input seat"), "{text}");
    }

    #[test]
    fn an_overlay_only_move_says_the_app_saw_no_hover() {
        let text = text(
            HoverOutcome::Unavailable,
            ActionTransport::AgentCursorOverlay,
        );
        assert!(text.contains("saw no hover"), "{text}");
    }

    #[test]
    fn an_uncertain_dispatch_is_not_reported_as_no_hover() {
        let text = text(
            HoverOutcome::Unknown("timeout".into()),
            ActionTransport::LinuxHyprlandIsolatedInput,
        );
        assert!(text.contains("may or may not have reached"), "{text}");
        assert!(!text.contains("saw no hover"), "{text}");
    }
}

#[cfg(test)]
mod session_cursor_target_tests {
    use super::{cursor_control_scope, reveal_pointer_action_for, CursorControlScope, ToolState};
    use serde_json::json;

    #[test]
    fn real_pointer_control_requires_explicit_desktop_scope() {
        assert_eq!(cursor_control_scope(&json!({})), CursorControlScope::Agent);
        assert_eq!(
            cursor_control_scope(&json!({"scope": "window"})),
            CursorControlScope::Agent
        );
        assert_eq!(
            cursor_control_scope(&json!({"scope": "desktop"})),
            CursorControlScope::Desktop
        );
    }

    #[tokio::test]
    async fn pointer_position_survives_an_unavailable_overlay() {
        let state = ToolState::new();
        reveal_pointer_action_for(&state, "no-renderer", 123.0, 456.0, true).await;

        let cursor = state
            .cursor_registry
            .get("no-renderer")
            .expect("pointer action records its position independently of rendering");
        assert!(cursor.config.enabled, "input must revive its agent cursor");
        assert_eq!(cursor.x.zip(cursor.y), Some((123.0, 456.0)));
    }
}
