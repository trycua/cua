// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Screenshot encoding, file export and wire-format options.

use super::{
    capped_dimensions, ensure_rgba_len, needs_resize, resize_rgba8, resized_dimensions, RgbaFrame,
};
use anyhow::{anyhow, bail, Result};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ColorType, DynamicImage, ImageBuffer, ImageDecoder, ImageEncoder, ImageFormat};

// ── PNG → JPEG ────────────────────────────────────────────────────────────

/// Convert raw PNG bytes to JPEG at the given quality (1-95).
///
/// Strips alpha (RGBA → RGB) since JPEG doesn't carry alpha. Quality is
/// clamped to the encoder's accepted range by the underlying `image`
/// crate.
pub fn png_bytes_to_jpeg(png_bytes: &[u8], quality: u8) -> Result<Vec<u8>> {
    let (jpeg, ..) =
        RgbaFrame::from_png(png_bytes)?.encode(0, ScreenshotEncoding::Jpeg { quality })?;
    Ok(jpeg)
}

// ── Screenshot encoding ───────────────────────────────────────────────────

/// Default JPEG quality for a screenshot requested as `jpeg`.
pub const DEFAULT_JPEG_QUALITY: u8 = 85;

/// Highest accepted JPEG quality.
pub const MAX_JPEG_QUALITY: u8 = 95;

/// How a screenshot is encoded for the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScreenshotEncoding {
    /// Lossless PNG with alpha (the default).
    Png,
    /// Baseline JPEG at `quality` (1 to [`MAX_JPEG_QUALITY`]); alpha is dropped.
    Jpeg { quality: u8 },
}

impl ScreenshotEncoding {
    /// The image's MIME type.
    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Png => "image/png",
            Self::Jpeg { .. } => "image/jpeg",
        }
    }

    /// Resolve the encoding from a `format` (`"png"` or `"jpeg"`) and a JPEG
    /// `quality` argument. Both omitted (or `null`) is PNG; a quality without
    /// `"jpeg"` is refused rather than ignored. `Err` names the problem.
    pub fn from_args(
        format_name: &str,
        format: Option<&serde_json::Value>,
        quality_name: &str,
        quality: Option<&serde_json::Value>,
    ) -> std::result::Result<Self, String> {
        use serde_json::Value;
        let format = match format {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if s == "png" => Some(false),
            Some(Value::String(s)) if s == "jpeg" => Some(true),
            Some(other) => {
                return Err(format!(
                    "{format_name} must be \"png\" or \"jpeg\", got {other}"
                ))
            }
        };
        let quality = match quality {
            None | Some(Value::Null) => None,
            Some(value) => match value.as_u64() {
                Some(q) if (1..=u64::from(MAX_JPEG_QUALITY)).contains(&q) => Some(q as u8),
                _ => {
                    return Err(format!(
                    "{quality_name} must be an integer from 1 to {MAX_JPEG_QUALITY}, got {value}"
                ))
                }
            },
        };
        match (format, quality) {
            (Some(true), quality) => Ok(Self::Jpeg {
                quality: quality.unwrap_or(DEFAULT_JPEG_QUALITY),
            }),
            (_, Some(_)) => Err(format!(
                "{quality_name} applies only with {format_name}: \"jpeg\""
            )),
            (_, None) => Ok(Self::Png),
        }
    }
}

// The JPEG encoder reads 8x8 tiles. Expose RGB directly without staging a
// second full-frame buffer or converting alpha.
struct JpegView<'a>(&'a RgbaFrame);
impl image::GenericImageView for JpegView<'_> {
    type Pixel = image::Rgb<u8>;
    fn dimensions(&self) -> (u32, u32) {
        (self.0.width, self.0.height)
    }
    fn get_pixel(&self, x: u32, y: u32) -> Self::Pixel {
        let i = y as usize * self.0.width as usize + x as usize;
        let [r, g, b, _] = self.0.format.rgba(self.0.pixels.as_chunks::<4>().0[i]);
        image::Rgb([r, g, b])
    }
}

impl RgbaFrame {
    pub fn into_png(mut self) -> Result<Vec<u8>> {
        self.encode_png()
    }

    /// Retain normalized pixels when recording needs the same frame again.
    pub(crate) fn encode_png(&mut self) -> Result<Vec<u8>> {
        self.make_rgba();
        encode_rgba_to_png(&self.pixels, self.width, self.height)
    }

