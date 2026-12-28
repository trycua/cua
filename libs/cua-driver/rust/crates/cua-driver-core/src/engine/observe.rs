// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Capture and observation have different lifetimes. A preview must never
//! publish a screenshot transform or replace an actionable tree revision.

pub(crate) mod place;
pub(crate) mod window;
pub(crate) use window::Walked;

use crate::{
    capture_runtime::CaptureTarget,
    command::Call,
    desktop_state::spawn_blocking,
    driver::Outcome,
    image_utils::ScreenshotEncoding,
    os::{DesktopDetail, Os, RawDesktop, Refusal, RefusalCode},
    protocol::{Content, ToolResult},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_contract::{AgentOverlayCapture, DesktopMetadata, Platform};
use serde_json::Value;

/// `~/` is the home directory in the environments that name one.
pub(crate) fn output_path(path: String) -> String {
    let relative = path.strip_prefix("~/");
    match relative.zip(std::env::var("HOME").ok()) {
        Some((relative, home)) => format!("{home}/{relative}"),
        None => path,
    }
}

/// An image part with the MIME type of its encoding.
fn image_content(bytes: &[u8], encoding: ScreenshotEncoding) -> Content {
    let data = STANDARD.encode(bytes);
    match encoding {
        ScreenshotEncoding::Png => Content::image_png(data),
        ScreenshotEncoding::Jpeg { .. } => Content::image_jpeg(data),
    }
}

/// Register the PNG a caller receives, so that an action can name it. `None`
/// where nothing keeps captures.
fn register<B: Os>(
    os: &B,
    session: Option<&str>,
    target: CaptureTarget,
    png: Vec<u8>,
    encoded: (u32, u32),
    native: (u32, u32),
    region: Option<crate::region::Region>,
) -> Result<Option<String>, Refusal> {
    let Some(captures) = os.captures() else {
        return Ok(None);
    };
    let id = captures.register_region(session, target, png, encoded, native, region);
    id.map(Some)
        .map_err(|error| Refusal::new(RefusalCode::CaptureUnavailable, error.to_string()))
}

pub(crate) fn response(content: Vec<Content>, structured: Value) -> ToolResult {
    ToolResult {
        content,
        is_error: None,
        structured_content: Some(structured),
        action_record: None,
    }
}

/// A desktop image as delivered. Encoded pixels, original capture pixels and
/// desktop input units are independent on scaled displays.
pub(crate) struct DesktopImage {
    pub region: Option<crate::region::Region>,
    bytes: Vec<u8>,
    pub encoding: ScreenshotEncoding,
    pub size: (u32, u32),
    pub original: (u32, u32),
    pub screen: (u32, u32),
    pub scale: f64,
    pub overlay: AgentOverlayCapture,
    pub detail: DesktopDetail,
}

impl DesktopImage {
    fn encode(
        raw: RawDesktop,
        cap: u32,
        encoding: ScreenshotEncoding,
        crop: Option<crate::region::Crop>,
        pixels_of_capture: bool,
    ) -> Result<Self, Refusal> {
        let RawDesktop {
            capture,
            screen,
            scale,
            overlay,
            detail,
        } = raw;
        let native = if pixels_of_capture {
            capture.native
        } else {
            screen
        };
        let (image, original, density, region) = if let Some(crop) = crop {
            let full = capture.image.dimensions()?;
            let density = match &detail {
                DesktopDetail::Session { .. } => capture.image.density(native)?,
                DesktopDetail::Display => 1.,
            };
            let (image, region) = crop.apply(capture.image, native)?;
            (image, full, density, Some(region))
        } else {
            let (image, original, density) = match &detail {
                DesktopDetail::Display => (capture.image, capture.native, 1.0),
                DesktopDetail::Session { .. } => {
                    let (image, density) = capture.image.fit(screen)?;
                    (image, screen, density)
                }
            };
            (image, original, density, None)
        };
        let (bytes, width, height) = image.encode(cap, encoding)?;
        Ok(Self {
            region,
            bytes,
            encoding,
            size: (width, height),
            original,
            screen,
            scale: scale.unwrap_or(density),
            overlay,
            detail,
        })
    }
}

/// Capture the desktop and encode it once, scaled to the call's own limit, or
/// else to the one the session is set to.
fn capture_desktop<B: Os>(
    os: &B,
    session: Option<&str>,
    cap: Option<u32>,
    encoding: ScreenshotEncoding,
    crop: Option<crate::region::Crop>,
) -> Result<DesktopImage, Refusal> {
    let cap = cap.unwrap_or_else(|| os.desktop_image_cap(session));
    let raw = os.capture_display(if crop.is_some() { 0 } else { cap })?;
    DesktopImage::encode(
        raw,
        cap,
        encoding,
        crop,
        os.capabilities().desktop_pixels_of_capture,
    )
}

pub struct DesktopObservation {
    pub platform: Platform,
    pub(crate) image: DesktopImage,
    pub(crate) shown: Option<Content>,
    pub file: Option<String>,
    pub capture_id: Option<String>,
    pub display_only: bool,
}

pub struct DesktopRead {
    pub(crate) crop: Option<crate::region::Crop>,
    pub(crate) call: Call,
    pub(crate) display_only: bool,
    pub(crate) encoding: Result<ScreenshotEncoding, ToolResult>,
    pub(crate) input: cua_driver_contract::GetDesktopStateInput,
}
pub(crate) async fn desktop<B: Os>(os: &B, read: DesktopRead) -> Result<Outcome, ToolResult> {
    let DesktopRead {
        crop,
        input,
        encoding,
        call,
        display_only,
    } = read;
    let observation_only = display_only;
    match input.metadata_only {
        Some(DesktopMetadata::Display) => {
            let os = os.clone();
            let read = spawn_blocking(move || os.display()).await;
            return Ok(Outcome::Display(read.map_err(Refusal::task)??));
        }
        Some(DesktopMetadata::Pointer) => {
            let os = os.clone();
            let read = spawn_blocking(move || os.pointer()).await;
            let pointer = read.map_err(Refusal::task)??;
            return Ok(Outcome::Pointer(pointer));
        }
        None => {}
    }
    let encoding = encoding?;
    let file = input.screenshot_out_file.map(output_path);
    let os = os.clone();
    spawn_blocking(move || {
        let image = capture_desktop(
            &os,
            call.session(),
            input.max_image_dimension,
            encoding,
            crop,
        )?;
        let region = image.region;
        os.admit_capture().map_err(Refusal::from)?;
        let response = desktop_response(
            B::PLATFORM,
            os.capabilities().desktop_pixels_of_capture,
            image,
            file,
            observation_only,
            |png, encoded, native| {
                let target = CaptureTarget::PrimaryDesktop;
                register(&os, call.session(), target, png, encoded, native, region)
            },
        )?;
        Ok(Outcome::Desktop(Box::new(response)))
    })
    .await
    .map_err(|e| ToolResult::error(format!("Desktop screenshot task error: {e}")))?
}

/// Deliver a desktop capture. `publish` registers it for `capture_id` actions
/// and takes the exact PNG the caller receives, so a JPEG or an
/// observation-only read skips it.
fn desktop_response(
    platform: Platform,
    pixels_of_capture: bool,
    mut image: DesktopImage,
    file: Option<String>,
    observation_only: bool,
    publish: impl FnOnce(Vec<u8>, (u32, u32), (u32, u32)) -> Result<Option<String>, Refusal>,
) -> Result<DesktopObservation, Refusal> {
    let bytes = std::mem::take(&mut image.bytes);
    let shown = match &file {
        Some(path) => {
            std::fs::write(path, &bytes)
                .map_err(|e| Refusal::failed(format!("Desktop screenshot failed: {e}")))?;
            None
        }
        None => Some(image_content(&bytes, image.encoding)),
    };
    let native = if pixels_of_capture {
        image.original
    } else {
        image.screen
    };
    let capture_id = if image.encoding == ScreenshotEncoding::Png && !observation_only {
        publish(bytes, image.size, native)?
    } else {
        None
    };
    Ok(DesktopObservation {
        platform,
        image,
        shown,
        file,
        capture_id,
        display_only: observation_only,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_utils::CapturedImage;
    use crate::os::{Distorted, RawCapture};
    use crate::wire::decode::screenshot_encoding;
    use serde_json::json;

    fn desktop_image(encoding: ScreenshotEncoding) -> DesktopImage {
        let pixels = crate::image_utils::RgbaFrame {
            width: 8,
            height: 4,
            rgba: vec![0x5a; 8 * 4 * 4],
        };
        let (bytes, w, h) = crate::image_utils::CapturedImage::Rgba(pixels)
            .encode(4, encoding)
            .unwrap();
        DesktopImage {
            region: None,
            bytes,
            encoding,
            size: (w, h),
            original: (8, 4),
            screen: (8, 4),
            scale: 1.0,
            overlay: AgentOverlayCapture::not_present(),
            detail: DesktopDetail::Display,
        }
    }

    #[test]
    fn a_desktop_capture_reports_its_encoding_and_publishes_only_an_actionable_png() {
        const JPEG: ScreenshotEncoding = ScreenshotEncoding::Jpeg { quality: 80 };
        for platform in [Platform::Linux, Platform::Windows, Platform::Macos] {
            for (encoding, observation_only, magic, mime) in [
                (ScreenshotEncoding::Png, false, &b"\x89PNG"[..], "image/png"),
                (ScreenshotEncoding::Png, true, &b"\x89PNG"[..], "image/png"),
                (JPEG, false, &b"\xff\xd8\xff"[..], "image/jpeg"),
                (JPEG, true, &b"\xff\xd8\xff"[..], "image/jpeg"),
            ] {
                let image = desktop_image(encoding);
                let expected = image.bytes.clone();
                let mut published = None;
                let result = desktop_response(
                    platform,
                    false,
                    image,
                    None,
                    observation_only,
                    |png, _, _| {
                        published = Some(png);
                        Ok(Some("capture".into()))
                    },
                )
                .unwrap();
                let result = crate::wire::desktop_image(result);
                let actionable = encoding == ScreenshotEncoding::Png && !observation_only;
                assert_eq!(published, actionable.then(|| expected.clone()));

                let wire = serde_json::to_value(&result.content[0]).unwrap();
                assert_eq!(wire["mimeType"], mime);
                let delivered = STANDARD.decode(wire["data"].as_str().unwrap()).unwrap();
                assert!(delivered.starts_with(magic));
                assert_eq!(delivered, expected);

                let data = result.structured_content.unwrap();
                assert_eq!(data["screenshot_mime_type"], mime);
                assert_eq!(data.get("capture_id").is_some(), actionable);
                assert_eq!(data["screenshot_width"], 4);
                assert_eq!(data["screenshot_original_width"], 8);
                assert_eq!(data["screenshot_original_height"], 4);
            }
        }
    }

    fn raw_desktop(size: (u32, u32), screen: (u32, u32), detail: DesktopDetail) -> RawDesktop {
        let pixels = [20, 60, 80, 255].repeat((size.0 * size.1) as usize);
        RawDesktop {
            capture: RawCapture {
                image: CapturedImage::Rgba(crate::image_utils::RgbaFrame {
                    width: size.0,
                    height: size.1,
                    rgba: pixels,
                }),
                native: (302, 196),
            },
            screen,
            scale: matches!(detail, DesktopDetail::Display).then_some(2.0),
            overlay: AgentOverlayCapture::not_present(),
            detail,
        }
    }

    fn session() -> DesktopDetail {
        DesktopDetail::Session {
            windows: Vec::new(),
            distorted: None,
            legacy_windows_only: false,
        }
    }

    /// The OS already scaled the frame, so it is encoded as it is and still
    /// reports the display's full size.
    #[test]
    fn a_display_keeps_its_own_size_beside_the_delivered_one() {
        for encoding in [
            ScreenshotEncoding::Png,
            ScreenshotEncoding::Jpeg { quality: 85 },
        ] {
            let raw = raw_desktop((136, 88), (151, 98), DesktopDetail::Display);
            let image = DesktopImage::encode(raw, 136, encoding, None, false).unwrap();
            assert_eq!((image.size, image.original), ((136, 88), (302, 196)));
            assert_eq!((image.screen, image.scale), ((151, 98), 2.0));
        }
    }

    #[test]
    fn a_session_capture_is_fitted_to_the_action_frame_before_the_cap() {
        let raw = raw_desktop((80, 60), (40, 30), session());
        let image = DesktopImage::encode(raw, 20, ScreenshotEncoding::Png, None, false).unwrap();
        assert_eq!((image.size, image.original), ((20, 15), (40, 30)));
        assert_eq!(image.scale, 2.0, "how much denser the capture was");
        let shown = CapturedImage::Png(image.bytes).into_rgba().unwrap();
        assert_eq!(shown.rgba[..4], [20, 60, 80, 255]);

        let skewed = raw_desktop((320, 200), (160, 120), session());
        let error = DesktopImage::encode(skewed, 0, ScreenshotEncoding::Png, None, false).err();
        let error = error.expect("a skewed capture would misplace every point");
        assert!(error.to_string().contains("cannot be mapped uniformly"));
    }

    #[test]
    fn a_partial_or_distorted_session_capture_says_so() {
        let mut image = desktop_image(ScreenshotEncoding::Png);
        image.detail = DesktopDetail::Session {
            windows: Vec::new(),
            distorted: Some(Distorted {
                outputs: vec!["DP-1".into()],
                by: "KWin 6.1".into(),
            }),
            legacy_windows_only: true,
        };
        let result = desktop_response(Platform::Linux, false, image, None, true, |_, _, _| {
            Ok(None)
        })
        .unwrap();
        let result = crate::wire::desktop_image(result);
        let data = result.structured_content.unwrap();
        assert_eq!(data["capture_coverage"], "x11_windows_only");
        assert_eq!(data["distorted_outputs"], json!(["DP-1"]));
        let Some(Content::Text { text, .. }) = result.content.last() else {
            panic!("a summary follows the image");
        };
        assert!(
            text.contains("KWin 6.1 captures rotated output DP-1 distorted"),
            "{text}"
        );
        assert!(text.contains("native Wayland windows are missing"));
        assert!(text.contains("Visible windows: none"));
    }

    #[test]
    fn a_jpeg_desktop_capture_written_to_a_file_is_a_jpeg() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("desktop.jpg");
        let image = desktop_image(ScreenshotEncoding::Jpeg { quality: 80 });
        let expected = image.bytes.clone();
        let file = path.to_string_lossy().into_owned();
        let result = desktop_response(
            Platform::Macos,
            false,
            image,
            Some(file.clone()),
            false,
            |_, _, _| panic!("a JPEG is never published"),
        )
        .unwrap();
        let result = crate::wire::desktop_image(result);
        assert_eq!(std::fs::read(&path).unwrap(), expected);
        assert!(matches!(result.content.as_slice(), [Content::Text { .. }]));
        let data = result.structured_content.unwrap();
        assert_eq!(data["screenshot_file_path"], file);
        assert_eq!(data["screenshot_mime_type"], "image/jpeg");
    }

    #[test]
    fn screenshot_options_are_parsed_alike_for_desktop_and_window_reads() {
        for tool in ["get_desktop_state", "get_window_state"] {
            let parse = |args: Value| screenshot_encoding(tool, &args);
            assert_eq!(parse(json!({})).unwrap(), ScreenshotEncoding::Png);
            assert_eq!(
                parse(json!({"screenshot_format": "jpeg", "screenshot_quality": 60})).unwrap(),
                ScreenshotEncoding::Jpeg { quality: 60 }
            );
            for bad in [
                json!({"screenshot_format": "webp"}),
                json!({"screenshot_quality": 60}),
                json!({"screenshot_format": "jpeg", "screenshot_quality": 96}),
            ] {
                let refusal = parse(bad).unwrap_err().structured_content.unwrap();
                assert_eq!(refusal["code"], "invalid_arguments");
                assert_eq!(refusal["tool"], tool);
            }
        }
    }
}
