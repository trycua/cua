// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What trajectory recording photographs and walks on Linux.

use crate::tools::backend::Native;
use cua_driver_core::image_utils::CapturedImage;
use cua_driver_core::recording::{
    recorded_element, video::ffmpeg::FfmpegVideoBackendFactory, EvidenceSource, StateCaptureBudget,
    CAPTURE_FAILED, TARGET_UNAVAILABLE,
};
use cua_driver_core::video::{VideoBackend, VideoBackendFactory};
use serde_json::Value;

pub(crate) struct LinuxVideoBackendFactory;

impl VideoBackendFactory for LinuxVideoBackendFactory {
    fn start(&self, output_path: &std::path::Path) -> anyhow::Result<Box<dyn VideoBackend>> {
        if crate::wayland::is_wayland() {
            crate::video_wayland::WaylandVideoBackendFactory.start(output_path)
        } else {
            FfmpegVideoBackendFactory.start(output_path)
        }
    }
}

impl EvidenceSource for Native {
    fn screenshot(
        &self,
        window_id: Option<u64>,
        pid: Option<i64>,
    ) -> Result<CapturedImage, &'static str> {
        let desktop = crate::desktop::desktop();
        let window = |xid| desktop.capture_window(xid, None).ok();
        let pid = pid.and_then(|pid| u32::try_from(pid).ok());
        let windows = || crate::wayland::list_windows_dispatch(pid);
        let main_window = match (window_id, pid) {
            // A pid with no window has nothing to photograph. Name that outcome
            // instead of reporting a capture failure, so a deliberate no-window
            // turn is told apart from a broken capture path.
            (None, Some(_)) => Some(windows().first().ok_or(TARGET_UNAVAILABLE)?.xid),
            _ => None,
        };
        let image = match window_id.or(main_window) {
            // Wayland surface ids are connection-scoped, so a later recording hook
            // cannot safely re-attest the action call's per-window crop. Preserve
            // ownership by recording the compositor's complete rendered output.
            Some(xid) if !crate::wayland::is_wayland() => window(xid).or_else(|| {
                // An action can dismiss the dialog it targeted; when that window is
                // gone or unmapped, capture the surviving window owned by the same pid.
                pid?;
                window(fallback_window_if_closed(&windows(), window_id?)?)
            }),
            _ => desktop.capture_display().ok().map(|(image, _)| image),
        };
        image.ok_or(CAPTURE_FAILED)
    }

    /// The walk runs under the shared `get_window_state` budget and reports
    /// the shared walk fields, so the turn evidence says when the tree is
    /// partial.
    fn app_state(
        &self,
        window_id: Option<u64>,
        pid: Option<i64>,
        budget: StateCaptureBudget,
    ) -> Option<Vec<u8>> {
        let pid = u32::try_from(pid?).ok()?;
        let window_id = if crate::wayland::is_inject_mode() {
            // Most injected actions already carry the protocol-verified window id.
            // Process-scoped setup calls such as browser_prepare do not, so resolve
            // their single target here instead of classifying required AX evidence
            // as a capture failure.
            match window_id {
                Some(window_id) => window_id,
                None => resolve_window_for_recording(pid, None)?.xid,
            }
        } else {
            let resolved = resolve_window_for_recording(pid, window_id);
            match (resolved, window_id) {
                (Some(window), _) if window.is_on_screen || crate::wayland::is_wayland() => {
                    window.xid
                }
                (resolved, Some(requested)) if !crate::wayland::is_wayland() => {
                    // An action can dismiss the dialog it targeted; when that window
                    // is gone or unmapped, capture the surviving window of the pid.
                    let windows = crate::wayland::list_windows_dispatch(Some(pid));
                    fallback_window_if_closed(&windows, requested)
                        .or_else(|| resolved.map(|window| window.xid))?
                }
                (Some(window), _) => window.xid,
                (None, _) => return None,
            }
        };
        let timeout = std::time::Duration::from_millis(budget.timeout_ms);
        let result = if crate::wayland::is_inject_mode() {
            // One attempt per call: the shared recorder retries an empty walk with
            // bounded backoff and a longer budget (see `capture_state_with_retry`).
            crate::atspi::walk_tree_for_recording(pid, window_id, timeout)
        } else {
            crate::atspi::walk_tree_bounded_within(pid, window_id, None, None, None, timeout)
        };
        if result.nodes.is_empty() || result.tree_markdown.trim().is_empty() {
            return None;
        }
        let element_count = result
            .nodes
            .iter()
            .filter(|node| node.element_index.is_some())
            .count();
        let mut payload = serde_json::json!({
            "pid": pid,
            "window_id": window_id,
            "element_count": element_count,
            "tree_markdown": result.tree_markdown,
            // The shared walk fields (see cua_driver_core::walk_budget).
            "truncated": result.truncated,
            "nodes_visited": result.nodes_visited,
            "nodes_pending": result.nodes_pending,
            "walk_elapsed_ms": result.elapsed_ms as u64,
            "timeout_ms": budget.timeout_ms,
        });
        if let Some(reason) = result.truncation_reason {
            payload["truncation_reason"] = serde_json::json!(reason);
        }
        serde_json::to_vec_pretty(&payload).ok()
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
                let point = move || element_window_local_xy(window_id, pid, element);
                if tokio::runtime::Handle::try_current().is_ok() {
                    std::thread::spawn(point).join().ok().flatten()
                } else {
                    point()
                }
            },
        )
    }

    fn pixel_point(
        &self,
        args: &Value,
        window_id: Option<u64>,
        pid: Option<i64>,
        mut x: f64,
        mut y: f64,
    ) -> Option<(f64, f64)> {
        if !crate::wayland::compositor::records_desktop() {
            return Some((x, y));
        }
        if let Some(pid) = pid {
            // Match the action's screenshot scale before mapping into the recording.
            if let Ok(ratio) = self.state.snapshots.screenshot_scale(
                u32::try_from(pid).ok()? as i32,
                args["window_id"].as_u64(),
                &cua_driver_core::call::Call::parse(args),
            ) {
                x *= ratio;
                y *= ratio;
            }
        }
        desktop_pixel_recording_point(window_id, pid, x, y)
    }
}

