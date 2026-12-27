// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::os_backend::{WindowFilter, WindowList};
use cua_driver_core::protocol::ToolResult;
use serde_json::Value;

pub(super) fn windows(filter: WindowFilter) -> Result<WindowList, ToolResult> {
    let pid_filter = filter.pid.map(|v| v as i32);
    let on_screen_only = filter.on_screen_only;
    let enumeration = match pid_filter {
        Some(pid) => crate::windows::pid_windows_with_space_snapshot(pid, on_screen_only),
        None => crate::windows::listed_windows_with_space_snapshot(on_screen_only),
    };
    windows_from_enumeration(
        filter.app,
        enumeration,
        crate::window_kind::classify_with_snapshots,
    )
}

fn windows_from_enumeration(
    app_filter: Option<String>,
    enumeration: crate::windows::WindowEnumeration,
    classify: impl FnOnce(
        &mut Vec<crate::windows::WindowInfo>,
        bool,
        Option<&[crate::windows::WindowDescription]>,
        Option<&[crate::windows::WindowDescription]>,
    ),
) -> Result<WindowList, ToolResult> {
    let current_space_id = enumeration.current_space_id;
    let cache_stamp = enumeration.cache_stamp;
    let all_descriptions = enumeration.all_descriptions;
    let on_screen_descriptions = enumeration.on_screen_descriptions;
    let mut windows = enumeration.windows;

    // The driver's own windows (the agent cursor overlay) are not targets.
    let own_pid = std::process::id() as i32;
    windows.retain(|w| w.pid != own_pid);
    if let Some(filter) = app_filter {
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
    classify(
        &mut windows,
        current_space_id.is_some(),
        all_descriptions.as_deref(),
        on_screen_descriptions.as_deref(),
    );
    crate::windows::normalize_z_indices(&mut windows);
    if let Some(stamp) = &cache_stamp {
        stamp.refresh();
    }

    Ok(WindowList {
        records: windows.iter().map(window_record_json).collect(),
        current_space_id,
        notes: Vec::new(),
    })
}

pub(super) fn window_record_json(w: &crate::windows::WindowInfo) -> Value {
    let mut record = serde_json::json!({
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
    });
    if let Some(tag) = w.kind.tag() {
        record["kind"] = tag.into();
    }
    record
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_contract::WindowKind;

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
            kind: WindowKind::Normal,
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
        let indicator = crate::windows::WindowInfo {
            kind: WindowKind::SharingIndicator,
            ..window(10871, 65305, "Calculator", "Window", true)
        };
        let windows = [
            window(10700, 65305, "Calculator", "Calculator", true),
            window(10701, 65305, "Calculator", "", false),
            indicator,
        ];
        let text = WindowList {
            records: windows.iter().map(window_record_json).collect(),
            ..Default::default()
        }
        .summary(cua_driver_contract::Platform::Macos);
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
        let tagged = |kind| {
            window_record_json(&crate::windows::WindowInfo {
                kind,
                ..window(10871, 758, "TextEdit", "Window", true)
            })
        };
        for kind in [WindowKind::Normal, WindowKind::ModalOrSheet] {
            assert_eq!(tagged(kind).get("kind"), None);
        }
        assert_eq!(tagged(WindowKind::TransientPopup)["kind"], "passive_popup");
        let tagged = tagged(WindowKind::SharingIndicator);
        let record: cua_driver_contract::WindowInfo =
            serde_json::from_value(tagged).expect("record matches the contract");
        assert_eq!(record.kind.as_deref(), Some("window_sharing_indicator"));
    }

    #[test]
    fn listing_visible_windows_does_not_warm_shareable_content_cache() {
        let enumeration = crate::windows::WindowEnumeration {
            windows: vec![
                window(1, 100, "A", "visible", true),
                window(2, std::process::id() as i32, "Self", "overlay", true),
            ],
            current_space_id: Some(1),
            all_descriptions: None,
            on_screen_descriptions: None,
            cache_stamp: None,
        };
        let list = windows_from_enumeration(None, enumeration, |_, _, _, _| {})
            .expect("window listing succeeds");
        assert_eq!(list.records.len(), 1);
        assert_eq!(list.records[0]["window_id"], 1);
        assert!(crate::capture::shareable_content_cache_is_idle_for_test());
    }

    #[test]
    fn windows_from_enumeration_stamps_cache_after_classify_without_reviving_invalidated() {
        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        crate::windows::invalidate_window_description_cache();
        let make_desc = |id| crate::windows::WindowDescription {
            window_id: id,
            pid: 100,
            app_name: "A".into(),
            title: "Win".into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 200.0,
                height: 200.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        let stamp = crate::windows::seed_expired_descriptions_with_stamp_for_test(vec![
            make_desc(0x7FFF_0401),
            make_desc(0x7FFF_0402),
        ]);
        // Both start expired before `windows_from_enumeration` completes.
        assert!(crate::windows::cached_window_description(0x7FFF_0401).is_none());
        let enumeration = crate::windows::WindowEnumeration {
            windows: vec![
                window(0x7FFF_0401, 100, "A", "kept", true),
                window(0x7FFF_0402, 100, "A", "closed", true),
            ],
            current_space_id: Some(1),
            all_descriptions: None,
            on_screen_descriptions: None,
            cache_stamp: Some(stamp),
        };
        windows_from_enumeration(None, enumeration, |_, _, _, _| {
            crate::windows::invalidate_window_description(0x7FFF_0402);
        })
        .expect("window listing succeeds");
        assert!(crate::windows::cached_window_description(0x7FFF_0401).is_some());
        assert!(crate::windows::cached_window_description(0x7FFF_0402).is_none());
    }

    #[test]
    fn windows_from_enumeration_forwards_on_screen_descriptions() {
        let on_screen = std::sync::Arc::from([crate::windows::WindowDescription {
            window_id: 99,
            pid: 200,
            app_name: "Service".into(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 14.0,
                height: 14.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        }]);
        let enumeration = crate::windows::WindowEnumeration {
            windows: vec![window(1, 100, "A", "visible", true)],
            current_space_id: Some(1),
            all_descriptions: None,
            on_screen_descriptions: Some(on_screen),
            cache_stamp: None,
        };
        let mut seen = None;
        windows_from_enumeration(None, enumeration, |_, _, all, on_scr| {
            assert!(all.is_none());
            seen = on_scr.map(|slice| slice.iter().map(|d| d.window_id).collect::<Vec<_>>());
        })
        .expect("window listing succeeds");
        assert_eq!(seen, Some(vec![99]));
    }
}
