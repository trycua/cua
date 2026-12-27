// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Capture and observation have different lifetimes. A preview must never
//! publish a screenshot transform or replace an actionable tree revision.

use super::OsBackend;
use crate::{
    call::Call,
    image_utils::ScreenshotEncoding,
    observations::{FrameUpdate, Observations, Rows, SnapshotPayload, SnapshotUpdate},
    protocol::{Content, ToolResult},
    tool_args::{desktop_state_input, ArgsExt},
    tool_schema,
    walk_defaults::{self, WalkDefaults, WalkLimits},
    window_state_view::{self, ViewContext, ViewKey, ViewOptions},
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

pub struct WindowRead {
    pub call: Call,
    pub pid: u32,
    pub window_id: Option<u64>,
    /// The caller's own limit on the tree walk.
    pub timeout_ms: Option<u64>,
    pub capture_timeout_ms: u64,
    pub screenshot_out_file: Option<String>,
    pub should_capture: bool,
    pub max_image_dimension: Option<u32>,
    pub encoding: ScreenshotEncoding,
    pub defaults: WalkDefaults,
    pub view: WindowView,
}

pub struct WindowView {
    pub options: ViewOptions,
    pub key: ViewKey,
    pub observation_only: bool,
    pub display_only: bool,
}

impl WindowRead {
    pub(super) fn parse(
        args: &Value,
        platform: Platform,
        limits: WalkLimits,
    ) -> Result<Self, ToolResult> {
        let display_only = window_state_view::display_only(args)?;
        let observation_only = display_only || args["_observation_only"] == true;
        let pid = args.require_u32("pid")?;
        let window_id = match platform {
            Platform::Linux => args.opt_u64("window_id"),
            Platform::Windows => Some(args.require_u64("window_id")?),
            Platform::Macos => Some(u64::from(args.require_u32("window_id")?)),
        };
        let max_image_dimension=args.get("max_image_dimension").map(|value|{
            value.as_u64().and_then(|v| u32::try_from(v).ok()).ok_or_else(|| {
                ToolResult::error(
                    "get_window_state.max_image_dimension must be an integer from 0 through 4294967295."
                ).with_structured(json!({"code":"invalid_arguments"}))
            })
        }).transpose()?;
        let options = ViewOptions::from_args(args)?;
        let screenshot_out_file = args
            .opt_str("screenshot_out_file")
            .map(|p| output_path(platform, p));
        let should_capture = args["include_screenshot"] != false || screenshot_out_file.is_some();
        if !options.tree_read && !should_capture {
            return Err(ToolResult::error(
                "Nothing to return: both include_accessibility_tree:false and \
                 include_screenshot:false. Set at least one to true, or pass \
                 screenshot_out_file to force a capture.",
            ));
        }
        let encoding = screenshot_encoding("get_window_state", args)?;
        // Only the macOS capture has a deadline of its own.
        let capture_timeout_ms = tool_schema::parse_capture_timeout_ms(
            args.get("capture_timeout_ms")
                .filter(|_| platform == Platform::Macos),
        )
        .map_err(|detail| {
            ToolResult::error(detail.clone()).with_structured(json!({
                "code": "invalid_arguments", "tool": "get_window_state", "detail": detail,
            }))
        })?;
        let defaults = walk_defaults::active();
        let key = ViewKey {
            query: args.opt_str("query"),
            max_elements: options.max_elements(args, limits, defaults, observation_only),
            max_depth: options.max_depth(args, limits, defaults, observation_only),
        };
        Ok(Self {
            pid,
            window_id,
            call: Call::parse(args),
            timeout_ms: args
                .get("timeout_ms")
                .map(|ms| tool_schema::resolve_timeout_ms(Some(ms))),
            capture_timeout_ms,
            screenshot_out_file,
            should_capture,
            max_image_dimension,
            encoding,
            defaults,
            view: WindowView {
                options,
                key,
                observation_only,
                display_only,
            },
        })
    }
}

impl WindowView {
    pub fn snapshot<S: SnapshotPayload>(
        &self,
        store: &Observations<S>,
        (pid, window_id): (i32, u64),
        session: Option<&str>,
        rows: impl Into<Rows<S>>,
        frame: FrameUpdate,
    ) -> SnapshotUpdate {
        if self.observation_only {
            return SnapshotUpdate::default();
        }
        store.record_read(pid, window_id, session, rows.into(), frame)
    }

    pub fn finish<S: SnapshotPayload>(
        self,
        store: &Observations<S>,
        (pid, window_id): (i32, u64),
        mut content: Vec<Content>,
        mut structured: Value,
        focus_probe: Option<&dyn Fn() -> Option<String>>,
        missing: Option<String>,
    ) -> ToolResult {
        crate::element_frame::publish_window_coordinate_frame(&mut structured);
        if self.display_only {
            window_state_view::mark_display_only(&mut structured);
        }
        if let Some(reason) = missing {
            return ToolResult::error(reason).with_structured(structured);
        }
        if !self.observation_only {
            window_state_view::apply(
                store,
                &self.options,
                &ViewContext {
                    pid,
                    window_id,
                    key: self.key,
                    focus_probe,
                },
                &mut content,
                &mut structured,
            );
        }
        response(content, structured)
    }
}

fn response(content: Vec<Content>, structured: Value) -> ToolResult {
    ToolResult {
        content,
        is_error: None,
        structured_content: Some(structured),
        action_record: None,
    }
}

/// Encoded pixels, original capture pixels and desktop input units are
/// independent on scaled displays.
pub struct DesktopImage {
    /// The delivered image, encoded as `encoding`.
    pub bytes: Vec<u8>,
    pub encoding: ScreenshotEncoding,
    pub size: (u32, u32),
    pub original: (u32, u32),
    pub screen: (u32, u32),
    pub scale: f64,
    pub overlay: AgentOverlayCapture,
    pub extra: Value,
    pub note: String,
    pub windows: String,
}

/// `frame_note` on a display-only desktop response.
const DESKTOP_DISPLAY_ONLY_FRAME_NOTE: &str = "Display-only preview; not registered for input actions. Obtain a normal get_desktop_state screenshot before acting.";

pub(super) async fn desktop<B: OsBackend>(os: &B, args: Value) -> Result<ToolResult, ToolResult> {
    let call = Call::parse(&args);
    let display_only = args["display_only"] == true;
    let observation_only = display_only || args["_observation_only"] == true;
    let encoding = screenshot_encoding("get_desktop_state", &args);
    let input = desktop_state_input(args)?;
    match input.metadata_only {
        Some(DesktopMetadata::Display) => return Ok(os.display_info().await),
        Some(DesktopMetadata::Pointer) => return Ok(os.pointer_location().await),
        None => {}
    }
    let encoding = encoding?;
    let file = input
        .screenshot_out_file
        .map(|path| output_path(B::PLATFORM, path));
    let os = os.clone();
    crate::desktop_state::spawn_blocking(move || {
        let image = os.capture(call.session(), input.max_image_dimension, encoding)?;
        let mut response = desktop_response(
            B::PLATFORM,
            image,
            file,
            observation_only,
            |png, encoded, native| os.publish_desktop(&call, png, encoded, native),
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
    publish: impl FnOnce(Vec<u8>, (u32, u32), (u32, u32)) -> Result<Option<String>, ToolResult>,
) -> Result<ToolResult, ToolResult> {
    let (w, h) = image.size;
    let (sw, sh) = image.screen;
    let mut content = Vec::with_capacity(2);
    let mut data = image.extra;
    if let Some(path) = &file {
        std::fs::write(path, &image.bytes)
            .map_err(|e| ToolResult::error(format!("Desktop screenshot failed: {e}")))?;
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
    append_summary_note(&mut note, &image.overlay);
    note.push_str(&image.note);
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
            format!(
                "\u{2705} Desktop screenshot {w}x{h}{output} (screen {sw}x{sh}{note}){}",
                image.windows
            )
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

/// Append the one-line caveat an agent reading only the text content needs:
/// nothing for a clean capture, the reason when overlay pixels may be present.
pub fn append_summary_note(summary: &mut String, report: &AgentOverlayCapture) {
    if report.is_clean() {
        return;
    }
    summary.push_str("; the Driver's agent cursor overlay may appear in this image");
    if let Some(reason) = &report.reason {
        summary.push_str(" (");
        summary.push_str(reason);
        summary.push(')');
    }
}

/// Write the image once, or embed it. Both paths use the same geometry
/// and snapshot transform. Native code may also retain the original bytes
/// for capture-bound input.
pub struct WindowImage {
    pub size: (u32, u32),
    pub original: (u32, u32),
    file: Option<String>,
    image: Option<Content>,
    encoding: ScreenshotEncoding,
}

impl WindowImage {
    pub fn encode(
        bytes: &[u8],
        size: (u32, u32),
        original: (u32, u32),
        encoding: ScreenshotEncoding,
        file: Option<String>,
    ) -> std::io::Result<Self> {
        let image = if let Some(path) = &file {
            std::fs::write(path, bytes)?;
            None
        } else {
            Some(image_content(bytes, encoding))
        };
        Ok(Self {
            size,
            original,
            encoding,
            file,
            image,
        })
    }

    pub fn capture_scale(&self) -> f64 {
        crate::element_frame::capture_scale(self.size, self.original)
    }
    pub fn delivered_scale(&self) -> f64 {
        crate::element_frame::delivered_scale(self.size, self.original)
    }

    pub fn take_content(&mut self) -> Option<Content> {
        self.image.take()
    }

    pub fn append(&mut self, content: &mut Vec<Content>, pid: u32, window_id: u64) {
        if let Some(image) = self.take_content() {
            content.push(image);
        } else if let Some(fp) = &self.file {
            let (w, h) = self.size;
            content.push(Content::text(format!(
                "window_id={window_id} pid={pid} size={w}x{h} screenshot written to {fp}"
            )));
        }
    }

    pub fn publish(
        self,
        structured: &mut Value,
        view: &WindowView,
        frame_valid: bool,
        capture_id: Option<String>,
    ) {
        let (w, h) = self.size;
        structured["screenshot_width"] = json!(w);
        structured["screenshot_height"] = json!(h);
        structured["screenshot_frame_valid"] = json!(frame_valid);
        structured["screenshot_mime_type"] = json!(self.encoding.mime_type());
        crate::element_frame::publish_frame_dimensions(structured, self.size, self.original);
        if !view.observation_only {
            crate::element_frame::publish_coordinate_space(structured, w, h);
        }
        if let Some(id) = capture_id {
            structured["capture_id"] = Value::String(id);
        }
        if let Some(path) = self.file {
            structured["screenshot_file_path"] = Value::String(path);
        }
    }
}

/// A screenshot-only refresh retains the current tree. A replacement
/// reports exactly the revisions that lost their element tokens.
impl SnapshotUpdate {
    pub fn append(self, content: &mut Vec<Content>, structured: &mut Value) {
        use crate::element_token::format_snapshot_id;
        if let Some(id) = self.id.filter(|_| self.refreshed) {
            let sid = format_snapshot_id(id);
            content.push(Content::text(format!("Screenshot only: snapshot {sid} keeps its rows, and its element_tokens ({sid}:N) stay valid.")));
            structured["snapshot_id"] = json!(sid);
            structured["screenshot_refreshed_snapshot"] = json!(true);
        }
        let ids: Vec<_> = self
            .invalidated
            .into_iter()
            .map(format_snapshot_id)
            .collect();
        if !ids.is_empty() {
            content.push(Content::text(format!(
                "Invalidated snapshots {}: their element_tokens are stale.",
                ids.join(", ")
            )));
            structured["invalidated_snapshot_ids"] = json!(ids);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observations::WindowGeometry;
    use crate::snapshot_test_support::Payload;

    /// Read a window with a screenshot, read it again without one, then resolve
    /// a click's pixels: they still refer to the image the caller holds, unless
    /// the window changed size or scale in between.
    #[test]
    fn a_click_after_a_tree_only_read_uses_the_earlier_screenshot() {
        const SIZE: ((f64, f64), f64) = ((800., 600.), 1.);
        let limits = WalkLimits {
            max_elements: 20,
            max_depth: None,
        };
        let click = Call::parse(&json!({"pid":1,"window_id":2,"x":40,"y":30,"_session_id":"a"}));
        for platform in [Platform::Linux, Platform::Windows, Platform::Macos] {
            let store = Observations::new();
            let read = |screenshot: bool, (size, display_scale)| {
                let args = json!({
                    "pid": 1, "window_id": 2, "include_screenshot": screenshot, "_session_id": "a",
                });
                let read = WindowRead::parse(&args, platform, limits).unwrap();
                let scale = read.should_capture.then_some(2.);
                let geometry = Some(WindowGeometry::new(size, display_scale));
                let frame = FrameUpdate::of_read(scale, None, geometry);
                let rows = Rows::Replace(Payload(vec![1]));
                read.view
                    .snapshot(&store, (1, 2), read.call.session(), rows, frame);
            };
            let resolve = || store.screenshot_scale(1, Some(2), &click);
            for changed in [((900., 600.), 1.), ((800., 600.), 2.)] {
                read(true, SIZE);
                read(false, SIZE);
                assert_eq!(resolve().unwrap(), 2., "{platform:?}");
                read(false, changed);
                let refused = resolve().unwrap_err().structured_content.unwrap();
                assert_eq!(refused["code"], "screenshot_context_missing");
                assert_eq!(refused["reason"], "window_resized");
                assert_eq!(refused["effect"], "refused");
            }
        }
    }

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
            extra: json!({}),
            note: String::new(),
            windows: String::new(),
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

    #[test]
    fn file_and_inline_captures_share_one_transform_and_one_payload() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("shot.png");
        let limits = WalkLimits {
            max_elements: 20,
            max_depth: None,
        };
        for platform in [Platform::Linux, Platform::Windows, Platform::Macos] {
            let args = json!({"pid":1,"window_id":2,"include_accessibility_tree":false,"include_screenshot":false});
            assert!(WindowRead::parse(&args, platform, limits).is_err());
            for file in [false, true] {
                let mut args = args.clone();
                if file {
                    args["screenshot_out_file"] = json!(path);
                } else {
                    args["include_screenshot"] = json!(true);
                }
                let read = WindowRead::parse(&args, platform, limits).unwrap();
                assert!(read.should_capture);
                let mut shot = WindowImage::encode(
                    b"png",
                    (80, 60),
                    (160, 120),
                    read.encoding,
                    read.screenshot_out_file,
                )
                .unwrap();
                assert_eq!((shot.capture_scale(), shot.delivered_scale()), (2., 0.5));
                if file {
                    assert!(shot.take_content().is_none());
                    assert_eq!(std::fs::read(&path).unwrap(), b"png");
                } else {
                    assert!(
                        matches!(shot.take_content(),Some(Content::Image{data,..}) if data=="cG5n")
                    );
                    assert!(shot.take_content().is_none());
                }
                let mut metadata = json!({});
                shot.publish(&mut metadata, &read.view, true, Some("capture".into()));
                assert_eq!(metadata["screenshot_width"], 80);
                assert_eq!(metadata["screenshot_height"], 60);
                assert_eq!(metadata["capture_id"], "capture");
                assert_eq!(metadata.get("screenshot_file_path").is_some(), file);
            }
        }
    }
}
