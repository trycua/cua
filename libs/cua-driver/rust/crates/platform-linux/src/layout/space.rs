// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Typed conversions. Preserve the literal origin and reject out-of-range
//! coordinates before an input protocol can clamp them to a different point.

use std::marker::PhantomData;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopFramePx;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DesktopLogical;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowLocal;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CapturePx;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Point<S, N = i32> {
    x: N,
    y: N,
    space: PhantomData<S>,
}

impl<S, N> Point<S, N> {
    pub(crate) fn new(x: N, y: N) -> Self {
        Self {
            x,
            y,
            space: PhantomData,
        }
    }
    pub(crate) fn xy(self) -> (N, N) {
        (self.x, self.y)
    }
}
#[cfg(target_os = "linux")]
pub(crate) use native::*;

#[cfg(target_os = "linux")]
mod native {
    use crate::layout::LayoutSnapshot;

    use super::{DesktopFramePx, DesktopLogical, Point, WindowLocal};
    impl<S> Point<S> {
        fn offset<T>(self, origin: (i32, i32)) -> Result<Point<T>, GeometryRefusal> {
            Ok(Point::new(
                self.x
                    .checked_add(origin.0)
                    .ok_or(GeometryRefusal::Overflow)?,
                self.y
                    .checked_add(origin.1)
                    .ok_or(GeometryRefusal::Overflow)?,
            ))
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum GeometryRefusal {
        Overflow,
        OutsideLayout,
        OutsideWindow,
        Unplaced,
    }

    impl std::fmt::Display for GeometryRefusal {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(match self {
            Self::Overflow=>"geometry_unavailable: coordinate overflow",
            Self::OutsideLayout=>"desktop point is not on a powered monitor in the current layout, call get_desktop_state again",
            Self::OutsideWindow=>"point is outside the target window",
            Self::Unplaced=>"geometry_unavailable: no exact placement for the target window",
        })
        }
    }
    impl std::error::Error for GeometryRefusal {}

    impl Point<DesktopFramePx> {
        pub(crate) fn logical(
            self,
            layout: &LayoutSnapshot,
        ) -> Result<Point<DesktopLogical>, GeometryRefusal> {
            self.offset::<DesktopLogical>((layout.frame.x, layout.frame.y))?
                .on_output(layout)
        }
    }

    impl Point<DesktopLogical> {
        pub(crate) fn on_output(self, layout: &LayoutSnapshot) -> Result<Self, GeometryRefusal> {
            if layout
                .outputs
                .iter()
                .any(|o| o.powered && o.rect.contains(self.x, self.y))
            {
                Ok(self)
            } else {
                Err(GeometryRefusal::OutsideLayout)
            }
        }
    }

    impl Point<WindowLocal> {
        pub(crate) fn logical(
            self,
            rect: (i32, i32, u32, u32),
        ) -> Result<Point<DesktopLogical>, GeometryRefusal> {
            if self.x < 0 || self.y < 0 || self.x as u32 >= rect.2 || self.y as u32 >= rect.3 {
                return Err(GeometryRefusal::OutsideWindow);
            }
            self.offset((rect.0, rect.1))
        }
    }

    pub(crate) fn placement(window_id: u64) -> anyhow::Result<(i32, i32, u32, u32)> {
        if crate::session::is_wayland() {
            return crate::wayland::window_geometry(window_id)
                .filter(|&(_, _, w, h)| w > 0 && h > 0)
                .ok_or_else(|| GeometryRefusal::Unplaced.into());
        }
        crate::x11::XWindow::target(window_id)?.geometry()
    }

    pub(crate) fn local_to_screen(window_id: u64, x: f64, y: f64) -> anyhow::Result<(f64, f64)> {
        let (ox, oy, _, _) = placement(window_id)?;
        Ok((f64::from(ox) + x, f64::from(oy) + y))
    }

    pub(crate) fn desktop_to_local(window_id: u64, x: f64, y: f64) -> anyhow::Result<(f64, f64)> {
        if crate::session::native_is(crate::session::Compositor::Niri) {
            return Err(crate::wayland::niri::desktop_frame_window_refusal(
                window_id,
            ));
        }
        let layout = LayoutSnapshot::current()?;
        layout.input_layout(x.round() as i32, y.round() as i32)?;
        let (ox, oy, _, _) = placement(window_id)?;
        Ok((
            x + f64::from(layout.frame.x) - f64::from(ox),
            y + f64::from(layout.frame.y) - f64::from(oy),
        ))
    }

    pub(crate) fn window_center(window_id: u64) -> anyhow::Result<(i32, i32)> {
        let rect = placement(window_id)?;
        let center =
            Point::<WindowLocal>::new(i32::try_from(rect.2 / 2)?, i32::try_from(rect.3 / 2)?);
        Ok(center.logical(rect)?.xy())
    }
}
use cua_driver_core::capture_runtime::ScreenshotToActionTransform;
/// Screenshot-to-action scaling for a capture encoded at `encoded` pixels of
/// a `native` action frame. The resizer preserves aspect ratio before rounding
/// each encoded axis, so both ratios are derived independently: a one-pixel
/// rounded height must not skew Y coordinates.
pub(crate) fn scaled_transform(
    encoded: (u32, u32),
    native: (u32, u32),
) -> anyhow::Result<ScreenshotToActionTransform> {
    anyhow::ensure!(
        encoded.0 > 0 && encoded.1 > 0,
        "capture has an empty encoded frame: {}x{}",
        encoded.0,
        encoded.1
    );
    let scale_x = f64::from(native.0) / f64::from(encoded.0);
    let scale_y = f64::from(native.1) / f64::from(encoded.1);
    Ok(ScreenshotToActionTransform::new(
        scale_x, 0.0, 0.0, scale_y, 0.0, 0.0,
    )?)
}
