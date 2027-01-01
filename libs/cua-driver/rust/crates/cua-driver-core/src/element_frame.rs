// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `get_window_state` element rectangles in the two coordinate spaces a
//! caller uses.
//!
//! `frame` is the element's rectangle in screen coordinates on every platform
//! (the space of `scope:"desktop"` actions). `screenshot_frame` is the same
//! rectangle in pixels of the window screenshot returned by the same response
//! — the space of window-local pointer `x`/`y` — so a caller that grounds on
//! the screenshot can click an element's centre without knowing the window
//! origin or the screenshot's downsizing. Each backend supplies the window
//! origin and the delivered-pixels-per-screen-unit scale of its own capture;
//! the arithmetic is shared here.

use serde_json::{json, Value};

/// Add `screenshot_frame` to every element that has a screen `frame`.
///
/// `origin` is the screen position of the screenshot's top-left pixel and
/// `scale` the number of delivered screenshot pixels per screen unit
/// (`< 1.0` when the capture was downsized, `2.0` for a full-size Retina
/// capture of a point-based frame).
pub fn with_screenshot_frames(elements: Vec<Value>, origin: (f64, f64), scale: f64) -> Vec<Value> {
    if !(scale.is_finite() && scale > 0.0) {
        return elements;
    }
    elements
        .into_iter()
        .map(|mut entry| {
            if let Some(frame) = screenshot_frame(&entry["frame"], origin, scale) {
                entry["screenshot_frame"] = frame;
            }
            entry
        })
        .collect()
}

/// `frame_note` on a window read: which coordinate space each field is in.
pub const WINDOW_FRAME_NOTE: &str = "x/y for click / drag / scroll on this window are pixels of \
     THIS screenshot as returned by the driver (window-local, 0..screenshot_width x \
     0..screenshot_height, also published as coordinate_space), as is each element's \
     screenshot_frame; an element's frame is in screen coordinates, so pass the centre of its \
     screenshot_frame, not of its frame, as x/y. If a host or model client rescales the image \
     before reading coordinates, either convert x/y back to screenshot_width x \
     screenshot_height or pass coordinate_space:{width,height} with the rescaled image size. \
     frame_scale < 1 says the window was downsized to this screenshot. window_bounds is where it \
     sits on the screen. Pass scope:\"desktop\" only for get_desktop_state pixels.";

/// Mark a window read's pointer coordinates as window-local screenshot pixels.
pub fn publish_window_coordinate_frame(structured: &mut Value) {
    structured["coordinate_frame"] = json!("window");
    structured["frame_note"] = json!(WINDOW_FRAME_NOTE);
}

/// Publish `coordinate_space` (`{width, height}`) naming the exact pixel grid
/// accepted for coordinates read off the screenshot returned by the driver.
pub fn publish_coordinate_space(structured: &mut Value, width: u32, height: u32) {
    if width > 0 && height > 0 {
        structured["coordinate_space"] = json!({ "width": width, "height": height });
    }
}

/// Native-capture pixels per delivered screenshot pixel, falling back to the
/// height axis when only height was downsized (for example a 1-px-wide window).
pub fn capture_scale(delivered: (u32, u32), captured: (u32, u32)) -> f64 {
    let (dw, dh) = delivered;
    let (cw, ch) = captured;
    if dw > 0 && cw > 0 && dw != cw {
        f64::from(cw) / f64::from(dw)
    } else if dh > 0 && ch > 0 && dh != ch {
        f64::from(ch) / f64::from(dh)
    } else {
        1.0
    }
}

/// Publish `frame_scale` (delivered screenshot pixels per captured window
/// pixel) and the captured width/height, only when the capture was downsized
/// on either axis. A caller that reads no `frame_scale` can take screenshot
/// pixels as native captured pixels.
pub fn publish_frame_dimensions(
    structured: &mut Value,
    delivered: (u32, u32),
    captured: (u32, u32),
) {
    let (dw, dh) = delivered;
    let (cw, ch) = captured;
    let downsized_w = cw > 0 && dw < cw;
    let downsized_h = ch > 0 && dh < ch;
    if !downsized_w && !downsized_h {
        return;
    }
    let scale = if downsized_w {
        f64::from(dw) / f64::from(cw)
    } else {
        f64::from(dh) / f64::from(ch)
    };
    structured["frame_scale"] = json!(scale);
    structured["screenshot_original_width"] = json!(cw);
    if ch > 0 {
        structured["screenshot_original_height"] = json!(ch);
    }
}