fn element_window_local_xy(
    window_id: u64,
    pid: i64,
    element: crate::atspi::snapshot::CachedElement,
) -> Option<(f64, f64)> {
    let pid = u32::try_from(pid).ok()?;
    // A different session may have read the window since. Use only the
    // retained snapshot's frame or this exact object's extents.
    let (screen_x, screen_y, width, height) = element.bounds.or_else(|| {
        crate::atspi::native::element_bounds_ref(
            element.object_ref.as_ref()?,
            pid,
            window_id,
            element.in_web_content,
        )
        .ok()
    })?;
    let window = resolve_window_for_recording(pid, Some(window_id))?;
    if let Some(frame) = crate::wayland::compositor::recorded_desktop() {
        let frame = frame.ok()?;
        // This hook retains the whole output, not the window-local tool image.
        return desktop_element_point(
            (screen_x, screen_y, width, height),
            (window.x, window.y, window.width, window.height),
            (frame.width, frame.height),
        );
    }
    Some((
        f64::from(screen_x) - f64::from(window.x) + f64::from(width) / 2.0,
        f64::from(screen_y) - f64::from(window.y) + f64::from(height) / 2.0,
    ))
}

fn desktop_element_point(
    element: (i32, i32, u32, u32),
    window: (i32, i32, u32, u32),
    display: (u32, u32),
) -> Option<(f64, f64)> {
    let (x, y, width, height) = element;
    if width == 0 || height == 0 || window.2 == 0 || window.3 == 0 {
        return None;
    }
    let cx = f64::from(x) + f64::from(width) / 2.0;
    let cy = f64::from(y) + f64::from(height) / 2.0;
    desktop_point((cx, cy), window, display)
}

fn desktop_point(
    (cx, cy): (f64, f64),
    window: (i32, i32, u32, u32),
    display: (u32, u32),
) -> Option<(f64, f64)> {
    let in_window = cx >= f64::from(window.0)
        && cy >= f64::from(window.1)
        && cx < f64::from(window.0) + f64::from(window.2)
        && cy < f64::from(window.1) + f64::from(window.3);
    let in_display =
        cx >= 0.0 && cy >= 0.0 && cx < f64::from(display.0) && cy < f64::from(display.1);
    (in_window && in_display).then_some((cx, cy))
}

