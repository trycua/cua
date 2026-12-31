// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Colour conversion between BGRA, NV12 and I420 (BT.709, limited range),
//! plus a PSNR helper for tests and benchmarks.
//!
//! Fixed-point coefficients are derived from the BT.709 luma weights
//! (Kr = 0.2126, Kb = 0.0722) scaled to the 219/224-step video range, in
//! 16.16 fixed point.

const SHIFT: u32 = 16;
const HALF: i32 = 1 << (SHIFT - 1);

// Forward (RGB -> limited-range YCbCr).
const YR: i32 = 11_966;
const YG: i32 = 40_254;
const YB: i32 = 4_064;
const UR: i32 = -6_597;
const UG: i32 = -22_187;
const UB: i32 = 28_784;
const VR: i32 = 28_784;
const VG: i32 = -26_148;
const VB: i32 = -2_636;

// Inverse (limited-range YCbCr -> RGB).
const CY: i32 = 76_309;
const CRV: i32 = 117_489;
const CGU: i32 = 13_975;
const CGV: i32 = 34_925;
const CBU: i32 = 138_438;

#[inline]
fn clamp_u8(v: i32) -> u8 {
    v.clamp(0, 255) as u8
}

#[inline]
fn luma(r: i32, g: i32, b: i32) -> u8 {
    clamp_u8(((YR * r + YG * g + YB * b + HALF) >> SHIFT) + 16)
}

#[inline]
fn chroma(r: i32, g: i32, b: i32) -> (u8, u8) {
    (
        clamp_u8(((UR * r + UG * g + UB * b + HALF) >> SHIFT) + 128),
        clamp_u8(((VR * r + VG * g + VB * b + HALF) >> SHIFT) + 128),
    )
}

/// Planar I420 buffers with tight strides.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct I420Buffer {
    /// Width in pixels.
    pub width: u32,
    /// Height in pixels.
    pub height: u32,
    /// Y plane (`width * height`).
    pub y: Vec<u8>,
    /// U plane (`chroma_width * chroma_height`).
    pub u: Vec<u8>,
    /// V plane (`chroma_width * chroma_height`).
    pub v: Vec<u8>,
}

impl I420Buffer {
    /// Allocates a black frame.
    pub fn new(width: u32, height: u32) -> Self {
        let (cw, ch) = chroma_dims(width, height);
        Self {
            width,
            height,
            y: vec![16; width as usize * height as usize],
            u: vec![128; cw * ch],
            v: vec![128; cw * ch],
        }
    }

    /// Chroma plane width.
    pub fn chroma_width(&self) -> usize {
        chroma_dims(self.width, self.height).0
    }
}

/// Chroma plane dimensions for 4:2:0.
pub fn chroma_dims(width: u32, height: u32) -> (usize, usize) {
    (width.div_ceil(2) as usize, height.div_ceil(2) as usize)
}

/// Converts BGRA (any stride) into `out`, resizing it if needed.
pub fn bgra_to_i420_into(
    width: u32,
    height: u32,
    bgra: &[u8],
    stride: usize,
    out: &mut I420Buffer,
) {
    let (w, h) = (width as usize, height as usize);
    assert!(stride >= w * 4, "stride smaller than a row");
    assert!(
        bgra.len() >= stride * (h.saturating_sub(1)) + w * 4,
        "BGRA buffer too small"
    );
    if out.width != width || out.height != height {
        *out = I420Buffer::new(width, height);
    }
    let (cw, _) = chroma_dims(width, height);
    for row in 0..h {
        let src = &bgra[row * stride..row * stride + w * 4];
        let dst = &mut out.y[row * w..row * w + w];
        for (d, px) in dst.iter_mut().zip(src.as_chunks::<4>().0) {
            *d = luma(i32::from(px[2]), i32::from(px[1]), i32::from(px[0]));
        }
    }
    // Per-channel sums of two source rows, one pair per chroma sample. Summing
    // whole rows before averaging the pairs lets both passes vectorize.
    let mut blue = vec![[0u16; 2]; cw];
    let mut green = blue.clone();
    let mut red = blue.clone();
    for crow in 0..h.div_ceil(2) {
        let r0 = crow * 2;
        let r1 = (r0 + 1).min(h - 1);
        let top = bgra[r0 * stride..][..w * 4].as_chunks::<4>().0;
        let bottom = bgra[r1 * stride..][..w * 4].as_chunks::<4>().0;
        for ((((t, d), b), g), r) in top
            .iter()
            .zip(bottom)
            .zip(blue.as_flattened_mut())
            .zip(green.as_flattened_mut())
            .zip(red.as_flattened_mut())
        {
            *b = u16::from(t[0]) + u16::from(d[0]);
            *g = u16::from(t[1]) + u16::from(d[1]);
            *r = u16::from(t[2]) + u16::from(d[2]);
        }
        if w % 2 == 1 {
            // The last column of an odd width has no right neighbour.
            for sums in [&mut blue, &mut green, &mut red] {
                sums[cw - 1][1] = sums[cw - 1][0];
            }
        }
        let average = |pair: &[u16; 2]| i32::from((pair[0] + pair[1] + 2) >> 2);
        let span = crow * cw..(crow + 1) * cw;
        for ((((u, v), b), g), r) in out.u[span.clone()]
            .iter_mut()
            .zip(&mut out.v[span])
            .zip(&blue)
            .zip(&green)
            .zip(&red)
        {
            (*u, *v) = chroma(average(r), average(g), average(b));
        }
    }
}

