// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Resolve a command once, before the adapter can move the pointer or send
//! keys. The retained element stays in its native snapshot representation.

use super::{Clicks, OsBackend, OsCapabilities, Refusal};
use crate::{
    command::DeliveryMode,
    command::{Call, Pixels},
    element_token::ResolvedElement,
    observations::SnapshotPayload,
    protocol::ToolResult,
    security_prompt::PromptInput,
    text_sanitize::strip_unless_literal,
    tool_args::{parse_typed_projection, ArgsExt},
};
use cua_driver_contract::{
    ClickButton, DragInput, PressKeyInput, ScrollBy, ScrollDirection, ScrollInput, TypeTextInput,
};
use serde_json::{json, Value};
use std::sync::Arc;

pub struct Key {
    pub key: String,
    pub modifiers: Vec<String>,
    /// Hold the background lock across the check, the keys and the readback.
    pub locked: bool,
}

pub struct Text {
    pub text: String,
    /// The pause between characters, if the caller asked for one.
    pub delay_ms: Option<u64>,
    pub locked: bool,
}

/// One action on one resolved target. A token's window takes precedence over
/// an inferred one.
pub struct Input<B: OsBackend, T> {
    pub call: Call,
    pub action: T,
    pub desktop: bool,
    pub pid: u32,
    pub window_id: Option<u64>,
    pub element: ResolvedElement<<B::Snapshot as SnapshotPayload>::Element>,
    pub point: Option<(f64, f64)>,
}

/// The process a call names, by pid or by the token of an element in it.
fn target_pid<B: OsBackend>(os: &B, args: &Value, call: &Call) -> Result<u32, ToolResult> {
    let pid = if os.capabilities().token_names_pid {
        os.snapshots().target_pid(args)? as u32
    } else {
        args.require_u32("pid")?
    };
    os.admit_pid(pid, call.prompt)?;
    Ok(pid)
}

impl<B: OsBackend, T> Input<B, T> {
    pub fn index(&self) -> Option<usize> {
        match &self.element {
            ResolvedElement::None => None,
            ResolvedElement::Element { element_index, .. } => Some(*element_index),
        }
    }

    fn keyboard(
        os: &B,
        args: &Value,
        name: &str,
        call: Call,
        parse: impl FnOnce(bool) -> Result<T, ToolResult>,
    ) -> Result<Self, ToolResult> {
        let windows_alone = os.capabilities().windows_without_pid;
        let desktop = args.get("pid").is_none()
            && if windows_alone {
                call.desktop_frame
            } else {
                call.desktop_scope && args.get("window_id").is_none()
            };
        let action = parse(desktop)?;
        let pid = if desktop || windows_alone && args.get("pid").is_none() {
            0
        } else {
            target_pid(os, args, &call)?
        };
        let input = Self::resolve(os, args, call, action, desktop, pid)?;
        if !desktop {
            // A coordinate that is not a number is refused as well: without
            // it the keys would go to whatever holds the focus.
            let given = |name: &str| !args[name].is_null();
            if (given("x") || given("y")) && input.point.is_none() {
                return Err(invalid_pointer_arguments(
                    name,
                    "x and y must be passed together (a pixel focus point), or neither",
                ));
            }
            if input.point.is_some() && input.index().is_some() {
                return Err(ToolResult::error(format!(
                    "Pass either element_token (ax) or x,y (px) to {name}, not both."
                )));
            }
        }
        Ok(input)
    }

    fn resolve(
        os: &B,
        args: &Value,
        call: Call,
        action: T,
        desktop: bool,
        pid: u32,
    ) -> Result<Self, ToolResult> {
        let element = if desktop {
            ResolvedElement::None
        } else {
            os.snapshots().resolve(pid as i32, args)?
        };
        let window_id = match &element {
            ResolvedElement::Element { window_id, .. } => Some(*window_id),
            ResolvedElement::None => args.opt_u64("window_id"),
        };
        let point = args["x"].as_f64().zip(args["y"].as_f64());
        Ok(Self {
            call,
            action,
            desktop,
            pid,
            window_id,
            element,
            point,
        })
    }
}

