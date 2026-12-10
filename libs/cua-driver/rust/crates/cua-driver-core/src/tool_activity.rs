// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Per-call activity hook: the platform shell learns that an agent is
//! working each time the registry dispatches a tool that reads or acts on
//! the desktop.
//!
//! macOS uses it to keep the display awake while an agent works, because the
//! screen saver and display sleep put the session behind the lock screen,
//! where no app's windows are reachable. Registered once by the platform
//! crate; a no-op when nothing is registered.

use std::sync::OnceLock;

type ToolActivityFn = Box<dyn Fn() + Send + Sync>;
static TOOL_ACTIVITY_FN: OnceLock<ToolActivityFn> = OnceLock::new();

/// Register the activity callback. Returns false when one is already set;
/// the first registration wins.
pub fn set_tool_activity_fn(f: impl Fn() + Send + Sync + 'static) -> bool {
    TOOL_ACTIVITY_FN.set(Box::new(f)).is_ok()
}

/// Report one dispatch of `tool`. Must stay cheap: it runs on every call.
pub fn note_tool_activity(tool: &str) {
    if !is_agent_work(tool) {
        return;
    }
    if let Some(f) = TOOL_ACTIVITY_FN.get() {
        f();
    }
}

/// Whether a call to `tool` means an agent is working on the desktop.
///
/// Status and configuration probes do not: a host app or monitor that polls
/// them (Cua Spaces asks `check_permissions` every few seconds while its
/// Driver page is open) would otherwise keep the display awake forever on
/// an idle Mac (#8769).
pub fn is_agent_work(tool: &str) -> bool {
    !matches!(
        tool,
        "check_permissions"
            | "health_report"
            | "get_config"
            | "get_session"
            | "list_sessions"
            | "check_for_update"
            | "get_guide"
            | "get_recording_state"
            | "get_agent_cursor_state"
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    thread_local! {
        static CALLS: Cell<u32> = const { Cell::new(0) };
    }

    /// Hook calls this thread made for one `tool`. The hook is process-wide,
    /// so the count is per thread to stay clear of other tests' dispatches.
    fn hook_calls_for(tool: &str) -> u32 {
        set_tool_activity_fn(|| CALLS.with(|calls| calls.set(calls.get() + 1)));
        CALLS.with(|calls| calls.set(0));
        note_tool_activity(tool);
        CALLS.with(Cell::get)
    }

    #[test]
    fn status_probes_do_not_report_activity_but_desktop_tools_do() {
        for probe in [
            "check_permissions",
            "health_report",
            "get_config",
            "get_session",
            "list_sessions",
            "check_for_update",
            "get_guide",
            "get_recording_state",
            "get_agent_cursor_state",
        ] {
            assert_eq!(hook_calls_for(probe), 0, "{probe}");
        }
        for tool in [
            "get_window_state",
            "get_desktop_state",
            "get_screen_size",
            "list_windows",
            "click",
            "type_text",
            "press_key",
            "launch_app",
            "start_session",
        ] {
            assert_eq!(hook_calls_for(tool), 1, "{tool}");
        }
    }
}
