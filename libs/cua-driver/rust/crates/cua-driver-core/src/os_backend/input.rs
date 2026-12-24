// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Resolve a command once, before the adapter can move the pointer or send
//! keys. The retained element stays in its native snapshot representation.

use super::OsBackend;
use crate::{
    delivery::DeliveryMode,
    element_token::ResolvedElement,
    protocol::ToolResult,
    snapshot_store::SnapshotPayload,
    text_sanitize::strip_unless_literal,
    tool_args::{parse_typed_projection, ArgsExt},
};
use cua_driver_contract::{
    ClickButton, DragInput, Platform, PressKeyInput, ScrollBy, ScrollDirection, ScrollInput,
    TypeTextInput,
};
use serde_json::{json, Value};

pub struct Key {
    pub key: String,
    pub modifiers: Vec<String>,
}

/// Native extensions (security context, session, diagnostics) are carried
/// through unchanged. A token's window takes precedence over an inferred one.
pub struct Input<B: OsBackend, T> {
    pub args: Value,
    pub action: T,
    pub desktop: bool,
    pub pid: u32,
    pub window_id: Option<u64>,
    pub element: ResolvedElement<<B::Snapshot as SnapshotPayload>::Element>,
    pub point: Option<(f64, f64)>,
    pub delivery: DeliveryMode,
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
        args: Value,
        name: &str,
        parse: impl FnOnce(&Value, bool) -> Result<T, ToolResult>,
    ) -> Result<Self, ToolResult> {
        let desktop = args.get("pid").is_none()
            && if B::PLATFORM == Platform::Linux {
                args["scope"] == "desktop" || args["coordinate_frame"] == "desktop"
            } else {
                args["scope"] == "desktop" && args.get("window_id").is_none()
            };
        let action = parse(&args, desktop)?;
        let pid = if desktop { 0 } else { os.target_pid(&args)? };
        let input = Self::resolve(os, args, action, desktop, pid)?;
        if !desktop {
            let x = input.args["x"].as_f64();
            let y = input.args["y"].as_f64();
            if x.is_some() != y.is_some() {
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
        args: Value,
        action: T,
        desktop: bool,
        pid: u32,
    ) -> Result<Self, ToolResult> {
        let element = if desktop {
            ResolvedElement::None
        } else {
            os.snapshots().resolve(pid as i32, &args)?
        };
        let window_id = match &element {
            ResolvedElement::Element { window_id, .. } => Some(*window_id),
            ResolvedElement::None => args.opt_u64("window_id"),
        };
        let delivery = DeliveryMode::from_args(&args);
        let point = args["x"].as_f64().zip(args["y"].as_f64());
        Ok(Self {
            args,
            action,
            desktop,
            pid,
            window_id,
            element,
            point,
            delivery,
        })
    }
}

impl<B: OsBackend> Input<B, Key> {
    pub(super) fn key(os: &B, args: Value) -> Result<Self, ToolResult> {
        Self::keyboard(os, args, "press_key", |args, desktop| {
            if desktop {
                let input = parse_typed_projection::<PressKeyInput>("press_key", args)?;
                Ok(Key {
                    key: input.key,
                    modifiers: input.modifiers.unwrap_or_default(),
                })
            } else {
                Ok(Key {
                    key: args.require_str("key")?,
                    modifiers: args.str_array("modifiers"),
                })
            }
        })
    }
}

impl<B: OsBackend> Input<B, String> {
    pub(super) fn text(os: &B, args: Value) -> Result<Self, ToolResult> {
        Self::keyboard(os, args, "type_text", |args, desktop| {
            let text = if desktop {
                parse_typed_projection::<TypeTextInput>("type_text", args)?.text
            } else {
                args.require_str("text")?
            };
            Ok(strip_unless_literal(&text, args).into_owned())
        })
    }

    pub(super) fn value(os: &B, args: Value) -> Result<Self, ToolResult> {
        let pid = if B::PLATFORM == Platform::Linux {
            args.require_u32("pid")?
        } else {
            os.target_pid(&args)?
        };
        let value = match &args["value"] {
            Value::String(text) => text.clone(),
            Value::Number(number) if B::PLATFORM == Platform::Linux => number.to_string(),
            _ if B::PLATFORM == Platform::Linux => {
                return Err(
                    ToolResult::error("set_value: 'value' must be a string or a number.")
                        .with_structured(json!({"code":"invalid_arguments"})),
                )
            }
            _ => args.require_str("value")?,
        };
        let input = Self::resolve(os, args, value, false, pid)?;
        if input.index().is_none() {
            return Err(ToolResult::error(
                "set_value requires element_token to address the target element.",
            ));
        }
        Ok(input)
    }
}

/// Desktop injection is not a readback of the recipient.
pub fn desktop_input_result(message: impl Into<String>, path: &str) -> ToolResult {
    ToolResult::text(message.into())
        .with_structured(json!({"scope":"desktop","path":path,"effect":"unverifiable"}))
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

pub struct Drag {
    pub args: Value,
    pub pid: Option<u32>,
    pub window_id: Option<u64>,
    pub points: [(f64, f64); 2],
    pub button: String,
    pub modifiers: Vec<String>,
    pub duration_ms: u64,
    pub steps: usize,
    pub delivery: DeliveryMode,
}

fn drag_steps(args: &Value) -> usize {
    args.u64_or("steps", 20).clamp(1, 200) as usize
}

impl Drag {
    pub(super) fn parse<B: OsBackend>(os: &B, args: Value) -> Result<Self, ToolResult> {
        let desktop = args["scope"] == "desktop"
            && args.get("pid").is_none()
            && args.get("window_id").is_none();
        let window_id = args.opt_u64("window_id");
        let (pid, points, button, modifiers) = if desktop {
            let d = parse_typed_projection::<DragInput>("drag", &args)?;
            (
                None,
                [(d.from_x, d.from_y), (d.to_x, d.to_y)],
                d.button.unwrap_or(ClickButton::Left).as_str().to_owned(),
                d.modifier.unwrap_or_default(),
            )
        } else {
            let pid = if B::PLATFORM == Platform::Linux {
                args.require_u32("pid")?
            } else {
                os.target_pid(&args)?
            };
            if B::PLATFORM == Platform::Linux && window_id.is_none() {
                return Err(ToolResult::error("window_id is required on Linux."));
            }
            let coordinate = |name: &str| {
                args.opt_f64(name).ok_or_else(|| {
                    invalid_pointer_arguments(
                        "drag",
                        &format!("{name} is missing (from_x/from_y/to_x/to_y are all required)"),
                    )
                })
            };
            let points = [
                (coordinate("from_x")?, coordinate("from_y")?),
                (coordinate("to_x")?, coordinate("to_y")?),
            ];
            (
                Some(pid),
                points,
                args.str_or("button", "left"),
                args.str_array("modifier"),
            )
        };
        let steps = drag_steps(&args);
        let duration_ms = args.u64_or("duration_ms", 500).min(10_000);
        let delivery = DeliveryMode::from_args(&args);
        Ok(Self {
            args,
            pid,
            window_id,
            points,
            button,
            modifiers,
            duration_ms,
            steps,
            delivery,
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

fn require_pair(args: &Value, tool: &str) -> Result<(), ToolResult> {
    match (args["x"].is_number(), args["y"].is_number()) {
        (true, false) => Err(invalid_pointer_arguments(tool, "x was given without y")),
        (false, true) => Err(invalid_pointer_arguments(tool, "y was given without x")),
        _ => Ok(()),
    }
}

impl<B: OsBackend> Input<B, Scroll> {
    pub(super) fn scroll(os: &B, args: Value) -> Result<Self, ToolResult> {
        let desktop = args["scope"] == "desktop"
            && args.get("pid").is_none()
            && args.get("window_id").is_none();
        if desktop {
            let input = parse_typed_projection::<ScrollInput>("scroll", &args)?;
            let action = Scroll {
                direction: input.direction,
                by: input.by.unwrap_or(ScrollBy::Line),
                amount: clamp_amount(input.amount.unwrap_or(3)),
            };
            return Self::resolve(os, args, action, true, 0);
        }
        if B::PLATFORM == Platform::Windows && desktop_point(&args) {
            return Err(scope_required("scroll"));
        }
        let pid = if B::PLATFORM == Platform::Linux {
            args.require_u32("pid")?
        } else {
            os.target_pid(&args)?
        };
        let direction = serde_json::from_value(Value::String(args.require_str("direction")?))
            .map_err(|error| ToolResult::error(format!("Invalid scroll direction: {error}")))?;
        let by = serde_json::from_value(args.get("by").cloned().unwrap_or(json!("line")))
            .map_err(|error| ToolResult::error(format!("Invalid scroll by: {error}")))?;
        let amount = clamp_amount(args.u64_or("amount", 3));
        require_pair(&args, "scroll")?;
        let input = Self::resolve(
            os,
            args,
            Scroll {
                direction,
                by,
                amount,
            },
            false,
            pid,
        )?;
        if B::PLATFORM == Platform::Linux && input.point.is_some() && input.index().is_some() {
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

/// A keyboard tool's preliminary click uses the same snapshot, session,
/// coordinate transform and structured refusals as a standalone click.
pub struct FocusClick<'a> {
    pub pid: u32,
    pub window_id: Option<u64>,
    pub point: (f64, f64),
    pub native: bool,
    pub parent: &'a Value,
}

impl FocusClick<'_> {
    pub fn arguments(&self, platform: Platform, foreground: bool) -> Value {
        let (x, y) = self.point;
        let mut args = json!({
            "pid": self.pid, "x": x, "y": y,
            "delivery_mode": if foreground {"foreground"} else {"background"},
        });
        if let Some(id) = self.window_id {
            args["window_id"] = json!(id);
        }
        for key in [
            "session",
            "_session_id",
            "_transport_session_id",
            "cursor_id",
            "scope",
            "coordinate_frame",
        ] {
            if let Some(value) = self.parent.get(key) {
                args[key] = value.clone();
            }
        }
        if platform == Platform::Macos {
            args["action"] = json!(if foreground { "press" } else { "focus" });
            if self.native {
                args[crate::snapshot_store::NATIVE_WINDOW_PIXELS_ARG] = json!(true);
            }
        } else if self.native {
            args["_native_coordinates"] = json!(true);
        }
        args
    }

    pub async fn send<B: OsBackend>(&self, os: &B, foreground: bool) -> Result<(), ToolResult> {
        let args = self.arguments(B::PLATFORM, foreground);
        let result = Pointer::parse(os, args)?.deliver(os).await;
        if result.is_error == Some(true) {
            return Err(result);
        }
        // The protected Win32 and Linux routes queue focus asynchronously.
        // macOS confirms the focused element before continuing.
        if B::PLATFORM != Platform::Macos && !crate::desktop_state::DesktopMode::foreground() {
            tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        }
        Ok(())
    }
}

/// Hover has its own validation and never reaches button dispatch.
pub struct Hover {
    pub args: Value,
    pub point: (f64, f64),
    pub desktop: bool,
    pub window: Option<crate::desktop_state::Window>,
}

impl Hover {
    fn parse(args: Value, platform: Platform) -> Result<Self, ToolResult> {
        let point = crate::tool_args::hover_point(&args)?;
        let desktop = args["scope"] == "desktop";
        let window = if !desktop && args.get("window_id").is_some() {
            let pid = args.require_u32("pid")?;
            let id = args.require_u64("window_id")?;
            if platform == Platform::Macos && (pid > i32::MAX as u32 || id > u32::MAX as u64) {
                return Err(ToolResult::error(
                    "hover: pid or window_id out of range for macOS",
                ));
            }
            Some(crate::desktop_state::Window { pid, id })
        } else {
            None
        };
        if !desktop && !crate::desktop_state::Dispatch::draw_cursor() {
            return Err(ToolResult::error("Enable the agent cursor for this session to move its overlay, or choose desktop scope to move the real pointer."));
        }
        Ok(Self {
            args,
            point,
            desktop,
            window,
        })
    }
}

#[test]
fn real_pointer_control_requires_explicit_desktop_scope() {
    for platform in [Platform::Macos, Platform::Linux, Platform::Windows] {
        for scope in [None, Some("window"), Some("desktop")] {
            let hover = Hover::parse(json!({"x":0,"y":1,"scope":scope}), platform).unwrap();
            assert_eq!(hover.desktop, scope == Some("desktop"));
        }
        assert!(Hover::parse(json!({"x":3,"y":5,"pid":9}), platform).is_err());
    }
}

pub struct Click {
    pub button: String,
    pub count: usize,
    pub modifiers: Vec<String>,
    pub action: String,
    pub capture_id: Option<String>,
}

pub(super) enum Pointer<B: OsBackend> {
    Hover(Hover),
    Click(Input<B, Click>),
}

pub fn is_windowless_desktop_action(args: &Value) -> bool {
    args["scope"] == "desktop" && desktop_point(args)
}

impl<B: OsBackend> Pointer<B> {
    pub(super) async fn deliver(self, os: &B) -> ToolResult {
        match self {
            Self::Click(input) => os.click(input).await,
            Self::Hover(hover) => os.hover(hover).await,
        }
    }

    pub(super) fn parse(os: &B, args: Value) -> Result<Self, ToolResult> {
        if args["button"] == "none" {
            return Hover::parse(args, B::PLATFORM).map(Self::Hover);
        }
        if args.get("dwell_ms").is_some() {
            return Err(ToolResult::error("dwell_ms requires button=none"));
        }
        let capture_id = args.opt_str("capture_id");
        let invalid = |msg: &str| {
            ToolResult::error(msg.to_owned()).with_structured(json!({"code":"invalid_arguments"}))
        };
        if args.get("capture_id").is_some() && !(args["x"].is_number() && args["y"].is_number()) {
            return Err(invalid(
                "click.capture_id requires pixel coordinates x and y.",
            ));
        }
        let desktop = desktop_point(&args);
        let (pid, button, count) = if desktop {
            if !is_windowless_desktop_action(&args) {
                if B::PLATFORM == Platform::Macos {
                    return Err(ToolResult::error("click requires a window target for window pixels. For screen pixels from \
                        get_desktop_state, pass a desktop target with display_id=\"primary\".")
                        .with_structured(json!({"code":"desktop_scope_disabled","scope":args.str_or("scope","window"),"suggestion":"pass target={\"kind\":\"desktop\",\"display_id\":\"primary\"}"})));
                }
                return Err(scope_required("click"));
            }
            let click = crate::tool_args::parse_legacy_click_input(&args)?;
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
            let pid = if B::PLATFORM == Platform::Linux {
                args.require_u32("pid")?
            } else {
                os.target_pid(&args)?
            };
            let mut button = args.str_or("button", "left").to_lowercase();
            if button.is_empty() {
                button = "left".into();
            }
            if !matches!(button.as_str(), "left" | "middle" | "right") {
                return Err(ToolResult::error(format!(
                    "click: unknown button \"{button}\" — expected one of left, right, middle."
                )));
            }
            (pid, button, args.u64_or("count", 1))
        };
        let action = args.str_or("action", "press");
        if B::PLATFORM == Platform::Macos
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
            capture_id,
        };
        let input = Input::resolve(os, args, click, desktop, pid)?;
        if input.index().is_some() && input.action.capture_id.is_some() {
            return Err(invalid(
                "click.capture_id is valid only for the pixel x,y path, not element actions.",
            ));
        }
        Ok(Self::Click(input))
    }
}

fn click_train(requested: u64) -> usize {
    requested.clamp(1, 3) as usize
}

#[test]
fn click_trains_stop_at_the_advertised_triple_click() {
    let count = &super::Operation::Click
        .definition(Platform::Linux)
        .input_schema["properties"]["count"];
    assert_eq!(
        (count["minimum"].as_u64(), count["maximum"].as_u64()),
        (Some(1), Some(3))
    );
    assert_eq!(click_train(20), 3);
    assert_eq!(click_train(2), 2);
}