impl<B: OsBackend> Input<B, Key> {
    pub(crate) fn key(os: &B, args: &Value, call: Call) -> Result<Self, ToolResult> {
        Self::keyboard(os, args, "press_key", call, |desktop| {
            let (key, modifiers) = if desktop {
                let input = parse_typed_projection::<PressKeyInput>("press_key", args)?;
                (input.key, input.modifiers.unwrap_or_default())
            } else {
                (args.require_str("key")?, args.str_array("modifiers"))
            };
            Ok(Key {
                key,
                modifiers,
                locked: args["locked_input"] == true,
            })
        })
    }
}

impl<B: OsBackend> Input<B, Text> {
    pub(crate) fn text(os: &B, args: &Value, call: Call) -> Result<Self, ToolResult> {
        Self::keyboard(os, args, "type_text", call, |desktop| {
            let text = if desktop {
                parse_typed_projection::<TypeTextInput>("type_text", args)?.text
            } else {
                args.require_str("text")?
            };
            Ok(Text {
                text: strip_unless_literal(&text, args).into_owned(),
                delay_ms: args.opt_u64("delay_ms"),
                locked: args["locked_input"] == true,
            })
        })
    }
}

impl<B: OsBackend> Input<B, String> {
    pub(crate) fn value(os: &B, args: &Value, call: Call) -> Result<Self, ToolResult> {
        let pid = target_pid(os, args, &call)?;
        let value = match &args["value"] {
            Value::String(text) => text.clone(),
            Value::Number(number) => number.to_string(),
            _ => {
                return Err(
                    ToolResult::error("set_value: 'value' must be a string or a number.")
                        .with_structured(json!({"code":"invalid_arguments"})),
                )
            }
        };
        let input = Self::resolve(os, args, call, value, false, pid)?;
        if input.index().is_none() {
            return Err(ToolResult::error(
                "set_value requires element_token to address the target element.",
            ));
        }
        Ok(input)
    }
}

pub fn invalid_pointer_arguments(tool: &str, detail: &str) -> ToolResult {
    let accepted = [
        "pid + element_token from get_window_state",
        "pid/window_id + x + y (window-local pixels of window_id; coordinate_frame:\"desktop\" for screen pixels)",
        "x + y + scope:\"desktop\" (screen pixels, no pid)",
    ];
    ToolResult::error(format!(
        "{tool}: invalid arguments: {detail}. Accepted forms: {}. No input was sent.",
        accepted.join("; ")
    ))
    .with_structured(json!({
        "code": "invalid_arguments",
        "tool": tool,
        "effect": "refused",
        "detail": detail,
        "accepted_forms": accepted,
    }))
}

/// Maximum number of waypoints accepted by `drag.path`.
pub const MAX_DRAG_WAYPOINTS: usize = 400;

/// A press at the first waypoint, held continuously through every waypoint to
/// the last. `waypoints` always holds at least two finite points.
#[derive(Clone)]
pub struct Drag {
    pub waypoints: Vec<(f64, f64)>,
    pub button: String,
    pub modifiers: Vec<String>,
    pub duration_ms: u64,
    pub steps: usize,
}

impl Drag {
    pub fn start(&self) -> (f64, f64) {
        self.waypoints.first().copied().unwrap_or_default()
    }

    pub fn end(&self) -> (f64, f64) {
        self.waypoints.last().copied().unwrap_or_default()
    }

    /// Motion count actually dispatched along the path (at least one step per
    /// segment so multi-point paths visit every waypoint).
    pub fn effective_steps(&self) -> usize {
        self.steps
            .max(self.waypoints.len().saturating_sub(1))
            .max(1)
    }
}

/// The button a window-target press uses. Backends treat an unknown name as
/// left, so it is refused here.
fn mouse_button(tool: &str, args: &Value) -> Result<String, ToolResult> {
    let button = args.str_or("button", "left").to_lowercase();
    match button.as_str() {
        "" => Ok("left".into()),
        "left" | "middle" | "right" => Ok(button),
        _ => Err(ToolResult::error(format!(
            "{tool}: unknown button \"{button}\" — expected one of left, right, middle."
        ))),
    }
}

#[test]
fn a_press_refuses_an_unknown_button() {
    for (args, expected) in [
        (json!({}), "left"),
        (json!({"button": ""}), "left"),
        (json!({"button": "Right"}), "right"),
    ] {
        assert_eq!(mouse_button("drag", &args).unwrap(), expected);
    }
    for button in ["none", "side"] {
        assert!(mouse_button("drag", &json!({ "button": button })).is_err());
    }
}

