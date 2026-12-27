// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `get_desktop_state` — full-display vision screenshot (macOS).
//!
//! Vision-only desktop capture: grabs the ENTIRE main display and applies
//! `max_image_dimension` (call arg, then session override, then global config,
//! which defaults to 1366 px; pass `0` for full-size native pixels) so
//! desktop-scope pixel picks map back to the screen through the session's
//! recorded scale or `capture_id`, then reports the true screen size + backing
//! scale. No AX walk, no pid/window_id. This is the capture surface for actions
//! with a primary-display desktop target and screen-absolute coordinates.
//!
//! Mirrors `get_window_state.rs`'s vision ToolResult shape: a PNG or JPEG image
//! content part (or a written-out file path), a text summary line, and a
//! `structuredContent` object.

use crate::capture::CapturedDisplay;
use cua_driver_core::image_utils::ScreenshotEncoding;
use cua_driver_core::os_backend::DesktopImage;
use cua_driver_core::protocol::ToolResult;

struct EncodedDesktopImage {
    bytes: Vec<u8>,
    size: (u32, u32),
    original: (u32, u32),
}

/// Encode a captured desktop frame in a single pass, resizing it first when
/// `cap > 0` and an edge still exceeds `cap`: ScreenCaptureKit has already
/// scaled its frames, a fallback frame is native.
fn encode_desktop_image(
    display: CapturedDisplay,
    cap: u32,
    encoding: ScreenshotEncoding,
) -> anyhow::Result<EncodedDesktopImage> {
    let (bytes, width, height) = display.image.encode(cap, encoding)?;
    Ok(EncodedDesktopImage {
        bytes,
        size: (width, height),
        original: display.native_size,
    })
}

impl super::backend::Native {
    pub(super) fn capture_desktop(
        &self,
        session: Option<&str>,
        cap: Option<u32>,
        encoding: ScreenshotEncoding,
    ) -> Result<DesktopImage, ToolResult> {
        let cap = cap.unwrap_or_else(|| {
            self.state
                .session_config
                .effective_max_image_dimension(session, &self.state.config.read().unwrap())
        });
        let (width, height, scale) =
            main_screen_size().ok_or_else(|| ToolResult::error("No main display detected."))?;
        let screen = (
            u32::try_from(width)
                .map_err(|_| ToolResult::error("Desktop screen width is out of range."))?,
            u32::try_from(height)
                .map_err(|_| ToolResult::error("Desktop screen height is out of range."))?,
        );
        crate::input::order::FAST_CLICK.keep_distance();
        let (display, overlay) = crate::capture::screenshot_display_image_excluding_overlay(cap)
            .map_err(capture_failed)?;
        let EncodedDesktopImage {
            bytes,
            size,
            original,
        } = encode_desktop_image(display, cap, encoding).map_err(capture_failed)?;
        Ok(DesktopImage {
            bytes,
            encoding,
            size,
            original,
            screen,
            scale,
            overlay,
            extra: serde_json::json!({}),
            note: String::new(),
            windows: String::new(),
        })
    }
}

/// A display that stayed off is a typed `display_asleep` refusal; any other
/// capture failure is a plain error.
fn capture_failed(error: anyhow::Error) -> ToolResult {
    let message = format!("Desktop screenshot failed: {error}");
    if !error.is::<crate::display_awake::DisplayAsleep>() {
        return ToolResult::error(message);
    }
    ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused",
        "code": crate::display_awake::DISPLAY_ASLEEP,
        "refusal": { "code": crate::display_awake::DISPLAY_ASLEEP, "message": message }
    }))
}

pub(super) async fn display_metadata() -> ToolResult {
    match main_screen_size() {
        Some((w, h, scale)) => {
            // Matches Swift text format 1:1.
            ToolResult::text(format!("✅ Main display: {w}x{h} points @ {scale}x")).with_structured(
                serde_json::json!({
                    "width": w, "height": h, "scale_factor": scale,
                }),
            )
        }
        None => ToolResult::error("No main display detected."),
    }
}

pub(super) async fn pointer_metadata() -> ToolResult {
    match tokio::task::spawn_blocking(super::cursor_tools::pointer_location).await {
        Ok(Some((x, y))) => {
            let (x, y) = (x as i64, y as i64);
            ToolResult::text(format!("Cursor at ({x}, {y})"))
                .with_structured(serde_json::json!({"x":x, "y":y}))
        }
        _ => ToolResult::error("Failed to get cursor position"),
    }
}

