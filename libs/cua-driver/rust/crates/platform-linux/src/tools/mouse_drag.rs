// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::ArgsExt as _,
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{
    clear_mouse_hold_after_release, coordinate_frame_schema, desktop_frame_requested,
    desktop_frame_unmapped, desktop_to_window_local, drag_steps, foreground_budget,
    held_target_mismatch, input_error_result, mouse_button_name, mouse_hold_json,
    overlay_glide_to_for, overlay_move_to_target_for, overlay_snap_to_for, parse_mouse_button,
    press_and_record_x11_hold, require_point_args, resolve_cursor_key, screenshot_scale,
    spawn_blocking_bounded, window_local_to_screen, ToolState,
};
use crate::input::delivery::DeliveryMode;
use crate::interaction::{recorded, Gesture, Planned};
use cua_driver_core::action_record::{ActionTransport, ActualDelivery};

/// A cursor holds the sender selected at button-down until release. The
/// compositor may disappear while a hold exists. Never translate its handle
/// through a different display, and always release through the original seat.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum HeldPointer {
    X11(u64),
    Virtual(u64),
}
impl HeldPointer {
    fn check(self) -> anyhow::Result<()> {
        let (Self::X11(generation) | Self::Virtual(generation)) = self;
        anyhow::ensure!(
            crate::session::current().generation == generation,
            "window_identity_stale: desktop changed during hold"
        );
        Ok(())
    }
    fn native(self) -> bool {
        matches!(self, Self::Virtual(_))
    }
    fn result(self, tool: &str, args: &Value, result: ToolResult) -> ToolResult {
        let (sender, delivery) = match self {
            Self::X11(_) => (ActionTransport::LinuxXSendEvent, ActualDelivery::Background),
            Self::Virtual(_) => (
                ActionTransport::LinuxWaylandVirtualPointer,
                ActualDelivery::Foreground,
            ),
        };
        recorded(result, tool, args, sender, delivery)
    }
}

#[derive(Clone, Debug)]
pub struct MouseHoldState {
    pub(super) source: HeldPointer,
    pub pid: u32,
    pub xid: u64,
    pub button: u8,
    pub x: f64,
    pub y: f64,
}
impl MouseHoldState {
    pub(super) fn release_for_session(&self, cursor: &str) -> anyhow::Result<()> {
        if self.source.native() {
            crate::wayland::persistent_vptr::release_at_session_end(cursor, self.button)
        } else if self.source.check().is_ok() && crate::inventory::exact(self.pid, self.xid).is_ok()
        {
            crate::input::send_button_up(
                self.xid,
                self.x.round() as i32,
                self.y.round() as i32,
                self.button,
            )
        } else {
            // The X11 client is gone. A re-used handle cannot receive this release.
            Ok(())
        }
    }
}

// ── mouse_button_down / mouse_drag / mouse_button_up ────────────────────────

pub struct MouseButtonDownTool {
    pub(crate) state: Arc<ToolState>,
}
static MDOWN_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

impl MouseButtonDownTool {
    fn parse_target(&self, args: &Value) -> Result<(String, u32, u64), ToolResult> {
        let cursor_id = resolve_cursor_key(args);
        if let Some(held) = self
            .state
            .mouse_hold
            .lock()
            .unwrap()
            .get(&cursor_id)
            .cloned()
        {
            return Err(ToolResult::error(format!(
                "Cursor '{cursor_id}' already has a held mouse button. Call mouse_button_up first."
            ))
            .with_structured(mouse_hold_json(&cursor_id, Some(&held))));
        }

        let pid = args.require_u32("pid")?;
        let Some(xid) = args.opt_u64("window_id") else {
            return Err(ToolResult::error("window_id is required on Linux."));
        };
        Ok((cursor_id, pid, xid))
    }

    pub(super) fn validate_args(&self, args: &Value) -> Result<(), ToolResult> {
        self.parse_target(args).map(|_| ())
    }
}

