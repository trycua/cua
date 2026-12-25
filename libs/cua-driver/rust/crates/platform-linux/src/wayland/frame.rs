// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Logical output geometry shared by desktop capture, window rebasing and input.

use anyhow::{ensure, Context, Result};

const MAX_LOGICAL_PIXELS: u64 = 64 * 1024 * 1024;

pub(super) fn valid_dimensions(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_LOGICAL_PIXELS
}

/// One output's logical rectangle in compositor layout coordinates.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameOutput {
    pub name: String,
    pub scale: f64,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// The desktop action frame: the bounding box of every powered output
/// (enabled and not in DPMS standby), in logical compositor layout coordinates.
/// Desktop-scope screenshots, sizes and actions all use this frame, with
/// frame pixel (0, 0) at layout point (`x`, `y`). It is re-derived from the
/// compositor on every call, so monitors turned on or off take effect
/// immediately.
#[derive(Clone, Debug, PartialEq)]
pub struct DesktopFrame {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    /// Output scale reported with the frame: the largest scale among its
    /// outputs, so a single output reports its own scale.
    pub scale: f64,
    pub outputs: Vec<FrameOutput>,
}

impl DesktopFrame {
    pub fn to_layout(&self, x: i32, y: i32) -> (i32, i32) {
        (self.x.saturating_add(x), self.y.saturating_add(y))
    }

    pub fn to_local(&self, x: i32, y: i32) -> (i32, i32) {
        (x.saturating_sub(self.x), y.saturating_sub(self.y))
    }

    /// Whether a layout point lies on one of the frame's outputs. With
    /// several outputs the frame's bounding box can include gaps and outputs
    /// in standby, where the compositor would move the pointer to some other
    /// output edge instead of the point the caller saw.
    pub fn output_contains_layout(&self, x: i32, y: i32) -> bool {
        self.outputs.iter().any(|o| {
            let (x, y) = (i64::from(x), i64::from(y));
            x >= i64::from(o.x)
                && y >= i64::from(o.y)
                && x < i64::from(o.x) + i64::from(o.width)
                && y < i64::from(o.y) + i64::from(o.height)
        })
    }

    /// Move window geometry from layout coordinates into this frame, so it
    /// shares an origin with a screenshot of the frame. A window with no
    /// geometry (the compositor did not report one) has nothing to move.
    pub fn rebase_windows(&self, windows: &mut [crate::x11::WindowInfo]) {
        for window in windows.iter_mut().filter(|w| w.width > 0 && w.height > 0) {
            (window.x, window.y) = self.to_local(window.x, window.y);
        }
    }
}

impl DesktopFrame {
    /// The frame spanning `compositor`'s `outputs`.
    pub(super) fn spanning(compositor: &str, outputs: Vec<FrameOutput>) -> Result<Self> {
        let first = outputs
            .first()
            .with_context(|| format!("{compositor} announced no output layout"))?;
        let (mut x, mut y) = (first.x, first.y);
        let (mut right, mut bottom) = (i64::MIN, i64::MIN);
        let mut scale = first.scale;
        for output in &outputs {
            x = x.min(output.x);
            y = y.min(output.y);
            right = right.max(i64::from(output.x) + i64::from(output.width));
            bottom = bottom.max(i64::from(output.y) + i64::from(output.height));
            scale = scale.max(output.scale);
        }
        let width = u32::try_from(right - i64::from(x))?;
        let height = u32::try_from(bottom - i64::from(y))?;
        ensure!(
            valid_dimensions(width, height),
            "{compositor} outputs span {width}x{height} logical pixels, too large for one desktop frame"
        );
        Ok(Self {
            x,
            y,
            width,
            height,
            scale,
            outputs,
        })
    }

    pub(super) fn screen_report(self) -> (Self, serde_json::Value) {
        let monitors = self
            .outputs
            .iter()
            .map(|output| {
                let (frame_x, frame_y) = self.to_local(output.x, output.y);
                serde_json::json!({
                    "name": output.name, "width": output.width, "height": output.height,
                    "scale": output.scale, "powered": true,
                    "frame_x": frame_x, "frame_y": frame_y,
                })
            })
            .collect();
        (self, serde_json::Value::Array(monitors))
    }
}
