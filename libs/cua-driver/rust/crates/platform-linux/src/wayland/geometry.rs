// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Rectangles, output transforms, and the crop and resize every capture
//! adapter shares. Nothing here talks to a compositor.

use super::frame::valid_dimensions;
use super::shm;
use crate::capture::rgba_frame;
use cua_driver_core::image_utils::RgbaFrame;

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

/// Map a copied buffer back to logical output orientation. A Wayland output
/// transform flips around the vertical axis before turning counterclockwise.
/// Undo it in reverse order, turning clockwise before any horizontal flip.
pub(super) fn orient(image: image::RgbaImage, transform: u32) -> anyhow::Result<image::RgbaImage> {
    use image::imageops::*;
    let mut upright = match transform {
        0 | 4 => image,
        1 | 5 => rotate90(&image),
        2 => rotate180(&image),
        3 | 7 => rotate270(&image),
        6 => return Ok(flip_vertical(&image)),
        other => anyhow::bail!("invalid Wayland output transform {other}"),
    };
    if transform >= 4 {
        flip_horizontal_in_place(&mut upright);
    }
    Ok(upright)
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
    frame.map_to_geometry((width, height), filter)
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
    fn capture_pixels_follow_all_eight_output_transforms() {
        let image =
            image::RgbaImage::from_fn(3, 2, |x, y| image::Rgba([(y * 3 + x + 1) as u8, 0, 0, 255]));
        for (transform, expected) in [
            (0, [1, 2, 3, 4, 5, 6]),
            (1, [4, 1, 5, 2, 6, 3]),
            (2, [6, 5, 4, 3, 2, 1]),
            (3, [3, 6, 2, 5, 1, 4]),
            (4, [3, 2, 1, 6, 5, 4]),
            (5, [1, 4, 2, 5, 3, 6]),
            (6, [4, 5, 6, 1, 2, 3]),
            (7, [6, 3, 5, 2, 4, 1]),
        ] {
            let upright = orient(image.clone(), transform).unwrap();
            assert_eq!(upright.dimensions(), logical_output_size((3, 2), transform));
            let pixels: Vec<_> = upright.pixels().map(|pixel| pixel[0]).collect();
            assert_eq!(pixels, expected, "transform {transform}");
        }
        assert!(orient(image, 8).is_err());
    }
}
