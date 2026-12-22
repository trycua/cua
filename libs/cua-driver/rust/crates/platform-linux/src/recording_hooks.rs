// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Application-state snapshots used by trajectory recording on Linux.

#[cfg(target_os = "linux")]
use crate::routes::LinuxCapture as _;
#[cfg(target_os = "linux")]
use cua_driver_core::video::{VideoBackend, VideoBackendFactory};

#[cfg(target_os = "linux")]
pub(crate) fn install() {
    cua_driver_core::recording::set_classified_screenshot_fn(screenshot_for_recording);
    cua_driver_core::recording::set_click_marker_fn(|png_bytes, x, y| {
        crate::capture::crosshair_png_bytes(png_bytes, x, y).ok()
    });
    cua_driver_core::recording::set_budgeted_ax_snapshot_fn(app_state_json_for);
    cua_driver_core::recording::set_element_bounds_fn(element_window_local_xy);
    cua_driver_core::video::set_video_backend_factory(Box::new(LinuxVideoBackendFactory));
}

#[cfg(target_os = "linux")]
struct LinuxVideoBackendFactory;

#[cfg(target_os = "linux")]
impl VideoBackendFactory for LinuxVideoBackendFactory {
    fn start(&self, output_path: &std::path::Path) -> anyhow::Result<Box<dyn VideoBackend>> {
        if crate::session::is_wayland() {
            crate::video_wayland::WaylandVideoBackendFactory.start(output_path)
        } else {
            cua_driver_core::video_ffmpeg::FfmpegVideoBackendFactory.start(output_path)
        }
    }
}

/// Per-turn application state for trajectory recording, walked under the
/// shared `get_window_state` budget. The walk reports the shared walk fields so
/// the turn evidence says when the tree is partial.
#[cfg(target_os = "linux")]
pub fn app_state_json_for(
    window_id: Option<u64>,
    pid: Option<i64>,
    budget: cua_driver_core::recording::StateCaptureBudget,
) -> Option<Vec<u8>> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::spawn(move || app_state_json_for_blocking(window_id, pid, budget))
            .join()
            .ok()
            .flatten();
    }
    app_state_json_for_blocking(window_id, pid, budget)
}

