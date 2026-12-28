// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Mapping coordinates read off a host-rescaled screenshot back into the
//! driver's own returned screenshot space (trycua/cua#6138).
//!
//! `get_window_state` and `get_desktop_state` return a screenshot of size
//! `screenshot_width x screenshot_height` (after any driver-side resize from
//! the native capture). An embedding host, MCP client, or vision-model API may
//! downscale that image a second time before showing it to an agent (for
//! example `1099x696` -> `1005x636` to fit a ~640k-pixel budget). Coordinates
//! read off the smaller image drift toward the top-left if interpreted
//! directly in the driver's larger returned screenshot space.
//!
//! Callers and hosts that rescale a screenshot can pass
//! `coordinate_space: {"width": <seen_w>, "height": <seen_h>}` on coordinate
//! actions. This module tracks each session's latest actionable
//! delivered screenshot dimensions (and inspects the exact `capture_id`'s
//! encoded dimensions when one is supplied), validates and strips
//! `coordinate_space` at dispatch, and scales each axis from the caller's
//! declared space. Desktop and cropped images map straight to native input
//! units. Explicit capture ids always go through atomic admission in their
//! own encoded grid, independent of the latest delivered image.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::element_token::SESSION_SCOPED_SNAPSHOTS;
use crate::{
    capture_runtime::{CaptureService, CaptureTarget},
    command::{Call, Pixels},
    region::Region,
};

use crate::protocol::ToolResult;

/// The optional per-call action argument naming the pixel dimensions of the
/// rescaled screenshot that supplied the action's coordinates.
pub const COORDINATE_SPACE_ARG: &str = "coordinate_space";

/// Tools that accept [`COORDINATE_SPACE_ARG`].
pub const COORDINATE_SPACE_TOOLS: &[&str] =
    &["click", "hover", "drag", "scroll", "type_text", "press_key"];

/// Most window frames retained per session; the oldest entry is evicted past this.
const MAX_WINDOWS_PER_SESSION: usize = 128;

/// A caller-declared coordinate grid `(width, height)` with top-left origin.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CoordinateSpace {
    pub width: f64,
    pub height: f64,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct Frame {
    pub size: (f64, f64),
    pub native: (u32, u32),
    pub region: Option<Region>,
}
impl Frame {
    fn read(data: &Value, desktop: bool) -> Option<Self> {
        if data["screenshot_original_width"].is_null()
            != data["screenshot_original_height"].is_null()
            || data["screenshot_frame_valid"] == false
        {
            return None;
        }
        let side = |axis: &str| {
            let delivered = positive_f64(data.get(format!("screenshot_{axis}")))?;
            let original = match data.get(format!("screenshot_original_{axis}")) {
                None | Some(Value::Null) => delivered,
                other => positive_f64(other)?,
            };
            let native = if desktop && data["platform"] != "windows" {
                positive_f64(data.get(format!("screen_{axis}"))).unwrap_or(original)
            } else {
                original
            };
            Some((delivered, native as u32))
        };
        let ((width, w), (height, h)) = (side("width")?, side("height")?);
        let region = data
            .get("screenshot_region")
            .and_then(|r| serde_json::from_value(r.clone()).ok());
        Some(Self {
            size: (width, height),
            native: (w, h),
            region,
        })
    }
}

#[derive(Default)]
struct SessionFrames {
    desktop: Option<Frame>,
    windows: HashMap<(i64, u64), RecordedWindowFrame>,
    next_seq: u64,
}
struct RecordedWindowFrame {
    image: Frame,
    window_size: Option<(f64, f64)>,
    seq: u64,
}

