// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Typed identity and delivery facts carried to native operations.
use crate::{
    action_record::RequestedDelivery, desktop_capture_scale::DesktopRead,
    security_prompt::PromptInput,
};
use cua_driver_contract::Platform;
use serde_json::Value;

/// Which pixels a call's coordinates count.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Pixels {
    /// Pixels of the session's current screenshot.
    #[default]
    Screenshot,
    /// Native window pixels, from a trusted in-process caller only.
    Native,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Call {
    /// The caller's own `session` label.
    label: Option<String>,
    /// The runtime session, which owns snapshots, captures and the lifecycle.
    session: Option<String>,
    transport: Option<String>,
    cursor_id: Option<String>,
    pub prompt: PromptInput,
    pub delivery: DeliveryMode,
    pub pixels: Pixels,
    /// `scope:"desktop"`.
    pub desktop_scope: bool,
    /// `x,y` are screen pixels: `scope:"desktop"` or `coordinate_frame:"desktop"`.
    pub desktop_frame: bool,
    pub(crate) desktop_read: Option<DesktopRead>,
    pub capture_id: Option<String>,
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
            desktop_read: None,
            capture_id: text("capture_id"),
        }
    }

    pub fn session(&self) -> Option<&str> {
        self.session.as_deref()
    }

    pub fn transport(&self) -> Option<&str> {
        self.transport.as_deref()
    }

    pub fn requested_delivery(&self) -> RequestedDelivery {
        match self.delivery {
            DeliveryMode::Foreground => RequestedDelivery::Foreground,
            DeliveryMode::BackgroundPreferred if self.desktop_scope => {
                RequestedDelivery::NotApplicable
            }
            _ => RequestedDelivery::Background,
        }
    }

    /// The session whose cursor this call moves: the public label, else the
    /// runtime session. Anonymous calls have none.
    pub fn cursor_session(&self) -> Option<&str> {
        [&self.label, &self.session]
            .into_iter()
            .flatten()
            .map(String::as_str)
            .find(|name| !name.is_empty())
    }

    /// Cursor key for a named session's keyboard and text feedback. `None`
    /// for anonymous calls and while no agent cursor is drawn.
    pub fn named_cursor(&self) -> Option<&str> {
        crate::desktop_state::Dispatch::draw_cursor()
            .then(|| self.cursor_session())
            .flatten()
    }

    /// An empty key suppresses native placement, animation and render commands
    /// before any work is scheduled. Cursor identity on the isolated route
    /// keeps each platform's anonymous and legacy-session behavior.
    pub fn cursor_key(&self, platform: Platform) -> String {
        if !crate::desktop_state::Dispatch::draw_cursor() {
            return String::new();
        }
        let legacy = || self.cursor_id.as_deref().filter(|id| !id.is_empty());
        let named = self.cursor_session();
        match platform {
            Platform::Linux => named.or_else(legacy).unwrap_or("default").to_owned(),
            Platform::Windows => named.or_else(legacy).unwrap_or_default().to_owned(),
            Platform::Macos => named.map(str::to_owned).unwrap_or_else(|| {
                static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
                ID.get_or_init(|| format!("auto-{:x}", std::process::id()))
                    .clone()
            }),
        }
    }
}

/// Input delivery modality: the agent-selected rung of the
/// best-effort-background ladder, passed per call (never a stored or
/// configured setting).
///
/// - `BackgroundPreferred` (default, `delivery_mode` omitted): inject without
///   activating or raising the target. When the platform cannot do that, the
///   tool refuses with [`crate::os_backend::Refusal::background`] instead of fronting,
///   unless the operator allowed a brief foreground step or `run_steps` was
///   given `foreground_fallback`.
/// - `BackgroundStrict` (explicit `"background"`): the same injection, and the
///   call opts out of every escalation: no brief foreground step and no
///   `run_steps` foreground fallback.
/// - `Foreground`: activate the target for the action. This is the agent's
///   explicit last resort.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Default)]
pub enum DeliveryMode {
    #[default]
    BackgroundPreferred,
    BackgroundStrict,
    Foreground,
}

