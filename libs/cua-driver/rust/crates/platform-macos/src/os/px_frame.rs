// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one place that turns window screenshot pixels into screen points. A missing window is a
//! refusal, never a guess (#2237).

use crate::{
    capture,
    windows::{self, describe_window_coalesced, WindowBounds, WindowDescription},
};
use cua_driver_core::os_backend::{backing_scale, PixelPoint, Refusal, RefusalCode};
use std::time::Instant;

/// A window's screen origin plus the physical-pixels-per-logical-point scale
/// of its `screencapture` output.
#[derive(Debug, Clone)]
pub struct WindowPxFrame {
    pub bounds: WindowBounds,
    /// Physical capture pixels per logical point (1.0 non-Retina, 2.0 Retina).
    pub scale: f64,
    pub native_size: (u32, u32),
}

impl WindowPxFrame {
    /// The screen point and the window-local point of a capture pixel.
    pub fn to_screen(&self, cx: f64, cy: f64) -> ((f64, f64), (f64, f64)) {
        let (lx, ly) = (cx / self.scale, cy / self.scale);
        ((self.bounds.x + lx, self.bounds.y + ly), (lx, ly))
    }
}

/// Refuse a window-local point outside the window at `bounds`.
pub fn refuse_outside(
    wid: u32,
    (lx, ly): (f64, f64),
    bounds: &WindowBounds,
) -> Result<(), Refusal> {
    if lx >= 0.0 && ly >= 0.0 && lx <= bounds.width && ly <= bounds.height {
        return Ok(());
    }
    Err(outside(wid, (lx, ly), bounds))
}

pub(crate) fn outside(wid: u32, (lx, ly): (f64, f64), bounds: &WindowBounds) -> Refusal {
    let whole = |value: f64| value.round() as i32;
    let (width, height) = (whole(bounds.width), whole(bounds.height));
    Refusal::new(
        RefusalCode::InvalidArguments,
        format!("the point is outside window {wid}, which is {width}x{height} points"),
    )
    .reason("point_outside_window")
    .target(None, u64::from(wid))
    .at(PixelPoint {
        window: (whole(lx), whole(ly)),
        screen: Some((whole(bounds.x + lx), whole(bounds.y + ly))),
    })
}

/// Where `window_id` is and how large its capture pixels are. Only a window whose size is not known
/// yet, a sheet or a panel is measured with a capture (#2237, #9254). Blocks.
pub fn resolve_window_px_frame(window_id: u32) -> Result<WindowPxFrame, Refusal> {
    resolve(None, window_id).map(|(frame, _)| frame)
}

fn resolve(
    pid: Option<i32>,
    window_id: u32,
) -> Result<(WindowPxFrame, WindowDescription), Refusal> {
    let started = Instant::now();
    let window = describe_window_coalesced(window_id)
        .filter(|window| framed(window, pid))
        .ok_or_else(|| windows::gone(window_id))?;
    let bounds = window.bounds.clone();
    let (native_size, scale, px_frame_source, why) = match capture::known_window_size(&window) {
        Ok(known) => (known.pixels, known.scale, known.source, None),
        Err(why) => {
            let size = capture::native_image(&window)?.dimensions()?;
            let scale = backing_scale((bounds.width, bounds.height), size)?;
            (size, scale, "captured", Some(why))
        }
    };
    let elapsed_us = started.elapsed().as_micros() as u64;
    tracing::debug!(window_id, px_frame_source, why, elapsed_us, "pixel frame");
    let frame = WindowPxFrame {
        bounds,
        scale,
        native_size,
    };
    Ok((frame, window))
}

/// Whether `info` is eligible to resolve pixel-frame dimensions from a cached
/// screenshot or display-contained bounds without issuing a capture.
pub(crate) fn cached_dimensions_eligible(info: &WindowDescription, foreground: bool) -> bool {
    foreground || (info.layer == 0 && info.is_on_screen && info.alpha > 0.0)
}

/// Resolve `window`'s pixel frame strictly without capturing it. Returns
/// `None` when a capture is required so the caller falls back to the full path.
pub(crate) fn try_resolve_frame_without_capture(
    window: &WindowDescription,
) -> Option<(WindowPxFrame, &'static str)> {
    let known = capture::known_window_size(window).ok()?;
    Some((
        WindowPxFrame {
            bounds: window.bounds.clone(),
            scale: known.scale,
            native_size: known.pixels,
        },
        known.source,
    ))
}

/// Whether `window` is `pid`'s and has a rectangle: rows without bounds read as 0×0.
pub(crate) fn framed(window: &WindowDescription, pid: Option<i32>) -> bool {
    let WindowBounds {
        x,
        y,
        width,
        height,
    } = window.bounds;
    pid.is_none_or(|pid| window.pid == pid)
        && [x, y, width, height].iter().all(|v| v.is_finite())
        && width > 0.0
        && height > 0.0
}

/// `window_id`'s frame, and the facts it was read from, so that the caller's
/// gate need not read them again.
pub(crate) async fn resolve_or_refuse(
    pid: i32,
    window_id: u32,
) -> Result<(WindowPxFrame, WindowDescription), Refusal> {
    let lookup = move || resolve(Some(pid), window_id);
    let resolved = cua_driver_core::desktop_state::spawn_blocking(lookup).await;
    resolved.map_err(Refusal::task)?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(scale: f64) -> WindowPxFrame {
        WindowPxFrame {
            bounds: WindowBounds {
                x: 100.0,
                y: 580.0,
                width: 500.0,
                height: 500.0,
            },
            scale,
            native_size: ((500. * scale) as u32, (500. * scale) as u32),
        }
    }

    #[test]
    fn resolves_window_local_pixels_to_screen_at_each_scale() {
        let expected = ((130.0, 620.0), (30.0, 40.0));
        assert_eq!(frame(1.0).to_screen(30.0, 40.0), expected);
        // A point 60 capture px in is 30 pt in.
        assert_eq!(frame(2.0).to_screen(60.0, 80.0), expected);
    }

    #[test]
    fn a_window_without_a_rectangle_or_of_another_app_has_no_frame() {
        let window = |width| WindowDescription {
            window_id: 7,
            pid: 42,
            app_name: "App".into(),
            title: String::new(),
            bounds: WindowBounds {
                width,
                ..frame(1.0).bounds
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };
        assert!(framed(&window(500.0), None));
        assert!(framed(&window(500.0), Some(42)));
        assert!(!framed(&window(500.0), Some(43)));
        assert!(!framed(&window(0.0), Some(42)));
        assert!(!framed(&window(f64::NAN), Some(42)));
    }
}
