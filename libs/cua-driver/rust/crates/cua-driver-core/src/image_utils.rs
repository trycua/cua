// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Packed capture pixels and raw transforms. Encoding lives in the export module.
//!
//! Capture adapters return straight-alpha [`RgbaFrame`]s. An adapter that
//! receives a PNG decodes it with [`RgbaFrame::from_png`] before handing
//! pixels to core. The caller chooses the final size and encoding.

use anyhow::{bail, Result};
use image::{ImageBuffer, ImageFormat};
mod export;
mod png_bands;
pub use export::*;

/// Byte order of a packed pixel. X is unused padding, never alpha.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PixelFormat {
    #[default]
    Rgba8,
    Rgbx8,
    Bgra8,
    Bgrx8,
}

impl PixelFormat {
    #[inline]
    pub fn rgba(self, [a, g, b, last]: [u8; 4]) -> [u8; 4] {
        match self {
            Self::Rgba8 => [a, g, b, last],
            Self::Rgbx8 => [a, g, b, 255],
            Self::Bgra8 => [b, g, a, last],
            Self::Bgrx8 => [b, g, a, 255],
        }
    }
}

/// Tightly packed top-down pixels with straight alpha where present.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub pixels: Vec<u8>,
}

impl RgbaFrame {
    /// Take ownership of native BGRA without touching the pixels.
    pub fn from_bgra(pixels: Vec<u8>, width: u32, height: u32) -> Result<Self> {
        ensure_rgba_len(pixels.len(), width, height, "RgbaFrame::from_bgra")?;
        Ok(Self {
            width,
            height,
            format: PixelFormat::Bgra8,
            pixels,
        })
    }

    pub fn into_rgba_bytes(mut self) -> Vec<u8> {
        self.make_rgba();
        self.pixels
    }

    fn make_rgba(&mut self) {
        if self.format != PixelFormat::Rgba8 {
            for pixel in self.pixels.as_chunks_mut::<4>().0 {
                *pixel = self.format.rgba(*pixel);
            }
            self.format = PixelFormat::Rgba8;
        }
    }

    /// Decode a PNG at the adapter that received it.
    pub fn from_png(bytes: &[u8]) -> Result<Self> {
        let image = image::load_from_memory_with_format(bytes, ImageFormat::Png)?.into_rgba8();
        Ok(Self {
            width: image.width(),
            height: image.height(),
            format: Default::default(),
            pixels: image.into_raw(),
        })
    }

    pub fn is_empty(&self) -> bool {
        self.pixels.is_empty()
    }

    /// Check that the buffer contains exactly one nonempty frame.
    pub fn dimensions(&self) -> Result<(u32, u32)> {
        let (w, h) = (self.width, self.height);
        ensure_rgba_len(self.pixels.len(), w, h, "RgbaFrame")?;
        if w == 0 || h == 0 {
            bail!("RgbaFrame: invalid dimensions w={w} h={h}");
        }
        Ok((w, h))
    }

    /// Read a pixel of a validated frame in visual channel order.
    #[inline]
    pub fn rgba_at(&self, x: u32, y: u32) -> [u8; 4] {
        let index = y as usize * self.width as usize + x as usize;
        self.format.rgba(self.pixels.as_chunks::<4>().0[index])
    }

    /// Stream canonical colors to a digest or a lossless encoder without
    /// allocating or changing a whole frame. X padding is always opaque.
    pub fn write_rgba(&self, mut out: impl std::io::Write) -> Result<()> {
        self.dimensions()?;
        if self.format == PixelFormat::Rgba8 {
            out.write_all(&self.pixels)?;
            return Ok(());
        }
        let mut scratch = [0; 4096];
        for chunk in self.pixels.chunks(scratch.len()) {
            let bytes = &mut scratch[..chunk.len()];
            for (dst, &src) in bytes
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(chunk.as_chunks::<4>().0)
            {
                *dst = self.format.rgba(src);
            }
            out.write_all(bytes)?;
        }
        Ok(())
    }

    /// Apply the caller's cap once, reusing the native allocation when it fits.
    pub fn into_capped(self, max_dim: u32) -> Result<Self> {
        Ok(self
            .downscaled_to(max_dim)?
            .map_or(self, |(frame, _)| frame))
    }