impl SessionFrames {
    fn record_window(&mut self, args: &Value, data: &Value) {
        let pid = data["pid"].as_i64().or_else(|| args["pid"].as_i64());
        let window = data["window_id"]
            .as_u64()
            .or_else(|| args["window_id"].as_u64());
        let Some(key) = pid.zip(window) else { return };
        let window_size = window_bounds_size(data);
        if let Some(image) = Frame::read(data, false) {
            if !self.windows.contains_key(&key) && self.windows.len() >= MAX_WINDOWS_PER_SESSION {
                if let Some(oldest) = self
                    .windows
                    .iter()
                    .min_by_key(|(_, f)| f.seq)
                    .map(|(id, _)| *id)
                {
                    self.windows.remove(&oldest);
                }
            }
            self.next_seq = self.next_seq.wrapping_add(1);
            self.windows.insert(
                key,
                RecordedWindowFrame {
                    image,
                    window_size,
                    seq: self.next_seq,
                },
            );
        } else {
            let old = self.windows.get(&key).and_then(|f| f.window_size);
            let changed = old
                .zip(window_size)
                .is_some_and(|((w, h), (x, y))| (w - x).abs() >= 0.5 || (h - y).abs() >= 0.5);
            if changed
                || data.get("screenshot_error").is_some()
                || data["screenshot_frame_valid"] == false
            {
                self.windows.remove(&key);
            }
        }
    }
    fn image(&self, args: &Value, desktop: bool) -> Option<Frame> {
        if desktop {
            return self.desktop;
        }
        let (pid, window) = (args["pid"].as_i64(), args["window_id"].as_u64());
        if let Some(key) = pid.zip(window) {
            return self.windows.get(&key).map(|f| f.image);
        }
        if pid.is_none() && window.is_none() {
            return None;
        }
        let mut matches = self.windows.iter().filter_map(|(&(p, w), f)| {
            (pid.is_none_or(|id| id == p) && window.is_none_or(|id| id == w)).then_some(f.image)
        });
        let image = matches.next()?;
        matches
            .all(|f| {
                window.is_none()
                    && f.size == image.size
                    && image.region.is_none()
                    && f.region.is_none()
            })
            .then_some(image)
    }
}
#[derive(Default)]
pub(crate) struct Frames {
    inner: Mutex<SessionFrames>,
}
impl Frames {
    pub fn clear(&self) {
        *self.inner.lock().unwrap() = SessionFrames::default()
    }
    pub fn remember(&self, tool: &str, args: &Value, result: Option<&Value>) {
        if is_observation_only(args, result) {
            return;
        }
        let mut frames = self.inner.lock().unwrap();
        match tool {
            "get_window_state" => {
                if let Some(data) = result {
                    frames.record_window(args, data)
                }
            }
            "get_desktop_state" if args.get("metadata_only").is_none() => {
                frames.desktop = result.and_then(|data| Frame::read(data, true));
            }
            _ => {}
        }
    }

    pub(crate) fn frame(&self, args: &Value, desktop: bool) -> Option<Frame> {
        self.inner.lock().unwrap().image(args, desktop)
    }
    pub fn map(
        &self,
        tool: &str,
        args: &mut Value,
        id: &str,
        captures: &CaptureService,
        call: &mut Call,
    ) -> Result<(), ToolResult> {
        if !accepts(tool) || call.pixels == Pixels::Native {
            return Ok(());
        }
        let source = parse(tool, args)?;
        if let Some(object) = args.as_object_mut() {
            object.remove(COORDINATE_SPACE_ARG);
        }
        if tool != "drag" && !(args["x"].is_number() && args["y"].is_number()) {
            return Ok(());
        }
        if let Some(value) = args.get("capture_id") {
            if source.is_some() {
                let capture = value
                    .as_str()
                    .ok_or_else(|| invalid_arguments(tool, "capture_id must be a string"))?;
                // Unknown, expired and cross-session ids are refused at
                // admission with the same error as an unscaled action.
                if let Some(frame) = named_frame(captures, Some(id), capture, None) {
                    map_args(
                        tool,
                        args,
                        source,
                        Frame {
                            region: None,
                            ..frame
                        },
                        false,
                    )?;
                }
            }
            return Ok(());
        }
        let Some(frame) = self.frame(args, call.desktop_frame) else {
            if source.is_none() {
                return Ok(());
            }
            let reason = if call.desktop_frame {
                "desktop_never_read"
            } else {
                "window_never_read"
            };
            return Err(missing_context(
                format!("{tool}: no unambiguous screenshot for coordinate_space. Read the target first. {SESSION_SCOPED_SNAPSHOTS}"),
                reason, args["pid"].as_i64(),args["window_id"].as_u64(),
            ));
        };
        let native = call.desktop_frame || frame.region.is_some();
        if native || source.is_some() {
            map_args(tool, args, source, frame, native)?;
        }
        if native {
            call.pixels = Pixels::Native;
        }
        Ok(())
    }
}