#[async_trait]
impl Tool for MouseButtonDownTool {
    fn def(&self) -> &ToolDef {
        MDOWN_DEF.get_or_init(|| ToolDef {
            name: "mouse_button_down".into(),
            description: "Press and hold a mouse button at (x,y) via background X11 delivery. \
                Does not release the button; pair with mouse_drag / mouse_button_up. \
                Returns the current held-button state.".into(),
            input_schema: json!({"type":"object","required":["pid","window_id","x","y"],"properties":{
                "session": cua_driver_core::tool_schema::session_schema_with(
                    "When both are present, session takes precedence over cursor_id."
                ),
                "cursor_id":{"type":"string","description":"Optional multi-cursor instance id. Default: 'default'."},
                "pid":{"type":"integer","description":"Target process ID."},
                "window_id":{"type":"integer","description":"Window id from list_windows."},
                "x":{"type":"number","description":"Window-local pixel X of the target window's own get_window_state screenshot (0..screenshot_width). For get_desktop_state pixels pass scope:\"desktop\" (or coordinate_frame:\"desktop\")."},
                "y":{"type":"number","description":"Window-local pixel Y of the target window's own get_window_state screenshot (0..screenshot_height); see x."},
                "coordinate_frame": coordinate_frame_schema(),
                "button": cua_driver_core::tool_schema::button_schema(),
                "from_zoom":{"type":"boolean","description":"Set true after a zoom call to auto-translate zoom-image pixel coordinates back to full-window space."}
            },"additionalProperties":false}),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (cursor_id, pid, xid) = match self.parse_target(&args) {
            Ok(target) => target,
            Err(e) => return e,
        };
        let button_name = args.str_or("button", "left");
        let button = parse_mouse_button(button_name.as_str());
        let mut x = args.f64_or("x", 0.0);
        let mut y = args.f64_or("y", 0.0);
        let desktop_frame = desktop_frame_requested(&args);
        if desktop_frame {
            // Desktop pixels: no zoom/screenshot scaling; translated once below.
        } else if args.bool_or("from_zoom", false) {
            match self.state.zoom_context(&args, pid, Some(xid)) {
                Ok(ctx) => {
                    let (wx, wy) = ctx.zoom_to_window(x, y);
                    x = wx;
                    y = wy;
                }
                Err(refusal) => return refusal,
            }
        } else {
            let ratio = match screenshot_scale(&self.state, &args, pid, Some(xid)) {
                Ok(ratio) => ratio,
                Err(refusal) => return refusal,
            };
            x *= ratio;
            y *= ratio;
        }
        if desktop_frame {
            match tokio::task::spawn_blocking(move || desktop_to_window_local(xid, x, y)).await {
                Ok(Ok((lx, ly))) => {
                    x = lx;
                    y = ly;
                }
                Ok(Err(e)) => return desktop_frame_unmapped(xid, e),
                Err(e) => return ToolResult::error(format!("Task error: {e}")),
            }
        }

        crate::overlay::send_command_for(
            cursor_id.clone(),
            cursor_overlay::OverlayCommand::PinAbove(xid),
        );
        if let Ok(Ok((sx, sy))) =
            tokio::task::spawn_blocking(move || window_local_to_screen(xid, x, y)).await
        {
            overlay_glide_to_for(&cursor_id, sx, sy).await;
            crate::overlay::send_command_for(
                cursor_id.clone(),
                cursor_overlay::OverlayCommand::ClickPulse { x: sx, y: sy },
            );
        }

        let xi = x as i32;
        let yi = y as i32;
        let plan = Planned::new(Gesture::Hold, DeliveryMode::from_args(&args)).admit();
        let generation = crate::session::current().generation;
        let source = if plan.is_native() {
            if plan.delivery() == DeliveryMode::BackgroundStrict {
                return crate::input::delivery::background_unavailable_error(
                    crate::input::delivery::BackgroundUnavailable::FocusedInputOnly,
                );
            }
            HeldPointer::Virtual(generation)
        } else {
            HeldPointer::X11(generation)
        };
        let hold = MouseHoldState {
            source,
            pid,
            xid,
            button,
            x,
            y,
        };
        let result = if source.native() {
            let cid = cursor_id.clone();
            let aimed = match crate::layout::space::Aimed::window(xid, xi, yi) {
                Ok(point) => point,
                Err(error) => return input_error_result(error),
            };
            let state = self.state.clone();
            let hold = hold.clone();
            spawn_blocking_bounded("mouse_button_down", foreground_budget(0), move || {
                let press = || {
                    source.check()?;
                    crate::inventory::exact(pid, xid)?;
                    crate::wayland::persistent_vptr::press(&cid, xid, aimed, button, || {
                        state.mouse_hold.lock().unwrap().insert(cid.clone(), hold);
                    })
                };
                if plan.delivery().is_foreground() {
                    plan.foreground(pid, xid, press)
                } else {
                    aimed.holds()?;
                    press()
                }
            })
            .await
        } else {
            press_and_record_x11_hold(
                self.state.clone(),
                cursor_id.clone(),
                hold.clone(),
                move || {
                    source.check()?;
                    crate::inventory::exact(pid, xid)?;
                    crate::input::send_button_down(xid, xi, yi, button)
                },
            )
            .await
        };
        match result {
            Ok(Ok(())) => {
                if let Ok(Ok((sx, sy))) =
                    tokio::task::spawn_blocking(move || window_local_to_screen(xid, x, y)).await
                {
                    self.state
                        .cursor_registry
                        .update_position(&cursor_id, sx, sy);
                    overlay_snap_to_for(&cursor_id, sx, sy, None);
                    crate::overlay::send_command_for(
                        cursor_id.clone(),
                        cursor_overlay::OverlayCommand::SetPressed(true),
                    );
                }
                source.result(
                    "mouse_button_down",
                    &args,
                    ToolResult::text(format!(
                        "✅ Cursor '{cursor_id}' held {} button down at ({x:.1}, {y:.1}).",
                        mouse_button_name(button),
                    ))
                    .with_structured(mouse_hold_json(&cursor_id, Some(&hold))),
                )
            }
            Ok(Err(e)) => ToolResult::error(e.to_string()).with_structured(mouse_hold_json(
                &cursor_id,
                self.state.mouse_hold.lock().unwrap().get(&cursor_id),
            )),
            Err(e) => {
                ToolResult::error(format!("Task error: {e}")).with_structured(mouse_hold_json(
                    &cursor_id,
                    self.state.mouse_hold.lock().unwrap().get(&cursor_id),
                ))
            }
        }
    }
}

fn overlay_move_to_for(cursor_id: &str, sx: f64, sy: f64, heading: Option<f64>) {
    overlay_move_to_target_for(cursor_id, sx, sy, heading, None);
}

pub struct MouseDragTool {
    pub(crate) state: Arc<ToolState>,
}
static MDRAG_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

impl MouseDragTool {
    fn parse_target(&self, args: &Value) -> Result<(String, MouseHoldState), ToolResult> {
        let cursor_id = resolve_cursor_key(args);
        let Some(hold) = self
            .state
            .mouse_hold
            .lock()
            .unwrap()
            .get(&cursor_id)
            .cloned()
        else {
            return Err(ToolResult::error(format!(
                "No mouse button is currently held for cursor '{cursor_id}'. Call mouse_button_down first."
            ))
            .with_structured(mouse_hold_json(&cursor_id, None)));
        };
        if let Some(err) = held_target_mismatch(args, &cursor_id, &hold) {
            return Err(err);
        }
        if let Some(refusal) = require_point_args("mouse_drag", args) {
            return Err(refusal);
        }
        Ok((cursor_id, hold))
    }

    pub(super) fn validate_args(&self, args: &Value) -> Result<(), ToolResult> {
        self.parse_target(args).map(|_| ())
    }
}

#[async_trait]
impl Tool for MouseDragTool {
    fn def(&self) -> &ToolDef {
        MDRAG_DEF.get_or_init(|| ToolDef {
            name: "mouse_drag".into(),
            description: "Move a previously-held mouse button to a new point via background X11 delivery. \
                Requires an active mouse_button_down state; does not release the button. \
                Returns the updated held-button state.".into(),
            input_schema: json!({"type":"object","required":["x","y"],"properties":{
                "session": cua_driver_core::tool_schema::session_schema_with(
                    "When both are present, session takes precedence over cursor_id."
                ),
                "cursor_id":{"type":"string","description":"Optional multi-cursor instance id. Default: 'default'."},
                "pid":{"type":"integer","description":"Optional process ID; must match the held button's target."},
                "window_id":{"type":"integer","description":"Optional window id; must match the held button's target."},
                "x":{"type":"number","description":"Window-local pixel X of the target window's own get_window_state screenshot (0..screenshot_width). For get_desktop_state pixels pass scope:\"desktop\" (or coordinate_frame:\"desktop\")."},
                "y":{"type":"number","description":"Window-local pixel Y of the target window's own get_window_state screenshot (0..screenshot_height); see x."},
                "duration_ms":{"type":"integer","minimum":0,"maximum":10000,"description":"Total drag duration. Default: 500."},
                "steps":{"type":"integer","minimum":1,"maximum":200,"description":"Intermediate MotionNotify events. Default: 20."},
                "from_zoom":{"type":"boolean","description":"Set true after a zoom call to auto-translate zoom-image pixel coordinates back to full-window space."}
            },"additionalProperties":false}),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (cursor_id, mut hold) = match self.parse_target(&args) {
            Ok(target) => target,
            Err(err) => return err,
        };
        let mut to_x = args.f64_or("x", 0.0);
        let mut to_y = args.f64_or("y", 0.0);
        if args.bool_or("from_zoom", false) {
            match self.state.zoom_context(&args, hold.pid, Some(hold.xid)) {
                Ok(ctx) => {
                    let (wx, wy) = ctx.zoom_to_window(to_x, to_y);
                    to_x = wx;
                    to_y = wy;
                }
                Err(refusal) => return refusal,
            }
        } else {
            let ratio = match screenshot_scale(&self.state, &args, hold.pid, Some(hold.xid)) {
                Ok(ratio) => ratio,
                Err(refusal) => return refusal,
            };
            to_x *= ratio;
            to_y *= ratio;
        }

        let xid = hold.xid;

        let from_x = hold.x;
        let from_y = hold.y;
        let duration_ms = args.u64_or("duration_ms", 500);
        let steps = drag_steps(&args);
        crate::overlay::send_command_for(
            cursor_id.clone(),
            cursor_overlay::OverlayCommand::PinAbove(xid),
        );
        if let Ok(Ok((sx, sy))) =
            tokio::task::spawn_blocking(move || window_local_to_screen(xid, from_x, from_y)).await
        {
            overlay_glide_to_for(&cursor_id, sx, sy).await;
            self.state
                .cursor_registry
                .update_position(&cursor_id, sx, sy);
            overlay_snap_to_for(&cursor_id, sx, sy, None);
            crate::overlay::send_command_for(
                cursor_id.clone(),
                cursor_overlay::OverlayCommand::SetPressed(true),
            );
        }

        let button = hold.button;
        let step_delay_ms = if steps > 1 {
            duration_ms / steps as u64
        } else {
            duration_ms
        };
        let mut result: anyhow::Result<()> = Ok(());
        let mut moved = 0;
        let mut prev_x = from_x;
        let mut prev_y = from_y;
        if let Err(error) = hold.source.check() {
            return input_error_result(error);
        }
        let is_wl = hold.source.native();
        for i in 1..=steps {
            let t = i as f64 / steps as f64;
            let ix = from_x + (to_x - from_x) * t;
            let iy = from_y + (to_y - from_y) * t;
            // Native Wayland: route motion through the persistent virtual-
            // pointer so the held button stays held across the entire drag;
            // X11 keeps the existing input::send_motion path.
            let cid_inner = cursor_id.clone();
            let move_result = if is_wl {
                spawn_blocking_bounded("mouse_drag", foreground_budget(0), move || {
                    let at = crate::layout::space::Aimed::window(
                        xid,
                        ix.round() as i32,
                        iy.round() as i32,
                    )?;
                    crate::wayland::persistent_vptr::move_to(&cid_inner, at)
                })
                .await
            } else {
                spawn_blocking_bounded("mouse_drag", foreground_budget(0), move || {
                    hold.source.check()?;
                    crate::input::send_motion(
                        xid,
                        ix.round() as i32,
                        iy.round() as i32,
                        Some(button),
                    )
                })
                .await
            };
            match move_result {
                Ok(Ok(())) => {
                    if let Ok(Ok((sx, sy))) =
                        tokio::task::spawn_blocking(move || window_local_to_screen(xid, ix, iy))
                            .await
                    {
                        let heading = if (ix - prev_x).abs() > f64::EPSILON
                            || (iy - prev_y).abs() > f64::EPSILON
                        {
                            Some((iy - prev_y).atan2(ix - prev_x))
                        } else {
                            None
                        };
                        self.state
                            .cursor_registry
                            .update_position(&cursor_id, sx, sy);
                        overlay_move_to_for(&cursor_id, sx, sy, heading);
                    }
                    prev_x = ix;
                    prev_y = iy;
                    moved = i;
                    if step_delay_ms > 0 {
                        tokio::time::sleep(std::time::Duration::from_millis(step_delay_ms)).await;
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

        match result {
            Ok(()) => {
                hold.x = to_x;
                hold.y = to_y;
                self.state
                    .mouse_hold
                    .lock()
                    .unwrap()
                    .insert(cursor_id.clone(), hold.clone());
                if let Ok(Ok((sx, sy))) =
                    tokio::task::spawn_blocking(move || window_local_to_screen(xid, to_x, to_y))
                        .await
                {
                    self.state
                        .cursor_registry
                        .update_position(&cursor_id, sx, sy);
                    overlay_snap_to_for(
                        &cursor_id,
                        sx,
                        sy,
                        Some((to_y - from_y).atan2(to_x - from_x)),
                    );
                    crate::overlay::send_command_for(
                        cursor_id.clone(),
                        cursor_overlay::OverlayCommand::ClickPulse { x: sx, y: sy },
                    );
                }
                hold.source.result(
                    "mouse_drag",
                    &args,
                    ToolResult::text(format!(
                        "✅ Cursor '{cursor_id}' dragged held {} button to ({to_x:.1}, {to_y:.1}).",
                        mouse_button_name(hold.button),
                    ))
                    .with_structured(mouse_hold_json(&cursor_id, Some(&hold))),
                )
            }
            Err(e) if e.is::<crate::wayland::persistent_vptr::HeldPointerEnded>() => {
                // The persistent pointer released the button and discarded
                // the cursor: it holds nothing any more.
                self.state.mouse_hold.lock().unwrap().remove(&cursor_id);
                crate::overlay::send_command_for(
                    cursor_id.clone(),
                    cursor_overlay::OverlayCommand::SetPressed(false),
                );
                let mut structured = mouse_hold_json(&cursor_id, None);
                structured["effect"] = json!("partial");
                ToolResult::error(format!(
                    "mouse_drag stopped after {moved} of {steps} steps: {e}"
                ))
                .with_structured(structured)
            }
            Err(e) => ToolResult::error(e.to_string())
                .with_structured(mouse_hold_json(&cursor_id, Some(&hold))),
        }
    }
}

#[cfg(test)]
#[test]
fn coordinate_less_mouse_button_up_survives_snapshot_replacement() {
    let state = ToolState::new();
    let cursor_id = "held-after-replacement";
    let hold = MouseHoldState {
        source: HeldPointer::X11(1),
        pid: 42,
        xid: 7,
        button: 1,
        x: 120.0,
        y: 80.0,
    };
    state.snapshots.publish_for_session(
        hold.pid as i32,
        hold.xid,
        crate::atspi::snapshot::AtspiSnapshot::from_nodes(&[]),
        Some("press-owner"),
        Some(2.0),
    );
    state
        .mouse_hold
        .lock()
        .unwrap()
        .insert(cursor_id.to_owned(), hold.clone());

    state.snapshots.publish_for_session(
        hold.pid as i32,
        hold.xid,
        crate::atspi::snapshot::AtspiSnapshot::from_nodes(&[]),
        Some("replacement-owner"),
        Some(1.0),
    );

    let release_args = json!({"_session_id": "press-owner"});
    assert_eq!(
        mouse_button_up_coordinates(&state, &release_args, &hold).unwrap(),
        (hold.x, hold.y),
        "coordinate-less release must use the stored native hold point"
    );

    // The press owner's own newer read without a screenshot retires its
    // frame, so coordinates off the old screenshot are refused.
    state.snapshots.publish_for_session(
        hold.pid as i32,
        hold.xid,
        crate::atspi::snapshot::AtspiSnapshot::from_nodes(&[]),
        Some("press-owner"),
        None,
    );
    let stale_coordinate_args = json!({"_session_id": "press-owner", "x": 60.0, "y": 40.0});
    let refusal = mouse_button_up_coordinates(&state, &stale_coordinate_args, &hold)
        .expect_err("coordinate-bearing release must still reject a replaced snapshot");
    assert_eq!(
        refusal.structured_content.as_ref().unwrap()["code"],
        "screenshot_context_missing"
    );

    clear_mouse_hold_after_release(&state, cursor_id);
    assert!(state
        .mouse_hold
        .lock()
        .unwrap()
        .insert(cursor_id.to_owned(), hold)
        .is_none());
}

fn mouse_button_up_coordinates(
    state: &ToolState,
    args: &Value,
    hold: &MouseHoldState,
) -> Result<(f64, f64), ToolResult> {
    if args.get("x").is_none() && args.get("y").is_none() {
        return Ok((hold.x, hold.y));
    }

    let mut x = args.opt_f64("x").unwrap_or(hold.x);
    let mut y = args.opt_f64("y").unwrap_or(hold.y);
    if args.bool_or("from_zoom", false) {
        let context = state.zoom_context(args, hold.pid, Some(hold.xid))?;
        return Ok(context.zoom_to_window(x, y));
    }

    let ratio = screenshot_scale(state, args, hold.pid, Some(hold.xid))?;
    x *= ratio;
    y *= ratio;
    Ok((x, y))
}

pub struct MouseButtonUpTool {
    pub(crate) state: Arc<ToolState>,
}
static MUP_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for MouseButtonUpTool {
    fn def(&self) -> &ToolDef {
        MUP_DEF.get_or_init(|| ToolDef {
            name: "mouse_button_up".into(),
            description: "Release a previously-held mouse button via background X11 delivery. \
                If x/y are omitted, releases at the last held position. Returns the current held-button state.".into(),
            input_schema: json!({"type":"object","properties":{
                "session": cua_driver_core::tool_schema::session_schema_with(
                    "When both are present, session takes precedence over cursor_id."
                ),
                "cursor_id":{"type":"string","description":"Optional multi-cursor instance id. Default: 'default'."},
                "pid":{"type":"integer","description":"Optional process ID; must match the held button's target."},
                "window_id":{"type":"integer","description":"Optional window id; must match the held button's target."},
                "x":{"type":"number","description":"Window-local pixel X of the target window's own get_window_state screenshot (0..screenshot_width). For get_desktop_state pixels pass scope:\"desktop\" (or coordinate_frame:\"desktop\")."},
                "y":{"type":"number","description":"Window-local pixel Y of the target window's own get_window_state screenshot (0..screenshot_height); see x."},
                "coordinate_frame": coordinate_frame_schema(),
                "from_zoom":{"type":"boolean","description":"Set true after a zoom call to auto-translate zoom-image pixel coordinates back to full-window space."}
            },"additionalProperties":false}),
            read_only: false, destructive: true, idempotent: false, open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let cursor_id = resolve_cursor_key(&args);
        let Some(hold) = self
            .state
            .mouse_hold
            .lock()
            .unwrap()
            .get(&cursor_id)
            .cloned()
        else {
            // A press whose recording failed and whose release niri did not
            // confirm stays with the persistent pointer: release it there.
            {
                let cid = cursor_id.clone();
                let released =
                    spawn_blocking_bounded("mouse_button_up", foreground_budget(0), move || {
                        crate::wayland::persistent_vptr::release_unrecorded(&cid)
                    })
                    .await;
                let unheld = mouse_hold_json(&cursor_id, None);
                match released {
                    Ok(Ok(true)) => {
                        crate::overlay::send_command_for(
                            cursor_id.clone(),
                            cursor_overlay::OverlayCommand::SetPressed(false),
                        );
                        return HeldPointer::Virtual(crate::session::current().generation).result("mouse_button_up",&args,ToolResult::text(format!(
                            "✅ Cursor '{cursor_id}' released a button an earlier call pressed but could not record."
                        ))
                        .with_structured(unheld));
                    }
                    Ok(Ok(false)) => {}
                    Ok(Err(e)) => return ToolResult::error(e.to_string()).with_structured(unheld),
                    Err(e) => {
                        return ToolResult::error(format!("Task error: {e}"))
                            .with_structured(unheld)
                    }
                }
            }
            return ToolResult::error(format!(
                "No mouse button is currently held for cursor '{cursor_id}'."
            ))
            .with_structured(mouse_hold_json(&cursor_id, None));
        };
        if let Some(err) = held_target_mismatch(&args, &cursor_id, &hold) {
            return err;
        }

        let xid = hold.xid;

        let desktop_frame = args.opt_f64("x").is_some()
            && args.opt_f64("y").is_some()
            && desktop_frame_requested(&args);
        let (mut x, mut y) = if desktop_frame {
            // Desktop pixels: no zoom/screenshot scaling; translated below.
            (args.f64_or("x", hold.x), args.f64_or("y", hold.y))
        } else {
            match mouse_button_up_coordinates(&self.state, &args, &hold) {
                Ok(point) => point,
                Err(refusal) => return refusal,
            }
        };
        if desktop_frame {
            match tokio::task::spawn_blocking(move || desktop_to_window_local(xid, x, y)).await {
                Ok(Ok((lx, ly))) => {
                    x = lx;
                    y = ly;
                }
                Ok(Err(e)) => {
                    return ToolResult::error(format!(
                        "desktop-frame coordinates could not be mapped into window {xid}: {e}"
                    ))
                    .with_structured(mouse_hold_json(&cursor_id, Some(&hold)))
                }
                Err(e) => {
                    return ToolResult::error(format!("Task error: {e}"))
                        .with_structured(mouse_hold_json(&cursor_id, Some(&hold)))
                }
            }
        }

        crate::overlay::send_command_for(
            cursor_id.clone(),
            cursor_overlay::OverlayCommand::PinAbove(xid),
        );
        if let Ok(Ok((sx, sy))) =
            tokio::task::spawn_blocking(move || window_local_to_screen(xid, x, y)).await
        {
            overlay_glide_to_for(&cursor_id, sx, sy).await;
        }

        let button = hold.button;
        let xi = x as i32;
        let yi = y as i32;
        // Native Wayland: release through the persistent virtual-pointer so
        // the same vptr device that emitted the press also emits the release
        // (single logical drag rather than a click pair).
        let result = if hold.source.native() {
            let cid = cursor_id.clone();
            spawn_blocking_bounded("mouse_button_up", foreground_budget(0), move || {
                crate::wayland::persistent_vptr::release(&cid, button)
            })
            .await
        } else {
            // XSendEvent does not read the call's action, so the release
            // still goes out if the call ends first.
            spawn_blocking_bounded("mouse_button_up", foreground_budget(0), move || {
                hold.source.check()?;
                crate::inventory::exact(hold.pid, xid)?;
                crate::input::send_button_up(xid, xi, yi, button)
            })
            .await
        };
        match result {
            Ok(Ok(())) => {
                if let Ok(Ok((sx, sy))) =
                    tokio::task::spawn_blocking(move || window_local_to_screen(xid, x, y)).await
                {
                    self.state
                        .cursor_registry
                        .update_position(&cursor_id, sx, sy);
                    overlay_snap_to_for(&cursor_id, sx, sy, None);
                }
                crate::overlay::send_command_for(
                    cursor_id.clone(),
                    cursor_overlay::OverlayCommand::SetPressed(false),
                );
                clear_mouse_hold_after_release(&self.state, &cursor_id);
                let cleared = mouse_hold_json(&cursor_id, None);
                hold.source.result(
                    "mouse_button_up",
                    &args,
                    ToolResult::text(format!(
                        "✅ Cursor '{cursor_id}' released held {} button at ({x:.1}, {y:.1}).",
                        mouse_button_name(button),
                    ))
                    .with_structured(cleared),
                )
            }
            Ok(Err(e)) => ToolResult::error(e.to_string())
                .with_structured(mouse_hold_json(&cursor_id, Some(&hold))),
            Err(e) => ToolResult::error(format!("Task error: {e}"))
                .with_structured(mouse_hold_json(&cursor_id, Some(&hold))),
        }
    }
}