impl DeliveryMode {
    /// Parse the per-call `delivery_mode` argument. Only an explicit
    /// case-insensitive `"foreground"` fronts. An explicit `"background"` is
    /// strict; anything else, omitted, garbage or a removed legacy value
    /// (`"auto"`), is preferred background, so it never silently fronts.
    pub fn parse(arg: Option<&str>) -> Self {
        match arg {
            Some(s) if s.eq_ignore_ascii_case("foreground") => Self::Foreground,
            Some(s) if s.eq_ignore_ascii_case("background") => Self::BackgroundStrict,
            _ => Self::BackgroundPreferred,
        }
    }

    /// Parse from a tool's JSON args, reading the `delivery_mode` field.
    pub fn from_args(args: &Value) -> Self {
        Self::parse(args.get("delivery_mode").and_then(Value::as_str))
    }

    pub fn is_foreground(self) -> bool {
        matches!(self, Self::Foreground)
    }

    /// The mode as calls spell it.
    pub fn label(self) -> &'static str {
        if self.is_foreground() {
            "foreground"
        } else {
            "background"
        }
    }

    pub fn is_background(self) -> bool {
        !self.is_foreground()
    }

    /// Whether a background refusal may escalate to the foreground on the
    /// call's behalf: the operator's brief foreground step, or `run_steps`
    /// `foreground_fallback`. Only a call that left `delivery_mode` out may.
    pub fn allows_escalation(self) -> bool {
        matches!(self, Self::BackgroundPreferred)
    }
}

/// The mode an action used that did what its call asked.
impl From<DeliveryMode> for crate::action_record::ActualDelivery {
    fn from(mode: DeliveryMode) -> Self {
        match mode {
            DeliveryMode::Foreground => Self::Foreground,
            _ => Self::Background,
        }
    }
}

/// Environment variable an operator sets when starting the daemon to allow a
/// brief foreground step (trycua/cua#5478). Off by default.
pub const BRIEF_FOREGROUND_ENV: &str = "CUA_DRIVER_ALLOW_BRIEF_FOREGROUND";

/// Whether the operator allowed a brief foreground step for actions that
/// cannot finish in the background.
///
/// When it is on, a tool whose background attempt hits a known platform limit
/// (today: a macOS drag-and-drop session in a native window) repeats only that
/// step in the foreground, then hands the frontmost app and the pointer back,
/// and says so in its result. It is read from the daemon's environment, which
/// the agent can't change, and a call that passes `delivery_mode:"background"`
/// explicitly is never escalated ([`DeliveryMode::allows_escalation`]).
pub fn brief_foreground_allowed() -> bool {
    brief_foreground_flag(std::env::var(BRIEF_FOREGROUND_ENV).ok().as_deref())
}

/// Parse [`BRIEF_FOREGROUND_ENV`]: only `1`, `true`, `yes` or `on`
/// (case-insensitive) turn it on.
pub fn brief_foreground_flag(value: Option<&str>) -> bool {
    matches!(
        value.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
        Some("1" | "true" | "yes" | "on")
    )
}

/// Resolved process and window identity used by the input guards. A parallel
/// drag can also address windows other than the primary one.
#[derive(Debug, Default)]
pub struct Target {
    pub pid: Option<i64>,
    pub window_id: Option<u64>,
    pub drag_windows: Vec<u64>,
    pub(crate) snapshot: Option<u32>,
    pub(crate) scope: crate::screen_lock::LockScope,
    pub(crate) delivery: Option<RequestedDelivery>,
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

    pub(crate) fn window(&self) -> crate::desktop_state::Window {
        crate::desktop_state::Window {
            pid: self.pid.filter(|n| *n >= 0).unwrap_or_default() as u32,
            id: self.window_id.unwrap_or_default(),
        }
    }

    pub fn addresses_window(&self, id: u64) -> bool {
        self.window_id == Some(id) || self.drag_windows.contains(&id)
    }
}
