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
//! declared space into the driver's returned screenshot space before
//! `desktop_capture_scale` and the platform adapter apply their own
//! screenshot-to-native scaling.

use std::collections::HashMap;
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::capture_runtime::CaptureService;
use crate::element_token::SESSION_SCOPED_SNAPSHOTS;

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

#[derive(Clone, Copy, Debug)]
struct RecordedWindowFrame {
    width: f64,
    height: f64,
    window_size: Option<(f64, f64)>,
    seq: u64,
}

#[derive(Default)]
struct SessionFrames {
    scale: Option<(f64, f64)>,
    next_seq: u64,
    windows: HashMap<(i64, u64), RecordedWindowFrame>,
    desktop: Option<(f64, f64)>,
}

impl SessionFrames {
    fn next_seq(&mut self) -> u64 {
        self.next_seq = self.next_seq.wrapping_add(1);
        self.next_seq
    }

    fn insert_window(
        &mut self,
        pid: i64,
        window_id: u64,
        width: f64,
        height: f64,
        window_size: Option<(f64, f64)>,
    ) {
        let key = (pid, window_id);
        if !self.windows.contains_key(&key) && self.windows.len() >= MAX_WINDOWS_PER_SESSION {
            if let Some(oldest) = self
                .windows
                .iter()
                .min_by_key(|(_, frame)| frame.seq)
                .map(|(k, _)| *k)
            {
                self.windows.remove(&oldest);
            }
        }
        let seq = self.next_seq();
        self.windows.insert(
            key,
            RecordedWindowFrame {
                width,
                height,
                window_size,
                seq,
            },
        );
    }
}
#[derive(Default)]
pub(crate) struct Frames {
    inner: Mutex<SessionFrames>,
}
impl Frames {
    pub fn clear(&self) {
        *self.inner.lock().unwrap() = SessionFrames::default();
    }
    pub fn remember(&self, tool: &str, args: &Value, result: Option<&Value>) {
        if is_observation_only(args, result) {
            return;
        }
        let mut frames = self.inner.lock().unwrap();
        match tool {
            "get_window_state" => record_window_state(&mut frames, args, result),
            "get_desktop_state" if args.get("metadata_only").is_none() => {
                frames.desktop = result.and_then(|s| {
                    positive_f64(s.get("screenshot_width"))
                        .zip(positive_f64(s.get("screenshot_height")))
                });
                frames.scale = crate::desktop_capture_scale::factor(result);
            }
            _ => {}
        }
    }
    pub fn map(
        &self,
        tool: &str,
        args: &mut Value,
        id: &str,
        captures: &CaptureService,
        call: &mut crate::command::Call,
    ) -> Result<(), ToolResult> {
        if call.pixels == crate::command::Pixels::Native {
            return Ok(());
        }
        let frames = self.inner.lock().unwrap();
        if accepts(tool) {
            if let Some(space) = parse(tool, args)? {
                map_args(tool, args, captures, space, id, &frames)?
            }
        }
        call.desktop_read = crate::desktop_capture_scale::map_desktop_args(args, frames.scale);
        Ok(())
    }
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

fn record_window_state(entry: &mut SessionFrames, args: &Value, structured: Option<&Value>) {
    if is_observation_only(args, structured) {
        return;
    }
    let Some(structured) = structured else {
        return;
    };
    let pid = structured
        .get("pid")
        .and_then(Value::as_i64)
        .or_else(|| args.get("pid").and_then(Value::as_i64));
    let window_id = structured
        .get("window_id")
        .and_then(Value::as_u64)
        .or_else(|| args.get("window_id").and_then(Value::as_u64));
    let (Some(pid), Some(window_id)) = (pid, window_id) else {
        return;
    };
    let window_size = window_bounds_size(structured);
    let shot = positive_f64(structured.get("screenshot_width"))
        .zip(positive_f64(structured.get("screenshot_height")));
    if let Some((width, height)) = shot {
        entry.insert_window(pid, window_id, width, height, window_size);
        return;
    }

    let screenshot_failed = structured.get("screenshot_error").is_some()
        || structured.get("screenshot_frame_valid") == Some(&Value::Bool(false));
    if screenshot_failed {
        entry.windows.remove(&(pid, window_id));
        return;
    }
    // Keep the prior screenshot frame across reads that omitted a screenshot
    // (explicit `include_screenshot: false` or a cheap `since` re-read) only
    // while the window size did not change (if the backend's Observations
    // dropped it, the backend itself refuses with screenshot_context_missing).
    if let Some(now) = window_size {
        if let Some(previous) = entry.windows.get(&(pid, window_id)) {
            if let Some(then) = previous.window_size {
                if (then.0 - now.0).abs() >= 0.5 || (then.1 - now.1).abs() >= 0.5 {
                    entry.windows.remove(&(pid, window_id));
                }
            }
        }
    }
}

fn coordinate_pairs(tool: &str) -> &'static [(&'static str, &'static str)] {
    match tool {
        "drag" => &[("from_x", "from_y"), ("to_x", "to_y")],
        _ => &[("x", "y")],
    }
}