/// Read-only, even for one-shot captures. The eventual action still admits
/// the id atomically against the live target and full native size.
pub(crate) fn named_frame(
    service: &CaptureService,
    session: Option<&str>,
    id: &str,
    target: Option<&CaptureTarget>,
) -> Option<Frame> {
    let binding = service.session_binding(session).ok()?;
    let image = service
        .read_for_perception(id.parse().ok()?, &binding)
        .ok()?;
    if target.is_some_and(|expected| expected != image.target()) {
        return None;
    }
    let dims = image.encoded_dimensions();
    let size = (f64::from(dims.width()), f64::from(dims.height()));
    let transform = image.screenshot_to_action();
    let (x, y) = transform.apply(0., 0.);
    let (w, h) = transform.apply(size.0, size.1);
    Some(Frame {
        size,
        native: image.native_size(),
        region: Some(Region {
            x,
            y,
            width: w - x,
            height: h - y,
        }),
    })
}
fn map_args(
    tool: &str,
    args: &mut Value,
    source: Option<CoordinateSpace>,
    frame: Frame,
    native: bool,
) -> Result<(), ToolResult> {
    let (width, height) = source.map_or(frame.size, |s| (s.width, s.height));
    let dest = if native {
        frame.region.unwrap_or_else(|| Region::full(frame.native))
    } else {
        Region {
            x: 0.,
            y: 0.,
            width: frame.size.0,
            height: frame.size.1,
        }
    };
    let bound = frame.region.is_some() || args.get("capture_id").is_some();
    let map = |x: f64, y: f64| -> Result<_, ToolResult> {
        let axis = |point: f64, side: f64, start: f64, span: f64| {
            let n = point.mul_add(span / side, start);
            if !n.is_finite() || frame.region.is_some() && !(0.0..side).contains(&point) {
                return Err(invalid_arguments(
                    tool,
                    "point lies outside the screenshot region",
                ));
            }
            Ok(if bound && point >= 0. && point < side {
                n.min((start + span).next_down())
            } else {
                n
            })
        };
        Ok((
            axis(x, width, dest.x, dest.width)?,
            axis(y, height, dest.y, dest.height)?,
        ))
    };
    for (a, b) in [("x", "y"), ("from_x", "from_y"), ("to_x", "to_y")] {
        if let Some((x, y)) = args[a].as_f64().zip(args[b].as_f64()) {
            let (nx, ny) = map(x, y)?;
            args[a] = json!(nx);
            args[b] = json!(ny);
        }
    }
    if let Some(path) = args.get_mut("path").and_then(Value::as_array_mut) {
        for pair in path {
            if pair.as_array().is_some_and(|p| p.len() == 2) {
                if let Some((x, y)) = pair[0].as_f64().zip(pair[1].as_f64()) {
                    *pair = json!(map(x, y)?);
                }
            }
        }
    }
    Ok(())
}

fn positive_f64(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|&v| v.is_finite() && v > 0.0)
}

fn window_bounds_size(structured: &Value) -> Option<(f64, f64)> {
    let bounds = structured.get("window_bounds")?;
    Some((
        positive_f64(bounds.get("width"))?,
        positive_f64(bounds.get("height"))?,
    ))
}