fn desktop_pixel_recording_point(
    window_id: Option<u64>,
    pid: Option<i64>,
    x: f64,
    y: f64,
) -> Option<(f64, f64)> {
    // The recorded image is the desktop frame. Window geometry is in layout
    // coordinates, so move a window point into the frame before placing it.
    let frame = crate::wayland::compositor::recorded_desktop()?.ok()?;
    let (width, height) = (frame.width, frame.height);
    match (window_id, pid) {
        (Some(window_id), Some(pid)) => {
            let pid = u32::try_from(pid).ok()?;
            let window = resolve_window_for_recording(pid, Some(window_id))?;
            if window.pid != Some(pid) {
                return None;
            }
            let (frame_x, frame_y) = frame.from_layout(window.x, window.y);
            desktop_point(
                (f64::from(frame_x) + x, f64::from(frame_y) + y),
                (frame_x, frame_y, window.width, window.height),
                (width, height),
            )
        }
        (None, None) => desktop_point((x, y), (0, 0, width, height), (width, height)),
        _ => None,
    }
}

fn fallback_window_if_closed(windows: &[crate::x11::WindowInfo], requested: u64) -> Option<u64> {
    let entries: Vec<(u64, bool)> = windows.iter().map(|w| (w.xid, w.is_on_screen)).collect();
    fallback_xid_if_closed(&entries, requested)
}

fn fallback_xid_if_closed(windows: &[(u64, bool)], requested: u64) -> Option<u64> {
    if windows
        .iter()
        .any(|&(xid, is_on_screen)| xid == requested && is_on_screen)
    {
        return None;
    }
    windows
        .iter()
        .find(|&&(xid, is_on_screen)| xid != requested && is_on_screen)
        .or_else(|| windows.iter().find(|&&(xid, _)| xid != requested))
        .map(|&(xid, _)| xid)
}

fn resolve_window_for_recording(
    pid: u32,
    window_id: Option<u64>,
) -> Option<crate::x11::WindowInfo> {
    if crate::wayland::is_wayland() {
        return crate::wayland::window_for_recording(pid, window_id);
    }
    let windows = crate::wayland::list_windows_dispatch(Some(pid));
    match window_id {
        Some(id) => windows.into_iter().find(|window| window.xid == id),
        None => windows.into_iter().next(),
    }
}

#[cfg(test)]
mod tests {
    use super::{desktop_element_point, desktop_point, fallback_xid_if_closed};

    #[test]
    fn closed_or_unmapped_dialog_falls_back_to_surviving_window() {
        // Still viewable: never mask a capture failure on the live target.
        assert_eq!(fallback_xid_if_closed(&[(10, true), (20, true)], 20), None);
        // Destroyed dialog: fall back to the surviving viewable window.
        assert_eq!(fallback_xid_if_closed(&[(10, true)], 20), Some(10));
        // Unmapped dialog still listed briefly: prefer a viewable peer.
        assert_eq!(
            fallback_xid_if_closed(&[(10, true), (20, false)], 20),
            Some(10)
        );
        // No surviving peer window.
        assert_eq!(fallback_xid_if_closed(&[(20, false)], 20), None);
        assert_eq!(fallback_xid_if_closed(&[], 20), None);
    }

    #[test]
    fn hyprland_marker_uses_retained_output_coordinates() {
        assert_eq!(
            desktop_element_point((130, 250, 20, 30), (100, 200, 940, 780), (1920, 1080)),
            Some((140.0, 265.0))
        );
    }

    #[test]
    fn hyprland_marker_does_not_invent_an_offscreen_point() {
        for element in [(10, 800, 20, 20), (-30, 10, 20, 20), (10, 10, 0, 20)] {
            assert_eq!(
                desktop_element_point(element, (0, 0, 940, 780), (1920, 1080)),
                None
            );
        }
        assert_eq!(
            desktop_element_point((1900, 10, 80, 20), (1800, 0, 940, 780), (1920, 1080)),
            None
        );
    }

    #[test]
    fn hyprland_pixel_marker_keeps_fractional_output_coordinates() {
        assert_eq!(
            desktop_point((130.5, 250.25), (100, 200, 940, 780), (1920, 1080)),
            Some((130.5, 250.25))
        );
        for point in [(f64::NAN, 200.0), (100.0, f64::INFINITY), (99.0, 200.0)] {
            assert_eq!(
                desktop_point(point, (100, 200, 940, 780), (1920, 1080)),
                None
            );
        }
    }
}
