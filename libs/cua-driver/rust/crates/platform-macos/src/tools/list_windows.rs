// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_contract::{WINDOW_KIND_PASSIVE_POPUP, WINDOW_KIND_SHARING_INDICATOR};
use cua_driver_core::protocol::ToolResult;
use serde_json::Value;
use std::collections::HashMap;

type WindowKinds = HashMap<u32, &'static str>;

use cua_driver_core::os_backend::{WindowFilter, WindowList};

pub(super) fn windows(filter: WindowFilter) -> Result<WindowList, ToolResult> {
    let pid_filter = filter.pid.map(|v| v as i32);
    let on_screen_only = filter.on_screen_only;
    let enumeration = match pid_filter {
        Some(pid) => crate::windows::pid_windows_with_space_snapshot(pid, on_screen_only),
        None => crate::windows::listed_windows_with_space_snapshot(on_screen_only),
    };
    let current_space_id = enumeration.current_space_id;
    let mut windows = enumeration.windows;

    // The driver's own windows (the agent cursor overlay) are not targets.
    let own_pid = std::process::id() as i32;
    windows.retain(|w| w.pid != own_pid);
    if let Some(filter) = filter.app {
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
            cua_driver_core::tool_args::app_filter_matches(&filter, &names, bundle_id.as_deref())
        });
    }
    crate::windows::retain_ax_reachable(&mut windows, current_space_id);
    crate::windows::normalize_z_indices(&mut windows);

    let mut kinds = WindowKinds::new();
    for id in crate::events::passive_popup_ids(&windows) {
        kinds.insert(id, WINDOW_KIND_PASSIVE_POPUP);
    }
    for id in crate::windows::window_sharing_indicator_ids() {
        kinds.insert(id, WINDOW_KIND_SHARING_INDICATOR);
    }
    let windows_json: Vec<Value> = windows
        .iter()
        .map(|w| classified_window_record_json(w, &kinds))
        .collect();

    Ok(WindowList {
        records: windows_json,
        current_space_id,
        notes: Vec::new(),
    })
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

/// [`window_record_json`] plus `kind` for auxiliary surfaces.
fn classified_window_record_json(w: &crate::windows::WindowInfo, kinds: &WindowKinds) -> Value {
    let mut record = window_record_json(w);
    if let Some(&kind) = kinds.get(&w.window_id) {
        record["kind"] = kind.into();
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
    fn text_lists_one_row_per_window_with_ids_and_screen_state() {
        let format_window_list = |windows: &[crate::windows::WindowInfo], kinds: &WindowKinds| {
            WindowList {
                records: windows
                    .iter()
                    .map(|w| classified_window_record_json(w, kinds))
                    .collect(),
                ..Default::default()
            }
            .summary(cua_driver_contract::Platform::Macos)
        };
        let text = format_window_list(
            &[
                window(10700, 65305, "Calculator", "Calculator", true),
                window(10701, 65305, "Calculator", "", false),
                window(10871, 65305, "Calculator", "Window", true),
            ],
            &WindowKinds::from([(10871, WINDOW_KIND_SHARING_INDICATOR)]),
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
    fn only_auxiliary_windows_carry_a_kind() {
        let kinds = WindowKinds::from([
            (10871, WINDOW_KIND_SHARING_INDICATOR),
            (10872, WINDOW_KIND_PASSIVE_POPUP),
        ]);
        let indicator = window(10871, 758, "TextEdit", "Window", true);
        let document = window(10870, 758, "TextEdit", "Untitled", true);
        let popup = window(10872, 758, "Helium", "", true);
        let tagged = classified_window_record_json(&indicator, &kinds);
        let plain = classified_window_record_json(&document, &kinds);
        assert_eq!(
            classified_window_record_json(&popup, &kinds)["kind"],
            "passive_popup"
        );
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
