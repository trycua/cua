// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{protocol::ToolResult, wire::ToolDef};
use serde::Serialize;
use serde_json::{json, Value};

/// What the driver sees of one process's windows, in the terms its input
/// routing decides by.
#[derive(Clone, Debug, Default, Serialize)]
pub struct WindowReport {
    pub pid: u32,
    pub session_id: u32,
    pub daemon_pid: u32,
    pub daemon_session_id: u32,
    pub exe_path: Option<String>,
    pub exe_basename: Option<String>,
    pub exe_xaml_match: bool,
    pub exe_xaml_evidence: ToolkitEvidence,
    pub windows: Vec<ReportedWindow>,
    pub focused_element: Option<ReportedFocus>,
    /// The exe verdict also covers a process with no visible window.
    pub xaml_routing_recommended: bool,
}

#[derive(Clone, Copy, Debug, Default, Serialize)]
pub struct ToolkitEvidence {
    pub packaged_path: bool,
    pub xaml_descendant_class: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReportedWindow {
    pub hwnd: i64,
    pub class_name: Option<String>,
    pub title: Option<String>,
    pub xaml_class_match: bool,
    pub xaml_descendant_match: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct ReportedFocus {
    pub name: String,
    pub class_name: String,
    pub control_type_id: i32,
    pub supported_patterns: Vec<&'static str>,
    pub value_pattern_is_read_only: Option<bool>,
}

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
