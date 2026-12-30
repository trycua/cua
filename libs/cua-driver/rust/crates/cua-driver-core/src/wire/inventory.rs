// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Public discovery metadata. Enforcement is determined by Restrictions.
use serde_json::{json, Value};
use std::sync::LazyLock;
static ADAPTERS: LazyLock<Value> = LazyLock::new(|| {
    serde_json::from_str(include_str!("adapters.json")).expect("adapter contract")
});
pub fn enforcement_adapter_inventory_json() -> Value {
    ADAPTERS.clone()
}
pub(crate) fn reviewed_class(tool: &str) -> Option<&'static str> {
    Some(match tool {
        "get_config"
        | "get_session"
        | "list_sessions"
        | "get_agent_cursor_state"
        | "get_recording_state"
        | "check_for_update"
        | "health_report"
        | "screen_lock"
        | "probe" => "r0",
        "click"
        | "hover"
        | "drag"
        | "scroll"
        | "parallel_mouse_drag"
        | "type_text"
        | "press_key"
        | "set_value"
        | "run_steps"
        | "invoke_menu"
        | "launch_app"
        | "bring_to_front"
        | "select_browser_tab"
        | "set_window_frame"
        | "start_session"
        | "end_session"
        | "set_agent_cursor"
        | "clipboard_write" => "r1",
        "clipboard_read"
        | "active_context"
        | "browser_window_tabs"
        | "list_apps"
        | "list_windows"
        | "debug_window_info"
        | "check_permissions"
        | "set_config"
        | "agent_display"
        | "start_recording"
        | "get_browser_state"
        | "browser_prepare"
        | "browser_cdp"
        | "parse_visual_regions"
        | "list_spaces"
        | "list_tcp_shares" => "r2",
        "create_space" | "fork_space" | "delete_space" | "stop_space" | "start_space"
        | "space_bash" | "share_tcp_port" | "stop_tcp_share" | "get_desktop_state"
        | "get_window_state" | "kill_app" | "stop_recording" => "r3",
        _ => return None,
    })
}
pub fn risk_metadata_json(tool: &str) -> Value {
    let class = reviewed_class(tool).unwrap_or("unclassified");
    let active = ADAPTERS.as_array().unwrap().iter().any(|a| {
        a["state"] == "active"
            && a["operations"]
                .as_array()
                .unwrap()
                .iter()
                .any(|n| n.as_str().unwrap().split('[').next() == Some(tool))
    });
    json!({"class":class,"enforcement":if active{"active"}else{"metadata_only"},"operation_sensitive":matches!(class,"r2"|"r3"|"r4"),"version":"1"})
}
