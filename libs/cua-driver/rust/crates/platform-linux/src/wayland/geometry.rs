// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Output transforms every capture route shares. Nothing here talks to a
//! compositor.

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
