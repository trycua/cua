// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::input::focus_guard::X as X11;
use async_trait::async_trait;
use cua_driver_core::{
    image_utils::{CapturedImage, ScreenshotEncoding},
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    window_target::{
        describe_candidates, resolve_pid_window_target, PidWindowTargetResolution,
        WindowTargetCandidate,
    },
};
use serde_json::{json, Value};
use std::sync::Arc;

use super::impl_::{
    framed_elements_first, non_ax_escalation, popup_menu_elements, rects_intersect, ToolState,
    WindowOverlays,
};
use crate::routes::LinuxCapture as _;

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

/// The pid's topmost window when the KWin adapter listed it. Other compositors,
/// and a KWin that doesn't let this executable enumerate, keep the existing choice.
fn kwin_topmost_window(pid: u32) -> Option<u64> {
    if !crate::wayland::is_wayland() || !crate::wayland::kwin_capture::may_be_session() {
        return None;
    }
    super::impl_::pid_fallback_window_resolver()(i64::from(pid))
        .filter(|window| crate::wayland::kwin_capture::knows_window(*window))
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
    use super::{megapixel_long_edge_cap, WINDOW_SCREENSHOT_MAX_PIXELS};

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
/// pixels, the space `move_cursor` / `click` x,y use. `None` when no row has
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

/// Build a single structured element entry for `get_window_state`.
/// Returns `None` when the node has no `element_index` (non-actionable rows).
/// Emits `element_token` only when the node is admitted to
/// [`crate::atspi::snapshot::AtspiSnapshot`] (both `element_index` and proven
/// `identity`).
fn build_element_entry(
    n: &crate::atspi::AtspiNode,
    snapshot_id: Option<u32>,
    bounds: Option<(i32, i32, u32, u32)>,
) -> Option<serde_json::Value> {
    let idx = n.element_index?;
    // `label` mirrors what a human reading the markdown row would call this
    // element: its name, else its description (Qt keeps a button's tooltip
    // there: "Play"/"Pause"). Never its value: four spin buttons all labelled
    // "0.0" cannot be told apart — such a control is `unlabelled` instead,
    // with its place among its siblings in `description`.
    let unlabelled = n.name.is_none()
        && n.description
            .as_deref()
            .is_some_and(|d| d.starts_with(crate::atspi::native::UNLABELLED_NOTE_PREFIX));
    let label = n
        .name
        .clone()
        .or_else(|| n.description.clone().filter(|_| !unlabelled));
    let mut entry = json!({
        "element_index": idx,
        "role": n.role,
        "depth": n.depth,
    });
    if let Some(token) = crate::x11_fallback::snapshot_token(
        snapshot_id,
        n.snapshot_address().map(|(token_idx, _)| token_idx),
    ) {
        entry["element_token"] = json!(token);
    }
    if n.in_web_content {
        entry["in_web_content"] = json!(true);
    }
    if let Some(label) = label {
        entry["label"] = json!(label);
    }
    if unlabelled {
        entry["unlabelled"] = json!(true);
    }
    // Surface the element's value separately from `label` (which collapses
    // name→value→description): a field with both a name AND typed text would
    // otherwise hide the text from a caller reading the structured side,
    // leaving it only in tree_markdown. See the macOS get_window_state builder
    // for the rationale.
    if let Some(value) = n.value.clone().filter(|v| !v.is_empty()) {
        entry["value"] = json!(value);
    }
    crate::atspi_state::write_state_fields(
        &mut entry, n.enabled, n.selected, n.checked, n.expanded,
    );
    let actions: Vec<String> = n
        .actions
        .iter()
        .filter(|a| !a.trim().is_empty())
        .cloned()
        .collect();
    if !actions.is_empty() {
        entry["actions"] = json!(actions);
    }
    if let Some(parent) = n.parent_element_index {
        entry["parent_index"] = json!(parent);
    }
    if let Some((x, y, w, h)) = bounds {
        entry["frame"] = json!({ "x": x, "y": y, "w": w, "h": h });
    }
    if let Some(description) = n.description.clone().filter(|d| !d.is_empty()) {
        entry["description"] = json!(description);
    }
    Some(entry)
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

pub struct GetWindowStateTool {
    pub(crate) state: Arc<ToolState>,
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

static GWS_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

#[async_trait]
impl Tool for GetWindowStateTool {
    fn def(&self) -> &ToolDef {
        GWS_DEF.get_or_init(|| ToolDef {
            name: "get_window_state".into(),
            description: "Read a window's AT-SPI tree and screenshot. Compare both. For row [N] use element_token \
                `<snapshot_id>:N`. Each tree read replaces this session's tokens for that window. Use \
                `since:\"latest\"` for changes or `query` to narrow a large tree. Truncated results are \
                partial.\n\
                \n\
                `@(cx,cy) WxH` and screenshot_frame use the delivered image's pixels for clicks and \
                hovers. `frame` uses screen coordinates. frame_scale reports resizing (default cap 1568 px \
                and 1.15 MP). On Wayland, surface_identity_unproven omits the image when the surface \
                cannot be identified. window_minimized omits stale KWin images. screen_locked omits \
                stale images while the session screen is locked.\n\
                \n\
                For an open context menu or popover, read the click result's `popup.window_id` to get its \
                item tokens. These windows are absent from list_windows.".into(),
            input_schema: cua_driver_core::window_state_view::extend_input_schema(json!({"type":"object","required":["pid"],"properties":{
                "session": cua_driver_core::tool_schema::session_schema(),
                "pid":{"type":"integer","description":"Process ID that owns the window."},
                "window_id":{"type":"integer","description":"ID from list_windows or popup.window_id from a click. Defaults to the open popup, then the focused, active or largest window of pid."},
                "include_accessibility_tree":{"type":"boolean",
                    "description":"Default true. False returns only the screenshot and window metadata, preserving existing tokens. At least one of tree or screenshot is required."},
                "include_screenshot":{"type":"boolean",
                    "description":"Default true. False returns the tree only."},
                "screenshot_out_file":{"type":"string",
                    "description":"When set, write the PNG to this file path (~ expanded) instead of embedding base64 in the response. The structured output carries screenshot_file_path instead."},
                "query":{"type":"string","description":"Case-insensitive substring (a|b for either). Returns matching rows and ancestors with original indices. Compare returned_element_count and total_element_count."},
                "max_elements":{"type":"integer","minimum":1,"description":"Walk limit (default 250 or saved setting, 5000 with full_output). With query, limits matching rows instead (default 5000). timeout_ms bounds the search."},
                "max_depth":{"type":"integer","minimum":1,"description":"AT-SPI depth excluding anonymous wrappers. Uncapped unless a default is saved for reads without query or full_output."},
                "timeout_ms": cua_driver_core::tool_schema::timeout_ms_schema(),
                "max_image_dimension":{"type":"integer","minimum":0,"description":"Override the screenshot long-edge limit in pixels. 0 gives native resolution."}
            },"additionalProperties":false})),
            read_only: true, destructive: false, idempotent: false, open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let display_only = match cua_driver_core::window_state_view::display_only(&args) {
            Ok(display_only) => display_only,
            Err(refusal) => return refusal,
        };
        use cua_driver_core::tool_args::ArgsExt;
        let pid = match args.require_u32("pid") {
            Ok(v) => v,
            Err(e) => return e,
        };
        // `window_id` omitted: on KWin the pid's topmost window, else the open
        // popup menu of this pid when one is mapped (a context menu the caller
        // wants to read), else its focused / dialog / active / largest window.
        let xid = match args.opt_u64("window_id") {
            Some(v) => v,
            None => {
                let chosen = tokio::task::spawn_blocking(move || {
                    // A KWin handle first: X11's popup and focus reads can't choose among them.
                    if let Some(window) = kwin_topmost_window(pid) {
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
        let max_image_dimension = match args.get("max_image_dimension") {
            None => None,
            Some(value) => match value.as_u64().and_then(|value| u32::try_from(value).ok()) {
                Some(value) => Some(value),
                None => {
                    return ToolResult::error(
                        "get_window_state.max_image_dimension must be an integer from 0 through 4294967295.",
                    )
                    .with_structured(json!({ "code": "invalid_arguments" }))
                }
            },
        };
        let explicit_max_image_dimension = max_image_dimension.is_some();
        let max_dim = max_image_dimension
            .unwrap_or_else(|| self.state.config.read().unwrap().max_image_dimension);
        let view = match cua_driver_core::window_state_view::ViewOptions::from_args(&args) {
            Ok(view) => view,
            Err(refusal) => return refusal,
        };
        let query = args.opt_str("query");
        let session_id = args.opt_str("_session_id");
        // include_screenshot (default true) — the perf opt-out. The tree+screenshot
        // pair is the default; `include_screenshot:false` skips the grab and returns
        // tree only (the cheap re-index path before an element ax action). A
        // screenshot_out_file still forces a capture (to disk), regardless.
        let include_screenshot = args.get("include_screenshot").and_then(|v| v.as_bool());
        // `include_accessibility_tree` (default true) mirrors include_screenshot:
        // set false to SKIP the AT-SPI walk and return just the screenshot +
        // window metadata (the capture-only / preview path).
        let want_tree = args
            .get("include_accessibility_tree")
            .and_then(|v| v.as_bool())
            != Some(false);
        // screenshot_out_file: when set, write the PNG to disk and surface the
        // path instead of embedding base64 in the response. `~` expands.
        let screenshot_out_file = args.opt_str("screenshot_out_file").map(|s| {
            if let Some(rest) = s.strip_prefix("~/") {
                let home = std::env::var("HOME").unwrap_or_default();
                format!("{home}/{rest}")
            } else {
                s
            }
        });
        // Optional caps — when omitted, the saved defaults or the AT-SPI
        // walker's built-in ones apply (#22865). `display_only` is the public
        // form of the internal observation-only read: pixels for a preview,
        // with no snapshot or capture change.
        let observation_only = display_only
            || args
                .get("_observation_only")
                .and_then(|value| value.as_bool())
                == Some(true);
        let walk_defaults = cua_driver_core::walk_defaults::active();
        let max_elements = view.max_elements(&args, WALK_LIMITS, walk_defaults, observation_only);
        let max_depth = view.max_depth(&args, WALK_LIMITS, walk_defaults, observation_only);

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

        // By default walk the AT-SPI tree and capture the screenshot. The
        // tree+screenshot pair is the default so the agent grounds on both and
        // cross-checks the (sometimes-lying) tree against the frame. An explicit
        // `include_screenshot:false` skips the grab; an unproven Wayland surface
        // returns the tree with a typed screenshot error instead of unrelated pixels.
        let should_capture = include_screenshot != Some(false) || screenshot_out_file.is_some();
        if !want_tree && !should_capture {
            return ToolResult::error(
                "Nothing to return: both include_accessibility_tree:false and \
                 include_screenshot:false. Set at least one to true, or pass \
                 screenshot_out_file to force a capture.",
            );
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
            if is_cold && args.get("timeout_ms").is_none() && walk_defaults.timeout_ms.is_none() {
                let app_name = wayland_app_name.clone();
                Some(
                    tokio::task::spawn_blocking(move || {
                        crate::walk_timeout::is_chromium_process(pid, app_name.as_deref())
                    })
                    .await
                    .unwrap_or(false),
                )
            } else {
                None
            };
        let timeout_ms = crate::walk_timeout::resolve_walk_timeout_ms(
            walk_defaults,
            args.get("timeout_ms"),
            is_cold,
            is_chromium_known.unwrap_or(false),
        );
        let walk_timeout = std::time::Duration::from_millis(timeout_ms);
        let state = self.state.clone();
        let state_for_capture = state.clone();
        let query_for_walk = query.clone();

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
            // Keep the exact delivered PNG for capture publication. The action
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
            let screenshot = if should_capture {
                // A screenshot-only read with a size cap (a live preview) asks
                // a GNOME helper with API 10 to downscale in the compositor,
                // and keeps the window's full size for frame_scale.
                let preview = if !want_tree && max_dim > 0 && crate::wayland::is_wayland() {
                    crate::wayland::shell_helper::screenshot_window_preview(xid, pid, max_dim)
                } else {
                    None
                };
                let captured = if let Some((png, width, height)) = preview {
                    Ok((CapturedImage::Png(png), Some((width, height)), None))
                } else if overlays.covers_window {
                    crate::screen_lock::capture_with_lock_preserving_fallback(
                        || {
                            overlays
                                .window_rect
                                .ok_or_else(|| anyhow::anyhow!("window geometry unavailable"))
                                .and_then(|(x, y, w, h)| {
                                    crate::capture::screenshot_root_region_png_with_overlay_report(
                                        x, y, w, h,
                                    )
                                })
                                .map(|(png, report)| (CapturedImage::Png(png), Some(report)))
                        },
                        || {
                            crate::routes::routes()
                                .capture_window_image_with_overlay_report(xid, Some(pid))
                        },
                    )
                    .map(|(image, report)| (image, None, report))
                } else {
                    crate::routes::routes()
                        .capture_window_image_with_overlay_report(xid, Some(pid))
                        .map(|(image, report)| (image, None, report))
                };
                match captured {
                    Ok((raw, original_size, report)) => {
                        let (orig_w, orig_h) = match original_size {
                            Some(size) => size,
                            None => raw.dimensions()?,
                        };
                        // X11 can resize pixels directly. Only the final PNG
                        // is delivered and published as an action frame.
                        let (png, w, h) = raw.encode(max_dim, ScreenshotEncoding::Png)?;
                        // An explicit per-call max_image_dimension (0 = native)
                        // is authoritative; the model-safe cap applies otherwise.
                        let cap = if explicit_max_image_dimension {
                            None
                        } else {
                            megapixel_long_edge_cap(w, h, WINDOW_SCREENSHOT_MAX_PIXELS)
                        };
                        let png = match cap {
                            Some(edge) => crate::capture::resize_png_if_needed(&png, edge)?,
                            None => png,
                        };
                        let (w, h) = crate::capture::png_dimensions_pub(&png)?;
                        let original_size = (w < orig_w || h < orig_h).then_some((orig_w, orig_h));
                        // Publish before writing `screenshot_out_file` so a
                        // concurrent lock transition never writes a stale PNG
                        // to disk and keeps the AT-SPI tree intact.
                        match crate::screen_lock::publish_or_withhold_locked_screenshot(|| {
                            if observation_only {
                                Ok(None)
                            } else {
                                crate::capture_action_frame::publish_window(
                                    &state_for_capture.capture_service,
                                    &args,
                                    &png,
                                    pid,
                                    xid,
                                    (w, h),
                                    (orig_w, orig_h),
                                )
                                .map(Some)
                            }
                        })? {
                            crate::screen_lock::ScreenshotPublish::Published(capture_id) => {
                                overlay_capture = report;
                                let (b64, file_path) = if let Some(ref path) = screenshot_out_file {
                                    std::fs::write(path, &png)?;
                                    (None, Some(path.clone()))
                                } else {
                                    use base64::{
                                        engine::general_purpose::STANDARD as B64, Engine as _,
                                    };
                                    (Some(B64.encode(&png)), None)
                                };
                                Some((b64, file_path, w, h, original_size, capture_id))
                            }
                            crate::screen_lock::ScreenshotPublish::WithheldLocked(error) => {
                                screenshot_error = Some(error);
                                None
                            }
                        }
                    }
                    Err(error)
                        if crate::wayland::is_surface_identity_unproven(&error)
                            || error.is::<crate::wayland::kwin_capture::WindowMinimized>()
                            || crate::screen_lock::is_screen_locked_error(&error) =>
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
                (overlays, window_meta),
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
                (overlays, window_meta),
                binds_window,
            ))) => {
                let mut content = Vec::new();
                let mut structured = json!({ "window_id": xid, "pid": pid });
                let screenshot_scale = shot_opt.as_ref().map(|(_, _, w, h, original_size, _)| {
                    original_size.map_or(1.0, |orig| {
                        cua_driver_core::element_frame::capture_scale((*w, *h), orig)
                    })
                });
                let mut published_snapshot = false;
                let mut invalidated = Vec::new();

                if let Some(mut tr) = tree_opt {
                    let count = tr
                        .nodes
                        .iter()
                        .filter(|n| n.element_index.is_some())
                        .count();
                    let mut header = format!(
                        "window_id={xid} pid={pid} elements={count} walk_ms={}\n",
                        tr.elapsed_ms
                    );
                    let source_reason =
                        describe_tree_source(&tr, binds_window, timeout_ms, &mut header);
                    let cold_start_reason = crate::walk_timeout::cold_start_timeout_reason(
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
                    structured["element_count"] = json!(count);
                    // `elements_complete` is a real claim now: a native walk that
                    // finished without hitting the deadline / node budget saw
                    // every node the application publishes. Truncated or
                    // fallback trees keep negative existence unknown.
                    structured["elements_complete"] = json!(tr.trusted && !tr.truncated);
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
                    structured["tree_markdown"] = json!(tr.tree_markdown);

                    // Elements bind to this window only when the walk proved
                    // the window's scope (`snapshot_binds_window`).
                    let target_scoped = binds_window;
                    if !observation_only && !target_scoped {
                        invalidated.extend(state.snapshots.remove(
                            pid as i32,
                            xid,
                            session_id.as_deref(),
                        ));
                        crate::atspi::snapshot::forget_window(pid, xid);
                    }
                    let (snapshot_id, replaced) = (!observation_only && target_scoped)
                        .then(|| {
                            state.snapshots.publish_for_session(
                                pid as i32,
                                xid,
                                crate::atspi::snapshot::update_snapshot(
                                    pid, xid, &tr.nodes, &tr.bounds,
                                ),
                                session_id.as_deref(),
                                screenshot_scale,
                            )
                        })
                        .flatten()
                        .unzip();
                    published_snapshot = snapshot_id.is_some();
                    if is_cold && published_snapshot {
                        let cold_budget = if tr.truncated
                            && tr.truncation_reason.as_deref() == Some("timeout")
                            && timeout_ms < crate::walk_timeout::COLD_START_CHROMIUM_WALK_TIMEOUT_MS
                        {
                            let is_chromium = match is_chromium_known {
                                Some(known) => known,
                                None => tokio::task::spawn_blocking(move || {
                                    crate::walk_timeout::is_chromium_process(
                                        pid,
                                        wayland_app_name.as_deref(),
                                    )
                                })
                                .await
                                .unwrap_or(false),
                            };
                            crate::walk_timeout::cold_start_budget_ms(is_chromium)
                        } else {
                            crate::walk_timeout::COLD_START_WALK_TIMEOUT_MS
                        };
                        if crate::walk_timeout::should_mark_warm(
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
                    invalidated.extend(replaced.into_iter().flatten());

                    // Structured `elements` array: one entry per actionable node.
                    // Shape: `{element_index, element_token, role, label,
                    // depth, actions?, parent_index?, frame?: {x,y,w,h}}`. Frame is
                    // included whenever AT-SPI Component.GetExtents(Screen)
                    // reported usable bounds; omitted otherwise (some
                    // toolkits leave bounds unset on hidden / virtual
                    // elements).
                    use std::collections::HashMap;
                    // The walk produces screen extents (what the element
                    // cache and hit-tests compare against). The published
                    // `frame` is the element's screen rectangle, as on macOS and
                    // Windows; `screenshot_frame` (added below) is the same
                    // rectangle in pixels of the screenshot in this response,
                    // the space of the pointer tools' window-local x/y. The
                    // window-local origin is the X11 window's root-relative
                    // origin, the one `window_bounds` and
                    // `coordinate_frame:"desktop"` translation use. A popup
                    // (override-redirect) window is not in the WM's client
                    // list; when its origin cannot be read, the popup's own
                    // screen rectangle is the origin.
                    let x11_window = (!crate::wayland::is_wayland())
                        .then(|| crate::atspi::native::x11_window_geometry(xid))
                        .flatten();
                    let bounds_by_idx: HashMap<usize, (i32, i32, u32, u32)> = bounds
                        .into_iter()
                        .map(|(i, x, y, w, h)| (i, (x, y, w, h)))
                        .collect();
                    let elements: Vec<serde_json::Value> = tr
                        .nodes
                        .iter()
                        .filter_map(|n| {
                            build_element_entry(
                                n,
                                snapshot_id,
                                bounds_by_idx.get(&n.element_index?).copied(),
                            )
                        })
                        .collect();
                    let elements = cua_driver_core::element_query::project_elements_for_query(
                        elements,
                        query.as_deref(),
                        &tr.tree_markdown,
                    );
                    let elements = framed_elements_first(elements);
                    // Screenshot pixels: the capture is the window's own X11
                    // drawable (screen pixels), downsized by delivered/native.
                    let elements = match (x11_window, &popup_meta, shot_opt.as_ref()) {
                        (Some(window), _, Some((_, _, w, h, orig_size, _))) => {
                            let scale = orig_size.map_or(1.0, |orig| {
                                cua_driver_core::element_frame::delivered_scale((*w, *h), orig)
                            });
                            with_x11_screenshot_frames(window, elements, (*w, *h), scale)
                        }
                        (None, Some(popup), Some((_, _, w, h, orig_size, _))) => {
                            let scale = orig_size.map_or(1.0, |orig| {
                                cua_driver_core::element_frame::delivered_scale((*w, *h), orig)
                            });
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
                    structured["total_element_count"] = json!(count);
                    structured["returned_element_count"] = json!(elements.len());
                    // Row bounds in the default text tree: a text-only model
                    // addresses a hover or pixel target from the row alone,
                    // in the same window screenshot pixels `move_cursor` and
                    // `click` take (read from `screenshot_frame`).
                    // Display-only rows (labels, hot zones, icons) carry a
                    // frame too; their screenshot pixels use the same origin
                    // and scale as the elements', unless the toolkit reports
                    // DIPs (then the rows stay unannotated).
                    let display_frames: Vec<Option<(i64, i64, i64, i64)>> =
                        match (x11_window, shot_opt.as_ref(), query.as_deref()) {
                            (Some(window), Some((_, _, w, h, orig_size, _)), None)
                                if dip_window_frame(window, &elements).is_none() =>
                            {
                                let scale = orig_size.map_or(1.0, |orig| {
                                    cua_driver_core::element_frame::delivered_scale((*w, *h), orig)
                                });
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
                        structured["tree_markdown"] = json!(annotated);
                        structured["tree_markdown_bounds"] =
                            json!("center_x,center_y wxh in window screenshot pixels");
                    }
                    structured["elements"] = json!(elements);
                    // Display-only rows of a window-scoped native walk. An
                    // application-wide tree would mix in other windows' text.
                    if target_scoped && tr.trusted {
                        cua_driver_core::element_query::publish_observations(
                            &mut structured,
                            std::mem::take(&mut tr.observations),
                            query.as_deref(),
                        );
                    }
                    // Surface 6: snapshot id mirror for debug correlation.
                    if let Some(snapshot_id) = snapshot_id {
                        structured["snapshot_id"] = json!(
                            cua_driver_core::element_token::format_snapshot_id(snapshot_id)
                        );
                    }
                    structured["_note"] = json!(
                        "Prefer `elements` — `tree_markdown` will continue to work \
                         but new fields will only be added to the structured side. \
                         Use `max_elements` / `max_depth` to bound the \
                         AT-SPI walk on apps with very large trees."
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
                        crate::walk_timeout::web_content_pending_note(tr.web_content_pending)
                    {
                        structured["web_content_pending"] = json!(note);
                        content.push(cua_driver_core::protocol::Content::text(note));
                    }
                }

                // A screenshot-only read adds an image but no element rows: it
                // refreshes the current snapshot's pixel frame in place and
                // keeps its tokens valid. Only a window with no element
                // snapshot yet gets a new capture-only one.
                let mut refreshed = None;
                if let (false, false, Some(scale)) =
                    (observation_only, published_snapshot, screenshot_scale)
                {
                    refreshed = state.snapshots.refresh_screenshot_for_session(
                        pid as i32,
                        xid,
                        session_id.as_deref(),
                        scale,
                        None,
                    );
                    if refreshed.is_none() {
                        if let Some((_, replaced)) = state.snapshots.publish_capture_for_session(
                            pid as i32,
                            xid,
                            crate::atspi::snapshot::AtspiSnapshot::from_nodes(&[]),
                            session_id.as_deref(),
                            screenshot_scale,
                        ) {
                            invalidated.extend(replaced);
                        }
                    }
                }
                if let Some(id) = refreshed {
                    let sid = cua_driver_core::element_token::format_snapshot_id(id);
                    content.push(cua_driver_core::protocol::Content::text(format!(
                        "Screenshot only: snapshot {sid} keeps its rows, and its element_tokens \
                         ({sid}:N) stay valid."
                    )));
                    structured["snapshot_id"] = json!(sid);
                    structured["screenshot_refreshed_snapshot"] = json!(true);
                }
                if !invalidated.is_empty() {
                    let ids: Vec<String> = invalidated
                        .into_iter()
                        .map(cua_driver_core::element_token::format_snapshot_id)
                        .collect();
                    content.push(cua_driver_core::protocol::Content::text(format!(
                        "Invalidated snapshots {}: their element_tokens are stale.",
                        ids.join(", ")
                    )));
                    structured["invalidated_snapshot_ids"] = json!(ids);
                }

                let has_screenshot = shot_opt.is_some();
                if let Some((b64_opt, file_path, w, h, orig_size, capture_id)) = shot_opt {
                    // ax mode + screenshot_out_file writes the PNG to disk and
                    // returns b64=None — never embed the image bytes in that case.
                    // Keep a text content part when the image went to disk so the
                    // response is never empty on the capture-only path (which has
                    // no tree markdown either).
                    if let Some(b64) = b64_opt {
                        content.push(cua_driver_core::protocol::Content::image_png(b64));
                    } else if let Some(fp) = &file_path {
                        content.push(cua_driver_core::protocol::Content::text(format!(
                            "window_id={xid} pid={pid} size={w}x{h} screenshot written to {fp}"
                        )));
                    }
                    structured["screenshot_width"] = json!(w);
                    structured["screenshot_height"] = json!(h);
                    structured["screenshot_frame_valid"] = json!(true);
                    if let Some(orig) = orig_size {
                        cua_driver_core::element_frame::publish_frame_dimensions(
                            &mut structured,
                            (w, h),
                            orig,
                        );
                    }
                    if !observation_only {
                        cua_driver_core::element_frame::publish_coordinate_space(
                            &mut structured,
                            w,
                            h,
                        );
                    }
                    // Surface 7: mirror the MCP image part's `mimeType` onto
                    // the structured payload so consumers don't have to sniff
                    // magic bytes off the base64 to know the format.
                    structured["screenshot_mime_type"] = json!("image/png");
                    if let Some(capture_id) = capture_id {
                        structured["capture_id"] = json!(capture_id);
                    }
                    if let Some(fp) = file_path {
                        structured["screenshot_file_path"] = json!(fp);
                    }
                    if let Some(report) = &overlay_capture {
                        if let Some(note) = crate::overlay_capture::publish_window_overlay_report(
                            &mut structured,
                            report,
                        ) {
                            content.push(cua_driver_core::protocol::Content::text(note));
                        }
                    }
                }
                if let Some(error) = &screenshot_error {
                    structured["screenshot_frame_valid"] = json!(false);
                    structured["screenshot_error"] = window_capture_error(xid, error);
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
                cua_driver_core::element_frame::publish_window_coordinate_frame(&mut structured);
                if display_only {
                    cua_driver_core::window_state_view::mark_display_only(&mut structured);
                }

                // The capture-only path (include_accessibility_tree:false) leaves
                // `content` empty when the screenshot was also unavailable — most
                // often on Wayland, where per-window capture cannot prove surface
                // identity. Return a structured error rather than a "successful"
                // response with no content parts.
                if content.is_empty() || (!want_tree && !has_screenshot) {
                    let reason_note = match &screenshot_error {
                        Some(reason) => format!(" and no screenshot could be captured ({reason})"),
                        None => " and no screenshot was returned".to_string(),
                    };
                    return ToolResult::error(format!(
                        "No content produced for window_id {xid}: the accessibility tree was \
                         skipped (include_accessibility_tree:false){reason_note}."
                    ))
                    .with_structured(structured);
                }

                if !observation_only {
                    cua_driver_core::window_state_view::apply(
                        &view,
                        &cua_driver_core::window_state_view::ViewContext {
                            pid: i64::from(pid),
                            window_id: xid,
                            key: cua_driver_core::window_state_view::ViewKey {
                                query: query.clone(),
                                max_elements,
                                max_depth,
                            },
                            focus_probe: None,
                        },
                        &mut content,
                        &mut structured,
                    );
                }

                ToolResult {
                    content,
                    is_error: None,
                    structured_content: Some(structured),
                    action_record: None,
                }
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

/// One-line, model-facing explanation of a partial tree and what to do about
/// it. Shared by the text header and the structured `degraded_reason`.
fn window_capture_error(xid: u64, error: &anyhow::Error) -> Value {
    if crate::screen_lock::is_screen_locked_error(error) {
        return crate::screen_lock::window_screenshot_error_payload(xid, error);
    }
    if error.is::<crate::wayland::kwin_capture::WindowMinimized>() {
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
        let entry = build_element_entry(&n, None, None).unwrap();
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
            let entry = build_element_entry(&n, None, None).unwrap();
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
            let entry = build_element_entry(&n, None, None).unwrap();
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
        let entry = build_element_entry(&n, None, None).unwrap();
        assert_eq!(entry["actions"], json!(["Press", "Open"]));
    }

    #[test]
    fn element_entry_mints_token_only_for_snapshot_members() {
        use cua_driver_core::snapshot_store::SnapshotPayload;

        let unproven = node(vec!["click".to_owned()]);
        let entry = build_element_entry(&unproven, Some(7), None).unwrap();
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
        let entry = build_element_entry(&proven, Some(7), None).unwrap();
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
            .filter_map(|n| build_element_entry(n, Some(7), None))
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
    use super::{GetWindowStateTool, ToolState};
    use cua_driver_core::tool::Tool;

    // T3 Code feature-detects the preview mode from this schema property.
    #[test]
    fn display_only_is_advertised() {
        let tool = GetWindowStateTool {
            state: ToolState::new(),
        };
        assert_eq!(
            tool.def().input_schema["properties"]["display_only"]["type"],
            "boolean"
        );
    }

    #[tokio::test]
    async fn display_only_refuses_accessibility_snapshot_requests() {
        let tool = GetWindowStateTool {
            state: ToolState::new(),
        };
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
}
#[cfg(test)]
mod window_capture_dimension_tests {
    use super::{GetWindowStateTool, ToolState};
    use cua_driver_core::tool::Tool;

    #[test]
    fn schema_exposes_zero_as_native_resolution() {
        let tool = GetWindowStateTool {
            state: ToolState::new(),
        };
        assert_eq!(
            tool.def().input_schema["properties"]["max_image_dimension"]["minimum"],
            0
        );
    }

    #[test]
    fn window_capture_error_reports_screen_locked_separately_from_minimized_and_wayland() {
        let locked = crate::screen_lock::admit(
            crate::screen_lock::LockScope::Capture,
            &crate::screen_lock::LockState::Locked("org.gnome.ScreenSaver active".into()),
            None,
        )
        .unwrap_err();
        let locked_payload = super::window_capture_error(99, &locked);
        assert_eq!(locked_payload["code"], "screen_locked");
        assert_eq!(locked_payload["window_id"], 99);
        assert!(locked_payload["reason"]
            .as_str()
            .is_some_and(|r| r.contains("org.gnome.ScreenSaver")));

        let minimized = anyhow::Error::new(crate::wayland::kwin_capture::WindowMinimized);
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
