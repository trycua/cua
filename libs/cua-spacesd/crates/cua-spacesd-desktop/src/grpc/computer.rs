// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `cua.env.v1.ComputerService`: screenshots, pointer, keyboard, clipboard,
//! cursor position and displays.

use std::sync::{Arc, Mutex, MutexGuard};

use cua_driver_core::image_utils::{RgbaFrame, ScreenshotEncoding};
use cua_proto::env::v1::{
    computer_service_server::ComputerService, keyboard_request, pointer_request,
    screenshot_request, ClipboardContent, CoordinateSpace, Delivery, DeliveryReport, ErrorReason,
    GetClipboardRequest, GetClipboardResponse, GetCursorPositionRequest, GetCursorPositionResponse,
    ImageFormat, InputTarget, KeyboardRequest, KeyboardResponse, ListDisplaysRequest,
    ListDisplaysResponse, MouseButton, PixelSize, Point, PointerRequest, PointerResponse,
    PrincipalKind, Rect, ScreenshotRequest, ScreenshotResponse, ScrollUnit, SetClipboardRequest,
    SetClipboardResponse, TextEntryMode,
};
use cua_spacesd_session::media::leases::LeaseConflict;
use tonic::{Code, Request, Response, Status};

use super::backend::{
    CapturedImage, ClipboardData, DeliveryRequest, DeliveryResult, DeliveryUsed, KeyAction,
    PointerAction, WindowRecord, MAX_CLIPBOARD_IMAGE_BYTES,
};
use super::caller_principal;
use super::status::{self, invalid, join_error, provider};
use super::{
    keys, proto_display, random_id, DesktopState, ScreenshotRecord, ScreenshotSource,
    SCREENSHOT_HISTORY,
};

#[derive(Clone)]
pub(crate) struct Computer(pub Arc<DesktopState>);

/// A viewer ticket reaches the clipboard only with the clipboard grant.
/// Returns the grant (for confining clipboard file paths).
fn viewer_clipboard_allowed<T>(
    request: &Request<T>,
) -> Result<Option<Arc<cua_spacesd_server::ViewerGrant>>, Status> {
    match cua_spacesd_server::caller(request).viewer {
        Some(grant) if !grant.clipboard => Err(status::status(
            Code::PermissionDenied,
            ErrorReason::PermissionDenied,
            "viewer ticket: clipboard access was not granted",
        )),
        other => Ok(other),
    }
}

/// Content and generation belong to one desktop backend. The enclosing mutex
/// also serializes backend reads/writes with their generation updates.
pub(crate) struct ClipboardState {
    generation: u64,
    hash: Option<u64>,
}

impl Default for ClipboardState {
    fn default() -> Self {
        Self {
            generation: 1,
            hash: None,
        }
    }
}

fn next_generation(generation: u64) -> u64 {
    generation.wrapping_add(1).max(1)
}

fn lock_clipboard(mutex: &Mutex<ClipboardState>) -> MutexGuard<'_, ClipboardState> {
    mutex.lock().unwrap_or_else(|e| {
        let mut g = e.into_inner();
        g.hash = None;
        mutex.clear_poison();
        g
    })
}

impl ClipboardState {
    fn observe(&mut self, hash: u64) -> u64 {
        if self.hash.is_some_and(|previous| previous != hash) {
            self.generation = next_generation(self.generation);
        }
        self.hash = Some(hash);
        self.generation
    }

    fn written(&mut self, hash: u64) -> u64 {
        self.generation = next_generation(self.generation);
        self.hash = Some(hash);
        self.generation
    }
}

fn clipboard_hash(data: &ClipboardData) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    data.hash(&mut hasher);
    hasher.finish()
}

/// Pixels per wheel line for `SCROLL_UNIT_PIXEL`.
const PIXELS_PER_LINE: f64 = 40.0;

/// x, y, width, height in global logical points.
type Bounds = (f64, f64, f64, f64);

