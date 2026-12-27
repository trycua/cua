// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Capture and observation have different lifetimes. A preview must never
//! publish a screenshot transform or replace an actionable tree revision.
//!
//! A window read has two halves. [`OsBackend::observe`] returns what native
//! code saw, as a [`RawWindowObservation`]. Core then encodes, registers and
//! saves the image, records the read, and writes the response, in that order,
//! once for every platform.

use crate::{
    accessibility::{Node, Projection},
    background_input::refusal_codes,
    call::Call,
    image_utils::{CapturedImage, ScreenshotEncoding},
    observations::{FrameUpdate, Rows, SnapshotUpdate, WindowGeometry},
    os_backend::{DesktopDetail, OsBackend, RawDesktop, Refusal, WindowTarget},
    protocol::{Content, ToolResult},
    screen_lock::{self, ScreenshotPublish},
    tool_args::{desktop_state_input, ArgsExt},
    tool_schema,
    walk_defaults::{self, WalkDefaults, WalkLimits},
    window_state_view::{self, ViewContext, ViewKey, ViewOptions},
    wire::{self, append_overlay_note},
};
use base64::{engine::general_purpose::STANDARD, Engine};
use cua_driver_contract::{AgentOverlayCapture, DesktopMetadata, Platform};
use serde_json::{json, Value};
use std::{
    borrow::Cow,
    time::{Duration, Instant},
};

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
    pub(crate) fn parse(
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

/// What native code read of one window.
pub struct RawWindowObservation<S> {
    pub window: WindowTarget,
    /// What the walk did to the rows element tokens name.
    pub rows: Rows<S>,
    /// The walked tree; `None` when the call asked for a screenshot only.
    pub tree: Option<RawTree>,
    pub frame: RawFrame,
    /// What pixels of this read, or of the last screenshot, are measured
    /// against.
    pub geometry: Option<WindowGeometry>,
    /// The object of fields only this platform has.
    pub metadata: Value,
    /// Text parts that end the response.
    pub notes: Vec<String>,
    /// The error of a read whose walk never returned. An image still makes
    /// the read worth delivering, so this counts only without one.
    pub unanswered: Option<String>,
    /// Adds the fields that depend on whether the image was delivered.
    pub report: Option<Report>,
}

pub type Report = Box<dyn FnOnce(&mut Value, Delivered) + Send>;

/// How the image of a read fared.
#[derive(Clone, Copy, Debug)]
pub struct Delivered {
    pub image: Option<FrameSize>,
    /// Time spent encoding and saving it.
    pub encode: Duration,
}

impl<S> RawWindowObservation<S> {
    /// A read that found nothing yet: no tree, no image, no fields.
    pub fn new(window: WindowTarget) -> Self {
        Self {
            window,
            rows: Rows::Keep,
            tree: None,
            frame: RawFrame::NotRequested,
            geometry: None,
            metadata: json!({}),
            notes: Vec::new(),
            unanswered: None,
            report: None,
        }
    }
}

/// The tree one walk produced.
pub struct RawTree {
    pub nodes: Box<dyn NativeTree>,
    pub markdown: String,
    /// The text between `elements=N` on the first line and the tree: the rest
    /// of that line, warnings, and a blank line.
    pub preamble: String,
    /// Whether every row of the window is in the tree.
    pub complete: bool,
    /// A text part directly after the tree.
    pub note: Option<String>,
}

/// The rows of a walk, with the native handles they borrow from.
pub trait NativeTree: Send + 'static {
    /// The rows in walk order.
    fn rows(&self) -> Box<dyn Iterator<Item = Node<'_>> + '_>;

    /// Map screen frames into the delivered image and drop rows that are not
    /// the window's. `fields` is the response being written.
    fn place(
        &mut self,
        _rows: &mut Projection<'_>,
        _markdown: &mut String,
        _image: Option<FrameSize>,
        _fields: &mut Value,
    ) {
    }

    /// Describe the focused row. Called only for a `since` read that found no
    /// change.
    fn focused(&self) -> Option<String> {
        None
    }
}

pub enum RawFrame {
    NotRequested,
    Captured(CapturedFrame),
    Failed(FrameFailure),
}

/// The window's pixels before core resizes and encodes them.
pub struct CapturedFrame {
    pub image: CapturedImage,
    /// The window's own size in capture pixels. The image is smaller when the
    /// OS already scaled it.
    pub original: (u32, u32),
    /// The long edge the image is resized to; 0 for none.
    pub max_dimension: u32,
    /// Whether the image was matched to the window's rectangle.
    pub valid: bool,
    pub overlay: Option<AgentOverlayCapture>,
    /// The object of fields that hold only when the image is delivered.
    pub metadata: Value,
}