#[cfg(target_os = "linux")]
fn app_state_json_for_blocking(
    window_id: Option<u64>,
    pid: Option<i64>,
    budget: cua_driver_core::recording::StateCaptureBudget,
) -> Option<Vec<u8>> {
    let pid = u32::try_from(pid?).ok()?;
    // A dismissed dialog never authorizes evidence from its siblings.
    let window_id = resolve_window_for_recording(pid, window_id)?.xid;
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

#[cfg(target_os = "linux")]
pub fn screenshot_for_recording(
    window_id: Option<u64>,
    pid: Option<i64>,
) -> cua_driver_core::recording::ScreenshotCapture {
    use cua_driver_core::recording::ScreenshotCapture;
    scoped_capture(
        window_id,
        pid,
        || {
            crate::capture::screenshot_display_bytes()
                .map(ScreenshotCapture::captured)
                .unwrap_or_else(|_| ScreenshotCapture::unavailable("capture_failed"))
        },
        |window_id, pid| {
            let target = match (window_id, pid) {
                (Some(id), pid) => {
                    crate::inventory::resolve(crate::inventory::WindowKey::current(id), pid)
                }
                (None, Some(pid)) => crate::inventory::for_pid(pid),
                _ => unreachable!(),
            };
            let Ok(target) = target else {
                return ScreenshotCapture::unavailable(
                    cua_driver_core::recording::TARGET_UNAVAILABLE,
                );
            };
            if target.require_exact().is_err() {
                return ScreenshotCapture::unavailable("surface_identity_unproven");
            }
            match crate::routes::routes()
                .capture_window(&target, None)
                .and_then(|frame| frame.image.into_png())
            {
                Ok(png) => ScreenshotCapture::captured(png),
                Err(error) => {
                    ScreenshotCapture::unavailable(crate::capture::frame::refusal_code(&error))
                }
            }
        },
    )
}

/// Scope is determined before resolving anything. Conversion or provider
/// failures are terminal. Only a genuinely unscoped request reaches display.
fn scoped_capture(
    window: Option<u64>,
    pid: Option<i64>,
    display: impl FnOnce() -> cua_driver_core::recording::ScreenshotCapture,
    scoped: impl FnOnce(Option<u64>, Option<u32>) -> cua_driver_core::recording::ScreenshotCapture,
) -> cua_driver_core::recording::ScreenshotCapture {
    if window.is_none() && pid.is_none() {
        return display();
    }
    let owner = pid.and_then(|p| u32::try_from(p).ok()).filter(|p| *p != 0);
    if window == Some(0) || (pid.is_some() && owner.is_none()) {
        return cua_driver_core::recording::ScreenshotCapture::unavailable(
            cua_driver_core::recording::TARGET_UNAVAILABLE,
        );
    }
    scoped(window, owner)
}

#[cfg(target_os = "linux")]
pub fn element_window_local_xy(
    pid: i64,
    args: &serde_json::Value,
    capture_point: bool,
) -> Option<(u64, Option<(f64, f64)>)> {
    let cache = cua_driver_core::snapshot_store::current_runtime_store::<
        crate::atspi::snapshot::AtspiSnapshot,
    >()?;
    let resolved = cache.resolve(i32::try_from(pid).ok()?, args).ok()?;
    let (index, window, _) = resolved.into_parts(None);
    let window_id = window?;
    let element_index = u32::try_from(index?).ok()?;
    let point = if !capture_point {
        None
    } else if tokio::runtime::Handle::try_current().is_ok() {
        std::thread::spawn(move || element_window_local_xy_blocking(window_id, pid, element_index))
            .join()
            .ok()
            .flatten()
    } else {
        element_window_local_xy_blocking(window_id, pid, element_index)
    };
    Some((window_id, point))
}

#[cfg(target_os = "linux")]
fn element_window_local_xy_blocking(
    window_id: u64,
    pid: i64,
    element_index: u32,
) -> Option<(f64, f64)> {
    let pid = u32::try_from(pid).ok()?;
    let (screen_x, screen_y, width, height) =
        crate::atspi::get_element_bounds_for_window(pid, window_id, element_index as usize).ok()?;
    let window = resolve_window_for_recording(pid, Some(window_id))?;
    if width == 0 || height == 0 {
        return None;
    }
    let point = (
        f64::from(screen_x) - f64::from(window.x) + f64::from(width) / 2.0,
        f64::from(screen_y) - f64::from(window.y) + f64::from(height) / 2.0,
    );
    in_image(point, window.width, window.height)
}

#[cfg(any(target_os = "linux", test))]
fn in_image((x, y): (f64, f64), width: u32, height: u32) -> Option<(f64, f64)> {
    ((0.0..f64::from(width)).contains(&x) && (0.0..f64::from(height)).contains(&y))
        .then_some((x, y))
}

#[cfg(target_os = "linux")]
pub fn hyprland_pixel_recording_point(
    window_id: Option<u64>,
    pid: Option<i64>,
    x: f64,
    y: f64,
) -> Option<(f64, f64)> {
    let (width, height) = match (window_id, pid) {
        (Some(window_id), Some(pid)) => {
            crate::inventory::exact(u32::try_from(pid).ok()?, window_id)
                .ok()?
                .size?
        }
        (None, None) => {
            let frame = crate::layout::LayoutSnapshot::current().ok()?.frame;
            (frame.width, frame.height)
        }
        _ => return None,
    };
    in_image((x, y), width, height)
}

#[cfg(target_os = "linux")]
fn resolve_window_for_recording(
    pid: u32,
    window_id: Option<u64>,
) -> Option<crate::x11::WindowInfo> {
    match window_id {
        Some(id) if crate::inventory::is_kwin(id) => {
            kwin_window_for_recording(&crate::inventory::infos(Some(pid)).ok()?, id).cloned()
        }
        Some(id) => Some(crate::inventory::exact(pid, id).ok()?.info),
        None => Some(crate::inventory::for_pid(pid).ok()?.info),
    }
}

/// The window a KWin handle names: KWin handles outlive one connection, and a
/// KWin tree covers only its own window. A popup has no tree, so its owner
/// stands in for it.
#[cfg(target_os = "linux")]
fn kwin_window_for_recording(
    windows: &[crate::x11::WindowInfo],
    window_id: u64,
) -> Option<&crate::x11::WindowInfo> {
    use crate::wayland::kwin_capture;
    if !kwin_capture::listed(window_id) {
        return None;
    }
    let target = match kwin_capture::popup_owner(window_id) {
        Some(owner) => kwin_capture::known_id_for(&owner)?,
        None => window_id,
    };
    windows.iter().find(|window| window.xid == target)
}

#[cfg(not(target_os = "linux"))]
pub fn app_state_json_for(
    _window_id: Option<u64>,
    _pid: Option<i64>,
    _budget: cua_driver_core::recording::StateCaptureBudget,
) -> Option<Vec<u8>> {
    None
}

#[cfg(not(target_os = "linux"))]
pub fn screenshot_for_recording(
    _window_id: Option<u64>,
    _pid: Option<i64>,
) -> cua_driver_core::recording::ScreenshotCapture {
    cua_driver_core::recording::ScreenshotCapture::unavailable("capture_failed")
}

#[cfg(not(target_os = "linux"))]
pub fn element_window_local_xy(
    _pid: i64,
    _args: &serde_json::Value,
    _capture_point: bool,
) -> Option<(u64, Option<(f64, f64)>)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::recording::ScreenshotCapture;

    #[test]
    fn window_and_process_evidence_never_fall_back_to_a_display() {
        for (window, pid) in [
            (Some(1), None),
            (Some(1), Some(42)),
            (None, Some(42)),
            (Some(0), None),
            (None, Some(-1)),
            (None, Some(0)),
        ] {
            let capture = scoped_capture(
                window,
                pid,
                || panic!("display pixels requested for a scoped recording"),
                |_, _| ScreenshotCapture::unavailable("window_occluded"),
            );
            assert!(capture.png.is_none());
            assert!(capture.classification.is_some());
        }
        let capture = scoped_capture(
            None,
            None,
            || ScreenshotCapture::captured(vec![7]),
            |_, _| panic!("unexpected window"),
        );
        assert_eq!(capture.png, Some(vec![7]));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_kwin_recording_reads_the_window_acted_on() {
        use crate::wayland::kwin_capture;
        let window = |xid| crate::x11::WindowInfo {
            xid,
            pid: Some(7),
            app_name: "app".into(),
            title: "t".into(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 1,
            height: 1,
        };
        let first = kwin_capture::register_window("recorded-first");
        let second = kwin_capture::register_window("recorded-second");
        let popup = kwin_capture::register_popup("recorded-popup", "recorded-second");
        let windows = [window(first), window(second), window(popup)];
        let recorded = |id| super::kwin_window_for_recording(&windows, id).map(|w| w.xid);
        assert_eq!(recorded(first), Some(first));
        assert_eq!(recorded(second), Some(second));
        assert_eq!(recorded(popup), Some(second));
        // Another adapter's id, or a window that has closed.
        assert_eq!(recorded(1), None);
        let closed = kwin_capture::register_window("recorded-closed");
        assert_eq!(recorded(closed), None);
    }

    #[test]
    fn marker_coordinates_are_local_to_the_retained_image() {
        assert_eq!(in_image((0.0, 0.0), 400, 200), Some((0.0, 0.0)));
        assert_eq!(in_image((2.25, 10.75), 400, 200), Some((2.25, 10.75)));
        assert_eq!(in_image((400.0, 2.0), 400, 200), None);
        assert_eq!(in_image((-0.5, 0.0), 400, 200), None);
        assert_eq!(in_image((0.0, f64::NAN), 400, 200), None);
    }
}
