// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Logical output geometry shared by desktop capture, window rebasing and input.

use super::geometry::Rect;
use crate::routes::Backend;
use anyhow::{bail, Result};
use cua_driver_core::os::Monitor;

const MAX_LOGICAL_PIXELS: u64 = 64 * 1024 * 1024;

pub(super) fn valid_dimensions(width: u32, height: u32) -> bool {
    width > 0 && height > 0 && u64::from(width) * u64::from(height) <= MAX_LOGICAL_PIXELS
}

/// One compositor snapshot of everything a desktop-scope action needs: the
/// desktop frame (screenshot coordinates) and the virtual-pointer layout.
/// `pointer` is `None` for compositors whose input uses layout coordinates
/// directly (such as KWin and Mutter over libei) rather than a virtual-pointer
/// extent.
#[derive(Clone, Debug)]
pub struct DesktopSnapshot {
    pub frame: DesktopFrame,
    pub pointer: Option<(i32, i32, u32, u32)>,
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

impl FrameOutput {
    pub(super) fn rect(&self) -> Rect {
        Rect {
            x: self.x,
            y: self.y,
            width: self.width,
            height: self.height,
        }
    }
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
    #[cfg(test)]
    pub fn to_layout(&self, x: i32, y: i32) -> (i32, i32) {
        (self.x.saturating_add(x), self.y.saturating_add(y))
    }

    pub fn from_layout(&self, x: i32, y: i32) -> (i32, i32) {
        (x.saturating_sub(self.x), y.saturating_sub(self.y))
    }

    /// Whether a layout point lies on one of the frame's outputs. With
    /// several outputs the frame's bounding box can include gaps and outputs
    /// in standby, where the compositor would move the pointer to some other
    /// output edge instead of the point the caller saw.
    pub fn output_contains_layout(&self, x: i32, y: i32) -> bool {
        self.outputs.iter().any(|o| o.rect().contains(x, y))
    }

    pub(crate) fn geometry(&self) -> cua_driver_core::os::DisplayFrame {
        cua_driver_core::os::DisplayFrame {
            origin: (self.x, self.y),
            screen: (self.width, self.height),
            scale: self.scale,
        }
    }
}

impl Backend {
    pub(super) fn frame_bounds(
        self,
        rects: impl IntoIterator<Item = Result<(i32, i32, u32, u32)>>,
    ) -> Result<(i32, i32, u32, u32)> {
        let (mut x, mut y, mut any) = (i32::MAX, i32::MAX, false);
        let (mut right, mut bottom) = (i64::MIN, i64::MIN);
        for rect in rects {
            let (rx, ry, rw, rh) = rect?;
            (x, y, any) = (x.min(rx), y.min(ry), true);
            right = right.max(i64::from(rx) + i64::from(rw));
            bottom = bottom.max(i64::from(ry) + i64::from(rh));
        }
        if !any && self == Self::Umbriel {
            bail!("Umbriel has no enabled powered output");
        }
        anyhow::ensure!(any, "{self:?} has no enabled output");
        let width = u32::try_from(right - i64::from(x))?;
        let height = u32::try_from(bottom - i64::from(y))?;
        let valid = match self {
            Self::Umbriel => (1..=32_768).contains(&width) && (1..=32_768).contains(&height),
            _ => valid_dimensions(width, height),
        };
        if !valid {
            bail!("{self:?} outputs span {width}x{height} logical pixels, too large for one desktop frame");
        }
        Ok((x, y, width, height))
    }

    pub(super) fn desktop_frame(self, outputs: Vec<FrameOutput>) -> Result<DesktopFrame> {
        let rects = outputs.iter().map(|o| Ok((o.x, o.y, o.width, o.height)));
        let (x, y, width, height) = self.frame_bounds(rects)?;
        let scale = outputs.iter().fold(outputs[0].scale, |s, o| s.max(o.scale));
        Ok(DesktopFrame {
            x,
            y,
            width,
            height,
            scale,
            outputs,
        })
    }
}

impl DesktopFrame {
    pub(super) fn bounds(&self) -> (i32, i32, u32, u32) {
        (self.x, self.y, self.width, self.height)
    }