/// Why a requested image is missing from a read that still returns a tree.
#[derive(Clone, Debug, PartialEq)]
pub struct FrameFailure {
    /// What a later pixel action is told.
    pub code: Cow<'static, str>,
    pub timed_out: bool,
    /// Published as `screenshot_error`.
    pub error: Value,
    /// A text part for callers that read no structured content.
    pub note: Option<String>,
}

/// The size of an image as delivered and as captured.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FrameSize {
    pub delivered: (u32, u32),
    pub original: (u32, u32),
}

impl FrameSize {
    pub fn capture_scale(self) -> f64 {
        crate::element_frame::capture_scale(self.delivered, self.original)
    }
    pub fn delivered_scale(self) -> f64 {
        crate::element_frame::delivered_scale(self.delivered, self.original)
    }
}

pub(crate) async fn window<B: OsBackend>(
    os: &B,
    read: WindowRead,
) -> Result<ToolResult, ToolResult> {
    let raw = os.observe(&read).await?;
    let os = os.clone();
    let done = crate::desktop_state::spawn_blocking(move || finish(&os, read, raw)).await;
    Ok(done.map_err(Refusal::task)??)
}

/// Encode, register and save the image. A failure either stands in for the
/// image or ends the call, as the platform decides.
fn deliver<B: OsBackend>(
    os: &B,
    read: &mut WindowRead,
    window: WindowTarget,
    frame: CapturedFrame,
) -> Result<Result<WindowImage, FrameFailure>, Refusal> {
    let encoding = read.encoding;
    let encoded = frame.image.encode(frame.max_dimension, encoding);
    let (bytes, width, height) = match encoded {
        Ok(encoded) => encoded,
        Err(error) => return os.undelivered(window, error).map(Err),
    };
    let size = FrameSize {
        delivered: (width, height),
        original: frame.original,
    };
    let session = read.call.session();
    let ended = session.is_some_and(crate::session::is_session_ended);
    // The registry holds PNGs that actions may name, so not a JPEG, a preview
    // or the read of a session that is gone.
    let actionable = encoding == ScreenshotEncoding::Png && !read.view.observation_only && !ended;
    let (content, unsaved, png) = match read.screenshot_out_file.take() {
        Some(path) => {
            let png = actionable.then(|| bytes.clone());
            (None, Some((path, bytes)), png)
        }
        None => {
            let content = image_content(&bytes, encoding);
            (Some(content), None, actionable.then_some(bytes))
        }
    };
    // Before any byte reaches the disk: the screen can lock at any moment.
    let capture_id = match os.publish_window(&read.call, window, png, size)? {
        ScreenshotPublish::Published(capture_id) => capture_id,
        ScreenshotPublish::WithheldLocked(error) => {
            return Ok(Err(FrameFailure {
                code: refusal_codes::SCREEN_LOCKED.into(),
                timed_out: false,
                error: screen_lock::window_screenshot_error_payload(window.window.0, &error),
                note: None,
            }));
        }
    };
    let file = match unsaved {
        Some((path, bytes)) => match std::fs::write(&path, bytes) {
            Ok(()) => Some(path),
            Err(error) => return os.undelivered(window, error.into()).map(Err),
        },
        None => None,
    };
    Ok(Ok(WindowImage {
        size,
        encoding,
        content,
        file,
        capture_id,
        valid: frame.valid,
        overlay: frame.overlay,
        metadata: frame.metadata,
    }))
}

