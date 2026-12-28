// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Tools that only one OS has. Their schema, their parsing and their words
//! are here like everyone else's; an adapter does the native part.

mod agent_display;
mod parallel_drag;
mod window_report;
pub use agent_display::*;
pub use parallel_drag::*;
pub use window_report::*;

use crate::{
    action_record::ActionTransport,
    os_backend::{Operation, OsBackend},
    protocol::ToolResult,
    tool::ToolDef,
};
use serde_json::Value;

/// What such a tool asks of the adapter.
pub enum Extra {
    AgentDisplay(DisplayCommand),
    ParallelDrag(ParallelDrag),
    WindowReport { pid: u32 },
}

/// What the adapter did or found.
pub enum ExtraAnswer {
    AgentDisplay(DisplayAnswer),
    /// The gestures went out by this route.
    ParallelDrag(ActionTransport),
    WindowReport(Box<WindowReport>),
}

pub(crate) fn definition(operation: Operation) -> Option<ToolDef> {
    Some(match operation {
        Operation::AgentDisplay => agent_display::definition(),
        Operation::ParallelDrag => parallel_drag::definition(),
        Operation::WindowReport => window_report::definition(),
        _ => return None,
    })
}

pub(crate) async fn run<B: OsBackend>(
    os: &B,
    operation: Operation,
    args: &Value,
) -> Result<ToolResult, ToolResult> {
    let mut count = 0;
    let command = match operation {
        Operation::AgentDisplay => Extra::AgentDisplay(agent_display::parse(args)?),
        Operation::ParallelDrag => {
            let drags = parallel_drag::parse(args)?;
            count = drags.drags.len();
            Extra::ParallelDrag(drags)
        }
        _ => Extra::WindowReport {
            pid: window_report::parse(args)?,
        },
    };
    Ok(match os.extra(command).await? {
        ExtraAnswer::AgentDisplay(answer) => agent_display::answered(answer),
        ExtraAnswer::ParallelDrag(route) => parallel_drag::answered(count, route),
        ExtraAnswer::WindowReport(report) => window_report::answered(*report),
    })
}
