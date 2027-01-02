// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{
    command::Call,
    command::DeliveryMode,
    engine::apps::WindowFilter,
    os::{Os, Refusal, WindowInventory, WindowRecord, WindowScope},
    security_prompt::PromptInput,
    tool_args::app_filter_matches,
    wire,
};
use std::{cell::RefCell, collections::HashMap};

pub struct Menu {
    pub pid: u32,
    pub window_id: u64,
    pub path: Vec<String>,
    pub delivery: DeliveryMode,
    pub prompt: PromptInput,
    /// See [`Call::automation_prompts`].
    pub automation_prompts: bool,
}

pub struct ActivateWindow {
    pub pid: u32,
    pub window_id: Option<u64>,
    pub call: Call,
}

pub(crate) async fn list<B: Os>(os: &B, filter: WindowFilter) -> Result<WindowInventory, Refusal> {
    let os = os.clone();
    crate::desktop_state::spawn_blocking(move || inventory(&os, &filter))
        .await
        .map_err(Refusal::task)?
}

fn inventory<B: Os>(os: &B, filter: &WindowFilter) -> Result<WindowInventory, Refusal> {
    let names = RefCell::new(HashMap::new());
    let (own, can) = (std::process::id(), os.capabilities());
    let wanted = |pid: u32, app: &str| {
        // The driver's own windows (the agent cursor overlay) are no targets.
        if pid == own && !can.lists_own_windows {
            return false;
        }
        let Some(filter) = &filter.app else {
            return true;
        };
        let mut names = names.borrow_mut();
        let known = names.entry(pid).or_insert_with(|| os.app_bundle(pid));
        let named: Vec<_> = std::iter::once(app)
            .chain(known.names.iter().map(String::as_str))
            .collect();
        app_filter_matches(filter, &named, known.bundle_id.as_deref())
    };
    let mut found = os.windows(WindowScope {
        pid: filter.pid,
        on_screen_only: filter.on_screen_only,
        wanted: &wanted,
    })?;
    found.windows.retain(|window| {
        (window.on_screen || !filter.on_screen_only)
            && wanted(window.pid.map_or(0, |pid| pid.0), &window.app)
    });
    dense_z(&mut found.windows);
    if let Some(pid) = filter.pid.filter(|_| found.windows.is_empty()) {
        if let Some(front) = B::TARGETS.and_then(|t| t.front_app) {
            found.notes.push(wire::no_window_of(pid, Some(front())));
        }
    }
    Ok(found)
}

/// Renumber the windows whose order is known from 0 without gaps, highest in
/// front. Adapters number before the filters ran, and by their own values.
/// Equal values keep their place in the list, which is front to back.
pub(crate) fn dense_z(windows: &mut [WindowRecord]) {
    let mut order: Vec<_> = (0..windows.len())
        .filter(|&slot| windows[slot].z_index.is_some())
        .collect();
    order.sort_by_key(|&slot| (windows[slot].z_index, std::cmp::Reverse(slot)));
    for (z, slot) in order.into_iter().enumerate() {
        windows[slot].z_index = Some(z);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::os::OsCapabilities;
    use serde_json::{json, Value};

    #[test]
    fn menu_trims_labels_and_rejects_empty_or_unbounded_paths() {
        let parse = |path: Value| {
            Menu::parse(json!({"pid":1, "path":path}), |pid| {
                Some(u64::from(pid) + 1)
            })
        };
        let menu = parse(json!([" Window ", " Left "])).unwrap();
        assert_eq!(menu.path, ["Window", "Left"]);
        assert_eq!(menu.window_id, 2, "a pid alone means the app's own window");
        for path in [json!([]), json!(["Window", "  "]), json!(vec!["X"; 17])] {
            assert!(parse(path).is_err());
        }
    }

    #[test]
    fn native_target_width_and_legacy_pid_rules_apply_before_activation() {
        let parse = |os: &OsCapabilities, args: Value| ActivateWindow::parse(&args, os);
        let window = json!({"pid":42,"window_id":1u64<<32});
        assert!(parse(&OsCapabilities::MACOS, window.clone()).is_err());
        assert_eq!(
            parse(&OsCapabilities::WINDOWS, window).unwrap().window_id,
            Some(1u64 << 32)
        );
        assert_eq!(
            parse(&OsCapabilities::LINUX, json!({"window_id":8}))
                .unwrap()
                .pid,
            0
        );
        for os in [
            OsCapabilities::LINUX,
            OsCapabilities::MACOS,
            OsCapabilities::WINDOWS,
        ] {
            for value in [json!(0), json!(-1), json!(null), json!("oops")] {
                assert!(parse(&os, json!({"pid":value})).is_err());
                assert!(parse(&os, json!({"pid":42,"window_id":value})).is_err());
            }
        }
    }

    #[test]
    fn order_is_dense_from_zero_and_unknown_order_stays_unknown() {
        use crate::os::{Pid, WindowDetail, WindowId};
        let rank = |order: &[Option<usize>]| {
            let mut windows: Vec<_> = order
                .iter()
                .map(|&z_index| WindowRecord {
                    id: WindowId(1),
                    pid: Some(Pid(1)),
                    app: String::new(),
                    title: String::new(),
                    frame: crate::accessibility::Frame::Pixels(0, 0, 1, 1),
                    on_screen: true,
                    z_index,
                    native: WindowDetail::Linux,
                })
                .collect();
            dense_z(&mut windows);
            windows.iter().map(|w| w.z_index).collect::<Vec<_>>()
        };
        assert_eq!(
            rank(&[Some(0), Some(4), None, Some(9)]),
            [Some(0), Some(1), None, Some(2)]
        );
        assert_eq!(
            rank(&[Some(7), Some(7), Some(2)]),
            [Some(2), Some(1), Some(0)]
        );
        assert_eq!(rank(&[None, None]), [None, None]);
    }
}