    /// Crop native bytes without interpreting padding or changing channel order.
    pub fn crop(self, x: u32, y: u32, width: u32, height: u32) -> Result<Self> {
        let (w, h) = self.dimensions()?;
        if width == 0 || height == 0 || width > w || height > h || x > w - width || y > h - height {
            bail!("crop outside captured frame");
        }
        if (width, height) == (w, h) {
            return Ok(self);
        }
        let stride = width as usize * 4;
        let start = x as usize * 4;
        let mut pixels = Vec::with_capacity(stride * height as usize);
        for row in self
            .pixels
            .chunks_exact(w as usize * 4)
            .skip(y as usize)
            .take(height as usize)
        {
            pixels.extend_from_slice(&row[start..start + stride]);
        }
        Ok(Self {
            width,
            height,
            format: self.format,
            pixels,
        })
    }

    /// Map a backing buffer to the coordinate space supplied by its adapter.
    /// All four channels are independent, including any unused padding.
    pub fn map_to_geometry(
        self,
        (width, height): (u32, u32),
        filter: image::imageops::FilterType,
    ) -> Result<Self> {
        let (w, h) = self.dimensions()?;
        if (w, h) == (width, height) {
            return Ok(self);
        }
        if width == 0 || height == 0 {
            bail!("empty output geometry");
        }
        let src = ImageBuffer::<image::Rgba<u8>, _>::from_raw(w, h, self.pixels)
            .expect("validated frame");
        let pixels = image::imageops::resize(&src, width, height, filter).into_raw();
        Ok(Self {
            width,
            height,
            format: self.format,
            pixels,
        })
    }

