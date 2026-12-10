// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
};
use serde_json::Value;

pub struct ListWindowsTool;

static DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn def() -> &'static ToolDef {
    DEF.get_or_init(|| ToolDef {
        name: "list_windows".into(),
        description: "List top-level windows known to WindowServer, including off-screen ones (minimized, other Space, hidden): without `pid`, normal windows (layer 0) and modal panels (visible, panel-sized layer-8 windows: alerts, open and save panels, app-modal dialogs); with `pid`, every layer. Use it to find a `pid` and `window_id` for get_window_state; filter with `app` or `pid`, because an unfiltered call lists every window on the host. AppKit-internal helper windows and the driver's own overlay are omitted. The window-sharing indicator macOS attaches to an app while something captures it is listed with kind \"window_sharing_indicator\"; it is not one of the app's windows, so skip it when picking one.\n\
            \n\
            Per record: window_id, pid, app_name, title, bounds, layer, z_index, is_on_screen, space_ids, current_space_id, on_current_space, and kind on a window-sharing indicator. For the frontmost window take the maximum integer z_index; null means stacking is unavailable, so do not infer it from array order.".into(),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "pid": {
                    "type": "integer",
                    "description": "Only this pid's windows, on every layer."
                },
                "app": {
                    "type": "string",
                    "description": cua_driver_core::tool_args::LIST_WINDOWS_APP_FILTER_DESCRIPTION
                },
                "on_screen_only": {
                    "type": "boolean",
                    "description": "Drop windows not on the current Space."
                }
            },
            "additionalProperties": false
        }),
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    })
}

#[async_trait]
impl Tool for ListWindowsTool {
    fn def(&self) -> &ToolDef {
        def()
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::tool_args::ArgsExt;
        let pid_filter: Option<i32> = args.opt_i64("pid").map(|v| v as i32);
        let on_screen_only = args.bool_or("on_screen_only", false);

        let enumeration = match pid_filter {
            Some(pid) => crate::windows::pid_windows_with_space_snapshot(pid, on_screen_only),
            None => crate::windows::listed_windows_with_space_snapshot(on_screen_only),
        };
        let current_space_id = enumeration.current_space_id;
        let mut windows = enumeration.windows;

        // The driver's own windows (the agent cursor overlay) are not targets.
        let own_pid = std::process::id() as i32;
        windows.retain(|w| w.pid != own_pid);
        if let Some(filter) = args.opt_str("app") {
            let mut owners = std::collections::HashMap::new();
            windows.retain(|w| {
                let (bundle_id, bundle_names) = owners.entry(w.pid).or_insert_with(|| {
                    (
                        crate::apps::bundle_id_for_pid(w.pid),
                        crate::apps::bundle_names_for_pid(w.pid),
                    )
                });
                let names: Vec<&str> = std::iter::once(w.app_name.as_str())
                    .chain(bundle_names.iter().map(String::as_str))
                    .collect();
                cua_driver_core::tool_args::app_filter_matches(
                    &filter,
                    &names,
                    bundle_id.as_deref(),
                )
            });
        }
        crate::windows::retain_ax_reachable(&mut windows, current_space_id);
        crate::windows::normalize_z_indices(&mut windows);

        let indicators = crate::windows::window_sharing_indicator_ids();
        let windows_json: Vec<Value> = windows
            .iter()
            .map(|w| classified_window_record_json(w, &indicators))
            .collect();

        ToolResult::text(format_window_list(&windows, &indicators)).with_structured(
            serde_json::json!({
                "windows": windows_json,
                "current_space_id": current_space_id
            }),
        )
    }
}

fn format_window_list(
    windows: &[crate::windows::WindowInfo],
    indicators: &std::collections::HashSet<u32>,
) -> String {
    let mut lines = vec![format!("Found {} window(s).", windows.len())];
    for w in windows {
        let title = if w.title.is_empty() {
            "(no title)".to_owned()
        } else {
            format!("\"{}\"", w.title)
        };
        let tag = if w.is_on_screen { "" } else { " [off-screen]" };
        let kind = if indicators.contains(&w.window_id) {
            " [window-sharing indicator]"
        } else {
            ""
        };
        lines.push(format!(
            "- {} (pid {}) {} [window_id: {}]{tag}{kind}",
            w.app_name, w.pid, title, w.window_id
        ));
    }
    lines.join("\n")
}

pub(super) fn window_record_json(w: &crate::windows::WindowInfo) -> Value {
    serde_json::json!({
        "window_id": w.window_id,
        "pid": w.pid,
        "app_name": w.app_name,
        "title": w.title,
        "bounds": {
            "x": w.bounds.x,
            "y": w.bounds.y,
            "width": w.bounds.width,
            "height": w.bounds.height
        },
        "layer": w.layer,
        "z_index": w.z_index,
        "is_on_screen": w.is_on_screen,
        "current_space_id": w.current_space_id,
        "on_current_space": w.on_current_space,
        "space_ids": w.space_ids,
    })
}

