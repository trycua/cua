// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform PNG / JPEG / crosshair / resize helpers.
//!
//! These functions are pure consumers of the [`image`] crate with no
//! platform-specific dependencies, so they were perfect candidates for
//! deduplication. Until 2026-05 they lived as near-identical copies in
//! `platform-{macos,windows,linux}/src/capture.rs` — see
//! [`CUA_DRIVER_RS_DEDUP_AUDIT.md`] for the full audit trail.
//!
//! Each platform's `capture.rs` still owns its own
//! `screenshot_window_bytes` / `screenshot_display_bytes` (CGImage on
//! macOS, BitBlt+PrintWindow on Windows, XGetImage / ImageMagick
//! `import` on Linux). Everything downstream of "I have RGBA pixels" —
//! PNG encoding, JPEG encoding, downscaling to a max long edge, drawing
//! a crosshair, reading width/height from an IHDR — is here.
//!
//! No public API removed: the platform `capture.rs` modules re-export
//! the same function names so existing callers keep compiling.

use anyhow::{anyhow, bail, Result};
use image::{ColorType, DynamicImage, ImageBuffer, ImageDecoder, ImageEncoder, ImageFormat};

// ── PNG → JPEG ────────────────────────────────────────────────────────────

/// Convert raw PNG bytes to JPEG at the given quality (1-95).
///
/// Strips alpha (RGBA → RGB) since JPEG doesn't carry alpha. Quality is
/// clamped to the encoder's accepted range by the underlying `image`
/// crate.
pub fn png_bytes_to_jpeg(png_bytes: &[u8], quality: u8) -> Result<Vec<u8>> {
    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    // RGBA → RGB if needed (drop the alpha channel — JPEG can't store it).
    let rgb_buf: Vec<u8> = if color == ColorType::Rgba8 {
        buf.chunks_exact(4)
            .flat_map(|px| [px[0], px[1], px[2]])
            .collect()
    } else {
        buf
    };

    let mut jpeg_bytes = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, quality);
    enc.encode(&rgb_buf, w, h, ColorType::Rgb8.into())?;
    Ok(jpeg_bytes)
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

/// Straight-alpha RGBA8 pixels, top-down and row-major.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// A capture as a backend produced it: raw pixels from an in-process
/// capture, or PNG bytes from one that only writes files.
///
/// Keeping the pixels lets [`CapturedImage::encode`] resize and encode once,
/// instead of encoding a PNG, decoding it again and re-encoding it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CapturedImage {
    Png(Vec<u8>),
    Rgba(RgbaFrame),
}

impl CapturedImage {
    /// True when the backend produced no image data.
    pub fn is_empty(&self) -> bool {
        match self {
            Self::Png(bytes) => bytes.is_empty(),
            Self::Rgba(frame) => frame.rgba.is_empty(),
        }
    }

    /// Pixel dimensions of the capture.
    pub fn dimensions(&self) -> Result<(u32, u32)> {
        match self {
            Self::Png(bytes) => png_dimensions(bytes),
            Self::Rgba(frame) => Ok((frame.width, frame.height)),
        }
    }

    /// The capture as PNG bytes, identical to what the backend used to return.
    pub fn into_png(self) -> Result<Vec<u8>> {
        match self {
            Self::Png(bytes) => Ok(bytes),
            Self::Rgba(frame) => encode_rgba_to_png(&frame.rgba, frame.width, frame.height),
        }
    }

