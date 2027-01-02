// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Derive pixel coordinates from native accessibility geometry independently
//! of the driver's own element projection, including non-integer DPI scaling.
use cua_driver_testkit::ToolResponse;
#[cfg(not(target_os = "macos"))]
use cua_driver_testkit::{DaemonDriver, Driver};

pub type Rect = (f64, f64, f64, f64);

fn bounds(frame: &serde_json::Value) -> Rect {
    let field = |name: &str| {
        frame[name]
            .as_f64()
            .unwrap_or_else(|| panic!("missing {name} in {frame}"))
    };
    let (x, y) = (field("x"), field("y"));
    let (w, h) = if frame.get("w").is_some() {
        (field("w"), field("h"))
    } else {
        (field("width"), field("height"))
    };
    assert!(w > 0. && h > 0., "empty frame: {frame}");
    (x, y, w, h)
}

#[cfg(not(target_os = "macos"))]
pub fn window_bounds(driver: &mut DaemonDriver, pid: u32, wid: u64) -> Rect {
    let response = driver.call("list_windows", serde_json::json!({"pid":pid}));
    let window = response.structured()["windows"]
        .as_array()
        .and_then(|rows| rows.iter().find(|w| w["window_id"] == wid))
        .unwrap_or_else(|| panic!("missing window {wid}: {}", response.text()));
    bounds(window.get("bounds").unwrap_or(window))
}

#[cfg(target_os = "macos")]
pub fn window_bounds(state: &ToolResponse) -> Rect {
    let window = state.structured()["elements"]
        .as_array()
        .and_then(|rows| rows.iter().find(|row| row["role"] == "AXWindow"))
        .expect("AppKit window frame");
    bounds(&window["frame"])
}

#[cfg(windows)]
pub fn pixel_frame(state: &ToolResponse, identifier: &str, window: Rect) -> Rect {
    let index = cua_driver_testkit::ax::element_index_by_id(state.tree_text(), identifier)
        .unwrap_or_else(|| panic!("missing PX target {identifier:?}: {}", state.tree_text()));
    project(state, index, window)
}

pub fn project(state: &ToolResponse, index: u64, (wx, wy, ww, wh): Rect) -> Rect {
    let (x, y, w, h) = bounds(&state.element(index)["frame"]);
    let size = |axis: &str| {
        state.structured()[axis]
            .as_f64()
            .unwrap_or_else(|| panic!("missing {axis}: {}", state.structured()["screenshot_error"]))
    };
    let (sw, sh) = (size("screenshot_width"), size("screenshot_height"));
    let (sx, sy) = (sw / ww, sh / wh);
    let (x, y, w, h) = ((x - wx) * sx, (y - wy) * sy, w * sx, h * sy);
    // GTK can expose partially clipped controls. UIA targets must fit entirely.
    let inside = if cfg!(windows) {
        x >= 0. && x + w <= sw && y >= 0. && y + h <= sh
    } else {
        (0.0..sw).contains(&(x + w / 2.)) && (0.0..sh).contains(&(y + h / 2.))
    };
    assert!(
        inside,
        "element [{index}] ({x}, {y}, {w}, {h}) outside {sw}x{sh} screenshot"
    );
    (x, y, w, h)
}