fn drag_steps(args: &Value) -> usize {
    args.u64_or("steps", 20).clamp(1, 200) as usize
}

fn parse_drag_path(args: &Value) -> Result<Option<Vec<(f64, f64)>>, ToolResult> {
    let Some(raw) = args.get("path").filter(|value| !value.is_null()) else {
        return Ok(None);
    };
    let has_endpoints = ["from_x", "from_y", "to_x", "to_y"]
        .into_iter()
        .any(|key| args.get(key).is_some_and(|value| !value.is_null()));
    if has_endpoints {
        return Err(invalid_pointer_arguments(
            "drag",
            "pass either path or from_x/from_y/to_x/to_y, not both",
        ));
    }
    let Some(items) = raw.as_array() else {
        return Err(invalid_pointer_arguments(
            "drag",
            "path must be an array of [x, y] waypoint pairs",
        ));
    };
    if items.len() < 2 {
        return Err(invalid_pointer_arguments(
            "drag",
            "path requires at least 2 [x, y] waypoints",
        ));
    }
    if items.len() > MAX_DRAG_WAYPOINTS {
        return Err(invalid_pointer_arguments(
            "drag",
            &format!("path accepts at most {MAX_DRAG_WAYPOINTS} waypoints"),
        ));
    }
    let mut points = Vec::with_capacity(items.len());
    for (idx, item) in items.iter().enumerate() {
        let Some(pair) = item.as_array().filter(|pair| pair.len() == 2) else {
            return Err(invalid_pointer_arguments(
                "drag",
                &format!("path[{idx}] must be a 2-element [x, y] array"),
            ));
        };
        let x = pair[0].as_f64().filter(|value| value.is_finite());
        let y = pair[1].as_f64().filter(|value| value.is_finite());
        let Some((x, y)) = x.zip(y) else {
            return Err(invalid_pointer_arguments(
                "drag",
                &format!("path[{idx}] coordinates must be finite numbers"),
            ));
        };
        points.push((x, y));
    }
    Ok(Some(points))
}

impl<B: OsBackend> Input<B, Drag> {
    /// Both ends, scaled from the caller's pixels.
    pub fn ends(&self, ratio: f64) -> [(f64, f64); 2] {
        scale_points([self.action.start(), self.action.end()], ratio)
    }

    /// All ordered waypoints, scaled from the caller's pixels.
    pub fn waypoints(&self, ratio: f64) -> Vec<(f64, f64)> {
        self.action
            .waypoints
            .iter()
            .map(|&(x, y)| (x * ratio, y * ratio))
            .collect()
    }

    pub(crate) fn drag(os: &B, args: &Value, call: Call) -> Result<Self, ToolResult> {
        let desktop =
            call.desktop_scope && args.get("pid").is_none() && args.get("window_id").is_none();
        let window_id = args.opt_u64("window_id");
        let steps = drag_steps(args);
        let duration_ms = args.u64_or("duration_ms", 500).min(10_000);
        let path_points = parse_drag_path(args)?;
        let (pid, waypoints, button, modifiers) = if desktop {
            if let Some(waypoints) = path_points {
                if let Some(mods) = args.get("modifier").filter(|value| !value.is_null()) {
                    let valid = mods
                        .as_array()
                        .is_some_and(|list| list.iter().all(Value::is_string));
                    if !valid {
                        return Err(invalid_pointer_arguments(
                            "drag",
                            "modifier must be an array of strings",
                        ));
                    }
                }
                (
                    0,
                    waypoints,
                    mouse_button("drag", args)?,
                    args.str_array("modifier"),
                )
            } else {
                let drag = parse_typed_projection::<DragInput>("drag", args)?;
                (
                    0,
                    vec![(drag.from_x, drag.from_y), (drag.to_x, drag.to_y)],
                    drag.button.unwrap_or(ClickButton::Left).as_str().to_owned(),
                    drag.modifier.unwrap_or_default(),
                )
            }
        } else {
            let pid = target_pid(os, args, &call)?;
            if os.capabilities().drag_needs_window && window_id.is_none() {
                return Err(ToolResult::error("drag requires window_id."));
            }
            let waypoints = match path_points {
                Some(waypoints) => waypoints,
                None => {
                    let coordinate = |name: &str| {
                        args.opt_f64(name)
                            .filter(|value| value.is_finite())
                            .ok_or_else(|| {
                                invalid_pointer_arguments(
                                    "drag",
                                    &format!(
                                        "{name} is missing (from_x/from_y/to_x/to_y are all required, or pass path)"
                                    ),
                                )
                            })
                    };
                    let from = (coordinate("from_x")?, coordinate("from_y")?);
                    let to = (coordinate("to_x")?, coordinate("to_y")?);
                    vec![from, to]
                }
            };
            (
                pid,
                waypoints,
                mouse_button("drag", args)?,
                args.str_array("modifier"),
            )
        };
        let from = waypoints[0];
        let action = Drag {
            waypoints,
            button,
            modifiers,
            duration_ms,
            steps,
        };
        Ok(Self {
            call,
            action,
            desktop,
            pid,
            window_id,
            element: ResolvedElement::None,
            point: Some(from),
        })
    }
}