    /// Downscale to the longest edge, keeping the original dimensions.
    /// Returns `None` when the frame already fits or there is no cap.
    pub fn downscaled_to(&self, max_dim: u32) -> Result<Option<(Self, (u32, u32))>> {
        let (w, h) = self.dimensions()?;
        if !needs_resize(w, h, max_dim) {
            return Ok(None);
        }
        let (width, height) = resized_dimensions(w, h, max_dim);
        let pixels = resize_rgba8(&self.pixels, w, h, width, height);
        Ok(Some((
            Self {
                width,
                height,
                format: self.format,
                pixels,
            },
            (w, h),
        )))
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
        let (w, h) = (self.width, self.height);
        let (to_w, to_h) = frame;
        if (w, h) == frame {
            return Ok((self, scale));
        }
        let pixels = resize_rgba8(&self.pixels, w, h, to_w, to_h);
        let resized = RgbaFrame {
            width: to_w,
            height: to_h,
            format: self.format,
            pixels,
        };
        Ok((resized, scale))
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

/// The size [`RgbaFrame::encode`] gives a `w`×`h` image capped at `max_dim`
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

/// Most threads one frame is processed on, the calling thread included.
const MAX_WORKERS: usize = 4;
/// Source pixels that keep one thread busy for well over the cost of starting it.
const PIXELS_PER_WORKER: usize = 1 << 18;

/// The threads worth using to resize or encode a frame of this many pixels.
fn workers_for(pixels: usize) -> usize {
    let workers = (pixels / PIXELS_PER_WORKER).min(MAX_WORKERS);
    if workers > 1 {
        workers.min(std::thread::available_parallelism().map_or(1, usize::from))
    } else {
        1
    }
}

/// Run `work` on every item, on the calling thread and `workers - 1` helpers.
///
/// Items are taken on demand, so a slow core does not hold up the rest, and
/// the calling thread finishes alone if no helper could start.
fn on_threads<T>(
    workers: usize,
    name: &str,
    items: impl Iterator<Item = T> + Send,
    work: impl Fn(T) + Sync,
) {
    let items = std::sync::Mutex::new(items);
    let run = || loop {
        let next = items.lock().unwrap_or_else(|e| e.into_inner()).next();
        let Some(item) = next else { break };
        work(item);
    };
    std::thread::scope(|scope| {
        for _ in 1..workers {
            let helper = std::thread::Builder::new().name(name.into());
            if helper.spawn_scoped(scope, run).is_err() {
                break;
            }
        }
        run();
    });
}

/// Safe, fused row-by-row separable Lanczos3 resizer for RGBA8 buffers.
///
/// Output rows depend only on the source, so large frames are resized in bands
/// on a few threads. The arithmetic is integer: every split gives the same bytes.
#[cfg(any(not(debug_assertions), test))]
fn resize_rgba8_lanczos3_fixed(
    src: &[u8],
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let workers = workers_for(src.len() / 4);
    resize_rgba8_lanczos3_on(workers, src, (src_w, src_h), (dst_w, dst_h))
}

#[cfg(any(not(debug_assertions), test))]
fn resize_rgba8_lanczos3_on(
    workers: usize,
    src: &[u8],
    (src_w, src_h): (u32, u32),
    (dst_w, dst_h): (u32, u32),
) -> Vec<u8> {
    let vertical = build_lanczos3_weights(src_h as usize, dst_h as usize);
    let horizontal = build_lanczos3_weights(src_w as usize, dst_w as usize);
    let src_stride = src_w as usize * 4;
    let dst_stride = dst_w as usize * 4;
    let mut dst = vec![0u8; dst_stride * dst_h as usize];
    if workers <= 1 {
        resize_rows(src, src_stride, &vertical, &horizontal, 0, &mut dst);
        return dst;
    }

    let band_rows = (dst_h as usize).div_ceil(workers * 4);
    let bands = dst.chunks_mut(dst_stride * band_rows).enumerate();
    on_threads(workers, "cua-resize", bands, |(band, rows)| {
        let first = band * band_rows;
        resize_rows(src, src_stride, &vertical, &horizontal, first, rows);
    });
    dst
}

/// Resize into `dst`, whole output rows starting at row `first`.
///
/// Computes one vertically resampled scanline at a time in Q4 `i32` precision
/// (matching `image`'s unclamped vertical-then-horizontal `Rgba32FImage` pass
/// without the full-frame intermediate allocation or column-striding reads),
/// then immediately convolves it horizontally into the output row.
#[cfg(any(not(debug_assertions), test))]
fn resize_rows(
    src: &[u8],
    src_stride: usize,
    vw: &FilterWeights,
    hw: &FilterWeights,
    first: usize,
    dst: &mut [u8],
) {
    let mut acc = vec![0i32; src_stride];
    let rows = dst.chunks_exact_mut(hw.bounds.len() * 4);
    for (dst_row, &(top, voff, vcnt)) in rows.zip(&vw.bounds[first..]) {
        acc.fill(LANCZOS_INTER_HALF);
        // Fold two source rows per accumulator update to halve row traffic.
        let weights = &vw.values[voff..voff + vcnt];
        let mut rows = src[top * src_stride..].chunks_exact(src_stride);
        for &[a, b] in weights.as_chunks::<2>().0 {
            let first = rows.next().unwrap();
            let second = rows.next().unwrap();
            for ((sum, &x), &y) in acc.iter_mut().zip(first).zip(second) {
                *sum += i32::from(x) * a + i32::from(y) * b;
            }
        }
        if let &[w] = weights.as_chunks::<2>().1 {
            for (sum, &x) in acc.iter_mut().zip(rows.next().unwrap()) {
                *sum += i32::from(x) * w;
            }
        }
        // Reuse the accumulator row for the horizontal pass.
        for value in &mut acc {
            *value >>= LANCZOS_INTER_SHIFT;
        }
        let tmp = acc.as_chunks::<4>().0;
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
}

// ── Tests ─────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use image::{codecs::png::PngEncoder, ColorType, ImageDecoder, ImageEncoder};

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
            format: Default::default(),
            pixels: rgba,
        }
    }

    // Independent reference for parity with the old PNG-first path.
    // Use the expected geometry, without running the new cap logic.
    fn png_reference(png: &[u8], width: u32, height: u32) -> Vec<u8> {
        let frame = RgbaFrame::from_png(png).unwrap();
        if (width, height) == (frame.width, frame.height) {
            return png.to_vec();
        }
        let pixels = resize_rgba8(&frame.pixels, frame.width, frame.height, width, height);
        encode_rgba_to_png(&pixels, width, height).unwrap()
    }

