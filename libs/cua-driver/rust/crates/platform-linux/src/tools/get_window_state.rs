// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_contract::Platform;
use cua_driver_core::accessibility::Projection;
use cua_driver_core::observations::{FrameUpdate, Rows, WindowGeometry};
use cua_driver_core::os_backend::WindowImage;

use crate::input::focus_guard::X as X11;

use cua_driver_core::{
    image_utils::capped_dimensions, image_utils::CapturedImage, image_utils::ScreenshotEncoding,
    protocol::ToolResult, window_target::describe_candidates,
    window_target::resolve_pid_window_target, window_target::PidWindowTargetResolution,
    window_target::WindowTargetCandidate,
};
use serde_json::{json, Value};

#[cfg(test)]
use super::impl_::ToolState;
use super::impl_::{
    framed_elements_first, non_ax_escalation, popup_menu_elements, rects_intersect, WindowOverlays,
};

// ── get_window_state ─────────────────────────────────────────────────────────

/// The largest window screenshot delivered as-is. The Anthropic API downsizes
/// any image above ~1.15 megapixels before the model sees it, so a 1568x861
/// PNG reached the model as ~1447x795 while the driver still mapped its x/y
/// as 1568x861: every pixel click landed a uniform 0.94x short. Capping here
/// keeps "pixels of THIS screenshot" true for the image the model reads.
const WINDOW_SCREENSHOT_MAX_PIXELS: u64 = 1_150_000;

/// The long edge a `w`x`h` image must shrink to so that it holds at most
/// `max_pixels` pixels; `None` when it already fits.
fn megapixel_long_edge_cap(w: u32, h: u32, max_pixels: u64) -> Option<u32> {
    let pixels = u64::from(w) * u64::from(h);
    if w == 0 || h == 0 || pixels <= max_pixels {
        return None;
    }
    let long = w.max(h) as f64;
    let short = w.min(h) as f64;
    let mut edge = (long * (max_pixels as f64 / pixels as f64).sqrt()).floor() as u32;
    // The resizer rounds both sides; step down until the rounded image fits.
    while edge > 1 {
        let scale = edge as f64 / long;
        let fits = ((long * scale).round() as u64) * ((short * scale).round() as u64) <= max_pixels;
        if fits {
            break;
        }
        edge -= 1;
    }
    Some(edge)
}

/// The pid's topmost window when a compositor that binds input to its windows
/// listed it. Other compositors, and one that doesn't let this executable
/// enumerate, keep the existing choice.
fn listed_topmost_window(pid: u32) -> Option<u64> {
    if !crate::wayland::gate::possible() {
        return None;
    }
    super::impl_::pid_fallback_window_resolver()(i64::from(pid))
        .filter(|window| crate::wayland::gate::required(*window))
}

/// The one long-edge cap (`0`: none) for a `w`x`h` window capture: `max_dim`,
/// lowered when the image it yields would still hold more than `max_pixels`.
/// The lower cap comes from the raw size, so the delivered image always fits.
fn window_long_edge_cap(w: u32, h: u32, max_dim: u32, max_pixels: u64) -> u32 {
    let (fit_w, fit_h) = capped_dimensions(w, h, max_dim);
    megapixel_long_edge_cap(fit_w, fit_h, max_pixels)
        .and_then(|_| megapixel_long_edge_cap(w, h, max_pixels))
        .unwrap_or(max_dim)
}

/// The window a pid-only read means when the input resolver chose none.
#[derive(Debug, PartialEq)]
enum PidRead {
    Window(u64),
    Ambiguous(Vec<WindowTargetCandidate>),
    NotFound,
}

/// A pid's one listed window is read even off-screen, as `list_windows` shows
/// it. Several with no focus or stacking to choose by are the caller's choice.
fn listed_pid_window(candidates: Vec<WindowTargetCandidate>) -> PidRead {
    match resolve_pid_window_target(candidates) {
        PidWindowTargetResolution::NotFound => PidRead::NotFound,
        PidWindowTargetResolution::Resolved(candidate) => PidRead::Window(candidate.window_id),
        PidWindowTargetResolution::Ambiguous(candidates) => PidRead::Ambiguous(candidates),
    }
}

fn ambiguous_pid_read(pid: u32, candidates: Vec<WindowTargetCandidate>) -> ToolResult {
    ToolResult::error(format!(
        "pid {pid} owns more than one window and none is known to be in use: {}. Provide \
         window_id.",
        describe_candidates(&candidates)
    ))
    .with_structured(json!({
        "code": "ambiguous_window_target",
        "effect": "refused",
        "pid": pid,
        "candidates": candidates
    }))
}

#[cfg(test)]
mod pid_read_tests {
    use super::{listed_pid_window, PidRead, WindowTargetCandidate};

    fn candidate(window_id: u64, is_on_screen: bool) -> WindowTargetCandidate {
        WindowTargetCandidate {
            window_id,
            transient_for: None,
            title: format!("w{window_id}"),
            app_name: None,
            is_on_screen,
        }
    }

    #[test]
    fn a_pid_s_only_listed_window_is_read_even_off_screen() {
        assert_eq!(
            listed_pid_window(vec![candidate(5, false)]),
            PidRead::Window(5)
        );
        assert_eq!(listed_pid_window(Vec::new()), PidRead::NotFound);
        let several = vec![candidate(5, false), candidate(6, true)];
        assert_eq!(
            listed_pid_window(several.clone()),
            PidRead::Ambiguous(several)
        );
    }
}

#[cfg(test)]
mod megapixel_cap_tests {
    use super::{
        capped_dimensions, megapixel_long_edge_cap, window_long_edge_cap,
        WINDOW_SCREENSHOT_MAX_PIXELS,
    };

    fn delivered(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
        let cap = window_long_edge_cap(w, h, max_dim, WINDOW_SCREENSHOT_MAX_PIXELS);
        capped_dimensions(w, h, cap)
    }

    /// The single cap must deliver what capping to `max_dim` first and to the
    /// pixel limit second delivered.
    #[test]
    fn one_cap_delivers_the_size_two_passes_did() {
        for (w, h, expected) in [
            (1366, 768, (1366, 768)),
            (1920, 1080, (1429, 804)),
            (1920, 1200, (1356, 848)),
            (2560, 1440, (1429, 804)),
            (2560, 1600, (1356, 848)),
            (3840, 2160, (1429, 804)),
        ] {
            let (first_w, first_h) = capped_dimensions(w, h, 1568);
            let edge = megapixel_long_edge_cap(first_w, first_h, WINDOW_SCREENSHOT_MAX_PIXELS);
            let two_passes = capped_dimensions(first_w, first_h, edge.unwrap_or(0));
            assert_eq!(two_passes, expected, "{w}x{h}");
            assert_eq!(delivered(w, h, 1568), expected, "{w}x{h}");
        }
    }

    /// A compositor preview already fits the caller's cap, so its PNG must
    /// reach the caller byte for byte: live previews compare those bytes.
    #[test]
    fn a_preview_that_fits_is_delivered_without_encoding_it_again() {
        use super::{CapturedImage, ScreenshotEncoding};
        let rgba = vec![7; 640 * 360 * 4];
        let png = cua_driver_core::image_utils::encode_rgba_to_png(&rgba, 640, 360).unwrap();
        let cap = window_long_edge_cap(640, 360, 640, WINDOW_SCREENSHOT_MAX_PIXELS);
        let delivered = CapturedImage::Png(png.clone()).encode(cap, ScreenshotEncoding::Png);
        assert_eq!(delivered.unwrap(), (png, 640, 360));
    }

    #[test]
    fn the_one_cap_never_exceeds_either_limit() {
        for max_dim in [0, 1, 640, 1568, 4096] {
            for w in (1..4200).step_by(97) {
                for h in (1..4200).step_by(89) {
                    let (out_w, out_h) = delivered(w, h, max_dim);
                    let pixels = u64::from(out_w) * u64::from(out_h);
                    assert!(
                        pixels <= WINDOW_SCREENSHOT_MAX_PIXELS,
                        "{w}x{h} -> {out_w}x{out_h}"
                    );
                    assert!(max_dim == 0 || out_w.max(out_h) <= max_dim, "{w}x{h}");
                }
            }
        }
    }

    #[test]
    fn a_window_shot_above_the_api_threshold_is_capped_below_it() {
        let edge =
            megapixel_long_edge_cap(1568, 861, WINDOW_SCREENSHOT_MAX_PIXELS).expect("capped");
        let scale = edge as f64 / 1568.0;
        let (w, h) = (
            (1568.0 * scale).round() as u64,
            (861.0 * scale).round() as u64,
        );
        assert!(w * h <= WINDOW_SCREENSHOT_MAX_PIXELS, "{w}x{h}");
        assert!((1440..1568).contains(&edge), "{edge}");
    }