    /// Downscale so neither edge exceeds `max_dim` (`0`: no cap) and encode.
    /// Returns the bytes and their dimensions.
    ///
    /// With [`ScreenshotEncoding::Png`] the bytes are identical to
    /// `resize_png_if_needed(&self.into_png()?, max_dim)`: PNG is lossless, so
    /// resizing the raw pixels gives the same image as resizing the decoded
    /// PNG, and both encode through the same encoder.
    pub fn encode(self, max_dim: u32, encoding: ScreenshotEncoding) -> Result<(Vec<u8>, u32, u32)> {
        let RgbaFrame {
            width: w,
            height: h,
            rgba,
        } = match self {
            Self::Png(bytes) => {
                let (w, h) = png_dimensions(&bytes)?;
                if encoding == ScreenshotEncoding::Png && !needs_resize(w, h, max_dim) {
                    return Ok((bytes, w, h));
                }
                let png = resize_png_if_needed(&bytes, max_dim)?;
                let (w, h) = png_dimensions(&png)?;
                let out = match encoding {
                    ScreenshotEncoding::Png => png,
                    ScreenshotEncoding::Jpeg { quality } => png_bytes_to_jpeg(&png, quality)?,
                };
                return Ok((out, w, h));
            }
            Self::Rgba(frame) => frame,
        };
        if encoding == ScreenshotEncoding::Png && !needs_resize(w, h, max_dim) {
            return Ok((encode_rgba_to_png(&rgba, w, h)?, w, h));
        }
        let buffer: ImageBuffer<image::Rgba<u8>, Vec<u8>> = ImageBuffer::from_raw(w, h, rgba)
            .ok_or_else(|| anyhow!("invalid RGBA buffer for w={w} h={h}"))?;
        let mut img = DynamicImage::ImageRgba8(buffer);
        if needs_resize(w, h, max_dim) {
            let (new_w, new_h) = resized_dimensions(w, h, max_dim);
            img = img.resize(new_w, new_h, image::imageops::FilterType::Lanczos3);
        }
        let (out_w, out_h) = (img.width(), img.height());
        let mut out = Vec::new();
        match encoding {
            ScreenshotEncoding::Png => {
                img.write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
            }
            ScreenshotEncoding::Jpeg { quality } => {
                let rgb = img.to_rgb8();
                let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
                enc.encode(rgb.as_raw(), out_w, out_h, ColorType::Rgb8.into())?;
            }
        }
        Ok((out, out_w, out_h))
    }
}

/// Whether a `w`×`h` image exceeds a `max_dim` long edge (`0`: no cap).
fn needs_resize(w: u32, h: u32, max_dim: u32) -> bool {
    max_dim != 0 && (w > max_dim || h > max_dim)
}

/// Dimensions after scaling the long edge down to `max_dim`, aspect kept.
fn resized_dimensions(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    let scale = (max_dim as f64) / (w.max(h) as f64);
    (
        (w as f64 * scale).round() as u32,
        (h as f64 * scale).round() as u32,
    )
}

// ── Downscale ─────────────────────────────────────────────────────────────

/// The screenshot long-edge limits that apply to one capture.
///
/// Fields are named because every source is a `u32` or `Option<u32>`, and
/// positional arguments invite swapping the per-call override with the legacy
/// cap.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ImageDimensionLimits {
    /// The session or global `max_image_dimension` ceiling. `0` means no limit.
    pub configured: u32,
    /// The legacy per-call `max_dimension` cap.
    pub legacy_max_dimension: Option<u32>,
    /// The canonical per-call `max_image_dimension` override.
    pub max_image_dimension: Option<u32>,
}

impl ImageDimensionLimits {
    /// Resolve the `max_dim` to pass to [`resize_png_if_needed`].
    ///
    /// The canonical per-call override wins outright, including `0` for native
    /// resolution. Without it, the legacy cap folds with the configured
    /// ceiling: an unlimited (`0`) ceiling defers to the cap, otherwise the
    /// tighter of the two wins. Returns `0` only when nothing imposes a limit.
    pub fn resolve(self) -> u32 {
        self.max_image_dimension
            .unwrap_or(match self.legacy_max_dimension {
                Some(cap) if self.configured == 0 => cap,
                Some(cap) => self.configured.min(cap),
                None => self.configured,
            })
    }
}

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
    let (new_w, new_h) = resized_dimensions(w, h, max_dim);

    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    let img = match color {
        ColorType::Rgba8 => DynamicImage::ImageRgba8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGBA buffer"))?,
        ),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGB buffer"))?,
        ),
        _ => bail!("unsupported color type for resize: {color:?}"),
    };

    let resized = img.resize(new_w, new_h, image::imageops::FilterType::Lanczos3);
    let mut out = Vec::new();
    resized.write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
}