async fn blocking<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Status> + Send + 'static,
) -> Result<T, Status> {
    tokio::task::spawn_blocking(work)
        .await
        .map_err(join_error)?
}

fn delivery_request(value: i32) -> DeliveryRequest {
    match Delivery::try_from(value).unwrap_or(Delivery::Unspecified) {
        Delivery::Background => DeliveryRequest::Background,
        Delivery::Foreground => DeliveryRequest::Foreground,
        Delivery::Auto | Delivery::Unspecified => DeliveryRequest::Auto,
    }
}

fn report(result: DeliveryResult) -> DeliveryReport {
    DeliveryReport {
        delivery: match result.delivery {
            DeliveryUsed::Background => Delivery::Background as i32,
            DeliveryUsed::Foreground => Delivery::Foreground as i32,
        },
        focus_changed: result.focus_changed,
        pointer_moved: result.pointer_moved,
        detail: result.detail,
    }
}

fn button_name(value: i32) -> String {
    match MouseButton::try_from(value).unwrap_or(MouseButton::Unspecified) {
        MouseButton::Right => "right",
        MouseButton::Middle => "middle",
        MouseButton::Back => "back",
        MouseButton::Forward => "forward",
        MouseButton::Left | MouseButton::Unspecified => "left",
    }
    .into()
}

/// Longest `PointerDrag.path`: the pointer is held for the whole gesture.
const MAX_DRAG_POINTS: usize = 4096;

// Everything here but `lease` reads the desktop, which may be slow or hung:
// call it from [`blocking`] only.
impl Computer {
    fn target_window(&self, target: &InputTarget) -> Result<Option<WindowRecord>, Status> {
        target
            .window
            .as_ref()
            .map(|window| self.0.find_window(window))
            .transpose()
    }

    fn display_bounds(&self, display_id: &str) -> Result<(String, Bounds), Status> {
        let displays = self.0.backend.displays().map_err(provider)?;
        let display = displays
            .iter()
            .find(|display| {
                display.id == display_id
                    || ((display_id.is_empty() || display_id == "primary") && display.primary)
            })
            .or_else(|| {
                (display_id.is_empty() || display_id == "primary")
                    .then(|| displays.first())
                    .flatten()
            })
            .ok_or_else(|| status::not_found(format!("unknown display {display_id}")))?;
        Ok((display.id.clone(), display.bounds))
    }

    /// Convert a point in the request's coordinate space to global logical
    /// points.
    fn to_screen(
        &self,
        target: &InputTarget,
        window: Option<&WindowRecord>,
        point: &Point,
    ) -> Result<(f64, f64), Status> {
        if !point.x.is_finite() || !point.y.is_finite() {
            return Err(invalid("coordinates must be finite"));
        }
        match CoordinateSpace::try_from(target.space).unwrap_or(CoordinateSpace::Unspecified) {
            CoordinateSpace::Unspecified | CoordinateSpace::Screen => Ok((point.x, point.y)),
            CoordinateSpace::Window => {
                let window =
                    window.ok_or_else(|| invalid("COORDINATE_SPACE_WINDOW needs target.window"))?;
                Ok((window.bounds.0 + point.x, window.bounds.1 + point.y))
            }
            CoordinateSpace::Normalized => {
                if !(0.0..=1.0).contains(&point.x) || !(0.0..=1.0).contains(&point.y) {
                    return Err(invalid("normalized coordinates must be within [0, 1]"));
                }
                let bounds = match window {
                    Some(window) => window.bounds,
                    None => self.display_bounds(&target.display_id)?.1,
                };
                Ok((bounds.0 + point.x * bounds.2, bounds.1 + point.y * bounds.3))
            }
            CoordinateSpace::Screenshot => {
                let record = self
                    .0
                    .screenshots
                    .lock()
                    .unwrap()
                    .iter()
                    .find(|record| record.id == target.screenshot_id)
                    .cloned()
                    .ok_or_else(|| {
                        status::status(
                            Code::FailedPrecondition,
                            ErrorReason::StaleGeometry,
                            "unknown or expired screenshot_id",
                        )
                    })?;
                let current = match &record.source {
                    ScreenshotSource::Display(id) => {
                        self.display_bounds(id).map(|(_, bounds)| bounds).ok()
                    }
                    ScreenshotSource::Window(handle) => self
                        .0
                        .backend
                        .windows()
                        .ok()
                        .and_then(|windows| {
                            windows
                                .into_iter()
                                .find(|window| &window.handle.0 == handle)
                        })
                        .map(|window| window.bounds),
                };
                let then = record.source_bounds;
                if current.is_none_or(|now| {
                    [
                        now.0 - then.0,
                        now.1 - then.1,
                        now.2 - then.2,
                        now.3 - then.3,
                    ]
                    .iter()
                    .any(|change| change.abs() > 0.5)
                }) {
                    return Err(status::status(
                        Code::FailedPrecondition,
                        ErrorReason::StaleGeometry,
                        "the screenshot's source moved or changed size since it was taken",
                    ));
                }
                let (x, y, width, height) = record.logical_bounds;
                let scale_x = width / f64::from(record.image_size.0.max(1));
                let scale_y = height / f64::from(record.image_size.1.max(1));
                Ok((x + point.x * scale_x, y + point.y * scale_y))
            }
        }
    }

