// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use anyhow::{ensure, Context, Result};
use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use cursor_overlay::OverlayCommand;
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{
    foreground_budget, linux_input_error, parse_mouse_button, spawn_blocking_bounded,
    window_local_to_screen, ToolState,
};

pub struct ParallelMouseDragTool {
    def: ToolDef,
    state: Arc<ToolState>,
}

impl ParallelMouseDragTool {
    pub(super) fn new(state: Arc<ToolState>) -> Self {
        Self { def: def(), state }
    }
}

fn local_path(item: &Value) -> Result<Vec<(f64, f64)>> {
    if let Some(points) = item["path"].as_array() {
        ensure!(points.len() >= 2, "`path` needs at least 2 points.");
        return points
            .iter()
            .map(|p| {
                p[0].as_f64()
                    .zip(p[1].as_f64())
                    .context("each `path` entry must be [x, y].")
            })
            .collect();
    }
    if let Some(expression) = item["fn"].as_str() {
        return crate::input::sample_function(
            expression,
            item["x_from"].as_f64().context("`fn` requires x_from.")?,
            item["x_to"].as_f64().context("`fn` requires x_to.")?,
            item["samples"].as_u64().unwrap_or(80).clamp(2, 400),
        );
    }
    let point = |x: &str, y: &str| {
        item[x]
            .as_f64()
            .zip(item[y].as_f64())
            .context("each drag item requires either `fn`+x_from+x_to, or from_x/from_y/to_x/to_y.")
    };
    Ok(vec![point("from_x", "from_y")?, point("to_x", "to_y")?])
}

fn duration_ms(item: &Value) -> u64 {
    item["duration_ms"]
        .as_u64()
        .unwrap_or(if item["fn"].is_string() { 1500 } else { 500 })
        .min(10_000)
}

fn run(
    req: crate::input::Request<'_>,
    state: &ToolState,
    items: &[Value],
    inject: bool,
) -> Result<()> {
    // Resolve the entire batch before showing or pressing any cursor.
    let windows = inject.then(|| crate::atspi::list_windows(None));
    let mut injected = Vec::new();
    let mut drags = Vec::new();
    for (idx, item) in items.iter().enumerate() {
        let xid = item["window_id"]
            .as_u64()
            .context("each drag item requires window_id.")?;
        let local = local_path(item)?;
        let button = parse_mouse_button(item["button"].as_str().unwrap_or("left"));
        let steps = item["steps"].as_u64().map(|s| s.clamp(1, 300) as usize);
        if let Some(windows) = &windows {
            injected.push(crate::wayland::InjectDrag {
                app_id: crate::wayland::inject_target_for_window(xid, windows)?,
                idx,
                x_button: button,
                path: local,
                duration_ms: duration_ms(item),
                steps: steps.unwrap_or(60),
            });
            continue;
        }
        let session = item["session"]
            .as_str()
            .context("each drag item requires session.")?;
        let (ox, oy) = window_local_to_screen(xid, 0.0, 0.0)?;
        let path: Vec<_> = local
            .into_iter()
            .map(|(x, y)| ((ox + x).round() as i32, (oy + y).round() as i32))
            .collect();
        let steps = steps.unwrap_or_else(|| {
            let length: f64 = path
                .windows(2)
                .map(|w| {
                    (f64::from(w[1].0) - f64::from(w[0].0))
                        .hypot(f64::from(w[1].1) - f64::from(w[0].1))
                })
                .sum();
            ((length / 3.0).round() as usize).clamp(24, 300)
        });
        drags.push((
            session.to_owned(),
            crate::input::VirtualPointerDrag {
                target_window: xid,
                button,
                path,
                duration_ms: duration_ms(item),
                steps,
            },
        ));
    }
    if inject {
        return crate::wayland::inject_parallel_drags(req, &injected);
    }
    for (session, drag) in &drags {
        let (x, y) = drag.path[0];
        let (x, y) = (f64::from(x), f64::from(y));
        state.cursor_registry.remember_position(session, x, y);
        let send = |cmd| crate::overlay::send_command_for(session.clone(), cmd);
        send(OverlayCommand::PinAbove(drag.target_window));
        send(OverlayCommand::SnapTo {
            x,
            y,
            heading_radians: None,
        });
        send(OverlayCommand::SetPressed(true));
    }
    let result = crate::input::focus_guard::guarded(req, None, || {
        crate::input::send_parallel_virtual_pointer_drags(req, &drags)
    });
    for (session, drag) in drags {
        if result.is_ok() {
            let n = drag.path.len();
            let (end, prev) = (drag.path[n - 1], drag.path[n - 2]);
            let (x, y) = (f64::from(end.0), f64::from(end.1));
            state.cursor_registry.remember_position(&session, x, y);
            crate::overlay::send_command_for(
                session.clone(),
                OverlayCommand::SnapTo {
                    x,
                    y,
                    heading_radians: Some((y - f64::from(prev.1)).atan2(x - f64::from(prev.0))),
                },
            );
        }
        crate::overlay::send_command_for(session.clone(), OverlayCommand::SetPressed(false));
        if result.is_ok() {
            let &(x, y) = drag.path.last().unwrap();
            crate::overlay::send_command_for(
                session,
                OverlayCommand::ClickPulse {
                    x: x.into(),
                    y: y.into(),
                },
            );
        }
    }
    result.map(drop)
}

