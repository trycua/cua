// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::windows::WindowInfo;
use cua_driver_core::{
    accessibility::Frame,
    os::{AppNames, Pid, WindowDetail, WindowId, WindowInventory, WindowRecord, WindowScope},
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

fn order(windows: &mut [WindowInfo]) {
    crate::windows::normalize_z_indices(windows);
    // Keep auxiliary windows (sharing indicators, passive popups) listed with
    // their original stacking `z_index`, while ordering targetable windows
    // (`Normal` and `ModalOrSheet`) ahead of them in array order.
    windows.sort_by_key(|w| !w.kind.is_target());
}

pub(crate) fn list(scope: WindowScope<'_>) -> WindowInventory {
    let pid = scope.pid.map(|pid| pid as i32);
    if let Some(target_pid) = pid {
        crate::windows::prewarm_panel_service_for_pid(target_pid);
    } else {
        crate::windows::prewarm_panel_service_if_single();
    }
    let found = crate::windows::listed_windows(pid, scope.on_screen_only);
    let mut windows = found.windows;
    // Telling a popup from a window costs a query per window.
    windows.retain(|window| (scope.wanted)(window.pid as u32, &window.app_name));
    crate::window_kind::classify(
        &mut windows,
        found.current_space_id.is_some(),
        &found.described,
        !scope.on_screen_only,
    );
    order(&mut windows);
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

/// The NSWorkspace activation observer invalidates the process cache. Refresh
/// it here as the workspace's frontmostApplication can lag off the main loop.
pub(super) fn frontmost() -> Option<cua_driver_core::active_context::Frontmost> {
    use cua_driver_core::{accessibility::Frame, active_context::Frontmost, ActiveContext};
    let pid = crate::apps::frontmost_pid_fresh().filter(|&pid| pid > 0)?;
    let window = crate::windows::visible_surfaces(false)?
        .into_iter()
        .find(|w| {
            w.pid == pid
                && w.layer == 0
                && w.alpha > 0.
                && w.bounds.width > 0.
                && w.bounds.height > 0.
        });
    let app = app_names(pid as u32);
    let app_name = window
        .as_ref()
        .map(|w| w.app_name.clone())
        .filter(|s| !s.is_empty())
        .or_else(|| app.names.first().cloned());
    let bounds = window.as_ref().map(|w| {
        let b = &w.bounds;
        Frame::Points([b.x, b.y, b.width, b.height])
    });
    if crate::apps::frontmost_pid_fresh() != Some(pid) {
        return None;
    }
    Some(Frontmost {
        hosted_pid: None,
        context: ActiveContext {
            frontmost_pid: Some(pid as u32),
            frontmost_window_id: window.as_ref().map(|w| w.window_id.into()),
            app_name,
            bundle_id: app.bundle_id,
            window_title: window.map(|w| w.title).filter(|s| !s.is_empty()),
            ..Default::default()
        },
        aliases: app.names,
        bounds,
    })
}

/// Never enumerate AXWindows or AXChildren. Tie the optional document to the
/// exact WindowServer surface, even if focus changes during the read.
pub(super) fn document(pid: i32, window: u32) -> Option<String> {
    use crate::ax::bindings::{
        ax_get_window_id, copy_element_attr, copy_string_attr, copy_url_attr, Ax,
    };
    if !crate::permissions::status::accessibility_granted() {
        return None;
    }
    const TIMEOUT: f32 = 0.002;
    let app = Ax::app_within(pid, TIMEOUT)?;
    // SAFETY: both elements are retained by their Ax guards through the read.
    unsafe {
        let focused = copy_element_attr(*app, "AXFocusedWindow")?;
        focused.set_timeout(TIMEOUT);
        if ax_get_window_id(*focused) != Some(window) {
            return None;
        }
        copy_string_attr(*focused, "AXDocument")
            .filter(|s| !s.is_empty())
            .or_else(|| copy_url_attr(*focused))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::{fixture, listed};
    use cua_driver_contract::WindowKind;

    fn window(id: u32, pid: i32, title: &str, on_screen: bool) -> WindowInfo {
        let mut desc = fixture(id, pid, 0, [0.0, 0.0, 800.0, 600.0]);
        desc.app_name = "Browser".into();
        desc.title = title.into();
        desc.is_on_screen = on_screen;
        listed(desc)
    }

    #[test]
    fn targetable_windows_precede_auxiliary_kinds_with_z_index_preserved() {
        let mut pill = window(201, 500, "Window", true);
        pill.bounds.width = 66.0;
        pill.bounds.height = 20.0;
        pill.z_index = Some(40);
        pill.kind = WindowKind::SharingIndicator;

        let mut popup = window(202, 500, "", true);
        popup.z_index = Some(30);
        popup.kind = WindowKind::TransientPopup;

        let mut modal = window(101, 500, "Save", true);
        modal.z_index = Some(20);
        modal.kind = WindowKind::ModalOrSheet;

        let mut main_front = window(102, 500, "Document", true);
        main_front.z_index = Some(10);

        let mut main_back = window(103, 500, "Notes", true);
        main_back.z_index = Some(5);

        let mut off_screen = window(104, 500, "Minimized", false);
        off_screen.z_index = None;

        let mut windows = vec![pill, popup, modal, main_front, main_back, off_screen];
        order(&mut windows);

        let summary: Vec<_> = windows
            .iter()
            .map(WindowRecord::from)
            .map(|r| {
                let WindowDetail::Macos { kind, .. } = r.native else {
                    panic!("expected macOS window detail");
                };
                (r.id.0, r.z_index, kind)
            })
            .collect();
        assert_eq!(
            summary,
            vec![
                (101, Some(2), WindowKind::ModalOrSheet),
                (102, Some(1), WindowKind::Normal),
                (103, Some(0), WindowKind::Normal),
                (104, None, WindowKind::Normal),
                (201, Some(4), WindowKind::SharingIndicator),
                (202, Some(3), WindowKind::TransientPopup),
            ]
        );
    }
}
