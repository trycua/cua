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
//! actions (and `zoom`). This module tracks each session's latest actionable
//! delivered screenshot dimensions (and inspects the exact `capture_id`'s
//! encoded dimensions when one is supplied), validates and strips
//! `coordinate_space` at dispatch, and scales each axis from the caller's
//! declared space into the driver's returned screenshot space before
//! `desktop_capture_scale` and the platform adapter apply their own
//! screenshot-to-native scaling.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};

use serde_json::{json, Value};

use crate::capture_runtime::CaptureService;
use crate::element_token::SESSION_SCOPED_SNAPSHOTS;
use crate::protocol::ToolResult;
use crate::snapshot_store::NATIVE_WINDOW_PIXELS_ARG;

/// The optional per-call action argument naming the pixel dimensions of the
/// rescaled screenshot that supplied the action's coordinates.
pub const COORDINATE_SPACE_ARG: &str = "coordinate_space";

/// Tools that accept [`COORDINATE_SPACE_ARG`].
pub const COORDINATE_SPACE_TOOLS: &[&str] = &[
    "click",
    "double_click",
    "right_click",
    "drag",
    "scroll",
    "move_cursor",
    "type_text",
    "press_key",
    "hotkey",
    "zoom",
    "mouse_button_down",
    "mouse_button_up",
    "mouse_drag",
];

/// Most window or zoom frames retained per session; the oldest entry is evicted past this.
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

#[derive(Clone, Copy, Debug)]
struct RecordedZoomFrame {
    pid: Option<i64>,
    width: f64,
    height: f64,
    seq: u64,
}

#[derive(Default)]
struct SessionFrames {
    next_seq: u64,
    windows: HashMap<(i64, u64), RecordedWindowFrame>,
    desktop: Option<(f64, f64)>,
    zooms: HashMap<u64, RecordedZoomFrame>,
    held_window: Option<(i64, u64)>,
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
                let (_, evicted_window_id) = oldest;
                if !self
                    .windows
                    .keys()
                    .any(|&(_, wid)| wid == evicted_window_id)
                {
                    self.zooms.remove(&evicted_window_id);
                }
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

    fn insert_zoom(&mut self, window_id: u64, pid: Option<i64>, width: f64, height: f64) {
        if !self.zooms.contains_key(&window_id) && self.zooms.len() >= MAX_WINDOWS_PER_SESSION {
            if let Some(oldest) = self
                .zooms
                .iter()
                .min_by_key(|(_, frame)| frame.seq)
                .map(|(k, _)| *k)
            {
                self.zooms.remove(&oldest);
            }
        }
        let seq = self.next_seq();
        self.zooms.insert(
            window_id,
            RecordedZoomFrame {
                pid,
                width,
                height,
                seq,
            },
        );
    }

    fn is_empty(&self) -> bool {
        self.windows.is_empty()
            && self.desktop.is_none()
            && self.zooms.is_empty()
            && self.held_window.is_none()
    }
}

