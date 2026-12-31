// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Decode native commands before entering the OS.
use crate::{
    action_record::RequestedDelivery,
    command::{Call, DeliveryMode, Pixels, Target},
    engine::{
        launch,
        observe::{
            output_path,
            window::{WindowRead, WindowView},
            DesktopRead,
        },
        windows, NativeCommand,
    },
    image_utils::ScreenshotEncoding,
    os::*,
    protocol::ToolResult,
    security_prompt::PromptInput,
    tool_args::{desktop_state_input, parse_typed_input, parse_typed_projection, ArgsExt},
    tool_schema,
    walk_defaults::{self, WalkLimits},
    window_state_view::{self, ViewKey, ViewOptions},
    wire::{extra, Operation},
};
use cua_driver_contract::{InvokeMenuInput, SetAgentCursorInput, ToolInput};
use serde_json::{json, Value};
use std::time::Duration;

pub(crate) fn decode<B: Os>(
    os: &B,
    op: Operation,
    args: Value,
    call: Call,
    frames: &crate::coordinate_space::Frames,
) -> Result<NativeCommand<B>, ToolResult> {
    use NativeCommand as N;
    use Operation::*;
    if args.get("capture_id").is_some() && call.capture_id.is_none() {
        return Err(crate::os::Refusal::new(
            RefusalCode::InvalidArguments,
            "capture_id must be a string",
        )
        .into());
    }
    let crop = if matches!(op, Window | Desktop) {
        crop(op, &args, &call, frames, os.captures())?
    } else {
        None
    };
    Ok(match op {
        Click => N::Click(Input::click(os, &args, call)?),
        Hover => N::Hover(Input::hover(os, &args, call)?),
        Drag => N::Drag(Input::drag(os, &args, call)?),
        Scroll => N::Scroll(Input::scroll(os, &args, call)?),
        PressKey => N::Key(Input::key(os, &args, call)?),
        TypeText => N::Text(Input::text(os, &args, call)?),
        SetValue => N::Value(Input::value(os, &args, call)?),
        Menu => {
            let mut m = windows::Menu::parse(args, |pid| B::TARGETS?.menu?(pid))?;
            m.prompt = call.prompt;
            N::Menu(m)
        }
        AgentDisplay | ParallelDrag | WindowReport => {
            N::Extra(extra::parse(op, &args, call.session())?)
        }
        Permissions => N::Permissions(PermissionRequest::parse(&args)),
        SetCursor => N::Cursor(CursorCommand::set(args, call.session())?),
        CursorState => N::Cursor(CursorCommand::get(call.session())?),
        Desktop => N::Desktop(DesktopRead::parse(args, call, crop)?),
        Window => {
            let mut w = WindowRead::parse(&args, &os.capabilities(), B::WALK_LIMITS)?;
            w.call = call;
            w.crop = crop;
            N::Window(Box::new(w))
        }
        Activate => {
            let mut a = ActivateWindow::parse(&args, &os.capabilities())?;
            a.call = call;
            N::Activate(a)
        }
        ListApps => N::DiscoverApps(parse_typed_projection("list_apps", &args)?),
        ListWindows => N::Windows(WindowFilter::parse(&args)?),
        Launch => N::Launch(launch::Launch::parse(&args)?, None),
        Kill => N::Kill(
            args["pid"]
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .filter(|pid| *pid > 0 && os.capabilities().addresses(*pid, 0))
                .ok_or_else(|| ToolResult::error("kill_app: pid must be a positive integer"))?,
        ),
        SetFrame => N::Frame(parse_typed_input("set_window_frame", args)?),
    })
}

