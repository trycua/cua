// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Screenshot encoding, file export and wire-format options.

use super::{ensure_rgba_len, png_bands, PixelFormat, RgbaFrame};
use anyhow::{anyhow, bail, Result};
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
use image::{ColorType, ImageBuffer, ImageEncoder};
mod jpeg_bands;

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

/// A binary attachment at a transport boundary. The dimensions are those
/// of the encoded frame, before any further mapping into input coordinates.
#[derive(Debug, PartialEq, Eq)]
pub struct EncodedScreenshot {
    pub encoding: ScreenshotEncoding,
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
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
struct JpegView<'a> {
    frame: &'a RgbaFrame,
    origin: (u32, u32),
    size: (u32, u32),
}

impl<'a> JpegView<'a> {
    /// At most `count` rows of a validated frame, starting at row `y`.
    fn rows(frame: &'a RgbaFrame, y: u32, count: u32) -> Self {
        Self {
            frame,
            origin: (0, y),
            size: (frame.width, count.min(frame.height - y)),
        }
    }

    /// The 8x8 tile the encoder reads last, or what the frame has of it.
    fn last_tile(&self) -> Self {
        let (x, y) = ((self.size.0 - 1) / 8 * 8, (self.size.1 - 1) / 8 * 8);
        Self {
            frame: self.frame,
            origin: (self.origin.0 + x, self.origin.1 + y),
            size: (self.size.0 - x, self.size.1 - y),
        }
    }
}

impl image::GenericImageView for JpegView<'_> {
    type Pixel = image::Rgb<u8>;
    fn dimensions(&self) -> (u32, u32) {
        self.size
    }
    fn get_pixel(&self, x: u32, y: u32) -> Self::Pixel {
        let [r, g, b, _] = self.frame.rgba_at(self.origin.0 + x, self.origin.1 + y);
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

    /// Encode a shared frame at its delivered size. The JPEG encoder reads
    /// native tiles and PNG accepts a stream of normalized scanlines.
    pub fn encode_pixels(&self, encoding: ScreenshotEncoding) -> Result<EncodedScreenshot> {
        let (width, height) = self.dimensions()?;
        let mut bytes = Vec::new();
        match encoding {
            ScreenshotEncoding::Png if self.format == PixelFormat::Rgba8 => {
                bytes = encode_rgba_to_png(&self.pixels, width, height)?;
            }
            ScreenshotEncoding::Png => {
                if let Some(bytes) =
                    png_bands::encode_large(&self.pixels, self.format, (width, height))?
                {
                    return Ok(EncodedScreenshot {
                        width,
                        height,
                        bytes,
                        encoding,
                    });
                }
                let mut encoder = png::Encoder::new(&mut bytes, self.width, self.height);
                encoder.set_color(png::ColorType::Rgba);
                encoder.set_depth(png::BitDepth::Eight);
                encoder.set_compression(png::Compression::Fast);
                encoder.set_filter(png::Filter::Paeth);
                let mut writer = encoder.write_header()?;
                let mut stream = writer.stream_writer()?;
                self.write_rgba(&mut stream)?;
                stream.finish()?;
                writer.finish()?;
            }
            ScreenshotEncoding::Jpeg { quality } => {
                bytes = match jpeg_bands::encode_large(self, quality)? {
                    Some(jpeg) => jpeg,
                    None => jpeg_bands::plain_codec(&JpegView::rows(self, 0, height), quality)?,
                };
            }
        }
        Ok(EncodedScreenshot {
            width,
            height,
            bytes,
            encoding,
        })
    }

    /// Resize before export. Owned PNGs can normalize the buffer in place.
    pub fn encode(self, max_dim: u32, encoding: ScreenshotEncoding) -> Result<(Vec<u8>, u32, u32)> {
        let frame = self.into_capped(max_dim)?;
        let (w, h) = (frame.width, frame.height);
        let bytes = match encoding {
            ScreenshotEncoding::Png => frame.into_png()?,
            ScreenshotEncoding::Jpeg { .. } => frame.encode_pixels(encoding)?.bytes,
        };
        Ok((bytes, w, h))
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
    let frame = frame.into_capped(max_dim)?;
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

/// Mark the click on the delivered pixels and export a PNG.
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
/// Use only at an encoded ingress where the producer did not supply dimensions.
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
/// A large frame is compressed on a few threads, into the same bytes.
///
/// Caller guarantees `rgba.len() == w * h * 4`.
pub fn encode_rgba_to_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    ensure_rgba_len(rgba.len(), w, h, "encode_rgba_to_png")?;
    if let Some(png) = png_bands::encode_large(rgba, PixelFormat::Rgba8, (w, h))? {
        return Ok(png);
    }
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