    #[test]
    fn a_shot_within_the_threshold_is_left_alone() {
        assert_eq!(
            megapixel_long_edge_cap(1280, 800, WINDOW_SCREENSHOT_MAX_PIXELS),
            None
        );
        assert_eq!(
            megapixel_long_edge_cap(0, 800, WINDOW_SCREENSHOT_MAX_PIXELS),
            None
        );
    }
}

/// Add `screenshot_frame` to the elements of X11 window `window`, captured
/// as `delivered` pixels at `capture_scale` delivered pixels per X11 pixel.
fn with_x11_screenshot_frames(
    window: (i32, i32, i32, i32),
    elements: Vec<Value>,
    delivered: (u32, u32),
    capture_scale: f64,
) -> Vec<Value> {
    let (wx, wy, _, _) = window;
    match dip_window_frame(window, &elements) {
        Some((root, origin, scale)) => {
            let root_frame = elements[root]["frame"].clone();
            let mut elements = cua_driver_core::element_frame::with_screenshot_frames(
                elements,
                origin,
                scale * capture_scale,
            );
            // The root is the whole capture; its DIP size was rounded. Any
            // element with the root's bounds, such as a second maximized
            // window, covers the same pixels.
            for entry in &mut elements {
                if entry["frame"] == root_frame {
                    entry["screenshot_frame"] =
                        json!({ "x": 0, "y": 0, "w": delivered.0, "h": delivered.1 });
                }
            }
            elements
        }
        None => cua_driver_core::element_frame::with_screenshot_frames(
            elements,
            (f64::from(wx), f64::from(wy)),
            capture_scale,
        ),
    }
}

/// The window's top-level frame when its frames are in DIPs: its position in
/// `elements`, its origin, and the X11 pixels per DIP. Chromium under a device
/// scale reports AT-SPI extents in DIPs while its X11 window is in device
/// pixels, so its frame is the X11 window rectangle divided by that scale.
/// Only the shallowest top-level frames are windows; an application-wide tree
/// holds several, and one that matches the window in pixels means no scale.
fn dip_window_frame(
    window: (i32, i32, i32, i32),
    elements: &[Value],
) -> Option<(usize, (f64, f64), f64)> {
    let (wx, wy, ww, wh) = window;
    let top_level_depth = |entry: &Value| {
        let role = entry["role"].as_str()?.to_ascii_lowercase();
        let top_level = matches!(role.as_str(), "frame" | "window" | "dialog");
        (top_level && entry.get("frame").is_some())
            .then(|| entry["depth"].as_u64())
            .flatten()
    };
    let depth = elements.iter().filter_map(top_level_depth).min()?;
    let window = [wx, wy, ww, wh].map(f64::from);
    let fits: Vec<(usize, [f64; 4], f64)> = elements
        .iter()
        .enumerate()
        .filter(|(_, entry)| top_level_depth(entry) == Some(depth))
        .filter_map(|(index, entry)| {
            let frame = &entry["frame"];
            let [x, y, w, h] = ["x", "y", "w", "h"].map(|key| frame[key].as_f64());
            let frame = [x?, y?, w?, h?];
            Some((index, frame, fitting_scale(frame, window)?))
        })
        .collect();
    if fits.iter().any(|(_, _, scale)| *scale == 1.0) {
        return None;
    }
    // Of several DIP frames, the one closest to the window is its own.
    let miss = |frame: &[f64; 4], scale: f64| -> f64 {
        frame
            .iter()
            .zip(window)
            .map(|(f, w)| (f * scale - w).abs())
            .sum()
    };
    fits.into_iter()
        .min_by(|a, b| miss(&a.1, a.2).total_cmp(&miss(&b.1, b.2)))
        .map(|(index, frame, scale)| (index, (frame[0], frame[1]), scale))
}

/// The X11 pixels per frame unit, at least 1, that map `frame` onto `window`
/// as `[x, y, w, h]`, or `None` when no scale does. Frames are whole units, so
/// each value may miss by up to one unit: `|f * scale - w| <= scale`. 1 when
/// it fits; otherwise the width ratio, held inside what every value allows.
fn fitting_scale(frame: [f64; 4], window: [f64; 4]) -> Option<f64> {
    let (mut low, mut high) = (1.0_f64, f64::INFINITY);
    for (f, w) in frame.into_iter().zip(window) {
        if f * w < 0.0 {
            return None;
        }
        let (f, w) = (f.abs(), w.abs());
        low = low.max(w / (f + 1.0));
        if f > 1.0 {
            high = high.min(w / (f - 1.0));
        }
    }
    if low > high || frame[2] <= 0.0 || frame[3] <= 0.0 {
        return None;
    }
    Some(if low == 1.0 {
        1.0
    } else {
        (window[2] / frame[2]).clamp(low, high)
    })
}

#[cfg(test)]
mod x11_screenshot_frame_tests {
    use super::with_x11_screenshot_frames;
    use serde_json::json;

    fn frames(
        window: (i32, i32, i32, i32),
        elements: Vec<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        let delivered = (window.2 as u32, window.3 as u32);
        with_x11_screenshot_frames(window, elements, delivered, 1.0)
            .into_iter()
            .map(|entry| entry["screenshot_frame"].clone())
            .collect()
    }

    // #6935: Electron at device scale 2 on X11, its window at (1040,440)
    // with a 1840x1360 native capture.
    #[test]
    fn dip_frames_map_onto_the_device_pixel_capture() {
        let elements = vec![
            json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
            json!({"role": "push button", "depth": 1, "frame": {"x": 1390, "y": 220, "w": 50, "h": 30}}),
        ];
        assert_eq!(
            frames((1040, 440, 1840, 1360), elements),
            vec![
                json!({"x": 0, "y": 0, "w": 1840, "h": 1360}),
                json!({"x": 1740, "y": 0, "w": 100, "h": 60}),
            ]
        );
    }

    #[test]
    fn pixel_frames_keep_the_window_origin() {
        let elements = vec![
            json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
            json!({"role": "push button", "depth": 1, "frame": {"x": 1390, "y": 220, "w": 50, "h": 30}}),
        ];
        assert_eq!(
            frames((520, 220, 920, 680), elements),
            vec![
                json!({"x": 0, "y": 0, "w": 920, "h": 680}),
                json!({"x": 870, "y": 0, "w": 50, "h": 30}),
            ]
        );
    }

    #[test]
    fn a_smaller_frame_elsewhere_is_not_a_device_scale() {
        // A dialog half the window's size that does not sit at half its
        // origin belongs to another window, not a scaled copy of this one.
        let elements = vec![
            json!({"role": "dialog", "depth": 0, "frame": {"x": 700, "y": 400, "w": 460, "h": 340}}),
            json!({"role": "push button", "depth": 1, "frame": {"x": 720, "y": 420, "w": 50, "h": 30}}),
        ];
        assert_eq!(
            frames((520, 220, 920, 680), elements)[1],
            json!({"x": 200, "y": 200, "w": 50, "h": 30})
        );
    }

    #[test]
    fn only_the_window_s_own_frame_shows_a_device_scale() {
        // The window's frame matches its X11 rectangle; a half-size dialog
        // at its origin is not this window's frame in DIPs.
        let elements = vec![
            json!({"role": "frame", "depth": 0, "frame": {"x": 0, "y": 0, "w": 1920, "h": 1080}}),
            json!({"role": "dialog", "depth": 1, "frame": {"x": 0, "y": 0, "w": 960, "h": 540}}),
        ];
        assert_eq!(
            frames((0, 0, 1920, 1080), elements.clone())[0],
            json!({"x": 0, "y": 0, "w": 1920, "h": 1080})
        );
        // Element order does not pick the window frame.
        let other_window_first = elements.into_iter().rev().collect();
        assert_eq!(
            frames((0, 0, 1920, 1080), other_window_first)[1],
            json!({"x": 0, "y": 0, "w": 1920, "h": 1080})
        );
    }

    #[test]
    fn a_nested_dialog_is_not_a_window_frame() {
        let elements = vec![
            json!({"role": "frame", "depth": 0, "frame": {"x": 0, "y": 0, "w": 1280, "h": 720}}),
            json!({"role": "dialog", "depth": 1, "frame": {"x": 0, "y": 0, "w": 1920, "h": 1080}}),
        ];
        assert_eq!(
            frames((0, 0, 2560, 1440), elements)[0],
            json!({"x": 0, "y": 0, "w": 2560, "h": 1440})
        );
    }

