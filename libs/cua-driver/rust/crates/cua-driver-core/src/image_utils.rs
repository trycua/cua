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
use image::codecs::png::{CompressionType, FilterType, PngEncoder};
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

    if color == ColorType::Rgba8 {
        encode_rgba(&buf, w, h, ScreenshotEncoding::Jpeg { quality })
    } else {
        encode_rgb_to_jpeg(&buf, w, h, quality)
    }
}

fn encode_rgb_to_jpeg(rgb: &[u8], w: u32, h: u32, quality: u8) -> Result<Vec<u8>> {
    let mut jpeg_bytes = Vec::new();
    let mut enc = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg_bytes, quality);
    enc.encode(rgb, w, h, ColorType::Rgb8.into())?;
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

impl RgbaFrame {
    /// Build an [`RgbaFrame`] from an owned top-down, row-major BGRA8 buffer
    /// (such as Windows GDI, WGC, or DXGI captures), swapping `B ↔ R` in place
    /// without allocating a second full-size frame.
    pub fn from_bgra(mut bgra: Vec<u8>, width: u32, height: u32) -> Result<Self> {
        ensure_rgba_len(bgra.len(), width, height, "RgbaFrame::from_bgra")?;
        for px in bgra.chunks_exact_mut(4) {
            px.swap(0, 2); // B ↔ R
        }
        Ok(Self {
            width,
            height,
            rgba: bgra,
        })
    }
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

    /// The capture as pixels, decoding a PNG.
    pub fn into_rgba(self) -> Result<RgbaFrame> {
        let frame = match self {
            Self::Rgba(frame) => frame,
            Self::Png(bytes) => {
                let image = image::load_from_memory_with_format(&bytes, ImageFormat::Png)?;
                let image = image.into_rgba8();
                RgbaFrame {
                    width: image.width(),
                    height: image.height(),
                    rgba: image.into_raw(),
                }
            }
        };
        let (w, h) = (frame.width, frame.height);
        ensure_rgba_len(frame.rgba.len(), w, h, "CapturedImage::into_rgba")?;
        if w == 0 || h == 0 {
            bail!("CapturedImage::into_rgba: invalid dimensions w={w} h={h}");
        }
        Ok(frame)
    }

    /// Downscale so neither edge exceeds `max_dim` (`0`: no cap), returning
    /// `Ok(None)` when the image already fits. When resized, returns the
    /// downscaled image alongside its prior `(width, height)`.
    pub fn downscaled_to(&self, max_dim: u32) -> Result<Option<(Self, (u32, u32))>> {
        if max_dim == 0 {
            return Ok(None);
        }
        match self {
            Self::Png(bytes) => {
                let (w, h) = png_dimensions(bytes)?;
                if !needs_resize(w, h, max_dim) {
                    return Ok(None);
                }
                let png = resize_png_if_needed(bytes, max_dim)?;
                Ok(Some((Self::Png(png), (w, h))))
            }
            Self::Rgba(frame) => {
                let (w, h) = (frame.width, frame.height);
                if !needs_resize(w, h, max_dim) {
                    return Ok(None);
                }
                ensure_rgba_len(frame.rgba.len(), w, h, "CapturedImage::downscaled_to")?;
                if w == 0 || h == 0 {
                    bail!("CapturedImage::downscaled_to: invalid dimensions w={w} h={h}");
                }
                let (out_w, out_h) = resized_dimensions(w, h, max_dim);
                let rgba = resize_rgba8(&frame.rgba, w, h, out_w, out_h);
                Ok(Some((
                    Self::Rgba(RgbaFrame {
                        width: out_w,
                        height: out_h,
                        rgba,
                    }),
                    (w, h),
                )))
            }
        }
    }

