// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure dimension-scaling and BGRA buffer-size guards for Windows `PrintWindow`
//! captures. Kept outside `capture.rs` so unit tests run on every host.

/// Maximum uncompressed 32-bpp BGRA capture buffer size (1 GiB, matching
/// `platform-linux`). Stays below `i32::MAX` (and 32-bit `isize::MAX`) so
/// `BITMAPINFOHEADER::biSizeImage`, signed pixel math, and `Vec<u8>` buffer
/// allocation cannot overflow or sign-extend.
pub(crate) const MAX_CAPTURE_BYTES: u32 = 1 << 30;
const _: () = assert!((MAX_CAPTURE_BYTES as u64) <= (isize::MAX as u64));

/// Compute the tightly packed 32-bpp BGRA byte length for positive `(w, h)`
/// dimensions, returning `None` on non-positive inputs, arithmetic overflow,
/// or sizes above [`MAX_CAPTURE_BYTES`].
pub(crate) fn checked_bgra_byte_len(w: i32, h: i32) -> Option<u32> {
    let w = u32::try_from(w).ok().filter(|&v| v > 0)?;
    let h = u32::try_from(h).ok().filter(|&v| v > 0)?;
    let bytes = w.checked_mul(h)?.checked_mul(4)?;
    (bytes <= MAX_CAPTURE_BYTES).then_some(bytes)
}

/// Convert physical `(w, h)` pixels on a monitor with `monitor_dpi` into the
/// logical dimensions `PrintWindow` renders for a DPI-virtualized window at
/// `window_dpi`. Returns `None` when scaling is unnecessary, inputs are invalid,
/// or the resulting BGRA buffer would overflow or exceed [`MAX_CAPTURE_BYTES`].
pub(crate) fn scale_logical_dims(
    w: i32,
    h: i32,
    window_dpi: u32,
    monitor_dpi: (u32, u32),
) -> Option<(i32, i32)> {
    let (mon_x, mon_y) = monitor_dpi;
    if w <= 0
        || h <= 0
        || window_dpi == 0
        || mon_x == 0
        || mon_y == 0
        || (window_dpi == mon_x && window_dpi == mon_y)
    {
        return None;
    }
    let scale = |v: i32, den: u32| -> Option<i32> {
        let num = u64::from(v as u32)
            .checked_mul(u64::from(window_dpi))?
            .checked_add(u64::from(den) / 2)?;
        i32::try_from((num / u64::from(den)).max(1)).ok()
    };
    let (lw, lh) = (scale(w, mon_x)?, scale(h, mon_y)?);
    checked_bgra_byte_len(lw, lh)?;
    (lw != w || lh != h).then_some((lw, lh))
}

#[cfg(test)]
mod tests {
    use super::{checked_bgra_byte_len, scale_logical_dims, MAX_CAPTURE_BYTES};

    #[test]
    fn checked_bgra_byte_len_accepts_valid_and_boundary_sizes() {
        assert_eq!(checked_bgra_byte_len(1, 1), Some(4));
        assert_eq!(checked_bgra_byte_len(1920, 1080), Some(1920 * 1080 * 4));
        assert_eq!(
            checked_bgra_byte_len(16_384, 16_384),
            Some(MAX_CAPTURE_BYTES)
        );
    }

    #[test]
    fn checked_bgra_byte_len_rejects_non_positive_and_overflow() {
        for (w, h) in [
            (0, 1),
            (1, 0),
            (-1, 100),
            (100, -1),
            (i32::MIN, 1),
            (16_385, 16_384),
            (20_000, 20_000),
            (23_171, 23_171),
            (32_768, 32_768),
            (65_536, 65_537),
            (i32::MAX, 2),
        ] {
            assert_eq!(
                checked_bgra_byte_len(w, h),
                None,
                "expected ({w}x{h}) to be rejected"
            );
        }
    }

    #[test]
    fn scale_logical_dims_scales_mismatched_dpi_within_bounds() {
        assert_eq!(
            scale_logical_dims(1100, 575, 96, (120, 120)),
            Some((880, 460))
        );
        assert_eq!(
            scale_logical_dims(800, 600, 144, (96, 96)),
            Some((1200, 900))
        );
        assert_eq!(
            scale_logical_dims(16_384, 16_384, 96, (192, 192)),
            Some((8_192, 8_192))
        );
        assert_eq!(
            scale_logical_dims(8_192, 8_192, 192, (96, 96)),
            Some((16_384, 16_384))
        );
        assert_eq!(scale_logical_dims(1080, 564, 120, (120, 120)), None);
        assert_eq!(scale_logical_dims(1, 1, 96, (384, 384)), None);
        assert_eq!(scale_logical_dims(0, 100, 96, (120, 120)), None);
        assert_eq!(scale_logical_dims(100, 100, 0, (120, 120)), None);
        assert_eq!(scale_logical_dims(100, 100, 96, (0, 120)), None);
    }

    #[test]
    fn scale_logical_dims_rejects_overflowing_upscales() {
        // 20000x20000 at 150%/100% -> 30000x30000 (3.6 GB, exceeds i32::MAX and cap).
        assert_eq!(scale_logical_dims(20_000, 20_000, 144, (96, 96)), None);
        // 16384x16384 at 300%/100% -> 49152x49152 (overflows i32 pixels and u32 bytes).
        assert_eq!(scale_logical_dims(16_384, 16_384, 288, (96, 96)), None);
        // Just over the 1 GiB cap when upscaled 200%/100%.
        assert_eq!(scale_logical_dims(8_193, 8_192, 192, (96, 96)), None);
        // Pixel product overflows u32 even before scaling by 4 bytes/pixel.
        assert_eq!(scale_logical_dims(65_536, 65_537, 144, (96, 96)), None);
        assert_eq!(scale_logical_dims(65_536, 65_537, 96, (144, 144)), None);
        // Edge-level i32 overflow and extreme u32 DPI multiplier.
        assert_eq!(scale_logical_dims(i32::MAX, 575, 192, (96, 96)), None);
        assert_eq!(scale_logical_dims(i32::MAX, 1, u32::MAX, (1, 1)), None);
    }
}