    /// Where a pointer action starts, and the action in screen points.
    fn resolve_pointer(
        &self,
        target: &InputTarget,
        window: Option<&WindowRecord>,
        action: pointer_request::Action,
    ) -> Result<((f64, f64), PointerAction), Status> {
        let current = self.0.backend.cursor_position().map_err(provider)?;
        let point_or_current = |point: &Option<Point>| -> Result<(f64, f64), Status> {
            match point {
                Some(point) => self.to_screen(target, window, point),
                None => Ok(current),
            }
        };
        Ok(match action {
            pointer_request::Action::Click(click) => (
                point_or_current(&click.position)?,
                PointerAction::Click {
                    button: button_name(click.button),
                    count: click.count.clamp(1, 3),
                    modifiers: keys::modifier_names(&click.modifiers),
                },
            ),
            pointer_request::Action::Move(movement) => {
                (point_or_current(&movement.position)?, PointerAction::Move)
            }
            pointer_request::Action::Down(down) => (
                point_or_current(&down.position)?,
                PointerAction::Down {
                    button: button_name(down.button),
                },
            ),
            pointer_request::Action::Up(up) => (
                point_or_current(&up.position)?,
                PointerAction::Up {
                    button: button_name(up.button),
                },
            ),
            pointer_request::Action::Drag(drag) => {
                let from = point_or_current(&drag.from)?;
                let to = drag.to.as_ref().ok_or_else(|| invalid("drag needs `to`"))?;
                if drag.path.len() > MAX_DRAG_POINTS {
                    return Err(status::status(
                        Code::InvalidArgument,
                        ErrorReason::LimitExceeded,
                        format!("a drag path has at most {MAX_DRAG_POINTS} points"),
                    ));
                }
                let mut path = Vec::new();
                for point in &drag.path {
                    path.push(self.to_screen(target, window, point)?);
                }
                let end = self.to_screen(target, window, to)?;
                if path.is_empty() {
                    // Intermediate moves so drag-aware surfaces see a gesture.
                    for step in 1..10 {
                        let t = f64::from(step) / 10.0;
                        path.push((from.0 + (end.0 - from.0) * t, from.1 + (end.1 - from.1) * t));
                    }
                }
                path.push(end);
                (
                    from,
                    PointerAction::Drag {
                        path,
                        button: button_name(drag.button),
                        modifiers: keys::modifier_names(&drag.modifiers),
                    },
                )
            }
            pointer_request::Action::Scroll(scroll) => {
                if !scroll.delta_x.is_finite() || !scroll.delta_y.is_finite() {
                    return Err(invalid("scroll deltas must be finite"));
                }
                let divisor =
                    match ScrollUnit::try_from(scroll.unit).unwrap_or(ScrollUnit::Unspecified) {
                        ScrollUnit::Pixel => PIXELS_PER_LINE,
                        _ => 1.0,
                    };
                (
                    point_or_current(&scroll.position)?,
                    PointerAction::Scroll {
                        dx: scroll.delta_x / divisor,
                        dy: scroll.delta_y / divisor,
                    },
                )
            }
        })
    }

