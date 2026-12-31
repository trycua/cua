// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The desktop's logical layout as the active compositor reports it, and the
//! space virtual-pointer coordinates are mapped into.

use super::compositor::{owner, owner_route};
use super::frame::{DesktopFrame, DesktopSnapshot};
use super::{is_wayland, logical_layout};
use cua_driver_core::os::Monitor;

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

    /// Reject gaps, sleeping outputs and distorted captures before input.
    /// A single output keeps the existing edge clamping.
    pub fn input_layout(&self, x: i32, y: i32) -> anyhow::Result<(i32, i32)> {
        if let Some(snapshot) = &self.snapshot {
            let frame = &snapshot.frame;
            anyhow::ensure!(
                frame.outputs.len() <= 1 || frame.output_contains_layout(x, y),
                "desktop point ({x}, {y}) is not on a powered monitor in the current layout; call get_desktop_state again"
            );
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

/// The active compositor's current desktop frame, if it exposes one.
fn current_desktop_frame() -> anyhow::Result<Option<DesktopFrame>> {
    if !is_wayland() {
        return Ok(None);
    }
    if let Some(owner) = owner() {
        return owner.capture_layout().map(|(frame, _)| Some(frame));
    }
    logical_layout::desktop_frame()
}

/// Convert a compositor-layout point into the desktop frame. On X11 and
/// compositors without a frame this is the identity.
pub(super) fn desktop_frame_point(x: i32, y: i32) -> anyhow::Result<(i32, i32)> {
    Ok(current_desktop_frame()?.map_or((x, y), |frame| frame.from_layout(x, y)))
}

/// Move window geometry from compositor-layout coordinates into the desktop
/// frame, matching `get_desktop_state`. On X11, compositors without a frame,
/// and lists with no sized windows this is a no-op.
pub(crate) fn rebase_windows_to_desktop_frame(
    windows: &mut [crate::x11::WindowInfo],
) -> anyhow::Result<()> {
    if !windows.iter().any(|w| w.width > 0 && w.height > 0) {
        return Ok(());
    }
    if let Some(frame) = current_desktop_frame()? {
        crate::os::screen::rebase_windows(windows, (frame.x, frame.y));
    }
    Ok(())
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
}