fn def() -> ToolDef {
    ToolDef {
        name: "parallel_mouse_drag".into(),
        description: "Run multiple mouse drag gestures concurrently via Linux MPX/XI2 virtual master pointers. \
            Each drag item runs on its own session-scoped master pointer (true same-window concurrent draws on X11). \
            Each item presses once, glides continuously through its whole path, and releases once — one smooth held \
            drag, not a chain of clicks. A path is given either as a straight segment (from_x/from_y → to_x/to_y) or \
            as a function `fn` = y(x) sampled over [x_from, x_to] in window-local pixels (e.g. fn:\"x\" is a diagonal, \
            fn:\"300+120*sin(x/40)\" a sine wave). Functions support + - * / ^, sin/cos/tan, sqrt, abs, exp, ln, pi, e.".into(),
        input_schema: json!({"type":"object","required":["drags"],"properties":{
            "drags":{"type":"array","minItems":2,"description":"Two or more drag gestures to run concurrently, each on its own virtual master pointer.","items":{"type":"object","required":["session","window_id"],"properties":{
                "session":{"type":"string","description":"Session/cursor id; also keys the virtual master pointer."},
                "window_id":{"type":"integer","description":"Window id from list_windows."},
                "path":{"type":"array","items":{"type":"array","items":{"type":"number"}},"description":"Explicit window-local waypoints [[x,y],...] (>=2); pressed once, glided through, released once. Takes precedence over fn/from-to."},
                "fn":{"type":"string","description":"Expression y(x) in window-local pixels; sampled over [x_from,x_to]. Mutually exclusive with from_x/to_x."},
                "x_from":{"type":"number","description":"Domain start (window-local x) when `fn` is used."},
                "x_to":{"type":"number","description":"Domain end (window-local x) when `fn` is used."},
                "samples":{"type":"integer","minimum":2,"maximum":400,"description":"Waypoints sampled along `fn`. Default: 80."},
                "from_x":{"type":"number","description":"Straight-segment start X (window-local pixels)."},
                "from_y":{"type":"number","description":"Straight-segment start Y (window-local pixels)."},
                "to_x":{"type":"number","description":"Straight-segment end X (window-local pixels)."},
                "to_y":{"type":"number","description":"Straight-segment end Y (window-local pixels)."},
                "button": cua_driver_core::tool_schema::button_schema(),
                "duration_ms":{"type":"integer","minimum":0,"maximum":10000,"description":"Default: 1500 for fn paths, 500 for straight."},
                "steps":{"type":"integer","minimum":1,"maximum":300,"description":"Motion sub-steps along the whole path. Default: scaled to path length."}
            },"additionalProperties":false}}
        },"additionalProperties":false}),
        read_only: false, destructive: true, idempotent: false, open_world: true,
    }
}

#[async_trait]
impl Tool for ParallelMouseDragTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let inject = crate::wayland::is_inject_mode();
        if !inject && crate::wayland::is_wayland() {
            return ToolResult::error(
                "parallel_mouse_drag requires the cua-compositor inject socket on Wayland \
                 (set CUA_INJECT_SOCKET to the cua-compositor control socket), \
                 or run the target under X11.",
            );
        }
        let Some(items) = args["drags"].as_array() else {
            return ToolResult::error("drags[] is required.");
        };
        let n = items.len();
        if n < 2 {
            return ToolResult::error("parallel_mouse_drag requires at least two drag items.");
        }
        // X11 derives the default step count from translated screen positions.
        // Allow the largest valid path when it has not been translated yet.
        let budget = items
            .iter()
            .map(|item| {
                foreground_budget(item["steps"].as_u64().unwrap_or(300).min(300) as usize)
                    + std::time::Duration::from_millis(duration_ms(item))
            })
            .max()
            .unwrap_or_default();
        let state = self.state.clone();
        match spawn_blocking_bounded("parallel_mouse_drag", budget, move |req| {
            run(req, &state, args["drags"].as_array().unwrap(), inject)
        })
        .await
        {
            Ok(Ok(())) if inject => ToolResult::text(format!(
                "Ran {n} concurrent drags (multi-cursor via cua-compositor)."
            )),
            Ok(Ok(())) => ToolResult::text(format!("✅ Ran {n} MPX drag gesture(s) concurrently."))
                .with_structured(json!({"count": n})),
            Ok(Err(error)) => linux_input_error(error),
            Err(error) => ToolResult::error(format!("Task error: {error}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn both_backends_plan_the_same_local_gesture_before_pressing() {
        let segment = vec![(0.0, 1.0), (2.0, 3.0)];
        for item in [
            json!({"from_x":0,"from_y":1,"to_x":2,"to_y":3}),
            json!({"fn":"x+1","x_from":0,"x_to":2,"samples":2}),
            json!({"path":[[0,1],[2,3]],"fn":"ignored"}),
        ] {
            assert_eq!(local_path(&item).unwrap(), segment);
        }
        assert!(local_path(&json!({"path":[[0,1],[2],[3,4]]})).is_err());
    }
}