    #[test]
    fn the_dip_root_spans_the_capture_despite_rounding() {
        let elements = vec![
            json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
        ];
        assert_eq!(
            frames((1040, 440, 1840, 1361), elements)[0],
            json!({"x": 0, "y": 0, "w": 1840, "h": 1361})
        );
    }

    #[test]
    fn an_odd_dip_width_still_fits_a_far_origin() {
        // 801 pixels are 400.5 DIPs, reported as 401.
        let elements = vec![
            json!({"role": "frame", "depth": 0, "frame": {"x": 960, "y": 220, "w": 401, "h": 300}}),
        ];
        assert_eq!(
            frames((1920, 440, 801, 600), elements)[0],
            json!({"x": 0, "y": 0, "w": 801, "h": 600})
        );
    }

    #[test]
    fn the_closest_dip_frame_is_the_window_s() {
        let elements = vec![
            json!({"role": "frame", "depth": 0, "frame": {"x": 961, "y": 220, "w": 401, "h": 300}}),
            json!({"role": "frame", "depth": 0, "frame": {"x": 960, "y": 220, "w": 400, "h": 300}}),
        ];
        assert_eq!(
            frames((1920, 440, 800, 600), elements)[1],
            json!({"x": 0, "y": 0, "w": 800, "h": 600})
        );
    }

    #[test]
    fn identical_window_frames_both_span_the_capture() {
        // Two maximized windows on an odd-height work area: 1055 pixels are
        // 527.5 DIPs, reported as 528.
        let root = json!({"x": 0, "y": 0, "w": 960, "h": 528});
        let elements = vec![
            json!({"role": "frame", "depth": 0, "frame": root}),
            json!({"role": "frame", "depth": 0, "frame": root}),
        ];
        let capture = json!({"x": 0, "y": 0, "w": 1920, "h": 1055});
        assert_eq!(
            frames((0, 0, 1920, 1055), elements),
            vec![capture.clone(), capture]
        );
    }

    #[test]
    fn an_application_wide_tree_finds_the_scaled_window_frame() {
        // Two DPR-2 windows: the walk could not scope DIP extents to the
        // X11 window, so it offers both frames.
        let elements = vec![
            json!({"role": "frame", "depth": 0, "frame": {"x": 0, "y": 0, "w": 400, "h": 300}}),
            json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
        ];
        assert_eq!(
            frames((1040, 440, 1840, 1360), elements)[1],
            json!({"x": 0, "y": 0, "w": 1840, "h": 1360})
        );
    }

    #[test]
    fn an_odd_pixel_origin_maps_the_frame_to_the_capture_origin() {
        let elements = vec![
            json!({"role": "frame", "depth": 0, "frame": {"x": 520, "y": 220, "w": 920, "h": 680}}),
        ];
        assert_eq!(
            frames((1041, 441, 1840, 1360), elements)[0],
            json!({"x": 0, "y": 0, "w": 1840, "h": 1360})
        );
    }
}

/// Append ` @(cx,cy) WxH` to each markdown row whose `[N]` has a
/// `screenshot_frame`: the element's centre and size in the window screenshot's
/// pixels, the space `click` x,y use. `None` when no row has
/// one (nothing changes). Rows keep their order and indices.
fn annotate_markdown_with_frames(
    markdown: &str,
    elements: &[Value],
    display_frames: &[Option<(i64, i64, i64, i64)>],
) -> Option<String> {
    let mut frames: std::collections::HashMap<u64, (i64, i64, i64, i64)> =
        std::collections::HashMap::new();
    for entry in elements {
        let (Some(index), Some(frame)) = (
            entry["element_index"].as_u64(),
            entry.get("screenshot_frame").filter(|f| f.is_object()),
        ) else {
            continue;
        };
        let get = |k: &str| frame[k].as_f64().map(|v| v.round() as i64);
        if let (Some(x), Some(y), Some(w), Some(h)) = (get("x"), get("y"), get("w"), get("h")) {
            if w > 0 && h > 0 {
                frames.insert(index, (x, y, w, h));
            }
        }
    }
    // Display-only rows are the unindexed lines, in the order the walk saw
    // them; align only when the counts agree (a filtered read does not).
    let unindexed = |line: &str| {
        let rest = line
            .trim_end_matches('\n')
            .trim_start_matches([' ', '-', '+', '~']);
        !rest.starts_with('[') && !rest.is_empty()
    };
    let display_aligned = !display_frames.is_empty()
        && markdown.lines().filter(|l| unindexed(l)).count() == display_frames.len();
    if frames.is_empty() && !display_aligned {
        return None;
    }
    let mut next_display = 0usize;
    let mut changed = false;
    let mut out = String::with_capacity(markdown.len() + frames.len() * 18);
    for line in markdown.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        let rest = body.trim_start_matches([' ', '-', '+', '~']);
        let frame = rest
            .strip_prefix('[')
            .and_then(|r| r.split_once(']'))
            .and_then(|(n, _)| n.parse::<u64>().ok())
            .and_then(|n| frames.get(&n));
        match frame {
            Some((x, y, w, h)) => {
                out.push_str(body);
                out.push_str(&format!(" @({},{}) {w}x{h}", x + w / 2, y + h / 2));
                out.push_str(&line[body.len()..]);
                changed = true;
            }
            None if display_aligned && unindexed(line) => {
                let slot = display_frames.get(next_display).copied().flatten();
                next_display += 1;
                match slot.filter(|(_, _, w, h)| *w > 0 && *h > 0) {
                    Some((x, y, w, h)) => {
                        out.push_str(body);
                        out.push_str(&format!(" @({},{}) {w}x{h}", x + w / 2, y + h / 2));
                        out.push_str(&line[body.len()..]);
                        changed = true;
                    }
                    None => out.push_str(line),
                }
            }
            None => out.push_str(line),
        }
    }
    changed.then_some(out)
}

#[cfg(test)]
mod row_bounds_tests {
    use super::annotate_markdown_with_frames;
    use serde_json::json;

    #[test]
    fn rows_gain_centre_and_size_from_screenshot_frames() {
        let md =
            "- [0] frame \"A\"\n  - [1] push button \"Share\" [actions=[click]]\n  - label \"x\"\n";
        let elements = vec![
            json!({"element_index": 1, "screenshot_frame": {"x": 100, "y": 40, "w": 60, "h": 20}}),
            json!({"element_index": 7}),
        ];
        let out = annotate_markdown_with_frames(md, &elements, &[]).unwrap();
        assert!(
            out.contains("[1] push button \"Share\" [actions=[click]] @(130,50) 60x20\n"),
            "{out}"
        );
        assert!(out.contains("- [0] frame \"A\"\n"), "{out}");
        assert!(out.contains("  - label \"x\"\n"), "{out}");
    }

    #[test]
    fn display_rows_take_frames_in_walk_order_when_counts_agree() {
        let md = "- frame = \"W\"\n  - label = \"Hover here\"\n    - [0] push button \"Go\"\n";
        let display = vec![None, Some((10, 20, 100, 30))];
        let out = annotate_markdown_with_frames(md, &[], &display).unwrap();
        assert!(
            out.contains("label = \"Hover here\" @(60,35) 100x30\n"),
            "{out}"
        );
        assert!(out.contains("- frame = \"W\"\n"), "{out}");
        // A filtered read has fewer rows than the walk: nothing is guessed.
        assert_eq!(
            annotate_markdown_with_frames("  - label = \"x\"\n", &[], &display),
            None
        );
    }

    #[test]
    fn no_frames_leaves_the_tree_unchanged() {
        assert_eq!(
            annotate_markdown_with_frames("- [1] a\n", &[json!({"element_index": 1})], &[]),
            None
        );
    }
}

// Override-redirect windows include unrelated overlays, even unnamed
// screen-sized ones. Resolve missing _NET_WM_PID via XRes before attributing
// a popup to the app or switching to a screen capture.
fn app_popup(x: &X11, popup: &crate::input::PopupWindow, pid: u32) -> bool {
    match popup.pid {
        Some(owner) => owner == pid,
        None => crate::x11::window_belongs_to_pid_on(&x.conn, popup.window, pid),
    }
}