    fn lease(
        &self,
        request_principal: &Option<cua_proto::env::v1::Principal>,
        window: Option<&WindowRecord>,
    ) -> Result<(), Status> {
        let Some(window) = window else {
            return Ok(());
        };
        let (id, name) = request_principal
            .as_ref()
            .map(|principal| (principal.id.clone(), principal.display_name.clone()))
            .unwrap_or_else(|| ("anonymous".into(), "Anonymous".into()));
        match self
            .0
            .leases
            .acquire(&format!("window:{}", window.handle.0), &id, &name)
        {
            Ok(_) => Ok(()),
            Err(LeaseConflict {
                holder_name,
                retry_after,
                ..
            }) => Err(status::status_with(
                Code::Aborted,
                ErrorReason::RateLimited,
                format!("input to this window is leased to {holder_name}"),
                "",
                &[
                    ("retry_after_ms", retry_after.as_millis().to_string()),
                    ("lease_holder", holder_name),
                ],
            )),
        }
    }

    fn publish_agent_cursor(
        &self,
        principal: &Option<cua_proto::env::v1::Principal>,
        window: Option<&WindowRecord>,
        point: (f64, f64),
    ) {
        let Some(principal) = principal else {
            return;
        };
        if principal.kind != PrincipalKind::Agent as i32 {
            return;
        }
        let (display_id, bounds) = match self.display_bounds("primary") {
            Ok(display) => display,
            Err(_) => return,
        };
        let (normalized, handle) = match window {
            Some(window) => (
                (
                    (point.0 - window.bounds.0) / window.bounds.2.max(1.0),
                    (point.1 - window.bounds.1) / window.bounds.3.max(1.0),
                ),
                Some((window.handle.0.clone(), window.epoch.0)),
            ),
            None => (
                (
                    (point.0 - bounds.0) / bounds.2.max(1.0),
                    (point.1 - bounds.1) / bounds.3.max(1.0),
                ),
                None,
            ),
        };
        let name = if principal.display_name.is_empty() {
            principal.id.clone()
        } else {
            principal.display_name.clone()
        };
        self.0
            .presence
            .agent_cursor(&principal.id, &name, &display_id, handle, normalized);
    }
}

/// Encode tightly packed top-down BGRA with the shared driver encoder, which
/// reads it in place and spreads a large frame over several threads.
fn encode_image(
    bgra: Vec<u8>,
    (width, height): (u32, u32),
    format: ImageFormat,
    quality: u32,
) -> Result<(Vec<u8>, ImageFormat), Status> {
    let (encoding, format) = match format {
        ImageFormat::Jpeg => {
            let quality = if quality == 0 {
                80
            } else {
                quality.clamp(1, 100)
            } as u8;
            (ScreenshotEncoding::Jpeg { quality }, ImageFormat::Jpeg)
        }
        // WebP encoding is not bundled; PNG is returned and reported.
        _ => (ScreenshotEncoding::Png, ImageFormat::Png),
    };
    let encoded = RgbaFrame::from_bgra(bgra, width, height)
        .and_then(|frame| frame.encode_pixels(encoding))
        .map_err(|error| {
            status::status(Code::Internal, ErrorReason::Internal, error.to_string())
        })?;
    Ok((encoded.bytes, format))
}

