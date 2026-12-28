// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::os::WindowReport;
use crate::{protocol::ToolResult, wire::ToolDef};
use serde_json::{json, Value};

pub(super) fn definition() -> ToolDef {
    ToolDef {
        name: "debug_window_info".into(),
        description: "Diagnostic: dump everything cua-driver sees about a pid's \
            top-level windows from the daemon's session perspective. Returns \
            window class names, owning .exe basename + path, and — when \
            CUIAutomation succeeds — the focused UIA element with the list of \
            patterns it supports (ValuePattern, InvokePattern, TextPattern, \
            TogglePattern, etc.). Used to design / debug input routing for \
            XAML / UWP / WinUI3 targets; see CUA-543."
            .into(),
        input_schema: json!({"type":"object","required":["pid"],"properties":{
            "pid":{"type":"integer","description":"PID of the process to inspect."}
        },"additionalProperties":false}),
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    }
}

pub(super) fn parse(args: &Value) -> Result<u32, ToolResult> {
    let pid = args["pid"].as_u64().and_then(|pid| u32::try_from(pid).ok());
    pid.filter(|pid| *pid > 0)
        .ok_or_else(|| ToolResult::error("debug_window_info: missing or invalid `pid`"))
}

pub(super) fn answered(report: WindowReport) -> ToolResult {
    let facts = json!(report);
    ToolResult::text(format!("{facts:#}")).with_structured(facts)
}
