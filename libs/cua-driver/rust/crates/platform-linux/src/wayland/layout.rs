// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The desktop's logical layout as the active compositor reports it, and the
//! space virtual-pointer coordinates are mapped into.

use super::compositor::{owner, owner_route};
use super::frame::{DesktopFrame, DesktopSnapshot};
use super::{is_wayland, logical_layout};
use cua_driver_core::os::Monitor;

/// A desktop-frame coordinate fell outside every active output in the current
/// desktop layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PointOutsideDesktop {
    pub x: i32,
    pub y: i32,
    pub bounds: (i32, i32, u32, u32),
}

impl std::fmt::Display for PointOutsideDesktop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (bx, by, bw, bh) = self.bounds;
        write!(
            f,
            "desktop point ({}, {}) is outside the active desktop layout ({}, {}, {}x{}); call get_desktop_state again",
            self.x, self.y, bx, by, bw, bh
        )
    }
}

impl std::error::Error for PointOutsideDesktop {}

/// Validate global input points and size the virtual pointer from one
/// compositor snapshot. Core has already translated screenshot coordinates.
#[derive(Clone, Debug, Default)]
pub struct DesktopInputSpace {
    pub(super) snapshot: Option<DesktopSnapshot>,
    distorted: Option<logical_layout::DistortedCapture>,
}

impl DesktopInputSpace {
    pub fn current() -> anyhow::Result<Self> {
        Self::for_display(false)
    }

    pub(crate) fn for_display(named: bool) -> anyhow::Result<Self> {
        if let Some(owner) = owner() {
            return Ok(Self {
                snapshot: Some(owner.desktop_snapshot()?),
                distorted: None,
            });
        }
        let Some(layout) = logical_desktop_layout(named)? else {
            return Ok(Self::default());
        };
        let pointer =
            (layout.backend == crate::routes::Backend::Wlr).then(|| layout.frame.bounds());
        Ok(Self {
            snapshot: Some(DesktopSnapshot {
                frame: layout.frame,
                pointer,
            }),
            distorted: layout.distorted,
        })
    }

    /// Reject out-of-bounds desktop points, multi-monitor gaps, sleeping
    /// outputs and distorted captures before sending input.
    pub fn input_layout(&self, x: i32, y: i32) -> anyhow::Result<(i32, i32)> {
        if let Some(snapshot) = &self.snapshot {
            let frame = &snapshot.frame;
            let inside = if !frame.outputs.is_empty() {
                frame.output_contains_layout(x, y)
            } else if frame.width > 0 && frame.height > 0 {
                let x = i64::from(x);
                let y = i64::from(y);
                let fx = i64::from(frame.x);
                let fy = i64::from(frame.y);
                x >= fx
                    && y >= fy
                    && x < fx + i64::from(frame.width)
                    && y < fy + i64::from(frame.height)
            } else {
                true
            };
            if !inside {
                return Err(PointOutsideDesktop {
                    x,
                    y,
                    bounds: (frame.x, frame.y, frame.width, frame.height),
                }
                .into());
            }
            if let Some(distorted) = &self.distorted {
                distorted.admit(frame, frame.from_layout(x, y), (x, y))?;
            }
        }
        Ok((x, y))
    }
}

/// The layout from the compositor's own IPC, else the logical rectangles
/// Mutter and KWin expose through xdg-output.
pub(crate) fn desktop_layout(named: bool) -> anyhow::Result<Option<logical_layout::DesktopLayout>> {
    match ipc_layout()? {
        None if is_wayland() => logical_layout::desktop_layout(named),
        layout => Ok(layout),
    }
}

pub(crate) fn ipc_layout() -> anyhow::Result<Option<logical_layout::DesktopLayout>> {
    let Some((backend, owner)) = owner_route() else {
        return Ok(None);
    };
    let (frame, composite) = owner.capture_layout()?;
    Ok(Some(logical_layout::DesktopLayout {
        backend,
        frame,
        composite,
        distorted: None,
    }))
}

pub(super) fn logical_desktop_layout(
    named: bool,
) -> anyhow::Result<Option<logical_layout::DesktopLayout>> {
    if !is_wayland() || owner().is_some() {
        return Ok(None);
    }
    logical_layout::desktop_layout(named)
}