/// Direct backend fixture for platform tests which use a simulated desktop.
#[doc(hidden)]
pub struct TestOperation<B: Os>(B, Operation);
impl<B: Os> TestOperation<B> {
    pub fn new(os: B, op: Operation) -> Self {
        Self(os, op)
    }
    pub async fn invoke(&self, args: Value) -> ToolResult {
        self.invoke_with_prompt(args, PromptInput::Refuse).await
    }
    pub async fn invoke_with_prompt(&self, args: Value, prompt: PromptInput) -> ToolResult {
        self.invoke_typed(args, prompt, Default::default()).await
    }
    pub async fn invoke_typed(
        &self,
        args: Value,
        prompt: PromptInput,
        pixels: crate::command::Pixels,
    ) -> ToolResult {
        let id = args["session"].as_str();
        let call = crate::command::Call::decode(&args, id, None, prompt, pixels);
        let action = match decode(&self.0, self.1, args, call, &Default::default()) {
            Ok(action) => action,
            Err(e) => return e,
        };
        crate::engine::execute(&self.0, None, action, None, None)
            .await
            .map(|out| crate::wire::encode(out, self.0.snapshots()))
            .unwrap_or_else(|e| e)
    }
}
impl CursorCommand {
    pub fn set(mut args: Value, session: Option<&str>) -> Result<Self, ToolResult> {
        if let (Some(map), Some(id)) = (args.as_object_mut(), session) {
            map.insert("session".into(), id.into());
        }
        let input: SetAgentCursorInput = parse_typed_projection("set_agent_cursor", &args)?;
        input.validate().map_err(ToolResult::error)?;
        Ok(Self::Set(Box::new(input)))
    }

    pub fn get(session: Option<&str>) -> Result<Self, ToolResult> {
        session
            .map(|id| Self::Get(id.into()))
            .ok_or_else(|| ToolResult::error("A cursor session is required."))
    }
}
impl PermissionRequest {
    pub(crate) fn parse(args: &Value) -> Self {
        Self {
            prompt: args.bool_or("prompt", false),
            probe_capture: args.bool_or("probe_direct_capture", true),
        }
    }
}
impl From<PermissionReport> for ToolResult {
    fn from(report: PermissionReport) -> Self {
        Self::text(report.text).with_structured(report.facts.unwrap_or_default())
    }
}
impl WindowFilter {
    pub(crate) fn parse(args: &Value) -> Result<Self, ToolResult> {
        Ok(Self {
            pid: args
                .get("pid")
                .filter(|v| !v.is_null())
                .map(|_| args.require_u32("pid"))
                .transpose()?,
            app: args.opt_str("app"),
            on_screen_only: args.bool_or("on_screen_only", false),
        })
    }
}
impl Launch {
    pub(crate) fn parse(args: &Value) -> Result<Self, ToolResult> {
        let launch = Self {
            launch_path: args.opt_str("launch_path"),
            path: args.opt_str("path"),
            name: args.opt_str("name"),
            bundle_id: args.opt_str("bundle_id"),
            aumid: args.opt_str("aumid"),
            urls: args.str_array("urls")?,
            additional_arguments: args.str_array("additional_arguments")?,
            start_minimized: args.bool_or("start_minimized", false),
            creates_new_instance: args.bool_or("creates_new_application_instance", false),
            webkit_inspector_port: parse_port(args, "webkit_inspector_port")?,
        };
        launch.validate()
    }
}
impl Menu {
    pub(crate) fn parse(
        mut args: Value,
        default_window: impl FnOnce(u32) -> Option<u64>,
    ) -> Result<Self, ToolResult> {
        let prompt = PromptInput::Refuse;
        let delivery = DeliveryMode::from_args(&args);
        if args["window_id"].is_null() {
            let pid = args["pid"].as_u64().and_then(|pid| pid.try_into().ok());
            if let Some(window) = pid.and_then(default_window) {
                args["window_id"] = window.into();
            }
        }
        let input: InvokeMenuInput = parse_typed_input("invoke_menu", args)?;
        if !(1..=16).contains(&input.path.len()) {
            return Err(menu_path(
                "invoke_menu: path must contain between 1 and 16 segments",
            ));
        }
        let path = input
            .path
            .into_iter()
            .enumerate()
            .map(|(index, segment)| {
                let segment = segment.trim();
                if segment.is_empty() {
                    Err(menu_path(format!(
                        "invoke_menu: path segment {index} is empty"
                    )))
                } else {
                    Ok(segment.to_owned())
                }
            })
            .collect::<Result<_, _>>()?;
        Ok(Self {
            pid: input.pid,
            window_id: input.window_id,
            path,
            delivery,
            prompt,
        })
    }
}

