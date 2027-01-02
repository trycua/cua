// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Tools that only one OS has. Their schema, their parsing and their words
//! are here like everyone else's; an adapter does the native part.

mod agent_display;
mod parallel_drag;
mod window_report;
use crate::{
    os::{Extra, ExtraAnswer},
    protocol::ToolResult,
    wire::Operation,
    wire::ToolDef,
};
use serde_json::Value;

pub(crate) fn definition(operation: Operation) -> Option<ToolDef> {
    Some(match operation {
        Operation::AgentDisplay => agent_display::definition(),
        Operation::ParallelDrag => parallel_drag::definition(),
        Operation::WindowReport => window_report::definition(),
        _ => return None,
    })
}

pub(crate) fn parse(
    operation: Operation,
    args: &Value,
    session: Option<&str>,
) -> Result<Extra, ToolResult> {
    let command = match operation {
        Operation::AgentDisplay => Extra::AgentDisplay(agent_display::parse(args, session)?),
        Operation::ParallelDrag => Extra::ParallelDrag(parallel_drag::parse(args, session)?),
        _ => Extra::WindowReport {
            pid: window_report::parse(args)?,
        },
    };
    Ok(command)
}
pub(crate) fn answer(count: usize, answer: ExtraAnswer) -> ToolResult {
    match answer {
        ExtraAnswer::AgentDisplay(answer) => agent_display::answered(answer),
        ExtraAnswer::ParallelDrag(route) => parallel_drag::answered(count, route),
        ExtraAnswer::WindowReport(report) => window_report::answered(*report),
    }
}