pub(crate) fn screen_report() -> anyhow::Result<Option<(DesktopFrame, Vec<Monitor>)>> {
    match owner() {
        Some(owner) => owner.screen_report().map(Some),
        None if is_wayland() => logical_layout::screen_report(),
        None => Ok(None),
    }
}

/// Pointer space for `zwlr_virtual_pointer_v1::motion_absolute`, as
/// `(origin_x, origin_y, extent_w, extent_h)`. The compositor maps
/// `x / x_extent` onto its logical layout, so the extent must be in the
/// caller's coordinate frame. Hyprland maps absolute motion across the
/// bounding box of every enabled output's logical rectangle, not just the
/// first `wl_output`; a scaled output's `wl_output` mode is physical and
/// would land every motion at `1 / scale` of its target. Hyprland qualifies
/// every valid `wl_output` transform (`0..=7`) and fails closed on invalid
/// monitor geometry rather than falling back to a single `wl_output` mode.
pub(super) fn virtual_pointer_space(
    output_mode: (u32, u32),
) -> anyhow::Result<(i32, i32, u32, u32)> {
    let layout = owner().map_or(Ok(None), |owner| owner.pointer_space())?;
    Ok(select_virtual_pointer_space(output_mode, layout))
}

pub(super) fn select_virtual_pointer_space(
    output_mode: (u32, u32),
    compositor_layout: Option<(i32, i32, u32, u32)>,
) -> (i32, i32, u32, u32) {
    let (x, y, width, height) = compositor_layout.unwrap_or((0, 0, output_mode.0, output_mode.1));
    (x, y, width.max(1), height.max(1))
}

#[cfg(test)]
mod tests {
    use super::super::frame::FrameOutput;
    use super::*;

    fn space() -> DesktopInputSpace {
        DesktopInputSpace {
            snapshot: Some(DesktopSnapshot {
                frame: DesktopFrame {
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
                },
                pointer: None,
            }),
            distorted: None,
        }
    }

    #[test]
    fn global_input_keeps_the_frame_origin_and_refuses_a_gap() {
        let space = space();
        assert_eq!(space.input_layout(110, 60).unwrap(), (110, 60));
        assert_eq!(space.input_layout(260, 60).unwrap(), (260, 60));
        assert!(
            space.input_layout(225, 60).is_err(),
            "layout (225, 60) is between two outputs"
        );
    }

    #[test]
    fn single_output_desktop_refuses_out_of_bounds_points() {
        let single = DesktopInputSpace {
            snapshot: Some(DesktopSnapshot {
                frame: DesktopFrame {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale: 1.0,
                    outputs: vec![FrameOutput {
                        scale: 1.0,
                        name: "Virtual-1".into(),
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    }],
                },
                pointer: None,
            }),
            distorted: None,
        };
        assert_eq!(single.input_layout(0, 0).unwrap(), (0, 0));
        assert_eq!(single.input_layout(1919, 1079).unwrap(), (1919, 1079));
        for bad in [(-1, 100), (100, -5), (1920, 500), (500, 1080), (9999, 9999)] {
            let err = single.input_layout(bad.0, bad.1).unwrap_err();
            assert!(
                err.is::<PointOutsideDesktop>(),
                "expected PointOutsideDesktop for {bad:?}, got {err:?}"
            );
        }

        // Empty-outputs fallback must not narrow width/height via `as i32`.
        let huge = DesktopInputSpace {
            snapshot: Some(DesktopSnapshot {
                frame: DesktopFrame {
                    x: 0,
                    y: 0,
                    width: i32::MAX as u32 + 10,
                    height: i32::MAX as u32 + 10,
                    scale: 1.0,
                    outputs: Vec::new(),
                },
                pointer: None,
            }),
            distorted: None,
        };
        assert_eq!(huge.input_layout(100, 200).unwrap(), (100, 200));
        assert!(huge
            .input_layout(-1, 0)
            .unwrap_err()
            .is::<PointOutsideDesktop>());
    }
}
