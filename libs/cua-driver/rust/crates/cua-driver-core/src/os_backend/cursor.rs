// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Live cursor controls use the same public or transport session as input.
//! Saved cursor defaults do not enable the foreground overlay.

use crate::{
    agent_cursor::cursor_session, protocol::ToolResult, tool_args::parse_typed_projection,
};
use cua_driver_contract::{SetAgentCursorInput, ToolInput};
use serde_json::Value;

pub enum CursorCommand {
    Set {
        input: Box<SetAgentCursorInput>,
        motion: Value,
    },
    Get(String),
}

impl CursorCommand {
    pub fn set(mut args: Value) -> Result<Self, ToolResult> {
        if args.get("session").is_none() {
            if let Some(session) = cursor_session(&args) {
                args["session"] = session.into();
            }
        }
        let input: SetAgentCursorInput = parse_typed_projection("set_agent_cursor", &args)?;
        input.validate().map_err(ToolResult::error)?;
        let motion = args.get_mut("motion").map(Value::take).unwrap_or_default();
        Ok(Self::Set {
            input: Box::new(input),
            motion,
        })
    }

    pub fn get(args: &Value) -> Result<Self, ToolResult> {
        cursor_session(args)
            .map(|id| Self::Get(id.into()))
            .ok_or_else(|| ToolResult::error("A cursor session is required."))
    }
}
