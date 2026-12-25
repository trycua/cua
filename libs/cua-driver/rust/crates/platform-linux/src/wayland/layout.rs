// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The desktop's logical layout as the active compositor reports it, and the
//! space virtual-pointer coordinates are mapped into.

use super::frame::{DesktopFrame, DesktopSnapshot};
use super::{hyprland, is_wayland, logical_layout, niri, umbriel_ipc};
use crate::routes::Backend;

/// How one desktop-scope action is addressed: desktop-frame points (from
/// `get_desktop_state`) convert to layout coordinates, and the virtual pointer
/// is sized, from a single compositor snapshot. Compositors without an adapter
/// keep the frame at the layout origin and the pointer on the output's own mode.
#[derive(Clone, Debug, Default)]
pub struct DesktopInputSpace {
    pub(super) snapshot: Option<DesktopSnapshot>,
    kwin_distorted: Option<logical_layout::DistortedCapture>,
}

impl DesktopInputSpace {
    pub fn current() -> anyhow::Result<Self> {
        let snapshot = match ipc_layout_backend() {
            Some(Backend::Hyprland) => hyprland::desktop_snapshot()?,
            Some(Backend::Niri) => niri::desktop_snapshot()?,
            Some(Backend::Umbriel) => umbriel_ipc::desktop_snapshot()?,
            _ => {
                let Some(layout) = logical_desktop_layout()? else {
                    return Ok(Self::default());
                };
                return Ok(Self {
                    snapshot: Some(DesktopSnapshot {
                        frame: layout.frame,
                        pointer: None,
                    }),
                    kwin_distorted: layout.distorted,
                });
            }
        };
        Ok(Self {
            snapshot: Some(snapshot),
            kwin_distorted: None,
        })
    }

    /// Layout coordinates of a desktop-frame point.
    pub fn to_layout(&self, x: i32, y: i32) -> (i32, i32) {
        self.snapshot
            .as_ref()
            .map_or((x, y), |snapshot| snapshot.frame.to_layout(x, y))
    }

    /// Layout coordinates of a desktop-frame point that input may target.
    /// On a multi-monitor frame a point in a gap or on an output in standby
    /// is refused rather than left for the compositor to move to another
    /// output edge. A single output keeps the existing edge clamping.
    pub fn input_layout(&self, x: i32, y: i32) -> anyhow::Result<(i32, i32)> {
        let Some(snapshot) = self.snapshot.as_ref() else {
            return Ok((x, y));
        };
        let (layout_x, layout_y) = snapshot.frame.to_layout(x, y);
        anyhow::ensure!(
            snapshot.frame.outputs.len() <= 1
                || snapshot.frame.output_contains_layout(layout_x, layout_y),
            "desktop point ({x}, {y}) is not on a powered monitor in the current layout; call get_desktop_state again"
        );
        if let Some(distorted) = &self.kwin_distorted {
            distorted.admit(&snapshot.frame, (x, y), (layout_x, layout_y))?;
        }
        Ok((layout_x, layout_y))
    }
}

/// The three IPC compositors resolve output names and origins themselves.
/// Mutter and KWin expose logical rectangles through xdg-output.
fn ipc_layout_backend() -> Option<Backend> {
    if !is_wayland() {
        return None;
    }
    if hyprland::is_session() {
        Some(Backend::Hyprland)
    } else if niri::is_session() {
        Some(Backend::Niri)
    } else if umbriel_ipc::is_session() {
        Some(Backend::Umbriel)
    } else {
        None
    }
}

pub(crate) fn desktop_layout() -> anyhow::Result<Option<logical_layout::DesktopLayout>> {
    match ipc_layout()? {
        None if is_wayland() => logical_layout::desktop_layout(),
        layout => Ok(layout),
    }
}

pub(crate) fn ipc_layout() -> anyhow::Result<Option<logical_layout::DesktopLayout>> {
    let Some(backend) = ipc_layout_backend() else {
        return Ok(None);
    };
    let (frame, composite) = match backend {
        Backend::Hyprland => {
            let plan = hyprland::desktop_capture_plan()?;
            (plan.frame, plan.composite)
        }
        Backend::Niri => {
            let frame = niri::desktop_snapshot()?.frame;
            let composite = frame.outputs.len() > 1;
            (frame, composite)
        }
        Backend::Umbriel => (umbriel_ipc::desktop_snapshot()?.frame, true),
        _ => return Ok(None),
    };
    Ok(Some(logical_layout::DesktopLayout {
        backend,
        frame,
        composite,
        distorted: None,
    }))
}

pub(super) fn logical_desktop_layout() -> anyhow::Result<Option<logical_layout::DesktopLayout>> {
    if !is_wayland() || ipc_layout_backend().is_some() {
        return Ok(None);
    }
    logical_layout::desktop_layout()
}

pub(crate) fn screen_report() -> anyhow::Result<Option<(DesktopFrame, serde_json::Value)>> {
    let report = match ipc_layout_backend() {
        Some(Backend::Hyprland) => hyprland::screen_report()?,
        Some(Backend::Niri) => niri::screen_report()?,
        Some(Backend::Umbriel) => umbriel_ipc::screen_report()?,
        _ if is_wayland() => return logical_layout::screen_report(),
        _ => return Ok(None),
    };
    Ok(Some(report))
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
    let layout = match ipc_layout_backend() {
        Some(Backend::Hyprland) => hyprland::pointer_space()?,
        Some(Backend::Niri) => Some(niri::pointer_space()?),
        Some(Backend::Umbriel) => Some(umbriel_ipc::pointer_space()?),
        _ => None,
    };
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
            kwin_distorted: None,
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
