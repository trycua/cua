// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Project both indexed and display-only rows into the actual delivered
//! pixels. Do not resolve a second window or query a new accessibility tree.

use super::frame::CaptureMap;
use crate::atspi::grounding::{Grounding, LocalRect};
use crate::inventory::Provider;
use crate::layout::space::{CapturePx, Point, WindowLocal};
use cua_driver_contract::WindowObservation;
use serde_json::{json, Value};

type PixelRect = (i64, i64, i64, i64);
type Rect = (f64, f64, f64, f64);

struct Projection {
    local_size: (u32, u32),
    delivered: (u32, u32),
}

impl Projection {
    fn project(&self, (x, y, w, h): Rect) -> Option<PixelRect> {
        let (ow, oh) = self.local_size;
        let (dw, dh) = self.delivered;
        if [ow, oh, dw, dh].contains(&0)
            || w <= 0.0
            || h <= 0.0
            || ![x, y, w, h].iter().all(|v| v.is_finite())
        {
            return None;
        }
        let sx = f64::from(dw) / f64::from(ow);
        let sy = f64::from(dh) / f64::from(oh);
        let local = Point::<WindowLocal, f64>::new(x, y);
        let (x, y) = local.xy();
        let (x, y) = Point::<CapturePx, f64>::new(x * sx, y * sy).xy();
        let result = (
            x.round() as i64,
            y.round() as i64,
            (w * sx).round() as i64,
            (h * sy).round() as i64,
        );
        (result.2 > 0 && result.3 > 0).then_some(result)
    }

    fn local(&self, rect: &LocalRect) -> Option<PixelRect> {
        let (x, y) = rect.origin.xy();
        self.project((x.into(), y.into(), rect.size.0.into(), rect.size.1.into()))
    }
}
fn annotate(entry: &mut Value, pixels: Option<PixelRect>) {
    if let Some((x, y, w, h)) = pixels {
        entry["screenshot_frame"] = json!({"x":x,"y":y,"w":w,"h":h});
    }
}

impl CaptureMap {
    pub(crate) fn project(
        &self,
        delivered: (u32, u32),
        elements: &mut [Value],
        observations: &[WindowObservation],
        grounding: Option<&Grounding>,
    ) -> Result<Vec<Option<PixelRect>>, &'static str> {
        let basis = self.basis.ok_or("surface_identity_unproven")?;
        let projection = Projection {
            local_size: self.local_size,
            delivered,
        };
        if basis.provider == Provider::X11 {
            let (x, y) = self.origin.ok_or("window_geometry_unavailable")?;
            return Ok(project_x11(&projection, (x, y), elements, observations));
        }
        let tree = grounding.ok_or("ambiguous_accessible_root")?;
        if tree.basis != basis {
            return Err("window_changed_during_walk");
        }
        for entry in elements {
            let frame = entry["element_index"]
                .as_u64()
                .and_then(|index| usize::try_from(index).ok())
                .and_then(|index| tree.elements.get(&index))
                .and_then(|rect| projection.local(rect));
            annotate(entry, frame);
        }
        Ok((0..observations.len())
            .map(|index| {
                tree.observations
                    .get(&index)
                    .and_then(|rect| projection.local(rect))
            })
            .collect())
    }
}