pub fn scale_points<const N: usize>(points: [(f64, f64); N], ratio: f64) -> [(f64, f64); N] {
    points.map(|(x, y)| (x * ratio, y * ratio))
}

#[test]
fn drag_steps_stay_within_the_advertised_bounds() {
    // Without the bound, steps = u32::MAX holds the button through about
    // 4.3 billion motions.
    assert_eq!(drag_steps(&json!({ "steps": u32::MAX })), 200);
    assert_eq!(drag_steps(&json!({ "steps": 0 })), 1);
    assert_eq!(drag_steps(&json!({ "steps": 20 })), 20);
}

/// Wheel notches or keystroke repetitions accepted in one call. The input
/// schema advertises this range and both delivery paths enforce it.
const AMOUNT_MIN: u64 = 1;
const AMOUNT_MAX: u64 = 50;

fn clamp_amount(requested: u64) -> usize {
    requested.clamp(AMOUNT_MIN, AMOUNT_MAX) as usize
}

pub struct Scroll {
    pub direction: ScrollDirection,
    pub by: ScrollBy,
    pub amount: usize,
}

impl Scroll {
    /// Content coordinates in screen order. Right and down are positive.
    pub fn delta(&self, step: i32) -> (i32, i32) {
        match self.direction {
            ScrollDirection::Up => (0, -step),
            ScrollDirection::Down => (0, step),
            ScrollDirection::Right => (step, 0),
            ScrollDirection::Left => (-step, 0),
        }
    }
}

#[test]
fn wheel_offsets_use_screen_axes_before_native_sign_conversion() {
    use ScrollDirection::{Down, Left, Right, Up};
    let offset = |direction| {
        Scroll {
            direction,
            by: ScrollBy::Page,
            amount: 2,
        }
        .delta(3)
    };
    assert_eq!(
        [offset(Up), offset(Down), offset(Left), offset(Right)],
        [(0, -3), (0, 3), (-3, 0), (3, 0)]
    );
}

fn desktop_point(args: &Value) -> bool {
    args["pid"].is_null()
        && args["window_id"].is_null()
        && args["x"].is_number()
        && args["y"].is_number()
}

fn scope_required(tool: &str) -> ToolResult {
    ToolResult::error(format!("{tool}: x,y given with no pid/window_id requires scope=\"desktop\"; use get_desktop_state to pick coordinates, or pass a pid/window_id.")).with_structured(json!({
        "code":"desktop_coordinate_scope_required","suggestion":"pass scope=desktop"
    }))
}

/// Refuse half a point, and no point at all when the call names no element
/// either: `target` says whether it does, or needs neither.
fn require_point(args: &Value, tool: &str, target: bool) -> Result<(), ToolResult> {
    match (args["x"].is_number(), args["y"].is_number()) {
        (false, false) if !target => Err(invalid_pointer_arguments(
            tool,
            "no element_token and no x/y were given (a `target_id` is not an element handle)",
        )),
        (true, false) => Err(invalid_pointer_arguments(tool, "x was given without y")),
        (false, true) => Err(invalid_pointer_arguments(tool, "y was given without x")),
        _ => Ok(()),
    }
}