// ── Crosshair ─────────────────────────────────────────────────────────────

/// Draw a red crosshair at pixel (cx, cy) on a PNG and write it to `path`.
/// Used by `click`'s `debug_image_out` param to verify coordinate spaces.
/// The crosshair uses top-left-origin coords matching the click tool's
/// convention.
///
/// Tilde-expands `~` in `path` to `$HOME` (or `%USERPROFILE%` via the same
/// env-var name on Windows).
pub fn write_crosshair_png(png_bytes: &[u8], cx: f64, cy: f64, path: &str) -> Result<()> {
    let mut img = decode_png_to_rgba8(png_bytes)?;
    validate_crosshair_point(&img, cx, cy)?;
    draw_crosshair(&mut img, cx, cy);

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
    img.save_with_format(&path, ImageFormat::Png)?;
    Ok(())
}

/// Draw a red crosshair at pixel (cx, cy) and return the modified PNG bytes.
/// Used by the recording subsystem's click-marker callback to produce
/// `click.png` without a temp file.
pub fn crosshair_png_bytes(png_bytes: &[u8], cx: f64, cy: f64) -> Result<Vec<u8>> {
    let mut img = decode_png_to_rgba8(png_bytes)?;
    validate_crosshair_point(&img, cx, cy)?;
    draw_crosshair(&mut img, cx, cy);

    let mut out = Vec::new();
    DynamicImage::ImageRgba8(img)
        .write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
    Ok(out)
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

/// Internal: decode PNG to a mutable RGBA8 image buffer.
fn decode_png_to_rgba8(png_bytes: &[u8]) -> Result<ImageBuffer<image::Rgba<u8>, Vec<u8>>> {
    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let (w, h) = decoder.dimensions();
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    let img: DynamicImage = match color {
        ColorType::Rgba8 => DynamicImage::ImageRgba8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGBA buffer"))?,
        ),
        ColorType::Rgb8 => DynamicImage::ImageRgb8(
            ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGB buffer"))?,
        ),
        _ => bail!("unsupported color type for crosshair: {color:?}"),
    };
    Ok(img.to_rgba8())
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
/// Caller guarantees `rgba.len() == w * h * 4`.
pub fn encode_rgba_to_png(rgba: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    if rgba.len() as u64 != (w as u64) * (h as u64) * 4 {
        bail!(
            "encode_rgba_to_png: buffer size {} != w({w}) * h({h}) * 4",
            rgba.len()
        );
    }
    // Encode the caller's slice directly instead of allocating a second
    // full-size pixel buffer for DynamicImage.
    let mut out = Vec::new();
    image::codecs::png::PngEncoder::new(&mut out).write_image(
        rgba,
        w,
        h,
        ColorType::Rgba8.into(),
    )?;
    Ok(out)
}

/// Encode raw BGRA bytes (top-down, row-major) as a PNG.
///
/// Windows GDI gives us BGRA; we swap channels in-place then defer to
/// [`encode_rgba_to_png`]. Caller guarantees the buffer's size invariant.
pub fn encode_bgra_to_png(bgra: &[u8], w: u32, h: u32) -> Result<Vec<u8>> {
    let mut rgba = bgra.to_vec();
    for px in rgba.chunks_exact_mut(4) {
        px.swap(0, 2); // B ↔ R
    }
    encode_rgba_to_png(&rgba, w, h)
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    /// A frame with varied pixels and partial alpha, so resampling and
    /// encoding differences would show.
    fn gradient_frame(width: u32, height: u32) -> RgbaFrame {
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                rgba.extend_from_slice(&[
                    (x * 7 % 256) as u8,
                    (y * 13 % 256) as u8,
                    ((x + y) * 3 % 256) as u8,
                    if (x + y) % 5 == 0 { 128 } else { 255 },
                ]);
            }
        }
        RgbaFrame {
            width,
            height,
            rgba,
        }
    }

    #[test]
    fn png_from_raw_pixels_is_byte_identical_to_the_png_round_trip() {
        let frame = CapturedImage::Rgba(gradient_frame(300, 200));
        let png = frame.clone().into_png().unwrap();
        for max_dim in [0, 300, 1366, 120, 77] {
            let (bytes, w, h) = frame
                .clone()
                .encode(max_dim, ScreenshotEncoding::Png)
                .unwrap();
            let expected = resize_png_if_needed(&png, max_dim).unwrap();
            assert_eq!(bytes, expected, "max_dim {max_dim}");
            assert_eq!((w, h), png_dimensions(&expected).unwrap());
        }
    }

    #[test]
    fn jpeg_keeps_the_resized_dimensions() {
        for image in [
            CapturedImage::Rgba(gradient_frame(300, 200)),
            CapturedImage::Png(
                CapturedImage::Rgba(gradient_frame(300, 200))
                    .into_png()
                    .unwrap(),
            ),
        ] {
            let (bytes, w, h) = image
                .encode(150, ScreenshotEncoding::Jpeg { quality: 80 })
                .unwrap();
            assert_eq!((w, h), (150, 100));
            assert_eq!(&bytes[..3], &[0xFF, 0xD8, 0xFF], "JPEG SOI marker");
            let decoded = image::load_from_memory_with_format(&bytes, ImageFormat::Jpeg).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (150, 100));
        }
    }

    #[test]
    fn screenshot_encoding_defaults_to_png_and_validates_quality() {
        use serde_json::json;
        let parse = |format: Option<serde_json::Value>, quality: Option<serde_json::Value>| {
            ScreenshotEncoding::from_args("f", format.as_ref(), "q", quality.as_ref())
        };
        assert_eq!(parse(None, None), Ok(ScreenshotEncoding::Png));
        assert_eq!(parse(Some(json!("png")), None), Ok(ScreenshotEncoding::Png));
        assert_eq!(
            parse(Some(json!("jpeg")), None),
            Ok(ScreenshotEncoding::Jpeg {
                quality: DEFAULT_JPEG_QUALITY
            })
        );
        assert_eq!(
            parse(Some(json!("jpeg")), Some(json!(60))),
            Ok(ScreenshotEncoding::Jpeg { quality: 60 })
        );
        assert_eq!(
            parse(Some(json!("webp")), None),
            Err("f must be \"png\" or \"jpeg\", got \"webp\"".to_string())
        );
        assert_eq!(
            parse(Some(json!("jpeg")), Some(json!(0))),
            Err("q must be an integer from 1 to 95, got 0".to_string())
        );
        assert_eq!(
            parse(Some(json!("jpeg")), Some(json!(96))),
            Err("q must be an integer from 1 to 95, got 96".to_string())
        );
        let only_jpeg = Err("q applies only with f: \"jpeg\"".to_string());
        assert_eq!(parse(None, Some(json!(60))), only_jpeg);
        assert_eq!(parse(Some(json!("png")), Some(json!(60))), only_jpeg);
    }

    #[test]
    fn image_dimension_override_wins_and_legacy_cap_folds_with_ceiling() {
        // (configured, legacy max_dimension, max_image_dimension) -> max_dim
        for (configured, legacy, canonical, expected) in [
            // The canonical override wins outright, including 0 = native.
            (1568, None, Some(800), 800),
            (800, None, Some(1568), 1568),
            (1568, None, Some(0), 0),
            (1568, Some(400), Some(1200), 1200),
            (1024, Some(512), Some(2048), 2048),
            (1024, Some(512), Some(0), 0),
            // Without it, the tighter non-zero cap wins.
            (1024, Some(2048), None, 1024),
            (4096, Some(512), None, 512),
            (800, Some(1568), None, 800),
            (1568, Some(800), None, 800),
            // An unlimited (0) ceiling defers to the legacy cap.
            (0, Some(768), None, 768),
            // No per-call limit passes the ceiling through.
            (1600, None, None, 1600),
            (0, None, None, 0),
        ] {
            let limits = ImageDimensionLimits {
                configured,
                legacy_max_dimension: legacy,
                max_image_dimension: canonical,
            };
            assert_eq!(limits.resolve(), expected, "{limits:?}");
        }
    }

    #[test]
    fn png_dimensions_round_trip() {
        // Build a tiny 3x2 RGBA image then read its dimensions back.
        let rgba = vec![0xFFu8; 3 * 2 * 4];
        let png = encode_rgba_to_png(&rgba, 3, 2).expect("encode");
        let (w, h) = png_dimensions(&png).expect("dimensions");
        assert_eq!((w, h), (3, 2));
    }

    #[test]
    fn png_dimensions_rejects_non_png() {
        assert!(png_dimensions(&[0; 100]).is_err());
        assert!(png_dimensions(b"not a PNG file at all").is_err());
        assert!(png_dimensions(&[]).is_err());
    }

    #[test]
    fn resize_no_op_when_within_bound() {
        let rgba = vec![0u8; 10 * 10 * 4];
        let png = encode_rgba_to_png(&rgba, 10, 10).unwrap();
        let resized = resize_png_if_needed(&png, 100).unwrap();
        // Returned bytes should match the input exactly (no re-encode).
        assert_eq!(resized, png);
    }

    #[test]
    fn resize_no_op_when_max_dim_zero() {
        let rgba = vec![0u8; 100 * 100 * 4];
        let png = encode_rgba_to_png(&rgba, 100, 100).unwrap();
        let resized = resize_png_if_needed(&png, 0).unwrap();
        assert_eq!(resized, png);
    }

    #[test]
    fn resize_downscales_to_long_edge() {
        // 200x100 → max_dim=50 → 50x25 (long edge dictates).
        let rgba = vec![0u8; 200 * 100 * 4];
        let png = encode_rgba_to_png(&rgba, 200, 100).unwrap();
        let resized = resize_png_if_needed(&png, 50).unwrap();
        let (w, h) = png_dimensions(&resized).unwrap();
        assert_eq!(w, 50);
        assert_eq!(h, 25);
    }

    #[test]
    fn png_to_jpeg_strips_alpha() {
        let rgba = vec![0x80u8; 4 * 4 * 4];
        let png = encode_rgba_to_png(&rgba, 4, 4).unwrap();
        let jpeg = png_bytes_to_jpeg(&png, 80).unwrap();
        // JPEG file signature: FF D8 FF.
        assert_eq!(&jpeg[..3], &[0xFF, 0xD8, 0xFF]);
    }

    #[test]
    fn crosshair_returns_valid_png() {
        let rgba = vec![0u8; 40 * 40 * 4];
        let png = encode_rgba_to_png(&rgba, 40, 40).unwrap();
        let marked = crosshair_png_bytes(&png, 20.0, 20.0).unwrap();
        let (w, h) = png_dimensions(&marked).unwrap();
        assert_eq!((w, h), (40, 40));
    }

    #[test]
    fn crosshair_rejects_invalid_centers_instead_of_clamping_to_an_edge() {
        let png = encode_rgba_to_png(&vec![0u8; 40 * 40 * 4], 40, 40).unwrap();
        for point in [
            (-1.0, 20.0),
            (20.0, -1.0),
            (40.0, 20.0),
            (20.0, 40.0),
            (f64::NAN, 20.0),
            (20.0, f64::INFINITY),
        ] {
            assert!(crosshair_png_bytes(&png, point.0, point.1).is_err());
        }
        assert!(crosshair_png_bytes(&png, 0.0, 0.0).is_ok());
        assert!(crosshair_png_bytes(&png, 39.0, 39.0).is_ok());
    }

    #[test]
    fn bgra_to_png_swaps_channels() {
        // 1x1 BGRA pixel: B=10, G=20, R=30, A=40.
        let bgra = vec![10u8, 20, 30, 40];
        let png = encode_bgra_to_png(&bgra, 1, 1).unwrap();
        // Decode and check the RGBA bytes have R↔B swapped.
        let decoder = image::codecs::png::PngDecoder::new(std::io::Cursor::new(&png)).unwrap();
        let mut decoded = vec![0u8; decoder.total_bytes() as usize];
        decoder.read_image(&mut decoded).unwrap();
        assert_eq!(decoded, vec![30u8, 20, 10, 40]); // RGBA: R=30, G=20, B=10, A=40
    }
}