    #[test]
    fn png_from_raw_pixels_is_byte_identical_to_the_png_round_trip() {
        let frame = gradient_frame(300, 200);
        let png = frame.clone().into_png().unwrap();
        for max_dim in [0, 300, 1366, 120, 77] {
            let (bytes, w, h) = frame
                .clone()
                .encode(max_dim, ScreenshotEncoding::Png)
                .unwrap();
            let (ew, eh) = capped_dimensions(frame.width, frame.height, max_dim);
            let expected = png_reference(&png, ew, eh);
            assert_eq!(bytes, expected, "max_dim {max_dim}");
            assert_eq!((w, h), png_dimensions(&expected).unwrap());
        }
    }

    #[test]
    fn png_adapter_expands_grayscale_and_rejects_incomplete_frames() {
        let mut bytes = Vec::new();
        PngEncoder::new(&mut bytes)
            .write_image(&[0, 127], 2, 1, ColorType::L8.into())
            .unwrap();
        let frame = RgbaFrame::from_png(&bytes).unwrap();
        assert_eq!(frame.dimensions().unwrap(), (2, 1));
        assert_eq!(frame.pixels, [0, 0, 0, 255, 127, 127, 127, 255]);
        assert!(RgbaFrame::from_png(&bytes[..24]).is_err());
        assert!(RgbaFrame::from_png(b"not a PNG").is_err());
    }