fn invalid_arguments(tool: &str, detail: impl Into<String>) -> ToolResult {
    let detail = detail.into();
    ToolResult::error(format!("{tool}: {detail}")).with_structured(json!({
        "code": "invalid_arguments",
        "tool": tool,
        "detail": detail,
    }))
}

fn missing_context(
    message: impl Into<String>,
    reason: &'static str,
    pid: Option<i64>,
    window_id: Option<u64>,
) -> ToolResult {
    let mut structured = json!({
        "code": "screenshot_context_missing",
        "reason": reason,
        "pid": pid,
        "window_id": window_id,
    });
    if matches!(
        reason,
        "window_never_read" | "desktop_never_read" | "session_missing"
    ) {
        structured["hint"] = json!(SESSION_SCOPED_SNAPSHOTS);
    }
    ToolResult::error(message.into()).with_structured(structured)
}

/// Whether `tool` accepts [`COORDINATE_SPACE_ARG`].
pub fn accepts(tool: &str) -> bool {
    COORDINATE_SPACE_TOOLS.contains(&tool)
}

/// The JSON schema of [`COORDINATE_SPACE_ARG`] (Vertex-AI compatible).
pub fn schema() -> Value {
    json!({
        "type": "object",
        "description": "Pixel dimensions of the screenshot image your coordinates were read from, \
            when a host or model client rescaled the image returned by get_window_state or \
            get_desktop_state. Omit when coordinates are already in the returned screenshot's \
            screenshot_width x screenshot_height space. The driver scales each axis from this \
            space into the returned screenshot before applying its own capture scale, preventing \
            drift from host-side resizing.",
        "required": ["width", "height"],
        "properties": {
            "width": {
                "type": "number",
                "minimum": 0,
                "description": "Positive width of the rescaled screenshot (or coordinate grid) in which x coordinates are measured."
            },
            "height": {
                "type": "number",
                "minimum": 0,
                "description": "Positive height of the rescaled screenshot (or coordinate grid) in which y coordinates are measured."
            }
        },
        "additionalProperties": false
    })
}

/// Parse and validate [`COORDINATE_SPACE_ARG`] before consent or lane
/// admission. Returns `Ok(None)` when absent.
pub fn parse(tool: &str, args: &Value) -> Result<Option<CoordinateSpace>, ToolResult> {
    let Some(value) = args.get(COORDINATE_SPACE_ARG) else {
        return Ok(None);
    };
    let Some(object) = value.as_object() else {
        return Err(invalid_arguments(
            tool,
            format!(
                "coordinate_space must be an object with positive width and height, got {value}"
            ),
        ));
    };
    for key in object.keys() {
        if key != "width" && key != "height" {
            return Err(invalid_arguments(
                tool,
                format!("coordinate_space has unknown field '{key}'; accepted: width, height"),
            ));
        }
    }
    let Some(width) = positive_f64(object.get("width")) else {
        return Err(invalid_arguments(
            tool,
            "coordinate_space.width must be a finite positive number",
        ));
    };
    let Some(height) = positive_f64(object.get("height")) else {
        return Err(invalid_arguments(
            tool,
            "coordinate_space.height must be a finite positive number",
        ));
    };
    Ok(Some(CoordinateSpace { width, height }))
}