fn store() -> &'static Mutex<HashMap<String, SessionFrames>> {
    static STORE: OnceLock<Mutex<HashMap<String, SessionFrames>>> = OnceLock::new();
    STORE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn session_key(args: &Value) -> Option<&str> {
    args.get("_session_id").and_then(Value::as_str)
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

/// Record (or clear) the calling session's delivered screenshot dimensions
/// after a successful tool call.
///
/// Mirrors [`crate::desktop_capture_scale::record_desktop_state`]: checks
/// [`crate::session::is_session_ended`] atomically inside the lock so a call
/// finishing after session teardown cannot resurrect retired state.
pub fn record_tool_result(tool: &str, args: &Value, structured: Option<&Value>) {
    if !matches!(
        tool,
        "get_window_state" | "get_desktop_state" | "zoom" | "mouse_button_down" | "mouse_button_up"
    ) {
        return;
    }
    let Some(key) = session_key(args) else {
        return;
    };
    let mut map = store().lock().unwrap_or_else(|e| e.into_inner());
    if crate::session::is_session_ended(key) {
        map.remove(key);
        return;
    }
    match tool {
        "get_window_state" => record_window_state(&mut map, key, args, structured),
        "get_desktop_state" => record_desktop_state(&mut map, key, structured),
        "zoom" => record_zoom(&mut map, key, args, structured),
        "mouse_button_down" => record_mouse_down(&mut map, key, args),
        "mouse_button_up" => record_mouse_up(&mut map, key),
        _ => {}
    }
    if map.get(key).is_some_and(SessionFrames::is_empty) {
        map.remove(key);
    }
}

fn record_window_state(
    map: &mut HashMap<String, SessionFrames>,
    session: &str,
    args: &Value,
    structured: Option<&Value>,
) {
    let observation_only = args.get("display_only").and_then(Value::as_bool) == Some(true)
        || args.get("_observation_only").and_then(Value::as_bool) == Some(true)
        || structured
            .and_then(|s| s.get("display_only"))
            .and_then(Value::as_bool)
            == Some(true);
    if observation_only {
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
        let entry = map.entry(session.to_owned()).or_default();
        entry.insert_window(pid, window_id, width, height, window_size);
        // A fresh screenshot replaces any earlier zoom of this window.
        entry.zooms.remove(&window_id);
        return;
    }
    let Some(entry) = map.get_mut(session) else {
        return;
    };
    // Reads without a fresh screenshot clear any stored zoom context in
    // SnapshotStore too.
    entry.zooms.remove(&window_id);
    let screenshot_failed = structured.get("screenshot_error").is_some()
        || structured.get("screenshot_frame_valid") == Some(&Value::Bool(false));
    if screenshot_failed {
        entry.windows.remove(&(pid, window_id));
        return;
    }
    // Keep the prior screenshot frame across reads that omitted a screenshot
    // (explicit `include_screenshot: false` or fast-path `since` re-reads) only
    // while the window size did not change (if the backend's SnapshotStore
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

fn record_desktop_state(
    map: &mut HashMap<String, SessionFrames>,
    session: &str,
    structured: Option<&Value>,
) {
    let dims = structured.and_then(|s| {
        positive_f64(s.get("screenshot_width")).zip(positive_f64(s.get("screenshot_height")))
    });
    match dims {
        Some(dims) => {
            map.entry(session.to_owned()).or_default().desktop = Some(dims);
        }
        None => {
            if let Some(entry) = map.get_mut(session) {
                entry.desktop = None;
            }
        }
    }
}

fn record_zoom(
    map: &mut HashMap<String, SessionFrames>,
    session: &str,
    args: &Value,
    structured: Option<&Value>,
) {
    let Some(window_id) = args.get("window_id").and_then(Value::as_u64) else {
        return;
    };
    let Some((width, height)) =
        structured.and_then(|s| positive_f64(s.get("width")).zip(positive_f64(s.get("height"))))
    else {
        return;
    };
    let entry = map.entry(session.to_owned()).or_default();
    let pid = args.get("pid").and_then(Value::as_i64).or_else(|| {
        let mut matches = entry
            .windows
            .keys()
            .filter_map(|&(p, wid)| (wid == window_id).then_some(p));
        let first = matches.next()?;
        matches.next().is_none().then_some(first)
    });
    entry.insert_zoom(window_id, pid, width, height);
}

fn record_mouse_down(map: &mut HashMap<String, SessionFrames>, session: &str, args: &Value) {
    let (Some(pid), Some(window_id)) = (
        args.get("pid").and_then(Value::as_i64),
        args.get("window_id").and_then(Value::as_u64),
    ) else {
        return;
    };
    map.entry(session.to_owned()).or_default().held_window = Some((pid, window_id));
}

fn record_mouse_up(map: &mut HashMap<String, SessionFrames>, session: &str) {
    if let Some(entry) = map.get_mut(session) {
        entry.held_window = None;
    }
}

/// Forget a session's recorded screenshot frames (the session ended).
pub fn forget_session(session: &str) {
    store()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(session);
}

fn coordinate_pairs(tool: &str) -> &'static [(&'static str, &'static str)] {
    match tool {
        "drag" => &[("from_x", "from_y"), ("to_x", "to_y")],
        "zoom" => &[("x1", "y1"), ("x2", "y2")],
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
pub fn map_args(
    tool: &str,
    args: &mut Value,
    capture_service: &CaptureService,
    source: CoordinateSpace,
) -> Result<(), ToolResult> {
    if let Some(object) = args.as_object_mut() {
        object.remove(COORDINATE_SPACE_ARG);
    }
    if args.get(NATIVE_WINDOW_PIXELS_ARG) == Some(&Value::Bool(true))
        || args.get("_native_coordinates") == Some(&Value::Bool(true))
    {
        return Ok(());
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
    if present.is_empty() {
        // Element-token actions (no pixel coordinates) and calls missing one
        // axis leave coordinate validation to the tool itself.
        return Ok(());
    }

    let from_zoom = args.get("from_zoom").and_then(Value::as_bool) == Some(true);
    let has_capture_id = args.get("capture_id").is_some_and(|v| !v.is_null());
    if has_capture_id && from_zoom {
        return Err(invalid_arguments(
            tool,
            "coordinate_space cannot be combined with both capture_id and from_zoom",
        ));
    }

    let Some((target_w, target_h)) =
        resolve_target_dimensions(tool, args, capture_service, from_zoom, has_capture_id)?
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

    let mut mapped = Vec::with_capacity(present.len());
    for (xk, yk, x, y) in present {
        let mut nx = x * scale_x;
        let mut ny = y * scale_y;
        if !nx.is_finite() || !ny.is_finite() {
            return Err(invalid_arguments(
                tool,
                format!("mapped coordinate ({xk}, {yk}) is not finite"),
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
        mapped.push((xk, yk, nx, ny));
    }

    for (xk, yk, nx, ny) in mapped {
        args[xk] = json!(nx);
        args[yk] = json!(ny);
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
    from_zoom: bool,
    has_capture_id: bool,
) -> Result<Option<(f64, f64)>, ToolResult> {
    if has_capture_id {
        let Some(raw_id) = args.get("capture_id").and_then(Value::as_str) else {
            return Err(invalid_arguments(tool, "capture_id must be a string"));
        };
        let Ok(id) = capture_service.parse_capture_id(raw_id) else {
            return Ok(None);
        };
        let Ok(binding) = capture_service.binding_from_args(args) else {
            return Ok(None);
        };
        let Ok(capture) = capture_service.read_for_perception(id, &binding) else {
            return Ok(None);
        };
        let dims = capture.encoded_dimensions();
        return Ok(Some((f64::from(dims.width()), f64::from(dims.height()))));
    }

    let pid = args.get("pid").and_then(Value::as_i64);
    let window_id = args.get("window_id").and_then(Value::as_u64);
    let desktop = args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.get("coordinate_frame").and_then(Value::as_str) == Some("desktop");

    let Some(key) = session_key(args) else {
        return Err(missing_context(
            format!(
                "{tool}: coordinate_space cannot be mapped without a session screenshot frame. \
                 Call get_window_state or get_desktop_state first. {SESSION_SCOPED_SNAPSHOTS}"
            ),
            "session_missing",
            pid,
            window_id,
        ));
    };

    let map = store().lock().unwrap_or_else(|e| e.into_inner());
    let session = map.get(key);

    let (eff_pid, eff_window_id) = match (pid, window_id) {
        (None, None) if matches!(tool, "mouse_drag" | "mouse_button_up") => session
            .and_then(|s| s.held_window)
            .map_or((None, None), |(p, w)| (Some(p), Some(w))),
        other => other,
    };

    if from_zoom {
        let zoom = session.and_then(|s| resolve_zoom_frame(s, eff_pid, eff_window_id));
        return match zoom {
            Some(dims) => Ok(Some(dims)),
            None => Err(ToolResult::error(
                "The zoom coordinate context is missing or was replaced by a newer snapshot, so \
                 coordinate_space cannot be mapped. Call get_window_state and zoom again on the \
                 same session before using from_zoom coordinates.",
            )
            .with_structured(json!({
                "code": "zoom_context_missing",
                "pid": eff_pid,
                "window_id": eff_window_id,
            }))),
        };
    }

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

    match (eff_pid, eff_window_id) {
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

fn resolve_zoom_frame(
    session: &SessionFrames,
    pid: Option<i64>,
    window_id: Option<u64>,
) -> Option<(f64, f64)> {
    if let Some(w) = window_id {
        let frame = session.zooms.get(&w)?;
        if let (Some(want), Some(have)) = (pid, frame.pid) {
            if want != have {
                return None;
            }
        }
        return Some((frame.width, frame.height));
    }
    let pid = pid?;
    let mut matches = session
        .zooms
        .values()
        .filter_map(|frame| (frame.pid == Some(pid)).then_some((frame.width, frame.height)));
    let first = matches.next()?;
    matches
        .all(|(w, h)| (w - first.0).abs() < 1e-9 && (h - first.1).abs() < 1e-9)
        .then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::authorization::PermissionMode;
    use crate::capture_runtime::{
        CapturePublication, CaptureTarget, EncodedScreenshotDimensions, NativeActionDimensions,
        ScreenshotToActionTransform,
    };
    use crate::session::{
        end_sessions_for_owner, evict_idle_with_prefix, fire_session_end,
        forget_ended_sessions_with_prefix, SessionEndReason,
    };
    use crate::session_authorization::{
        EffectiveAuthorizationContext, SessionAuthorizationRegistry, SessionModeCeiling,
    };
    use crate::tool::{
        advertised_runtime_input_schema, Tool, ToolDef, ToolRegistry, TrustedInvocationEvidence,
    };
    use async_trait::async_trait;
    use std::sync::{Arc, Barrier, Mutex as StdMutex};
    use std::time::Duration;

    fn png(width: u32, height: u32) -> Vec<u8> {
        let image = image::RgbaImage::from_pixel(width, height, image::Rgba([1, 2, 3, 255]));
        let mut bytes = std::io::Cursor::new(Vec::new());
        image::DynamicImage::ImageRgba8(image)
            .write_to(&mut bytes, image::ImageFormat::Png)
            .unwrap();
        bytes.into_inner()
    }

    fn unrestricted_context() -> Arc<EffectiveAuthorizationContext> {
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [PermissionMode::Unrestricted],
            true,
            Duration::from_secs(60),
            Duration::from_secs(30),
        )
        .unwrap();
        SessionAuthorizationRegistry::with_ceiling(ceiling)
            .compatibility_context(PermissionMode::Unrestricted, None)
            .unwrap()
    }

    fn runtime_prefix(context: &EffectiveAuthorizationContext) -> String {
        format!("__cua_runtime_{}:", context.runtime_scope_key())
    }

    async fn call_with_transport(
        registry: &ToolRegistry,
        context: &Arc<EffectiveAuthorizationContext>,
        transport: &str,
        tool: &str,
        mut args: Value,
    ) -> ToolResult {
        args["_transport_session_id"] = json!(transport);
        let evidence = TrustedInvocationEvidence::extract_from_adapter_args(&mut args);
        registry
            .invoke_with_context_and_evidence(tool, args, context.clone(), evidence)
            .await
    }

    fn has_session(session: &str) -> bool {
        store()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(session)
    }

    fn approx(a: f64, b: f64) {
        assert!((a - b).abs() < 1e-6, "expected {b}, got {a}");
    }

    struct StubTool {
        def: ToolDef,
        response: StdMutex<Value>,
        last_args: Arc<StdMutex<Option<Value>>>,
    }

    impl StubTool {
        fn new(
            name: &str,
            properties: Value,
            response: Value,
            last_args: Arc<StdMutex<Option<Value>>>,
        ) -> Self {
            Self {
                def: ToolDef {
                    name: name.into(),
                    description: format!("stub {name}"),
                    input_schema: json!({
                        "type": "object",
                        "properties": properties,
                        "additionalProperties": false,
                    }),
                    read_only: matches!(name, "get_window_state" | "get_desktop_state" | "zoom"),
                    destructive: false,
                    idempotent: false,
                    open_world: false,
                },
                response: StdMutex::new(response),
                last_args,
            }
        }
    }

    #[async_trait]
    impl Tool for StubTool {
        fn def(&self) -> &ToolDef {
            &self.def
        }

        async fn invoke(&self, args: Value) -> ToolResult {
            *self.last_args.lock().unwrap() = Some(args);
            let resp = self.response.lock().unwrap().clone();
            ToolResult::text("ok").with_structured(resp)
        }
    }

    #[test]
    fn rescaled_window_click_eliminates_host_resize_drift_issue_6138() {
        // Issue #6138: native 2880x1824, driver returned 1099x696, host further
        // downscaled to 1005x636 (~640k px budget). Caller reads (150, 495).
        let sid = "cs-test-6138";
        let captures = CaptureService::default();
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 42376, "window_id": 7}),
            Some(&json!({
                "pid": 42376,
                "window_id": 7,
                "screenshot_width": 1099,
                "screenshot_height": 696,
                "window_bounds": {"x": 0, "y": 0, "width": 2880, "height": 1824},
            })),
        );
        let mut click = json!({
            "_session_id": sid,
            "pid": 42376,
            "window_id": 7,
            "x": 150.0,
            "y": 495.0,
            "coordinate_space": {"width": 1005, "height": 636},
        });
        let space = parse("click", &click).unwrap().unwrap();
        map_args("click", &mut click, &captures, space).unwrap();
        assert!(click.get("coordinate_space").is_none());

        let mapped_x = click["x"].as_f64().unwrap();
        let mapped_y = click["y"].as_f64().unwrap();
        approx(mapped_x, 150.0 * (1099.0 / 1005.0));
        approx(mapped_y, 495.0 * (696.0 / 636.0));

        // Applying the platform adapter's native/delivered ratio lands on the
        // true native target (~430, ~1420), not the drifted (393, 1297).
        let native_scale = 2880.0 / 1099.0;
        let native_x = mapped_x * native_scale;
        let native_y = mapped_y * native_scale;
        approx(native_x, 150.0 * (2880.0 / 1005.0));
        assert!((native_y - 495.0 * (1824.0 / 636.0)).abs() < 0.2);

        forget_session(sid);
    }

    #[test]
    fn identity_coordinate_space_preserves_exact_coordinates() {
        let sid = "cs-test-identity";
        let captures = CaptureService::default();
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 1, "window_id": 2}),
            Some(
                &json!({"pid": 1, "window_id": 2, "screenshot_width": 800, "screenshot_height": 600}),
            ),
        );
        let mut click = json!({
            "_session_id": sid,
            "pid": 1,
            "window_id": 2,
            "x": 123,
            "y": 456,
            "coordinate_space": {"width": 800, "height": 600},
        });
        let space = parse("click", &click).unwrap().unwrap();
        map_args("click", &mut click, &captures, space).unwrap();
        assert_eq!(click["x"], 123);
        assert_eq!(click["y"], 456);
        forget_session(sid);
    }

    #[test]
    fn parse_rejects_invalid_coordinate_space_values() {
        assert_eq!(parse("click", &json!({})).unwrap(), None);
        for bad in [
            json!(null),
            json!(100),
            json!("1005x636"),
            json!([]),
            json!({}),
            json!({"width": 100}),
            json!({"height": 100}),
            json!({"width": 0, "height": 100}),
            json!({"width": 100, "height": 0}),
            json!({"width": -10, "height": 100}),
            json!({"width": "100", "height": 100}),
            json!({"width": 100, "height": 100, "extra": 1}),
        ] {
            let err = parse("click", &json!({"coordinate_space": bad})).unwrap_err();
            assert_eq!(err.is_error, Some(true), "{bad}");
            assert_eq!(
                err.structured_content.unwrap()["code"],
                "invalid_arguments",
                "{bad}"
            );
        }
    }

    #[test]
    fn overflow_scale_factor_is_refused() {
        let sid = "cs-test-overflow";
        let captures = CaptureService::default();
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 1, "window_id": 2}),
            Some(
                &json!({"pid": 1, "window_id": 2, "screenshot_width": 1000, "screenshot_height": 1000}),
            ),
        );
        let mut click = json!({
            "_session_id": sid,
            "pid": 1,
            "window_id": 2,
            "x": 1.0,
            "y": 1.0,
            "coordinate_space": {"width": 1e-320, "height": 1000.0},
        });
        let space = parse("click", &click).unwrap().unwrap();
        let err = map_args("click", &mut click, &captures, space).unwrap_err();
        assert_eq!(err.structured_content.unwrap()["code"], "invalid_arguments");
        forget_session(sid);
    }

    #[test]
    fn display_only_and_observation_only_reads_do_not_overwrite_action_frame() {
        let sid = "cs-test-display-only";
        let captures = CaptureService::default();
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 10, "window_id": 20}),
            Some(
                &json!({"pid": 10, "window_id": 20, "screenshot_width": 1000, "screenshot_height": 500}),
            ),
        );
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 10, "window_id": 20, "display_only": true}),
            Some(
                &json!({"pid": 10, "window_id": 20, "screenshot_width": 400, "screenshot_height": 200, "display_only": true}),
            ),
        );
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 10, "window_id": 20, "_observation_only": true}),
            Some(
                &json!({"pid": 10, "window_id": 20, "screenshot_width": 300, "screenshot_height": 150}),
            ),
        );
        let mut click = json!({
            "_session_id": sid,
            "pid": 10,
            "window_id": 20,
            "x": 50.0,
            "y": 25.0,
            "coordinate_space": {"width": 500, "height": 250},
        });
        map_args(
            "click",
            &mut click,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 250.0,
            },
        )
        .unwrap();
        approx(click["x"].as_f64().unwrap(), 100.0);
        approx(click["y"].as_f64().unwrap(), 50.0);
        forget_session(sid);
    }

    #[test]
    fn tree_only_read_keeps_frame_at_same_size_and_clears_on_resize_or_error() {
        let sid = "cs-test-tree-only";
        let captures = CaptureService::default();
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 5, "window_id": 9}),
            Some(&json!({
                "pid": 5, "window_id": 9,
                "screenshot_width": 1000, "screenshot_height": 800,
                "window_bounds": {"x": 0, "y": 0, "width": 500, "height": 400},
            })),
        );
        // Tree-only read without bounds (macOS) preserves the frame.
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 5, "window_id": 9, "include_screenshot": false}),
            Some(&json!({"pid": 5, "window_id": 9})),
        );
        // Tree-only read with matching bounds preserves the frame.
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 5, "window_id": 9, "include_screenshot": false}),
            Some(&json!({
                "pid": 5, "window_id": 9,
                "window_bounds": {"x": 10, "y": 20, "width": 500, "height": 400},
            })),
        );
        let mut click = json!({"_session_id": sid, "pid": 5, "window_id": 9, "x": 10.0, "y": 20.0});
        map_args(
            "click",
            &mut click,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 400.0,
            },
        )
        .unwrap();
        approx(click["x"].as_f64().unwrap(), 20.0);
        approx(click["y"].as_f64().unwrap(), 40.0);

        // Tree-only read after a resize clears the frame.
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 5, "window_id": 9, "include_screenshot": false}),
            Some(&json!({
                "pid": 5, "window_id": 9,
                "window_bounds": {"x": 0, "y": 0, "width": 600, "height": 400},
            })),
        );
        let mut click = json!({"_session_id": sid, "pid": 5, "window_id": 9, "x": 10.0, "y": 20.0});
        let err = map_args(
            "click",
            &mut click,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 400.0,
            },
        )
        .unwrap_err();
        assert_eq!(
            err.structured_content.unwrap()["code"],
            "screenshot_context_missing"
        );

        // Re-record, then verify a failed screenshot read clears the frame.
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 5, "window_id": 9}),
            Some(
                &json!({"pid": 5, "window_id": 9, "screenshot_width": 1000, "screenshot_height": 800}),
            ),
        );
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 5, "window_id": 9}),
            Some(&json!({"pid": 5, "window_id": 9, "screenshot_error": "minimized"})),
        );
        let mut click = json!({"_session_id": sid, "pid": 5, "window_id": 9, "x": 10.0, "y": 20.0});
        assert!(map_args(
            "click",
            &mut click,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 400.0
            },
        )
        .is_err());
        forget_session(sid);
    }

    #[test]
    fn missing_and_ambiguous_window_contexts_refuse_and_sessions_stay_isolated() {
        let captures = CaptureService::default();
        let mut click =
            json!({"_session_id": "cs-a", "pid": 7, "window_id": 1, "x": 10.0, "y": 10.0});
        let err = map_args(
            "click",
            &mut click,
            &captures,
            CoordinateSpace {
                width: 100.0,
                height: 100.0,
            },
        )
        .unwrap_err();
        assert_eq!(
            err.structured_content.unwrap()["code"],
            "screenshot_context_missing"
        );

        record_tool_result(
            "get_window_state",
            &json!({"_session_id": "cs-a", "pid": 7, "window_id": 1}),
            Some(
                &json!({"pid": 7, "window_id": 1, "screenshot_width": 1000, "screenshot_height": 500}),
            ),
        );
        // Another session cannot read cs-a's frame.
        let mut foreign =
            json!({"_session_id": "cs-b", "pid": 7, "window_id": 1, "x": 10.0, "y": 10.0});
        assert!(map_args(
            "click",
            &mut foreign,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 250.0
            },
        )
        .is_err());

        // Second window with the same size: omitting window_id still resolves.
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": "cs-a", "pid": 7, "window_id": 2}),
            Some(
                &json!({"pid": 7, "window_id": 2, "screenshot_width": 1000, "screenshot_height": 500}),
            ),
        );
        let mut no_wid = json!({"_session_id": "cs-a", "pid": 7, "x": 10.0, "y": 10.0});
        map_args(
            "click",
            &mut no_wid,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 250.0,
            },
        )
        .unwrap();
        approx(no_wid["x"].as_f64().unwrap(), 20.0);

        // Second window changes size: omitting window_id is now ambiguous.
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": "cs-a", "pid": 7, "window_id": 2}),
            Some(
                &json!({"pid": 7, "window_id": 2, "screenshot_width": 800, "screenshot_height": 600}),
            ),
        );
        let mut ambiguous = json!({"_session_id": "cs-a", "pid": 7, "x": 10.0, "y": 10.0});
        let err = map_args(
            "click",
            &mut ambiguous,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 250.0,
            },
        )
        .unwrap_err();
        assert_eq!(
            err.structured_content.unwrap()["reason"],
            "ambiguous_window"
        );

        // Passing the exact window_id resolves cleanly.
        let mut exact =
            json!({"_session_id": "cs-a", "pid": 7, "window_id": 2, "x": 100.0, "y": 100.0});
        map_args(
            "click",
            &mut exact,
            &captures,
            CoordinateSpace {
                width: 400.0,
                height: 300.0,
            },
        )
        .unwrap();
        approx(exact["x"].as_f64().unwrap(), 200.0);
        approx(exact["y"].as_f64().unwrap(), 200.0);

        forget_session("cs-a");
    }

    #[test]
    fn capture_id_uses_exact_encoded_dimensions_and_preserves_edge_bounds() {
        let sid = "cs-test-capture";
        let captures = CaptureService::default();
        let binding = captures
            .binding_from_args(&json!({"_session_id": sid}))
            .unwrap();
        let capture_id = captures
            .publish(CapturePublication {
                png_bytes: png(10, 6),
                target: CaptureTarget::Window {
                    pid: 9,
                    window_id: 3,
                },
                encoded_dimensions: EncodedScreenshotDimensions::new(10, 6).unwrap(),
                native_action_dimensions: NativeActionDimensions::new(20, 12).unwrap(),
                screenshot_to_action: ScreenshotToActionTransform::new(
                    2.0, 0.0, 0.0, 2.0, 0.0, 0.0,
                )
                .unwrap(),
                session_id: binding.session_id().into(),
                session_generation: binding.session_generation(),
            })
            .unwrap()
            .to_string();

        // Even if the session's latest get_window_state has different size, the
        // capture_id's own encoded dimensions govern.
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 9, "window_id": 3}),
            Some(
                &json!({"pid": 9, "window_id": 3, "screenshot_width": 999, "screenshot_height": 999}),
            ),
        );

        let mut click = json!({
            "_session_id": sid,
            "pid": 9,
            "window_id": 3,
            "capture_id": capture_id,
            "x": 2.5,
            "y": 1.5,
        });
        map_args(
            "click",
            &mut click,
            &captures,
            CoordinateSpace {
                width: 5.0,
                height: 3.0,
            },
        )
        .unwrap();
        approx(click["x"].as_f64().unwrap(), 5.0);
        approx(click["y"].as_f64().unwrap(), 3.0);
        // Mapping must not consume the capture before adapter admission.
        assert!(captures
            .read_for_perception(capture_id.parse().unwrap(), &binding)
            .is_ok());

        // An in-bounds point right below source.width stays strictly below 10.0.
        let mut edge = json!({
            "_session_id": sid,
            "capture_id": capture_id,
            "x": 5.0_f64.next_down(),
            "y": 1.0,
        });
        map_args(
            "click",
            &mut edge,
            &captures,
            CoordinateSpace {
                width: 5.0,
                height: 3.0,
            },
        )
        .unwrap();
        assert!(edge["x"].as_f64().unwrap() < 10.0);

        // A truly out-of-bounds point stays >= 10.0 so admit_action refuses it.
        let mut oob = json!({
            "_session_id": sid,
            "capture_id": capture_id,
            "x": 5.0,
            "y": 1.0,
        });
        map_args(
            "click",
            &mut oob,
            &captures,
            CoordinateSpace {
                width: 5.0,
                height: 3.0,
            },
        )
        .unwrap();
        assert!(oob["x"].as_f64().unwrap() >= 10.0);

        // Unknown capture_id defers cleanly to the adapter without mutating coords.
        let mut unknown = json!({
            "_session_id": sid,
            "capture_id": "capture_00000000000000000000000000000000_0000000000000001",
            "x": 2.0,
            "y": 1.0,
        });
        map_args(
            "click",
            &mut unknown,
            &captures,
            CoordinateSpace {
                width: 5.0,
                height: 3.0,
            },
        )
        .unwrap();
        assert_eq!(unknown["x"], 2.0);
        forget_session(sid);
    }

    #[test]
    fn drag_zoom_from_zoom_held_mouse_and_element_token_paths() {
        let sid = "cs-test-tools";
        let captures = CaptureService::default();
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 11, "window_id": 22}),
            Some(
                &json!({"pid": 11, "window_id": 22, "screenshot_width": 1000, "screenshot_height": 600}),
            ),
        );

        // drag scales both endpoints.
        let mut drag = json!({
            "_session_id": sid, "pid": 11, "window_id": 22,
            "from_x": 50.0, "from_y": 30.0, "to_x": 200.0, "to_y": 150.0,
        });
        map_args(
            "drag",
            &mut drag,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 300.0,
            },
        )
        .unwrap();
        approx(drag["from_x"].as_f64().unwrap(), 100.0);
        approx(drag["from_y"].as_f64().unwrap(), 60.0);
        approx(drag["to_x"].as_f64().unwrap(), 400.0);
        approx(drag["to_y"].as_f64().unwrap(), 300.0);

        // zoom scales (x1, y1, x2, y2) with pid omitted (unique window_id).
        let mut zoom = json!({
            "_session_id": sid, "window_id": 22,
            "x1": 10.0, "y1": 20.0, "x2": 110.0, "y2": 120.0,
        });
        map_args(
            "zoom",
            &mut zoom,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 300.0,
            },
        )
        .unwrap();
        approx(zoom["x1"].as_f64().unwrap(), 20.0);
        approx(zoom["y2"].as_f64().unwrap(), 240.0);

        // Record zoom output (500x400), then click from_zoom against rescaled 250x200.
        record_tool_result(
            "zoom",
            &json!({"_session_id": sid, "window_id": 22}),
            Some(&json!({"width": 500, "height": 400, "format": "jpeg"})),
        );
        let mut from_zoom = json!({
            "_session_id": sid, "pid": 11, "from_zoom": true, "x": 40.0, "y": 50.0,
        });
        map_args(
            "click",
            &mut from_zoom,
            &captures,
            CoordinateSpace {
                width: 250.0,
                height: 200.0,
            },
        )
        .unwrap();
        approx(from_zoom["x"].as_f64().unwrap(), 80.0);
        approx(from_zoom["y"].as_f64().unwrap(), 100.0);

        // mouse_button_down records held window so mouse_drag / mouse_button_up
        // can omit pid/window_id.
        record_tool_result(
            "mouse_button_down",
            &json!({"_session_id": sid, "pid": 11, "window_id": 22, "x": 10, "y": 10}),
            Some(&json!({})),
        );
        let mut mdrag = json!({"_session_id": sid, "x": 75.0, "y": 45.0});
        map_args(
            "mouse_drag",
            &mut mdrag,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 300.0,
            },
        )
        .unwrap();
        approx(mdrag["x"].as_f64().unwrap(), 150.0);
        approx(mdrag["y"].as_f64().unwrap(), 90.0);
        record_tool_result(
            "mouse_button_up",
            &json!({"_session_id": sid}),
            Some(&json!({})),
        );
        let mut after_up = json!({"_session_id": sid, "x": 75.0, "y": 45.0});
        assert!(map_args(
            "mouse_drag",
            &mut after_up,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 300.0
            },
        )
        .is_err());

        // Element-token call with coordinate_space strips it and succeeds.
        let mut token_click = json!({
            "_session_id": sid,
            "element_token": "s00000001:3",
            "coordinate_space": {"width": 500, "height": 300},
        });
        map_args(
            "click",
            &mut token_click,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 300.0,
            },
        )
        .unwrap();
        assert!(token_click.get("coordinate_space").is_none());

        // Native window pixels marker is never rescaled.
        let mut native = json!({
            "_session_id": sid, "pid": 11, "window_id": 22,
            "_native_window_pixels": true, "x": 12.0, "y": 34.0,
        });
        map_args(
            "click",
            &mut native,
            &captures,
            CoordinateSpace {
                width: 500.0,
                height: 300.0,
            },
        )
        .unwrap();
        assert_eq!(native["x"], 12.0);
        assert_eq!(native["y"], 34.0);

        // Fresh get_window_state clears zoom context.
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 11, "window_id": 22}),
            Some(
                &json!({"pid": 11, "window_id": 22, "screenshot_width": 1000, "screenshot_height": 600}),
            ),
        );
        let mut stale_zoom = json!({"_session_id": sid, "pid": 11, "window_id": 22, "from_zoom": true, "x": 1.0, "y": 1.0});
        let err = map_args(
            "click",
            &mut stale_zoom,
            &captures,
            CoordinateSpace {
                width: 250.0,
                height: 200.0,
            },
        )
        .unwrap_err();
        assert_eq!(
            err.structured_content.unwrap()["code"],
            "zoom_context_missing"
        );

        forget_session(sid);
    }

    #[tokio::test]
    async fn registry_dispatch_maps_window_and_desktop_coordinates_and_cleans_up_session() {
        let last_click = Arc::new(StdMutex::new(None));
        let last_other = Arc::new(StdMutex::new(None));
        let mut registry = ToolRegistry::new();
        registry.register(Box::new(StubTool::new(
            "get_window_state",
            json!({
                "session": {"type": "string"},
                "pid": {"type": "integer"},
                "window_id": {"type": "integer"},
            }),
            json!({
                "pid": 42,
                "window_id": 7,
                "screenshot_width": 1099,
                "screenshot_height": 696,
            }),
            last_other.clone(),
        )));
        registry.register(Box::new(StubTool::new(
            "get_desktop_state",
            json!({"session": {"type": "string"}}),
            json!({
                "platform": "macos",
                "display": "primary",
                "screenshot_width": 1366,
                "screenshot_height": 911,
                "screenshot_original_width": 2880,
                "screenshot_original_height": 1920,
                "screen_width": 1440,
                "screen_height": 960,
                "scale_factor": 2.0,
                "screenshot_mime_type": "image/png",
            }),
            last_other,
        )));
        registry.register(Box::new(StubTool::new(
            "click",
            json!({
                "session": {"type": "string"},
                "scope": {"type": "string"},
                "pid": {"type": "integer"},
                "window_id": {"type": "integer"},
                "x": {"type": "number"},
                "y": {"type": "number"},
            }),
            json!({}),
            last_click.clone(),
        )));
        registry.register_session_tools();

        // Advertised schema includes coordinate_space on every listed tool.
        let base_schema =
            json!({"type": "object", "properties": {}, "additionalProperties": false});
        for tool in COORDINATE_SPACE_TOOLS {
            let advertised = advertised_runtime_input_schema(tool, &base_schema);
            assert!(
                advertised["properties"].get(COORDINATE_SPACE_ARG).is_some(),
                "{tool}"
            );
        }

        let context = unrestricted_context();
        let prefix = runtime_prefix(&context);
        let runtime_id = context.runtime_session_key("cs-reg");

        // Invalid coordinate_space is refused before calling the tool.
        let bad = call_with_transport(
            &registry,
            &context,
            "t-cs",
            "click",
            json!({"session": "cs-reg", "pid": 42, "window_id": 7, "x": 10, "y": 20, "coordinate_space": {"width": 0, "height": 10}}),
        )
        .await;
        assert_eq!(bad.is_error, Some(true));
        assert!(last_click.lock().unwrap().is_none());

        // Window read followed by host-rescaled click.
        let res = call_with_transport(
            &registry,
            &context,
            "t-cs",
            "get_window_state",
            json!({"session": "cs-reg", "pid": 42, "window_id": 7}),
        )
        .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        assert!(has_session(&runtime_id));

        let res = call_with_transport(
            &registry,
            &context,
            "t-cs",
            "click",
            json!({
                "session": "cs-reg",
                "pid": 42,
                "window_id": 7,
                "x": 150,
                "y": 495,
                "coordinate_space": {"width": 1005, "height": 636},
            }),
        )
        .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        let seen = last_click.lock().unwrap().take().unwrap();
        assert!(seen.get("coordinate_space").is_none());
        approx(seen["x"].as_f64().unwrap(), 150.0 * (1099.0 / 1005.0));
        approx(seen["y"].as_f64().unwrap(), 495.0 * (696.0 / 636.0));

        // Desktop read (driver-capped 2880x1920 -> 1366x911), then host-rescaled
        // click (1366x911 -> 979x653): composes with desktop_capture_scale.
        let res = call_with_transport(
            &registry,
            &context,
            "t-cs",
            "get_desktop_state",
            json!({"session": "cs-reg"}),
        )
        .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        let res = call_with_transport(
            &registry,
            &context,
            "t-cs",
            "click",
            json!({
                "session": "cs-reg",
                "scope": "desktop",
                "x": 100,
                "y": 200,
                "coordinate_space": {"width": 979, "height": 653},
            }),
        )
        .await;
        assert_ne!(res.is_error, Some(true), "{res:?}");
        let seen = last_click.lock().unwrap().take().unwrap();
        approx(seen["x"].as_f64().unwrap(), 100.0 * (2880.0 / 979.0));
        approx(seen["y"].as_f64().unwrap(), 200.0 * (1920.0 / 653.0));

        // Idle eviction clears recorded frames.
        let evicted = evict_idle_with_prefix(Duration::ZERO, &prefix);
        assert!(evicted.contains(&runtime_id), "{evicted:?}");
        assert!(!has_session(&runtime_id));

        // Transport disconnect also clears recorded frames.
        let _ = call_with_transport(
            &registry,
            &context,
            "t-cs-2",
            "get_window_state",
            json!({"session": "cs-reg-2", "pid": 42, "window_id": 7}),
        )
        .await;
        let runtime_id_2 = context.runtime_session_key("cs-reg-2");
        assert!(has_session(&runtime_id_2));
        let _ = end_sessions_for_owner(
            &context.runtime_session_key("t-cs-2"),
            SessionEndReason::ProcessExit,
        );
        assert!(!has_session(&runtime_id_2));

        forget_ended_sessions_with_prefix(&prefix);
    }

    #[test]
    fn late_and_concurrent_records_never_resurrect_ended_session() {
        let _registry = ToolRegistry::new();
        let prefix = format!("cs-race-{}-", std::process::id());
        let ended = format!("{prefix}ended");
        assert!(fire_session_end(&ended));
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": ended, "pid": 1, "window_id": 1}),
            Some(
                &json!({"pid": 1, "window_id": 1, "screenshot_width": 100, "screenshot_height": 100}),
            ),
        );
        assert!(!has_session(&ended));

        for i in 0..200 {
            let sid = format!("{prefix}{i}");
            let barrier = Arc::new(Barrier::new(2));
            let b1 = barrier.clone();
            let s1 = sid.clone();
            let t1 = std::thread::spawn(move || {
                b1.wait();
                record_tool_result(
                    "get_window_state",
                    &json!({"_session_id": s1, "pid": 1, "window_id": 1}),
                    Some(
                        &json!({"pid": 1, "window_id": 1, "screenshot_width": 100, "screenshot_height": 100}),
                    ),
                );
            });
            let b2 = barrier.clone();
            let s2 = sid.clone();
            let t2 = std::thread::spawn(move || {
                b2.wait();
                fire_session_end(&s2);
            });
            t1.join().unwrap();
            t2.join().unwrap();
            assert!(!has_session(&sid), "iteration {i}: stale frame leaked");
        }
        forget_ended_sessions_with_prefix(&prefix);
    }

    #[test]
    fn null_capture_id_scales_normally_and_non_string_is_rejected() {
        let sid = "cs-test-capture-id-null";
        let captures = CaptureService::default();
        let half = |w: f64, h: f64| CoordinateSpace {
            width: w,
            height: h,
        };
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 4, "window_id": 8}),
            Some(
                &json!({"pid": 4, "window_id": 8, "screenshot_width": 1000, "screenshot_height": 500}),
            ),
        );
        record_tool_result(
            "get_desktop_state",
            &json!({"_session_id": sid}),
            Some(&json!({"screenshot_width": 2000, "screenshot_height": 1000})),
        );
        record_tool_result(
            "zoom",
            &json!({"_session_id": sid, "pid": 4, "window_id": 8}),
            Some(&json!({"width": 600, "height": 400})),
        );

        let mut win_click = json!({
            "_session_id": sid,
            "pid": 4,
            "window_id": 8,
            "capture_id": null,
            "x": 50.0,
            "y": 25.0,
        });
        map_args("click", &mut win_click, &captures, half(500.0, 250.0)).unwrap();
        approx(win_click["x"].as_f64().unwrap(), 100.0);
        approx(win_click["y"].as_f64().unwrap(), 50.0);

        let mut desk_click = json!({
            "_session_id": sid,
            "scope": "desktop",
            "capture_id": null,
            "x": 100.0,
            "y": 50.0,
        });
        map_args("click", &mut desk_click, &captures, half(1000.0, 500.0)).unwrap();
        approx(desk_click["x"].as_f64().unwrap(), 200.0);
        approx(desk_click["y"].as_f64().unwrap(), 100.0);

        let mut zoom_click = json!({
            "_session_id": sid,
            "pid": 4,
            "window_id": 8,
            "from_zoom": true,
            "capture_id": null,
            "x": 30.0,
            "y": 20.0,
        });
        map_args("click", &mut zoom_click, &captures, half(300.0, 200.0)).unwrap();
        approx(zoom_click["x"].as_f64().unwrap(), 60.0);
        approx(zoom_click["y"].as_f64().unwrap(), 40.0);

        for bad in [json!(123), json!(true), json!([]), json!({})] {
            let mut click = json!({
                "_session_id": sid,
                "pid": 4,
                "window_id": 8,
                "capture_id": bad,
                "x": 50.0,
                "y": 25.0,
                "coordinate_space": {"width": 500, "height": 250},
            });
            let err = map_args("click", &mut click, &captures, half(500.0, 250.0)).unwrap_err();
            assert_eq!(err.is_error, Some(true), "{bad}");
            assert_eq!(
                err.structured_content.unwrap()["code"],
                "invalid_arguments",
                "{bad}"
            );
            assert_eq!(click["x"], 50.0, "{bad}");
            assert_eq!(click["y"], 25.0, "{bad}");
        }

        forget_session(sid);
    }

    #[test]
    fn held_window_resolves_from_zoom_drag_and_button_up_without_target_ids() {
        let sid = "cs-test-held-zoom";
        let captures = CaptureService::default();
        let zoom_space = CoordinateSpace {
            width: 250.0,
            height: 200.0,
        };
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 31, "window_id": 42}),
            Some(
                &json!({"pid": 31, "window_id": 42, "screenshot_width": 1000, "screenshot_height": 600}),
            ),
        );
        record_tool_result(
            "mouse_button_down",
            &json!({"_session_id": sid, "pid": 31, "window_id": 42, "x": 10, "y": 10}),
            Some(&json!({})),
        );
        record_tool_result(
            "zoom",
            &json!({"_session_id": sid, "window_id": 42}),
            Some(&json!({"width": 500, "height": 400})),
        );

        let mut drag = json!({
            "_session_id": sid,
            "from_zoom": true,
            "x": 40.0,
            "y": 50.0,
            "coordinate_space": {"width": 250, "height": 200},
        });
        let space = parse("mouse_drag", &drag).unwrap().unwrap();
        map_args("mouse_drag", &mut drag, &captures, space).unwrap();
        approx(drag["x"].as_f64().unwrap(), 80.0);
        approx(drag["y"].as_f64().unwrap(), 100.0);

        let mut up = json!({
            "_session_id": sid,
            "from_zoom": true,
            "x": 60.0,
            "y": 75.0,
            "coordinate_space": {"width": 250, "height": 200},
        });
        let space = parse("mouse_button_up", &up).unwrap().unwrap();
        map_args("mouse_button_up", &mut up, &captures, space).unwrap();
        approx(up["x"].as_f64().unwrap(), 120.0);
        approx(up["y"].as_f64().unwrap(), 150.0);

        record_tool_result(
            "mouse_button_up",
            &json!({"_session_id": sid}),
            Some(&json!({})),
        );
        let mut after_up = json!({
            "_session_id": sid,
            "from_zoom": true,
            "x": 40.0,
            "y": 50.0,
        });
        let err = map_args("mouse_drag", &mut after_up, &captures, zoom_space).unwrap_err();
        assert_eq!(
            err.structured_content.unwrap()["code"],
            "zoom_context_missing"
        );

        forget_session(sid);
    }

    #[test]
    fn fast_path_reread_preserves_frame_until_error_invalid_or_resize() {
        let sid = "cs-test-fast-path-reread";
        let captures = CaptureService::default();
        let space = CoordinateSpace {
            width: 500.0,
            height: 400.0,
        };
        let seed = || {
            record_tool_result(
                "get_window_state",
                &json!({"_session_id": sid, "pid": 15, "window_id": 25}),
                Some(&json!({
                    "pid": 15,
                    "window_id": 25,
                    "screenshot_width": 1000,
                    "screenshot_height": 800,
                    "window_bounds": {"x": 0, "y": 0, "width": 500, "height": 400},
                })),
            );
        };

        seed();
        // `since: "latest"` with omitted `include_screenshot` and no bounds preserves the frame.
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 15, "window_id": 25, "since": "latest"}),
            Some(&json!({"pid": 15, "window_id": 25})),
        );
        // Unchanged bounds (moved origin only) also preserves the frame.
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 15, "window_id": 25, "since": "latest"}),
            Some(&json!({
                "pid": 15,
                "window_id": 25,
                "window_bounds": {"x": 40, "y": 50, "width": 500, "height": 400},
            })),
        );
        let mut click =
            json!({"_session_id": sid, "pid": 15, "window_id": 25, "x": 10.0, "y": 20.0});
        map_args("click", &mut click, &captures, space).unwrap();
        approx(click["x"].as_f64().unwrap(), 20.0);
        approx(click["y"].as_f64().unwrap(), 40.0);

        for evicting_structured in [
            json!({"pid": 15, "window_id": 25, "screenshot_error": "minimized"}),
            json!({"pid": 15, "window_id": 25, "screenshot_frame_valid": false}),
            json!({
                "pid": 15,
                "window_id": 25,
                "window_bounds": {"x": 0, "y": 0, "width": 600, "height": 400},
            }),
        ] {
            seed();
            record_tool_result(
                "get_window_state",
                &json!({"_session_id": sid, "pid": 15, "window_id": 25, "since": "latest"}),
                Some(&evicting_structured),
            );
            let mut click =
                json!({"_session_id": sid, "pid": 15, "window_id": 25, "x": 10.0, "y": 20.0});
            let err = map_args("click", &mut click, &captures, space).unwrap_err();
            assert_eq!(
                err.structured_content.unwrap()["code"],
                "screenshot_context_missing",
                "{evicting_structured}"
            );
        }

        forget_session(sid);
    }

    #[test]
    fn held_window_is_shared_across_cursor_id_omission_and_cleared_on_button_up() {
        let sid = "cs-test-held-cursor-id";
        let captures = CaptureService::default();
        let space = CoordinateSpace {
            width: 500.0,
            height: 250.0,
        };
        record_tool_result(
            "get_window_state",
            &json!({"_session_id": sid, "pid": 21, "window_id": 32}),
            Some(
                &json!({"pid": 21, "window_id": 32, "screenshot_width": 1000, "screenshot_height": 500}),
            ),
        );
        record_tool_result(
            "mouse_button_down",
            &json!({"_session_id": sid, "pid": 21, "window_id": 32, "cursor_id": "c1"}),
            Some(&json!({})),
        );

        let mut drag = json!({"_session_id": sid, "x": 50.0, "y": 25.0});
        map_args("mouse_drag", &mut drag, &captures, space).unwrap();
        approx(drag["x"].as_f64().unwrap(), 100.0);
        approx(drag["y"].as_f64().unwrap(), 50.0);

        let mut up = json!({"_session_id": sid, "x": 60.0, "y": 30.0});
        map_args("mouse_button_up", &mut up, &captures, space).unwrap();
        approx(up["x"].as_f64().unwrap(), 120.0);
        approx(up["y"].as_f64().unwrap(), 60.0);

        record_tool_result(
            "mouse_button_up",
            &json!({"_session_id": sid}),
            Some(&json!({})),
        );
        let held = store().lock().unwrap().get(sid).and_then(|s| s.held_window);
        assert_eq!(held, None);
        let mut after_up = json!({"_session_id": sid, "x": 50.0, "y": 25.0});
        let err = map_args("mouse_drag", &mut after_up, &captures, space).unwrap_err();
        assert_eq!(
            err.structured_content.unwrap()["code"],
            "screenshot_context_missing"
        );
        forget_session(sid);

        let only_held = "cs-test-held-only";
        record_tool_result(
            "mouse_button_down",
            &json!({"_session_id": only_held, "pid": 21, "window_id": 32, "cursor_id": "c1"}),
            Some(&json!({})),
        );
        assert!(has_session(only_held));
        record_tool_result(
            "mouse_button_up",
            &json!({"_session_id": only_held}),
            Some(&json!({})),
        );
        assert!(!has_session(only_held));
    }

    #[test]
    fn zooms_are_bounded_and_pruned_on_window_eviction() {
        let cap_sid = "cs-test-zoom-cap";
        let captures = CaptureService::default();
        let space = CoordinateSpace {
            width: 100.0,
            height: 100.0,
        };

        for wid in 0..MAX_WINDOWS_PER_SESSION as u64 {
            record_tool_result(
                "zoom",
                &json!({"_session_id": cap_sid, "window_id": wid}),
                Some(&json!({"width": 200, "height": 200})),
            );
        }
        // Refresh window 0 so window 1 becomes the oldest zoom entry.
        record_tool_result(
            "zoom",
            &json!({"_session_id": cap_sid, "window_id": 0}),
            Some(&json!({"width": 300, "height": 300})),
        );
        for wid in (MAX_WINDOWS_PER_SESSION as u64)..(MAX_WINDOWS_PER_SESSION as u64 + 5) {
            record_tool_result(
                "zoom",
                &json!({"_session_id": cap_sid, "window_id": wid}),
                Some(&json!({"width": 200, "height": 200})),
            );
        }
        let zoom_count = store()
            .lock()
            .unwrap()
            .get(cap_sid)
            .map(|s| s.zooms.len())
            .unwrap();
        assert_eq!(zoom_count, MAX_WINDOWS_PER_SESSION);

        let mut kept = json!({"_session_id": cap_sid, "window_id": 0, "from_zoom": true, "x": 10.0, "y": 10.0});
        map_args("click", &mut kept, &captures, space).unwrap();
        approx(kept["x"].as_f64().unwrap(), 30.0);

        for evicted in 1..6u64 {
            let mut click = json!({"_session_id": cap_sid, "window_id": evicted, "from_zoom": true, "x": 10.0, "y": 10.0});
            let err = map_args("click", &mut click, &captures, space).unwrap_err();
            assert_eq!(
                err.structured_content.unwrap()["code"],
                "zoom_context_missing",
                "window {evicted} should have been evicted"
            );
        }
        forget_session(cap_sid);

        // Evicting a window prunes its zoom only when no other pid still holds that window_id.
        let evict_sid = "cs-test-zoom-window-evict";
        let record_win = |pid: i64, wid: u64| {
            record_tool_result(
                "get_window_state",
                &json!({"_session_id": evict_sid, "pid": pid, "window_id": wid}),
                Some(
                    &json!({"pid": pid, "window_id": wid, "screenshot_width": 400, "screenshot_height": 400}),
                ),
            );
        };
        record_win(1, 100);
        record_tool_result(
            "zoom",
            &json!({"_session_id": evict_sid, "pid": 1, "window_id": 100}),
            Some(&json!({"width": 200, "height": 200})),
        );
        record_win(2, 200);
        record_win(3, 200);
        record_tool_result(
            "zoom",
            &json!({"_session_id": evict_sid, "pid": 3, "window_id": 200}),
            Some(&json!({"width": 200, "height": 200})),
        );
        for i in 0..(MAX_WINDOWS_PER_SESSION - 2) as u64 {
            record_win(1, 1000 + i);
        }

        // (1, 100) was evicted and no other entry shares window_id 100.
        let mut z100 = json!({"_session_id": evict_sid, "pid": 1, "window_id": 100, "from_zoom": true, "x": 10.0, "y": 10.0});
        let err = map_args("click", &mut z100, &captures, space).unwrap_err();
        assert_eq!(
            err.structured_content.unwrap()["code"],
            "zoom_context_missing"
        );

        // Evict (2, 200); (3, 200) remains, so window_id 200's zoom stays intact.
        record_win(1, 2000);
        let mut z200 = json!({"_session_id": evict_sid, "pid": 3, "window_id": 200, "from_zoom": true, "x": 10.0, "y": 10.0});
        map_args("click", &mut z200, &captures, space).unwrap();
        approx(z200["x"].as_f64().unwrap(), 20.0);

        // Evict (3, 200); no entry shares window_id 200, so its zoom is pruned.
        record_win(1, 2001);
        let mut z200_gone = json!({"_session_id": evict_sid, "pid": 3, "window_id": 200, "from_zoom": true, "x": 10.0, "y": 10.0});
        let err = map_args("click", &mut z200_gone, &captures, space).unwrap_err();
        assert_eq!(
            err.structured_content.unwrap()["code"],
            "zoom_context_missing"
        );

        let (win_count, zoom_count) = store()
            .lock()
            .unwrap()
            .get(evict_sid)
            .map(|s| (s.windows.len(), s.zooms.len()))
            .unwrap();
        assert_eq!(win_count, MAX_WINDOWS_PER_SESSION);
        assert_eq!(zoom_count, 0);
        forget_session(evict_sid);
    }
}