fn menu_path(message: impl Into<String>) -> ToolResult {
    Refusal::new(RefusalCode::MenuPathUnavailable, message.into()).into()
}

impl ActivateWindow {
    pub(crate) fn parse(args: &Value, os: &OsCapabilities) -> Result<Self, ToolResult> {
        use crate::tool_args::ArgsExt;
        let pid = match args.get("pid").and_then(Value::as_i64) {
            Some(pid)
                if (1..=i64::from(u32::MAX)).contains(&pid) && os.addresses(pid as u32, 0) =>
            {
                pid as u32
            }
            Some(pid) => {
                let detail = format!("pid {pid} is out of range");
                return Err(Refusal::new(RefusalCode::InvalidArguments, detail).into());
            }
            None if os.windows_without_pid && args.get("pid").is_none() => 0,
            None => return Err(ToolResult::error("Missing required integer field: pid")),
        };
        let window_id = args.opt_u64("window_id");
        if let Some(value) = args.get("window_id") {
            if window_id.is_none_or(|id| id == 0 || !os.addresses(0, id)) {
                let detail = format!("window_id {value} is out of range");
                return Err(Refusal::new(RefusalCode::InvalidArguments, detail).into());
            }
        }
        Ok(Self {
            pid,
            window_id,
            call: Call::parse(args),
        })
    }
}