/// Converts BGRA (any stride) to a new I420 buffer.
pub fn bgra_to_i420(width: u32, height: u32, bgra: &[u8], stride: usize) -> I420Buffer {
    let mut out = I420Buffer::new(width, height);
    bgra_to_i420_into(width, height, bgra, stride, &mut out);
    out
}

/// Converts NV12 into I420.
pub fn nv12_to_i420(
    width: u32,
    height: u32,
    y: &[u8],
    y_stride: usize,
    uv: &[u8],
    uv_stride: usize,
) -> I420Buffer {
    let mut out = I420Buffer::new(width, height);
    let (w, h) = (width as usize, height as usize);
    for row in 0..h {
        out.y[row * w..row * w + w].copy_from_slice(&y[row * y_stride..row * y_stride + w]);
    }
    let (cw, ch) = chroma_dims(width, height);
    for row in 0..ch {
        let src = &uv[row * uv_stride..row * uv_stride + cw * 2];
        for col in 0..cw {
            out.u[row * cw + col] = src[col * 2];
            out.v[row * cw + col] = src[col * 2 + 1];
        }
    }
    out
}

/// Copies strided I420 planes into a tight buffer.
pub fn i420_compact(
    width: u32,
    height: u32,
    y: &[u8],
    u: &[u8],
    v: &[u8],
    strides: [usize; 3],
) -> I420Buffer {
    let mut out = I420Buffer::new(width, height);
    let (w, h) = (width as usize, height as usize);
    for row in 0..h {
        out.y[row * w..row * w + w].copy_from_slice(&y[row * strides[0]..row * strides[0] + w]);
    }
    let (cw, ch) = chroma_dims(width, height);
    for row in 0..ch {
        out.u[row * cw..row * cw + cw].copy_from_slice(&u[row * strides[1]..row * strides[1] + cw]);
        out.v[row * cw..row * cw + cw].copy_from_slice(&v[row * strides[2]..row * strides[2] + cw]);
    }
    out
}

/// Converts I420 to NV12 (tight strides): returns `(y, uv)`.
pub fn i420_to_nv12(buf: &I420Buffer) -> (Vec<u8>, Vec<u8>) {
    let mut uv = Vec::with_capacity(buf.u.len() * 2);
    for (u, v) in buf.u.iter().zip(&buf.v) {
        uv.push(*u);
        uv.push(*v);
    }
    (buf.y.clone(), uv)
}

#[inline]
fn bgra_pixel(y: u8, u: u8, v: u8) -> [u8; 4] {
    let y = (i32::from(y) - 16) * CY;
    let u = i32::from(u) - 128;
    let v = i32::from(v) - 128;
    [
        clamp_u8((y + CBU * u + HALF) >> SHIFT),
        clamp_u8((y - CGU * u - CGV * v + HALF) >> SHIFT),
        clamp_u8((y + CRV * v + HALF) >> SHIFT),
        255,
    ]
}

/// Converts tight I420 planes to packed BGRA (alpha 255).
pub fn i420_to_bgra(width: u32, height: u32, y: &[u8], u: &[u8], v: &[u8]) -> Vec<u8> {
    let (w, h) = (width as usize, height as usize);
    let (cw, _) = chroma_dims(width, height);
    let mut out = vec![255u8; w * h * 4];
    for row in 0..h {
        let chroma_start = row / 2 * cw;
        let u = &u[chroma_start..][..cw];
        let v = &v[chroma_start..][..cw];
        // Two pixels share each chroma sample; an odd width leaves one over.
        let (y_pairs, y_last) = y[row * w..][..w].as_chunks::<2>();
        let (pairs, last) = out[row * w * 4..][..w * 4].as_chunks_mut::<8>();
        for (((px, y), &u), &v) in pairs.iter_mut().zip(y_pairs).zip(u).zip(v) {
            px[..4].copy_from_slice(&bgra_pixel(y[0], u, v));
            px[4..].copy_from_slice(&bgra_pixel(y[1], u, v));
        }
        if let [y] = y_last {
            last.copy_from_slice(&bgra_pixel(*y, u[cw - 1], v[cw - 1]));
        }
    }
    out
}

