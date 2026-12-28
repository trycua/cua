// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{protocol::ToolResult, tool_args::ArgsExt, wire::ToolDef};
use serde_json::{json, Value};
use std::fmt::Write as _;

/// Virtual displays, which agents use to keep windows off the user's screen.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DisplayCommand {
    Create {
        width: u32,
        height: u32,
        name: String,
        /// The display goes when this session ends.
        session: String,
    },
    List,
    Remove(u32),
}

#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DisplayInfo {
    pub display_id: u32,
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// A window an agent moved to a virtual display.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ParkedWindow {
    pub display_id: u32,
    pub pid: i32,
    pub window_id: u32,
    /// Where it goes back to, if that display is still there.
    pub returns_to: Option<DisplayInfo>,
}

pub enum DisplayAnswer {
    Created(DisplayInfo),
    Listed {
        displays: Vec<DisplayInfo>,
        parked: Vec<ParkedWindow>,
    },
    Removed(u32),
}

pub(super) fn definition() -> ToolDef {
    ToolDef {
        name: "agent_display".into(),
        description: "Create, list or remove a virtual display the agent works on, so app \
             windows can be moved off the user's screen with set_window_frame (use the returned \
             x, y, width, height as the target area; screenshots of a virtual display are 1:1, \
             not Retina). `create` adds an extra display of width x height pixels owned by the \
             calling session, removed by `remove`, when that session ends or idles out, or \
             when the daemon exits; `list` returns the displays this daemon \
             created; `remove` needs a display_id. Requires no TCC permissions."
            .into(),
        input_schema: json!({
            "type": "object",
            "required": ["action"],
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["create", "list", "remove"],
                    "description": "create a display, list this daemon's displays, or remove one."
                },
                "width": { "type": "integer", "description": "create: pixels, default 1920." },
                "height": { "type": "integer", "description": "create: pixels, default 1080." },
                "name": { "type": "string", "description": "create: display name, default \"Agent Desktop\"." },
                "display_id": { "type": "integer", "description": "remove: id returned by create or list." },
                "session": crate::tool_schema::session_schema()
            },
            "additionalProperties": false,
        }),
        read_only: false,
        destructive: false,
        idempotent: false,
        open_world: false,
    }
}

pub(super) fn parse(args: &Value, session: Option<&str>) -> Result<DisplayCommand, ToolResult> {
    let whole = |key: &str| {
        let number = args[key].as_u64();
        number.and_then(|n| u32::try_from(n).ok())
    };
    let edge = |key: &str, default: u32| {
        if args[key].is_null() {
            return Ok(default);
        }
        whole(key).ok_or_else(|| {
            ToolResult::error(format!("agent_display: `{key}` must be a positive integer"))
        })
    };
    match args["action"].as_str() {
        Some("create") => Ok(DisplayCommand::Create {
            width: edge("width", 1920)?,
            height: edge("height", 1080)?,
            name: args
                .opt_str("name")
                .filter(|name| !name.is_empty())
                .unwrap_or_else(|| "Agent Desktop".into()),
            session: session.unwrap_or_default().to_owned(),
        }),
        Some("list") => Ok(DisplayCommand::List),
        Some("remove") => whole("display_id")
            .map(DisplayCommand::Remove)
            .ok_or_else(|| {
                ToolResult::error("agent_display: `remove` needs an integer `display_id`")
            }),
        _ => Err(ToolResult::error(
            "agent_display: `action` must be create, list or remove",
        )),
    }
}

fn published(display: &DisplayInfo) -> Value {
    json!({
        "display_id": display.display_id,
        "x": display.x,
        "y": display.y,
        "width": display.width,
        "height": display.height,
    })
}

pub(super) fn answered(answer: DisplayAnswer) -> ToolResult {
    let (text, facts) = match answer {
        DisplayAnswer::Created(display) => (
            format!(
                "✅ Created display {} at ({}, {}) {}x{}.",
                display.display_id, display.x, display.y, display.width, display.height
            ),
            published(&display),
        ),
        DisplayAnswer::Listed { displays, parked } => {
            let mut text = format!("{} virtual display(s).", displays.len());
            for window in parked {
                let _ = write!(
                    text,
                    "\nDisplay {}: pid {}, window_id {}",
                    window.display_id, window.pid, window.window_id
                );
                match window.returns_to {
                    Some(to) => {
                        let _ = write!(
                            text,
                            " returns to display {} at x={}, y={}, width={}, height={}.",
                            to.display_id, to.x, to.y, to.width, to.height
                        );
                    }
                    None => text.push_str(" has no available return display."),
                }
            }
            let displays: Vec<_> = displays.iter().map(published).collect();
            (text, json!({ "displays": displays }))
        }
        DisplayAnswer::Removed(id) => (
            format!("✅ Removed display {id}."),
            json!({ "display_id": id }),
        ),
    };
    ToolResult::text(text).with_structured(facts)
}

#[test]
fn a_display_command_is_whole_or_refused() {
    let created = parse(
        &json!({"action": "create", "width": 800, "name": ""}),
        Some("display-session"),
    )
    .unwrap();
    assert_eq!(
        created,
        DisplayCommand::Create {
            width: 800,
            height: 1080,
            name: "Agent Desktop".into(),
            session: "display-session".into(),
        }
    );
    for args in [
        json!({}),
        json!({"action": "remove"}),
        json!({"action": "create", "height": -1}),
    ] {
        assert!(parse(&args, None).is_err(), "{args}");
    }
}