/// Record one read and write its response.
fn finish<B: OsBackend>(
    os: &B,
    mut read: WindowRead,
    raw: RawWindowObservation<B::Snapshot>,
) -> Result<ToolResult, Refusal> {
    let window = raw.window;
    let (pid, window_id) = window.key();
    let started = Instant::now();
    let (mut image, failure) = match raw.frame {
        RawFrame::NotRequested => (None, None),
        RawFrame::Failed(failure) => (None, Some(failure)),
        RawFrame::Captured(frame) => match deliver(os, &mut read, window, frame)? {
            Ok(image) => (Some(image), None),
            Err(failure) => (None, Some(failure)),
        },
    };
    let delivered = Delivered {
        image: image.as_ref().map(|image| image.size),
        encode: started.elapsed(),
    };
    let WindowRead { call, view, .. } = read;

    let update = if view.observation_only {
        SnapshotUpdate::default()
    } else {
        let frame = FrameUpdate::of_read(
            delivered.image.map(FrameSize::capture_scale),
            failure.as_ref().map(|f| (f.code.as_ref(), f.timed_out)),
            raw.geometry,
        );
        os.snapshots()
            .record_read(pid, window_id, call.session(), raw.rows, frame)
    };
    if let Some(message) = raw.unanswered.filter(|_| image.is_none()) {
        return Err(Refusal::failed(message));
    }

    let missing = if raw.tree.is_none() && image.is_none() {
        nothing_read(B::PLATFORM, window_id, failure.as_ref())
    } else {
        None
    };
    let mut structured = json!({"window_id": window_id, "pid": pid});
    let mut parts = ResponseParts {
        platform: B::PLATFORM,
        window,
        content: Vec::new(),
        structured: &mut structured,
    };
    let query = view.key.query.as_deref();
    let nodes = parts.tree(
        raw.tree,
        update.id,
        query,
        image.as_mut(),
        missing.is_some(),
    );
    parts.frame(update, image, failure, &view);
    parts
        .content
        .extend(raw.notes.into_iter().map(Content::text));
    let mut content = parts.content;
    merge(&mut structured, raw.metadata);
    if let Some(report) = raw.report {
        report(&mut structured, delivered);
    }

    // The macOS error has never described a frame it does not have.
    if missing.is_none() || B::PLATFORM != Platform::Macos {
        crate::element_frame::publish_window_coordinate_frame(&mut structured);
        if view.display_only {
            window_state_view::mark_display_only(&mut structured);
        }
    }
    if let Some(reason) = missing {
        return Ok(ToolResult::error(reason).with_structured(structured));
    }
    if !view.observation_only {
        let focused = || nodes.as_ref()?.focused();
        window_state_view::apply(
            os.snapshots(),
            &view.options,
            &ViewContext {
                pid,
                window_id,
                key: view.key,
                focus_probe: Some(&focused),
            },
            &mut content,
            &mut structured,
        );
    }
    Ok(response(content, structured))
}

/// The error of a read that has neither a tree nor an image. Windows reports
/// the failed capture as an ordinary response.
fn nothing_read(
    platform: Platform,
    window_id: u64,
    failure: Option<&FrameFailure>,
) -> Option<String> {
    match platform {
        Platform::Windows => None,
        Platform::Macos => {
            Some("No content produced (neither AX tree nor screenshot succeeded)".to_owned())
        }
        Platform::Linux => {
            let reason = failure
                .and_then(|f| f.error["reason"].as_str())
                .map_or_else(
                    || " and no screenshot was returned".to_owned(),
                    |error| format!(" and no screenshot could be captured ({error})"),
                );
            Some(format!(
                "No content produced for window_id {window_id}: the accessibility tree was \
                 skipped (include_accessibility_tree:false){reason}."
            ))
        }
    }
}

fn merge(into: &mut Value, fields: Value) {
    if let (Some(into), Value::Object(fields)) = (into.as_object_mut(), fields) {
        into.extend(fields);
    }
}

/// A response being written. macOS puts the image before the text, the others
/// after it; hosts rely on both.
struct ResponseParts<'a> {
    platform: Platform,
    window: WindowTarget,
    content: Vec<Content>,
    structured: &'a mut Value,
}

