// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native operations available on only one desktop.

use crate::action_record::ActionTransport;
use serde::Serialize;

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

/// Drags that run at the same time, each with a pointer of its own.
#[derive(Clone, Debug, PartialEq)]
pub struct ParallelDrag {
    pub caller_session: Option<String>,
    pub drags: Vec<PointerDrag>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PointerDrag {
    /// The session whose cursor makes the drag.
    pub session: Option<String>,
    pub window: u64,
    pub path: DragShape,
    /// `left`, `middle` or `right`.
    pub button: String,
    pub duration_ms: u64,
    /// `None` leaves it to the length of the path.
    pub steps: Option<usize>,
}

/// Window-local pixels, pressed at the first and released at the last.
#[derive(Clone, Debug, PartialEq)]
pub enum DragShape {
    Points(Vec<(f64, f64)>),
    /// `y(x)`, sampled.
    Function {
        expression: String,
        from: f64,
        to: f64,
        samples: u64,
    },
}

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
