// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::wire::Operation;
use crate::{
    command::Call,
    element_token::ResolvedElement,
    observations::{ElementAddress, ObservationRefusal, Observations, SnapshotPayload},
    os::*,
    protocol::ToolResult,
    text_sanitize::strip_unless_literal,
    tool_args::{parse_typed_projection, ArgsExt},
};
use cua_driver_contract::{
    ClickButton, DragInput, PressKeyInput, ScrollBy, ScrollInput, TypeTextInput,
};
use serde_json::{json, Value};

impl Call {
    /// An explicit capture is checked at admission. Implicit named displays
    /// must still be live, even for a call without a point.
    pub(crate) async fn desktop_input_frame(
        &self,
        os: &impl Os,
        operation: Operation,
        previous: Option<crate::coordinate_space::Frame>,
    ) -> Result<Option<DisplayFrame>, Refusal> {
        if self.capture_id.is_some() {
            return Ok(None);
        }
        let unbound = self.pixels == crate::command::Pixels::Screenshot
            && previous.is_none()
            && matches!(
                operation,
                Operation::Click | Operation::Hover | Operation::Drag | Operation::Scroll
            );
        if self.display_id() == "primary" && !unbound && previous.is_none_or(|f| f.origin == (0, 0))
        {
            return Ok(None);
        }
        let frame = self.live_display(os).await?;
        // Before any read, only a point-based display accepts raw backing
        // pixels. The other adapters accept native desktop coordinates.
        if unbound && os.capabilities().points {
            if operation == Operation::Scroll {
                self.require_desktop_state("scroll")?;
            }
            return Ok(Some(frame));
        }
        Ok(Some(DisplayFrame { scale: 1., ..frame }))
    }
}

impl<'a> ElementAddress<'a> {
    pub(crate) fn decode(pid: i32, args: &'a Value) -> Option<Self> {
        Some(Self {
            pid,
            token: args.get("element_token")?.as_str()?,
            window_id: args["window_id"].as_u64(),
            session: args["session"].as_str(),
        })
    }
}

impl<S: SnapshotPayload> Observations<S> {
    pub fn resolve(
        &self,
        pid: i32,
        args: &Value,
    ) -> Result<ResolvedElement<S::Element>, ToolResult> {
        Ok(self.locate(pid, args)?)
    }

    /// The element a call's token names.
    pub(crate) fn locate(
        &self,
        pid: i32,
        args: &Value,
    ) -> Result<ResolvedElement<S::Element>, ObservationRefusal> {
        match ElementAddress::decode(pid, args) {
            Some(address) => self.locate_token(address),
            None if args["element_token"].is_null() => Ok(ResolvedElement::None),
            // A malformed token must never fall back to unaddressed keyboard input.
            None => Err(self.invalid_token(pid, args["session"].as_str(), &args["element_token"])),
        }
    }
}

/// The process a call names, by pid or by the token of an element in it.
fn named_pid<B: Os>(os: &B, args: &Value) -> Result<u32, ToolResult> {
    if os.capabilities().token_names_pid {
        Ok(os.snapshots().target_pid(args)? as u32)
    } else {
        Ok(args.require_u32("pid")?)
    }
}

/// [`named_pid`], once the call may send input to it.
fn target_pid<B: Os>(os: &B, args: &Value, call: &Call) -> Result<u32, ToolResult> {
    let pid = named_pid(os, args)?;
    os.admit_pid(pid, call.prompt)?;
    Ok(pid)
}

/// The modifier keys a call holds, each once and by the name every route of
/// this OS knows. An unknown name is refused: a route that skips it would type
/// the bare key or make a plain click.
fn held_modifiers(
    os: &OsCapabilities,
    args: &Value,
    field: &str,
) -> Result<Vec<String>, ToolResult> {
    let mut held = Vec::new();
    for name in args.str_array(field)? {
        let key = match name.trim().to_lowercase().as_str() {
            "ctrl" | "control" => "ctrl",
            "shift" => "shift",
            "alt" | "option" | "opt" | "menu" | "mod1" => "alt",
            "cmd" | "command" | "super" | "meta" | "win" | "windows" | "mod4" => os.command_key,
            "fn" | "function" if os.fn_key => "fn",
            _ => {
                let or_fn = if os.fn_key { ", fn" } else { "" };
                return Err(ToolResult::error(format!(
                    "{field}: {name:?} is not a modifier key. Use ctrl, shift, alt, {}{or_fn}. \
                     No input was sent.",
                    os.command_key
                ))
                .with_structured(json!({"code": "invalid_arguments", "field": field})));
            }
        };
        if !held.iter().any(|other| other == key) {
            held.push(key.to_owned());
        }
    }
    Ok(held)
}