impl<B: OsBackend> Input<B, Scroll> {
    pub(crate) fn scroll(os: &B, args: &Value, call: Call) -> Result<Self, ToolResult> {
        let desktop =
            call.desktop_scope && args.get("pid").is_none() && args.get("window_id").is_none();
        if desktop {
            let input = parse_typed_projection::<ScrollInput>("scroll", args)?;
            let action = Scroll {
                direction: input.direction,
                by: input.by.unwrap_or(ScrollBy::Line),
                amount: clamp_amount(input.amount.unwrap_or(3)),
            };
            return Self::resolve(os, args, call, action, true, 0);
        }
        if desktop_point(args) {
            return Err(scope_required("scroll"));
        }
        let pid = target_pid(os, args, &call)?;
        let direction = serde_json::from_value(Value::String(args.require_str("direction")?))
            .map_err(|error| ToolResult::error(format!("Invalid scroll direction: {error}")))?;
        let by = serde_json::from_value(args.get("by").cloned().unwrap_or(json!("line")))
            .map_err(|error| ToolResult::error(format!("Invalid scroll by: {error}")))?;
        let amount = clamp_amount(args.u64_or("amount", 3));
        require_point(args, "scroll", true)?;
        let input = Self::resolve(
            os,
            args,
            call,
            Scroll {
                direction,
                by,
                amount,
            },
            false,
            pid,
        )?;
        if os.capabilities().scroll_takes_one_target
            && input.point.is_some()
            && input.index().is_some()
        {
            return Err(ToolResult::error(
                "Pass either element_token (ax) or x,y (px) to scroll, not both.",
            ));
        }
        Ok(input)
    }
}

#[test]
fn amount_is_clamped_to_the_advertised_range() {
    let amount = &super::Operation::Scroll
        .definition(cua_driver_contract::Platform::Macos)
        .input_schema["properties"]["amount"];
    assert_eq!(amount["minimum"], serde_json::json!(AMOUNT_MIN));
    assert_eq!(amount["maximum"], serde_json::json!(AMOUNT_MAX));
    assert_eq!(clamp_amount(1100), AMOUNT_MAX as usize);
    assert_eq!(clamp_amount(0), AMOUNT_MIN as usize);
    assert_eq!(clamp_amount(3), 3);
}

/// The longest wait for a focus click to take effect before keys follow it.
pub const FOCUS_CLICK_SETTLE: std::time::Duration = std::time::Duration::from_millis(120);

/// A keyboard tool's preliminary click uses the same snapshot, session,
/// coordinate transform and structured refusals as a standalone click.
pub struct FocusClick<'a> {
    pub pid: u32,
    pub window_id: Option<u64>,
    pub point: (f64, f64),
    /// `point` is in native window pixels, not screenshot pixels.
    pub native: bool,
    pub parent: &'a Call,
}

impl FocusClick<'_> {
    pub fn call(&self, foreground: bool) -> Call {
        let mut call = self.parent.clone();
        call.delivery = if foreground {
            DeliveryMode::Foreground
        } else {
            DeliveryMode::BackgroundStrict
        };
        call.pixels = if self.native {
            Pixels::Native
        } else {
            Pixels::Screenshot
        };
        // Placing the focus never answers a security prompt.
        call.prompt = PromptInput::Refuse;
        call.capture_id = None;
        call.desktop_read = None;
        call
    }

    pub async fn send<B: Clicks>(&self, os: &B, foreground: bool) -> Result<(), Refusal> {
        let call = self.call(foreground);
        os.admit_pid(self.pid, call.prompt)?;
        let focus_only = os.capabilities().focus_without_press && !foreground;
        let click = Input {
            call,
            action: Click {
                button: "left".into(),
                count: 1,
                modifiers: Vec::new(),
                action: if focus_only { "focus" } else { "press" }.into(),
                debug_image_out: None,
                recorded: None,
            },
            desktop: false,
            pid: self.pid,
            window_id: self.window_id,
            element: ResolvedElement::None,
            point: Some(self.point),
        };
        crate::engine::act::click(os, click).await?;
        if !crate::desktop_state::DesktopMode::foreground() {
            os.settle_focus_click(self.window_id, foreground).await;
        }
        Ok(())
    }
}

/// A pointer move without a button press. Without a window it moves only the
/// drawn cursor.
pub struct Hover {
    pub dwell_ms: Option<u64>,
}