    #[test]
    fn browser_png_to_jpeg_matches_the_rgb_reference_with_and_without_a_cap() {
        let frame = gradient_frame(79, 43);
        let rgba_png = frame.clone().into_png().unwrap();
        let rgb = image::load_from_memory_with_format(&rgba_png, ImageFormat::Png)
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

        // Both browser inputs have the same RGB samples. Use the raw-frame
        // resampler in this build, then explicitly drop alpha for the oracle.
        for cap in [0, 79, 37, 1] {
            let resized = resize_png_if_needed(&rgba_png, cap).unwrap();
            let pixels = image::load_from_memory_with_format(&resized, ImageFormat::Png)
                .unwrap()
                .into_rgb8();
            let (width, height) = pixels.dimensions();
            for quality in [45, 95] {
                let mut expected = Vec::new();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut expected, quality)
                    .encode(pixels.as_raw(), width, height, ColorType::Rgb8.into())
                    .unwrap();
                for source in [&rgb_png, &rgba_png] {
                    let (jpeg, w, h) = RgbaFrame::from_png(source)
                        .unwrap()
                        .encode(cap, ScreenshotEncoding::Jpeg { quality })
                        .unwrap();
                    assert_eq!((w, h), (width, height));
                    assert_eq!(jpeg, expected, "cap {cap}, quality {quality}");
                }
            }
        }
    }

    #[test]
    fn jpeg_keeps_the_resized_dimensions() {
        let frame = gradient_frame(300, 200);
        let decoded = RgbaFrame::from_png(&frame.clone().into_png().unwrap()).unwrap();
        assert_eq!(frame, decoded);
        for image in [frame, decoded] {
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
            let mut rgba = gradient_frame(97, 61).pixels;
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
    fn no_resize_keeps_the_original_native_allocation() {
        for cap in [0, 100, 200] {
            let mut frame = gradient_frame(100, 60);
            frame.format = PixelFormat::Rgbx8;
            let original = frame.pixels.as_ptr();
            let capped = frame.into_capped(cap).unwrap();
            assert_eq!(capped.pixels.as_ptr(), original);
            assert_eq!(capped.format, PixelFormat::Rgbx8);
        }
    }

    #[test]
    fn resize_downscales_to_long_edge() {
        let mut frame = gradient_frame(200, 100);
        frame.format = PixelFormat::Bgrx8;
        let resized = frame.into_capped(50).unwrap();
        assert_eq!(resized.dimensions().unwrap(), (50, 25));
        assert_eq!(resized.format, PixelFormat::Bgrx8);
    }

    #[test]
    fn crosshair_on_raw_pixels_is_byte_identical_to_the_png_round_trip() {
        let frame = gradient_frame(120, 90);
        let png = encode_rgba_to_png(&frame.pixels, frame.width, frame.height).unwrap();
        for (x, y) in [(0.0, 0.0), (60.4, 45.6), (119.0, 89.0)] {
            let marked = crosshair_png(frame.clone(), x, y).unwrap();
            let decoded = RgbaFrame::from_png(&png).unwrap();
            assert_eq!(marked, crosshair_png(decoded, x, y).unwrap());
            assert_ne!(marked, png);
        }
        assert!(crosshair_png(frame, 120.0, 0.0).is_err());
    }

    #[test]
    fn crosshair_rejects_invalid_centers_instead_of_clamping_to_an_edge() {
        let frame = gradient_frame(40, 40);
        for point in [
            (-1.0, 20.0),
            (20.0, -1.0),
            (40.0, 20.0),
            (20.0, 40.0),
            (f64::NAN, 20.0),
            (20.0, f64::INFINITY),
        ] {
            assert!(crosshair_png(frame.clone(), point.0, point.1).is_err());
        }
        assert!(crosshair_png(frame.clone(), 0.0, 0.0).is_ok());
        assert!(crosshair_png(frame, 39.0, 39.0).is_ok());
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
    fn bgra_frame_preserves_native_bytes_and_rejects_bad_lengths() {
        let bgra = vec![10u8, 20, 30, 40, 1, 2, 3, 255];
        let ptr = bgra.as_ptr();
        let frame = RgbaFrame::from_bgra(bgra, 2, 1).unwrap();
        assert_eq!(
            frame.pixels.as_ptr(),
            ptr,
            "must reuse the owned BGRA buffer"
        );
        assert_eq!(frame.pixels, [10, 20, 30, 40, 1, 2, 3, 255]);
        assert_eq!((frame.width, frame.height), (2, 1));
        assert_eq!(frame.into_rgba_bytes(), vec![30, 20, 10, 40, 3, 2, 1, 255]);

        assert!(RgbaFrame::from_bgra(vec![0; 3], 1, 1).is_err());
        assert!(RgbaFrame::from_bgra(vec![0; 8], 1, 1).is_err());
        assert!(RgbaFrame::from_bgra(Vec::new(), u32::MAX, u32::MAX).is_err());
        assert!(encode_bgra_to_png(&[0; 3], 1, 1).is_err());
    }

    #[test]
    fn native_formats_match_rgba_at_encoding_boundaries() {
        for format in [PixelFormat::Bgra8, PixelFormat::Bgrx8, PixelFormat::Rgbx8] {
            let mut native = gradient_frame(57, 39);
            native.format = format;
            let mut reference = native.clone();
            reference.format = PixelFormat::Rgba8;
            for (index, (src, dst)) in native
                .pixels
                .chunks_exact_mut(4)
                .zip(reference.pixels.chunks_exact_mut(4))
                .enumerate()
            {
                src[3] = index as u8;
                if format == PixelFormat::Rgbx8 {
                    dst.copy_from_slice(&[src[0], src[1], src[2], 255]);
                } else {
                    let alpha = if format == PixelFormat::Bgrx8 {
                        255
                    } else {
                        src[3]
                    };
                    dst.copy_from_slice(&[src[2], src[1], src[0], alpha]);
                }
            }
            let mut canonical = Vec::new();
            native.write_rgba(&mut canonical).unwrap();
            assert_eq!(canonical, reference.pixels);
            assert_eq!(
                native.clone().into_png().unwrap(),
                reference.clone().into_png().unwrap()
            );
            // A 57-pixel row straddles the streaming encoder's scratch chunks.
            let jpeg = ScreenshotEncoding::Jpeg { quality: 85 };
            let original = native.clone();
            let png = native.encode_pixels(ScreenshotEncoding::Png).unwrap();
            assert_eq!(RgbaFrame::from_png(&png.bytes).unwrap(), reference);
            assert_eq!(
                native.encode_pixels(jpeg).unwrap(),
                reference.encode_pixels(jpeg).unwrap()
            );
            assert_eq!(native, original);
            for cap in [0, 29] {
                for encoding in [
                    ScreenshotEncoding::Png,
                    ScreenshotEncoding::Jpeg { quality: 85 },
                ] {
                    assert_eq!(
                        native.clone().encode(cap, encoding).unwrap(),
                        reference.clone().encode(cap, encoding).unwrap()
                    );
                }
            }
            let rgb: Vec<_> = reference
                .pixels
                .chunks_exact(4)
                .flat_map(|px| px[..3].iter().copied())
                .collect();
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 85)
                .encode(&rgb, 57, 39, ColorType::Rgb8.into())
                .unwrap();
            assert_eq!(
                native
                    .encode(0, ScreenshotEncoding::Jpeg { quality: 85 })
                    .unwrap()
                    .0,
                jpeg
            );
        }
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
                    format: Default::default(),
                    pixels: rgba,
                }
            };

            assert_eq!(
                frame.dimensions().unwrap(),
                (w, h),
                "original dims for {w}x{h}"
            );
            let full_png = frame.clone().into_png().unwrap();
            let (raw_png, out_w, out_h) = frame
                .encode(max_dim, ScreenshotEncoding::Png)
                .expect("raw encode");
            let round_trip = png_reference(&full_png, exp_w, exp_h);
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
            let empty = RgbaFrame {
                width: w,
                height: h,
                format: Default::default(),
                pixels: Vec::new(),
            };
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
            let actual = resize_rgba8_lanczos3_fixed(&frame.pixels, sw, sh, dw, dh);
            let img =
                ImageBuffer::<image::Rgba<u8>, &[u8]>::from_raw(sw, sh, &frame.pixels).unwrap();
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
        let fixed = resize_rgba8_lanczos3_fixed(&frame.clone().into_rgba_bytes(), w, h, 80, 60);
        let (png, out_w, out_h) = frame.encode(80, ScreenshotEncoding::Png).unwrap();
        assert_eq!((out_w, out_h), (80, 60));
        let decoded = RgbaFrame::from_png(&png).unwrap().pixels;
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
    fn a_resize_split_over_threads_gives_the_same_bytes() {
        let mut state = 0x9E37_79B9_u32;
        let mut noise = |len: usize| -> Vec<u8> {
            let next = |_| {
                state ^= state << 13;
                state ^= state >> 17;
                state ^= state << 5;
                state as u8
            };
            (0..len).map(next).collect()
        };
        for (from, to) in [
            ((301, 203), (120, 81)),
            ((64, 97), (63, 96)),
            ((17, 13), (9, 7)),
            ((500, 3), (125, 1)),
            ((40, 30), (80, 60)),
        ] {
            let src = noise((from.0 * from.1 * 4) as usize);
            let whole = resize_rgba8_lanczos3_on(1, &src, from, to);
            for workers in [2, 3, 4, 7] {
                let split = resize_rgba8_lanczos3_on(workers, &src, from, to);
                assert!(split == whole, "{from:?}->{to:?} on {workers} threads");
            }
        }

        // Large enough for the public path to use threads.
        let (from, to) = ((1100, 1000), (550, 500));
        let src = noise(1100 * 1000 * 4);
        assert!(
            resize_rgba8_lanczos3_fixed(&src, from.0, from.1, to.0, to.1)
                == resize_rgba8_lanczos3_on(1, &src, from, to)
        );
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
        let rgba = RgbaFrame {
            width: 160,
            height: 120,
            format: Default::default(),
            pixels: vec![42; 160 * 120 * 4],
        };
        assert!(rgba.downscaled_to(0).unwrap().is_none());
        assert!(rgba.downscaled_to(160).unwrap().is_none());
        assert!(rgba.downscaled_to(200).unwrap().is_none());
        let (resized, orig) = rgba.downscaled_to(80).unwrap().expect("resized");
        assert_eq!(orig, (160, 120));
        assert_eq!(resized.dimensions().unwrap(), (80, 60));

        let png_bytes = encode_rgba_to_png(&vec![7; 160 * 120 * 4], 160, 120).unwrap();
        let png = RgbaFrame::from_png(&png_bytes).unwrap();
        assert!(png.downscaled_to(160).unwrap().is_none());
        let (resized_png, orig_png) = png.downscaled_to(80).unwrap().expect("resized png");
        assert_eq!(orig_png, (160, 120));
        assert_eq!(resized_png.dimensions().unwrap(), (80, 60));
    }
}