    /// Refuse a capture that the desktop action frame would distort, even
    /// when retaining its full resolution for a crop.
    pub(crate) fn density(&self, frame: (u32, u32)) -> Result<f64> {
        let (to_w, to_h) = frame;
        if to_w == 0 || to_h == 0 {
            bail!("desktop action frame is empty: {to_w}x{to_h}");
        }
        let (w, h) = self.dimensions()?;
        let (scale, scale_y) = (
            f64::from(w) / f64::from(to_w),
            f64::from(h) / f64::from(to_h),
        );
        if (scale - scale_y).abs() > 0.01 {
            bail!(
                "desktop capture {w}x{h} cannot be mapped uniformly to action frame {to_w}x{to_h} \
                 (scale {scale:.4}x{scale_y:.4})"
            );
        }
        Ok(scale)
    }

    /// Resize to the desktop action frame and report the original density.
    pub fn fit(self, frame: (u32, u32)) -> Result<(Self, f64)> {
        let scale = self.density(frame)?;
        let (w, h) = self.dimensions()?;
        let (to_w, to_h) = frame;
        if (w, h) == frame {
            return Ok((self, scale));
        }
        let rgba = resize_rgba8(&self.into_rgba()?.rgba, w, h, to_w, to_h);
        let resized = RgbaFrame {
            width: to_w,
            height: to_h,
            rgba,
        };
        Ok((Self::Rgba(resized), scale))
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
                if needs_resize(w, h, max_dim) {
                    let (out_w, out_h) = resized_dimensions(w, h, max_dim);
                    let out = encode_resized_png(&bytes, (w, h), (out_w, out_h), encoding)?;
                    return Ok((out, out_w, out_h));
                }
                let out = match encoding {
                    ScreenshotEncoding::Png => bytes,
                    ScreenshotEncoding::Jpeg { quality } => png_bytes_to_jpeg(&bytes, quality)?,
                };
                return Ok((out, w, h));
            }
            Self::Rgba(frame) => frame,
        };
        ensure_rgba_len(rgba.len(), w, h, "CapturedImage::encode")?;
        if w == 0 || h == 0 {
            bail!("CapturedImage::encode: invalid dimensions w={w} h={h}");
        }
        let (out_w, out_h) = capped_dimensions(w, h, max_dim);
        let pixels = if (out_w, out_h) == (w, h) {
            rgba
        } else {
            resize_rgba8(&rgba, w, h, out_w, out_h)
        };
        let out = encode_rgba(&pixels, out_w, out_h, encoding)?;
        Ok((out, out_w, out_h))
    }
}

fn encode_rgba(pixels: &[u8], w: u32, h: u32, encoding: ScreenshotEncoding) -> Result<Vec<u8>> {
    match encoding {
        ScreenshotEncoding::Png => encode_rgba_to_png(pixels, w, h),
        ScreenshotEncoding::Jpeg { quality } => {
            let rgb: Vec<u8> = pixels
                .chunks_exact(4)
                .flat_map(|px| [px[0], px[1], px[2]])
                .collect();
            encode_rgb_to_jpeg(&rgb, w, h, quality)
        }
    }
}

/// Validate that a tightly packed 4-channel (RGBA8/BGRA8) buffer matches `w * h * 4`.
fn ensure_rgba_len(len: usize, w: u32, h: u32, caller: &str) -> Result<()> {
    let expected = u64::from(w)
        .checked_mul(u64::from(h))
        .and_then(|px| px.checked_mul(4));
    if expected != Some(len as u64) {
        bail!("{caller}: buffer size {len} != w({w}) * h({h}) * 4");
    }
    Ok(())
}

/// Whether a `w`×`h` image exceeds a `max_dim` long edge (`0`: no cap).
fn needs_resize(w: u32, h: u32, max_dim: u32) -> bool {
    max_dim != 0 && (w > max_dim || h > max_dim)
}

/// The size [`CapturedImage::encode`] gives a `w`×`h` image capped at `max_dim`
/// (`0`: no cap).
pub fn capped_dimensions(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    if needs_resize(w, h, max_dim) {
        resized_dimensions(w, h, max_dim)
    } else {
        (w, h)
    }
}

