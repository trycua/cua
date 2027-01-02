// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::os::{DragShape, ParallelDrag, PointerDrag};
use crate::{
    action_record::ActionTransport, os::DeliveryOutcome, protocol::ToolResult, tool_args::ArgsExt,
    wire::ToolDef,
};
use serde_json::{json, Value};

pub(super) fn definition() -> ToolDef {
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
                "button": crate::tool_schema::button_schema(),
                "duration_ms":{"type":"integer","minimum":0,"maximum":10000,"description":"Default: 1500 for fn paths, 500 for straight."},
                "steps":{"type":"integer","minimum":1,"maximum":300,"description":"Motion sub-steps along the whole path. Default: scaled to path length."}
            },"additionalProperties":false}}
        },"additionalProperties":false}),
        read_only: false,
        destructive: true,
        idempotent: false,
        open_world: true,
    }
}

fn shape(item: &Value) -> Result<DragShape, &'static str> {
    let number = |name: &str| item[name].as_f64();
    if let Some(points) = item["path"].as_array() {
        if points.len() < 2 {
            return Err("`path` needs at least 2 points.");
        }
        let points = points.iter().map(|p| p[0].as_f64().zip(p[1].as_f64()));
        let points = points.collect::<Option<_>>();
        return points
            .map(DragShape::Points)
            .ok_or("each `path` entry must be [x, y].");
    }
    if let Some(expression) = item["fn"].as_str() {
        return Ok(DragShape::Function {
            expression: expression.to_owned(),
            from: number("x_from").ok_or("`fn` requires x_from.")?,
            to: number("x_to").ok_or("`fn` requires x_to.")?,
            samples: item["samples"].as_u64().unwrap_or(80).clamp(2, 400),
        });
    }
    let from = number("from_x").zip(number("from_y"));
    let to = number("to_x").zip(number("to_y"));
    from.zip(to)
        .map(|(from, to)| DragShape::Points(vec![from, to]))
        .ok_or("each drag item requires either `fn`+x_from+x_to, or from_x/from_y/to_x/to_y.")
}

fn pointer_drag(item: &Value, prefix: &str) -> Result<PointerDrag, &'static str> {
    let path = shape(item)?;
    let default = match path {
        DragShape::Function { .. } => 1500,
        DragShape::Points(_) => 500,
    };
    let button = item.str_or("button", "left").to_lowercase();
    Ok(PointerDrag {
        // Item labels are always relative to the caller, even if they look like runtime ids.
        session: item["session"]
            .as_str()
            .filter(|label| prefix.is_empty() || !label.is_empty())
            .map(|label| format!("{prefix}{label}")),
        window: item["window_id"]
            .as_u64()
            .ok_or("each drag item requires window_id.")?,
        path,
        button: match button.as_str() {
            "" | "left" => "left".into(),
            "middle" | "right" => button,
            _ => return Err("`button` is left, middle or right."),
        },
        duration_ms: item["duration_ms"].as_u64().unwrap_or(default).min(10_000),
        steps: item["steps"].as_u64().map(|n| n.clamp(1, 300) as usize),
    })
}

/// The whole batch is read before any pointer presses.
pub(super) fn parse(args: &Value, session: Option<&str>) -> Result<ParallelDrag, ToolResult> {
    let drags = args["drags"]
        .as_array()
        .ok_or_else(|| ToolResult::error("drags[] is required."))?;
    if drags.len() < 2 {
        return Err(ToolResult::error(
            "parallel_mouse_drag requires at least two drag items.",
        ));
    }
    let prefix = session
        .filter(|id| id.starts_with("__cua_runtime_"))
        .and_then(|id| id.find(':').map(|end| &id[..=end]))
        .unwrap_or_default();
    let drags = drags.iter().map(|item| pointer_drag(item, prefix));
    Ok(ParallelDrag {
        caller_session: session.map(str::to_owned),
        drags: drags.collect::<Result<_, _>>().map_err(ToolResult::error)?,
    })
}

pub(super) fn answered(count: usize, transport: ActionTransport) -> ToolResult {
    let record =
        DeliveryOutcome::sent(transport, crate::action_record::ActualDelivery::Unknown).record;
    ToolResult::text(format!(
        "Sent {count} drags at the same time, each with its own pointer; effect not verified."
    ))
    .with_action_record(record)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_way_to_draw_a_path_is_read_before_the_first_press() {
        let segment = DragShape::Points(vec![(0.0, 1.0), (2.0, 3.0)]);
        assert_eq!(
            shape(&json!({"from_x":0,"from_y":1,"to_x":2,"to_y":3})),
            Ok(segment.clone())
        );
        let path = json!({"path":[[0,1],[2,3]],"fn":"ignored"});
        assert_eq!(shape(&path), Ok(segment));
        assert!(matches!(
            shape(&json!({"fn":"x+1","x_from":0,"x_to":2,"samples":900})),
            Ok(DragShape::Function { samples: 400, .. })
        ));
        assert!(shape(&json!({"path":[[0,1],[2],[3,4]]})).is_err());
        assert!(shape(&json!({"fn":"x","x_from":0})).is_err());
        let good = json!({"window_id": 1, "path": [[0,1],[2,3]]});
        assert!(parse(&json!({"drags": [good, good]}), None).is_ok());
        assert!(parse(&json!({"drags": [good, {"window_id": 1}]}), None).is_err());
        assert!(parse(&json!({"drags": [good]}), None).is_err());
    }

    #[test]
    fn item_sessions_belong_to_the_calling_runtime() {
        let drag = |label: &str| json!({"session": label, "window_id": 1, "path": [[0,1],[2,3]]});
        let args = json!({"drags": [drag("left"), drag("__cua_runtime_b:right"), drag("")]});
        let batch = parse(&args, Some("__cua_runtime_a:caller:tab")).unwrap();
        assert_eq!(
            batch.caller_session.as_deref(),
            Some("__cua_runtime_a:caller:tab")
        );
        assert_eq!(
            batch.drags[0].session.as_deref(),
            Some("__cua_runtime_a:left")
        );
        assert_eq!(
            batch.drags[1].session.as_deref(),
            Some("__cua_runtime_a:__cua_runtime_b:right")
        );
        assert_eq!(batch.drags[2].session, None);

        for session in [None, Some("caller:tab"), Some("__cua_runtime_a")] {
            let batch = parse(&args, session).unwrap();
            assert_eq!(batch.caller_session.as_deref(), session);
            assert_eq!(batch.drags[0].session.as_deref(), Some("left"));
            assert_eq!(
                batch.drags[1].session.as_deref(),
                Some("__cua_runtime_b:right")
            );
            assert_eq!(batch.drags[2].session.as_deref(), Some(""));
        }
    }
}
