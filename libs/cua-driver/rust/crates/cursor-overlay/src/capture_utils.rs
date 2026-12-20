// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared image-manipulation utilities for the `zoom` tool.
//!
//! All three platform crates depend on cursor-overlay, so this is the natural
//! home for a pure-Rust crop + JPEG-encode helper.

use image::{imageops::FilterType, DynamicImage, GenericImageView};

/// Result of a crop-and-encode operation; carries coordinate metadata so callers
/// can translate zoom-image pixel coordinates back to full-window pixel coordinates.
pub struct CropResult {
    pub jpeg_bytes: Vec<u8>,
    /// Output image width in pixels.
    pub out_w: u32,
    /// Output image height in pixels.
    pub out_h: u32,
    /// X of the padded crop origin in full-window pixel space.
    pub origin_x: f64,
    /// Y of the padded crop origin in full-window pixel space.
    pub origin_y: f64,
    /// Inverse of the horizontal resize scale: `cw / out_w`.
    /// Equal to 1.0 when no downscale was applied.
    pub scale_inv_x: f64,
    /// Inverse of the vertical resize scale: `ch / out_h`.
    /// Equal to 1.0 when no downscale was applied.
    pub scale_inv_y: f64,
}

impl CropResult {
    /// Convert a zoom-image coordinate `(px, py)` back to full-window pixel coordinates.
    pub fn zoom_to_window(&self, px: f64, py: f64) -> (f64, f64) {
        (
            self.origin_x + px * self.scale_inv_x,
            self.origin_y + py * self.scale_inv_y,
        )
    }
}

/// Decode a PNG, crop to the given region with 20% padding on all sides,
/// optionally scale down to `max_width`, and re-encode as JPEG.
pub fn crop_png_to_jpeg(
    png_bytes: &[u8],
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    max_width: u32,
) -> anyhow::Result<CropResult> {
    crop_png_to_jpeg_with_max_dim(png_bytes, x1, y1, x2, y2, max_width, None)
}