fn crop(image: &CapturedImage, region: &Rect) -> Result<CapturedImage, Status> {
    let (bx, by, bw, bh) = image.logical_bounds;
    let scale_x = f64::from(image.width) / bw.max(1.0);
    let scale_y = f64::from(image.height) / bh.max(1.0);
    let x0 = (region.x * scale_x).floor().max(0.0) as u32;
    let y0 = (region.y * scale_y).floor().max(0.0) as u32;
    let x1 = ((region.x + region.width) * scale_x)
        .ceil()
        .min(f64::from(image.width)) as u32;
    let y1 = ((region.y + region.height) * scale_y)
        .ceil()
        .min(f64::from(image.height)) as u32;
    if x1 <= x0 || y1 <= y0 {
        return Err(invalid("region is empty or outside the source"));
    }
    let width = x1 - x0;
    let height = y1 - y0;
    let row_bytes = width as usize * 4;
    let mut bgra = Vec::with_capacity(row_bytes * height as usize);
    for row in y0 as usize..y1 as usize {
        let start = (row * image.width as usize + x0 as usize) * 4;
        bgra.extend_from_slice(&image.bgra[start..start + row_bytes]);
    }
    Ok(CapturedImage {
        bgra,
        width,
        height,
        logical_bounds: (
            bx + f64::from(x0) / scale_x,
            by + f64::from(y0) / scale_y,
            f64::from(width) / scale_x,
            f64::from(height) / scale_y,
        ),
        display_id: image.display_id.clone(),
    })
}

#[tonic::async_trait]
impl ComputerService for Computer {
    async fn screenshot(
        &self,
        request: Request<ScreenshotRequest>,
    ) -> Result<Response<ScreenshotResponse>, Status> {
        // The access log says whether this was a thumbnail or a screen
        // read (the auth layer leaves screenshots to us).
        cua_spacesd_server::auth::record_screenshot(&request, request.get_ref().max_dimension);
        let request = request.into_inner();
        let format = ImageFormat::try_from(request.format).unwrap_or(ImageFormat::Png);
        let this = self.clone();
        let ((source, bounds), captured, native, encoded, encoded_format) = blocking(move || {
            let backend = &this.0.backend;
            let (source, captured) = match &request.source {
                Some(screenshot_request::Source::Window(reference)) => {
                    let window = this.0.find_window(reference)?;
                    let captured = backend.capture_window(&window);
                    (ScreenshotSource::Window(window.handle.0), captured)
                }
                other => {
                    let id = match other {
                        Some(screenshot_request::Source::DisplayId(id)) => id.as_str(),
                        _ => "primary",
                    };
                    let id = this.display_bounds(id)?.0;
                    let captured = backend.capture_display(&id);
                    (ScreenshotSource::Display(id), captured)
                }
            };
            let mut captured = captured.map_err(provider)?;
            let bounds = captured.logical_bounds;
            if let Some(region) = &request.region {
                captured = crop(&captured, region)?;
            }
            let native = (captured.width, captured.height);
            if request.max_dimension > 0
                && captured.width.max(captured.height) > request.max_dimension
            {
                let long = captured.width.max(captured.height);
                let width = (u64::from(captured.width) * u64::from(request.max_dimension)
                    / u64::from(long))
                .max(1) as u32;
                let height = (u64::from(captured.height) * u64::from(request.max_dimension)
                    / u64::from(long))
                .max(1) as u32;
                captured.bgra = cua_spacesd_session::media::encoder::downscale_bgra(
                    &captured.bgra,
                    captured.width,
                    captured.height,
                    captured.width * 4,
                    width,
                    height,
                );
                captured.width = width;
                captured.height = height;
            }
            let (encoded, encoded_format) = encode_image(
                std::mem::take(&mut captured.bgra),
                (captured.width, captured.height),
                format,
                request.quality,
            )?;
            Ok(((source, bounds), captured, native, encoded, encoded_format))
        })
        .await?;
        let id = random_id("shot");
        {
            let mut screenshots = self.0.screenshots.lock().unwrap();
            screenshots.push_back(ScreenshotRecord {
                id: id.clone(),
                logical_bounds: captured.logical_bounds,
                source_bounds: bounds,
                image_size: (captured.width, captured.height),
                source,
            });
            while screenshots.len() > SCREENSHOT_HISTORY {
                screenshots.pop_front();
            }
        }
        let (x, y, width, height) = captured.logical_bounds;
        Ok(Response::new(ScreenshotResponse {
            image: encoded,
            format: encoded_format as i32,
            image_size: Some(PixelSize {
                width: captured.width,
                height: captured.height,
            }),
            native_size: Some(PixelSize {
                width: native.0,
                height: native.1,
            }),
            scale: f64::from(captured.width) / width.max(1.0),
            logical_bounds: Some(Rect {
                x,
                y,
                width,
                height,
            }),
            screenshot_id: id,
            display_id: captured.display_id,
            captured_at: Some(super::timestamp(std::time::SystemTime::now())),
        }))
    }

