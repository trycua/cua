// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::windows::WindowInfo;
use cua_driver_core::{
    accessibility::Frame,
    os_backend::{
        AppNames, Pid, WindowDetail, WindowId, WindowInventory, WindowRecord, WindowScope,
    },
};

impl From<&WindowInfo> for WindowRecord {
    fn from(window: &WindowInfo) -> Self {
        let bounds = &window.bounds;
        Self {
            id: WindowId(window.window_id.into()),
            pid: Some(Pid(window.pid as u32)),
            app: window.app_name.clone(),
            title: window.title.clone(),
            frame: Frame::Points([bounds.x, bounds.y, bounds.width, bounds.height]),
            on_screen: window.is_on_screen,
            z_index: window.z_index,
            native: WindowDetail::Macos {
                layer: window.layer,
                current_space: window.current_space_id,
                on_current_space: window.on_current_space,
                spaces: window.space_ids.clone(),
                kind: window.kind,
            },
        }
    }
}

pub(crate) fn list(scope: WindowScope<'_>) -> WindowInventory {
    let found = match scope.pid {
        Some(pid) => {
            crate::windows::pid_windows_with_space_snapshot(pid as i32, scope.on_screen_only)
        }
        None => crate::windows::listed_windows_with_space_snapshot(scope.on_screen_only),
    };
    let mut windows = found.windows;
    // Telling a popup from a window costs a query per window.
    windows.retain(|window| (scope.wanted)(window.pid as u32, &window.app_name));
    crate::window_kind::classify_with_snapshots(
        &mut windows,
        found.current_space_id.is_some(),
        found.all_descriptions.as_deref(),
        found.on_screen_descriptions.as_deref(),
    );
    WindowInventory {
        windows: windows.iter().map(Into::into).collect(),
        current_space: found.current_space_id,
        notes: Vec::new(),
    }
}

pub(crate) fn app_names(pid: u32) -> AppNames {
    AppNames {
        bundle_id: crate::apps::bundle_id_for_pid(pid as i32),
        names: crate::apps::bundle_names_for_pid(pid as i32),
    }
}