/// Dimensions after scaling the long edge down to `max_dim`, aspect kept.
///
/// Matches the aspect-preserving rounding of `image::DynamicImage::resize` on
/// the scaled bounding box while clamping both edges to at least 1 pixel so
/// extreme aspect ratios (such as `1920x1`) do not collapse to `1x1` or `0`.
fn resized_dimensions(w: u32, h: u32, max_dim: u32) -> (u32, u32) {
    let scale = f64::from(max_dim) / f64::from(w.max(h));
    let bound_w = ((f64::from(w) * scale).round() as u32).max(1);
    let bound_h = ((f64::from(h) * scale).round() as u32).max(1);
    let ratio = (f64::from(bound_w) / f64::from(w)).min(f64::from(bound_h) / f64::from(h));
    (
        ((f64::from(w) * ratio).round() as u32).max(1),
        ((f64::from(h) * ratio).round() as u32).max(1),
    )
}

/// Resize a validated RGBA8 buffer with Lanczos3.
///
/// Caller guarantees `src_w > 0`, `src_h > 0`, `dst_w > 0`, `dst_h > 0`, and
/// `rgba.len() == src_w * src_h * 4`.
fn resize_rgba8(rgba: &[u8], src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> Vec<u8> {
    if src_w == dst_w && src_h == dst_h {
        return rgba.to_vec();
    }
    // In debug builds, `cua-driver-core` is compiled unoptimized while `image`
    // stays at `opt-level = 2` (see workspace `Cargo.toml`) so the live
    // coordinate guard's 1.5 s budget is preserved on large windows. In release
    // builds, the fused row-major fixed-point Lanczos3 pass below avoids
    // `image`'s 16 B/px `Rgba32FImage` allocation and column-striding vertical
    // loop, matching `image`'s Lanczos3 output within 1 LSB per channel. Unit
    // tests exercise the fixed-point kernel directly in every profile.
    #[cfg(not(debug_assertions))]
    {
        resize_rgba8_lanczos3_fixed(rgba, src_w, src_h, dst_w, dst_h)
    }
    #[cfg(debug_assertions)]
    {
        let img = ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(src_w, src_h, rgba)
            .expect("caller validated RGBA buffer length");
        image::imageops::resize(&img, dst_w, dst_h, image::imageops::FilterType::Lanczos3)
            .into_raw()
    }
}

#[cfg(any(not(debug_assertions), test))]
const LANCZOS_WEIGHT_BITS: u32 = 14;
#[cfg(any(not(debug_assertions), test))]
const LANCZOS_WEIGHT_SCALE: i32 = 1 << LANCZOS_WEIGHT_BITS;
#[cfg(any(not(debug_assertions), test))]
const LANCZOS_INTER_SHIFT: u32 = LANCZOS_WEIGHT_BITS - 4;
#[cfg(any(not(debug_assertions), test))]
const LANCZOS_INTER_HALF: i32 = 1 << (LANCZOS_INTER_SHIFT - 1);
#[cfg(any(not(debug_assertions), test))]
const LANCZOS_FINAL_SHIFT: u32 = LANCZOS_WEIGHT_BITS + 4;
#[cfg(any(not(debug_assertions), test))]
const LANCZOS_FINAL_HALF: i32 = 1 << (LANCZOS_FINAL_SHIFT - 1);

#[cfg(any(not(debug_assertions), test))]
fn lanczos3_kernel(x: f64) -> f64 {
    let ax = x.abs();
    if ax >= 3.0 {
        return 0.0;
    }
    let sinc = |t: f64| {
        let a = t * std::f64::consts::PI;
        if a == 0.0 {
            1.0
        } else {
            a.sin() / a
        }
    };
    sinc(ax) * sinc(ax / 3.0)
}

#[cfg(any(not(debug_assertions), test))]
struct FilterWeights {
    /// `(left_src_index, offset_in_values, tap_count)` per output coordinate.
    bounds: Vec<(usize, usize, usize)>,
    /// Q14 fixed-point weights summing to [`LANCZOS_WEIGHT_SCALE`] per tap group.
    values: Vec<i32>,
}

#[cfg(any(not(debug_assertions), test))]
fn build_lanczos3_weights(src_len: usize, dst_len: usize) -> FilterWeights {
    let ratio = src_len as f64 / dst_len as f64;
    let filter_scale = ratio.max(1.0);
    let src_support = 3.0 * filter_scale;
    let est_taps = (src_support * 2.0).ceil() as usize + 2;
    let mut bounds = Vec::with_capacity(dst_len);
    let mut values = Vec::with_capacity(dst_len * est_taps);
    let mut raw = Vec::with_capacity(est_taps);

    for out_i in 0..dst_len {
        let center = (out_i as f64 + 0.5) * ratio;
        let left = (center - src_support)
            .floor()
            .clamp(0.0, (src_len - 1) as f64) as usize;
        let right = (center + src_support)
            .ceil()
            .clamp((left + 1) as f64, src_len as f64) as usize;
        let center_idx = center - 0.5;
        raw.clear();
        let mut sum = 0.0_f64;
        for j in left..right {
            let w = lanczos3_kernel((j as f64 - center_idx) / filter_scale);
            raw.push(w);
            sum += w;
        }
        let offset = values.len();
        if sum.abs() <= f64::EPSILON {
            let nearest = center_idx.round().clamp(0.0, (src_len - 1) as f64) as usize;
            values.push(LANCZOS_WEIGHT_SCALE);
            bounds.push((nearest, offset, 1));
            continue;
        }
        // Quantize with running rounding error so every tap stays within 1 LSB
        // of its normalized Q14 weight and flat colors stay bit-exact.
        let inv_sum = f64::from(LANCZOS_WEIGHT_SCALE) / sum;
        let mut err = 0.0_f64;
        let mut q_sum = 0_i32;
        for &w in &raw {
            let exact = w * inv_sum + err;
            let q = exact.round();
            err = exact - q;
            let qi = q as i32;
            q_sum += qi;
            values.push(qi);
        }
        if q_sum != LANCZOS_WEIGHT_SCALE {
            values[offset + raw.len() / 2] += LANCZOS_WEIGHT_SCALE - q_sum;
        }
        bounds.push((left, offset, raw.len()));
    }
    FilterWeights { bounds, values }
}

/// Safe, fused row-by-row separable Lanczos3 resizer for RGBA8 buffers.
///
/// Computes one vertically resampled scanline at a time in Q4 `i32` precision
/// (matching `image`'s unclamped vertical-then-horizontal `Rgba32FImage` pass
/// without the full-frame intermediate allocation or column-striding reads),
/// then immediately convolves it horizontally into the output row.
#[cfg(any(not(debug_assertions), test))]
fn resize_rgba8_lanczos3_fixed(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let sw = src_w as usize;
    let sh = src_h as usize;
    let dw = dst_w as usize;
    let dh = dst_h as usize;
    let vw = build_lanczos3_weights(sh, dh);
    let hw = build_lanczos3_weights(sw, dw);
    let src_stride = sw * 4;
    let dst_stride = dw * 4;
    let mut dst = vec![0u8; dst_stride * dh];
    let mut acc = vec![0i32; src_stride];
    let mut tmp = vec![[0i32; 4]; sw];

    for (out_y, dst_row) in dst.chunks_exact_mut(dst_stride).enumerate() {
        let (top, voff, vcnt) = vw.bounds[out_y];
        acc.fill(LANCZOS_INTER_HALF);
        for (k, &w) in vw.values[voff..voff + vcnt].iter().enumerate() {
            let row = &src[(top + k) * src_stride..(top + k + 1) * src_stride];
            for (a, &p) in acc.iter_mut().zip(row) {
                *a += i32::from(p) * w;
            }
        }
        for (px, a) in tmp.iter_mut().zip(acc.chunks_exact(4)) {
            px[0] = a[0] >> LANCZOS_INTER_SHIFT;
            px[1] = a[1] >> LANCZOS_INTER_SHIFT;
            px[2] = a[2] >> LANCZOS_INTER_SHIFT;
            px[3] = a[3] >> LANCZOS_INTER_SHIFT;
        }
        for (out_x, dpx) in dst_row.chunks_exact_mut(4).enumerate() {
            let (left, hoff, hcnt) = hw.bounds[out_x];
            let mut r = LANCZOS_FINAL_HALF;
            let mut g = LANCZOS_FINAL_HALF;
            let mut b = LANCZOS_FINAL_HALF;
            let mut a = LANCZOS_FINAL_HALF;
            for (&spx, &w) in tmp[left..left + hcnt]
                .iter()
                .zip(&hw.values[hoff..hoff + hcnt])
            {
                r += spx[0] * w;
                g += spx[1] * w;
                b += spx[2] * w;
                a += spx[3] * w;
            }
            dpx[0] = (r >> LANCZOS_FINAL_SHIFT).clamp(0, 255) as u8;
            dpx[1] = (g >> LANCZOS_FINAL_SHIFT).clamp(0, 255) as u8;
            dpx[2] = (b >> LANCZOS_FINAL_SHIFT).clamp(0, 255) as u8;
            dpx[3] = (a >> LANCZOS_FINAL_SHIFT).clamp(0, 255) as u8;
        }
    }
    dst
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
    encode_resized_png(
        png_bytes,
        (w, h),
        resized_dimensions(w, h, max_dim),
        ScreenshotEncoding::Png,
    )
}

/// Keep each color type's existing resampler, then encode only the requested format.
fn encode_resized_png(
    png_bytes: &[u8],
    (w, h): (u32, u32),
    (new_w, new_h): (u32, u32),
    encoding: ScreenshotEncoding,
) -> Result<Vec<u8>> {
    if w == 0 || h == 0 {
        bail!("invalid image dimensions for resize: {w}x{h}");
    }

    let cursor = std::io::Cursor::new(png_bytes);
    let decoder = image::codecs::png::PngDecoder::new(cursor)?;
    let color = decoder.color_type();
    let mut buf = vec![0u8; decoder.total_bytes() as usize];
    decoder.read_image(&mut buf)?;

    match color {
        ColorType::Rgba8 => {
            ensure_rgba_len(buf.len(), w, h, "resize_png_if_needed")?;
            let resized = resize_rgba8(&buf, w, h, new_w, new_h);
            encode_rgba(&resized, new_w, new_h, encoding)
        }
        ColorType::Rgb8 => {
            let img = DynamicImage::ImageRgb8(
                ImageBuffer::from_raw(w, h, buf).ok_or_else(|| anyhow!("invalid RGB buffer"))?,
            );
            let resized = img.resize_exact(new_w, new_h, image::imageops::FilterType::Lanczos3);
            if let ScreenshotEncoding::Jpeg { quality } = encoding {
                return encode_rgb_to_jpeg(resized.as_bytes(), new_w, new_h, quality);
            }
            let mut out = Vec::new();
            resized.write_to(&mut std::io::Cursor::new(&mut out), ImageFormat::Png)?;
            Ok(out)
        }
        _ => bail!("unsupported color type for resize: {color:?}"),
    }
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
    let marked = crosshair_png_bytes(png_bytes, cx, cy)?;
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
    mark_and_encode(decode_png_to_rgba8(png_bytes)?, cx, cy)
}

/// [`crosshair_png_bytes`] on pixels that are still in memory: the same bytes
/// without decoding the PNG they were encoded to.
pub fn crosshair_png(frame: RgbaFrame, cx: f64, cy: f64) -> Result<Vec<u8>> {
    let img = ImageBuffer::from_raw(frame.width, frame.height, frame.rgba)
        .ok_or_else(|| anyhow!("invalid RGBA buffer"))?;
    mark_and_encode(img, cx, cy)
}

fn mark_and_encode(
    mut img: ImageBuffer<image::Rgba<u8>, Vec<u8>>,
    cx: f64,
    cy: f64,
) -> Result<Vec<u8>> {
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
    encode_rgba_to_png(&frame.rgba, frame.width, frame.height)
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
    fn jpeg_from_png_matches_the_png_round_trip_for_rgb_and_rgba() {
        let frame = gradient_frame(79, 43);
        let rgba = encode_rgba_to_png(&frame.rgba, frame.width, frame.height).unwrap();
        let rgb = image::load_from_memory_with_format(&rgba, ImageFormat::Png)
            .unwrap()
            .into_rgb8();
        let mut rgb_png = Vec::new();
        PngEncoder::new(&mut rgb_png)
            .write_image(
                rgb.as_raw(),
                frame.width,
                frame.height,
                ColorType::Rgb8.into(),
            )
            .unwrap();
        for source in [rgb_png, rgba] {
            for cap in [0, 79, 37, 1] {
                let resized = resize_png_if_needed(&source, cap).unwrap();
                for quality in [45, 95] {
                    let (bytes, w, h) = CapturedImage::Png(source.clone())
                        .encode(cap, ScreenshotEncoding::Jpeg { quality })
                        .unwrap();
                    assert_eq!((w, h), png_dimensions(&resized).unwrap());
                    assert_eq!(bytes, png_bytes_to_jpeg(&resized, quality).unwrap());
                }
            }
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
    fn png_encoding_keeps_every_pixel_and_its_alpha() {
        for opaque in [true, false] {
            let mut rgba = gradient_frame(97, 61).rgba;
            if opaque {
                rgba.chunks_exact_mut(4).for_each(|px| px[3] = 255);
            } else {
                // Colour under a fully transparent pixel must survive too.
                rgba[..4].copy_from_slice(&[12, 34, 56, 0]);
            }
            let png = encode_rgba_to_png(&rgba, 97, 61).unwrap();
            let decoded = image::load_from_memory(&png).unwrap();
            assert_eq!(decoded.color(), ColorType::Rgba8);
            assert!(decoded.into_rgba8().into_raw() == rgba, "opaque {opaque}");
        }
    }

    #[test]
    fn plain_gradients_stay_small_along_both_axes() {
        let (w, h) = (640u32, 400u32);
        for across in [true, false] {
            let rgba: Vec<u8> = (0..h)
                .flat_map(|y| (0..w).map(move |x| if across { x * 255 / w } else { y * 255 / h }))
                .flat_map(|v| [v as u8, (v / 2) as u8, 255 - v as u8, 255])
                .collect();
            let mut default = Vec::new();
            PngEncoder::new(&mut default)
                .write_image(&rgba, w, h, ColorType::Rgba8.into())
                .unwrap();
            let png = encode_rgba_to_png(&rgba, w, h).unwrap();
            assert!(
                png.len() * 10 <= default.len() * 18,
                "across {across}: {} bytes, default filter {}",
                png.len(),
                default.len()
            );
        }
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
    fn crosshair_on_raw_pixels_is_byte_identical_to_the_png_round_trip() {
        let frame = gradient_frame(120, 90);
        let png = encode_rgba_to_png(&frame.rgba, frame.width, frame.height).unwrap();
        for (x, y) in [(0.0, 0.0), (60.4, 45.6), (119.0, 89.0)] {
            let marked = crosshair_png(frame.clone(), x, y).unwrap();
            assert_eq!(marked, crosshair_png_bytes(&png, x, y).unwrap());
            assert_ne!(marked, png);
        }
        assert!(crosshair_png(frame, 120.0, 0.0).is_err());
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

    #[test]
    fn bgra_frame_swaps_in_place_and_rejects_bad_lengths() {
        let bgra = vec![10u8, 20, 30, 40, 1, 2, 3, 255];
        let ptr = bgra.as_ptr();
        let frame = RgbaFrame::from_bgra(bgra, 2, 1).unwrap();
        assert_eq!(frame.rgba.as_ptr(), ptr, "must reuse the owned BGRA buffer");
        assert_eq!(frame.rgba, vec![30, 20, 10, 40, 3, 2, 1, 255]);
        assert_eq!((frame.width, frame.height), (2, 1));

        assert!(RgbaFrame::from_bgra(vec![0; 3], 1, 1).is_err());
        assert!(RgbaFrame::from_bgra(vec![0; 8], 1, 1).is_err());
        assert!(RgbaFrame::from_bgra(Vec::new(), u32::MAX, u32::MAX).is_err());
        assert!(encode_bgra_to_png(&[0; 3], 1, 1).is_err());
    }

    #[test]
    fn raw_rgba_and_png_resize_match_across_aspect_ratios_and_caps() {
        let cases = [
            // (w, h, max_dim, expected_w, expected_h)
            (1100, 755, 1024, 1024, 703),
            (1500, 1030, 1024, 1024, 703),
            (1920, 1318, 1024, 1024, 703),
            (755, 1100, 1024, 703, 1024),
            (720, 510, 1024, 720, 510),
            (720, 510, 720, 720, 510),
            (720, 510, 0, 720, 510),
            (256, 256, 128, 128, 128),
            (1001, 100, 504, 501, 50),
            (1, 1, 1024, 1, 1),
            (1, 1, 1, 1, 1),
            (1920, 1, 1024, 1024, 1),
            (1920, 1, 512, 512, 1),
            (1, 1920, 512, 1, 512),
        ];
        for (w, h, max_dim, exp_w, exp_h) in cases {
            let frame = if w * h <= 300 * 300 {
                gradient_frame(w, h)
            } else {
                // Avoid millions of unoptimized per-pixel writes in debug tests
                // while still keeping distinct corner/center pixels.
                let mut rgba = vec![0x5au8; (w * h * 4) as usize];
                rgba[..4].copy_from_slice(&[200, 40, 10, 255]);
                let mid = ((w * h / 2) * 4) as usize;
                rgba[mid..mid + 4].copy_from_slice(&[10, 180, 240, 192]);
                let last = rgba.len() - 4;
                rgba[last..].copy_from_slice(&[30, 90, 210, 255]);
                RgbaFrame {
                    width: w,
                    height: h,
                    rgba,
                }
            };
            let captured = CapturedImage::Rgba(frame);
            assert_eq!(
                captured.dimensions().unwrap(),
                (w, h),
                "original dims for {w}x{h}"
            );
            let full_png = captured.clone().into_png().unwrap();
            let (raw_png, out_w, out_h) = captured
                .encode(max_dim, ScreenshotEncoding::Png)
                .expect("raw encode");
            let round_trip = resize_png_if_needed(&full_png, max_dim).expect("png resize");
            assert_eq!((out_w, out_h), (exp_w, exp_h), "{w}x{h} max_dim={max_dim}");
            assert_eq!(
                png_dimensions(&raw_png).unwrap(),
                (exp_w, exp_h),
                "IHDR for {w}x{h} max_dim={max_dim}"
            );
            assert_eq!(
                raw_png, round_trip,
                "byte parity for {w}x{h} max_dim={max_dim}"
            );
        }

        for (w, h) in [(0, 0), (10, 0), (0, 10)] {
            let empty = CapturedImage::Rgba(RgbaFrame {
                width: w,
                height: h,
                rgba: Vec::new(),
            });
            assert!(empty.encode(5, ScreenshotEncoding::Png).is_err());
        }
    }

    #[test]
    fn fixed_point_lanczos3_matches_image_crate_within_one_lsb() {
        let cases = [
            (300, 200, 120, 80),
            (300, 200, 77, 51),
            (111, 223, 50, 100),
            (1920, 1, 1024, 1),
            (1920, 1, 512, 1),
            (1, 1920, 1, 512),
            (64, 64, 64, 64),
            (17, 13, 9, 7),
            (2, 2, 1, 1),
        ];
        for (sw, sh, dw, dh) in cases {
            let frame = gradient_frame(sw, sh);
            let actual = resize_rgba8_lanczos3_fixed(&frame.rgba, sw, sh, dw, dh);
            let img = ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(sw, sh, &frame.rgba).unwrap();
            let expected =
                image::imageops::resize(&img, dw, dh, image::imageops::FilterType::Lanczos3)
                    .into_raw();
            assert_eq!(actual.len(), expected.len(), "{sw}x{sh}->{dw}x{dh}");
            let max_diff = actual
                .iter()
                .zip(&expected)
                .map(|(&a, &b)| a.abs_diff(b))
                .max()
                .unwrap_or(0);
            assert!(
                max_diff <= 1,
                "{sw}x{sh}->{dw}x{dh}: max channel diff {max_diff} > 1"
            );
        }
    }

    #[test]
    fn fixed_point_lanczos3_preserves_solid_colors_and_bgra_quadrants() {
        let solid = [30u8, 120, 210, 180];
        for (sw, sh, dw, dh) in [(111, 73, 53, 35), (1920, 1, 512, 1), (40, 40, 13, 13)] {
            let mut src = Vec::with_capacity((sw * sh * 4) as usize);
            for _ in 0..sw * sh {
                src.extend_from_slice(&solid);
            }
            let out = resize_rgba8_lanczos3_fixed(&src, sw, sh, dw, dh);
            assert!(
                out.chunks_exact(4).all(|px| px == solid),
                "solid color drifted for {sw}x{sh}->{dw}x{dh}"
            );
        }

        // 4-quadrant BGRA frame: TL=red, TR=green, BL=blue, BR=yellow.
        let (w, h) = (160u32, 120u32);
        let mut bgra = Vec::with_capacity((w * h * 4) as usize);
        for y in 0..h {
            for x in 0..w {
                let px = match (x < w / 2, y < h / 2) {
                    (true, true) => [0, 0, 255, 255],     // BGRA red
                    (false, true) => [0, 255, 0, 255],    // BGRA green
                    (true, false) => [255, 0, 0, 255],    // BGRA blue
                    (false, false) => [0, 255, 255, 255], // BGRA yellow
                };
                bgra.extend_from_slice(&px);
            }
        }
        let frame = RgbaFrame::from_bgra(bgra, w, h).unwrap();
        let fixed = resize_rgba8_lanczos3_fixed(&frame.rgba, w, h, 80, 60);
        let (png, out_w, out_h) = CapturedImage::Rgba(frame)
            .encode(80, ScreenshotEncoding::Png)
            .unwrap();
        assert_eq!((out_w, out_h), (80, 60));
        let decoded = decode_png_to_rgba8(&png).unwrap().into_raw();
        for buf in [&fixed, &decoded] {
            let at = |x: u32, y: u32| -> [u8; 4] {
                let i = ((y * out_w + x) * 4) as usize;
                [buf[i], buf[i + 1], buf[i + 2], buf[i + 3]]
            };
            assert_eq!(at(20, 15), [255, 0, 0, 255], "TL red");
            assert_eq!(at(60, 15), [0, 255, 0, 255], "TR green");
            assert_eq!(at(20, 45), [0, 0, 255, 255], "BL blue");
            assert_eq!(at(60, 45), [255, 255, 0, 255], "BR yellow");
        }
    }

    #[test]
    fn fixed_point_lanczos3_weights_stay_normalized_at_extreme_ratios() {
        for (src_len, dst_len) in [(16_384, 1), (16_384, 1024), (1920, 1024), (100, 1), (1, 1)] {
            let w = build_lanczos3_weights(src_len, dst_len);
            assert_eq!(w.bounds.len(), dst_len);
            for (left, offset, count) in w.bounds {
                assert!(count >= 1 && left + count <= src_len);
                let sum: i32 = w.values[offset..offset + count].iter().sum();
                assert_eq!(sum, LANCZOS_WEIGHT_SCALE, "{src_len}->{dst_len}");
            }
        }
    }

    #[test]
    fn downscaled_to_resizes_only_when_exceeding_max_dim() {
        let rgba = CapturedImage::Rgba(RgbaFrame {
            width: 160,
            height: 120,
            rgba: vec![42; 160 * 120 * 4],
        });
        assert!(rgba.downscaled_to(0).unwrap().is_none());
        assert!(rgba.downscaled_to(160).unwrap().is_none());
        assert!(rgba.downscaled_to(200).unwrap().is_none());
        let (resized, orig) = rgba.downscaled_to(80).unwrap().expect("resized");
        assert_eq!(orig, (160, 120));
        assert_eq!(resized.dimensions().unwrap(), (80, 60));

        let png_bytes = encode_rgba_to_png(&vec![7; 160 * 120 * 4], 160, 120).unwrap();
        let png = CapturedImage::Png(png_bytes);
        assert!(png.downscaled_to(160).unwrap().is_none());
        let (resized_png, orig_png) = png.downscaled_to(80).unwrap().expect("resized png");
        assert_eq!(orig_png, (160, 120));
        assert_eq!(resized_png.dimensions().unwrap(), (80, 60));
    }
}