fn window_observation(
    x: &X11,
    pid: u32,
    xid: u64,
) -> (WindowOverlays, Option<crate::x11::WindowInfo>) {
    let windows = crate::x11::observation_windows(&x.conn, x.root, pid).unwrap_or_default();
    let bounds = |w: &crate::x11::WindowInfo| (w.x, w.y, w.width, w.height);
    let mut out = WindowOverlays {
        window_rect: windows
            .iter()
            .find(|w| w.xid == xid && w.width != 0 && w.height != 0)
            .map(bounds)
            .or_else(|| crate::x11::window_info(xid).as_ref().map(bounds)),
        ..Default::default()
    };
    let over = |rect| {
        out.window_rect
            .is_some_and(|target| rects_intersect(rect, target))
    };
    let mut covers = false;
    let mut target = None;
    for window in windows {
        if window.xid == xid {
            // Metadata and overlay bounds describe the same inventory.
            // A cross-process transient is not the pid's own window.
            target = (window.pid == Some(pid)).then_some(window);
            continue;
        }
        if !window.is_on_screen || window.width == 0 || window.height == 0 {
            continue;
        }
        let Some(owner) = crate::x11::transient_for(window.xid) else {
            continue;
        };
        covers |= over(bounds(&window));
        let mut dialog = json!({
            "window_id": window.xid,
            "title": window.title,
            "transient_for": owner,
            "modal": crate::x11::window_is_modal(window.xid),
            "bounds": { "x": window.x, "y": window.y, "width": window.width, "height": window.height },
        });
        if window.pid != Some(pid) {
            dialog["owning_pid"] = json!(window.pid);
        }
        out.dialogs.push(dialog);
    }
    for mut popup in x.popup_windows() {
        if popup.window == xid || !app_popup(x, &popup, pid) {
            continue;
        }
        popup.pid = Some(pid);
        covers |= over((popup.x, popup.y, popup.width, popup.height));
        out.popups.push(popup.to_json());
    }
    out.covers_window = covers;
    (out, target)
}

/// The AT-SPI walker's own node budget when the caller gives none.
const LINUX_DEFAULT_MAX_ELEMENTS: usize = 5_000;

/// The AT-SPI walker's own caps, which bound the saved walk defaults. It has
/// no depth cap.
pub(crate) const WALK_LIMITS: cua_driver_core::walk_defaults::WalkLimits =
    cua_driver_core::walk_defaults::WalkLimits {
        max_elements: LINUX_DEFAULT_MAX_ELEMENTS,
        max_depth: None,
    };

