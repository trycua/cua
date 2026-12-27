// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What trajectory recording photographs and walks on macOS.

use crate::ax::bindings::{element_screen_center, AXUIElementRef};
use crate::tools::backend::Native;
use cua_driver_core::image_utils::CapturedImage;
use cua_driver_core::recording::{
    app_state_json, recorded_element, EvidenceSource, StateCaptureBudget, CAPTURE_FAILED,
};
use serde_json::Value;

impl EvidenceSource for Native {
    fn screenshot(
        &self,
        window_id: Option<u64>,
        pid: Option<i64>,
    ) -> Result<CapturedImage, &'static str> {
        let main_window = |pid: i64| {
            let window_id = crate::windows::resolve_main_window_id(pid as i32).ok()?;
            crate::capture::screenshot_window_image(window_id).ok()
        };
        match (window_id, pid) {
            // An action can dismiss the very window it targeted (Escape sent to
            // a save sheet's own id closes the sheet). The "after" evidence is
            // then the app's remaining main window, not a missing image.
            (Some(window_id), _) => crate::capture::screenshot_window_image(window_id as u32)
                .ok()
                .or_else(|| pid.and_then(main_window)),
            (None, Some(pid)) => main_window(pid),
            (None, None) => crate::capture::screenshot_display_image().ok(),
        }
        .ok_or(CAPTURE_FAILED)
    }

    /// The walk shares the `get_window_state` budget semantics: it stops when
    /// `budget.timeout_ms` runs out and reports the shared walk fields so the
    /// turn evidence can say the tree is partial.
    fn app_state(
        &self,
        window_id: Option<u64>,
        pid: Option<i64>,
        budget: StateCaptureBudget,
    ) -> Option<Vec<u8>> {
        let pid = i32::try_from(pid?).ok()?;
        let resolved_wid = match window_id {
            Some(w) => u32::try_from(w).ok()?,
            None => crate::windows::resolve_main_window_id(pid).ok()?,
        };
        let owner = crate::windows::resolve_window_owner(pid, resolved_wid);
        let result = crate::ax::tree::walk_tree_reaching(
            pid,
            Some((resolved_wid, owner)),
            None,
            crate::ax::tree::DEFAULT_MAX_DEPTH,
            cua_driver_core::walk_budget::WalkBudget::new(
                budget.timeout_ms,
                crate::ax::tree::DEFAULT_MAX_ELEMENTS,
            ),
            // The rows in view, like an ordinary `get_window_state` read.
            false,
            crate::ax::tree::WalkPacing::Snapshot,
        );
        let element_count = result
            .nodes
            .iter()
            .filter(|node| node.element_index.is_some())
            .count();
        app_state_json(
            i64::from(pid),
            u64::from(resolved_wid),
            element_count,
            &result.tree_markdown,
            &result.walk,
        )
    }

    fn element(
        &self,
        pid: i64,
        args: &Value,
        capture_point: bool,
    ) -> Option<(u64, Option<(f64, f64)>)> {
        recorded_element(
            &self.state.snapshots,
            i32::try_from(pid).ok()?,
            args,
            capture_point,
            |window_id, _, element| {
                let (sx, sy) =
                    unsafe { element_screen_center(element.as_ptr() as AXUIElementRef) }?;
                let frame =
                    crate::tools::px_frame::resolve_window_px_frame(u32::try_from(window_id).ok()?)
                        .ok()?;
                Some((
                    (sx - frame.bounds.x) * frame.scale,
                    (sy - frame.bounds.y) * frame.scale,
                ))
            },
        )
    }
}
