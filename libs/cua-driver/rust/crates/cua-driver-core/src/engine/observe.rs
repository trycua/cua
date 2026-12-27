// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Capture and observation have different lifetimes. A preview must never
//! publish a screenshot transform or replace an actionable tree revision.

mod place;
pub(crate) mod window;
pub(crate) use window::Walked;

use crate::{
    call::Call,
    capture_runtime::CaptureTarget,
    desktop_state::spawn_blocking,
    image_utils::ScreenshotEncoding,
    os_backend::{DesktopDetail, OsBackend, RawDesktop, Refusal},
    protocol::{Content, ToolResult},
    tool_args::desktop_state_input,
    window_state_view,
    wire::{self, append_overlay_note},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_contract::{AgentOverlayCapture, DesktopMetadata, Platform};
use serde_json::{json, Value};

fn output_path(platform: Platform, path: String) -> String {
    if platform != Platform::Windows {
        if let Some(relative) = path.strip_prefix("~/") {
            return format!("{}/{relative}", std::env::var("HOME").unwrap_or_default());
        }
    }
    path
}

/// Read `screenshot_format` and `screenshot_quality`.
fn screenshot_encoding(tool: &str, args: &Value) -> Result<ScreenshotEncoding, ToolResult> {
    ScreenshotEncoding::from_args(
        "screenshot_format",
        args.get("screenshot_format"),
        "screenshot_quality",
        args.get("screenshot_quality"),
    )
    .map_err(|detail| {
        ToolResult::error(format!("{tool}: {detail}")).with_structured(json!({
            "code": "invalid_arguments", "tool": tool, "detail": detail,
        }))
    })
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
fn register<B: OsBackend>(
    os: &B,
    session: Option<&str>,
    target: CaptureTarget,
    png: Vec<u8>,
    encoded: (u32, u32),
    native: (u32, u32),
) -> Result<Option<String>, Refusal> {
    let Some(captures) = os.captures() else {
        return Ok(None);
    };
    let id = captures.register(session, target, png, encoded, native);
    id.map(Some).map_err(|error| {
        Refusal::other(
            "capture_publication_failed",
            format!("The screenshot could not be registered for capture_id actions: {error}"),
            json!({"effect": "refused"}),
        )
    })
}

fn response(content: Vec<Content>, structured: Value) -> ToolResult {
    ToolResult {
        content,
        is_error: None,
        structured_content: Some(structured),
        action_record: None,
    }
}

/// A desktop image as delivered. Encoded pixels, original capture pixels and
/// desktop input units are independent on scaled displays.
struct DesktopImage {
    bytes: Vec<u8>,
    encoding: ScreenshotEncoding,
    size: (u32, u32),
    original: (u32, u32),
    screen: (u32, u32),
    scale: f64,
    overlay: AgentOverlayCapture,
    detail: DesktopDetail,
}

impl DesktopImage {
    fn encode(raw: RawDesktop, cap: u32, encoding: ScreenshotEncoding) -> anyhow::Result<Self> {
        let RawDesktop {
            capture,
            screen,
            scale,
            overlay,
            detail,
        } = raw;
        let (image, original, density) = match &detail {
            DesktopDetail::Display => (capture.image, capture.native, 1.0),
            DesktopDetail::Session { .. } => {
                let (image, density) = capture.image.fit(screen)?;
                (image, screen, density)
            }
        };
        let (bytes, width, height) = image.encode(cap, encoding)?;
        Ok(Self {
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
fn capture_desktop<B: OsBackend>(
    os: &B,
    session: Option<&str>,
    cap: Option<u32>,
    encoding: ScreenshotEncoding,
) -> Result<DesktopImage, Refusal> {
    let failed = |error: &dyn std::fmt::Display| match B::PLATFORM {
        Platform::Linux => format!("Capture error: {error}"),
        _ => format!("Desktop screenshot failed: {error}"),
    };
    let cap = cap.unwrap_or_else(|| os.desktop_image_cap(session));
    let raw = os.capture_display(cap).map_err(|refusal| match refusal {
        Refusal::Failed(error) => Refusal::failed(failed(&error)),
        Refusal::DisplayAsleep(why) => Refusal::DisplayAsleep(failed(&why)),
        refusal => refusal,
    })?;
    DesktopImage::encode(raw, cap, encoding).map_err(|error| Refusal::failed(failed(&error)))
}

/// `frame_note` on a display-only desktop response.
const DESKTOP_DISPLAY_ONLY_FRAME_NOTE: &str = "Display-only preview; not registered for input actions. Obtain a normal get_desktop_state screenshot before acting.";

pub(crate) async fn desktop<B: OsBackend>(os: &B, args: Value) -> Result<ToolResult, ToolResult> {
    let call = Call::parse(&args);
    let display_only = args["display_only"] == true;
    let observation_only = display_only || args["_observation_only"] == true;
    let encoding = screenshot_encoding("get_desktop_state", &args);
    let input = desktop_state_input(args)?;
    match input.metadata_only {
        Some(DesktopMetadata::Display) => {
            let os = os.clone();
            let read = spawn_blocking(move || os.display()).await;
            return Ok(wire::display(read.map_err(Refusal::task)??));
        }
        Some(DesktopMetadata::Pointer) => {
            let os = os.clone();
            let read = spawn_blocking(move || os.pointer()).await;
            let pointer = read.map_err(Refusal::task)??;
            return Ok(wire::pointer(B::PLATFORM, pointer));
        }
        None => {}
    }
    let encoding = encoding?;
    let file = input
        .screenshot_out_file
        .map(|path| output_path(B::PLATFORM, path));
    let os = os.clone();
    spawn_blocking(move || {
        let image = capture_desktop(&os, call.session(), input.max_image_dimension, encoding)?;
        os.admit_capture().map_err(Refusal::from)?;
        let mut response = desktop_response(
            B::PLATFORM,
            image,
            file,
            observation_only,
            |png, encoded, native| {
                let target = CaptureTarget::PrimaryDesktop;
                register(&os, call.session(), target, png, encoded, native)
            },
        )?;
        if let Some(data) = response
            .structured_content
            .as_mut()
            .filter(|_| display_only)
        {
            data["display_only"] = json!(true);
            data["frame_note"] = json!(DESKTOP_DISPLAY_ONLY_FRAME_NOTE);
        }
        Ok(response)
    })
    .await
    .map_err(|e| ToolResult::error(format!("Desktop screenshot task error: {e}")))?
}

/// Deliver a desktop capture. `publish` registers it for `capture_id` actions
/// and takes the exact PNG the caller receives, so a JPEG or an
/// observation-only read skips it.
fn desktop_response(
    platform: Platform,
    image: DesktopImage,
    file: Option<String>,
    observation_only: bool,
    publish: impl FnOnce(Vec<u8>, (u32, u32), (u32, u32)) -> Result<Option<String>, Refusal>,
) -> Result<ToolResult, Refusal> {
    let (w, h) = image.size;
    let (sw, sh) = image.screen;
    let mut content = Vec::with_capacity(2);
    let mut data = json!({});
    let mut caveats = String::new();
    let mut listed = String::new();
    if let DesktopDetail::Session {
        windows,
        distorted,
        x11_windows_only,
    } = &image.detail
    {
        data["windows"] = wire::window_records(windows);
        listed = wire::desktop_windows(windows, f64::from(sw) / f64::from(w.max(1)));
        if let Some(distorted) = distorted {
            caveats.push_str(&wire::distorted(distorted));
            data["distorted_outputs"] = json!(distorted.outputs);
        }
        if *x11_windows_only {
            caveats.push_str(&format!("; this frame has {}", wire::X11_WINDOWS_ONLY));
            data["capture_coverage"] = json!("x11_windows_only");
        }
    }
    if let Some(path) = &file {
        std::fs::write(path, &image.bytes)
            .map_err(|e| Refusal::failed(format!("Desktop screenshot failed: {e}")))?;
        data["screenshot_file_path"] = json!(path);
    } else {
        content.push(image_content(&image.bytes, image.encoding));
    }
    let native = if platform == Platform::Windows {
        image.original
    } else {
        image.screen
    };
    if image.encoding == ScreenshotEncoding::Png && !observation_only {
        if let Some(id) = publish(image.bytes, image.size, native)? {
            data["capture_id"] = json!(id);
        }
    }
    data["platform"] = json!(platform);
    data["display"] = json!("primary");
    data["screenshot_width"] = json!(w);
    data["screenshot_height"] = json!(h);
    data["screen_width"] = json!(sw);
    data["screen_height"] = json!(sh);
    data["scale_factor"] = json!(image.scale);
    data["screenshot_mime_type"] = json!(image.encoding.mime_type());
    data["agent_overlay_capture"] = json!(image.overlay);
    if image.original != image.size {
        data["screenshot_original_width"] = json!(image.original.0);
        data["screenshot_original_height"] = json!(image.original.1);
    }
    let mut note = String::new();
    append_overlay_note(&mut note, &image.overlay);
    note.push_str(&caveats);
    let mut summary = match platform {
        Platform::Linux => {
            let frame_scale = f64::from(sw) / f64::from(w.max(1));
            data["frame_scale"] = json!(frame_scale);
            if !observation_only && (frame_scale - 1.0).abs() > 0.001 {
                note.insert_str(
                    0,
                    &format!(
                        "; x/y for scope:\"desktop\" actions are pixels of THIS screenshot \
                     (mapped \u{d7}{frame_scale:.2} back to the screen automatically)"
                    ),
                );
            }
            let output = file.map(|p| format!(" written to {p}")).unwrap_or_default();
            format!("\u{2705} Desktop screenshot {w}x{h}{output} (screen {sw}x{sh}{note}){listed}")
        }
        Platform::Macos => format!(
            "desktop screenshot {w}x{h} px (screen {sw}x{sh} pts @ {}x){note}",
            image.scale
        ),
        Platform::Windows => {
            format!("desktop screenshot {w}x{h} px (screen {sw}x{sh} px){note}")
        }
    };
    if let Some(capture_id) = data.get("capture_id").and_then(Value::as_str) {
        window_state_view::append_capture_id(&mut summary, capture_id);
    }
    content.push(Content::text(summary));
    Ok(response(content, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::image_utils::CapturedImage;
    use crate::os_backend::{Distorted, RawCapture};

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
                let result =
                    desktop_response(platform, image, None, observation_only, |png, _, _| {
                        published = Some(png);
                        Ok(Some("capture".into()))
                    })
                    .unwrap();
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
            x11_windows_only: false,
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
            let image = DesktopImage::encode(raw, 136, encoding).unwrap();
            assert_eq!((image.size, image.original), ((136, 88), (302, 196)));
            assert_eq!((image.screen, image.scale), ((151, 98), 2.0));
        }
    }

    #[test]
    fn a_session_capture_is_fitted_to_the_action_frame_before_the_cap() {
        let raw = raw_desktop((80, 60), (40, 30), session());
        let image = DesktopImage::encode(raw, 20, ScreenshotEncoding::Png).unwrap();
        assert_eq!((image.size, image.original), ((20, 15), (40, 30)));
        assert_eq!(image.scale, 2.0, "how much denser the capture was");
        let shown = CapturedImage::Png(image.bytes).into_rgba().unwrap();
        assert_eq!(shown.rgba[..4], [20, 60, 80, 255]);

        let skewed = raw_desktop((320, 200), (160, 120), session());
        let error = DesktopImage::encode(skewed, 0, ScreenshotEncoding::Png).err();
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
            x11_windows_only: true,
        };
        let result =
            desktop_response(Platform::Linux, image, None, true, |_, _, _| Ok(None)).unwrap();
        let data = result.structured_content.unwrap();
        assert_eq!(data["capture_coverage"], "x11_windows_only");
        assert_eq!(data["distorted_outputs"], json!(["DP-1"]));
        let Some(Content::Text { text, .. }) = result.content.last() else {
            panic!("a summary follows the image");
        };
        assert!(text.contains("KWin 6.1 captures rotated output DP-1 distorted"));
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
            image,
            Some(file.clone()),
            false,
            |_, _, _| panic!("a JPEG is never published"),
        )
        .unwrap();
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