impl super::backend::Native {
    pub(super) async fn observe_window(
        &self,
        request: cua_driver_core::os_backend::WindowRead,
    ) -> ToolResult {
        let cua_driver_core::os_backend::WindowRead {
            call,
            pid,
            window_id,
            timeout_ms: requested_timeout,
            screenshot_out_file,
            should_capture,
            max_image_dimension,
            encoding,
            defaults: walk_defaults,
            view,
            ..
        } = request;
        let session_id = call.session().map(str::to_owned);
        let max_elements = view.key.max_elements;
        let observation_only = view.observation_only;
        let want_tree = view.options.tree_read;
        let max_depth = view.key.max_depth;
        let explicit_max_image_dimension = max_image_dimension.is_some();
        let max_dim = max_image_dimension
            .unwrap_or_else(|| self.state.config.read().unwrap().max_image_dimension);
        // `window_id` omitted: on KWin the pid's topmost window, else the open
        // popup menu of this pid when one is mapped (a context menu the caller
        // wants to read), else its focused / dialog / active / largest window.
        let xid = match window_id {
            Some(v) => v,
            None => {
                let chosen = tokio::task::spawn_blocking(move || {
                    // A KWin handle first: X11's popup and focus reads can't choose among them.
                    if let Some(window) = listed_topmost_window(pid) {
                        return PidRead::Window(window);
                    }
                    if let Some(popup) = X11::open().ok().and_then(|x| {
                        x.popup_windows()
                            .into_iter()
                            .rev()
                            .find(|p| app_popup(&x, p, pid))
                    }) {
                        return PidRead::Window(popup.window);
                    }
                    super::impl_::pid_fallback_window_resolver()(i64::from(pid))
                        .map(PidRead::Window)
                        .unwrap_or_else(|| {
                            listed_pid_window(super::impl_::pid_window_target_candidates(
                                i64::from(pid),
                            ))
                        })
                })
                .await
                .unwrap_or(PidRead::NotFound);
                match chosen {
                    PidRead::Window(v) => v,
                    PidRead::Ambiguous(candidates) => {
                        return ambiguous_pid_read(pid, candidates);
                    }
                    PidRead::NotFound => {
                        let message = tokio::task::spawn_blocking(move || {
                            crate::atspi::no_windows_error(pid)
                        })
                        .await
                        .unwrap_or_else(|error| format!("Task error: {error}"));
                        return ToolResult::error(message);
                    }
                }
            }
        };
        let process_is_live = crate::proc_fs::is_process_live(pid);
        let is_wayland = crate::wayland::is_wayland();
        let is_ext_toplevel =
            is_wayland && crate::wayland::ext_toplevel::identifier_for(xid).is_some();
        // One connection for this observation. Do not cache window lists
        // across the AX walk or share an event queue with the desktop feed.
        let (probe, wayland_meta) = if is_wayland {
            // Run blocking compositor IPC off the Tokio worker thread (matching
            // `list_windows` and the walk/capture block below) so a read-only
            // `run_steps` post-failure `observe` does not inherit a stopped
            // `Dispatch` whose `operation_deadline` is already `Instant::now()`.
            // For `ext-foreign-toplevel-list-v1` targets, query unfiltered once
            // so we see both attributed and unattributed (`pid = None`) records
            // without a second `list_windows_dispatch` call.
            let filter_pid = (!is_ext_toplevel).then_some(pid);
            let meta = tokio::task::spawn_blocking(move || {
                crate::wayland::list_windows_dispatch(filter_pid)
            })
            .await
            .unwrap_or_default()
            .into_iter()
            .find(|w| w.xid == xid);
            (None, meta)
        } else {
            match X11::open() {
                Ok(x) => (Some(x), None),
                Err(error) => {
                    return ToolResult::error(format!("cannot observe X11 window: {error}"))
                }
            }
        };
        let popup_meta = probe.as_ref().and_then(|x| x.popup_info(xid));
        let window_matches = if let Some(x) = &probe {
            crate::x11::window_belongs_to_pid_on(&x.conn, xid, pid)
                || popup_meta.as_ref().is_some_and(|popup| popup.pid == Some(pid))
                // An explicit transient (e.g. a GIMP export dialog) can run
                // in another process. Preserve the original parent-chain check.
                || crate::x11::list_cross_pid_transient_windows(pid)
                    .iter()
                    .any(|w| w.xid == xid)
        } else {
            wayland_meta.as_ref().is_some_and(|w| w.pid == Some(pid))
                || crate::wayland::window_was_listed_for_pid(pid, xid)
        };
        if !process_is_live || !window_matches {
            if process_is_live
                && is_ext_toplevel
                && wayland_meta.as_ref().is_some_and(|w| w.pid.is_none())
            {
                return ToolResult::error(
                    crate::foreign_toplevel_pid::unattributed_toplevel_message(pid, xid),
                )
                .with_structured(json!({
                    "code": "window_owner_pid_mismatch",
                    "window_id": xid,
                    "pid": pid,
                }));
            }
            return ToolResult::error(format!(
                "Window target pid {pid}, window_id {xid} is stale or no longer running; refresh list_windows."
            ));
        }

        let wayland_app_name = wayland_meta
            .as_ref()
            .map(|meta| meta.app_name.as_str())
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
        let instance_id = want_tree
            .then(|| crate::proc_fs::process_instance_id(pid))
            .flatten();
        let is_cold = want_tree
            && !self
                .state
                .cold_start
                .lock()
                .unwrap()
                .is_warm(pid, xid, instance_id);
        let is_chromium_known =
            if is_cold && requested_timeout.is_none() && walk_defaults.timeout_ms.is_none() {
                let app_name = wayland_app_name.clone();
                Some(
                    tokio::task::spawn_blocking(move || {
                        crate::chromium::is_chromium_process(pid, app_name.as_deref())
                    })
                    .await
                    .unwrap_or(false),
                )
            } else {
                None
            };
        let timeout_ms = cua_driver_core::walk_budget::cold_start::resolve_walk_timeout_ms(
            walk_defaults,
            requested_timeout,
            is_cold,
            is_chromium_known.unwrap_or(false),
        );
        let walk_timeout = std::time::Duration::from_millis(timeout_ms);
        let state = self.state.clone();
        let state_for_capture = state.clone();
        let query_for_walk = view.key.query.clone();

        let result = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
            // Skip the AT-SPI walk on the capture-only path
            // (include_accessibility_tree:false).
            let tree_result = if want_tree {
                Some(crate::atspi::walk_tree_bounded_within(
                    pid,
                    xid,
                    query_for_walk.as_deref(),
                    Some(max_elements),
                    max_depth,
                    walk_timeout,
                ))
            } else {
                None
            };
            let binds_window = tree_result.as_ref().is_some_and(|tree| {
                crate::atspi::snapshot_binds_window(pid, xid, tree.window_scoped, tree.trusted)
            });
            // Bounds and element indices come from the same captured AT-SPI
            // traversal. Joining two live walks by ordinal mis-associated
            // Chromium controls when its lazy subtree changed between walks.
            let bounds = tree_result
                .as_ref()
                .map(|tree| tree.bounds.clone())
                .unwrap_or_default();
            // Capture and DELIVER the screenshot alongside the tree by default — the
            // grounding frame the agent cross-checks the tree against. With
            // screenshot_out_file set, write to disk and surface the path instead
            // of embedding base64; otherwise embed base64. Skipped only when
            // include_screenshot:false and no disk path was requested.
            // Keep the exact delivered bytes for PNG capture publication. The action
            // binding must identify the bytes returned to the caller, including
            // any max-dimension resize, rather than the backend's raw frame.
            let mut screenshot_error = None;
            let mut overlay_capture = None;
            // Same-pid popups (menus, combo lists) and transient dialogs mapped
            // over this window: listed for the caller, and when one overlaps
            // the window the screenshot is taken from the screen, since the
            // window's own drawable never shows them.
            let (overlays, window_meta) = match &probe {
                Some(x) => window_observation(x, pid, xid),
                None => (WindowOverlays::default(), wayland_meta),
            };
            let geometry = match &probe {
                Some(_) => overlays.window_rect.map(|(_, _, w, h)| ((w, h), 1.0)),
                None => window_meta
                    .as_ref()
                    .map(|meta| (meta.width, meta.height))
                    .zip(crate::wayland::desktop_layout().ok().flatten())
                    .map(|(size, layout)| (size, layout.frame.scale)),
            }
            .filter(|((w, h), _)| *w != 0 && *h != 0)
            .map(|((w, h), scale)| WindowGeometry::new((f64::from(w), f64::from(h)), scale));
            let screenshot = if should_capture {
                // A screenshot-only read with a size cap (a live preview) asks
                // the compositor to downscale where it can, and keeps the
                // window's full size for frame_scale.
                let preview = if !want_tree && max_dim > 0 && crate::wayland::is_wayland() {
                    crate::wayland::preview_window(xid, pid, max_dim)
                } else {
                    None
                };
                let captured = if let Some((png, width, height)) = preview {
                    Ok((CapturedImage::Png(png), Some((width, height)), None))
                } else if overlays.covers_window {
                    cua_driver_core::screen_lock::capture_with_lock_preserving_fallback(
                        || {
                            overlays
                                .window_rect
                                .ok_or_else(|| anyhow::anyhow!("window geometry unavailable"))
                                .and_then(|(x, y, w, h)| {
                                    crate::capture::screenshot_root_region_image_with_overlay_report(
                                        x, y, w, h,
                                    )
                                })
                                .map(|(image, report)| (image, Some(report)))
                        },
                        || {
                            crate::desktop::desktop()
                                .capture_window_image_with_overlay_report(xid, Some(pid))
                        },
                    )
                    .map(|(image, report)| (image, None, report))
                } else {
                    crate::desktop::desktop()
                        .capture_window_image_with_overlay_report(xid, Some(pid))
                        .map(|(image, report)| (image, None, report))
                };
                match captured {
                    Ok((raw, original_size, report)) => {
                        // A compositor preview is already smaller than its window:
                        // the caps apply to its pixels, the scale to the window.
                        let (raw_w, raw_h) = raw.dimensions()?;
                        let (orig_w, orig_h) = original_size.unwrap_or((raw_w, raw_h));
                        // An explicit per-call max_image_dimension (0 = native)
                        // is authoritative; the model-safe cap applies otherwise.
                        // Settling one cap up front resizes and encodes once.
                        let cap = if explicit_max_image_dimension {
                            max_dim
                        } else {
                            let max_pixels = WINDOW_SCREENSHOT_MAX_PIXELS;
                            window_long_edge_cap(raw_w, raw_h, max_dim, max_pixels)
                        };
                        let (bytes, w, h) = raw.encode(cap, encoding)?;
                        // Publish before writing `screenshot_out_file` so a
                        // concurrent lock transition never writes a stale image
                        // to disk and keeps the AT-SPI tree intact.
                        match cua_driver_core::screen_lock::publish_or_withhold_locked_screenshot(
                            || {
                                admit_or_publish_window_screenshot(
                                    observation_only,
                                    encoding,
                                    || {
                                        crate::interaction::admit_lock(
                                            cua_driver_core::screen_lock::LockScope::Capture,
                                            None,
                                        )
                                    },
                                    || {
                                        crate::capture_action_frame::publish_window(
                                            &state_for_capture.capture_service,
                                            &call,
                                            &bytes,
                                            pid,
                                            xid,
                                            (w, h),
                                            (orig_w, orig_h),
                                        )
                                    },
                                )
                            },
                        )? {
                            cua_driver_core::screen_lock::ScreenshotPublish::Published(capture_id) => {
                                overlay_capture = report;
                                let image = WindowImage::encode(
                                    &bytes, (w, h), (orig_w, orig_h),
                                    encoding, screenshot_out_file,
                                )?;
                                Some((image, capture_id))
                            }
                            cua_driver_core::screen_lock::ScreenshotPublish::WithheldLocked(error) => {
                                screenshot_error = Some(error);
                                None
                            }
                        }
                    }
                    Err(error)
                        if crate::wayland::is_surface_identity_unproven(&error)
                            || error.is::<crate::wayland::WindowMinimized>()
                            || cua_driver_core::screen_lock::is_screen_locked_error(&error) =>
                    {
                        screenshot_error = Some(error);
                        None
                    }
                    // The window passed the ownership check above and went
                    // away during the AT-SPI walk (a document closed by the
                    // action being observed): a stale target, not a capture
                    // failure.
                    Err(_) if !crate::wayland::is_wayland() && !crate::x11::window_exists(xid) => {
                        return Err(anyhow::anyhow!(
                            "Window target pid {pid}, window_id {xid} is stale or no longer running; refresh list_windows."
                        ));
                    }
                    Err(error) => {
                        return Err(anyhow::anyhow!(
                            "window screenshot failed for window {xid}: {error}"
                        ));
                    }
                }
            } else {
                None
            };
            Ok((
                tree_result,
                screenshot,
                bounds,
                screenshot_error,
                overlay_capture,
                (overlays, window_meta, geometry),
                binds_window,
            ))
        })
        .await;

        match result {
            Ok(Ok((
                tree_opt,
                shot_opt,
                bounds,
                screenshot_error,
                overlay_capture,
                (overlays, window_meta, geometry),
                binds_window,
            ))) => {
                let mut content = Vec::new();
                let mut structured = json!({ "window_id": xid, "pid": pid });
                let screenshot_error_payload = screenshot_error
                    .as_ref()
                    .map(|error| window_capture_error(xid, error));
                let frame_input = FrameUpdate::of_read(
                    shot_opt.as_ref().map(|(image, _)| image.capture_scale()),
                    screenshot_error_payload.as_ref().map(|error| {
                        let code = error["code"].as_str();
                        (code.unwrap_or("px_capture_unavailable"), false)
                    }),
                    geometry,
                );
                // A walk for a different window retires this session's old rows.
                let rows = match &tree_opt {
                    Some(tr) if binds_window && !observation_only => Rows::Replace(
                        crate::atspi::snapshot::AtspiSnapshot::from_nodes_with_bounds(
                            &tr.nodes, &tr.bounds,
                        ),
                    ),
                    Some(_) if !observation_only => Rows::Retire,
                    _ => Rows::Keep,
                };
                let update = view.snapshot(
                    &state.snapshots,
                    (pid as i32, xid),
                    session_id.as_deref(),
                    rows,
                    frame_input,
                );
                let snapshot_id = update.id.filter(|_| binds_window);

                if let Some(mut tr) = tree_opt {
                    let bounds_by_idx: std::collections::HashMap<_, _> = bounds
                        .into_iter()
                        .map(|(i, x, y, w, h)| (i, (x, y, w, h)))
                        .collect();
                    let mut tree = Projection::new(
                        tr.nodes.iter().map(|node| {
                            node.row(
                                node.element_index
                                    .and_then(|i| bounds_by_idx.get(&i).copied()),
                            )
                        }),
                        snapshot_id,
                        view.key.query.as_deref(),
                        &tr.tree_markdown,
                    );
                    let count = tree.total;
                    let mut header = format!(
                        "window_id={xid} pid={pid} elements={count} walk_ms={}\n",
                        tr.elapsed_ms
                    );
                    let source_reason =
                        describe_tree_source(&tr, binds_window, timeout_ms, &mut header);
                    let cold_start_reason = crate::chromium::cold_start_timeout_reason(
                        is_cold,
                        tr.truncated,
                        tr.truncation_reason.as_deref(),
                        timeout_ms,
                    );
                    if let (None, Some(reason)) = (&source_reason, &cold_start_reason) {
                        header.push_str(&format!("⚠️ {reason}\n"));
                    }
                    header.push('\n');
                    let markdown_slot = content.len();
                    let markdown_header = header.clone();
                    content.push(cua_driver_core::protocol::Content::text(
                        header + &tr.tree_markdown,
                    ));
                    structured["truncated"] = json!(tr.truncated);
                    if let Some(reason) = &tr.truncation_reason {
                        structured["truncation_reason"] = json!(reason);
                    }
                    structured["nodes_visited"] = json!(tr.nodes_visited);
                    structured["nodes_pending"] = json!(tr.nodes_pending);
                    structured["bounds_complete"] = json!(tr.bounds_complete);
                    if let Some(reason) = &tr.frame_suppressed {
                        structured["frame_suppressed"] = json!(true);
                        structured["frame_suppressed_reason"] = json!(reason);
                    }
                    structured["walk_elapsed_ms"] = json!(tr.elapsed_ms as u64);
                    structured["timeout_ms"] = json!(timeout_ms);

                    if is_cold && snapshot_id.is_some() {
                        let cold_budget = if tr.truncated
                            && tr.truncation_reason.as_deref() == Some("timeout")
                            && timeout_ms
                                < cua_driver_core::walk_budget::CHROMIUM_COLD_START_TIMEOUT_MS
                        {
                            let is_chromium = match is_chromium_known {
                                Some(known) => known,
                                None => tokio::task::spawn_blocking(move || {
                                    crate::chromium::is_chromium_process(
                                        pid,
                                        wayland_app_name.as_deref(),
                                    )
                                })
                                .await
                                .unwrap_or(false),
                            };
                            cua_driver_core::walk_budget::cold_start::cold_start_budget_ms(
                                is_chromium,
                            )
                        } else {
                            cua_driver_core::walk_budget::cold_start::COLD_START_TIMEOUT_MS
                        };
                        if cua_driver_core::walk_budget::cold_start::should_mark_warm(
                            true,
                            tr.truncated,
                            tr.truncation_reason.as_deref(),
                            timeout_ms,
                            cold_budget,
                        ) {
                            state
                                .cold_start
                                .lock()
                                .unwrap()
                                .mark_warm(pid, xid, instance_id);
                        }
                    }

                    // Convert the original screen frames into screenshot pixels.
                    // A popup outside the WM client list provides its own origin.
                    let x11_window = (!crate::wayland::is_wayland())
                        .then(|| crate::atspi::native::x11_window_geometry(xid))
                        .flatten();
                    let elements = framed_elements_first(tree.elements);
                    // Screenshot pixels: the capture is the window's own X11
                    // drawable (screen pixels), downsized by delivered/native.
                    let elements = match (x11_window, &popup_meta, shot_opt.as_ref()) {
                        (Some(window), _, Some((image, _))) => {
                            let scale = image.delivered_scale();
                            with_x11_screenshot_frames(window, elements, image.size, scale)
                        }
                        (None, Some(popup), Some((image, _))) => {
                            let scale = image.delivered_scale();
                            cua_driver_core::element_frame::with_screenshot_frames(
                                elements,
                                (f64::from(popup.x), f64::from(popup.y)),
                                scale,
                            )
                        }
                        _ => elements,
                    };
                    // A popup that has no AT-SPI frame of its own (LibreOffice
                    // VCL menus live under the menubar's `menu` node): return
                    // the open menu's items, the ones drawn inside the popup,
                    // instead of the whole application.
                    let elements = match (&popup_meta, tr.window_scoped) {
                        (Some(popup), false) => popup_menu_elements(
                            elements,
                            (popup.x, popup.y),
                            popup.width,
                            popup.height,
                        ),
                        _ => elements,
                    };
                    // Row bounds in the default text tree: a text-only model
                    // addresses a hover or pixel target from the row alone,
                    // in the same window screenshot pixels that
                    // `click` takes (read from `screenshot_frame`).
                    // Display-only rows (labels, hot zones, icons) carry a
                    // frame too; their screenshot pixels use the same origin
                    // and scale as the elements', unless the toolkit reports
                    // DIPs (then the rows stay unannotated).
                    let display_frames: Vec<Option<(i64, i64, i64, i64)>> =
                        match (x11_window, shot_opt.as_ref(), view.key.query.as_deref()) {
                            (Some(window), Some((image, _)), None)
                                if dip_window_frame(window, &elements).is_none() =>
                            {
                                let scale = image.delivered_scale();
                                tr.observations
                                    .iter()
                                    .map(|row| {
                                        let f = row.frame.as_ref()?;
                                        Some((
                                            ((f.x - f64::from(window.0)) * scale).round() as i64,
                                            ((f.y - f64::from(window.1)) * scale).round() as i64,
                                            (f.w * scale).round() as i64,
                                            (f.h * scale).round() as i64,
                                        ))
                                    })
                                    .collect()
                            }
                            _ => Vec::new(),
                        };
                    if let Some(annotated) =
                        annotate_markdown_with_frames(&tr.tree_markdown, &elements, &display_frames)
                    {
                        content[markdown_slot] =
                            cua_driver_core::protocol::Content::text(markdown_header + &annotated);
                        tr.tree_markdown = annotated;
                        structured["tree_markdown_bounds"] =
                            json!("center_x,center_y wxh in window screenshot pixels");
                    }
                    tree.elements = elements;
                    // The application-wide fallback can contain other windows' text.
                    tree.observations = (binds_window && tr.trusted).then_some(tr.observations);
                    tree.publish(
                        &mut structured,
                        Platform::Linux,
                        tr.tree_markdown,
                        tr.trusted && !tr.truncated,
                    );
                    // Best-effort-background ladder parity with macOS/Windows: an
                    // AT-SPI walk that ran but found zero actionable elements is
                    // NOT a clean "this window has no controls" — far more often
                    // the bridge wasn't ready (toolkit-accessibility off, or the
                    // daemon isn't on the desktop session bus so the registry is
                    // empty), or it's a non-AX surface (canvas/WebGL). Mark it
                    // degraded so callers don't read `elements: []` as authoritative.
                    if let Some(reason) = source_reason {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] = json!(reason);
                    } else if let Some(reason) = cold_start_reason {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] = json!(reason);
                    } else if count == 0 && tr.truncated {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] =
                            json!(cua_driver_core::walk_budget::truncation_note(
                                tr.truncation_reason.as_deref(),
                                timeout_ms,
                                tr.nodes_visited,
                                tr.nodes_pending,
                            ));
                    } else if count == 0 {
                        structured["degraded"] = json!(true);
                        structured["degraded_reason"] = json!(
                            "atspi_tree_empty: the AT-SPI walk returned no actionable \
                             elements. Common causes: the a11y bridge is off (enable \
                             `gsettings set org.gnome.desktop.interface \
                             toolkit-accessibility true`), the daemon is not on the \
                             desktop session bus (DBUS_SESSION_BUS_ADDRESS unreachable — \
                             run `cua-driver doctor`), or the window is a non-AX surface \
                             (canvas/WebGL/custom-drawn). Do not treat element data as \
                             authoritative — verify via the screenshot, and re-snapshot \
                             after enabling a11y or if the app just launched."
                        );
                        // Point the agent at the next rung explicitly: an empty
                        // tree means element_index has nothing to bind to. The
                        // recommendation is session-dependent (X11 → px,
                        // Wayland → foreground) — see non_ax_escalation.
                        structured["escalation"] = non_ax_escalation();
                    }
                    if let Some(note) =
                        crate::chromium::web_content_pending_note(tr.web_content_pending)
                    {
                        structured["web_content_pending"] = json!(note);
                        content.push(cua_driver_core::protocol::Content::text(note));
                    }
                }

                update.append(&mut content, &mut structured);
                let has_screenshot = shot_opt.is_some();
                if let Some((mut image, capture_id)) = shot_opt {
                    image.append(&mut content, pid, xid);
                    image.publish(&mut structured, &view, true, capture_id);
                    if let Some(report) = &overlay_capture {
                        if let Some(note) = crate::overlay_capture::publish_window_overlay_report(
                            &mut structured,
                            report,
                        ) {
                            content.push(cua_driver_core::protocol::Content::text(note));
                        }
                    }
                }
                if let Some(payload) = screenshot_error_payload {
                    structured["screenshot_frame_valid"] = json!(false);
                    structured["screenshot_error"] = payload;
                }
                // Window identity metadata (additive): app + title + on-screen
                // rectangle for the requested window_id, useful on the
                // capture-only path where no AT-SPI tree names the surface.
                if popup_meta.is_some() {
                    structured["popup"] = json!(true);
                }
                if let Some(meta) = window_meta {
                    if !meta.app_name.is_empty() {
                        structured["app_name"] = json!(meta.app_name);
                    }
                    if !meta.title.is_empty() {
                        structured["window_title"] = json!(meta.title);
                    }
                    structured["window_bounds"] = json!({
                        "x": meta.x, "y": meta.y, "width": meta.width, "height": meta.height
                    });
                } else if let Some(popup) = &popup_meta {
                    if !popup.title.is_empty() {
                        structured["window_title"] = json!(popup.title);
                    }
                    structured["window_bounds"] = json!({
                        "x": popup.x, "y": popup.y, "width": popup.width, "height": popup.height
                    });
                }
                // Transient dialogs and popups of this pid that are open over
                // the window, each with the call that targets it.
                if !overlays.dialogs.is_empty() {
                    structured["dialogs"] = json!(overlays.dialogs);
                }
                if !overlays.popups.is_empty() {
                    structured["popups"] = json!(overlays.popups);
                }
                if overlays.covers_window && has_screenshot {
                    structured["screenshot_composited"] = json!(true);
                }
                if let Some(note) = overlays.follow_up(pid) {
                    structured["follow_up"] = json!(note);
                    content.push(cua_driver_core::protocol::Content::text(note));
                }
                let missing = (content.is_empty() || (!want_tree && !has_screenshot)).then(|| {
                  let reason = screenshot_error.map_or_else(||" and no screenshot was returned".into(),
                  |error|format!(" and no screenshot could be captured ({error})"));
                  format!("No content produced for window_id {xid}: the accessibility tree was skipped (include_accessibility_tree:false){reason}.")
                });
                view.finish(
                    &state.snapshots,
                    (pid as i32, xid),
                    content,
                    structured,
                    None,
                    missing,
                )
            }
            Ok(Err(e)) => ToolResult::error(format!("Capture error: {e}")),
            Err(e) => ToolResult::error(format!("Task error: {e}")),
        }
    }
}

