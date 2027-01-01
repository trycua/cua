// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reading a `CGImage` of any layout as RGBA8.

use super::RgbaFrame;
use foreign_types::ForeignType;
use std::ffi::c_void;

/// Hard ceiling on capture dimensions to avoid unbounded allocations.
pub(super) const MAX_DIM: u32 = 16384;

fn checked_dim(value: usize, side: &str) -> anyhow::Result<u32> {
    u32::try_from(value)
        .ok()
        .filter(|dim| (1..=MAX_DIM).contains(dim))
        .ok_or_else(|| anyhow::anyhow!("CGImage {side} {value} out of allowed range 1..={MAX_DIM}"))
}

/// A ScreenCaptureKit image.
pub(super) fn of_sck(
    image: &screencapturekit::screenshot_manager::CGImage,
) -> anyhow::Result<RgbaFrame> {
    // SAFETY: the image is alive for the call.
    unsafe { premultiplied(image.as_ptr(), (image.width(), image.height())) }
}

/// A SkyLight image, with straight alpha. A fully transparent one is what
/// WindowServer hands back for a window with no backing store.
pub(super) fn of_window_server(image: &core_graphics::image::CGImage) -> anyhow::Result<RgbaFrame> {
    let size = (image.width(), image.height());
    // SAFETY: the image is alive for the call.
    let mut frame = unsafe { premultiplied(image.as_ptr().cast(), size)? };
    if !unpremultiply(&mut frame.pixels) {
        anyhow::bail!("the image is fully transparent (no window content)");
    }
    Ok(frame)
}

pub(super) fn is_transparent(frame: &RgbaFrame) -> bool {
    frame.pixels.chunks_exact(4).all(|pixel| pixel[3] == 0)
}

#[repr(C)]
struct VImageBuffer {
    data: *mut c_void,
    height: std::ffi::c_ulong,
    width: std::ffi::c_ulong,
    row_bytes: usize,
}

#[repr(C)]
struct VImageCgImageFormat {
    bits_per_component: u32,
    bits_per_pixel: u32,
    color_space: *const c_void,
    bitmap_info: u32,
    version: u32,
    decode: *const f64,
    rendering_intent: i32,
}

const KV_IMAGE_NO_ALLOCATE: u32 = 512;

#[link(name = "Accelerate", kind = "framework")]
extern "C" {
    fn vImageBuffer_InitWithCGImage(
        buffer: *mut VImageBuffer,
        format: *mut VImageCgImageFormat,
        background_color: *const f64,
        image: *const c_void,
        flags: u32,
    ) -> isize;
}

/// Convert a `CGImageRef` to tightly packed premultiplied RGBA8 in device
/// RGB, through vImage.
///
/// Drawing the image into a bitmap context yields the same bytes, but
/// CoreGraphics then keeps its own copy of the pixels in a cache it expects
/// to be purgeable. On Apple silicon the allocator can place that copy in a
/// block the process freed earlier, which cannot be made purgeable, so every
/// large capture stays resident until the system runs short of memory.
///
/// # Safety
/// `image` is a live `CGImageRef` of this `size`.
unsafe fn premultiplied(image: *const c_void, size: (usize, usize)) -> anyhow::Result<RgbaFrame> {
    use core_graphics::{base::kCGImageAlphaPremultipliedLast, color_space::CGColorSpace};

    let (width, height) = (
        checked_dim(size.0, "width")?,
        checked_dim(size.1, "height")?,
    );
    let row_bytes = size.0 * 4;
    let mut rgba = vec![0u8; row_bytes * size.1];
    let color_space = CGColorSpace::create_device_rgb();
    let mut format = VImageCgImageFormat {
        bits_per_component: 8,
        bits_per_pixel: 32,
        color_space: color_space.as_ptr().cast(),
        bitmap_info: kCGImageAlphaPremultipliedLast,
        version: 0,
        decode: std::ptr::null(),
        rendering_intent: 0,
    };
    let mut buffer = VImageBuffer {
        data: rgba.as_mut_ptr().cast(),
        height: height.into(),
        width: width.into(),
        row_bytes,
    };
    // SAFETY: `buffer` describes `rgba` exactly, and `KV_IMAGE_NO_ALLOCATE`
    // makes vImage write into it. `color_space` outlives the call.
    let status = unsafe {
        vImageBuffer_InitWithCGImage(
            &mut buffer,
            &mut format,
            std::ptr::null(),
            image,
            KV_IMAGE_NO_ALLOCATE,
        )
    };
    anyhow::ensure!(
        status == 0,
        "vImageBuffer_InitWithCGImage failed with status {status}"
    );
    Ok(RgbaFrame {
        width,
        height,
        format: Default::default(),
        pixels: rgba,
    })
}