/// Returns `(width_points, height_points, backing_scale_factor)` from
/// CoreGraphics — safe to call from any thread (no AppKit main-thread requirement).
///
/// The previous NSScreen-based implementation required `MainThreadMarker::new()`
/// which always returns `None` on async tokio threads, causing the tool to
/// return an error even when a display is attached.
pub(crate) fn main_screen_size() -> Option<(i64, i64, f64)> {
    use core_graphics::display::{CGDisplayBounds, CGMainDisplayID};

    // SAFETY: CGMainDisplayID / CGDisplayBounds are thread-safe CG APIs.
    let display_id = unsafe { CGMainDisplayID() };
    if display_id == 0 {
        return None;
    }
    let bounds = unsafe { CGDisplayBounds(display_id) };
    let w = bounds.size.width as i64;
    let h = bounds.size.height as i64;
    if w == 0 || h == 0 {
        return None;
    }

    let scale = get_backing_scale(display_id);
    Some((w, h, scale))
}

/// Return the current display mode's backing-pixel to point ratio.
pub(crate) fn get_backing_scale(display_id: u32) -> f64 {
    use core_graphics::display::CGDisplay;

    let Some(mode) = CGDisplay::new(display_id).display_mode() else {
        return 1.0;
    };
    backing_scale_from_widths(mode.width(), mode.pixel_width())
}

fn backing_scale_from_widths(point_width: u64, pixel_width: u64) -> f64 {
    if point_width == 0 || pixel_width == 0 {
        return 1.0;
    }
    let ratio = pixel_width as f64 / point_width as f64;
    // Round to nearest 0.5 to avoid floating point noise.
    (ratio * 2.0).round() / 2.0
}

#[cfg(test)]
mod display_scale_tests {
    use super::*;
    use core_graphics::display::CGDisplay;

    #[test]
    #[ignore = "requires an attached macOS display; run explicitly on a native Retina host"]
    fn main_display_scale_matches_current_mode() {
        let display = CGDisplay::main();
        let mode = display
            .display_mode()
            .expect("main display should expose its current mode");
        let point_width = mode.width();
        let pixel_width = mode.pixel_width();
        assert!(point_width > 0, "display mode should have a point width");
        assert!(pixel_width > 0, "display mode should have a pixel width");
        assert!(
            pixel_width > point_width,
            "native Retina validation requires more backing pixels than points; got {pixel_width}px for {point_width}pt"
        );

        let expected = ((pixel_width as f64 / point_width as f64) * 2.0).round() / 2.0;
        let actual = get_backing_scale(display.id);

        assert_eq!(
            actual, expected,
            "backing scale should use the current mode's pixel and point widths"
        );
    }