fn describe_tree_source(
    tr: &crate::atspi::AtspiTreeResult,
    target_scoped: bool,
    timeout_ms: u64,
    header: &mut String,
) -> Option<String> {
    // A withheld tree has no application-wide rows to warn about.
    if let Some(reason) = tr.withheld() {
        header.push_str(&format!("⚠️ {reason}\n"));
        return Some(reason.to_owned());
    }
    if tr.truncated {
        header.push_str(&cua_driver_core::walk_budget::truncation_note(
            tr.truncation_reason.as_deref(),
            timeout_ms,
            tr.nodes_visited,
            tr.nodes_pending,
        ));
        header.push('\n');
    } else if let Some(reason) = &tr.frame_suppressed {
        header.push_str(&format!("⚠️ element frames omitted: {reason}\n"));
    } else if !tr.bounds_complete {
        header.push_str(
            "⚠️ bounds phase ran out of time: some elements have no frame \
             (element_token clicks still work; pixel targeting may not). \
             Retry with a larger timeout_ms if you need frames.\n",
        );
    }

    if tr.nodes.is_empty() && !tr.trusted && tr.degraded_reason.is_some() {
        // Nothing was read, so there is no application-wide tree to warn about.
        return tr.degraded_reason.clone();
    }
    if !target_scoped {
        return Some("accessibility_window_identity_unproven: tree is application-scoped; exact-window element tokens and bounds are unavailable".into());
    }
    (!tr.trusted).then(|| {
        tr.degraded_reason.clone().unwrap_or_else(|| {
            "x11_property_fallback_partial: AT-SPI was unavailable and \
             Cua Driver only recovered window metadata. Treat it as \
             discovery evidence; it cannot prove checked state."
                .to_owned()
        })
    })
}

