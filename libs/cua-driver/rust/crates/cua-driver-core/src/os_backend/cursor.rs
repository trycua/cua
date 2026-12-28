// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Live cursor controls use the same public or transport session as input.
//! Saved cursor defaults do not enable the foreground overlay.

use crate::{protocol::ToolResult, tool_args::parse_typed_projection};
use cua_driver_contract::{SetAgentCursorInput, ToolInput};
use serde_json::Value;

pub enum CursorCommand {
    Set(Box<SetAgentCursorInput>),
    Get(String),
}

/// What a cursor control changed or found.
#[derive(Clone, Debug, PartialEq)]
pub enum CursorAnswer {
    Updated {
        session: String,
        label: Option<bool>,
        enabled: Option<bool>,
    },
    State {
        session: String,
        enabled: bool,
        label: bool,
        position: Option<(f64, f64)>,
    },
}

impl CursorCommand {
    pub fn set(mut args: Value, session: Option<&str>) -> Result<Self, ToolResult> {
        if let (Some(map), Some(id)) = (args.as_object_mut(), session) {
            map.insert("session".into(), id.into());
        }
        let input: SetAgentCursorInput = parse_typed_projection("set_agent_cursor", &args)?;
        input.validate().map_err(ToolResult::error)?;
        Ok(Self::Set(Box::new(input)))
    }

    pub fn get(session: Option<&str>) -> Result<Self, ToolResult> {
        session
            .map(|id| Self::Get(id.into()))
            .ok_or_else(|| ToolResult::error("A cursor session is required."))
    }
}