    async fn pointer(
        &self,
        request: Request<PointerRequest>,
    ) -> Result<Response<PointerResponse>, Status> {
        let principal = caller_principal(&request);
        let request = request.into_inner();
        let target = request.target.unwrap_or_default();
        let delivery = delivery_request(target.delivery);
        let action = request
            .action
            .ok_or_else(|| invalid("pointer action is required"))?;
        let this = self.clone();
        let (window, point, action) = blocking(move || {
            let window = this.target_window(&target)?;
            let (point, action) = this.resolve_pointer(&target, window.as_ref(), action)?;
            Ok((window, point, action))
        })
        .await?;
        self.lease(&principal, window.as_ref())?;
        let state = self.0.clone();
        let window_for_call = window.clone();
        let rests_at = match &action {
            PointerAction::Drag { path, .. } => path.last().copied().unwrap_or(point),
            _ => point,
        };
        // Presence: this principal now drives the pointer.
        let announced = self
            .0
            .activity
            .announce(principal.as_ref().map(|p| p.id.as_str()).unwrap_or(""))
            .at(Some(rests_at));
        let result = blocking(move || {
            let _guard = announced.acquire_blocking();
            state
                .backend
                .pointer(window_for_call.as_ref(), delivery, point, &action)
                .map_err(provider)
        })
        .await?;
        let end_point = point;
        let this = self.clone();
        let cursor = blocking(move || {
            this.publish_agent_cursor(&principal, window.as_ref(), end_point);
            this.0.backend.cursor_position().map_err(provider)
        })
        .await?;
        Ok(Response::new(PointerResponse {
            report: Some(report(result)),
            cursor_position: Some(Point {
                x: cursor.0,
                y: cursor.1,
            }),
        }))
    }

    async fn keyboard(
        &self,
        request: Request<KeyboardRequest>,
    ) -> Result<Response<KeyboardResponse>, Status> {
        let principal = caller_principal(&request);
        let request = request.into_inner();
        let target = request.target.unwrap_or_default();
        let delivery = delivery_request(target.delivery);
        let window = {
            let this = self.clone();
            blocking(move || this.target_window(&target)).await?
        };
        let unknown_key = || invalid("unknown or unsupported key");
        let action = match request
            .action
            .ok_or_else(|| invalid("keyboard action is required"))?
        {
            keyboard_request::Action::Type(typed) => {
                if typed.text.len() > 64 * 1024 {
                    return Err(status::status(
                        Code::InvalidArgument,
                        ErrorReason::LimitExceeded,
                        "text exceeds 64 KiB",
                    ));
                }
                KeyAction::Type {
                    text: typed.text,
                    insert: TextEntryMode::try_from(typed.mode).ok() == Some(TextEntryMode::Insert),
                }
            }
            keyboard_request::Action::Press(press) => KeyAction::Press {
                key: press
                    .key
                    .as_ref()
                    .and_then(keys::key_input_name)
                    .ok_or_else(unknown_key)?,
                modifiers: keys::modifier_names(&press.modifiers),
                repeat: press.repeat.clamp(1, 100),
            },
            keyboard_request::Action::Hotkey(hotkey) => {
                let keys = hotkey
                    .keys
                    .iter()
                    .map(keys::key_input_name)
                    .collect::<Option<Vec<_>>>()
                    .ok_or_else(unknown_key)?;
                if keys.is_empty() {
                    return Err(invalid("hotkey needs at least one key"));
                }
                KeyAction::Hotkey { keys }
            }
            keyboard_request::Action::Down(down) => KeyAction::Down {
                key: down
                    .key
                    .as_ref()
                    .and_then(keys::key_input_name)
                    .ok_or_else(unknown_key)?,
            },
            keyboard_request::Action::Up(up) => KeyAction::Up {
                key: up
                    .key
                    .as_ref()
                    .and_then(keys::key_input_name)
                    .ok_or_else(unknown_key)?,
            },
        };
        self.lease(&principal, window.as_ref())?;
        let state = self.0.clone();
        let announced = self
            .0
            .activity
            .announce(principal.as_ref().map(|p| p.id.as_str()).unwrap_or(""));
        let result = blocking(move || {
            let _guard = announced.acquire_blocking();
            state
                .backend
                .keyboard(window.as_ref(), delivery, &action)
                .map_err(provider)
        })
        .await?;
        Ok(Response::new(KeyboardResponse {
            report: Some(report(result)),
        }))
    }