/// Convert premultiplied RGBA8 to straight alpha in place. Returns whether
/// any pixel is visible (alpha > 0).
fn unpremultiply(rgba: &mut [u8]) -> bool {
    /// Pixels tested together for being opaque, as nearly all of a window is.
    const RUN: usize = 16;

    let mut visible = false;
    for run in rgba.as_chunks_mut::<4>().0.chunks_mut(RUN) {
        // Whole pixels, not their alpha bytes: that compiles to vector code.
        let all = run
            .iter()
            .fold(u32::MAX, |all, pixel| all & u32::from_ne_bytes(*pixel));
        if all.to_ne_bytes()[3] == 255 {
            visible = true;
            continue;
        }
        for pixel in run {
            let alpha = u16::from(pixel[3]);
            if alpha == 0 {
                continue;
            }
            visible = true;
            if alpha < 255 {
                for channel in &mut pixel[..3] {
                    *channel = ((u16::from(*channel) * 255 + alpha / 2) / alpha).min(255) as u8;
                }
            }
        }
    }
    visible
}

#[cfg(test)]
mod tests {
    use super::*;
    use core_graphics::{
        base::{kCGBitmapByteOrder32Big, kCGImageAlphaPremultipliedLast},
        color_space::CGColorSpace,
        context::CGContext,
        image::CGImage,
    };

    fn image(pixel: [u8; 4]) -> CGImage {
        let info = kCGImageAlphaPremultipliedLast | kCGBitmapByteOrder32Big;
        let rgb = CGColorSpace::create_device_rgb();
        let mut ctx = CGContext::create_bitmap_context(None, 3, 2, 8, 12, &rgb, info);
        ctx.data().copy_from_slice(&pixel.repeat(6));
        ctx.create_image().unwrap()
    }

    #[test]
    fn an_image_is_read_with_straight_alpha_and_a_blank_one_is_refused() {
        let frame = of_window_server(&image([64, 32, 0, 128])).unwrap();
        assert_eq!((frame.width, frame.height), (3, 2));
        assert_eq!(frame.pixels, [128u8, 64, 0, 128].repeat(6));
        assert!(!is_transparent(&frame));

        let blank = of_window_server(&image([0; 4])).unwrap_err();
        assert!(blank.to_string().contains("fully transparent"), "{blank}");
    }

    #[test]
    fn alpha_is_divided_out_of_every_pixel_whatever_surrounds_it() {
        let straight = |[r, g, b, a]: [u8; 4]| {
            let divide = |channel: u8| match u32::from(a) {
                0 => channel,
                alpha => ((u32::from(channel) * 255 + alpha / 2) / alpha).min(255) as u8,
            };
            [divide(r), divide(g), divide(b), a]
        };
        // Every channel and alpha value, each at every place among opaque pixels.
        for opaque_before in 0..17 {
            let mut pixels = Vec::new();
            for alpha in 0..=255 {
                for channel in 0..=255u8 {
                    pixels.extend(vec![[9, 8, 7, 255]; opaque_before]);
                    pixels.push([channel, 255 - channel, channel / 2, alpha]);
                }
            }
            let expected: Vec<[u8; 4]> = pixels.iter().copied().map(straight).collect();
            let mut actual = pixels.concat();
            assert!(unpremultiply(&mut actual));
            assert!(actual == expected.concat(), "{opaque_before} opaque before");
        }

        // One visible pixel is found wherever it is, and none is not.
        assert!(!unpremultiply(&mut [0; 37 * 4]));
        for at in 0..37 {
            let mut pixels = [0; 37 * 4];
            pixels[at * 4 + 3] = 1;
            assert!(unpremultiply(&mut pixels), "pixel {at}");
        }
    }
}