fn screenshot_frame(frame: &Value, (ox, oy): (f64, f64), scale: f64) -> Option<Value> {
    let x = frame.get("x")?.as_f64()?;
    let y = frame.get("y")?.as_f64()?;
    let w = frame.get("w")?.as_f64()?;
    let h = frame.get("h")?.as_f64()?;
    let left = ((x - ox) * scale).round() as i64;
    let top = ((y - oy) * scale).round() as i64;
    let right = ((x - ox + w) * scale).round() as i64;
    let bottom = ((y - oy + h) * scale).round() as i64;
    Some(json!({
        "x": left,
        "y": top,
        "w": right - left,
        "h": bottom - top,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_frame_maps_into_the_delivered_screenshot() {
        let elements = vec![
            json!({"element_index": 0, "frame": {"x": 144, "y": 150, "w": 100, "h": 40}}),
            json!({"element_index": 1}),
        ];
        let out = with_screenshot_frames(elements, (44.0, 40.0), 0.5);
        assert_eq!(
            out[0]["screenshot_frame"],
            json!({"x": 50, "y": 55, "w": 50, "h": 20})
        );
        // Unchanged screen frame; no frame, no screenshot_frame.
        assert_eq!(out[0]["frame"]["x"], 144);
        assert!(out[1].get("screenshot_frame").is_none());
    }

    #[test]
    fn point_frames_scale_to_retina_pixels() {
        let elements = vec![json!({"frame": {"x": 110.5, "y": 220.0, "w": 30.0, "h": 10.0}})];
        let out = with_screenshot_frames(elements, (100.0, 200.0), 2.0);
        assert_eq!(
            out[0]["screenshot_frame"],
            json!({"x": 21, "y": 40, "w": 60, "h": 20})
        );
    }

    #[test]
    fn frame_scale_is_published_only_for_a_downsized_capture() {
        let mut downsized = json!({});
        publish_frame_dimensions(&mut downsized, (1568, 0), (2560, 0));
        assert_eq!(downsized["frame_scale"], json!(1568.0 / 2560.0));
        assert_eq!(downsized["screenshot_original_width"], 2560);

        for (delivered, captured) in [(1334, 1334), (100, 0)] {
            let mut native = json!({});
            publish_frame_dimensions(&mut native, (delivered, 0), (captured, 0));
            assert_eq!(native, json!({}), "{delivered}/{captured}");
        }
    }

    /// A caller that clicks an element by its screen `frame` lands off target
    /// whenever the window is not at the screen origin or was downsized
    /// (cua#3343); the note must point it at `screenshot_frame`.
    #[test]
    fn window_frame_note_names_the_click_space() {
        let mut structured = json!({});
        publish_window_coordinate_frame(&mut structured);
        assert_eq!(structured["coordinate_frame"], "window");
        let note = structured["frame_note"].as_str().unwrap();
        assert!(note.contains("screenshot_frame"), "{note}");
        assert!(note.contains("screen coordinates"), "{note}");
        assert!(note.contains("coordinate_space"), "{note}");
        assert!(note.contains("rescal"), "{note}");
    }

    #[test]
    fn frame_dimensions_and_coordinate_space_cover_both_axes() {
        let mut downsized = json!({});
        publish_frame_dimensions(&mut downsized, (1099, 696), (2880, 1824));
        assert_eq!(downsized["frame_scale"], json!(1099.0 / 2880.0));
        assert_eq!(downsized["screenshot_original_width"], 2880);
        assert_eq!(downsized["screenshot_original_height"], 1824);
        assert_eq!(capture_scale((1099, 696), (2880, 1824)), 2880.0 / 1099.0);

        // Height-only downscale (for example a 1-px-wide window).
        let mut tall = json!({});
        publish_frame_dimensions(&mut tall, (1, 1000), (1, 2000));
        assert_eq!(tall["frame_scale"], json!(0.5));
        assert_eq!(tall["screenshot_original_width"], 1);
        assert_eq!(tall["screenshot_original_height"], 2000);
        assert_eq!(capture_scale((1, 1000), (1, 2000)), 2.0);

        let mut native = json!({});
        publish_frame_dimensions(&mut native, (800, 600), (800, 600));
        assert_eq!(native, json!({}));
        assert_eq!(capture_scale((800, 600), (800, 600)), 1.0);

        let mut space = json!({});
        publish_coordinate_space(&mut space, 1099, 696);
        assert_eq!(
            space["coordinate_space"],
            json!({"width": 1099, "height": 696})
        );
        let mut empty = json!({});
        publish_coordinate_space(&mut empty, 0, 696);
        assert_eq!(empty, json!({}));
    }

    #[test]
    fn a_degenerate_scale_adds_nothing() {
        let elements = vec![json!({"frame": {"x": 1, "y": 2, "w": 3, "h": 4}})];
        let out = with_screenshot_frames(elements, (0.0, 0.0), 0.0);
        assert!(out[0].get("screenshot_frame").is_none());
    }

    #[test]
    fn screenshot_frame_width_matches_the_rounded_edge_span() {
        let elements = vec![json!({"frame": {"x": 1.0, "y": 2.0, "w": 11.0, "h": 11.0}})];
        let out = with_screenshot_frames(elements, (0.0, 0.0), 0.5);
        let sf = &out[0]["screenshot_frame"];
        let left = sf["x"].as_i64().unwrap();
        let top = sf["y"].as_i64().unwrap();
        let w = sf["w"].as_i64().unwrap();
        let h = sf["h"].as_i64().unwrap();
        assert_eq!(left, 1, "round(1.0 * 0.5) = round(0.5) = 1");
        assert_eq!(top, 1, "round(2.0 * 0.5) = round(1.0) = 1");
        let right = ((1.0 + 11.0) * 0.5_f64).round() as i64;
        let bottom = ((2.0 + 11.0) * 0.5_f64).round() as i64;
        assert_eq!(
            w,
            right - left,
            "width must equal the rounded right edge minus the rounded left edge"
        );
        assert_eq!(
            h,
            bottom - top,
            "height must equal the rounded bottom edge minus the rounded top edge"
        );
    }
}