    async fn get_clipboard(
        &self,
        request: Request<GetClipboardRequest>,
    ) -> Result<Response<GetClipboardResponse>, Status> {
        viewer_clipboard_allowed(&request)?;
        let state = self.0.clone();
        let (data, generation) = blocking(move || {
            let mut clipboard = lock_clipboard(&state.clipboard);
            let data = state.backend.clipboard_get().map_err(provider)?;
            let generation = clipboard.observe(clipboard_hash(&data));
            Ok((data, generation))
        })
        .await?;
        Ok(Response::new(GetClipboardResponse {
            content: Some(ClipboardContent {
                text: data.text,
                file_paths: data.files,
                image_png: data.image_png,
            }),
            generation,
        }))
    }

    async fn set_clipboard(
        &self,
        request: Request<SetClipboardRequest>,
    ) -> Result<Response<SetClipboardResponse>, Status> {
        let viewer = viewer_clipboard_allowed(&request)?;
        let content = request.into_inner().content.unwrap_or_default();
        if content
            .image_png
            .as_ref()
            .is_some_and(|png| png.len() > MAX_CLIPBOARD_IMAGE_BYTES)
        {
            return Err(status::status(
                Code::InvalidArgument,
                ErrorReason::LimitExceeded,
                "clipboard image exceeds 16 MiB",
            ));
        }
        if content
            .text
            .as_ref()
            .is_some_and(|text| text.len() > 1024 * 1024)
        {
            return Err(status::status(
                Code::InvalidArgument,
                ErrorReason::LimitExceeded,
                "clipboard text exceeds 1 MiB",
            ));
        }
        for path in &content.file_paths {
            if !std::path::Path::new(path).is_absolute() {
                return Err(invalid("clipboard file paths must be absolute"));
            }
            if let Some(grant) = viewer.as_deref() {
                cua_spacesd_server::filesystem::confine(grant, path.into())?;
            }
        }
        let state = self.0.clone();
        let data = ClipboardData {
            text: content.text,
            files: content.file_paths,
            image_png: content.image_png,
        };
        let generation = blocking(move || {
            let mut clipboard = lock_clipboard(&state.clipboard);
            let canonical = state.backend.clipboard_set(data).map_err(provider)?;
            Ok(clipboard.written(clipboard_hash(&canonical)))
        })
        .await?;
        Ok(Response::new(SetClipboardResponse { generation }))
    }