    pub(super) fn screen_report(self) -> (Self, Vec<Monitor>) {
        let monitors = self
            .outputs
            .iter()
            .map(|output| Monitor {
                name: output.name.clone(),
                primary: false,
                size: Some((output.width, output.height)),
                scale: output.scale,
                powered: true,
                frame_origin: Some(self.from_layout(output.x, output.y)),
            })
            .collect();
        (self, monitors)
    }

    /// A compositor that can copy individual outputs need only copy the
    /// selected one. Keep the same composition and orientation rules.
    pub(crate) fn output(&self, name: &str) -> Result<Self, cua_driver_core::os::Refusal> {
        let output = self
            .outputs
            .iter()
            .find(|o| o.name == name)
            .ok_or_else(|| cua_driver_core::os::Refusal::display_unavailable(name))?;
        Ok(Self {
            x: output.x,
            y: output.y,
            width: output.width,
            height: output.height,
            scale: output.scale,
            outputs: vec![output.clone()],
        })
    }

    /// Place each output's capture at its logical rectangle inside the frame. A
    /// scaled output's capture is resized to its logical size, which must be a
    /// uniform scaling of the captured image.
    pub(super) fn compose(
        &self,
        mut capture: impl FnMut(&FrameOutput) -> Result<image::RgbaImage>,
    ) -> Result<image::RgbaImage> {
        let mut canvas = image::RgbaImage::new(self.width, self.height);
        for output in &self.outputs {
            let mut image = capture(output)?;
            if (image.width(), image.height()) != (output.width, output.height) {
                let scale_x = f64::from(image.width()) / f64::from(output.width);
                let scale_y = f64::from(image.height()) / f64::from(output.height);
                if (scale_x - scale_y).abs() > 0.01 {
                    bail!(
                        "output {} captured at {}x{}, which does not scale uniformly to its {}x{} \
                     logical size",
                        output.name,
                        image.width(),
                        image.height(),
                        output.width,
                        output.height
                    );
                }
                image =
                    crate::capture::pixels(crate::capture::rgba_frame(image).map_to_geometry(
                        (output.width, output.height),
                        image::imageops::FilterType::Lanczos3,
                    )?)?;
            }
            let (left, top) = self.from_layout(output.x, output.y);
            image::imageops::replace(&mut canvas, &image, i64::from(left), i64::from(top));
        }
        Ok(canvas)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_named_output_keeps_its_global_origin_and_composes_only_its_own_pixels() {
        let output = |name: &str, x, y, scale| FrameOutput {
            name: name.into(),
            scale,
            x,
            y,
            width: 4,
            height: 2,
        };
        let frame = Backend::Hyprland
            .desktop_frame(vec![
                output("DP-1", 0, 0, 2.),
                output("HDMI-A-1", -4, -2, 1.),
            ])
            .unwrap();
        assert_eq!(frame.geometry().origin, (-4, -2));
        let single = frame.output("HDMI-A-1").unwrap();
        let geometry = single.geometry();
        assert_eq!(
            (geometry.origin, geometry.screen, geometry.scale),
            ((-4, -2), (4, 2), 1.)
        );
        let pixels = single
            .compose(|selected| {
                assert_eq!(selected.name, "HDMI-A-1");
                Ok(image::RgbaImage::from_pixel(
                    4,
                    2,
                    image::Rgba([10, 20, 30, 255]),
                ))
            })
            .unwrap();
        assert_eq!(pixels.dimensions(), (4, 2));
        assert_eq!(pixels.get_pixel(3, 1).0, [10, 20, 30, 255]);
        assert!(frame.output("gone").is_err());
    }
}