/// Whether a read only shows pixels: it never becomes the frame an action's
/// coordinates are measured in.
fn is_observation_only(args: &Value, structured: Option<&Value>) -> bool {
    let flag = |value: &Value, key: &str| value.get(key).and_then(Value::as_bool) == Some(true);
    flag(args, "display_only") || structured.is_some_and(|s| flag(s, "display_only"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::command::Call;
    #[test]
    fn rescaled_desktop_frame_is_scoped_and_composes_with_native_pixels() {
        let frames = Frames::default();
        let other = Frames::default();
        let service = CaptureService::default();
        let screenshot = json!({"screenshot_width":1000,"screenshot_height":500,
                              "screenshot_original_width":2000,"screenshot_original_height":1500});
        frames.remember("get_desktop_state", &json!({}), Some(&screenshot));
        let point =
            json!({"scope":"desktop","x":25,"y":10,"coordinate_space":{"width":500,"height":250}});
        let map = |ring: &Frames| {
            let mut args = point.clone();
            let mut call = Call::parse(&args);
            ring.map("click", &mut args, "test", &service, &mut call)?;
            Ok::<_, ToolResult>(args)
        };
        let mapped = map(&frames).unwrap();
        assert_eq!(
            (mapped["x"].as_f64(), mapped["y"].as_f64()),
            (Some(100.), Some(60.))
        );
        assert!(mapped.get("coordinate_space").is_none());
        assert!(map(&other).is_err());
        frames.clear();
        assert!(map(&frames).is_err());
    }
    #[test]
    fn desktop_drag_maps_each_waypoint_once_and_skips_capture_bound_pixels() {
        let frames = Frames::default();
        let captures = CaptureService::default();
        let drag = json!({"scope":"desktop", "path":[[10,20],[15,25],[30,40]]});
        let map = |mut args: Value| {
            let mut call = Call::parse(&args);
            frames
                .map("drag", &mut args, "test", &captures, &mut call)
                .unwrap();
            (args, call.pixels)
        };
        assert_eq!(map(drag.clone()), (drag.clone(), Pixels::Screenshot));
        // A Retina desktop's native *input* is measured in points.
        frames.remember(
            "get_desktop_state",
            &json!({}),
            Some(&json!({
               "platform":"macos","screenshot_width":500,"screenshot_height":400,
               "screenshot_original_width":2000,"screenshot_original_height":1600,
               "screen_width":1000,"screen_height":800
            })),
        );
        let mut bound = drag.clone();
        bound["capture_id"] = json!("capture");
        assert_eq!(map(bound.clone()), (bound, Pixels::Screenshot));
        let (mapped, pixels) = map(drag);
        assert_eq!(pixels, Pixels::Native);
        assert_eq!(
            mapped["path"],
            json!([[20.0, 40.0], [30.0, 50.0], [60.0, 80.0]])
        );
    }

    #[test]
    fn native_pixels_never_inherit_the_screenshot_scale() {
        let frames = Frames::default();
        frames.remember(
            "get_window_state",
            &json!({"pid":5,"window_id":7}),
            Some(&json!({"screenshot_width":800,"screenshot_height":400})),
        );
        let mut args = json!({"pid":5,"window_id":7,"x":5,"y":11,"coordinate_space":{"width":400,"height":200}});
        let mut call = Call::parse(&args);
        call.pixels = crate::command::Pixels::Native;
        let service = CaptureService::default();
        frames
            .map("click", &mut args, "test", &service, &mut call)
            .unwrap();
        assert_eq!(args["x"], 5);
        call.pixels = crate::command::Pixels::Screenshot;
        frames
            .map("click", &mut args, "test", &service, &mut call)
            .unwrap();
        assert_eq!(args["x"].as_f64(), Some(10.));
        assert_eq!(args["y"].as_f64(), Some(22.));
    }

    #[test]
    fn drag_maps_every_waypoint_in_the_owning_window_frame() {
        let frames = Frames::default();
        let captures = CaptureService::default();
        frames.remember(
            "get_window_state",
            &json!({"pid":11,"window_id":22}),
            Some(&json!({"screenshot_width":1000,"screenshot_height":600})),
        );
        let mut drag = json!({
            "pid":11, "window_id":22, "coordinate_space":{"width":500,"height":300},
            "path":[[50,30],[100,90],[200,150]]
        });
        let mut call = Call::parse(&drag);
        frames
            .map("drag", &mut drag, "test", &captures, &mut call)
            .unwrap();
        assert_eq!(
            drag["path"],
            json!([[100.0, 60.0], [200.0, 180.0], [400.0, 300.0]])
        );
        assert!(drag.get("coordinate_space").is_none());
    }
}