    async fn get_cursor_position(
        &self,
        _request: Request<GetCursorPositionRequest>,
    ) -> Result<Response<GetCursorPositionResponse>, Status> {
        let state = self.0.clone();
        let (position, displays) = blocking(move || {
            Ok((
                state.backend.cursor_position().map_err(provider)?,
                state.backend.displays().map_err(provider)?,
            ))
        })
        .await?;
        let display_id = displays
            .iter()
            .find(|display| {
                let (x, y, width, height) = display.bounds;
                position.0 >= x
                    && position.1 >= y
                    && position.0 < x + width
                    && position.1 < y + height
            })
            .map(|display| display.id.clone())
            .unwrap_or_default();
        Ok(Response::new(GetCursorPositionResponse {
            position: Some(Point {
                x: position.0,
                y: position.1,
            }),
            display_id,
        }))
    }

    async fn list_displays(
        &self,
        _request: Request<ListDisplaysRequest>,
    ) -> Result<Response<ListDisplaysResponse>, Status> {
        let state = self.0.clone();
        let displays = blocking(move || state.backend.displays().map_err(provider)).await?;
        Ok(Response::new(ListDisplaysResponse {
            displays: displays.into_iter().map(proto_display).collect(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_generation_wraps_past_zero() {
        let mut state = ClipboardState {
            generation: u64::MAX,
            hash: Some(1),
        };
        assert_eq!(state.observe(2), 1);
        assert_eq!(state.observe(2), 1);

        state.generation = u64::MAX;
        assert_eq!(state.written(3), 1);
        assert_eq!(state.written(3), 2);
    }

    /// A frame below and one above the size that is encoded on several threads.
    const SIZES: [(u32, u32); 2] = [(33, 17), (1203, 451)];

    /// BGRA with every alpha value, and the RGBA it stands for.
    fn pixels((width, height): (u32, u32)) -> (Vec<u8>, Vec<u8>) {
        let bgra = (0..height)
            .flat_map(|y| {
                (0..width).map(move |x| [x as u8, (x / 7 + y) as u8, y as u8, (x ^ y) as u8])
            })
            .collect::<Vec<_>>();
        let rgba = bgra.iter().map(|&[b, g, r, a]| [r, g, b, a]);
        (bgra.concat(), rgba.collect::<Vec<_>>().concat())
    }

    #[test]
    fn a_png_screenshot_keeps_every_pixel_and_its_alpha() {
        for size in SIZES {
            let (bgra, rgba) = pixels(size);
            // WebP is not bundled: PNG is returned and reported.
            for format in [ImageFormat::Png, ImageFormat::Webp] {
                let (png, reported) = encode_image(bgra.clone(), size, format, 0).unwrap();
                assert_eq!(reported, ImageFormat::Png);
                let decoded = image::load_from_memory_with_format(&png, image::ImageFormat::Png);
                let decoded = decoded.unwrap().into_rgba8();
                assert_eq!(decoded.dimensions(), size);
                assert!(decoded.into_raw() == rgba, "{size:?} {format:?}");
            }
        }
    }

    #[test]
    fn a_jpeg_screenshot_has_the_bytes_of_the_plain_codec() {
        for size in SIZES {
            let (bgra, rgba) = pixels(size);
            let rgba = image::RgbaImage::from_raw(size.0, size.1, rgba).unwrap();
            let rgb = image::DynamicImage::ImageRgba8(rgba).into_rgb8();
            // An omitted quality is 80, and one past the scale is 100.
            for (requested, used) in [(0, 80), (1, 1), (100, 100), (400, 100)] {
                let (jpeg, reported) =
                    encode_image(bgra.clone(), size, ImageFormat::Jpeg, requested).unwrap();
                assert_eq!(reported, ImageFormat::Jpeg);
                let mut plain = Vec::new();
                image::codecs::jpeg::JpegEncoder::new_with_quality(&mut plain, used)
                    .encode_image(&rgb)
                    .unwrap();
                assert!(jpeg == plain, "{size:?} at quality {requested}");
            }
        }
    }

    #[test]
    fn a_capture_of_the_wrong_length_is_an_internal_error() {
        for format in [ImageFormat::Png, ImageFormat::Jpeg] {
            let refused = encode_image(vec![0; 4 * 4 * 4 - 1], (4, 4), format, 0).unwrap_err();
            assert_eq!(refused.code(), Code::Internal);
        }
    }
}