impl<B: OsBackend> Input<B, Hover> {
    pub(crate) fn hover(os: &B, args: &Value, call: Call) -> Result<Self, ToolResult> {
        let capabilities = os.capabilities();
        let (_, point, window) = hover_target(args, &capabilities)?;
        let (pid, window_id) = window.unzip();
        if let Some(pid) = pid {
            os.admit_pid(pid, call.prompt)?;
        }
        Ok(Self {
            action: Hover {
                dwell_ms: args.opt_u64("dwell_ms"),
            },
            desktop: call.desktop_scope,
            call,
            pid: pid.unwrap_or_default(),
            window_id,
            element: ResolvedElement::None,
            point: Some(point),
        })
    }
}

type HoverTarget = (Call, (f64, f64), Option<(u32, u64)>);

fn hover_target(args: &Value, os: &OsCapabilities) -> Result<HoverTarget, ToolResult> {
    let point = crate::tool_args::hover_point(args)?;
    let call = Call::parse(args);
    let window = if !call.desktop_scope && args.get("window_id").is_some() {
        let window = (args.require_u32("pid")?, args.require_u64("window_id")?);
        if !os.addresses(window.0, window.1) {
            return Err(ToolResult::error(
                "hover: pid or window_id is out of range.",
            ));
        }
        Some(window)
    } else {
        None
    };
    let real_pointer = os.foreground_hover && window.is_some() && call.delivery.is_foreground();
    if !call.desktop_scope && !real_pointer && !crate::desktop_state::Dispatch::draw_cursor() {
        return Err(ToolResult::error("Enable the agent cursor for this session to move its overlay, or choose desktop scope to move the real pointer."));
    }
    Ok((call, point, window))
}

#[test]
fn real_pointer_control_requires_explicit_desktop_scope() {
    let os = OsCapabilities::LINUX;
    for scope in [None, Some("window"), Some("desktop")] {
        let (call, ..) = hover_target(&json!({"x":0,"y":1,"scope":scope}), &os).unwrap();
        assert_eq!(call.desktop_scope, scope == Some("desktop"));
    }
    assert!(hover_target(&json!({"x":3,"y":5,"pid":9}), &os).is_err());
}

#[tokio::test]
async fn a_foreground_hover_needs_no_agent_cursor_where_the_os_moves_the_pointer() {
    use crate::desktop_state::DesktopMode;
    let real = OsCapabilities::MACOS;
    DesktopMode::Foreground
        .scope(async {
            let window = json!({"x": 4, "y": 5, "pid": 1, "window_id": 2});
            let mut front = window.clone();
            front["delivery_mode"] = json!("foreground");
            let (call, _, aimed) = hover_target(&front, &real).unwrap();
            assert_eq!(aimed, Some((1, 2)));
            assert!(call.delivery.is_foreground());
            let bare = json!({"x": 4, "y": 5, "delivery_mode": "foreground"});
            assert!(hover_target(&bare, &real).is_err());
            assert!(hover_target(&window, &real).is_err());
            assert!(hover_target(&front, &OsCapabilities::LINUX).is_err());
        })
        .await;
}

pub struct Click {
    pub button: String,
    pub count: usize,
    pub modifiers: Vec<String>,
    pub action: String,
    /// Where to write an image of the clicked point, for diagnostics.
    pub debug_image_out: Option<String>,
    /// Set when the call's turn is being recorded. A backend that moves the
    /// aim while it prepares the target captures the final one here.
    pub recorded: Option<Arc<crate::recording::DispatchClick>>,
}

impl<B: OsBackend> Input<B, Click> {
    /// Recording precedes admission. Use the named image's own transform even
    /// if a newer screenshot has since replaced the window's default scale.
    pub(super) fn recording_point(&self, os: &B) -> Option<(f64, f64)> {
        use crate::capture_runtime::CaptureTarget;
        let (x, y) = self.point?;
        if let Some(id) = &self.call.capture_id {
            let captures = os.captures()?;
            let binding = captures.session_binding(self.call.session()).ok()?;
            let capture = captures
                .read_for_perception(id.parse().ok()?, &binding)
                .ok()?;
            let target = if self.desktop {
                CaptureTarget::PrimaryDesktop
            } else {
                CaptureTarget::Window {
                    pid: self.pid,
                    window_id: self.window_id?,
                }
            };
            return (capture.target() == &target)
                .then(|| capture.screenshot_to_action().apply(x, y));
        }
        if self.desktop || self.call.desktop_frame {
            return Some((x, y));
        }
        let scale = os
            .snapshots()
            .screenshot_scale(self.pid as i32, self.window_id, &self.call)
            .ok()?;
        Some((x * scale, y * scale))
    }