    /// Downscale so neither edge exceeds `max_dim` (`0`: no cap) and encode.
    /// Returns the bytes and their dimensions.
    ///
    /// With [`ScreenshotEncoding::Png`] the bytes are identical to
    /// `resize_png_if_needed(&self.into_png()?, max_dim)`: PNG is lossless, so
    /// resizing the raw pixels gives the same image as resizing the decoded
    /// PNG, and both encode through the same encoder.
    pub fn encode(self, max_dim: u32, encoding: ScreenshotEncoding) -> Result<(Vec<u8>, u32, u32)> {
        let (w, h) = self.dimensions()?;
        let (out_w, out_h) = capped_dimensions(w, h, max_dim);
        let frame = if (out_w, out_h) == (w, h) {
            self
        } else {
            Self {
                width: out_w,
                height: out_h,
                format: self.format,
                pixels: resize_rgba8(&self.pixels, w, h, out_w, out_h),
            }
        };
        let out = match encoding {
            ScreenshotEncoding::Png => frame.into_png()?,
            ScreenshotEncoding::Jpeg { quality } => {
                let mut bytes = Vec::new();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut bytes, quality)
                    .encode_image(&JpegView(&frame))?;
                bytes
            }
        };
        Ok((out, out_w, out_h))
    }
}

// ── Downscale ─────────────────────────────────────────────────────────────

/// Downscale `png_bytes` so neither dimension exceeds `max_dim`.
///
/// `max_dim == 0` is treated as "no cap"; the original bytes are
/// returned unchanged. Aspect ratio is preserved. The resampler is
/// Lanczos3 — same choice the platform crates made before extraction.
pub fn resize_png_if_needed(png_bytes: &[u8], max_dim: u32) -> Result<Vec<u8>> {
    if max_dim == 0 {
        return Ok(png_bytes.to_vec());
    }
    let (w, h) = png_dimensions(png_bytes)?;
    if !needs_resize(w, h, max_dim) {
        return Ok(png_bytes.to_vec());
    }
    if w == 0 || h == 0 {
        bail!("invalid image dimensions for resize: {w}x{h}");
    }
    let (new_w, new_h) = resized_dimensions(w, h, max_dim);

    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    match color {
        ColorType::Rgba8 => {
            ensure_rgba_len(buf.len(), w, h, "resize_png_if_needed")?;
            let resized = resize_rgba8(&buf, w, h, new_w, new_h);
            encode_rgba_to_png(&resized, new_w, new_h)
        }
        ColorType::Rgb8 => {
            let img = DynamicImage::ImageRgb8(
                ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGB buffer"))?,
            );
            let resized = img.resize_exact(new_w, new_h, image::imageops::FilterType::Lanczos3);
            let mut out = Vec::new();
            resized.write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
            Ok(out)
        }
        _ => bail!("unsupported color type for resize: {color:?}"),
    }
}

// ── Crosshair ─────────────────────────────────────────────────────────────

/// Draw a red crosshair at pixel (cx, cy) on the capped frame and write it to `path`.
/// Used by `click`'s `debug_image_out` param to verify coordinate spaces.
/// The crosshair uses top-left-origin coords matching the click tool's
/// convention.
///
/// Tilde-expands `~` in `path` to `$HOME` (or `%USERPROFILE%` via the same
/// env-var name on Windows).
pub fn write_crosshair_png(
    frame: RgbaFrame,
    max_dim: u32,
    cx: f64,
    cy: f64,
    path: &str,
) -> Result<()> {
    let frame = frame
        .downscaled_to(max_dim)?
        .map_or(frame, |(image, _)| image);
    let marked = crosshair_png(frame, cx, cy)?;
    let path = if let Some(rest) = path.strip_prefix('~') {
        let home = std::env::var("HOME")
            .or_else(|_| std::env::var("USERPROFILE"))
            .map_err(|_| {
                anyhow::anyhow!(
                    "Cannot expand `~` in path {path:?}: neither HOME nor USERPROFILE is set"
                )
            })?;
        if home.is_empty() {
            anyhow::bail!("Cannot expand `~` in path {path:?}: HOME/USERPROFILE is empty");
        }
        format!("{home}{rest}")
    } else {
        path.to_owned()
    };
    std::fs::write(&path, marked)?;
    Ok(())
}

/// Draw a red crosshair at pixel (cx, cy) of a PNG and return the new PNG.
pub fn crosshair_png_bytes(png_bytes: &[u8], cx: f64, cy: f64) -> Result<Vec<u8>> {
    crosshair_png(RgbaFrame::from_png(png_bytes)?, cx, cy)
}

/// [`crosshair_png_bytes`] on pixels that are still in memory: the same bytes
/// without decoding the PNG they were encoded to.
pub fn crosshair_png(frame: RgbaFrame, cx: f64, cy: f64) -> Result<Vec<u8>> {
    let mut img = ImageBuffer::from_raw(frame.width, frame.height, frame.into_rgba_bytes())
        .ok_or_else(|| anyhow!("invalid RGBA buffer"))?;
    validate_crosshair_point(&img, cx, cy)?;
    draw_crosshair(&mut img, cx, cy);
    encode_rgba_to_png(&img, img.width(), img.height())
}

fn validate_crosshair_point(
    img: &ImageBuffer<image::Rgba<u8>, Vec<u8>>,
    cx: f64,
    cy: f64,
) -> Result<()> {
    if !cx.is_finite()
        || !cy.is_finite()
        || cx < 0.0
        || cy < 0.0
        || cx >= f64::from(img.width())
        || cy >= f64::from(img.height())
    {
        bail!("click point is outside the retained image");
    }
    Ok(())
}

