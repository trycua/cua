// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Rectangles, output transforms, and the crop and resize every capture
//! adapter shares. Nothing here talks to a compositor.

use super::frame::valid_dimensions;
use super::shm;
use crate::capture::{pixels, rgba_frame};
use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};

/// A rectangle in the compositor's global logical layout, or in the pixels
/// of one captured output.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl Rect {
    pub(super) fn right(&self) -> i64 {
        i64::from(self.x) + i64::from(self.width)
    }

    pub(super) fn bottom(&self) -> i64 {
        i64::from(self.y) + i64::from(self.height)
    }

    pub fn contains(&self, x: i32, y: i32) -> bool {
        i64::from(x) >= i64::from(self.x)
            && i64::from(y) >= i64::from(self.y)
            && i64::from(x) < self.right()
            && i64::from(y) < self.bottom()
    }

    /// Whether the two rectangles share area.
    pub(super) fn intersects(&self, other: &Rect) -> bool {
        let empty = |rect: &Rect| rect.width == 0 || rect.height == 0;
        !empty(self)
            && !empty(other)
            && i64::from(self.x) < other.right()
            && i64::from(other.x) < self.right()
            && i64::from(self.y) < other.bottom()
            && i64::from(other.y) < self.bottom()
    }

    pub(super) fn inside(&self, outer: &Rect) -> bool {
        self.x >= outer.x
            && self.y >= outer.y
            && self.right() <= outer.right()
            && self.bottom() <= outer.bottom()
    }

    pub(super) fn from_f64(x: f64, y: f64, width: f64, height: f64) -> Option<Self> {
        let (x, y, width, height) = (x.round(), y.round(), width.round(), height.round());
        let in_i32 = |v: f64| (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&v);
        (in_i32(x) && in_i32(y) && width >= 1.0 && height >= 1.0 && in_i32(width) && in_i32(height))
            .then_some(Self {
                x: x as i32,
                y: y as i32,
                width: width as u32,
                height: height as u32,
            })
            .filter(|rect| valid_dimensions(rect.width, rect.height))
    }
}

/// Logical size of an output whose native mode is `mode` under wl_output
/// `transform`: quarter turns (odd transforms) swap the axes.
pub(super) fn logical_output_size(mode: (u32, u32), transform: u32) -> (u32, u32) {
    if transform % 2 == 1 {
        (mode.1, mode.0)
    } else {
        mode
    }
}

/// Rotate physical output pixels into logical layout orientation. Quarter and
/// half turns are the same everywhere; an adapter handles any flip it supports.
pub(super) fn rotate(image: image::RgbaImage, transform: u32) -> anyhow::Result<image::RgbaImage> {
    use image::imageops::*;
    Ok(match transform {
        0 => image,
        1 => rotate90(&image),
        2 => rotate180(&image),
        3 => rotate270(&image),
        other => anyhow::bail!("flipped output transform {other} is not supported"),
    })
}

/// Window-local coordinates are logical. A compositor may supply physical
/// pixels at a fractional scale. Resample once, before any image encoding.
pub(super) fn fit_window(
    frame: RgbaFrame,
    (width, height): (u32, u32),
    filter: image::imageops::FilterType,
) -> anyhow::Result<RgbaFrame> {
    if (width, height) == (frame.width, frame.height) {
        return Ok(frame);
    }
    shm::packed_len(width, height)?;
    let pixels = pixels(CapturedImage::Rgba(frame))?;
    Ok(rgba_frame(image::imageops::resize(
        &pixels, width, height, filter,
    )))
}

/// The part of `image` that `rect` covers, `rect` given in its pixels.
pub(super) fn crop_to_rect(
    image: image::RgbaImage,
    rect: Rect,
    label: &str,
) -> anyhow::Result<RgbaFrame> {
    let (image_width, image_height) = image.dimensions();
    let x = rect.x.max(0) as u32;
    let y = rect.y.max(0) as u32;
    if x >= image_width || y >= image_height {
        anyhow::bail!(
            "{label} origin ({x},{y}) is outside captured output {image_width}x{image_height}"
        );
    }
    let width = rect.width.min(image_width - x);
    let height = rect.height.min(image_height - y);
    if width == 0 || height == 0 {
        anyhow::bail!("{label} has empty capture geometry");
    }
    Ok(rgba_frame(if (width, height) == image.dimensions() {
        image
    } else {
        image::imageops::crop_imm(&image, x, y, width, height).to_image()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logical_output_size_swaps_axes_for_quarter_turns() {
        assert_eq!(logical_output_size((2560, 1080), 0), (2560, 1080));
        assert_eq!(logical_output_size((2560, 1080), 1), (1080, 2560));
        assert_eq!(logical_output_size((2560, 1080), 2), (2560, 1080));
        assert_eq!(logical_output_size((2560, 1080), 3), (1080, 2560));
        assert_eq!(logical_output_size((2560, 1080), 5), (1080, 2560));
    }

    #[test]
    fn capture_rotation_follows_the_output_transform() {
        let red = image::Rgba([255, 0, 0, 255]);
        let blue = image::Rgba([0, 0, 255, 255]);
        let img = image::RgbaImage::from_fn(2, 1, |x, _| if x == 0 { red } else { blue });
        let rotate = |transform| super::rotate(img.clone(), transform);
        assert_eq!(rotate(0).unwrap(), img);
        let quarter = rotate(1).unwrap();
        assert_eq!(quarter.dimensions(), (1, 2));
        assert_eq!(
            (*quarter.get_pixel(0, 0), *quarter.get_pixel(0, 1)),
            (red, blue)
        );
        let half = rotate(2).unwrap();
        assert_eq!((*half.get_pixel(0, 0), *half.get_pixel(1, 0)), (blue, red));
        let three = rotate(3).unwrap();
        assert_eq!(three.dimensions(), (1, 2));
        assert_eq!(
            (*three.get_pixel(0, 0), *three.get_pixel(0, 1)),
            (blue, red)
        );
        assert!(rotate(5).is_err());
    }
}