/// [`window_record_json`] plus `kind` when `w` is a window-sharing indicator.
fn classified_window_record_json(
    w: &crate::windows::WindowInfo,
    indicators: &std::collections::HashSet<u32>,
) -> Value {
    let mut record = window_record_json(w);
    if indicators.contains(&w.window_id) {
        record["kind"] = cua_driver_contract::WINDOW_KIND_SHARING_INDICATOR.into();
    }
    record
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filtered_windows_receive_contiguous_zero_based_z_indices() {
        let mut windows = vec![
            window(1, 100, "A", "front", true),
            window(2, 200, "B", "middle", true),
            window(3, 100, "A", "back", true),
        ];
        windows.retain(|window| window.pid == 100);

        crate::windows::normalize_z_indices(&mut windows);

        let z: Vec<_> = windows.iter().map(|window| window.z_index).collect();
        assert_eq!(z, [Some(1), Some(0)]);
    }

    #[test]
    fn window_record_includes_observed_z_index() {
        let window = crate::windows::WindowInfo {
            window_id: 42,
            pid: 123,
            app_name: "Example".into(),
            title: "Document".into(),
            bounds: crate::windows::WindowBounds {
                x: 1.0,
                y: 2.0,
                width: 300.0,
                height: 200.0,
            },
            layer: 0,
            z_index: Some(7),
            is_on_screen: true,
            current_space_id: Some(1),
            on_current_space: Some(true),
            space_ids: Some(vec![1]),
        };

        assert_eq!(window_record_json(&window)["z_index"], serde_json::json!(7));
        assert_eq!(
            window_record_json(&window)["current_space_id"],
            serde_json::json!(1)
        );
        assert_eq!(
            window_record_json(&window)["on_current_space"],
            serde_json::json!(true)
        );
    }

    fn window(
        window_id: u32,
        pid: i32,
        app: &str,
        title: &str,
        on_screen: bool,
    ) -> crate::windows::WindowInfo {
        crate::windows::WindowInfo {
            window_id,
            pid,
            app_name: app.into(),
            title: title.into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            layer: 0,
            z_index: Some(1),
            is_on_screen: on_screen,
            current_space_id: Some(1),
            on_current_space: Some(true),
            space_ids: Some(vec![1]),
        }
    }

    #[test]
    fn off_screen_window_record_has_null_z_index() {
        let window = crate::windows::WindowInfo {
            z_index: None,
            ..window(10701, 65305, "Calculator", "", false)
        };
        assert_eq!(
            window_record_json(&window)["z_index"],
            serde_json::Value::Null
        );
    }

    #[test]
    fn empty_list_keeps_the_count_only_header() {
        assert_eq!(
            format_window_list(&[], &Default::default()),
            "Found 0 window(s)."
        );
    }

    #[test]
    fn text_lists_one_row_per_window_with_ids_and_screen_state() {
        let text = format_window_list(
            &[
                window(10700, 65305, "Calculator", "Calculator", true),
                window(10701, 65305, "Calculator", "", false),
                window(10871, 65305, "Calculator", "Window", true),
            ],
            &std::collections::HashSet::from([10871]),
        );
        assert_eq!(
            text,
            "Found 3 window(s).\n\
             - Calculator (pid 65305) \"Calculator\" [window_id: 10700]\n\
             - Calculator (pid 65305) (no title) [window_id: 10701] [off-screen]\n\
             - Calculator (pid 65305) \"Window\" [window_id: 10871] [window-sharing indicator]"
        );
    }

    /// Issue #3909: the indicator row stays listed, tagged so callers can
    /// skip it; ordinary rows carry no kind.
    #[test]
    fn only_the_sharing_indicator_record_carries_a_kind() {
        let indicators = std::collections::HashSet::from([10871]);
        let indicator = window(10871, 758, "TextEdit", "Window", true);
        let document = window(10870, 758, "TextEdit", "Untitled", true);
        let tagged = classified_window_record_json(&indicator, &indicators);
        let plain = classified_window_record_json(&document, &indicators);
        assert_eq!(
            tagged["kind"],
            serde_json::json!("window_sharing_indicator")
        );
        assert_eq!(plain.get("kind"), None);
        let record: cua_driver_contract::WindowInfo =
            serde_json::from_value(tagged).expect("record matches the contract");
        assert_eq!(record.kind.as_deref(), Some("window_sharing_indicator"));
    }
}