impl Call {
    pub fn parse(args: &Value) -> Self {
        Self::decode(
            args,
            args["session"].as_str(),
            None,
            PromptInput::Refuse,
            Pixels::Screenshot,
        )
    }
    pub(crate) fn decode(
        args: &Value,
        id: Option<&str>,
        owner: Option<&str>,
        prompt: PromptInput,
        pixels: Pixels,
    ) -> Self {
        let text = |key: &str| args[key].as_str().map(str::to_owned);
        let desktop_scope = args["scope"] == "desktop";
        Self {
            label: text("session").map(|label| id.unwrap_or(&label).to_owned()),
            session: id.map(str::to_owned),
            transport: owner.map(str::to_owned),
            cursor_id: text("cursor_id"),
            prompt,
            pixels,
            delivery: DeliveryMode::from_args(args),
            desktop_scope,
            desktop_frame: desktop_scope || args["coordinate_frame"] == "desktop",
            explicit_window_id: false,
            display_id: text("display_id"),
            capture_id: text("capture_id"),
        }
    }
}
impl DeliveryMode {
    /// Parse from a tool's JSON args, reading the `delivery_mode` field.
    pub fn from_args(args: &Value) -> Self {
        Self::parse(args.get("delivery_mode").and_then(Value::as_str))
    }
}
impl Target {
    pub fn from_args(args: &Value) -> Self {
        Self {
            pid: args.get("pid").and_then(Value::as_i64),
            window_id: args.get("window_id").and_then(Value::as_u64),
            drag_windows: args
                .get("drags")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|drag| drag.get("window_id")?.as_u64())
                .collect(),
            snapshot: args
                .get("element_token")
                .and_then(Value::as_str)
                .and_then(crate::element_token::parse_token)
                .map(|(id, _)| id),
            prompt: PromptInput::default(),
            scope: crate::screen_lock::scope_for_args(args),
            delivery: Self::delivery_from_args(args),
        }
    }

    pub(crate) fn delivery_from_args(args: &Value) -> Option<RequestedDelivery> {
        args.get("delivery_mode").map(|v| match v.as_str() {
            Some("foreground") => RequestedDelivery::Foreground,
            Some("background") => RequestedDelivery::Background,
            _ => RequestedDelivery::NotApplicable,
        })
    }
}
/// Read `screenshot_format` and `screenshot_quality`.
pub(crate) fn screenshot_encoding(
    tool: &str,
    args: &Value,
) -> Result<ScreenshotEncoding, ToolResult> {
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

impl DesktopRead {
    pub(crate) fn parse(
        mut args: Value,
        call: Call,
        crop: Option<crate::region::Crop>,
    ) -> Result<Self, ToolResult> {
        let access = crate::capture_filter::CaptureAccess::parse(&args)?;
        if let Some(fields) = args.as_object_mut() {
            for name in ["region", "coordinate_space", "capture_id", "capture_filter"] {
                fields.remove(name);
            }
        }
        let display_only = args["display_only"] == true;
        let encoding = screenshot_encoding("get_desktop_state", &args);
        let input = desktop_state_input(args)?;
        let encoding = match input.metadata_only {
            Some(_) => ScreenshotEncoding::Png,
            None => encoding?,
        };
        if input.metadata_only.is_some() && access.filter().is_some() {
            return Err(Refusal::new(
                RefusalCode::InvalidArguments,
                "metadata_only cannot be combined with capture_filter",
            )
            .into());
        }
        Ok(Self {
            access,
            display_only,
            encoding,
            crop,
            input,
            call,
        })
    }
}
impl WindowRead {
    pub fn parse(
        args: &Value,
        os: &OsCapabilities,
        limits: WalkLimits,
    ) -> Result<Self, ToolResult> {
        let display_only = window_state_view::display_only(args)?;
        let observation_only = display_only;
        let pid = args.require_u32("pid")?;
        let window_id = match args.get("window_id") {
            None | Some(Value::Null) if !os.finds_window => Some(args.require_u64("window_id")?),
            None | Some(Value::Null) => None,
            Some(raw) => {
                let id = raw.as_u64().filter(|&id| id != 0).ok_or_else(|| {
                    ToolResult::error(
                        "get_window_state: window_id must be a positive integer. Use a window_id from list_windows.",
                    )
                    .with_structured(json!({"code": "invalid_arguments"}))
                })?;
                Some(id)
            }
        };
        if window_id.is_some_and(|id| !os.addresses(pid, id)) {
            return Err(ToolResult::error(
                "get_window_state: window_id is out of range. Use a window_id from list_windows.",
            )
            .with_structured(json!({"code": "window_not_found"})));
        }
        let max_image_dimension = args
            .get("max_image_dimension")
            .map(|value| {
                let cap = value.as_u64().and_then(|v| u32::try_from(v).ok());
                cap.ok_or_else(|| {
                    ToolResult::error(
                        "get_window_state.max_image_dimension must be an integer from 0 through \
                         4294967295.",
                    )
                    .with_structured(json!({"code": "invalid_arguments"}))
                })
            })
            .transpose()?;
        let options = ViewOptions::from_args(args)?;
        let screenshot_out_file = args.opt_str("screenshot_out_file").map(output_path);
        let should_capture = args["include_screenshot"] != false || screenshot_out_file.is_some();
        if !options.tree_read && !should_capture {
            return Err(ToolResult::error(
                "Nothing to return: both include_accessibility_tree:false and \
                 include_screenshot:false. Set at least one to true, or pass \
                 screenshot_out_file to force a capture.",
            ));
        }
        let encoding = screenshot_encoding("get_window_state", args)?;
        let capture_timeout = match os.capture_timeout {
            Some(limit) => limit,
            None => tool_schema::parse_capture_timeout_ms(args.get("capture_timeout_ms"))
                .map(Duration::from_millis)
                .map_err(|detail| {
                    ToolResult::error(detail.clone()).with_structured(json!({
                        "code": "invalid_arguments",
                        "tool": "get_window_state",
                        "detail": detail,
                    }))
                })?,
        };
        let defaults = walk_defaults::active();
        let key = ViewKey {
            query: args.opt_str("query"),
            max_elements: options.max_elements(args, limits, defaults, observation_only),
            max_depth: options.max_depth(args, limits, defaults, observation_only),
        };
        Ok(Self {
            pid,
            window_id,
            access: crate::capture_filter::CaptureAccess::parse(args)?,
            crop: None,
            call: Call::parse(args),
            timeout_ms: args
                .get("timeout_ms")
                .map(|ms| tool_schema::resolve_timeout_ms(Some(ms))),
            capture_timeout,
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

pub(crate) fn region(args: &Value) -> Result<Option<crate::region::Region>, ToolResult> {
    args.get("region")
        .map(|value| {
            let region: crate::region::Region =
                serde_json::from_value(value.clone()).map_err(|_| crate::region::invalid())?;
            Ok(region.check((f64::MAX, f64::MAX))?)
        })
        .transpose()
}

fn crop(
    op: Operation,
    args: &Value,
    call: &Call,
    frames: &crate::coordinate_space::Frames,
    captures: Option<&crate::capture_runtime::CaptureService>,
) -> Result<Option<crate::region::Crop>, ToolResult> {
    use crate::{
        capture_runtime::CaptureTarget,
        coordinate_space::{named_frame, parse},
        region::{invalid, Crop, Region},
    };
    let source = parse(op.name(), args)?;
    let Some(region) = region(args)? else {
        if source.is_some() || args.get("capture_id").is_some() {
            return Err(invalid().into());
        }
        return Ok(None);
    };
    if args.get("metadata_only").is_some()
        || args["include_screenshot"] == false && args["screenshot_out_file"].is_null()
    {
        return Err(invalid().into());
    }
    let desktop = op == Operation::Desktop;
    let basis = if let Some(id) = args.get("capture_id") {
        let window = if desktop {
            None
        } else {
            Some(CaptureTarget::Window {
                pid: args.require_u32("pid")?,
                window_id: args.require_u64("window_id")?,
            })
        };
        named_frame(
            captures.ok_or_else(invalid)?,
            call.session(),
            id.as_str().ok_or_else(invalid)?,
            |target| match target {
                CaptureTarget::Desktop { display_id, .. } => {
                    desktop && display_id == call.display_id()
                }
                _ => window.as_ref() == Some(target),
            },
        )
    } else if source.is_some() {
        frames.frame(args, desktop)
    } else {
        return Ok(Some(Crop {
            region,
            native: None,
        }));
    }
    .ok_or_else(invalid)?;
    let grid = source.map_or(basis.size, |s| (s.width, s.height));
    let full = basis.region.unwrap_or_else(|| Region::full(basis.native));
    Ok(Some(Crop {
        region: full.subregion(region, grid)?,
        native: Some(basis.native),
    }))
}

fn parse_port(args: &Value, name: &str) -> Result<Option<u16>, ToolResult> {
    let Some(val) = args.get(name).filter(|v| !v.is_null()) else {
        return Ok(None);
    };
    val.as_u64()
        .and_then(|raw| u16::try_from(raw).ok())
        .map(|port| Ok(Some(port)))
        .unwrap_or_else(|| {
            Err(ToolResult::error(format!(
                "{name} must be an integer between 0 and 65535, got {val}"
            ))
            .with_structured(json!({"code": "invalid_arguments", "field": name})))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_refuses_lists_it_cannot_read() {
        for field in ["urls", "additional_arguments"] {
            for value in [json!("https://a.example"), json!(["--new-window", 1])] {
                let Err(refusal) = Launch::parse(&json!({"name": "Safari", field: value})) else {
                    panic!("{field}: {value} was dropped");
                };
                let refusal = refusal.structured_content.unwrap();
                assert_eq!(refusal["code"], "invalid_arguments");
            }
            let launch = Launch::parse(&json!({"name": "Safari", field: null}));
            assert!(launch.is_ok(), "{field}");
        }
    }

    #[test]
    fn launch_accepts_valid_webkit_inspector_ports() {
        let launch = Launch::parse(&json!({"name": "Safari", "webkit_inspector_port": 9222}))
            .expect("port 9222 is valid");
        assert_eq!(launch.webkit_inspector_port, Some(9222));
    }

    #[test]
    fn launch_accepts_absent_webkit_inspector_port() {
        let launch = Launch::parse(&json!({"name": "Safari"})).expect("absent port is valid");
        assert_eq!(launch.webkit_inspector_port, None);
    }

    #[test]
    fn launch_accepts_port_zero() {
        let launch = Launch::parse(&json!({"name": "Safari", "webkit_inspector_port": 0}))
            .expect("port 0 is valid");
        assert_eq!(launch.webkit_inspector_port, Some(0));
    }

    #[test]
    fn launch_accepts_port_65535() {
        let launch = Launch::parse(&json!({"name": "Safari", "webkit_inspector_port": 65535}))
            .expect("port 65535 is valid");
        assert_eq!(launch.webkit_inspector_port, Some(65535));
    }

    #[test]
    fn launch_rejects_port_above_u16_max() {
        let result = Launch::parse(&json!({"name": "Safari", "webkit_inspector_port": 65536}));
        let error = match result {
            Err(e) => e,
            Ok(_) => panic!("expected an error for port 65536"),
        };
        assert_eq!(error.is_error, Some(true));
        let text = match &error.content[0] {
            crate::protocol::Content::Text { text, .. } => text.as_str(),
            _ => "",
        };
        assert!(
            text.contains("65535"),
            "error should mention the valid range: {text}"
        );
        assert!(
            text.contains("65536"),
            "error should mention the rejected value: {text}"
        );
    }

    #[test]
    fn launch_rejects_large_port_that_would_silently_truncate() {
        assert!(
            Launch::parse(&json!({"name": "Safari", "webkit_inspector_port": 70000})).is_err(),
            "port 70000 would silently truncate to {} without validation",
            70000u32 as u16
        );
    }

    #[test]
    fn launch_accepts_null_webkit_inspector_port() {
        let launch = Launch::parse(&json!({"name": "Safari", "webkit_inspector_port": null}))
            .expect("null port is valid (treated as absent)");
        assert_eq!(launch.webkit_inspector_port, None);
    }

    #[test]
    fn launch_rejects_negative_port() {
        let result = Launch::parse(&json!({"name": "Safari", "webkit_inspector_port": -1}));
        assert!(result.is_err(), "negative port -1 must be rejected");
    }

    #[test]
    fn launch_rejects_string_port() {
        let result = Launch::parse(&json!({"name": "Safari", "webkit_inspector_port": "9222"}));
        assert!(result.is_err(), "string port \"9222\" must be rejected");
    }

    #[test]
    fn launch_rejects_float_port() {
        let result = Launch::parse(&json!({"name": "Safari", "webkit_inspector_port": 9222.5}));
        assert!(result.is_err(), "float port 9222.5 must be rejected");
    }
}

#[cfg(test)]
mod window_read_tests {
    use super::*;

    #[test]
    fn window_read_rejects_zero_negative_and_string_window_id() {
        let limits = WalkLimits {
            max_elements: 100,
            max_depth: Some(10),
        };
        for bad in [json!(0), json!(-5), json!("42"), json!(true)] {
            let err = WindowRead::parse(
                &json!({"pid": 100, "window_id": bad}),
                &OsCapabilities::LINUX,
                limits,
            )
            .err()
            .expect("invalid window_id must be refused");
            assert_eq!(
                err.structured_content.unwrap()["code"],
                "invalid_arguments",
                "bad window_id {bad} should yield invalid_arguments"
            );
        }

        let ok = WindowRead::parse(
            &json!({"pid": 100, "window_id": 42}),
            &OsCapabilities::LINUX,
            limits,
        )
        .expect("positive window_id must parse");
        assert_eq!(ok.window_id, Some(42));
    }
}