impl<B: Os, T> Input<B, T> {
    fn keyboard(
        os: &B,
        args: &Value,
        name: &str,
        mut call: Call,
        parse: impl FnOnce(bool, &mut Call) -> Result<T, ToolResult>,
    ) -> Result<Self, ToolResult> {
        let windows_alone = os.capabilities().windows_without_pid;
        let desktop = args.get("pid").is_none()
            && if windows_alone {
                call.desktop_frame
            } else {
                call.desktop_scope && args.get("window_id").is_none()
            };
        let action = parse(desktop, &mut call)?;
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

impl<B: Os> Input<B, Key> {
    pub(crate) fn key(os: &B, args: &Value, call: Call) -> Result<Self, ToolResult> {
        Self::keyboard(os, args, "press_key", call, |desktop, call| {
            let key = if desktop {
                parse_typed_projection::<PressKeyInput>("press_key", args)?.key
            } else {
                args.require_str("key")?
            };
            let modifiers = held_modifiers(&os.capabilities(), args, "modifiers")?;
            // With a point, the key follows a click there, which could land on
            // any button of a prompt.
            if args["x"].is_null() && args["y"].is_null() {
                call.prompt = call.prompt.for_key(&key, &modifiers);
            }
            Ok(Key {
                key,
                modifiers,
                locked: args["locked_input"] == true,
            })
        })
    }
}

impl<B: Os> Input<B, Text> {
    pub(crate) fn text(os: &B, args: &Value, call: Call) -> Result<Self, ToolResult> {
        Self::keyboard(os, args, "type_text", call, |desktop, _| {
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

impl<B: Os> Input<B, String> {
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

impl<B: Os> Input<B, Drag> {
    pub(crate) fn drag(os: &B, args: &Value, call: Call) -> Result<Self, ToolResult> {
        let desktop =
            call.desktop_scope && args.get("pid").is_none() && args.get("window_id").is_none();
        let window_id = args.opt_u64("window_id");
        let steps = drag_steps(args);
        let duration_ms = args.u64_or("duration_ms", 500).min(10_000);
        let path_points = parse_drag_path(args)?;
        let modifiers = held_modifiers(&os.capabilities(), args, "modifier")?;
        let (pid, waypoints, button) = if desktop {
            if let Some(waypoints) = path_points {
                (0, waypoints, mouse_button("drag", args)?)
            } else {
                let drag = parse_typed_projection::<DragInput>("drag", args)?;
                (
                    0,
                    vec![(drag.from_x, drag.from_y), (drag.to_x, drag.to_y)],
                    drag.button.unwrap_or(ClickButton::Left).as_str().to_owned(),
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
            (pid, waypoints, mouse_button("drag", args)?)
        };
        let from = waypoints[0];
        let action = Drag {
            path: crate::drag_path::DragPath::through(waypoints, steps),
            button,
            modifiers,
            duration_ms,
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

#[test]
fn wheel_offsets_use_screen_axes_before_native_sign_conversion() {
    use cua_driver_contract::ScrollDirection::{Down, Left, Right, Up};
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

impl<B: Os> Input<B, Scroll> {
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
    let amount = &Operation::Scroll
        .definition(cua_driver_contract::Platform::Macos)
        .input_schema["properties"]["amount"];
    assert_eq!(amount["minimum"], serde_json::json!(AMOUNT_MIN));
    assert_eq!(amount["maximum"], serde_json::json!(AMOUNT_MAX));
    assert_eq!(clamp_amount(1100), AMOUNT_MAX as usize);
    assert_eq!(clamp_amount(0), AMOUNT_MIN as usize);
    assert_eq!(clamp_amount(3), 3);
}
impl<B: Os> Input<B, Hover> {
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

impl<B: Os> Input<B, Click> {
    pub(crate) fn click(os: &B, args: &Value, mut call: Call) -> Result<Self, ToolResult> {
        let invalid = |msg: &str| {
            ToolResult::error(msg.to_owned()).with_structured(json!({"code":"invalid_arguments"}))
        };
        if args.get("capture_id").is_some() && !(args["x"].is_number() && args["y"].is_number()) {
            return Err(invalid(
                "click.capture_id requires pixel coordinates x and y.",
            ));
        }
        let count_arg = args
            .as_object()
            .map(crate::tool_args::resolve_click_count_value)
            .transpose()
            .map_err(invalid)?
            .flatten();
        let validated_count = match count_arg {
            None => 1,
            Some(raw) => raw
                .as_u64()
                .filter(|n| (1..=3).contains(n))
                .ok_or_else(|| {
                    invalid(
                        "click.count must be an integer from 1 to 3 (1 = single, 2 = double, 3 = triple click).",
                    )
                })?,
        };
        let desktop = desktop_point(args);
        let (pid, button, count) = if desktop {
            if !call.desktop_scope {
                if os.capabilities().click_names_display {
                    return Err(ToolResult::error("click requires a window target for window pixels. For screen pixels from \
                        get_desktop_state, pass a desktop target with the same display_id.")
                        .with_structured(json!({"code":"desktop_scope_disabled","scope":args.str_or("scope","window"),"suggestion":"pass target={\"kind\":\"desktop\",\"display_id\":\"primary\"}"})));
                }
                return Err(scope_required("click"));
            }
            let click = crate::tool_args::parse_legacy_click_input(args)?;
            (
                0,
                click
                    .button
                    .unwrap_or(ClickButton::Left)
                    .as_str()
                    .to_owned(),
                validated_count,
            )
        } else {
            let pid = named_pid(os, args)?;
            (pid, mouse_button("click", args)?, validated_count)
        };
        let action = args.str_or("action", "press");
        if os.capabilities().strict_click_count
            && !desktop
            && count > 1
            && (button != "left" || action != "press")
        {
            return Err(ToolResult::error(
                "click.count must be 1–3. Multiple clicks require a left press.",
            ));
        }
        let hold = match args.get("hold") {
            None => None,
            Some(v) if v == "down" => Some(Hold::Down),
            Some(v) if v == "up" => Some(Hold::Up),
            _ => return Err(invalid("click.hold must be down or up.")),
        };
        if hold.is_some()
            && (validated_count != 1
                || args.get("action").is_some_and(|v| v != "press")
                || args
                    .get("modifier")
                    .is_some_and(|v| v.as_array().is_none_or(|a| !a.is_empty())))
        {
            return Err(invalid("click.hold requires one unmodified press."));
        }
        let click = Click {
            hold,
            button,
            count: click_train(count),
            modifiers: held_modifiers(&os.capabilities(), args, "modifier")?,
            action,
            debug_image_out: args.opt_str("debug_image_out"),
            recorded: None,
        };
        call.prompt = call.prompt.for_press(&click);
        if !desktop {
            os.admit_pid(pid, call.prompt)?;
        }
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

#[test]
fn modifier_names_reach_each_os_as_the_ones_all_its_routes_know() {
    let held = |os: &OsCapabilities, names: Value| {
        held_modifiers(os, &json!({ "modifier": names }), "modifier").map_err(|refusal| {
            let refusal = refusal.structured_content.unwrap();
            assert_eq!(refusal["code"], "invalid_arguments");
            assert_eq!(refusal["field"], "modifier");
        })
    };
    for (os, command) in [
        (OsCapabilities::MACOS, "cmd"),
        (OsCapabilities::WINDOWS, "win"),
        (OsCapabilities::LINUX, "super"),
    ] {
        for name in ["cmd", "Command", "super", "meta", "win", "windows"] {
            assert_eq!(held(&os, json!([name])).unwrap(), [command], "{name}");
        }
        let names = json!(["Control", "ctrl", "option", "Alt", " shift "]);
        assert_eq!(held(&os, names).unwrap(), ["ctrl", "alt", "shift"]);
        for unknown in ["hyper", "cmdorctrl", "a", ""] {
            assert!(held(&os, json!(["ctrl", unknown])).is_err(), "{unknown:?}");
        }
        assert_eq!(held(&os, json!(["fn"])).is_ok(), os.fn_key);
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
    let count = &Operation::Click
        .definition(cua_driver_contract::Platform::Linux)
        .input_schema["properties"]["count"];
    assert_eq!(
        (count["minimum"].as_u64(), count["maximum"].as_u64()),
        (Some(1), Some(3))
    );
    assert_eq!(click_train(20), 3);
    assert_eq!(click_train(2), 2);
}

#[test]
fn click_count_alias_and_bounds_are_validated() {
    let mut aliased = json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "click_count": 3});
    crate::wire::normalize_argument_aliases("click", &mut aliased).unwrap();
    assert_eq!(aliased["count"], 3);
    assert!(aliased.get("click_count").is_none());

    let mut matching =
        json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "count": 3, "click_count": 3});
    crate::wire::normalize_argument_aliases("click", &mut matching).unwrap();
    assert_eq!(matching["count"], 3);
    assert!(matching.get("click_count").is_none());

    let mut null_alias = json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "click_count": null});
    crate::wire::normalize_argument_aliases("click", &mut null_alias).unwrap();
    assert!(null_alias.get("click_count").is_none());
    assert!(null_alias.get("count").is_none());

    let mut conflict =
        json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "count": 1, "click_count": 3});
    assert!(crate::wire::normalize_argument_aliases("click", &mut conflict).is_err());

    let mut hover_args = json!({"x": 10, "y": 20, "click_count": 2});
    crate::wire::normalize_argument_aliases("hover", &mut hover_args).unwrap();
    assert_eq!(hover_args["click_count"], 2);
    assert!(hover_args.get("count").is_none());

    let hover_err = crate::tool_args::hover_point(&hover_args).unwrap_err();
    assert_eq!(
        hover_err
            .structured_content
            .as_ref()
            .and_then(|v| v.get("code")),
        Some(&json!("invalid_arguments"))
    );

    let parsed =
        crate::tool_args::parse_legacy_click_input(&json!({"x": 5, "y": 6, "click_count": 3}))
            .unwrap();
    assert_eq!(parsed.count, Some(3));
    let legacy_conflict = crate::tool_args::parse_legacy_click_input(
        &json!({"x": 5, "y": 6, "count": 1, "click_count": 3}),
    )
    .unwrap_err();
    assert_eq!(
        legacy_conflict
            .structured_content
            .as_ref()
            .and_then(|v| v.get("code")),
        Some(&json!("invalid_arguments"))
    );

    let os = crate::wire::headless::Headless::default();
    let decode = |args: Value| Input::<_, Click>::click(&os, &args, Call::parse(&args));

    assert_eq!(
        decode(json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "click_count": 3}))
            .unwrap()
            .action
            .count,
        3
    );
    assert_eq!(
        decode(json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "count": 2, "click_count": 2}))
            .unwrap()
            .action
            .count,
        2
    );
    assert_eq!(
        decode(json!({"x": 10, "y": 20, "scope": "desktop", "click_count": 3}))
            .unwrap()
            .action
            .count,
        3
    );

    for bad in [
        json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "count": 1, "click_count": 3}),
        json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "count": 0}),
        json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "click_count": 0}),
        json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "count": 4}),
        json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "click_count": 4}),
        json!({"x": 10, "y": 20, "scope": "desktop", "count": 4}),
        json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "count": "two"}),
        json!({"pid": 1, "window_id": 2, "x": 10, "y": 20, "hold": "down", "click_count": 2}),
    ] {
        let err = decode(bad.clone())
            .err()
            .unwrap_or_else(|| panic!("expected invalid_arguments for {bad}"));
        assert_eq!(
            err.structured_content.as_ref().and_then(|v| v.get("code")),
            Some(&json!("invalid_arguments")),
            "expected invalid_arguments for {bad}"
        );
    }
}