    pub(crate) fn click(os: &B, args: &Value, call: Call) -> Result<Self, ToolResult> {
        let invalid = |msg: &str| {
            ToolResult::error(msg.to_owned()).with_structured(json!({"code":"invalid_arguments"}))
        };
        if args.get("capture_id").is_some() && !(args["x"].is_number() && args["y"].is_number()) {
            return Err(invalid(
                "click.capture_id requires pixel coordinates x and y.",
            ));
        }
        let desktop = desktop_point(args);
        let (pid, button, count) = if desktop {
            if !call.desktop_scope {
                if os.capabilities().click_names_display {
                    return Err(ToolResult::error("click requires a window target for window pixels. For screen pixels from \
                        get_desktop_state, pass a desktop target with display_id=\"primary\".")
                        .with_structured(json!({"code":"desktop_scope_disabled","scope":args.str_or("scope","window"),"suggestion":"pass target={\"kind\":\"desktop\",\"display_id\":\"primary\"}"})));
                }
                return Err(scope_required("click"));
            }
            let click = crate::tool_args::parse_legacy_click_input(args)?;
            let count = u64::from(click.count.unwrap_or(1));
            if count == 0 {
                return Err(invalid("click.count must be at least 1."));
            }
            (
                0,
                click
                    .button
                    .unwrap_or(ClickButton::Left)
                    .as_str()
                    .to_owned(),
                count,
            )
        } else {
            let pid = target_pid(os, args, &call)?;
            (pid, mouse_button("click", args)?, args.u64_or("count", 1))
        };
        let action = args.str_or("action", "press");
        if os.capabilities().strict_click_count
            && !desktop
            && (!(1..=3).contains(&count) || count > 1 && (button != "left" || action != "press"))
        {
            return Err(ToolResult::error(
                "click.count must be 1–3. Multiple clicks require a left press.",
            ));
        }
        let click = Click {
            button,
            count: click_train(count),
            modifiers: args.str_array("modifier"),
            action,
            debug_image_out: args.opt_str("debug_image_out"),
            recorded: None,
        };
        let input = Input::resolve(os, args, call, click, desktop, pid)?;
        require_point(args, "click", input.index().is_some())?;
        if input.index().is_some() && input.call.capture_id.is_some() {
            return Err(invalid(
                "click.capture_id is valid only for the pixel x,y path, not element actions.",
            ));
        }
        Ok(input)
    }
}

fn click_train(requested: u64) -> usize {
    requested.clamp(1, 3) as usize
}

#[test]
fn a_click_needs_an_element_or_a_whole_point() {
    let check = |args: Value| require_point(&args, "click", !args["element_token"].is_null());
    assert!(check(json!({"pid": 1, "window_id": 2, "x": 3, "y": 4.5})).is_ok());
    assert!(check(json!({"pid": 1, "element_token": "s1:2"})).is_ok());
    for args in [
        json!({"target_id": "s1:147", "pid": 1867}),
        json!({"x": 1, "y": null}),
        json!({"y": 1, "element_token": "s1:2"}),
    ] {
        let refusal = check(args).unwrap_err().structured_content.unwrap();
        assert_eq!(refusal["code"], "invalid_arguments");
        assert_eq!(refusal["effect"], "refused");
        assert_eq!(refusal["accepted_forms"].as_array().unwrap().len(), 3);
    }
}

#[test]
fn click_trains_stop_at_the_advertised_triple_click() {
    let count = &super::Operation::Click
        .definition(cua_driver_contract::Platform::Linux)
        .input_schema["properties"]["count"];
    assert_eq!(
        (count["minimum"].as_u64(), count["maximum"].as_u64()),
        (Some(1), Some(3))
    );
    assert_eq!(click_train(20), 3);
    assert_eq!(click_train(2), 2);
}