    #[test]
    fn display_mode_widths_preserve_rounding_and_fallbacks() {
        assert_eq!(backing_scale_from_widths(1920, 3840), 2.0);
        assert_eq!(backing_scale_from_widths(1920, 2880), 1.5);
        assert_eq!(backing_scale_from_widths(0, 3840), 1.0);
        assert_eq!(backing_scale_from_widths(1920, 0), 1.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schema_has_no_pid_or_window_id_and_is_read_only() {
        let d = cua_driver_core::os_backend::Operation::Desktop
            .definition(cua_driver_contract::Platform::Macos);
        assert!(d.read_only, "get_desktop_state must be read_only");
        assert!(!d.destructive);
        assert!(!d.idempotent);
        assert!(!d.open_world);

        let props = d.input_schema["properties"].as_object().unwrap();
        assert!(!props.contains_key("pid"), "must not accept pid");
        assert!(
            !props.contains_key("window_id"),
            "must not accept window_id"
        );
        assert!(props.contains_key("session"));
        assert!(props.contains_key("screenshot_out_file"));
        assert_eq!(
            d.input_schema["additionalProperties"],
            serde_json::json!(false)
        );
    }

    #[test]
    fn a_display_that_stays_off_is_a_typed_refusal() {
        let refused = capture_failed(anyhow::Error::from(crate::display_awake::DisplayAsleep));
        assert_eq!(refused.is_error, Some(true));
        let structured = refused.structured_content.unwrap();
        assert_eq!(structured["status"], "refused");
        assert_eq!(structured["code"], "display_asleep");
        assert_eq!(structured["refusal"]["code"], "display_asleep");
        let message = structured["refusal"]["message"].as_str().unwrap();
        assert!(message.starts_with("Desktop screenshot failed: display_asleep: "));

        let failed = capture_failed(anyhow::anyhow!("SCShareableContent::get failed"));
        assert_eq!(failed.is_error, Some(true));
        assert!(failed.structured_content.is_none());
    }

    /// A frame ScreenCaptureKit already scaled is encoded as it is, and still
    /// reports the display's full size, whichever encoding is asked for.
    #[test]
    fn a_gpu_scaled_frame_keeps_the_display_size_in_both_encodings() {
        use cua_driver_core::image_utils::{capped_dimensions, CapturedImage, RgbaFrame};
        const NATIVE: (u32, u32) = (302, 196);
        const CAP: u32 = 136;
        let (width, height) = capped_dimensions(NATIVE.0, NATIVE.1, CAP);
        let rgba = vec![0x5a; (width * height * 4) as usize];
        for (encoding, magic) in [
            (ScreenshotEncoding::Png, &b"\x89PNG"[..]),
            (
                ScreenshotEncoding::Jpeg { quality: 85 },
                &b"\xff\xd8\xff"[..],
            ),
        ] {
            let display = CapturedDisplay {
                image: CapturedImage::Rgba(RgbaFrame {
                    width,
                    height,
                    rgba: rgba.clone(),
                }),
                native_size: NATIVE,
            };
            let encoded = encode_desktop_image(display, CAP, encoding).expect("encode");
            assert_eq!(encoded.size, (width, height));
            assert_eq!(encoded.original, NATIVE);
            assert!(encoded.bytes.starts_with(magic));
        }
    }

    #[test]
    fn single_pass_encode_preserves_dimensions_scaling_and_png_format() {
        use cua_driver_core::image_utils::{CapturedImage, RgbaFrame};

        // A capture that nothing scaled before the encoder.
        let encode_desktop_image = |image: CapturedImage, cap: u32| {
            let native_size = image.dimensions()?;
            let display = CapturedDisplay { image, native_size };
            encode_desktop_image(display, cap, ScreenshotEncoding::Png)
        };

        const PNG_MAGIC: &[u8; 8] = b"\x89PNG\r\n\x1a\n";

        let make_frame = |width: u32, height: u32| {
            let mut rgba = Vec::with_capacity((width * height * 4) as usize);
            for y in 0..height {
                for x in 0..width {
                    rgba.extend_from_slice(&[
                        ((x * 7 + y) & 0xff) as u8,
                        ((y * 11 + 3) & 0xff) as u8,
                        ((x ^ y) & 0xff) as u8,
                        255,
                    ]);
                }
            }
            RgbaFrame {
                width,
                height,
                rgba,
            }
        };

        let legacy_encode = |raw: CapturedImage, cap: u32| {
            let mut png = raw.into_png().expect("legacy into_png");
            let original = crate::capture::png_dimensions(&png).expect("legacy original dims");
            let size = if cap > 0 && original.0.max(original.1) > cap {
                png = crate::capture::resize_png_if_needed(&png, cap).expect("legacy resize");
                crate::capture::png_dimensions(&png).expect("legacy resized dims")
            } else {
                original
            };
            (png, size, original)
        };

        let cases = [
            (64, 32, 0),
            (64, 32, 64),
            (64, 32, 128),
            (64, 32, 16),
            (24, 48, 12),
            (100, 57, 33),
        ];

        for (width, height, cap) in cases {
            let frame = make_frame(width, height);
            let raw_rgba = CapturedImage::Rgba(frame.clone());
            let encoded =
                encode_desktop_image(raw_rgba.clone(), cap).expect("rgba single-pass encode");
            let (expected_png, expected_size, expected_original) = legacy_encode(raw_rgba, cap);

            assert!(
                encoded.bytes.starts_with(PNG_MAGIC),
                "output must be valid PNG"
            );
            assert_eq!(encoded.original, (width, height));
            assert_eq!(encoded.original, expected_original);
            assert_eq!(encoded.size, expected_size);
            assert_eq!(
                crate::capture::png_dimensions(&encoded.bytes).expect("ihdr dimensions"),
                encoded.size
            );
            assert_eq!(encoded.bytes, expected_png);

            // Fallback PNG input preserves exact bytes/dimensions too.
            let initial_png = CapturedImage::Rgba(frame).into_png().expect("seed png");
            let raw_png = CapturedImage::Png(initial_png.clone());
            let from_png = encode_desktop_image(raw_png, cap).expect("png fallback encode");
            assert!(from_png.bytes.starts_with(PNG_MAGIC));
            assert_eq!(from_png.original, expected_original);
            assert_eq!(from_png.size, expected_size);
            if cap == 0 || width.max(height) <= cap {
                assert_eq!(from_png.bytes, initial_png);
            } else {
                assert_eq!(from_png.bytes, expected_png);
            }
        }

        let bad_rgba = CapturedImage::Rgba(RgbaFrame {
            width: 4,
            height: 4,
            rgba: vec![0; 3],
        });
        assert!(encode_desktop_image(bad_rgba, 1366).is_err());
        assert!(encode_desktop_image(CapturedImage::Png(b"not-a-png".to_vec()), 1366).is_err());
    }
}