/// Peak signal-to-noise ratio in dB between two equally sized 8-bit
/// buffers. Identical inputs return `f64::INFINITY`.
pub fn psnr(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len(), "psnr inputs differ in length");
    if a.is_empty() {
        return f64::INFINITY;
    }
    let sse: u64 = a
        .iter()
        .zip(b)
        .map(|(x, y)| {
            let d = i64::from(*x) - i64::from(*y);
            (d * d) as u64
        })
        .sum();
    if sse == 0 {
        return f64::INFINITY;
    }
    let mse = sse as f64 / a.len() as f64;
    10.0 * (255.0 * 255.0 / mse).log10()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn primaries_map_to_bt709_limited_values() {
        // White, black, and the BT.709 limited-range red point.
        let px = [
            255u8, 255, 255, 255, 0, 0, 0, 255, 0, 0, 255, 255, 0, 0, 255, 255,
        ];
        let buf = bgra_to_i420(2, 2, &px, 8);
        assert_eq!(buf.y[0], 235);
        assert_eq!(buf.y[1], 16);
        assert_eq!(buf.y[2], 63); // 16 + 219 * 0.2126
    }

    #[test]
    fn round_trip_is_near_lossless_on_flat_colour_blocks() {
        let (w, h) = (16u32, 16u32);
        let mut bgra = vec![0u8; (w * h * 4) as usize];
        for (i, px) in bgra.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            let block = ((i % 16) / 2 + (i / 16 / 2) * 8) as u8;
            px.copy_from_slice(&[
                block.wrapping_mul(37),
                block.wrapping_mul(91),
                block.wrapping_mul(13),
                255,
            ]);
        }
        let yuv = bgra_to_i420(w, h, &bgra, (w * 4) as usize);
        let back = i420_to_bgra(w, h, &yuv.y, &yuv.u, &yuv.v);
        assert!(psnr(&bgra, &back) > 38.0, "psnr {}", psnr(&bgra, &back));
    }

    #[test]
    fn nv12_and_i420_are_interchangeable() {
        let buf = bgra_to_i420(6, 4, &[90u8; 6 * 4 * 4], 24);
        let (y, uv) = i420_to_nv12(&buf);
        let again = nv12_to_i420(6, 4, &y, 6, &uv, 6);
        assert_eq!(buf, again);
    }

    #[test]
    fn odd_sizes_are_handled() {
        let buf = bgra_to_i420(3, 3, &[200u8; 3 * 3 * 4], 12);
        assert_eq!(buf.u.len(), 4);
        let bgra = i420_to_bgra(3, 3, &buf.y, &buf.u, &buf.v);
        assert_eq!(bgra.len(), 36);
    }

    /// Deterministic noise that reaches every byte value.
    fn noise(len: usize, mut state: u32) -> Vec<u8> {
        std::iter::repeat_with(|| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 11) as u8
        })
        .take(len)
        .collect()
    }

    #[test]
    fn row_conversions_match_the_per_pixel_definition() {
        // Widths on both sides of the vector lengths, odd edges, padded rows.
        for (w, h) in (1..=67usize).flat_map(|w| (1..=5usize).map(move |h| (w, h))) {
            let seed = (w * 8 + h + 1) as u32;
            let (cw, ch) = chroma_dims(w as u32, h as u32);

            let stride = w * 4 + 12;
            let bgra = noise(stride * h, seed);
            let got = bgra_to_i420(w as u32, h as u32, &bgra, stride);
            let at = |x: usize, y: usize, c: usize| {
                i32::from(bgra[y.min(h - 1) * stride + x.min(w - 1) * 4 + c])
            };
            for (i, &y) in got.y.iter().enumerate() {
                let (col, row) = (i % w, i / w);
                let want = luma(at(col, row, 2), at(col, row, 1), at(col, row, 0));
                assert_eq!(y, want, "{w}x{h} luma {i}");
            }
            assert_eq!((got.u.len(), got.v.len()), (cw * ch, cw * ch));
            for (i, uv) in got.u.iter().copied().zip(got.v).enumerate() {
                let (x, y) = (i % cw * 2, i / cw * 2);
                let average = |c| {
                    (at(x, y, c) + at(x + 1, y, c) + at(x, y + 1, c) + at(x + 1, y + 1, c) + 2) >> 2
                };
                let want = chroma(average(2), average(1), average(0));
                assert_eq!(uv, want, "{w}x{h} chroma {i}");
            }

            let y = noise(w * h, seed ^ 0x5555);
            let u = noise(cw * ch, seed ^ 0x3333);
            let v = noise(cw * ch, seed ^ 0x0f0f);
            let got = i420_to_bgra(w as u32, h as u32, &y, &u, &v);
            assert_eq!(got.len(), w * h * 4);
            for (i, px) in got.as_chunks::<4>().0.iter().enumerate() {
                let c = i / w / 2 * cw + i % w / 2;
                let yy = (i32::from(y[i]) - 16) * CY;
                let (uu, vv) = (i32::from(u[c]) - 128, i32::from(v[c]) - 128);
                let want = [
                    clamp_u8((yy + CBU * uu + HALF) >> SHIFT),
                    clamp_u8((yy - CGU * uu - CGV * vv + HALF) >> SHIFT),
                    clamp_u8((yy + CRV * vv + HALF) >> SHIFT),
                    255,
                ];
                assert_eq!(*px, want, "{w}x{h} pixel {i}");
            }
        }
    }

    #[test]
    #[should_panic]
    fn a_short_chroma_plane_is_not_silently_truncated() {
        i420_to_bgra(4, 2, &[16; 8], &[128; 1], &[128; 2]);
    }
}