/// Gate a window screenshot against the screen lock before delivery.
/// Observation-only reads and non-PNG encodings skip the capture registry, so
/// they run the lock admission check that publishing performs for PNG captures.
fn admit_or_publish_window_screenshot(
    observation_only: bool,
    encoding: ScreenshotEncoding,
    admit_lock: impl FnOnce() -> anyhow::Result<()>,
    publish: impl FnOnce() -> anyhow::Result<String>,
) -> anyhow::Result<Option<String>> {
    if observation_only || encoding != ScreenshotEncoding::Png {
        admit_lock().map(|()| None)
    } else {
        publish().map(Some)
    }
}

/// One-line, model-facing explanation of a partial tree and what to do about
/// it. Shared by the text header and the structured `degraded_reason`.
fn window_capture_error(xid: u64, error: &anyhow::Error) -> Value {
    if cua_driver_core::screen_lock::is_screen_locked_error(error) {
        return cua_driver_core::screen_lock::window_screenshot_error_payload(xid, error);
    }
    if error.is::<crate::wayland::WindowMinimized>() {
        return json!({
            "code": "window_minimized",
            "window_id": xid,
            "reason": error.to_string(),
            "suggestion": "Read the accessibility tree with include_screenshot:false or restore the window before taking a screenshot."
        });
    }
    json!({
        "code": "surface_identity_unproven",
        "window_id": xid,
        "reason": error.to_string(),
        "suggestion": "capture the full output explicitly, or retry on a compositor backend that supports identified per-window capture"
    })
}

#[cfg(test)]
mod get_window_state_actions_tests {
    use super::*;
    use crate::atspi::AtspiNode;

    #[test]
    fn withheld_kwin_tree_preserves_reason_without_bounds_retry() {
        let tree = crate::atspi::AtspiTreeResult::kwin_unavailable(std::time::Duration::ZERO);
        let mut header = String::new();
        let reason = describe_tree_source(&tree, false, 500, &mut header).unwrap();
        assert!(tree.bounds_complete);
        assert!(reason.starts_with("atspi_window_unscoped:"));
        assert_eq!(Some(&reason), tree.degraded_reason.as_ref());
        assert_eq!(header, format!("⚠️ {reason}\n"));
        assert!(!header.contains("application-scoped"));
        assert!(!header.contains("bounds phase ran out of time"));
        assert!(!header.contains("Retry"));
    }

    #[test]
    fn an_unanswered_walk_keeps_its_reason_without_a_matched_window() {
        let mut tree = crate::atspi::AtspiTreeResult {
            degraded_reason: Some("atspi_app_unresponsive: retry".into()),
            truncated: true,
            truncation_reason: Some("app_unresponsive".into()),
            ..Default::default()
        };
        let reason = |tree: &_| describe_tree_source(tree, false, 500, &mut String::new());
        assert_eq!(reason(&tree).unwrap(), "atspi_app_unresponsive: retry");
        tree.nodes.push(node(Vec::new()));
        assert!(reason(&tree)
            .unwrap()
            .starts_with("accessibility_window_identity_unproven:"));
    }

    fn node(actions: Vec<String>) -> AtspiNode {
        AtspiNode {
            element_index: Some(1),
            role: "button".to_owned(),
            name: Some("ok".to_owned()),
            value: None,
            checked: None,
            expanded: None,
            enabled: Some(true),
            selected: None,
            focused: None,
            description: None,
            document_uri: None,
            actions,
            element_key: 1,
            identity: None,
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
            object_ref: None,
        }
    }

    #[test]
    fn element_entry_omits_actions_when_empty() {
        let n = node(Vec::new());
        let entry = n.row(None).element(None).unwrap();
        assert!(entry.get("actions").is_none());
        assert!(entry.get("checked").is_none());
        assert!(entry.get("expanded").is_none());
        assert!(entry.get("selected").is_none());
    }

    #[test]
    fn element_entry_exports_checked_and_expanded_states_without_conflating_selected() {
        use cua_driver_contract::CheckedState;

        for (checked, expected) in [
            (Some(CheckedState::Checked), Some(json!(true))),
            (Some(CheckedState::Unchecked), Some(json!(false))),
            (Some(CheckedState::Mixed), Some(json!("mixed"))),
            (None, None),
        ] {
            let mut n = node(vec!["click".to_owned()]);
            n.role = "check box".to_owned();
            n.checked = checked;
            let entry = n.row(None).element(None).unwrap();
            assert_eq!(entry.get("checked").cloned(), expected);
            assert!(entry.get("selected").is_none());
            assert!(entry.get("expanded").is_none());
        }

        for (expanded, expected) in [
            (Some(true), Some(json!(true))),
            (Some(false), Some(json!(false))),
            (None, None),
        ] {
            let mut n = node(vec!["expand or contract".to_owned()]);
            n.role = "tree item".to_owned();
            n.expanded = expanded;
            let entry = n.row(None).element(None).unwrap();
            assert_eq!(entry.get("expanded").cloned(), expected);
            assert!(entry.get("checked").is_none());
        }
    }