/// Internal: draw the red ring + horizontal + vertical arms in place.
fn draw_crosshair(img: &mut ImageBuffer<image::Rgba<u8>, Vec<u8>>, cx: f64, cy: f64) {
    let w = img.width();
    let h = img.height();

    let ring_r = (w as f64 / 80.0).max(6.0) as i32;
    let arm_len = (w as f64 / 40.0).max(12.0) as i32;
    let line_w = ((w as f64 / 400.0).max(1.5)) as i32;
    let red = image::Rgba([255u8, 26, 26, 242]);
    let cx = cx as i32;
    let cy = cy as i32;

    // Horizontal + vertical arms.
    for lw in 0..=line_w {
        let off = lw - line_w / 2;
        for dx in -arm_len..=arm_len {
            if let Some(p) = img.get_pixel_mut_checked(
                (cx + dx).clamp(0, w as i32 - 1) as u32,
                (cy + off).clamp(0, h as i32 - 1) as u32,
            ) {
                *p = red;
            }
        }
        for dy in -arm_len..=arm_len {
            if let Some(p) = img.get_pixel_mut_checked(
                (cx + off).clamp(0, w as i32 - 1) as u32,
                (cy + dy).clamp(0, h as i32 - 1) as u32,
            ) {
                *p = red;
            }
        }
    }

    // Stroked ring.
    let steps = (ring_r * 12).max(48) as usize;
    for i in 0..steps {
        let theta = 2.0 * std::f64::consts::PI * i as f64 / steps as f64;
        let rx = (cx as f64 + ring_r as f64 * theta.cos()) as i32;
        let ry = (cy as f64 + ring_r as f64 * theta.sin()) as i32;
        for lw in 0..=line_w {
            let off = lw - line_w / 2;
            for dx in 0..=1 {
                let fx = (rx + off + dx).clamp(0, w as i32 - 1) as u32;
                let fy = (ry + off).clamp(0, h as i32 - 1) as u32;
                *img.get_pixel_mut(fx, fy) = red;
            }
        }
    }
}

// ── PNG dimensions ────────────────────────────────────────────────────────

/// Parse width and height from a PNG file's IHDR chunk.
///
/// Pure byte-slice parsing — does not depend on the `image` crate's
/// decoder. Used by `resize_png_if_needed`'s fast-path size check.
pub fn png_dimensions(data: &[u8]) -> Result<(u32, u32)> {
    // PNG signature: 8 bytes.
    // Then IHDR chunk: 4-byte length, 4-byte "IHDR", 4-byte width, 4-byte height.
    if data.len() < 24 {
        bail!("PNG data too small");
    }
    const PNG_SIG: [u8; 8] = [137, 80, 78, 71, 13, 10, 26, 10];
    if data[..8] != PNG_SIG {
        bail!("not a PNG: signature mismatch");
    }
    if &data[12..16] != b"IHDR" {
        bail!("not a PNG: missing IHDR chunk");
    }
    let w = u32::from_be_bytes([data[16], data[17], data[18], data[19]]);
    let h = u32::from_be_bytes([data[20], data[21], data[22], data[23]]);
    Ok((w, h))
}

// ── Raw RGBA → PNG (used by Windows + Linux capture paths) ────────────────

/// Encode raw RGBA bytes (top-down, row-major) as a PNG.
///
/// Uses the `image` crate's encoder rather than the hand-rolled
/// uncompressed-PNG path that Windows + Linux previously carried — that
/// path was a workspace-local optimization that traded ~5x larger output
/// for less code, but the `image` crate's encoder is fast enough (it
/// already ships in every consumer of `image`, no new code paths) and
/// the smaller output saves more bytes downstream than the encode cost.
///
/// One Paeth filter for every row replaces the crate's default of trying all
/// filters on each row: 10-30% faster on screenshots, for at most 1.14x the
/// bytes. `Sub` and `Up` are faster still, but each predicts from one
/// direction only, so a plain gradient along it grows 20-30x.
///
/// Caller guarantees `rgba.len() == w * h * 4`.
pub fn encode_rgba_to_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    ensure_rgba_len(rgba.len(), w, h, "encode_rgba_to_png")?;
    // Encode the caller's slice directly instead of allocating a second
    // full-size pixel buffer for DynamicImage.
    let mut out = Vec::new();
    PngEncoder::new_with_quality(&mut out, CompressionType::Fast, FilterType::Paeth).write_image(
        rgba,
        w,
        h,
        ColorType::Rgba8.into(),
    )?;
    Ok(out)
}

/// Encode raw BGRA bytes (top-down, row-major) as a PNG.
///
/// Windows GDI gives us BGRA; we swap channels then defer to
/// [`encode_rgba_to_png`]. Caller guarantees the buffer's size invariant.
pub fn encode_bgra_to_png(bgra: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    ensure_rgba_len(bgra.len(), w, h, "encode_bgra_to_png")?;
    let frame = RgbaFrame::from_bgra(bgra.to_vec(), w, h)?;
    frame.into_png()
}