/// Decode a PNG, crop to the given region with 20% padding on all sides,
/// optionally scale down so width fits `max_width` and the long edge fits
/// `max_image_dimension` (when `Some(cap)` with `cap > 0`), and re-encode as JPEG.
pub fn crop_png_to_jpeg_with_max_dim(
    png_bytes: &[u8],
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
    max_width: u32,
    max_image_dimension: Option<u32>,
) -> anyhow::Result<CropResult> {
    let img = image::load_from_memory_with_format(png_bytes, image::ImageFormat::Png)?;
    let (img_w, img_h) = img.dimensions();

    // Region dimensions (at least 1px to avoid divide-by-zero).
    let rw = (x2 - x1).max(1.0);
    let rh = (y2 - y1).max(1.0);

    // 20% outward padding on each side.
    let pad_x = rw * 0.20;
    let pad_y = rh * 0.20;

    let cx1 = ((x1 - pad_x).max(0.0) as u32).min(img_w);
    let cy1 = ((y1 - pad_y).max(0.0) as u32).min(img_h);
    let cx2 = ((x2 + pad_x).min(img_w as f64) as u32).min(img_w);
    let cy2 = ((y2 + pad_y).min(img_h as f64) as u32).min(img_h);

    let cw = cx2.saturating_sub(cx1).max(1);
    let ch = cy2.saturating_sub(cy1).max(1);

    let cropped = img.crop_imm(cx1, cy1, cw, ch);

    let long_edge_cap = max_image_dimension.filter(|&cap| cap > 0);
    let width_cap = match (max_width, long_edge_cap) {
        (0, Some(cap)) => cap,
        (0, None) => u32::MAX,
        (w, Some(cap)) => w.min(cap),
        (w, None) => w,
    };

    // Scale down when the crop exceeds the width cap or the optional long-edge cap.
    let needs_resize = cw > width_cap || long_edge_cap.is_some_and(|cap| ch > cap);
    let out: DynamicImage = if needs_resize {
        let mut scale = (width_cap as f64 / cw as f64).min(1.0);
        if let Some(cap) = long_edge_cap {
            scale = scale.min(cap as f64 / ch as f64);
        }
        let new_w = ((cw as f64) * scale).round().max(1.0).min(width_cap as f64) as u32;
        let max_h = long_edge_cap.map_or(u32::MAX as f64, f64::from);
        let new_h = ((ch as f64) * scale).round().max(1.0).min(max_h) as u32;
        cropped.resize_exact(new_w, new_h, FilterType::Lanczos3)
    } else {
        cropped
    };

    let (out_w, out_h) = out.dimensions();
    let scale_inv_x = cw as f64 / out_w as f64;
    let scale_inv_y = ch as f64 / out_h as f64;

    // Encode as JPEG.
    let mut buf = Vec::new();
    out.write_to(
        &mut std::io::Cursor::new(&mut buf),
        image::ImageFormat::Jpeg,
    )?;

    Ok(CropResult {
        jpeg_bytes: buf,
        out_w,
        out_h,
        origin_x: cx1 as f64,
        origin_y: cy1 as f64,
        scale_inv_x,
        scale_inv_y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{ImageBuffer, ImageFormat, Rgba};

    fn make_png(w: u32, h: u32) -> Vec<u8> {
        let img: ImageBuffer<Rgba<u8>, Vec<u8>> =
            ImageBuffer::from_pixel(w, h, Rgba([120, 180, 220, 255]));
        let mut buf = Vec::new();
        DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut buf), ImageFormat::Png)
            .unwrap();
        buf
    }

    #[test]
    fn tall_crop_honors_max_image_dimension_and_maps_from_final_jpeg_dimensions() {
        // Mirrors issue #8401: 800x2050 Retina native frame; region x1=130..392, y1=0..2050
        // (with 20% horizontal padding -> ~366x2050 crop).
        let png = make_png(800, 2050);

        let uncapped =
            crop_png_to_jpeg_with_max_dim(&png, 130.0, 0.0, 392.0, 2050.0, 500, None).unwrap();
        assert_eq!(uncapped.out_h, 2050);
        assert!(uncapped.out_w <= 500);
        assert_eq!(uncapped.scale_inv_x, 1.0);
        assert_eq!(uncapped.scale_inv_y, 1.0);

        let zero_cap =
            crop_png_to_jpeg_with_max_dim(&png, 130.0, 0.0, 392.0, 2050.0, 500, Some(0)).unwrap();
        assert_eq!(
            (zero_cap.out_w, zero_cap.out_h),
            (uncapped.out_w, uncapped.out_h)
        );

        let capped =
            crop_png_to_jpeg_with_max_dim(&png, 130.0, 0.0, 392.0, 2050.0, 500, Some(1568))
                .unwrap();
        assert_eq!(capped.out_h, 1568);
        assert!(capped.out_w <= 500);
        assert_eq!(
            capped.out_w,
            ((uncapped.out_w as f64) * (1568.0 / 2050.0)).round() as u32
        );

        // Decoded JPEG matches reported dimensions.
        let decoded =
            image::load_from_memory_with_format(&capped.jpeg_bytes, ImageFormat::Jpeg).unwrap();
        assert_eq!(decoded.dimensions(), (capped.out_w, capped.out_h));

        // from_zoom mapping spans the exact native crop extent.
        let (x0, y0) = capped.zoom_to_window(0.0, 0.0);
        let (x1, y1) = capped.zoom_to_window(capped.out_w as f64, capped.out_h as f64);
        assert!((x0 - capped.origin_x).abs() < 1e-6);
        assert!((y0 - capped.origin_y).abs() < 1e-6);
        assert!((x1 - (capped.origin_x + uncapped.out_w as f64)).abs() < 1e-6);
        assert!((y1 - (capped.origin_y + 2050.0)).abs() < 1e-6);
    }

    #[test]
    fn tighter_of_width_cap_and_max_image_dimension_wins() {
        let png = make_png(1000, 1000);

        // max_image_dimension > max_width: existing 500 px width cap still applies.
        let wide_keep_500 =
            crop_png_to_jpeg_with_max_dim(&png, 100.0, 100.0, 900.0, 500.0, 500, Some(1568))
                .unwrap();
        assert_eq!(wide_keep_500.out_w, 500);
        assert!(wide_keep_500.out_h <= 1568);

        // max_image_dimension < max_width: long-edge cap tightens both dimensions.
        let tighter =
            crop_png_to_jpeg_with_max_dim(&png, 100.0, 100.0, 900.0, 500.0, 500, Some(300))
                .unwrap();
        assert_eq!(tighter.out_w, 300);
        assert!(tighter.out_h <= 300);
    }

    #[test]
    fn thin_tall_crop_maps_both_axes_without_rounding_drift() {
        // 20x2000 native crop capped to 40 px tall -> 1x40 JPEG.
        // Separate per-axis inverse scales prevent the width rounding (20->1)
        // from skewing Y coordinates (which must scale by 2000/40 = 50, not 20).
        let png = make_png(20, 2000);
        let crop =
            crop_png_to_jpeg_with_max_dim(&png, 0.0, 0.0, 20.0, 2000.0, 500, Some(40)).unwrap();
        assert_eq!((crop.out_w, crop.out_h), (1, 40));
        let (wx, wy) = crop.zoom_to_window(1.0, 40.0);
        assert!((wx - 20.0).abs() < 1e-6);
        assert!((wy - 2000.0).abs() < 1e-6);
    }
}