/// Scale `args`'s coordinates from `source` (the caller's rescaled image
/// dimensions) into the driver's delivered screenshot dimensions for the
/// action's target.
///
/// Must run before [`crate::desktop_capture_scale::map_desktop_args`] so a
/// host-rescaled, driver-capped desktop capture composes
/// `source -> delivered -> uncapped`. Must run after
/// `normalize_argument_aliases` and `normalize_action_target`.
fn map_args(
    tool: &str,
    args: &mut Value,
    capture_service: &CaptureService,
    source: CoordinateSpace,
    id: &str,
    frames: &SessionFrames,
) -> Result<(), ToolResult> {
    if let Some(object) = args.as_object_mut() {
        object.remove(COORDINATE_SPACE_ARG);
    }

    let pairs = coordinate_pairs(tool);
    let present: Vec<(&str, &str, f64, f64)> = pairs
        .iter()
        .filter_map(|&(xk, yk)| {
            let x = args.get(xk).and_then(Value::as_f64)?;
            let y = args.get(yk).and_then(Value::as_f64)?;
            Some((xk, yk, x, y))
        })
        .collect();
    let path_points: Vec<(usize, f64, f64)> = if tool == "drag" {
        args.get("path")
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .enumerate()
                    .filter_map(|(idx, item)| {
                        let pair = item.as_array().filter(|pair| pair.len() == 2)?;
                        let x = pair[0].as_f64()?;
                        let y = pair[1].as_f64()?;
                        Some((idx, x, y))
                    })
                    .collect()
            })
            .unwrap_or_default()
    } else {
        Vec::new()
    };
    if present.is_empty() && path_points.is_empty() {
        // Element-token actions (no pixel coordinates) and calls missing one
        // axis leave coordinate validation to the tool itself.
        return Ok(());
    }

    let has_capture_id = args.get("capture_id").is_some_and(|v| !v.is_null());

    let Some((target_w, target_h)) =
        resolve_target_dimensions(tool, args, capture_service, has_capture_id, id, frames)?
    else {
        // Invalid, unknown, or expired capture_id: defer to the platform
        // adapter so it emits its exact canonical capture refusal without
        // dispatching.
        return Ok(());
    };

    if source.width == target_w && source.height == target_h {
        return Ok(());
    }
    let scale_x = target_w / source.width;
    let scale_y = target_h / source.height;
    if !scale_x.is_finite() || !scale_y.is_finite() {
        return Err(invalid_arguments(
            tool,
            "coordinate_space scale factor is not finite for the target screenshot",
        ));
    }

    let map_point = |label: &str, x: f64, y: f64| -> Result<(f64, f64), ToolResult> {
        let mut nx = x * scale_x;
        let mut ny = y * scale_y;
        if !nx.is_finite() || !ny.is_finite() {
            return Err(invalid_arguments(
                tool,
                format!("mapped coordinate {label} is not finite"),
            ));
        }
        // `CaptureService::admit_action` requires strict `< encoded_dimensions`.
        // Prevent IEEE-754 rounding from nudging an in-bounds edge point in the
        // rescaled image onto the exclusive upper bound, while leaving truly
        // out-of-bounds points (`x >= source.width` or `x < 0`) out of bounds.
        if has_capture_id {
            if x >= 0.0 && x < source.width && nx >= target_w {
                nx = target_w.next_down();
            }
            if y >= 0.0 && y < source.height && ny >= target_h {
                ny = target_h.next_down();
            }
        }
        Ok((nx, ny))
    };

    let mut mapped = Vec::with_capacity(present.len());
    for (xk, yk, x, y) in present {
        let (nx, ny) = map_point(&format!("({xk}, {yk})"), x, y)?;
        mapped.push((xk, yk, nx, ny));
    }
    let mut mapped_path = Vec::with_capacity(path_points.len());
    for (idx, x, y) in path_points {
        let (nx, ny) = map_point(&format!("path[{idx}]"), x, y)?;
        mapped_path.push((idx, nx, ny));
    }

    for (xk, yk, nx, ny) in mapped {
        args[xk] = json!(nx);
        args[yk] = json!(ny);
    }
    if let Some(path) = args.get_mut("path").and_then(Value::as_array_mut) {
        for (idx, nx, ny) in mapped_path {
            path[idx] = json!([nx, ny]);
        }
    }
    Ok(())
}

