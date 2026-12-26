// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What trajectory recording photographs and walks on Windows.

use crate::tools::backend::Native;
use crate::uia::snapshot::{SnapshotKind, UiaSnapshot};
use cua_driver_core::image_utils::CapturedImage;
use cua_driver_core::recording::{
    app_state_json, recorded_element, EvidenceSource, StateCaptureBudget, CAPTURE_FAILED,
    TARGET_UNAVAILABLE,
};
use serde_json::Value;
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    GetLastActivePopup, GetWindowThreadProcessId, IsWindow, IsWindowVisible,
};

/// Resolve the window whose application evidence should be captured. Keep a
/// live explicit HWND so occluded/background turns capture the exact target.
/// When an action closes a modal HWND, fall back to another top-level window
/// owned by the same pid for the post-action application state.
fn evidence_window(window_id: Option<u64>, pid: Option<i64>) -> Option<u64> {
    if let Some(window_id) = window_id {
        let hwnd = HWND(window_id as *mut _);
        if unsafe { IsWindow(Some(hwnd)) }.as_bool() {
            let popup = unsafe { GetLastActivePopup(hwnd) };
            if !unsafe { IsWindowEnabled(hwnd) }.as_bool()
                && popup != hwnd
                && unsafe { IsWindow(Some(popup)) }.as_bool()
                && unsafe { IsWindowVisible(popup) }.as_bool()
            {
                let mut popup_pid = 0;
                unsafe { GetWindowThreadProcessId(popup, Some(&mut popup_pid)) };
                if pid.and_then(|value| u32::try_from(value).ok()) == Some(popup_pid) {
                    return Some(popup.0 as u64);
                }
            }
            return Some(window_id);
        }
    }
    let pid = u32::try_from(pid?).ok()?;
    crate::win32::list_windows(Some(pid))
        .first()
        .map(|window| window.hwnd)
}

impl EvidenceSource for Native {
    fn screenshot(
        &self,
        window_id: Option<u64>,
        pid: Option<i64>,
    ) -> Result<CapturedImage, &'static str> {
        if window_id.is_none() && pid.is_none() {
            return crate::capture::screenshot_display_image().map_err(|_| CAPTURE_FAILED);
        }
        let hwnd = evidence_window(window_id, pid).ok_or(TARGET_UNAVAILABLE)?;
        match crate::capture::screenshot_window_image_with_occlusion(hwnd) {
            Ok((_, true)) => Err("background_occluded"),
            Ok((image, false)) => Ok(image),
            Err(error) if error.to_string().contains("minimized window") => Err("target_minimized"),
            Err(_) => Err(CAPTURE_FAILED),
        }
    }

    /// The walk runs under the shared `get_window_state` budget and reports
    /// the shared walk fields, so the turn evidence says when the tree is
    /// partial. A single UIA call is not interruptible; the recorder's
    /// backstop bounds it.
    fn app_state(
        &self,
        window_id: Option<u64>,
        pid: Option<i64>,
        budget: StateCaptureBudget,
    ) -> Option<Vec<u8>> {
        // The recorder runs this hook on its own state-capture thread.
        if let Err(error) = crate::dpi::use_per_monitor_v2_for_current_thread() {
            tracing::warn!(target: "recording", "application-state capture refused: {error}");
            return None;
        }
        let pid = u32::try_from(pid?).ok()?;
        let hwnd = evidence_window(window_id, Some(pid.into()))?;
        let mut walk = cua_driver_core::walk_budget::WalkBudget::new(
            budget.timeout_ms,
            crate::uia::DEFAULT_MAX_TOTAL_ELEMENTS,
        );
        let mut result =
            crate::uia::walk_tree_budgeted(hwnd, None, crate::uia::DEFAULT_MAX_DEPTH, &mut walk);
        let kind = if result.nodes.iter().any(|node| node.msaa_role.is_some()) {
            SnapshotKind::Msaa
        } else {
            SnapshotKind::Uia
        };
        let _native_payload = UiaSnapshot::from_nodes(&mut result.nodes, kind);
        let element_count = result
            .nodes
            .iter()
            .filter(|n| n.element_index.is_some())
            .count();
        app_state_json(
            i64::from(pid),
            hwnd,
            element_count,
            &result.tree_markdown,
            &walk.outcome(),
        )
    }

    fn element(
        &self,
        pid: i64,
        args: &Value,
        capture_point: bool,
    ) -> Option<(u64, Option<(f64, f64)>)> {
        let pid = u32::try_from(pid).ok()?;
        recorded_element(
            &self.state.snapshots,
            pid as i32,
            args,
            capture_point,
            |window_id, _, element| {
                element.rect?;
                let crate::win32::PidWindowLookup::Found(window) =
                    crate::win32::lookup_window_for_pid(pid, window_id)
                else {
                    return None;
                };
                let (sx, sy) = element.center;
                Some((
                    f64::from(sx) - f64::from(window.x),
                    f64::from(sy) - f64::from(window.y),
                ))
            },
        )
    }
}