    #[test]
    fn element_entry_filters_blank_action_names() {
        let n = node(vec![
            "Press".to_owned(),
            "".to_owned(),
            "   ".to_owned(),
            "Open".to_owned(),
        ]);
        let entry = n.row(None).element(None).unwrap();
        assert_eq!(entry["actions"], json!(["Press", "Open"]));
    }

    #[test]
    fn element_entry_mints_token_only_for_snapshot_members() {
        use cua_driver_core::observations::SnapshotPayload;

        let unproven = node(vec!["click".to_owned()]);
        let entry = unproven.row(None).element(Some(7)).unwrap();
        assert_eq!(entry["element_index"], 1);
        assert!(entry.get("element_token").is_none());
        assert!(
            crate::atspi::snapshot::AtspiSnapshot::from_nodes(std::slice::from_ref(&unproven))
                .is_empty()
        );

        let mut proven = unproven;
        proven.identity = Some(crate::atspi::AtspiIdentity {
            bus_name: ":1.1".to_owned(),
            path: "/node/1".to_owned(),
            frame_bus_name: ":1.1".to_owned(),
            frame_path: "/frame".to_owned(),
        });
        let entry = proven.row(None).element(Some(7)).unwrap();
        assert_eq!(entry["element_token"], "s00000007:1");
        assert!(crate::atspi::snapshot::AtspiSnapshot::from_nodes(&[proven])
            .retain(1)
            .is_some());
    }

    #[test]
    fn x11_fallback_tree_emits_no_elements_and_keeps_degraded_reason() {
        let mut fallback = crate::atspi::x11_property_tree(
            42,
            "Fallback window".to_owned(),
            "fixture".to_owned(),
            None,
        );
        let entries: Vec<_> = fallback
            .nodes
            .iter()
            .filter_map(|n| n.row(None).element(Some(7)))
            .collect();
        assert!(entries.is_empty());
        assert_eq!(
            fallback
                .nodes
                .iter()
                .filter(|n| n.element_index.is_some())
                .count(),
            0
        );
        assert_eq!(
            annotate_markdown_with_frames(&fallback.tree_markdown, &entries, &[]),
            None
        );

        let mut header = String::new();
        let reason = describe_tree_source(&fallback, true, 500, &mut header).unwrap();
        assert!(reason.starts_with("x11_property_fallback_partial:"));
        assert!(header.is_empty());

        fallback.degraded_reason = Some("atspi_bridge_disabled: off".to_owned());
        assert_eq!(
            describe_tree_source(&fallback, true, 500, &mut String::new()).as_deref(),
            Some("atspi_bridge_disabled: off")
        );
    }
}

#[cfg(test)]
mod display_only_tests {
    use super::ToolState;
    use cua_driver_core::tool::Tool;

    // T3 Code feature-detects the preview mode from this schema property.
    #[test]
    fn display_only_is_advertised() {
        let tool = ToolState::new().tool(cua_driver_core::os_backend::Operation::Window);
        assert_eq!(
            tool.def().input_schema["properties"]["display_only"]["type"],
            "boolean"
        );
    }

    #[tokio::test]
    async fn display_only_refuses_accessibility_snapshot_requests() {
        let tool = ToolState::new().tool(cua_driver_core::os_backend::Operation::Window);
        for tree in [None, Some(true)] {
            let mut args = serde_json::json!({"pid": 42, "window_id": 7, "display_only": true});
            if let Some(tree) = tree {
                args["include_accessibility_tree"] = serde_json::json!(tree);
            }
            let result = tool.invoke(args).await;
            assert_eq!(
                serde_json::to_value(result).unwrap(),
                serde_json::to_value(cua_driver_core::protocol::ToolResult::error(
                    "display_only requires include_accessibility_tree:false"
                ))
                .unwrap()
            );
        }
    }

    #[test]
    fn non_published_window_captures_still_check_screen_lock() {
        use std::cell::Cell;

        use cua_driver_core::image_utils::ScreenshotEncoding::{Jpeg, Png};
        use cua_driver_core::screen_lock::{
            admit, publish_or_withhold_locked_screenshot, LockScope, LockState, ScreenshotPublish,
        };

        let locked_err = || {
            admit(
                LockScope::Capture,
                &LockState::Locked("org.gnome.ScreenSaver active".into()),
                None,
            )
            .unwrap_err()
        };

        for (observation_only, encoding) in [
            (true, Png),
            (true, Jpeg { quality: 80 }),
            (false, Jpeg { quality: 80 }),
        ] {
            let admitted = Cell::new(0);
            let published = Cell::new(0);
            let outcome = publish_or_withhold_locked_screenshot(|| {
                super::admit_or_publish_window_screenshot(
                    observation_only,
                    encoding,
                    || {
                        admitted.set(admitted.get() + 1);
                        Ok(())
                    },
                    || {
                        published.set(published.get() + 1);
                        Ok("cap-1".to_owned())
                    },
                )
            })
            .unwrap();
            assert_eq!(
                (admitted.get(), published.get()),
                (1, 0),
                "observation_only={observation_only}, encoding={encoding:?}"
            );
            assert!(matches!(outcome, ScreenshotPublish::Published(None)));

            let withheld = publish_or_withhold_locked_screenshot(|| {
                super::admit_or_publish_window_screenshot(
                    observation_only,
                    encoding,
                    || Err(locked_err()),
                    || panic!("non-published capture must not publish"),
                )
            })
            .unwrap();
            assert!(
                matches!(withheld, ScreenshotPublish::WithheldLocked(_)),
                "observation_only={observation_only}, encoding={encoding:?}"
            );
        }

        let admitted = Cell::new(0);
        let published = Cell::new(0);
        let outcome = publish_or_withhold_locked_screenshot(|| {
            super::admit_or_publish_window_screenshot(
                false,
                Png,
                || {
                    admitted.set(admitted.get() + 1);
                    Ok(())
                },
                || {
                    published.set(published.get() + 1);
                    Ok("cap-1".to_owned())
                },
            )
        })
        .unwrap();
        assert_eq!((admitted.get(), published.get()), (0, 1));
        assert!(matches!(
            outcome,
            ScreenshotPublish::Published(Some(ref id)) if id == "cap-1"
        ));

        let withheld = publish_or_withhold_locked_screenshot(|| {
            super::admit_or_publish_window_screenshot(
                false,
                Png,
                || panic!("published PNG delegates lock check to publish"),
                || Err(locked_err()),
            )
        })
        .unwrap();
        assert!(matches!(withheld, ScreenshotPublish::WithheldLocked(_)));

        let other = publish_or_withhold_locked_screenshot(|| {
            super::admit_or_publish_window_screenshot(
                true,
                Png,
                || Err(anyhow::anyhow!("unexpected lock error")),
                || panic!("observation_only capture must not publish"),
            )
        })
        .unwrap_err();
        assert!(other.to_string().contains("unexpected lock error"));
    }
}
#[cfg(test)]
mod window_capture_dimension_tests {
    use super::ToolState;
    use cua_driver_core::tool::Tool;

    #[test]
    fn schema_exposes_zero_as_native_resolution() {
        let tool = ToolState::new().tool(cua_driver_core::os_backend::Operation::Window);
        assert_eq!(
            tool.def().input_schema["properties"]["max_image_dimension"]["minimum"],
            0
        );
    }

    #[test]
    fn window_capture_error_reports_screen_locked_separately_from_minimized_and_wayland() {
        let locked = cua_driver_core::screen_lock::admit(
            cua_driver_core::screen_lock::LockScope::Capture,
            &cua_driver_core::screen_lock::LockState::Locked("org.gnome.ScreenSaver active".into()),
            None,
        )
        .unwrap_err();
        let locked_payload = super::window_capture_error(99, &locked);
        assert_eq!(locked_payload["code"], "screen_locked");
        assert_eq!(locked_payload["window_id"], 99);
        assert!(locked_payload["reason"]
            .as_str()
            .is_some_and(|r| r.contains("org.gnome.ScreenSaver")));

        let minimized = anyhow::Error::new(crate::wayland::WindowMinimized);
        assert_eq!(
            super::window_capture_error(99, &minimized)["code"],
            "window_minimized"
        );
        let unproven = anyhow::anyhow!("surface identity unproven");
        assert_eq!(
            super::window_capture_error(99, &unproven)["code"],
            "surface_identity_unproven"
        );
    }
}
