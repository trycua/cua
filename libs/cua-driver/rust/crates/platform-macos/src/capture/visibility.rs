// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An uncached WindowServer inventory fences the system-tool fallback.
//! Windows and displays use the same global, signed point coordinates.

use crate::windows::WindowDescription;
use cua_driver_core::{
    accessibility::Frame,
    capture_filter::{CaptureWindow, InputSurface},
    os::{RawCapture, Refusal},
    CaptureFilter,
};
use std::collections::HashMap;

pub(super) fn surfaces(policy: &CaptureFilter) -> anyhow::Result<Vec<CaptureWindow>> {
    // Include desktop elements whenever their owner could be excluded.
    let desktop = policy.include_window_ids.is_empty() || policy.has_exclusions();
    Ok(front_to_back(inventory(desktop)?, policy))
}

fn inventory(desktop: bool) -> Result<Vec<WindowDescription>, Refusal> {
    crate::windows::visible_surfaces(desktop)
        .ok_or_else(|| CaptureFilter::unavailable("Cannot verify the WindowServer inventory"))
}

/// The same inventory for desktop input: every layer, so floating panels,
/// menu-bar extras and open menus count as well as ordinary windows.
pub(crate) fn input_surfaces(policy: &CaptureFilter) -> Result<Vec<InputSurface>, Refusal> {
    let visible = inventory(true)?;
    // A session with a screen always shows a desktop or a menu bar.
    if visible.is_empty() {
        return Err(CaptureFilter::unavailable("WindowServer lists no windows"));
    }
    Ok(receivers(visible, policy, |x, y, below| {
        crate::input::skylight::window_at_point_below(x, y, below)
    }))
}

/// `hit` is the WindowServer's own hit test: the first window under a point
/// and behind another that takes the mouse there.
fn receivers(
    visible: Vec<WindowDescription>,
    policy: &CaptureFilter,
    hit: impl Fn(f64, f64, u32) -> Option<u32>,
) -> Vec<InputSurface> {
    let mut above = 0;
    let absorbing: Vec<_> = visible
        .iter()
        .filter_map(|window| {
            let in_front = std::mem::replace(&mut above, window.window_id);
            // A panel or menu may let clicks through in places, and so may a
            // translucent window. An ordinary opaque one does as a whole, if
            // its app says so, which only the hit test tells.
            let plain = window.layer == 0 && window.alpha >= 1.;
            let b = &window.bounds;
            let (x, y) = (b.x + b.width / 2., b.y + b.height / 2.);
            (plain && hit(x, y, in_front) == Some(window.window_id)).then_some(window.window_id)
        })
        .collect();
    front_to_back(visible, policy)
        .into_iter()
        .enumerate()
        .map(|(place, window)| InputSurface {
            depth: Some(place),
            absorbs: absorbing.iter().any(|id| u64::from(*id) == window.id),
            window,
        })
        .collect()
}

/// CGWindowListCopyWindowInfo already returns on-screen windows front first.
/// Keep that order, including untitled windows and windows on other layers.
fn front_to_back(visible: Vec<WindowDescription>, policy: &CaptureFilter) -> Vec<CaptureWindow> {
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
    windows
}

/// Mask before any downsampling or delivery. Discard the frame if the
/// geometry or stacking order needed to place the mask changed.
pub(super) fn masked(
    id: u32,
    policy: &CaptureFilter,
    capture: impl FnOnce() -> anyhow::Result<RawCapture>,
) -> anyhow::Result<RawCapture> {
    policy.validate()?;
    if policy.include_menu_bar {
        // Only a native capture can take the menu bar out again.
        return Err(CaptureFilter::unavailable(
            "Cannot verify the menu bar without ScreenCaptureKit",
        )
        .into());
    }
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