impl ResponseParts<'_> {
    /// Write the tree and the text part that names the window. The rows are
    /// returned for the focus probe.
    fn tree(
        &mut self,
        tree: Option<RawTree>,
        snapshot: Option<u32>,
        query: Option<&str>,
        mut image: Option<&mut WindowImage>,
        nothing_read: bool,
    ) -> Option<Box<dyn NativeTree>> {
        let (pid, window_id) = self.window.key();
        let mut summary = format!("window_id={window_id} pid={pid}");
        let size = image.as_ref().map(|image| image.size);
        if self.platform == Platform::Macos {
            self.content
                .extend(image.as_mut().and_then(|image| image.content.take()));
            if let Some(FrameSize {
                delivered: (w, h), ..
            }) = size
            {
                summary.push_str(&format!(" size={w}x{h}"));
            }
        }
        let Some(mut tree) = tree else {
            // macOS names the window and publishes an empty tree for a
            // screenshot-only read too.
            if self.platform == Platform::Macos && !nothing_read {
                let mut rows = Projection::new([], snapshot, query, "");
                rows.observations = None;
                rows.publish(self.structured, self.platform, String::new(), false);
                self.content.push(Content::text(summary));
            }
            return None;
        };
        let mut markdown = tree.markdown;
        let mut rows = Projection::new(tree.nodes.rows(), snapshot, query, &markdown);
        tree.nodes
            .place(&mut rows, &mut markdown, size, self.structured);
        summary.push_str(&format!(" elements={}{}", rows.total, tree.preamble));
        summary.push_str(&markdown);
        self.content.push(Content::text(summary));
        self.content.extend(tree.note.map(Content::text));
        rows.publish(self.structured, self.platform, markdown, tree.complete);
        Some(tree.nodes)
    }

    /// Write what the read did to earlier snapshots, and its image or why
    /// there is none.
    fn frame(
        &mut self,
        update: SnapshotUpdate,
        image: Option<WindowImage>,
        failure: Option<FrameFailure>,
        view: &WindowView,
    ) {
        let mut failure_note = None;
        if let Some(failure) = failure {
            if self.platform != Platform::Windows {
                self.structured["screenshot_frame_valid"] = json!(false);
            }
            self.structured["screenshot_error"] = failure.error;
            failure_note = failure.note.map(Content::text);
        }
        if self.platform == Platform::Macos {
            self.content.extend(failure_note.take());
        }
        update.append(&mut self.content, self.structured);
        self.content.extend(failure_note);
        let Some(mut image) = image else { return };
        if self.platform != Platform::Macos {
            let (pid, window_id) = self.window.key();
            if let Some(content) = image.content.take() {
                self.content.push(content);
            } else if let Some(path) = &image.file {
                let (w, h) = image.size.delivered;
                self.content.push(Content::text(format!(
                    "window_id={window_id} pid={pid} size={w}x{h} screenshot written to {path}"
                )));
            }
        }
        if let Some(report) = image.overlay.take() {
            self.structured["agent_overlay_capture"] = json!(report);
            let mut note = String::new();
            append_overlay_note(&mut note, &report);
            let note = note.trim_start_matches("; ");
            if !note.is_empty() {
                self.content.push(Content::text(note));
            }
        }
        image.publish(self.structured, view);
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
            let read = crate::desktop_state::spawn_blocking(move || os.display()).await;
            return Ok(wire::display(read.map_err(Refusal::task)??));
        }
        Some(DesktopMetadata::Pointer) => {
            let os = os.clone();
            let read = crate::desktop_state::spawn_blocking(move || os.pointer()).await;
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
    crate::desktop_state::spawn_blocking(move || {
        let image = capture_desktop(&os, call.session(), input.max_image_dimension, encoding)?;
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

/// An encoded image, written to a file or held as a content part.
struct WindowImage {
    size: FrameSize,
    encoding: ScreenshotEncoding,
    content: Option<Content>,
    file: Option<String>,
    capture_id: Option<String>,
    valid: bool,
    overlay: Option<AgentOverlayCapture>,
    metadata: Value,
}

impl WindowImage {
    fn publish(self, structured: &mut Value, view: &WindowView) {
        let FrameSize {
            delivered: (w, h),
            original,
        } = self.size;
        structured["screenshot_width"] = json!(w);
        structured["screenshot_height"] = json!(h);
        structured["screenshot_frame_valid"] = json!(self.valid);
        structured["screenshot_mime_type"] = json!(self.encoding.mime_type());
        crate::element_frame::publish_frame_dimensions(structured, (w, h), original);
        if !view.observation_only {
            crate::element_frame::publish_coordinate_space(structured, w, h);
        }
        if let Some(id) = self.capture_id {
            structured["capture_id"] = Value::String(id);
        }
        if let Some(path) = self.file {
            structured["screenshot_file_path"] = Value::String(path);
        }
        merge(structured, self.metadata);
    }
}

/// A screenshot-only refresh retains the current tree. A replacement
/// reports exactly the revisions that lost their element tokens.
impl SnapshotUpdate {
    fn append(self, content: &mut Vec<Content>, structured: &mut Value) {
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
mod window_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observations::Observations;
    use crate::os_backend::{Distorted, RawCapture};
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
                store.record_read(1, 2, read.call.session(), rows, frame);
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

    #[test]
    fn a_window_read_refuses_options_that_do_not_go_together() {
        let limits = WalkLimits {
            max_elements: 20,
            max_depth: None,
        };
        for platform in [Platform::Linux, Platform::Windows, Platform::Macos] {
            let mut args = json!({
                "pid": 1, "window_id": 2,
                "include_accessibility_tree": false, "include_screenshot": false,
            });
            assert!(WindowRead::parse(&args, platform, limits).is_err());
            args["screenshot_out_file"] = json!("shot.png");
            let read = WindowRead::parse(&args, platform, limits).unwrap();
            assert!(read.should_capture);
            // Only the macOS capture has a deadline to get wrong.
            args["capture_timeout_ms"] = json!(499);
            let parsed = WindowRead::parse(&args, platform, limits);
            let refused = parsed
                .err()
                .map(|r| r.structured_content.unwrap()["code"].clone());
            let expected = (platform == Platform::Macos).then(|| json!("invalid_arguments"));
            assert_eq!(refused, expected, "{platform:?}");
            args["display_only"] = json!(true);
            args["include_accessibility_tree"] = json!(true);
            args["capture_timeout_ms"] = json!(500);
            assert!(WindowRead::parse(&args, platform, limits).is_err());
        }
    }
}