fn project_x11(
    projection: &Projection,
    origin: (i32, i32),
    elements: &mut [Value],
    observations: &[WindowObservation],
) -> Vec<Option<PixelRect>> {
    let (ww, wh) = projection.local_size;
    let window = (origin.0, origin.1, ww as i32, wh as i32);
    let dip = dip_window_frame(window, elements);
    let (root, (ox, oy), scale) = match dip {
        Some((root, origin, scale)) => (Some(elements[root]["frame"].clone()), origin, scale),
        None => (None, (f64::from(origin.0), f64::from(origin.1)), 1.0),
    };
    let local =
        |x: f64, y: f64, w: f64, h: f64| ((x - ox) * scale, (y - oy) * scale, w * scale, h * scale);
    for entry in elements {
        let f = &entry["frame"];
        let pixels = if root.as_ref() == Some(f) {
            Some((
                0,
                0,
                projection.delivered.0.into(),
                projection.delivered.1.into(),
            ))
        } else if let [Some(x), Some(y), Some(w), Some(h)] =
            ["x", "y", "w", "h"].map(|key| f[key].as_f64())
        {
            projection.project(local(x, y, w, h))
        } else {
            None
        };
        annotate(entry, pixels);
    }
    // The screen units of display-only rows cannot be inferred from a
    // different toolkit's device-independent root.
    if dip.is_some() {
        return Vec::new();
    }
    observations
        .iter()
        .map(|row| {
            let f = row.frame.as_ref()?;
            projection.project(local(f.x, f.y, f.w, f.h))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::atspi::grounding::Measured;
    use crate::inventory::{Placement, WindowBasis, WindowKey};
    use crate::session::ProcessInstance;

    fn basis() -> WindowBasis {
        WindowBasis {
            key: WindowKey {
                generation: 7,
                id: 12,
            },
            owner: ProcessInstance {
                pid: 4,
                start_time: 10,
            },
            size: (400, 301),
            content_offset: (0, 0),
            provider: Provider::Niri,
        }
    }

    #[test]
    fn unplaced_and_placed_windows_have_same_local_pixels_but_only_placed_have_screen_bounds() {
        let basis = basis();
        for placement in [
            None,
            Some(Placement {
                x: -250,
                y: 10,
                width: 400,
                height: 301,
            }),
        ] {
            let measured = Measured {
                actions: vec![(4, 40, 60, 8, 20)],
                ..Default::default()
            }
            .ground(basis, placement);
            if placement.is_none() {
                assert!(measured.actions.is_empty())
            } else {
                assert_eq!(measured.actions, vec![(4, -210, 70, 8, 20)])
            }
            let map = CaptureMap {
                basis: Some(basis),
                key: basis.key,
                native: None,
                origin: placement.map(|r| (r.x, r.y)),
                local_size: basis.size,
            };
            let mut elements = vec![json!({"element_index":4}), json!({"element_index":3})];
            map.project((200, 151), &mut elements, &[], measured.local.as_ref())
                .unwrap();
            assert_eq!(
                elements[0]["screenshot_frame"],
                json!({"x":20,"y":30,"w":4,"h":10})
            );
            assert!(elements[1].get("screenshot_frame").is_none());
            assert!(elements[0].get("frame").is_none());
        }
    }

    #[test]
    fn equal_sizes_cannot_join_a_reused_pid_sibling_or_restarted_session() {
        let basis = basis();
        let measured = Measured {
            actions: vec![(1, 2, 3, 4, 5)],
            ..Default::default()
        }
        .ground(basis, None);
        for change in 0..5 {
            let mut changed = basis;
            match change {
                0 => changed.owner.start_time += 1,
                1 => changed.key.id += 1,
                2 => changed.key.generation += 1,
                3 => changed.content_offset.0 += 1,
                _ => changed.size.1 += 1,
            }
            let map = CaptureMap {
                basis: Some(changed),
                key: changed.key,
                native: None,
                origin: None,
                local_size: changed.size,
            };
            let mut elements = vec![json!({"element_index":1})];
            assert!(map
                .project((200, 151), &mut elements, &[], measured.local.as_ref())
                .is_err());
            assert!(elements[0].get("screenshot_frame").is_none());
        }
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
    use super::{project_x11, Projection};
    use serde_json::json;

    fn frames(
        window: (i32, i32, i32, i32),
        elements: Vec<serde_json::Value>,
    ) -> Vec<serde_json::Value> {
        let delivered = (window.2 as u32, window.3 as u32);
        let mut elements = elements;
        project_x11(
            &Projection {
                local_size: delivered,
                delivered,
            },
            (window.0, window.1),
            &mut elements,
            &[],
        );
        elements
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
