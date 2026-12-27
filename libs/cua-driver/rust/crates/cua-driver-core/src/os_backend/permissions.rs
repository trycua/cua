// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the OS lets the driver do, as each OS can say it.

use crate::{protocol::ToolResult, tool_args::ArgsExt};
use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PermissionRequest {
    /// Show the OS prompt for what is missing.
    pub prompt: bool,
    /// Take a real frame to see whether capture works. It can prompt.
    pub probe_capture: bool,
}

impl PermissionRequest {
    pub(crate) fn parse(args: &Value) -> Self {
        Self {
            prompt: args.bool_or("prompt", false),
            probe_capture: args.bool_or("probe_direct_capture", true),
        }
    }
}

/// What was found. Each OS has permissions of its own, so its adapter words
/// them, and publishes a record of its own.
#[derive(Debug)]
pub struct PermissionReport {
    text: String,
    facts: serde_json::Result<Value>,
}

impl PermissionReport {
    pub fn new(text: String, facts: impl Serialize) -> Self {
        let facts = serde_json::to_value(facts);
        Self { text, facts }
    }
}

impl From<PermissionReport> for ToolResult {
    fn from(report: PermissionReport) -> Self {
        Self::text(report.text).with_structured(report.facts.unwrap_or_default())
    }
}
