// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The desktop's logical layout, and the space desktop input is addressed in.

use super::frame::DesktopFrame;
use super::{is_wayland, logical_layout};

/// How one desktop-scope action is addressed: desktop-frame points (from
/// `get_desktop_state`) convert to layout coordinates from a single snapshot.
/// A compositor that reports no logical layout keeps the frame at the layout
/// origin, in the pixels of its first output.
#[derive(Clone, Debug, Default)]
pub struct DesktopInputSpace {
    frame: Option<DesktopFrame>,
    distorted: Option<logical_layout::DistortedCapture>,
}

impl DesktopInputSpace {
    pub fn current() -> anyhow::Result<Self> {
        Ok(desktop_layout()?.map_or_else(Self::default, |layout| Self {
            frame: Some(layout.frame),
            distorted: layout.distorted,
        }))
    }

    /// Layout coordinates of a desktop-frame point.
    pub fn to_layout(&self, x: i32, y: i32) -> (i32, i32) {
        self.frame
            .as_ref()
            .map_or((x, y), |frame| frame.to_layout(x, y))
    }

    /// Layout coordinates of a desktop-frame point that input may target.
    /// On a multi-monitor frame a point in a gap or on an output in standby
    /// is refused rather than left for the compositor to move to another
    /// output edge. A single output keeps the existing edge clamping.
    pub fn input_layout(&self, x: i32, y: i32) -> anyhow::Result<(i32, i32)> {
        let Some(frame) = self.frame.as_ref() else {
            return Ok((x, y));
        };
        let (layout_x, layout_y) = frame.to_layout(x, y);
        anyhow::ensure!(
            frame.outputs.len() <= 1 || frame.output_contains_layout(layout_x, layout_y),
            "desktop point ({x}, {y}) is not on a powered monitor in the current layout; call get_desktop_state again"
        );
        if let Some(distorted) = &self.distorted {
            distorted.admit(frame, (x, y), (layout_x, layout_y))?;
        }
        Ok((layout_x, layout_y))
    }
}

/// The logical rectangles Mutter and KWin expose through xdg-output.
pub(crate) fn desktop_layout() -> anyhow::Result<Option<logical_layout::DesktopLayout>> {
    if is_wayland() {
        logical_layout::desktop_layout()
    } else {
        Ok(None)
    }
}

pub(crate) fn screen_report() -> anyhow::Result<Option<(DesktopFrame, serde_json::Value)>> {
    if is_wayland() {
        logical_layout::screen_report()
    } else {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::super::frame::FrameOutput;
    use super::*;

    fn space() -> DesktopInputSpace {
        DesktopInputSpace {
            frame: Some(DesktopFrame {
                x: 100,
                y: 50,
                width: 250,
                height: 100,
                scale: 1.0,
                outputs: vec![
                    FrameOutput {
                        scale: 1.,
                        name: "DP-1".into(),
                        x: 100,
                        y: 50,
                        width: 100,
                        height: 100,
                    },
                    FrameOutput {
                        scale: 1.,
                        name: "DP-2".into(),
                        x: 250,
                        y: 50,
                        width: 100,
                        height: 100,
                    },
                ],
            }),
            distorted: None,
        }
    }

    #[test]
    fn multi_output_frame_adds_the_frame_origin_and_refuses_a_gap() {
        let space = space();
        assert_eq!(space.to_layout(0, 0), (100, 50));
        assert_eq!(space.input_layout(10, 10).unwrap(), (110, 60));
        assert_eq!(space.input_layout(160, 10).unwrap(), (260, 60));
        assert!(
            space.input_layout(125, 10).is_err(),
            "layout (225, 60) is between two outputs"
        );
    }
}