/// Returns `Ok(Some((w, h)))` for the resolved delivered screenshot space,
/// `Ok(None)` when a string `capture_id` is invalid/unresolvable (so the adapter
/// emits its canonical capture refusal), or `Err(refusal)` when `capture_id` is
/// malformed (non-string) or no screenshot frame is available to map against.
fn resolve_target_dimensions(
    tool: &str,
    args: &Value,
    capture_service: &CaptureService,
    has_capture_id: bool,
    id: &str,
    frames: &SessionFrames,
) -> Result<Option<(f64, f64)>, ToolResult> {
    if has_capture_id {
        let Some(raw_id) = args.get("capture_id").and_then(Value::as_str) else {
            return Err(invalid_arguments(tool, "capture_id must be a string"));
        };
        let Ok(capture_id) = capture_service.parse_capture_id(raw_id) else {
            return Ok(None);
        };
        let Ok(binding) = capture_service.session_binding(Some(id)) else {
            return Ok(None);
        };
        let Ok(capture) = capture_service.read_for_perception(capture_id, &binding) else {
            return Ok(None);
        };
        let dims = capture.encoded_dimensions();
        return Ok(Some((f64::from(dims.width()), f64::from(dims.height()))));
    }

    let pid = args.get("pid").and_then(Value::as_i64);
    let window_id = args.get("window_id").and_then(Value::as_u64);
    let desktop = args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.get("coordinate_frame").and_then(Value::as_str) == Some("desktop");

    let session = Some(frames);

    if desktop {
        return match session.and_then(|s| s.desktop) {
            Some(dims) => Ok(Some(dims)),
            None => Err(missing_context(
                format!(
                    "{tool}: no get_desktop_state screenshot in this session to map \
                     coordinate_space against. Call get_desktop_state first with the same session. \
                     {SESSION_SCOPED_SNAPSHOTS}"
                ),
                "desktop_never_read",
                None,
                None,
            )),
        };
    }

    match (pid, window_id) {
        (Some(p), Some(w)) => {
            if let Some(frame) = session.and_then(|s| s.windows.get(&(p, w))) {
                Ok(Some((frame.width, frame.height)))
            } else {
                Err(missing_context(
                    format!(
                        "{tool}: no screenshot of window {w} in this session to map \
                         coordinate_space against. Call get_window_state(pid:{p}, window_id:{w}) \
                         first with the same session. {SESSION_SCOPED_SNAPSHOTS}"
                    ),
                    "window_never_read",
                    Some(p),
                    Some(w),
                ))
            }
        }
        (None, Some(w)) => {
            let mut matches = session.into_iter().flat_map(|s| {
                s.windows.iter().filter_map(move |(&(_, wid), frame)| {
                    (wid == w).then_some((frame.width, frame.height))
                })
            });
            match (matches.next(), matches.next()) {
                (Some(dims), None) => Ok(Some(dims)),
                _ => Err(missing_context(
                    format!(
                        "{tool}: no unique screenshot of window {w} in this session to map \
                         coordinate_space against. Call get_window_state(pid, window_id:{w}) \
                         first with the same session. {SESSION_SCOPED_SNAPSHOTS}"
                    ),
                    "window_never_read",
                    None,
                    Some(w),
                )),
            }
        }
        (Some(p), None) => {
            let matching: Vec<(f64, f64)> = session
                .map(|s| {
                    s.windows
                        .iter()
                        .filter_map(|(&(wp, _), frame)| {
                            (wp == p).then_some((frame.width, frame.height))
                        })
                        .collect()
                })
                .unwrap_or_default();
            let Some(&first) = matching.first() else {
                return Err(missing_context(
                    format!(
                        "{tool}: no screenshot of pid {p} in this session to map coordinate_space \
                         against. Call get_window_state(pid:{p}, window_id) first. \
                         {SESSION_SCOPED_SNAPSHOTS}"
                    ),
                    "window_never_read",
                    Some(p),
                    None,
                ));
            };
            if matching
                .iter()
                .all(|&(w, h)| (w - first.0).abs() < 1e-9 && (h - first.1).abs() < 1e-9)
            {
                Ok(Some(first))
            } else {
                Err(missing_context(
                    format!(
                        "{tool}: pid {p} has multiple windows with different screenshot sizes, so \
                         coordinate_space is ambiguous. Pass window_id alongside coordinate_space."
                    ),
                    "ambiguous_window",
                    Some(p),
                    None,
                ))
            }
        }
        (None, None) => Err(missing_context(
            format!(
                "{tool}: coordinate_space requires a window target (pid and window_id), \
                 scope:\"desktop\", or capture_id."
            ),
            "window_never_read",
            None,
            None,
        )),
    }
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
