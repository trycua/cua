// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An uncached WindowServer inventory fences the system-tool fallback.
//! Windows and displays use the same global, signed point coordinates.

use cua_driver_core::{
    accessibility::Frame, capture_filter::CaptureWindow, os::RawCapture, CaptureFilter,
};
use std::collections::HashMap;

pub(super) fn surfaces(policy: &CaptureFilter) -> anyhow::Result<Vec<CaptureWindow>> {
    let visible = crate::windows::visible_surfaces(policy.include_window_ids.is_empty())
        .ok_or_else(|| CaptureFilter::unavailable("Cannot verify the WindowServer inventory"))?;
    let mut bundles = HashMap::new();
    let mut windows = Vec::new();
    for window in visible {
        let b = window.bounds;
        if b.width == 0. || b.height == 0. {
            continue;
        }
        let mut identifiers = vec![window.app_name];
        if !policy.exclude_bundle_ids.is_empty() {
            let bundle = bundles
                .entry(window.pid)
                .or_insert_with(|| crate::apps::bundle_id_for_pid(window.pid));
            identifiers.extend(bundle.clone());
        }
        windows.push(CaptureWindow {
            id: window.window_id.into(),
            pid: Some(window.pid as u32),
            identifiers,
            bounds: Frame::Points([b.x, b.y, b.width, b.height]),
        });
    }
    Ok(windows)
}

/// Mask before any downsampling or delivery. A changed protected rectangle
/// cannot be placed in the captured frame with certainty, so discard it.
pub(super) fn masked(
    id: u32,
    policy: &CaptureFilter,
    capture: impl FnOnce() -> anyhow::Result<RawCapture>,
) -> anyhow::Result<RawCapture> {
    policy.validate()?;
    let b = super::displays::bounds(id);
    let before = surfaces(policy)?;
    let mut shot = capture()?;
    let after = surfaces(policy)?;
    if b != super::displays::bounds(id) {
        return Err(CaptureFilter::unavailable(
            "Display configuration changed during filtered capture",
        )
        .into());
    }
    policy.mask_stable(
        &mut shot.image,
        Frame::Points([b.x, b.y, b.width, b.height]),
        &before,
        &after,
    )?;
    Ok(shot)
}

#[cfg(test)]
mod tests;
