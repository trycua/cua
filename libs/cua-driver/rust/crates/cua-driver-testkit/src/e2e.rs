// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Typed contracts and result reporting for desktop E2E cells.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use cua_driver_contract::ActionEffect;
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use serde_json::Value;

pub const DECLARATION_SCHEMA: &str = "cua-e2e-case/v2";
pub const ENVIRONMENT_SCHEMA_V2: &str = "cua-e2e-environment/v2";
pub const ENVIRONMENT_SCHEMA: &str = "cua-e2e-environment/v3";
pub const RESULT_SCHEMA: &str = "cua-e2e-result/v2";

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Platform {
    Windows,
    Macos,
    Linux,
}

impl Platform {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::Macos
        }
        #[cfg(target_os = "linux")]
        {
            Self::Linux
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            panic!("unsupported E2E platform")
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayServer {
    Win32,
    Quartz,
    X11,
    Wayland,
}

impl DisplayServer {
    pub fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Win32
        }
        #[cfg(target_os = "macos")]
        {
            Self::Quartz
        }
        #[cfg(target_os = "linux")]
        {
            match std::env::var("XDG_SESSION_TYPE")
                .unwrap_or_else(|_| "x11".to_owned())
                .to_ascii_lowercase()
                .as_str()
            {
                "wayland" => Self::Wayland,
                _ => Self::X11,
            }
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
        {
            panic!("unsupported E2E display server")
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Targeting {
    Ax,
    Px,
    Page,
    NotApplicable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Background,
    Foreground,
    NotApplicable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Scope {
    Window,
    Desktop,
    NotApplicable,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverRoute {
    AxRead,
    WindowState,
    UiaInvoke,
    UiaToggle,
    UiaSelection,
    UiaExpandCollapse,
    UiaValue,
    UiaRangeValue,
    UiaScroll,
    PostMessage,
    WindowsTargetedInjection,
    WindowsSendInput,
    WindowsShellExecute,
    WindowsPrintWindow,
    WindowsOverlay,
    MacosAxAction,
    MacosAxValue,
    MacosCgEventPid,
    MacosCgEventHid,
    LinuxAtSpiAction,
    LinuxAtSpiValue,
    LinuxXSendEvent,
    LinuxXTest,
    LinuxLibei,
    LinuxWaylandVirtualPointer,
    LinuxCuaCompositorInject,
    LinuxHyprlandIsolatedInput,
    Cdp,
    Composite,
}

pub fn shared_web_route(
    platform: Platform,
    display_server: DisplayServer,
    action: &str,
    targeting: Targeting,
    delivery: Delivery,
) -> Result<DriverRoute, String> {
    shared_web_route_for_environment(
        platform,
        display_server,
        action,
        targeting,
        delivery,
        wayland_input_route(),
    )
}

fn shared_web_route_for_environment(
    platform: Platform,
    display_server: DisplayServer,
    action: &str,
    targeting: Targeting,
    delivery: Delivery,
    wayland_input: DriverRoute,
) -> Result<DriverRoute, String> {
    use DriverRoute as Route;

    if action == "type_submit" && matches!(targeting, Targeting::Ax | Targeting::Px) {
        return match delivery {
            Delivery::Background | Delivery::Foreground => Ok(Route::Composite),
            Delivery::NotApplicable => Err(format!("{action}: delivery mode is required")),
        };
    }

    let pointer_or_key_route = |background, foreground| match delivery {
        Delivery::Background => Ok(background),
        Delivery::Foreground => Ok(foreground),
        Delivery::NotApplicable => Err(format!("{action}: delivery mode is required")),
    };
    match (platform, display_server, targeting, action) {
        (Platform::Windows, DisplayServer::Win32, Targeting::Px, _) => {
            pointer_or_key_route(Route::WindowsTargetedInjection, Route::WindowsSendInput)
        }
        (Platform::Windows, DisplayServer::Win32, Targeting::Ax, "left_click")
        | (Platform::Windows, DisplayServer::Win32, Targeting::Ax, "child_window") => {
            Ok(Route::UiaInvoke)
        }
        (Platform::Windows, DisplayServer::Win32, Targeting::Ax, "type_text") => {
            Ok(Route::UiaValue)
        }
        (Platform::Windows, DisplayServer::Win32, Targeting::Ax, "scroll") => {
            Ok(Route::UiaScroll)
        }
        (
            Platform::Windows,
            DisplayServer::Win32,
            Targeting::Ax,
            "right_click" | "double_click" | "press_key" | "hotkey",
        ) => pointer_or_key_route(Route::PostMessage, Route::WindowsSendInput),
        (Platform::Windows, DisplayServer::Win32, Targeting::Ax, "editor_save") => {
            Ok(Route::Composite)
        }

        (Platform::Macos, DisplayServer::Quartz, Targeting::Px, _) => {
            pointer_or_key_route(Route::MacosCgEventPid, Route::MacosCgEventHid)
        }
        (Platform::Macos, DisplayServer::Quartz, Targeting::Ax, "left_click")
        | (Platform::Macos, DisplayServer::Quartz, Targeting::Ax, "child_window") => {
            Ok(Route::MacosAxAction)
        }
        (Platform::Macos, DisplayServer::Quartz, Targeting::Ax, "scroll") => {
            Ok(Route::Composite)
        }
        (Platform::Macos, DisplayServer::Quartz, Targeting::Ax, "type_text") => {
            Ok(Route::MacosAxValue)
        }
        (
            Platform::Macos,
            DisplayServer::Quartz,
            Targeting::Ax,
            "right_click" | "double_click" | "press_key" | "hotkey",
        ) => pointer_or_key_route(Route::MacosCgEventPid, Route::MacosCgEventHid),
        (Platform::Macos, DisplayServer::Quartz, Targeting::Ax, "editor_save") => {
            Ok(Route::Composite)
        }

        (Platform::Linux, DisplayServer::Wayland, Targeting::Px, _) => Ok(wayland_input),
        (Platform::Linux, DisplayServer::X11, Targeting::Px, _) => {
            pointer_or_key_route(Route::LinuxXSendEvent, Route::LinuxXTest)
        }
        (Platform::Linux, DisplayServer::Wayland, Targeting::Ax, "type_text")
            if wayland_input == Route::LinuxCuaCompositorInject =>
        {
            Ok(wayland_input)
        }
        (
            Platform::Linux,
            DisplayServer::X11 | DisplayServer::Wayland,
            Targeting::Ax,
            "left_click" | "child_window" | "scroll",
        ) => Ok(Route::LinuxAtSpiAction),
        (
            Platform::Linux,
            DisplayServer::X11 | DisplayServer::Wayland,
            Targeting::Ax,
            "type_text",
        ) => Ok(Route::LinuxAtSpiValue),
        (
            Platform::Linux,
            DisplayServer::X11,
            Targeting::Ax,
            "right_click" | "double_click" | "press_key" | "hotkey",
        ) => pointer_or_key_route(Route::LinuxXSendEvent, Route::LinuxXTest),
        (
            Platform::Linux,
            DisplayServer::Wayland,
            Targeting::Ax,
            "right_click" | "double_click" | "press_key" | "hotkey",
        ) => Ok(wayland_input),
        (
            Platform::Linux,
            DisplayServer::X11 | DisplayServer::Wayland,
            Targeting::Ax,
            "editor_save",
        ) => Ok(Route::Composite),
        _ => Err(format!(
            "no shared route for {platform:?}/{display_server:?}/{action}/{targeting:?}/{delivery:?}"
        )),
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum OracleKind {
    FixtureState,
    AxState,
    Pixels,
    Focus,
    ZOrder,
    Cursor,
    NoLeakedInput,
    Protocol,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalCode {
    BackgroundUnavailable,
    TargetOccluded,
    BackgroundUipiBlocked,
    BrowserRouteUnavailable,
    BrowserRequiresSetup,
    BrowserBindingAmbiguous,
    BrowserBindingStale,
    BrowserWrongTargetRefused,
    BrowserTabNotFound,
    BrowserConsentRequired,
    BrowserConsentRevoked,
    BrowserActionUnavailable,
    WindowMinimized,
    ElementNotVisible,
    AppUnresponsive,
    ForegroundUnavailable,
}

impl RefusalCode {
    pub fn from_driver_code(code: &str) -> Option<Self> {
        match code {
            "background_unavailable" => Some(Self::BackgroundUnavailable),
            "target_occluded" => Some(Self::TargetOccluded),
            "background_uipi_blocked" => Some(Self::BackgroundUipiBlocked),
            "browser_route_unavailable" => Some(Self::BrowserRouteUnavailable),
            "browser_requires_setup" => Some(Self::BrowserRequiresSetup),
            "browser_binding_ambiguous" => Some(Self::BrowserBindingAmbiguous),
            "browser_binding_stale" => Some(Self::BrowserBindingStale),
            "browser_wrong_target_refused" => Some(Self::BrowserWrongTargetRefused),
            "browser_tab_not_found" => Some(Self::BrowserTabNotFound),
            "browser_consent_required" => Some(Self::BrowserConsentRequired),
            "browser_consent_revoked" => Some(Self::BrowserConsentRevoked),
            "browser_action_unavailable" => Some(Self::BrowserActionUnavailable),
            "window_minimized" => Some(Self::WindowMinimized),
            "element_not_visible" => Some(Self::ElementNotVisible),
            "app_unresponsive" => Some(Self::AppUnresponsive),
            "foreground_unavailable" => Some(Self::ForegroundUnavailable),
            _ => None,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case", tag = "kind")]
pub enum ContractExpectation {
    Deliver,
    Refuse { allowed_codes: Vec<RefusalCode> },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TestStatus {
    Pass,
    Fail,
    Skip,
    EnvironmentError,
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvironmentStatus {
    Ready,
    Error,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct EnvironmentRecord {
    pub schema: String,
    pub platform: Platform,
    pub display_server: DisplayServer,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compositor: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub input_backends: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha: Option<String>,
    pub status: EnvironmentStatus,
    pub duration_ms: u128,
    pub message: String,
}

impl EnvironmentRecord {
    pub fn ready(duration: Duration) -> Self {
        Self {
            schema: ENVIRONMENT_SCHEMA.to_owned(),
            platform: Platform::current(),
            display_server: DisplayServer::current(),
            compositor: compositor_from_env(),
            input_backends: input_backends_from_env(),
            source_sha: source_sha_from_env(),
            status: EnvironmentStatus::Ready,
            duration_ms: duration.as_millis(),
            message: String::new(),
        }
    }

    pub fn error(duration: Duration, message: impl Into<String>) -> Self {
        Self {
            schema: ENVIRONMENT_SCHEMA.to_owned(),
            platform: Platform::current(),
            display_server: DisplayServer::current(),
            compositor: compositor_from_env(),
            input_backends: input_backends_from_env(),
            source_sha: source_sha_from_env(),
            status: EnvironmentStatus::Error,
            duration_ms: duration.as_millis(),
            message: message.into(),
        }
    }
}

pub fn environment_schema_supported(schema: &str) -> bool {
    matches!(schema, ENVIRONMENT_SCHEMA | ENVIRONMENT_SCHEMA_V2)
}

fn nested_inject_from_env() -> bool {
    std::env::var_os("CUA_INJECT_SOCKET").is_some()
}

/// The route of pointer and key events in this Wayland session: the nested
/// compositor's socket, the desktop portal's libei session on GNOME and KDE, or
/// the virtual devices of a wlroots compositor.
pub fn wayland_input_route() -> DriverRoute {
    wayland_input_route_for(nested_inject_from_env(), &input_backends_from_env())
}

fn wayland_input_route_for(nested_inject: bool, input_backends: &[String]) -> DriverRoute {
    if nested_inject {
        DriverRoute::LinuxCuaCompositorInject
    } else if input_backends
        .iter()
        .any(|backend| backend == "libei-portal")
    {
        DriverRoute::LinuxLibei
    } else {
        DriverRoute::LinuxWaylandVirtualPointer
    }
}

/// Whether the tests run in a Plasma Wayland session.
pub fn kwin_session() -> bool {
    DisplayServer::current() == DisplayServer::Wayland
        && compositor_from_env().as_deref() == Some("kwin")
}

fn compositor_from_env() -> Option<String> {
    if let Ok(value) = std::env::var("CUA_E2E_COMPOSITOR") {
        if !value.trim().is_empty() {
            return Some(value);
        }
    }
    match (Platform::current(), DisplayServer::current()) {
        (Platform::Windows, DisplayServer::Win32) => Some("windows-desktop".to_owned()),
        (Platform::Macos, DisplayServer::Quartz) => Some("windowserver".to_owned()),
        (Platform::Linux, DisplayServer::X11) => Some("openbox-x11".to_owned()),
        (Platform::Linux, DisplayServer::Wayland) if nested_inject_from_env() => {
            Some("cua-compositor-nested".to_owned())
        }
        (Platform::Linux, DisplayServer::Wayland) => {
            let desktop = std::env::var("XDG_CURRENT_DESKTOP")
                .unwrap_or_default()
                .to_ascii_lowercase();
            if desktop.contains("sway") {
                Some("sway".to_owned())
            } else if desktop.contains("niri") {
                Some("niri".to_owned())
            } else if desktop.contains("gnome") {
                Some("gnome-mutter".to_owned())
            } else if desktop.contains("kde") || desktop.contains("plasma") {
                Some("kwin".to_owned())
            } else {
                Some("wayland-unknown".to_owned())
            }
        }
        _ => None,
    }
}

fn input_backends_from_env() -> Vec<String> {
    if let Ok(value) = std::env::var("CUA_E2E_INPUT_BACKENDS") {
        let mut backends = value
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>();
        backends.sort();
        backends.dedup();
        return backends;
    }
    match (Platform::current(), DisplayServer::current()) {
        (Platform::Windows, DisplayServer::Win32) => vec!["win32".to_owned(), "uia".to_owned()],
        (Platform::Macos, DisplayServer::Quartz) => {
            vec!["accessibility".to_owned(), "cg-event".to_owned()]
        }
        (Platform::Linux, DisplayServer::X11) => vec![
            "atspi".to_owned(),
            "xsend-event".to_owned(),
            "xtest".to_owned(),
        ],
        (Platform::Linux, DisplayServer::Wayland) if nested_inject_from_env() => {
            vec!["atspi".to_owned(), "cua-compositor-inject".to_owned()]
        }
        (Platform::Linux, DisplayServer::Wayland) => vec!["atspi".to_owned()],
        _ => Vec::new(),
    }
}

fn source_sha_from_env() -> Option<String> {
    std::env::var("CUA_E2E_SOURCE_SHA")
        .ok()
        .filter(|sha| !sha.is_empty())
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ObservedBehavior {
    Delivered,
    Refused,
    NoEffect,
    Error,
    NotRun,
}

#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct Evidence {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trajectory: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub screenshot: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub log: Option<String>,
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CaseSpec {
    pub cell_id: String,
    pub platform: Platform,
    pub display_server: DisplayServer,
    pub harness: String,
    pub toolkit: String,
    pub action: String,
    pub targeting: Targeting,
    pub delivery: Delivery,
    pub scope: Scope,
    pub driver_route: DriverRoute,
    pub expected_behavior: ContractExpectation,
    pub oracles: Vec<OracleKind>,
}

impl CaseSpec {
    #[allow(clippy::too_many_arguments)]
    pub fn delivered(
        cell_id: impl Into<String>,
        harness: impl Into<String>,
        toolkit: impl Into<String>,
        action: impl Into<String>,
        targeting: Targeting,
        delivery: Delivery,
        scope: Scope,
        driver_route: DriverRoute,
        oracles: Vec<OracleKind>,
    ) -> Self {
        Self {
            cell_id: cell_id.into(),
            platform: Platform::current(),
            display_server: DisplayServer::current(),
            harness: harness.into(),
            toolkit: toolkit.into(),
            action: action.into(),
            targeting,
            delivery,
            scope,
            driver_route,
            expected_behavior: ContractExpectation::Deliver,
            oracles,
        }
    }

    pub fn expecting_refusal(mut self, allowed_codes: Vec<RefusalCode>) -> Self {
        self.expected_behavior = ContractExpectation::Refuse { allowed_codes };
        self
    }

    pub fn validate(&self) -> Result<(), String> {
        if self.cell_id.is_empty()
            || !self
                .cell_id
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        {
            return Err(format!("{}: cell id is not artifact-safe", self.cell_id));
        }
        if self.oracles.is_empty() {
            return Err(format!("{}: no external oracle declared", self.cell_id));
        }
        if let ContractExpectation::Refuse { allowed_codes } = &self.expected_behavior {
            let exact_activation_refusal = self.delivery == Delivery::Foreground
                && self.scope == Scope::Window
                && self.driver_route == DriverRoute::WindowState
                && allowed_codes == &[RefusalCode::ForegroundUnavailable];
            // A desktop pointer route that cannot carry keyboard modifier
            // state (native Wayland) must refuse a modified gesture before
            // dispatch. The fixture under the gesture is the oracle that
            // nothing reached it.
            let desktop_modifier_refusal = self.delivery == Delivery::Foreground
                && self.scope == Scope::Desktop
                && allowed_codes == &[RefusalCode::ForegroundUnavailable];
            // A coordinate-routed foreground pointer action whose target cannot
            // be brought over a covering window must refuse before dispatch.
            // The covering window's journal proves nothing leaked into it.
            let covered_target_refusal = self.delivery == Delivery::Foreground
                && self.scope == Scope::Window
                && self.driver_route == DriverRoute::WindowsSendInput
                && allowed_codes == &[RefusalCode::TargetOccluded];
            // KWin's input gate takes only points the caller verified, so a
            // foreground pointer gesture addressed by element must refuse
            // before the focus or the pointer moves.
            let gated_element_refusal = self.delivery == Delivery::Foreground
                && self.scope == Scope::Window
                && self.targeting == Targeting::Ax
                && self.driver_route == DriverRoute::LinuxLibei
                && allowed_codes == &[RefusalCode::ForegroundUnavailable];
            if self.delivery != Delivery::Background
                && !exact_activation_refusal
                && !desktop_modifier_refusal
                && !covered_target_refusal
                && !gated_element_refusal
            {
                return Err(format!(
                    "{}: only background delivery, exact-window activation, a covered foreground target, an element behind an input gate, or a desktop modified-pointer limitation may declare refusal",
                    self.cell_id
                ));
            }
            if allowed_codes.is_empty() {
                return Err(format!("{}: refusal has no allowed code", self.cell_id));
            }
            let required_oracles: &[OracleKind] = if covered_target_refusal {
                &[OracleKind::FixtureState, OracleKind::NoLeakedInput]
            } else if exact_activation_refusal || desktop_modifier_refusal || gated_element_refusal
            {
                &[OracleKind::FixtureState]
            } else {
                &[
                    OracleKind::Focus,
                    OracleKind::ZOrder,
                    OracleKind::NoLeakedInput,
                ]
            };
            for required in required_oracles {
                if !self.oracles.contains(required) {
                    return Err(format!(
                        "{}: refusal is missing {:?} oracle",
                        self.cell_id, required
                    ));
                }
            }
        }
        Ok(())
    }
}

fn native_cell_id(toolkit: &str, action: &str, targeting: Targeting, delivery: Delivery) -> String {
    let targeting = match targeting {
        Targeting::Ax => "ax",
        Targeting::Px => "px",
        Targeting::Page => "page",
        Targeting::NotApplicable => "not-applicable",
    };
    let delivery = match delivery {
        Delivery::Background => "background",
        Delivery::Foreground => "foreground",
        Delivery::NotApplicable => "not-applicable",
    };
    format!(
        "{}-{toolkit}-{action}-{targeting}-{delivery}",
        std::env::consts::OS
    )
    .replace('_', "-")
}

pub fn native_background_case(
    toolkit: &str,
    action: &str,
    targeting: Targeting,
    route: DriverRoute,
) -> CaseSpec {
    let mut oracles = vec![
        OracleKind::FixtureState,
        OracleKind::Focus,
        OracleKind::ZOrder,
        OracleKind::NoLeakedInput,
    ];
    if DisplayServer::current() != DisplayServer::Wayland {
        oracles.push(OracleKind::Cursor);
    }
    CaseSpec::delivered(
        native_cell_id(toolkit, action, targeting, Delivery::Background),
        toolkit,
        toolkit,
        action,
        targeting,
        Delivery::Background,
        Scope::Window,
        route,
        oracles,
    )
}

pub fn native_foreground_case(
    toolkit: &str,
    action: &str,
    targeting: Targeting,
    route: DriverRoute,
) -> CaseSpec {
    CaseSpec::delivered(
        native_cell_id(toolkit, action, targeting, Delivery::Foreground),
        toolkit,
        toolkit,
        action,
        targeting,
        Delivery::Foreground,
        Scope::Window,
        route,
        vec![OracleKind::FixtureState],
    )
}

pub fn native_readonly_case(
    toolkit: &str,
    action: &str,
    targeting: Targeting,
    route: DriverRoute,
    oracles: Vec<OracleKind>,
) -> CaseSpec {
    CaseSpec::delivered(
        native_cell_id(toolkit, action, targeting, Delivery::NotApplicable),
        toolkit,
        toolkit,
        action,
        targeting,
        Delivery::NotApplicable,
        Scope::Window,
        route,
        oracles,
    )
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CaseDeclaration {
    pub schema: String,
    #[serde(flatten)]
    pub case: CaseSpec,
}

impl From<CaseSpec> for CaseDeclaration {
    fn from(case: CaseSpec) -> Self {
        Self {
            schema: DECLARATION_SCHEMA.to_owned(),
            case,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct Observation {
    pub behavior: ObservedBehavior,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal_code: Option<RefusalCode>,
    pub passed_oracles: Vec<OracleKind>,
    pub message: String,
    pub evidence: Evidence,
}

impl Observation {
    pub fn delivered(passed_oracles: Vec<OracleKind>, evidence: Evidence) -> Self {
        Self {
            behavior: ObservedBehavior::Delivered,
            refusal_code: None,
            passed_oracles,
            message: String::new(),
            evidence,
        }
    }

    pub fn delivered_with_fixture_state(mut passed_oracles: Vec<OracleKind>) -> Self {
        passed_oracles.push(OracleKind::FixtureState);
        passed_oracles.sort();
        passed_oracles.dedup();
        Self::delivered(passed_oracles, Evidence::default())
    }

    pub fn refused(
        code: RefusalCode,
        passed_oracles: Vec<OracleKind>,
        message: impl Into<String>,
        evidence: Evidence,
    ) -> Self {
        Self {
            behavior: ObservedBehavior::Refused,
            refusal_code: Some(code),
            passed_oracles,
            message: message.into(),
            evidence,
        }
    }

    pub fn error(message: impl Into<String>, evidence: Evidence) -> Self {
        Self {
            behavior: ObservedBehavior::Error,
            refusal_code: None,
            passed_oracles: Vec::new(),
            message: message.into(),
            evidence,
        }
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct CaseResult {
    pub schema: String,
    #[serde(flatten)]
    pub case: CaseSpec,
    pub test_status: TestStatus,
    pub observed_behavior: ObservedBehavior,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refusal_code: Option<RefusalCode>,
    pub passed_oracles: Vec<OracleKind>,
    pub duration_ms: u128,
    pub message: String,
    pub evidence: Evidence,
}

impl CaseResult {
    pub fn evaluate(case: CaseSpec, observation: Observation, duration: Duration) -> Self {
        let mut failures = Vec::new();
        if let Err(error) = case.validate() {
            failures.push(error);
        }
        for oracle in &case.oracles {
            if !observation.passed_oracles.contains(oracle) {
                failures.push(format!("missing {:?} oracle", oracle));
            }
        }
        match (&case.expected_behavior, observation.behavior) {
            (ContractExpectation::Deliver, ObservedBehavior::Delivered) => {}
            (ContractExpectation::Deliver, ObservedBehavior::Refused) => {
                failures.push("required delivery was refused".to_owned());
            }
            (ContractExpectation::Refuse { allowed_codes }, ObservedBehavior::Refused) => {
                match observation.refusal_code {
                    Some(code) if allowed_codes.contains(&code) => {}
                    Some(code) => failures.push(format!("unexpected refusal code: {code:?}")),
                    None => failures.push("refusal has no structured code".to_owned()),
                }
            }
            (ContractExpectation::Refuse { .. }, ObservedBehavior::Delivered) => {
                failures.push("unexpected delivery requires contract review".to_owned());
            }
            (_, other) => failures.push(format!("observed behavior was {other:?}")),
        }

        let status = if failures.is_empty() {
            TestStatus::Pass
        } else {
            TestStatus::Fail
        };
        let message = [observation.message, failures.join("; ")]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join("; ");
        Self {
            schema: RESULT_SCHEMA.to_owned(),
            case,
            test_status: status,
            observed_behavior: observation.behavior,
            refusal_code: observation.refusal_code,
            passed_oracles: observation.passed_oracles,
            duration_ms: duration.as_millis(),
            message,
            evidence: observation.evidence,
        }
    }
}

#[derive(Debug, Default, Eq, PartialEq)]
pub struct ValidationSummary {
    pub delivered: usize,
    pub refused: usize,
    pub failed: usize,
    pub skipped: usize,
}

impl ValidationSummary {
    pub fn markdown(
        &self,
        declarations: &[CaseSpec],
        results: &[CaseResult],
        source_sha: Option<&str>,
        environment: Option<&EnvironmentRecord>,
    ) -> String {
        let mut output = format!(
            "# CUA Driver E2E\n\n**Result:** {} delivered, {} refused, {} failed, {} skipped\n\n",
            self.delivered, self.refused, self.failed, self.skipped
        );
        if let Some(source_sha) = source_sha {
            output.push_str(&format!("**Source SHA:** `{source_sha}`\n\n"));
        }
        if let Some(environment) = environment {
            let compositor = environment.compositor.as_deref().unwrap_or("unknown");
            let input_backends = if environment.input_backends.is_empty() {
                "unknown".to_owned()
            } else {
                environment.input_backends.join(", ")
            };
            output.push_str(&format!(
                "**Environment:** `{:?}/{:?}` · compositor `{}` · input backends `{}`\n\n",
                environment.platform,
                environment.display_server,
                markdown_inline_code(compositor),
                markdown_inline_code(&input_backends),
            ));
        }
        output.push_str("## Declared Coverage\n\n");
        output.push_str(&declared_coverage_markdown(declarations, results));
        output.push_str("\n## Detailed Results\n\n");
        output.push_str(
            "| Cell | Platform | Harness | Action | Targeting | Delivery | Scope | Route | Oracles | Expected | Observed | Status | Duration | Evidence | Details |\n",
        );
        output.push_str("| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | ---: | --- | --- |\n");
        for result in results {
            let evidence = result
                .evidence
                .video
                .as_deref()
                .or(result.evidence.trajectory.as_deref())
                .unwrap_or("-");
            let oracles = result
                .case
                .oracles
                .iter()
                .map(|oracle| format!("{oracle:?}"))
                .collect::<Vec<_>>()
                .join(", ");
            let details = if result.message.is_empty() {
                "-".to_owned()
            } else {
                result.message.replace('|', "\\|").replace('\n', " ")
            };
            output.push_str(&format!(
                "| {} | {:?}/{:?} | {} | {} | {:?} | {:?} | {:?} | {:?} | {} | {:?} | {:?} | {:?} | {} ms | {} | {} |\n",
                result.case.cell_id,
                result.case.platform,
                result.case.display_server,
                result.case.harness,
                result.case.action,
                result.case.targeting,
                result.case.delivery,
                result.case.scope,
                result.case.driver_route,
                oracles,
                result.case.expected_behavior,
                result.observed_behavior,
                result.test_status,
                result.duration_ms,
                evidence,
                details,
            ));
        }
        output
    }
}

fn markdown_inline_code(value: &str) -> String {
    value.replace('`', "\\`").replace('\n', " ")
}

#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum CoverageColumn {
    AxBackground,
    AxForeground,
    PxBackground,
    PxForeground,
    Page,
    NotApplicable,
}

const COVERAGE_COLUMNS: [CoverageColumn; 6] = [
    CoverageColumn::AxBackground,
    CoverageColumn::AxForeground,
    CoverageColumn::PxBackground,
    CoverageColumn::PxForeground,
    CoverageColumn::Page,
    CoverageColumn::NotApplicable,
];

fn declared_coverage_markdown(declarations: &[CaseSpec], results: &[CaseResult]) -> String {
    let results_by_cell = results
        .iter()
        .map(|result| (result.case.cell_id.as_str(), result))
        .collect::<BTreeMap<_, _>>();
    let mut rows = BTreeMap::<(String, String), BTreeMap<CoverageColumn, Vec<String>>>::new();

    for declaration in declarations {
        let column = coverage_column(declaration);
        let status = results_by_cell
            .get(declaration.cell_id.as_str())
            .map(|result| coverage_status(result))
            .unwrap_or("MISSING");
        let label = match column {
            CoverageColumn::Page => format!("{:?}: {status}", declaration.delivery),
            CoverageColumn::NotApplicable => format!(
                "{:?}/{:?}: {status}",
                declaration.targeting, declaration.delivery
            ),
            _ => status.to_owned(),
        };
        rows.entry((declaration.harness.clone(), declaration.action.clone()))
            .or_default()
            .entry(column)
            .or_default()
            .push(label);
    }

    let mut output = String::from(
        "| Harness | Action | AX/BG | AX/FG | PX/BG | PX/FG | Page | NotApplicable |\n",
    );
    output.push_str("| --- | --- | --- | --- | --- | --- | --- | --- |\n");
    for ((harness, action), cells) in rows {
        output.push_str(&format!(
            "| {} | {} | {} |\n",
            markdown_table_text(&harness),
            markdown_table_text(&action),
            COVERAGE_COLUMNS
                .iter()
                .map(|column| render_coverage_cell(cells.get(column)))
                .collect::<Vec<_>>()
                .join(" | ")
        ));
    }
    output
}

fn coverage_column(case: &CaseSpec) -> CoverageColumn {
    match (case.targeting, case.delivery) {
        (Targeting::Page, _) => CoverageColumn::Page,
        (Targeting::Ax, Delivery::Background) => CoverageColumn::AxBackground,
        (Targeting::Ax, Delivery::Foreground) => CoverageColumn::AxForeground,
        (Targeting::Px, Delivery::Background) => CoverageColumn::PxBackground,
        (Targeting::Px, Delivery::Foreground) => CoverageColumn::PxForeground,
        _ => CoverageColumn::NotApplicable,
    }
}

fn coverage_status(result: &CaseResult) -> &'static str {
    match (result.test_status, result.observed_behavior) {
        (TestStatus::Pass, ObservedBehavior::Delivered) => "PASS",
        (TestStatus::Pass, ObservedBehavior::Refused) => "REFUSED",
        (TestStatus::Pass, _) => "INVALID",
        (TestStatus::Fail | TestStatus::EnvironmentError, _) => "FAIL",
        (TestStatus::Skip, _) => "SKIP",
    }
}

fn render_coverage_cell(labels: Option<&Vec<String>>) -> String {
    let Some(labels) = labels else {
        return "-".to_owned();
    };
    let mut counts = BTreeMap::new();
    for label in labels {
        *counts.entry(label).or_insert(0usize) += 1;
    }
    counts
        .into_iter()
        .map(|(label, count)| {
            if count == 1 {
                label.clone()
            } else {
                format!("{label} ({count})")
            }
        })
        .collect::<Vec<_>>()
        .join("<br>")
}

fn markdown_table_text(value: &str) -> String {
    value.replace('|', "\\|").replace('\n', " ")
}

pub fn append_json_line<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let mut file = OpenOptions::new().create(true).append(true).open(path)?;
    serde_json::to_writer(&mut file, value)?;
    file.write_all(b"\n")
}

pub fn write_declaration_from_env(case: &CaseSpec) -> io::Result<()> {
    let Some(path) = std::env::var_os("CUA_E2E_DECLARATIONS_FILE") else {
        return Ok(());
    };
    append_json_line(&PathBuf::from(path), &CaseDeclaration::from(case.clone()))
}

pub fn write_result_from_env(result: &CaseResult) -> io::Result<()> {
    let Some(path) = std::env::var_os("CUA_E2E_RESULTS_FILE") else {
        return Ok(());
    };
    append_json_line(&PathBuf::from(path), result)
}

/// Execute one declared E2E cell, persist its typed result even when the body
/// panics, and preserve Cargo's failing-test signal.
pub fn execute_case(case: CaseSpec, test: impl FnOnce(&mut Evidence) -> Observation) -> CaseResult {
    write_declaration_from_env(&case).expect("write E2E case declaration");
    let started = Instant::now();
    let mut evidence = Evidence::default();
    let outcome = panic::catch_unwind(AssertUnwindSafe(|| test(&mut evidence)));
    let observation = match outcome {
        Ok(mut observation) => {
            if observation.evidence == Evidence::default() {
                observation.evidence = evidence;
            }
            observation
        }
        Err(payload) => Observation::error(panic_message(&payload), evidence),
    };
    let result = CaseResult::evaluate(case, observation, started.elapsed());
    write_result_from_env(&result).expect("write E2E case result");
    assert_eq!(
        result.test_status,
        TestStatus::Pass,
        "{}: {}",
        result.case.cell_id,
        result.message
    );
    result
}

pub fn recording_evidence(recording_dir: Option<&Path>) -> Evidence {
    let Some(recording_dir) = recording_dir else {
        return Evidence::default();
    };
    let relative_dir = std::env::var_os("CUA_E2E_RECORDINGS_ROOT")
        .map(PathBuf::from)
        .and_then(|root| recording_dir.strip_prefix(root).ok().map(PathBuf::from))
        .unwrap_or_else(|| {
            recording_dir
                .file_name()
                .map(PathBuf::from)
                .unwrap_or_default()
        });
    let artifact_dir = PathBuf::from("recordings").join(relative_dir);
    let path = |name: &str| artifact_dir.join(name).to_string_lossy().replace('\\', "/");
    let video = read_json_value(&recording_dir.join("trajectory.json")).map_or(true, |manifest| {
        manifest["behavior_video"]["requested"] != false
    });
    Evidence {
        video: video.then(|| path("recording.mp4")),
        trajectory: Some(path("trajectory.json")),
        screenshot: None,
        log: None,
    }
}

fn panic_message(payload: &Box<dyn std::any::Any + Send>) -> String {
    payload
        .downcast_ref::<String>()
        .cloned()
        .or_else(|| {
            payload
                .downcast_ref::<&str>()
                .map(|message| (*message).to_owned())
        })
        .unwrap_or_else(|| "E2E cell panicked without a string payload".to_owned())
}

pub fn write_environment_from_env(record: &EnvironmentRecord) -> io::Result<()> {
    let Some(path) = std::env::var_os("CUA_E2E_ENVIRONMENT_FILE") else {
        return Ok(());
    };
    append_json_line(&PathBuf::from(path), record)
}

pub fn read_json_lines<T: DeserializeOwned>(path: &Path) -> Result<Vec<T>, Vec<String>> {
    let file = File::open(path).map_err(|error| vec![format!("{}: {error}", path.display())])?;
    let mut values = Vec::new();
    let mut errors = Vec::new();
    for (line_index, line) in BufReader::new(file).lines().enumerate() {
        match line {
            Ok(line) if line.trim().is_empty() => {}
            Ok(line) => match serde_json::from_str(&line) {
                Ok(value) => values.push(value),
                Err(error) => {
                    errors.push(format!("{}:{}: {error}", path.display(), line_index + 1))
                }
            },
            Err(error) => errors.push(format!("{}:{}: {error}", path.display(), line_index + 1)),
        }
    }
    if errors.is_empty() {
        Ok(values)
    } else {
        Err(errors)
    }
}

pub fn validate_catalog(
    declarations: &[CaseSpec],
    results: &[CaseResult],
    artifact_root: Option<&Path>,
    require_video: bool,
) -> Result<ValidationSummary, Vec<String>> {
    validate_catalog_evidence(
        declarations,
        results,
        artifact_root,
        require_video,
        require_video,
    )
}

/// Validate every trajectory, including state, screenshots and action truth.
/// Video is additionally required for every row that requested a clip.
pub fn validate_trajectory_catalog(
    declarations: &[CaseSpec],
    results: &[CaseResult],
    artifact_root: Option<&Path>,
) -> Result<ValidationSummary, Vec<String>> {
    validate_catalog_evidence(declarations, results, artifact_root, true, false)
}

fn validate_catalog_evidence(
    declarations: &[CaseSpec],
    results: &[CaseResult],
    artifact_root: Option<&Path>,
    require_trajectory: bool,
    require_video: bool,
) -> Result<ValidationSummary, Vec<String>> {
    let mut errors = Vec::new();
    let policy = CatalogPolicy::from_environment(&mut errors);
    if declarations.is_empty() {
        errors.push("E2E catalog has no declarations".to_owned());
    }
    if let Some(minimum) = policy.minimum_cells {
        if declarations.len() < minimum {
            errors.push(format!(
                "E2E catalog declared {} cells, below the required minimum of {minimum}",
                declarations.len()
            ));
        }
    }
    let mut declared = BTreeMap::new();
    for case in declarations {
        if let Err(error) = case.validate() {
            errors.push(error);
        }
        if declared.insert(case.cell_id.clone(), case).is_some() {
            errors.push(format!("duplicate declaration: {}", case.cell_id));
        }
    }

    let mut observed = BTreeSet::new();
    let mut summary = ValidationSummary::default();
    for result in results {
        let cell_id = &result.case.cell_id;
        if result.schema != RESULT_SCHEMA {
            errors.push(format!(
                "unsupported result schema for {cell_id}: {}",
                result.schema
            ));
        }
        if !observed.insert(cell_id.clone()) {
            errors.push(format!("duplicate result: {cell_id}"));
            continue;
        }
        match declared.get(cell_id) {
            Some(case) if **case == result.case => {}
            Some(_) => errors.push(format!("result contract changed: {cell_id}")),
            None => errors.push(format!("undeclared result: {cell_id}")),
        }

        let rebuilt = CaseResult::evaluate(
            result.case.clone(),
            Observation {
                behavior: result.observed_behavior,
                refusal_code: result.refusal_code,
                passed_oracles: result.passed_oracles.clone(),
                message: String::new(),
                evidence: result.evidence.clone(),
            },
            Duration::from_millis(result.duration_ms.min(u64::MAX as u128) as u64),
        );
        if rebuilt.test_status != result.test_status {
            errors.push(format!("invalid status for {cell_id}"));
        }
        match result.test_status {
            TestStatus::Pass => match result.observed_behavior {
                ObservedBehavior::Delivered => summary.delivered += 1,
                ObservedBehavior::Refused => summary.refused += 1,
                _ => errors.push(format!("passing cell has no valid behavior: {cell_id}")),
            },
            TestStatus::Fail | TestStatus::EnvironmentError => summary.failed += 1,
            TestStatus::Skip => {
                summary.skipped += 1;
                if policy.forbid_skips {
                    errors.push(format!(
                        "canonical E2E catalog may not skip cell: {cell_id}"
                    ));
                }
            }
        }

        let check_video = require_video
            || result.evidence.video.is_some()
            || cell_id == "window-agent-cursor-first-actions-video";
        if require_trajectory && check_video {
            let Some(video) = result.evidence.video.as_deref() else {
                errors.push(format!("missing video evidence: {cell_id}"));
                continue;
            };
            if let Some(root) = artifact_root {
                let path = root.join(video);
                if std::fs::metadata(&path)
                    .map(|metadata| metadata.len() == 0)
                    .unwrap_or(true)
                {
                    errors.push(format!(
                        "video evidence is missing or empty: {}",
                        path.display()
                    ));
                }
            }
        }
        if require_trajectory {
            match (artifact_root, recording_directory(&result.evidence)) {
                (Some(root), Some(relative_dir)) => {
                    validate_turn_evidence(
                        &root.join(relative_dir),
                        cell_id,
                        check_video,
                        case_requires_action_turn(&result.case),
                        result.observed_behavior,
                        &mut errors,
                    );
                }
                (None, _) => errors.push(format!(
                    "cannot validate turn evidence without an artifact root: {cell_id}"
                )),
                (_, None) => errors.push(format!(
                    "missing recording path for turn evidence: {cell_id}"
                )),
            }
        }
    }

    for cell_id in declared.keys() {
        if !observed.contains(cell_id) {
            errors.push(format!("missing result: {cell_id}"));
        }
    }

    if errors.is_empty() {
        Ok(summary)
    } else {
        Err(errors)
    }
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct CatalogPolicy {
    minimum_cells: Option<usize>,
    forbid_skips: bool,
}

impl CatalogPolicy {
    fn from_environment(errors: &mut Vec<String>) -> Self {
        Self::parse(
            std::env::var("CUA_E2E_EXPECTED_MIN_CELLS").ok().as_deref(),
            std::env::var("CUA_E2E_FORBID_SKIPS").ok().as_deref(),
            errors,
        )
    }

    fn parse(minimum: Option<&str>, forbid_skips: Option<&str>, errors: &mut Vec<String>) -> Self {
        let minimum_cells = minimum.and_then(|value| match value.parse::<usize>() {
            Ok(value) if value > 0 => Some(value),
            _ => {
                errors.push(format!(
                    "CUA_E2E_EXPECTED_MIN_CELLS must be a positive integer, got {value:?}"
                ));
                None
            }
        });
        let forbid_skips = match forbid_skips {
            None | Some("") | Some("0") | Some("false") => false,
            Some("1") | Some("true") => true,
            Some(value) => {
                errors.push(format!(
                    "CUA_E2E_FORBID_SKIPS must be 0/1/false/true, got {value:?}"
                ));
                false
            }
        };
        Self {
            minimum_cells,
            forbid_skips,
        }
    }
}

fn case_requires_action_turn(case: &CaseSpec) -> bool {
    !matches!(
        case.driver_route,
        DriverRoute::AxRead | DriverRoute::WindowState
    ) && case.action != "screenshot"
}

fn recording_directory(evidence: &Evidence) -> Option<&Path> {
    evidence
        .video
        .as_deref()
        .or(evidence.trajectory.as_deref())
        .and_then(|path| Path::new(path).parent())
}

fn validate_turn_evidence(
    recording_dir: &Path,
    cell_id: &str,
    check_video: bool,
    require_turn: bool,
    observed_behavior: ObservedBehavior,
    errors: &mut Vec<String>,
) {
    let trajectory = recording_dir.join("trajectory.json");
    let mut state_disabled = false;
    match read_json_value(&trajectory) {
        Ok(manifest) => {
            state_disabled = manifest["accessibility_tree"] == "disabled";
            if (manifest["behavior_video"]["requested"] != false) != check_video {
                errors.push(format!(
                    "trajectory video requirement mismatch for {cell_id}"
                ));
            }
            if manifest["behavior_video"]["status"] != "finalized" {
                errors.push(format!(
                    "behavioral video phase is not finalized for {cell_id}: {}",
                    manifest["behavior_video"]["status"]
                ));
            }
            let started = manifest["behavior_video"]["started_at_unix_ms"].as_u64();
            let baseline = manifest["behavior_video"]["baseline_ready_at_unix_ms"].as_u64();
            let finalized = manifest["behavior_video"]["finalized_at_unix_ms"].as_u64();
            if !matches!(
                (started, baseline, finalized),
                (Some(started), Some(baseline), Some(finalized))
                    if baseline >= started && finalized >= baseline
                        && (!check_video || baseline - started >= 250)
            ) {
                errors.push(format!(
                    "behavioral video boundary timestamps are invalid for {cell_id}"
                ));
            }
            if !matches!(
                manifest["hosted_runner_console"]["status"].as_str(),
                Some("minimized" | "already_minimized" | "not_applicable")
            ) {
                errors.push(format!(
                    "hosted-runner console cleanup status is invalid for {cell_id}: {}",
                    manifest["hosted_runner_console"]["status"]
                ));
            }
        }
        Err(error) => errors.push(format!(
            "invalid trajectory evidence for {cell_id}: {error}"
        )),
    }

    let mut turns = match std::fs::read_dir(recording_dir) {
        Ok(entries) => entries
            .filter_map(Result::ok)
            .filter(|entry| {
                entry.file_type().is_ok_and(|kind| kind.is_dir())
                    && entry.file_name().to_string_lossy().starts_with("turn-")
            })
            .map(|entry| entry.path())
            .collect::<Vec<_>>(),
        Err(error) => {
            errors.push(format!(
                "turn evidence directory is unavailable for {cell_id}: {}: {error}",
                recording_dir.display()
            ));
            return;
        }
    };
    turns.sort();
    if turns.is_empty() {
        if require_turn {
            errors.push(format!("missing turn evidence: {cell_id}"));
        }
        return;
    }

    // A read-only case's oracle describes its reads, not the one action it
    // probes, so only an action case's observation binds its sole turn.
    let turn_observation = (require_turn && turns.len() == 1).then_some(observed_behavior);
    for turn in turns {
        validate_one_turn(&turn, cell_id, turn_observation, state_disabled, errors);
    }
}

fn validate_one_turn(
    turn: &Path,
    cell_id: &str,
    observed_behavior: Option<ObservedBehavior>,
    state_disabled: bool,
    errors: &mut Vec<String>,
) {
    let turn_name = turn
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("turn-unknown");
    let action_path = turn.join("action.json");
    let action = match read_json_value(&action_path) {
        Ok(action) => Some(action),
        Err(error) => {
            errors.push(format!(
                "invalid action evidence for {cell_id}/{turn_name}: {error}"
            ));
            None
        }
    };
    if let Some(action) = action.as_ref() {
        validate_action_truthfulness(action, observed_behavior, cell_id, turn_name, errors);
    }

    let manifest_path = turn.join("evidence.json");
    let manifest = match read_json_value(&manifest_path) {
        Ok(manifest) if manifest["schema"] == "cua-turn-evidence/v1" => Some(manifest),
        Ok(_) => {
            errors.push(format!(
                "unsupported turn evidence manifest for {cell_id}/{turn_name}: {}",
                manifest_path.display()
            ));
            None
        }
        Err(error) => {
            errors.push(format!(
                "invalid turn evidence manifest for {cell_id}/{turn_name}: {error}"
            ));
            None
        }
    };
    let classification = |phase: &str, kind: &str| {
        manifest
            .as_ref()
            .and_then(|value| value[phase][kind]["classification"].as_str())
    };
    let tool = action.as_ref().and_then(|value| value["tool"].as_str());
    let private_turn = action.as_ref().is_some_and(|value| {
        value["tool"].as_str() == Some("browser_cdp")
            || (value["tool"].as_str() == Some("browser_prepare")
                && value["arguments"]["strategy"]["kind"].as_str() == Some("existing_profile"))
    });
    let successful_restore = action.as_ref().is_some_and(|value| {
        value["result_summary"]
            .as_str()
            .is_some_and(|summary| summary.starts_with("✅ Brought "))
    });
    let refused_minimized_action = action.as_ref().is_some_and(|value| {
        value["result_error"].as_bool() == Some(true)
            && value["result_summary"]
                .as_str()
                .is_some_and(|summary| summary.starts_with("window_minimized:"))
    });
    // A call on a pid that has no window errors out and the recorder names the
    // missing window, so there is no image or tree to require.
    let errored_without_window = action
        .as_ref()
        .is_some_and(|value| value["result_error"].as_bool() == Some(true));
    let restored_state_captured = manifest
        .as_ref()
        .is_some_and(|value| value["after"]["state"]["status"].as_str() == Some("captured"));
    let expected_unavailable_screenshot = |phase: &str| {
        (private_turn && classification(phase, "screenshot") == Some("privacy_suppressed"))
            || (tool == Some("bring_to_front")
                && ((phase == "before"
                    && classification(phase, "screenshot") == Some("target_minimized"))
                    || (phase == "after"
                        && successful_restore
                        && restored_state_captured
                        && classification(phase, "screenshot") == Some("capture_failed"))))
            || (refused_minimized_action
                && classification(phase, "screenshot") == Some("target_minimized"))
            || (errored_without_window
                && classification(phase, "screenshot") == Some(NO_TARGET_WINDOW))
    };

    for (phase, kind) in [("before", "screenshot"), ("after", "screenshot")] {
        if expected_unavailable_screenshot(phase) {
            continue;
        }
        validate_capture_status(
            manifest.as_ref(),
            &[phase, kind],
            cell_id,
            &format!("{turn_name}/{phase} {kind}"),
            errors,
        );
    }

    for (file, phase, kind) in [
        ("before.png", "before", "screenshot"),
        ("after.png", "after", "screenshot"),
        ("screenshot.png", "after", "screenshot"),
    ] {
        if expected_unavailable_screenshot(phase) {
            continue;
        }
        validate_nonempty_file(
            &turn.join(file),
            cell_id,
            &format!("{turn_name}/{file}"),
            classification(phase, kind),
            errors,
        );
    }

    let state_expected = !private_turn
        && action
            .as_ref()
            .and_then(|value| value["arguments"]["pid"].as_i64())
            .is_some();
    // An action refused before dispatch cannot change the application, so
    // the recorder skips its accessibility walk and says so explicitly.
    let refused_without_dispatch = action.as_ref().is_some_and(|value| {
        value["result_error"].as_bool() == Some(true)
            && (value.get("action_truth").is_none()
                || value["action_truth"]["effect"].as_str() == Some("refused"))
    });
    let state_skipped_for_refusal = |phase: &str| {
        refused_without_dispatch
            && manifest.as_ref().is_some_and(|value| {
                value[phase]["state"]["status"] == "not_applicable"
                    && value[phase]["state"]["classification"] == "action_refused_before_dispatch"
            })
            || (errored_without_window
                && manifest.as_ref().is_some_and(|value| {
                    value[phase]["state"]["status"] == "not_applicable"
                        && value[phase]["state"]["classification"] == NO_TARGET_WINDOW
                }))
            // A cell that started recording without the accessibility tree
            // declares so in its trajectory, and the recorder must agree.
            || (state_disabled
                && manifest.as_ref().is_some_and(|value| {
                    value[phase]["state"]["status"] == "not_applicable"
                        && value[phase]["state"]["classification"] == STATE_SKIPPED_DISABLED
                }))
    };
    if state_expected {
        for phase in ["before", "after"] {
            if state_skipped_for_refusal(phase) {
                continue;
            }
            validate_capture_status(
                manifest.as_ref(),
                &[phase, "state"],
                cell_id,
                &format!("{turn_name}/{phase} state"),
                errors,
            );
        }
        for (file, phase) in [
            ("before_state.json", "before"),
            ("after_state.json", "after"),
            ("app_state.json", "after"),
        ] {
            if state_skipped_for_refusal(phase) {
                continue;
            }
            validate_json_file(
                &turn.join(file),
                cell_id,
                &format!("{turn_name}/{file}"),
                classification(phase, "state"),
                errors,
            );
        }
    }

    if manifest
        .as_ref()
        .is_some_and(|value| value["click"]["classification"] == "semantic_action_without_point")
        && !action.as_ref().is_some_and(semantic_action_without_point)
    {
        errors.push(format!(
            "invalid semantic-click classification for {cell_id}/{turn_name}: action does not prove a single semantic dispatch without a point"
        ));
    }
    if action
        .as_ref()
        .is_some_and(cua_driver_core::recording::loader::is_recorded_click)
    {
        let refused_before_target_resolution = action.as_ref().is_some_and(|value| {
            value["result_error"].as_bool() == Some(true)
                && value.get("click_point").is_none()
                && (value.get("action_truth").is_none()
                    || value["action_truth"]["effect"] == "refused")
        });
        let refused_before_dispatch = action.as_ref().is_some_and(|value| {
            value["result_error"].as_bool() == Some(true)
                && value["action_truth"]["effect"].as_str() == Some("refused")
        });
        if refused_before_target_resolution || refused_before_dispatch {
            let click = manifest.as_ref().map(|value| &value["click"]);
            let expected_classification = if refused_before_target_resolution {
                "action_refused_before_target_resolution"
            } else {
                "action_refused_before_dispatch"
            };
            if !click.is_some_and(|value| {
                value["status"].as_str() == Some("not_applicable")
                    && value["classification"].as_str() == Some(expected_classification)
            }) {
                errors.push(format!(
                    "invalid refused-click evidence for {cell_id}/{turn_name}: expected not_applicable/{expected_classification}"
                ));
            }
            return;
        }
        if action.as_ref().is_some_and(semantic_action_without_point) {
            if !manifest.as_ref().is_some_and(|value| {
                value["click"]["status"] == "not_applicable"
                    && value["click"]["classification"] == "semantic_action_without_point"
            }) || turn.join("click.png").exists()
            {
                errors.push(format!(
                    "invalid semantic-click evidence for {cell_id}/{turn_name}: expected not_applicable/semantic_action_without_point without click.png"
                ));
            }
            return;
        }
        if let (Some(action), Some(manifest)) = (&action, &manifest) {
            validate_click_source(turn, cell_id, action, manifest, errors);
        }
        validate_capture_status(
            manifest.as_ref(),
            &["click"],
            cell_id,
            &format!("{turn_name}/click"),
            errors,
        );
        validate_nonempty_file(
            &turn.join("click.png"),
            cell_id,
            &format!("{turn_name}/click.png"),
            manifest
                .as_ref()
                .and_then(|value| value["click"]["classification"].as_str()),
            errors,
        );
    }
}

fn validate_action_truthfulness(
    action: &Value,
    observed_behavior: Option<ObservedBehavior>,
    cell_id: &str,
    turn_name: &str,
    errors: &mut Vec<String>,
) {
    let Some(truth) = action.get("action_truth") else {
        return;
    };
    let Some(raw_effect) = truth.get("effect").and_then(Value::as_str) else {
        errors.push(format!(
            "action truth has no effect for {cell_id}/{turn_name}"
        ));
        return;
    };
    let Ok(effect) = serde_json::from_value::<ActionEffect>(Value::from(raw_effect)) else {
        errors.push(format!(
            "action truth has unknown effect '{raw_effect}' for {cell_id}/{turn_name}"
        ));
        return;
    };

    if effect == ActionEffect::Confirmed
        && !truth
            .get("evidence")
            .and_then(Value::as_array)
            .is_some_and(|evidence| !evidence.is_empty())
    {
        errors.push(format!(
            "confirmed action truth has no evidence for {cell_id}/{turn_name}"
        ));
    }

    // Exhaustive so a new effect variant must decide its oracle contradictions.
    let contradicts = match effect {
        ActionEffect::Confirmed | ActionEffect::Partial => matches!(
            observed_behavior,
            Some(ObservedBehavior::Refused | ObservedBehavior::NoEffect)
        ),
        ActionEffect::Unverifiable => observed_behavior == Some(ObservedBehavior::Refused),
        ActionEffect::SuspectedNoop => matches!(
            observed_behavior,
            Some(ObservedBehavior::Delivered | ObservedBehavior::Refused)
        ),
        ActionEffect::Refused => observed_behavior == Some(ObservedBehavior::Delivered),
    };
    if contradicts {
        let observed = match observed_behavior {
            Some(ObservedBehavior::Delivered) => "delivery",
            Some(ObservedBehavior::Refused) => "refusal",
            _ => "no effect",
        };
        errors.push(format!(
            "action-truth contradiction for {cell_id}/{turn_name}: independent oracle observed {observed} but action truth claimed {raw_effect}"
        ));
    }
}

// A tool may scroll an element into view after the original before image.
// Its actual input point must be grounded in the supplemental pre-input frame.
fn validate_click_source(
    turn: &Path,
    cell_id: &str,
    action: &Value,
    manifest: &Value,
    errors: &mut Vec<String>,
) {
    let declared = action.get("click_point_image");
    if declared.is_none() {
        if manifest.get("click_source").is_some()
            || manifest["click"]
                .get("source_image")
                .is_some_and(|source| source != "before.png")
            || turn.join("click_source.png").exists()
        {
            errors.push(format!(
                "undeclared supplemental click source for {cell_id}"
            ));
        }
        return;
    }
    if declared.and_then(Value::as_str) != Some("click_source.png")
        || manifest["click"]["source_image"] != "click_source.png"
    {
        errors.push(format!("invalid supplemental click source for {cell_id}"));
        return;
    }
    validate_capture_status(
        Some(manifest),
        &["click_source"],
        cell_id,
        "click_source.png",
        errors,
    );
    let decode = |name: &str| -> Option<image::DynamicImage> {
        let mut reader = image::ImageReader::open(turn.join(name)).ok()?;
        reader.set_format(image::ImageFormat::Png);
        reader.decode().ok()
    };
    let (Some(source), Some(marker)) = (decode("click_source.png"), decode("click.png")) else {
        errors.push(format!("invalid supplemental click PNG for {cell_id}"));
        return;
    };
    let point = action["click_point"]["x"]
        .as_f64()
        .zip(action["click_point"]["y"].as_f64());
    if source.width() == 0
        || source.height() == 0
        || source.width() != marker.width()
        || source.height() != marker.height()
        || !point.is_some_and(|(x, y)| {
            x.is_finite()
                && y.is_finite()
                && x >= 0.0
                && y >= 0.0
                && x < f64::from(source.width())
                && y < f64::from(source.height())
        })
    {
        errors.push(format!("invalid supplemental click geometry for {cell_id}"));
    }
}

// Semantic activation has no spatial marker only when the retained execution
// record proves a single accessibility dispatch without escalation or replay.
fn semantic_action_without_point(action: &Value) -> bool {
    let args = &action["arguments"];
    let truth = &action["action_truth"];
    action["tool"] == "click"
        && action["result_error"] == false
        && action.get("click_point").is_none()
        && action.get("click_point_image").is_none()
        && (args["element_index"].as_u64().is_some()
            || args["element_token"]
                .as_str()
                .is_some_and(|token| !token.is_empty()))
        && args.get("x").is_none()
        && args.get("y").is_none()
        && args.get("raw").is_none_or(|value| value == false)
        && args.get("button").is_none_or(|value| value == "left")
        && args
            .get("count")
            .is_none_or(|value| value.as_u64() == Some(1))
        && args
            .get("click_count")
            .is_none_or(|value| value.as_u64() == Some(1))
        && ["modifier", "modifiers"].iter().all(|key| {
            args.get(*key)
                .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
        })
        && matches!(
            truth["transport"].as_str(),
            Some(
                "macos_ax_action"
                    | "linux_at_spi_action"
                    | "windows_uia_invoke"
                    | "windows_uia_toggle"
                    | "windows_uia_selection"
                    | "windows_uia_expand_collapse"
            )
        )
        && truth["route"] == "accessibility"
        && matches!(truth["effect"].as_str(), Some("confirmed" | "unverifiable"))
        && matches!(
            truth["actual_delivery"].as_str(),
            Some("background" | "foreground")
        )
        && truth["requested_delivery"] == truth["actual_delivery"]
        && truth.get("escalation").is_some_and(Value::is_null)
        && truth["fallbacks"].as_array().is_some_and(Vec::is_empty)
        && truth
            .get("delivered_count")
            .is_some_and(|value| value.is_null() || value.as_u64() == Some(1))
        && truth["attempts"].as_array().is_some_and(|attempts| {
            // Legacy single-dispatch results carry transport/delivery above
            // without a per-attempt journal. Any supplied attempt must match.
            attempts.len() <= 1
                && attempts.iter().all(|attempt| {
                    attempt["transport"] == truth["transport"]
                        && attempt["delivery"] == truth["actual_delivery"]
                })
        })
}

/// Recorder classification for a pid that has no window (see
/// `cua_driver_core::recording::TARGET_UNAVAILABLE`).
const NO_TARGET_WINDOW: &str = cua_driver_core::recording::TARGET_UNAVAILABLE;

/// Recorder classification for state skipped because the recording was
/// started without the accessibility tree.
const STATE_SKIPPED_DISABLED: &str = cua_driver_core::recording::STATE_SKIPPED_DISABLED;

fn validate_capture_status(
    manifest: Option<&Value>,
    path: &[&str],
    cell_id: &str,
    label: &str,
    errors: &mut Vec<String>,
) {
    let Some(manifest) = manifest else {
        return;
    };
    let value = path.iter().fold(manifest, |value, key| &value[*key]);
    if value["status"] == "captured" {
        return;
    }
    let classification = value["classification"]
        .as_str()
        .unwrap_or("missing_classification");
    let cause = if classification == NO_TARGET_WINDOW {
        ": the target pid had no window to capture, but the call did not error"
    } else {
        ""
    };
    errors.push(format!(
        "required evidence capture failed for {cell_id}: {label} (classified {classification}){cause}"
    ));
}

fn validate_nonempty_file(
    path: &Path,
    cell_id: &str,
    label: &str,
    classification: Option<&str>,
    errors: &mut Vec<String>,
) {
    if std::fs::metadata(path).is_ok_and(|metadata| metadata.len() > 0) {
        return;
    }
    let classified = classification
        .map(|value| format!(" (classified {value})"))
        .unwrap_or_default();
    errors.push(format!(
        "required evidence is missing or empty for {cell_id}: {label}{classified}"
    ));
}

fn validate_json_file(
    path: &Path,
    cell_id: &str,
    label: &str,
    classification: Option<&str>,
    errors: &mut Vec<String>,
) {
    if read_json_value(path).is_ok() {
        return;
    }
    let classified = classification
        .map(|value| format!(" (classified {value})"))
        .unwrap_or_default();
    errors.push(format!(
        "required JSON evidence is missing or invalid for {cell_id}: {label}{classified}"
    ));
}

fn read_json_value(path: &Path) -> Result<Value, String> {
    let bytes = std::fs::read(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if bytes.is_empty() {
        return Err(format!("{} is empty", path.display()));
    }
    serde_json::from_slice(&bytes).map_err(|error| format!("{}: {error}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn semantic_click_fixture() -> Value {
        serde_json::json!({
            "tool": "click", "result_error": false,
            "arguments": {"pid": 1, "window_id": 2, "element_index": 3},
            "action_truth": {
                "effect": "unverifiable", "transport": "linux_at_spi_action",
                "route": "accessibility", "requested_delivery": "background",
                "actual_delivery": "background", "delivered_count": null,
                "attempts": [], "fallbacks": [], "escalation": null
            }
        })
    }

    fn action_with_truth(effect: &str, evidence: serde_json::Value) -> Value {
        serde_json::json!({
            "tool": "click",
            "result_error": false,
            "arguments": {"pid": 1, "window_id": 2},
            "action_truth": {
                "effect": effect,
                "transport": "windows_uia_invoke",
                "route": "accessibility",
                "requested_delivery": "background",
                "actual_delivery": "background",
                "delivered_count": 1,
                "attempts": [],
                "fallbacks": [],
                "evidence": evidence,
                "escalation": null
            }
        })
    }

    fn truthfulness_errors(action: &Value, observed: ObservedBehavior) -> Vec<String> {
        let mut errors = Vec::new();
        validate_action_truthfulness(action, Some(observed), "cell", "turn-00001", &mut errors);
        errors
    }

    #[test]
    fn action_truthfulness_allows_conservative_unverifiable_delivery() {
        let action = action_with_truth("unverifiable", serde_json::json!([]));
        assert!(truthfulness_errors(&action, ObservedBehavior::Delivered).is_empty());
    }

    #[test]
    fn action_truthfulness_accepts_confirmed_delivery_with_evidence() {
        let action = action_with_truth(
            "confirmed",
            serde_json::json!([{"kind":"value_readback","detail":"fixture changed"}]),
        );
        assert!(truthfulness_errors(&action, ObservedBehavior::Delivered).is_empty());
    }

    #[test]
    fn action_truthfulness_rejects_confirmed_without_evidence() {
        let action = action_with_truth("confirmed", serde_json::json!([]));
        let errors = truthfulness_errors(&action, ObservedBehavior::Delivered);
        assert!(errors
            .iter()
            .any(|error| error.contains("confirmed action truth has no evidence")));
    }

    #[test]
    fn action_truthfulness_rejects_claims_stronger_than_no_effect_oracle() {
        for effect in ["confirmed", "partial"] {
            let action = action_with_truth(
                effect,
                serde_json::json!([{"kind":"value_readback","detail":"claimed"}]),
            );
            let errors = truthfulness_errors(&action, ObservedBehavior::NoEffect);
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains("action-truth contradiction")),
                "{effect}: {errors:?}"
            );
        }

        for effect in ["unverifiable", "suspected_noop", "refused"] {
            let action = action_with_truth(effect, serde_json::json!([]));
            assert!(
                truthfulness_errors(&action, ObservedBehavior::NoEffect).is_empty(),
                "{effect}"
            );
        }
    }

    #[test]
    fn action_truthfulness_rejects_refusal_mismatch() {
        let refused = action_with_truth("refused", serde_json::json!([]));
        assert!(truthfulness_errors(&refused, ObservedBehavior::Refused).is_empty());

        for effect in ["confirmed", "partial", "unverifiable", "suspected_noop"] {
            let evidence = if effect == "confirmed" {
                serde_json::json!([{"kind":"value_readback","detail":"claimed"}])
            } else {
                serde_json::json!([])
            };
            let action = action_with_truth(effect, evidence);
            let errors = truthfulness_errors(&action, ObservedBehavior::Refused);
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains("action-truth contradiction")),
                "{effect}: {errors:?}"
            );
        }
    }

    #[test]
    fn action_truthfulness_rejects_delivered_but_refused_or_noop_claim() {
        for effect in ["refused", "suspected_noop"] {
            let action = action_with_truth(effect, serde_json::json!([]));
            let errors = truthfulness_errors(&action, ObservedBehavior::Delivered);
            assert!(
                errors
                    .iter()
                    .any(|error| error.contains("action-truth contradiction")),
                "{effect}: {errors:?}"
            );
        }
    }

    #[test]
    fn action_truthfulness_is_backward_compatible_without_internal_truth() {
        let action = serde_json::json!({"tool":"click","result_error":false,"arguments":{}});
        assert!(truthfulness_errors(&action, ObservedBehavior::Delivered).is_empty());
    }

    #[test]
    fn action_truthfulness_still_checks_internal_claim_without_case_oracle_binding() {
        let confirmed = action_with_truth("confirmed", serde_json::json!([]));
        let mut errors = Vec::new();
        validate_action_truthfulness(&confirmed, None, "cell", "turn-setup", &mut errors);
        assert!(errors
            .iter()
            .any(|error| error.contains("confirmed action truth has no evidence")));

        let refused = action_with_truth("refused", serde_json::json!([]));
        let mut errors = Vec::new();
        validate_action_truthfulness(&refused, None, "cell", "turn-setup", &mut errors);
        assert!(
            errors.is_empty(),
            "multi-turn recordings must not guess which turn owns the case-level oracle: {errors:?}"
        );
    }

    #[test]
    fn action_truthfulness_rejects_unknown_or_missing_effect() {
        let mut action = action_with_truth("future-effect", serde_json::json!([]));
        let errors = truthfulness_errors(&action, ObservedBehavior::Delivered);
        assert!(errors.iter().any(|error| error.contains("unknown effect")));

        action["action_truth"]
            .as_object_mut()
            .unwrap()
            .remove("effect");
        let errors = truthfulness_errors(&action, ObservedBehavior::Delivered);
        assert!(errors.iter().any(|error| error.contains("has no effect")));
    }

    #[test]
    fn semantic_click_without_point_requires_exact_action_truth() {
        let original = semantic_click_fixture();
        assert!(semantic_action_without_point(&original));
        let mut token = original.clone();
        token["arguments"]
            .as_object_mut()
            .unwrap()
            .remove("element_index");
        token["arguments"]["element_token"] = serde_json::json!("e:fixture");
        token["action_truth"]["requested_delivery"] = serde_json::json!("foreground");
        token["action_truth"]["actual_delivery"] = serde_json::json!("foreground");
        token["action_truth"]["effect"] = serde_json::json!("confirmed");
        assert!(semantic_action_without_point(&token));
        for transport in [
            "windows_uia_invoke",
            "windows_uia_toggle",
            "windows_uia_selection",
            "windows_uia_expand_collapse",
        ] {
            let mut windows = original.clone();
            windows["action_truth"]["transport"] = serde_json::json!(transport);
            assert!(semantic_action_without_point(&windows));
            windows["action_truth"]["attempts"] = serde_json::json!([{
                "transport":transport, "delivery":"background"
            }]);
            assert!(semantic_action_without_point(&windows));
            windows["action_truth"]["attempts"][0]["transport"] =
                serde_json::json!("linux_at_spi_action");
            assert!(!semantic_action_without_point(&windows));
        }
        for (pointer, replacements) in [
            ("/result_error", serde_json::json!([true, null])),
            ("/tool", serde_json::json!(["double_click", "right_click"])),
            ("/action_truth", serde_json::json!([null])),
            (
                "/action_truth/effect",
                serde_json::json!(["unknown", "partial", "suspected_noop", "refused"]),
            ),
            (
                "/action_truth/transport",
                serde_json::json!(["linux_x11_event", "windows_send_input", "unknown"]),
            ),
            (
                "/action_truth/route",
                serde_json::json!(["unknown", "synthetic_events"]),
            ),
            (
                "/action_truth/actual_delivery",
                serde_json::json!(["unknown", null]),
            ),
            (
                "/action_truth/requested_delivery",
                serde_json::json!(["foreground"]),
            ),
            ("/action_truth/delivered_count", serde_json::json!([0, 2])),
            (
                "/action_truth/escalation",
                serde_json::json!([{"kind":"retry_with_pixel_target"}]),
            ),
            ("/action_truth/fallbacks", serde_json::json!([[{}]])),
            (
                "/action_truth/attempts",
                serde_json::json!([[{}], [{}, {}]]),
            ),
            ("/arguments/element_index", serde_json::json!([null, -1])),
        ] {
            for replacement in replacements.as_array().unwrap() {
                let mut action = original.clone();
                *action.pointer_mut(pointer).unwrap() = replacement.clone();
                assert!(
                    !semantic_action_without_point(&action),
                    "{pointer}: {action}"
                );
            }
        }
        for (key, value) in [
            ("x", serde_json::json!(10)),
            ("y", serde_json::json!(20)),
            ("raw", serde_json::json!(true)),
            ("button", serde_json::json!("right")),
            ("count", serde_json::json!(2)),
            ("click_count", serde_json::json!(2)),
            ("modifier", serde_json::json!(["shift"])),
            ("modifiers", serde_json::json!(["ctrl"])),
        ] {
            let mut action = original.clone();
            action["arguments"][key] = value;
            assert!(!semantic_action_without_point(&action), "{key}");
        }
        let mut point = original.clone();
        point["click_point"] = serde_json::json!({"x":10,"y":20});
        assert!(!semantic_action_without_point(&point));
        let mut supplemental = original.clone();
        supplemental["click_point_image"] = serde_json::json!("click_source.png");
        assert!(!semantic_action_without_point(&supplemental));
        for key in [
            "actual_delivery",
            "requested_delivery",
            "attempts",
            "fallbacks",
            "escalation",
            "delivered_count",
            "transport",
            "route",
            "effect",
        ] {
            let mut action = original.clone();
            action["action_truth"].as_object_mut().unwrap().remove(key);
            assert!(!semantic_action_without_point(&action), "missing {key}");
        }
    }

    use tempfile::TempDir;

    fn supplemental_click_fixture() -> (TempDir, Value, Value) {
        let root = tempfile::tempdir().unwrap();
        for name in ["click_source.png", "click.png"] {
            image::RgbImage::new(20, 30)
                .save(root.path().join(name))
                .unwrap();
        }
        let action = serde_json::json!({
            "click_point_image":"click_source.png", "click_point":{"x":10,"y":15}
        });
        let manifest = serde_json::json!({
            "click":{"status":"captured","source_image":"click_source.png"},
            "click_source":{"status":"captured"}
        });
        (root, action, manifest)
    }

    #[test]
    fn supplemental_click_source_requires_decodable_matching_geometry() {
        let (root, action, manifest) = supplemental_click_fixture();
        let mut errors = Vec::new();
        validate_click_source(root.path(), "fixture", &action, &manifest, &mut errors);
        assert!(errors.is_empty(), "{errors:?}");
        for point in [
            serde_json::json!({"x":20,"y":15}),
            serde_json::json!({"x":10,"y":30}),
            serde_json::json!({"x":-1,"y":15}),
            serde_json::json!({"x":10,"y":null}),
        ] {
            let mut invalid = action.clone();
            invalid["click_point"] = point;
            let mut errors = Vec::new();
            validate_click_source(root.path(), "fixture", &invalid, &manifest, &mut errors);
            assert!(!errors.is_empty());
        }
        image::RgbImage::new(10, 10)
            .save(root.path().join("click.png"))
            .unwrap();
        let mut errors = Vec::new();
        validate_click_source(root.path(), "fixture", &action, &manifest, &mut errors);
        assert!(errors.iter().any(|error| error.contains("geometry")));
        std::fs::write(root.path().join("click.png"), b"not a png").unwrap();
        let mut errors = Vec::new();
        validate_click_source(root.path(), "fixture", &action, &manifest, &mut errors);
        assert!(errors.iter().any(|error| error.contains("PNG")));
    }

    #[test]
    fn supplemental_click_source_rejects_inconsistent_or_failed_metadata() {
        let (root, action, manifest) = supplemental_click_fixture();
        for source in [
            serde_json::json!("../outside.png"),
            serde_json::json!("before.png"),
            serde_json::Value::Null,
        ] {
            let mut invalid = action.clone();
            invalid["click_point_image"] = source;
            let mut errors = Vec::new();
            validate_click_source(root.path(), "fixture", &invalid, &manifest, &mut errors);
            assert!(!errors.is_empty());
        }
        let mut undeclared = action.clone();
        undeclared
            .as_object_mut()
            .unwrap()
            .remove("click_point_image");
        let mut errors = Vec::new();
        validate_click_source(root.path(), "fixture", &undeclared, &manifest, &mut errors);
        assert!(!errors.is_empty());
        let mut failed = manifest.clone();
        failed["click_source"] =
            serde_json::json!({"status":"unavailable","classification":"capture_failed"});
        let mut errors = Vec::new();
        validate_click_source(root.path(), "fixture", &action, &failed, &mut errors);
        assert!(!errors.is_empty());
    }

    fn delivered_case(id: &str) -> CaseSpec {
        CaseSpec::delivered(
            id,
            "electron",
            "chromium",
            "click",
            Targeting::Ax,
            Delivery::Background,
            Scope::Window,
            DriverRoute::UiaInvoke,
            vec![OracleKind::FixtureState],
        )
    }

    fn coverage_case(
        id: &str,
        harness: &str,
        action: &str,
        targeting: Targeting,
        delivery: Delivery,
    ) -> CaseSpec {
        CaseSpec::delivered(
            id,
            harness,
            harness,
            action,
            targeting,
            delivery,
            Scope::Window,
            DriverRoute::Composite,
            vec![OracleKind::FixtureState],
        )
    }

    #[test]
    fn validator_semantic_click_requires_classification_and_retained_evidence() {
        for (transport, token_target) in [
            ("linux_at_spi_action", false),
            ("linux_at_spi_action", true),
            ("macos_ax_action", false),
            ("macos_ax_action", true),
        ] {
            let (root, case, result, turn) = complete_turn_fixture();
            let mut action = semantic_click_fixture();
            action["action_truth"]["transport"] = serde_json::json!(transport);
            if token_target {
                action["arguments"]
                    .as_object_mut()
                    .unwrap()
                    .remove("element_index");
                action["arguments"]["element_token"] = serde_json::json!("e:fixture");
            }
            std::fs::write(turn.join("action.json"), action.to_string()).unwrap();
            let manifest_path = turn.join("evidence.json");
            let mut manifest: Value =
                serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
            manifest["click"] = serde_json::json!({"status":"not_applicable","classification":"semantic_action_without_point"});
            std::fs::write(&manifest_path, manifest.to_string()).unwrap();
            assert!(
                validate_catalog(
                    std::slice::from_ref(&case),
                    std::slice::from_ref(&result),
                    Some(root.path()),
                    true
                )
                .is_err(),
                "a semantic action cannot retain a spatial marker"
            );
            std::fs::remove_file(turn.join("click.png")).unwrap();
            validate_catalog(
                std::slice::from_ref(&case),
                std::slice::from_ref(&result),
                Some(root.path()),
                true,
            )
            .unwrap();
            action["click_point"] = serde_json::json!({"x":10,"y":20});
            std::fs::write(turn.join("action.json"), action.to_string()).unwrap();
            assert!(
                validate_catalog(
                    std::slice::from_ref(&case),
                    std::slice::from_ref(&result),
                    Some(root.path()),
                    true
                )
                .is_err(),
                "resolved points still require markers"
            );
            manifest["click"]["status"] = serde_json::json!("captured");
            std::fs::write(&manifest_path, manifest.to_string()).unwrap();
            std::fs::write(turn.join("click.png"), b"png").unwrap();
            assert!(
                validate_catalog(
                    std::slice::from_ref(&case),
                    std::slice::from_ref(&result),
                    Some(root.path()),
                    true
                )
                .is_err(),
                "a captured marker cannot legitimize a false semantic classification"
            );
            std::fs::remove_file(turn.join("click.png")).unwrap();
            manifest["click"]["status"] = serde_json::json!("not_applicable");
            action.as_object_mut().unwrap().remove("click_point");
            std::fs::write(turn.join("action.json"), action.to_string()).unwrap();
            manifest["click"]["classification"] = serde_json::json!("capture_failed");
            std::fs::write(&manifest_path, manifest.to_string()).unwrap();
            assert!(validate_catalog(
                std::slice::from_ref(&case),
                std::slice::from_ref(&result),
                Some(root.path()),
                true
            )
            .is_err());
            manifest["click"]["classification"] =
                serde_json::json!("semantic_action_without_point");
            std::fs::write(&manifest_path, manifest.to_string()).unwrap();
            std::fs::remove_file(turn.join("after.png")).unwrap();
            assert!(
                validate_catalog(&[case], &[result], Some(root.path()), true).is_err(),
                "semantic actions still need before/after evidence"
            );
        }
    }

    #[test]
    fn catalog_validator_binds_action_truth_to_independent_observation() {
        let (root, case, result, turn) = complete_turn_fixture();
        let action_path = turn.join("action.json");
        let mut action: Value =
            serde_json::from_slice(&std::fs::read(&action_path).unwrap()).unwrap();

        action["action_truth"] = serde_json::json!({
            "effect": "unverifiable",
            "evidence": []
        });
        std::fs::write(&action_path, action.to_string()).unwrap();
        validate_catalog(
            std::slice::from_ref(&case),
            std::slice::from_ref(&result),
            Some(root.path()),
            true,
        )
        .expect("conservative unverifiable claim must remain compatible with delivered oracle");

        action["action_truth"]["effect"] = serde_json::json!("refused");
        std::fs::write(&action_path, action.to_string()).unwrap();
        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect_err("driver refusal claim must contradict delivered external oracle");
        assert!(
            errors
                .iter()
                .any(|error| error.contains("action-truth contradiction")),
            "{errors:?}"
        );
    }

    #[test]
    fn catalog_validator_does_not_bind_a_read_only_case_oracle_to_its_probe_turn() {
        // A fail-closed read-only case (a stale token, a windowless pid) passes
        // as delivered when its reads hold, while its one probe is refused.
        let (root, mut case, _, turn) = complete_turn_fixture();
        case.driver_route = DriverRoute::AxRead;
        let evidence = Evidence {
            video: Some("recordings/cell-pid1-001/recording.mp4".to_owned()),
            trajectory: Some("recordings/cell-pid1-001/trajectory.json".to_owned()),
            ..Evidence::default()
        };
        let result = CaseResult::evaluate(
            case.clone(),
            Observation::delivered(vec![OracleKind::FixtureState], evidence),
            Duration::from_millis(1),
        );
        let action_path = turn.join("action.json");
        let mut action: Value =
            serde_json::from_slice(&std::fs::read(&action_path).unwrap()).unwrap();
        action["result_error"] = serde_json::json!(true);
        action["action_truth"] = serde_json::json!({"effect": "refused", "evidence": []});
        std::fs::write(&action_path, action.to_string()).unwrap();

        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .err()
            .unwrap_or_default();
        assert!(
            !errors
                .iter()
                .any(|error| error.contains("action-truth contradiction")),
            "{errors:?}"
        );
    }

    #[test]
    fn validator_unknown_dispatched_error_is_not_a_pretarget_refusal() {
        let (root, case, result, turn) = complete_turn_fixture();
        let mut action = semantic_click_fixture();
        action["result_error"] = serde_json::json!(true);
        action["action_truth"]["actual_delivery"] = serde_json::json!("unknown");
        std::fs::write(turn.join("action.json"), action.to_string()).unwrap();
        let manifest_path = turn.join("evidence.json");
        let mut manifest: Value =
            serde_json::from_slice(&std::fs::read(&manifest_path).unwrap()).unwrap();
        manifest["click"] = serde_json::json!({"status":"not_applicable","classification":"action_refused_before_target_resolution"});
        std::fs::write(manifest_path, manifest.to_string()).unwrap();
        std::fs::remove_file(turn.join("click.png")).unwrap();
        assert!(validate_catalog(&[case], &[result], Some(root.path()), true).is_err());
    }

    fn complete_turn_fixture() -> (TempDir, CaseSpec, CaseResult, PathBuf) {
        let root = tempfile::tempdir().expect("create artifact root");
        let recording = root.path().join("recordings/cell-pid1-001");
        let turn = recording.join("turn-00001");
        std::fs::create_dir_all(&turn).expect("create turn fixture");
        std::fs::write(recording.join("recording.mp4"), b"video").expect("write video");
        std::fs::write(
            recording.join("trajectory.json"),
            br#"{
                "behavior_video":{
                    "status":"finalized",
                    "started_at_unix_ms":100,
                    "baseline_ready_at_unix_ms":400,
                    "finalized_at_unix_ms":800
                },
                "hosted_runner_console":{"status":"not_applicable"}
            }"#,
        )
        .expect("write trajectory");
        std::fs::write(
            turn.join("action.json"),
            br#"{
                "tool":"click",
                "arguments":{"pid":1,"window_id":2},
                "click_point":{"x":10,"y":20}
            }"#,
        )
        .expect("write action");
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"captured"},"screenshot":{"status":"captured"}},
                "after":{"state":{"status":"captured"},"screenshot":{"status":"captured"}},
                "click":{"status":"captured"}
            }"#,
        )
        .expect("write manifest");
        for file in ["before_state.json", "after_state.json", "app_state.json"] {
            std::fs::write(turn.join(file), b"{}").expect("write state evidence");
        }
        for file in ["before.png", "after.png", "screenshot.png", "click.png"] {
            std::fs::write(turn.join(file), b"png").expect("write image evidence");
        }

        let case = delivered_case("cell");
        let evidence = Evidence {
            video: Some("recordings/cell-pid1-001/recording.mp4".to_owned()),
            trajectory: Some("recordings/cell-pid1-001/trajectory.json".to_owned()),
            ..Evidence::default()
        };
        let result = CaseResult::evaluate(
            case.clone(),
            Observation::delivered(vec![OracleKind::FixtureState], evidence),
            Duration::from_millis(1),
        );
        (root, case, result, turn)
    }

    // A turn fixture whose case-level oracle observed the given refusal, so a
    // retained `refused` action truth agrees with it.
    fn refused_turn_fixture(code: RefusalCode) -> (TempDir, CaseSpec, CaseResult, PathBuf) {
        let (root, _, delivered, turn) = complete_turn_fixture();
        let oracles = vec![
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ];
        let mut case = delivered_case("cell").expecting_refusal(vec![code]);
        case.oracles = oracles.clone();
        let result = CaseResult::evaluate(
            case.clone(),
            Observation::refused(code, oracles, "refused", delivered.evidence),
            Duration::from_millis(1),
        );
        assert_eq!(result.test_status, TestStatus::Pass, "{}", result.message);
        (root, case, result, turn)
    }

    #[test]
    fn required_delivery_rejects_honest_refusal() {
        let case = delivered_case("required-delivery");
        let result = CaseResult::evaluate(
            case,
            Observation::refused(
                RefusalCode::BackgroundUnavailable,
                vec![OracleKind::FixtureState],
                "honest refusal",
                Evidence::default(),
            ),
            Duration::from_millis(1),
        );
        assert_eq!(result.test_status, TestStatus::Fail);
        assert!(result.message.contains("required delivery was refused"));
    }

    #[test]
    fn refusal_requires_explicit_code_and_side_effect_oracles() {
        let case = delivered_case("expected-refusal")
            .expecting_refusal(vec![RefusalCode::BackgroundUnavailable]);
        assert!(case.validate().is_err());

        let mut case = case;
        case.oracles = vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ];
        let result = CaseResult::evaluate(
            case,
            Observation::refused(
                RefusalCode::BackgroundUnavailable,
                vec![
                    OracleKind::FixtureState,
                    OracleKind::Focus,
                    OracleKind::ZOrder,
                    OracleKind::NoLeakedInput,
                ],
                "",
                Evidence::default(),
            ),
            Duration::from_millis(1),
        );
        assert_eq!(result.test_status, TestStatus::Pass);
        assert_eq!(result.observed_behavior, ObservedBehavior::Refused);
    }

    #[test]
    fn unknown_background_error_is_not_a_refusal_code() {
        assert_eq!(
            RefusalCode::from_driver_code("background_unavailable"),
            Some(RefusalCode::BackgroundUnavailable)
        );
        assert_eq!(RefusalCode::from_driver_code("background_timeout"), None);
    }

    #[test]
    fn an_unresponsive_app_is_a_refusal_code() {
        assert_eq!(
            RefusalCode::from_driver_code("app_unresponsive"),
            Some(RefusalCode::AppUnresponsive)
        );
    }

    #[test]
    fn a_foreground_element_refusal_is_limited_to_a_gated_pointer() {
        let gesture = |targeting, route, code| {
            CaseSpec::delivered(
                "gated-element-gesture",
                "electron",
                "chromium",
                "right_click",
                targeting,
                Delivery::Foreground,
                Scope::Window,
                route,
                vec![OracleKind::FixtureState],
            )
            .expecting_refusal(vec![code])
            .validate()
        };
        let refused = RefusalCode::ForegroundUnavailable;
        gesture(Targeting::Ax, DriverRoute::LinuxLibei, refused)
            .expect("an element behind KWin's input gate may be declared refused");
        for (targeting, route, code) in [
            (Targeting::Px, DriverRoute::LinuxLibei, refused),
            (
                Targeting::Ax,
                DriverRoute::LinuxWaylandVirtualPointer,
                refused,
            ),
            (
                Targeting::Ax,
                DriverRoute::LinuxLibei,
                RefusalCode::BackgroundUnavailable,
            ),
        ] {
            assert!(gesture(targeting, route, code).is_err());
        }
    }

    #[test]
    fn a_covered_foreground_target_is_refused_as_occluded_without_a_leak() {
        let drag = |route, code, oracles| {
            CaseSpec::delivered(
                "covered-drag",
                "wpf",
                "wpf",
                "drag",
                Targeting::Px,
                Delivery::Foreground,
                Scope::Window,
                route,
                oracles,
            )
            .expecting_refusal(vec![code])
            .validate()
        };
        let input = DriverRoute::WindowsSendInput;
        let occluded = RefusalCode::TargetOccluded;
        let proof = || vec![OracleKind::FixtureState, OracleKind::NoLeakedInput];
        drag(input, occluded, proof()).expect("a covered target may be declared refused");
        for (route, code, oracles) in [
            (input, RefusalCode::ForegroundUnavailable, proof()),
            (DriverRoute::LinuxXTest, occluded, proof()),
            (input, occluded, vec![OracleKind::FixtureState]),
        ] {
            assert!(drag(route, code, oracles).is_err());
        }
    }

    #[test]
    fn desktop_refusal_is_limited_to_the_modified_pointer_limitation() {
        let desktop_drag = |code| {
            CaseSpec::delivered(
                "desktop-modified-drag",
                "gtk3",
                "gtk3",
                "drag",
                Targeting::Px,
                Delivery::Foreground,
                Scope::Desktop,
                DriverRoute::LinuxWaylandVirtualPointer,
                vec![OracleKind::FixtureState],
            )
            .expecting_refusal(vec![code])
        };
        let case = desktop_drag(RefusalCode::ForegroundUnavailable);
        case.validate()
            .expect("a desktop modified-pointer limitation may be declared");
        assert!(desktop_drag(RefusalCode::BackgroundUnavailable)
            .validate()
            .is_err());
        let mut window_scoped = case.clone();
        window_scoped.scope = Scope::Window;
        assert!(window_scoped.validate().is_err());
        let mut without_fixture = case.clone();
        without_fixture.oracles = vec![OracleKind::Protocol];
        assert!(without_fixture.validate().is_err());

        let refused = CaseResult::evaluate(
            case.clone(),
            Observation::refused(
                RefusalCode::ForegroundUnavailable,
                vec![OracleKind::FixtureState],
                "",
                Evidence::default(),
            ),
            Duration::from_millis(1),
        );
        assert_eq!(refused.test_status, TestStatus::Pass);
        let delivered = CaseResult::evaluate(
            case,
            Observation::delivered_with_fixture_state(Vec::new()),
            Duration::from_millis(1),
        );
        assert_eq!(delivered.test_status, TestStatus::Fail);
        assert!(delivered
            .message
            .contains("unexpected delivery requires contract review"));
    }

    #[test]
    fn validator_rejects_missing_and_duplicate_results() {
        let case = delivered_case("one");
        let result = CaseResult::evaluate(
            case.clone(),
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default()),
            Duration::from_millis(1),
        );
        let errors = validate_catalog(
            std::slice::from_ref(&case),
            &[result.clone(), result],
            None,
            false,
        )
        .expect_err("duplicate result should fail");
        assert!(errors
            .iter()
            .any(|error| error.contains("duplicate result")));

        let errors =
            validate_catalog(&[case], &[], None, false).expect_err("missing result should fail");
        assert!(errors.iter().any(|error| error.contains("missing result")));
    }

    #[test]
    fn validator_rejects_empty_catalog() {
        let errors = validate_catalog(&[], &[], None, false)
            .expect_err("an empty E2E catalog must not pass");
        assert!(errors.iter().any(|error| error.contains("no declarations")));
    }

    #[test]
    fn strict_catalog_policy_is_explicit_and_rejects_invalid_values() {
        let mut errors = Vec::new();
        let policy = CatalogPolicy::parse(Some("80"), Some("true"), &mut errors);
        assert!(errors.is_empty());
        assert_eq!(policy.minimum_cells, Some(80));
        assert!(policy.forbid_skips);

        let mut errors = Vec::new();
        let policy = CatalogPolicy::parse(Some("0"), Some("sometimes"), &mut errors);
        assert_eq!(policy, CatalogPolicy::default());
        assert_eq!(errors.len(), 2);
    }

    #[test]
    fn validator_rejects_contradictory_status_and_missing_video() {
        let case = delivered_case("contradiction");
        let mut result = CaseResult::evaluate(
            case.clone(),
            Observation::error("driver failed", Evidence::default()),
            Duration::from_millis(1),
        );
        result.test_status = TestStatus::Pass;
        let errors = validate_catalog(std::slice::from_ref(&case), &[result], None, false)
            .expect_err("contradictory status should fail");
        assert!(errors.iter().any(|error| error.contains("invalid status")));

        let result = CaseResult::evaluate(
            case.clone(),
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default()),
            Duration::from_millis(1),
        );
        let errors = validate_catalog(&[case], &[result], None, true)
            .expect_err("required video should fail");
        assert!(errors
            .iter()
            .any(|error| error.contains("missing video evidence")));
    }

    #[test]
    fn validator_accepts_complete_pre_and_post_turn_evidence() {
        let (root, case, result, _) = complete_turn_fixture();
        validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect("complete turn evidence should pass strict validation");
    }

    #[test]
    fn trajectory_only_still_requires_per_turn_evidence_and_explicit_video_policy() {
        let (root, case, mut result, turn) = complete_turn_fixture();
        let dir = turn.parent().unwrap();
        std::fs::remove_file(dir.join("recording.mp4")).unwrap();
        result.evidence.video = None;
        let cases = &[case];
        let rows = &[result];
        assert!(super::validate_trajectory_catalog(cases, rows, Some(root.path())).is_err());
        let file = dir.join("trajectory.json");
        let mut manifest: Value = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        manifest["behavior_video"]["requested"] = false.into();
        manifest["behavior_video"]["baseline_ready_at_unix_ms"] = 100.into();
        std::fs::write(&file, manifest.to_string()).unwrap();
        super::validate_trajectory_catalog(cases, rows, Some(root.path())).unwrap();
        assert!(validate_catalog(cases, rows, Some(root.path()), true).is_err());
        std::fs::remove_file(turn.join("action.json")).unwrap();
        assert!(super::validate_trajectory_catalog(cases, rows, Some(root.path())).is_err());
    }

    #[test]
    fn validator_rejects_unreached_behavior_video_boundary() {
        let (root, case, result, turn) = complete_turn_fixture();
        let recording = turn.parent().expect("turn has recording parent");
        std::fs::write(
            recording.join("trajectory.json"),
            br#"{
                "behavior_video":{"status":"pending"},
                "hosted_runner_console":{"status":"minimized"}
            }"#,
        )
        .expect("write pending trajectory");

        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect_err("pending behavior phase must fail strict validation");
        assert!(errors
            .iter()
            .any(|error| error.contains("behavioral video phase is not finalized")));
    }

    #[test]
    fn strict_readonly_cell_does_not_invent_an_action_turn() {
        let root = tempfile::tempdir().expect("create artifact root");
        let recording = root.path().join("recordings/readonly-pid1-001");
        std::fs::create_dir_all(&recording).expect("create recording fixture");
        std::fs::write(recording.join("recording.mp4"), b"video").expect("write video");
        std::fs::write(
            recording.join("trajectory.json"),
            br#"{
                "behavior_video":{
                    "status":"finalized",
                    "started_at_unix_ms":100,
                    "baseline_ready_at_unix_ms":400,
                    "finalized_at_unix_ms":800
                },
                "hosted_runner_console":{"status":"not_applicable"}
            }"#,
        )
        .expect("write trajectory");
        let case = native_readonly_case(
            "wpf",
            "ax_tree",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::FixtureState],
        );
        let evidence = Evidence {
            video: Some("recordings/readonly-pid1-001/recording.mp4".to_owned()),
            trajectory: Some("recordings/readonly-pid1-001/trajectory.json".to_owned()),
            ..Evidence::default()
        };
        let result = CaseResult::evaluate(
            case.clone(),
            Observation::delivered(vec![OracleKind::FixtureState], evidence),
            Duration::from_millis(1),
        );

        validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect("readonly cells have no action turn to capture");
    }

    #[test]
    fn strict_background_screenshot_does_not_invent_an_action_turn() {
        let case = CaseSpec::delivered(
            "windows-wpf-screenshot-px-background",
            "wpf",
            "wpf",
            "screenshot",
            Targeting::Px,
            Delivery::Background,
            Scope::Window,
            DriverRoute::WindowsPrintWindow,
            vec![OracleKind::Pixels],
        );
        assert!(!case_requires_action_turn(&case));
    }

    #[test]
    fn strict_not_applicable_mutation_still_requires_an_action_turn() {
        let root = tempfile::tempdir().expect("create artifact root");
        let recording = root.path().join("recordings/cursor-pid1-001");
        std::fs::create_dir_all(&recording).expect("create recording fixture");
        std::fs::write(recording.join("recording.mp4"), b"video").expect("write video");
        std::fs::write(
            recording.join("trajectory.json"),
            br#"{
                "behavior_video":{
                    "status":"finalized",
                    "started_at_unix_ms":100,
                    "baseline_ready_at_unix_ms":400,
                    "finalized_at_unix_ms":800
                },
                "hosted_runner_console":{"status":"not_applicable"}
            }"#,
        )
        .expect("write trajectory");
        let case = CaseSpec::delivered(
            "cursor",
            "desktop",
            "win32",
            "agent_cursor",
            Targeting::Px,
            Delivery::NotApplicable,
            Scope::Desktop,
            DriverRoute::WindowsOverlay,
            vec![OracleKind::FixtureState],
        );
        let evidence = Evidence {
            video: Some("recordings/cursor-pid1-001/recording.mp4".to_owned()),
            trajectory: Some("recordings/cursor-pid1-001/trajectory.json".to_owned()),
            ..Evidence::default()
        };
        let result = CaseResult::evaluate(
            case.clone(),
            Observation::delivered(vec![OracleKind::FixtureState], evidence),
            Duration::from_millis(1),
        );

        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect_err("mutable not-applicable cells still need a recorded turn");
        assert!(errors
            .iter()
            .any(|error| error.contains("missing turn evidence")));
    }

    #[test]
    fn validator_exposes_missing_legacy_modal_images() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::remove_file(turn.join("screenshot.png")).expect("remove screenshot fixture");
        std::fs::remove_file(turn.join("click.png")).expect("remove click fixture");

        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect_err("missing expected images must fail closed");
        assert!(errors
            .iter()
            .any(|error| error.contains("turn-00001/screenshot.png")));
        assert!(errors
            .iter()
            .any(|error| error.contains("turn-00001/click.png")));
    }

    #[test]
    fn validator_accepts_state_skipped_only_for_a_refusal_before_dispatch() {
        let refused_evidence = br#"{
            "schema":"cua-turn-evidence/v1",
            "before":{"state":{"status":"not_applicable","classification":"action_refused_before_dispatch"},"screenshot":{"status":"captured"}},
            "after":{"state":{"status":"not_applicable","classification":"action_refused_before_dispatch"},"screenshot":{"status":"captured"}},
            "click":{"status":"not_applicable","classification":"action_refused_before_dispatch"}
        }"#;
        let (root, case, result, turn) = refused_turn_fixture(RefusalCode::BackgroundUnavailable);
        std::fs::write(
            turn.join("action.json"),
            br#"{
                "tool":"click",
                "arguments":{"pid":1,"window_id":2,"x":3,"y":4,"capture_id":"expired"},
                "click_point":{"x":3,"y":4},
                "result_error":true,
                "action_truth":{"effect":"refused","refusal":{"code":"capture_expired"}}
            }"#,
        )
        .unwrap();
        std::fs::write(turn.join("evidence.json"), refused_evidence).unwrap();
        for file in [
            "click.png",
            "before_state.json",
            "after_state.json",
            "app_state.json",
        ] {
            std::fs::remove_file(turn.join(file)).unwrap();
        }
        validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect("a refusal before dispatch needs no application-state walk");

        // A dispatched click must still carry captured state.
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::write(turn.join("evidence.json"), refused_evidence).unwrap();
        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect_err("a dispatched action cannot skip state as refused");
        assert!(errors
            .iter()
            .any(|error| error.contains("turn-00001/before state")));
    }

    #[test]
    fn validator_accepts_click_refused_before_target_resolution_without_marker() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::write(
            turn.join("action.json"),
            br#"{
                "tool":"click",
                "arguments":{"pid":1,"element_token":"stale-token"},
                "result_error":true
            }"#,
        )
        .expect("write refused action");
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"captured"},"screenshot":{"status":"captured"}},
                "after":{"state":{"status":"captured"},"screenshot":{"status":"captured"}},
                "click":{"status":"not_applicable","classification":"action_refused_before_target_resolution"}
            }"#,
        )
        .expect("write refused evidence");
        std::fs::remove_file(turn.join("click.png")).expect("remove inapplicable click marker");

        validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect("a pre-target refusal must not invent click evidence");
    }

    #[test]
    fn validator_rejects_successful_click_marked_not_applicable() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"captured"},"screenshot":{"status":"captured"}},
                "after":{"state":{"status":"captured"},"screenshot":{"status":"captured"}},
                "click":{"status":"not_applicable","classification":"action_refused_before_target_resolution"}
            }"#,
        )
        .expect("write invalid evidence");

        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect_err("successful clicks still require click evidence");
        assert!(errors
            .iter()
            .any(|error| error.contains("turn-00001/click")));
    }

    #[test]
    fn validator_reports_capture_classification_for_missing_phase() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::remove_file(turn.join("after.png")).expect("remove after image fixture");
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"captured"},"screenshot":{"status":"captured"}},
                "after":{"state":{"status":"captured"},"screenshot":{"status":"unavailable","classification":"capture_failed"}},
                "click":{"status":"captured"}
            }"#,
        )
        .expect("write classified manifest");

        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect_err("classified unavailability must remain a strict failure");
        assert!(errors.iter().any(|error| {
            error.contains("turn-00001/after.png") && error.contains("classified capture_failed")
        }));
    }

    #[test]
    fn validator_accepts_errored_no_window_turn() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::write(
            turn.join("action.json"),
            br#"{
                "tool":"get_window_state",
                "arguments":{"pid":1},
                "result_error":true,
                "result_summary":"No windows found for pid 1. Provide window_id."
            }"#,
        )
        .expect("write no-window action");
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"not_applicable","classification":"target_unavailable"},"screenshot":{"status":"unavailable","classification":"target_unavailable"}},
                "after":{"state":{"status":"not_applicable","classification":"target_unavailable"},"screenshot":{"status":"unavailable","classification":"target_unavailable"}},
                "click":{"status":"not_applicable","classification":"no_target_pid"}
            }"#,
        )
        .expect("write no-window evidence");
        for file in [
            "before.png",
            "after.png",
            "screenshot.png",
            "before_state.json",
            "after_state.json",
            "app_state.json",
        ] {
            let _ = std::fs::remove_file(turn.join(file));
        }
        validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect("an errored call on a windowless pid needs no image or tree");
    }

    fn disable_turn_state(turn: &Path) {
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"not_applicable","classification":"state_capture_disabled"},"screenshot":{"status":"captured"}},
                "after":{"state":{"status":"not_applicable","classification":"state_capture_disabled"},"screenshot":{"status":"captured"}},
                "click":{"status":"captured"}
            }"#,
        )
        .expect("write state-disabled evidence");
        for file in ["before_state.json", "after_state.json", "app_state.json"] {
            std::fs::remove_file(turn.join(file)).expect("remove state evidence");
        }
    }

    #[test]
    fn validator_accepts_disabled_state_only_when_the_trajectory_declares_it() {
        let (root, case, result, turn) = complete_turn_fixture();
        disable_turn_state(&turn);
        let errors = validate_catalog(
            std::slice::from_ref(&case),
            std::slice::from_ref(&result),
            Some(root.path()),
            true,
        )
        .expect_err("undeclared disabled state is a missing walk");
        assert!(errors.iter().any(|error| {
            error.contains("turn-00001/before state")
                && error.contains("classified state_capture_disabled")
        }));

        let trajectory = turn
            .parent()
            .expect("recording dir")
            .join("trajectory.json");
        let mut manifest = read_json_value(&trajectory).expect("read trajectory");
        manifest["accessibility_tree"] = Value::String("disabled".to_owned());
        std::fs::write(&trajectory, serde_json::to_vec(&manifest).expect("encode"))
            .expect("write trajectory");
        validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect("a declared tree-less recording needs no state files");
    }

    #[test]
    fn validator_rejects_no_window_classification_on_a_successful_call() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"captured"},"screenshot":{"status":"unavailable","classification":"target_unavailable"}},
                "after":{"state":{"status":"captured"},"screenshot":{"status":"captured"}},
                "click":{"status":"captured"}
            }"#,
        )
        .expect("write evidence");
        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect_err("a successful call still needs its screenshot");
        assert!(errors
            .iter()
            .any(|error| error.contains("had no window to capture")));
    }

    #[test]
    fn validator_accepts_private_existing_profile_prepare_turn() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::write(
            turn.join("action.json"),
            br#"{
                "tool":"browser_prepare",
                "arguments":{
                    "pid":1,
                    "window_id":2,
                    "strategy":{"kind":"existing_profile"}
                }
            }"#,
        )
        .expect("write private prepare action");
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"not_applicable","classification":"no_target_pid"},"screenshot":{"status":"unavailable","classification":"privacy_suppressed"}},
                "after":{"state":{"status":"not_applicable","classification":"no_target_pid"},"screenshot":{"status":"unavailable","classification":"privacy_suppressed"}},
                "click":{"status":"not_applicable","classification":"no_target_pid"}
            }"#,
        )
        .expect("write private prepare evidence");
        for file in [
            "before.png",
            "after.png",
            "screenshot.png",
            "before_state.json",
            "after_state.json",
            "app_state.json",
        ] {
            std::fs::remove_file(turn.join(file)).expect("remove private visual evidence");
        }

        validate_catalog(
            std::slice::from_ref(&case),
            std::slice::from_ref(&result),
            Some(root.path()),
            true,
        )
        .expect("private existing-profile consent must not persist visual state");

        let mut action: Value = read_json_value(&turn.join("action.json")).expect("read action");
        action["arguments"]["strategy"]["kind"] = Value::String("isolated_new".to_owned());
        std::fs::write(
            turn.join("action.json"),
            serde_json::to_vec(&action).expect("serialize action"),
        )
        .expect("rewrite non-private action");
        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect_err("privacy suppression is limited to private browser turns");
        assert!(errors
            .iter()
            .any(|error| error.contains("classified privacy_suppressed")));
    }

    #[test]
    fn validator_accepts_private_browser_cdp_turn() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::write(
            turn.join("action.json"),
            br#"{
                "tool":"browser_cdp",
                "arguments":{
                    "method":"Runtime.evaluate"
                }
            }"#,
        )
        .expect("write private cdp action");
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"not_applicable","classification":"no_target_pid"},"screenshot":{"status":"unavailable","classification":"privacy_suppressed"}},
                "after":{"state":{"status":"not_applicable","classification":"no_target_pid"},"screenshot":{"status":"unavailable","classification":"privacy_suppressed"}},
                "click":{"status":"not_applicable","classification":"no_target_pid"}
            }"#,
        )
        .expect("write private cdp evidence");
        for file in [
            "before.png",
            "after.png",
            "screenshot.png",
            "before_state.json",
            "after_state.json",
            "app_state.json",
        ] {
            std::fs::remove_file(turn.join(file)).expect("remove private visual evidence");
        }

        validate_catalog(
            std::slice::from_ref(&case),
            std::slice::from_ref(&result),
            Some(root.path()),
            true,
        )
        .expect("private browser_cdp turns must not persist visual state");
    }

    #[test]
    fn validator_accepts_minimized_preimage_for_restore_action() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::write(
            turn.join("action.json"),
            br#"{
                "tool":"bring_to_front",
                "arguments":{"pid":1,"window_id":2}
            }"#,
        )
        .expect("write restore action");
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"captured"},"screenshot":{"status":"unavailable","classification":"target_minimized"}},
                "after":{"state":{"status":"captured"},"screenshot":{"status":"captured"}},
                "click":{"status":"not_applicable","classification":"no_target_pid"}
            }"#,
        )
        .expect("write restore evidence manifest");
        std::fs::remove_file(turn.join("before.png")).expect("remove unavailable preimage");

        validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect("a minimized target cannot provide a pre-restore screenshot");
    }

    #[test]
    fn validator_accepts_missing_images_for_typed_minimized_refusal() {
        let (root, case, result, turn) = refused_turn_fixture(RefusalCode::WindowMinimized);
        std::fs::write(
            turn.join("action.json"),
            br#"{
                "tool":"click",
                "arguments":{"pid":1,"window_id":2,"element_index":3},
                "result_summary":"window_minimized: the window is in the Dock. Nothing was done.",
                "result_error":true,
                "click_point":{"x":10,"y":20},
                "action_truth":{"effect":"refused"}
            }"#,
        )
        .expect("write minimized refusal action");
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"captured"},"screenshot":{"status":"unavailable","classification":"target_minimized"}},
                "after":{"state":{"status":"captured"},"screenshot":{"status":"unavailable","classification":"target_minimized"}},
                "click":{"status":"not_applicable","classification":"action_refused_before_dispatch"}
            }"#,
        )
        .expect("write minimized refusal evidence manifest");
        for file in ["before.png", "after.png", "screenshot.png", "click.png"] {
            let path = turn.join(file);
            if path.exists() {
                std::fs::remove_file(path).expect("remove unavailable image");
            }
        }

        validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect("a typed minimized refusal cannot provide target images");
    }

    #[test]
    fn validator_accepts_restored_state_when_host_capture_remains_unavailable() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::write(
            turn.join("action.json"),
            r#"{
                "tool":"bring_to_front",
                "arguments":{"pid":1,"window_id":2},
                "result_summary":"✅ Brought window 2 of pid 1 to the front."
            }"#
            .as_bytes(),
        )
        .expect("write successful restore action");
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"captured"},"screenshot":{"status":"unavailable","classification":"target_minimized"}},
                "after":{"state":{"status":"captured"},"screenshot":{"status":"unavailable","classification":"capture_failed"}},
                "click":{"status":"not_applicable","classification":"no_target_pid"}
            }"#,
        )
        .expect("write restored-state evidence manifest");
        std::fs::remove_file(turn.join("before.png")).expect("remove unavailable preimage");
        std::fs::remove_file(turn.join("after.png")).expect("remove unavailable after-image");
        std::fs::remove_file(turn.join("screenshot.png"))
            .expect("remove unavailable screenshot alias");

        validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect("a successful restore remains valid with captured UIA state and video");
    }

    #[test]
    fn validator_rejects_missing_after_image_when_restore_did_not_succeed() {
        let (root, case, result, turn) = complete_turn_fixture();
        std::fs::write(
            turn.join("action.json"),
            br#"{
                "tool":"bring_to_front",
                "arguments":{"pid":1,"window_id":2},
                "result_summary":"foreground_unavailable: window 2 of pid 1 did not come to the front."
            }"#,
        )
        .expect("write failed restore action");
        std::fs::write(
            turn.join("evidence.json"),
            br#"{
                "schema":"cua-turn-evidence/v1",
                "before":{"state":{"status":"captured"},"screenshot":{"status":"unavailable","classification":"target_minimized"}},
                "after":{"state":{"status":"captured"},"screenshot":{"status":"unavailable","classification":"capture_failed"}},
                "click":{"status":"not_applicable","classification":"no_target_pid"}
            }"#,
        )
        .expect("write failed restore evidence manifest");
        std::fs::remove_file(turn.join("before.png")).expect("remove unavailable preimage");
        std::fs::remove_file(turn.join("after.png")).expect("remove unavailable after-image");
        std::fs::remove_file(turn.join("screenshot.png"))
            .expect("remove unavailable screenshot alias");

        let errors = validate_catalog(&[case], &[result], Some(root.path()), true)
            .expect_err("an unsuccessful restore must still fail closed");
        assert!(errors
            .iter()
            .any(|error| error.contains("turn-00001/after.png")));
    }

    #[test]
    fn non_strict_validation_keeps_legacy_results_compatible() {
        let case = delivered_case("legacy");
        let result = CaseResult::evaluate(
            case.clone(),
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default()),
            Duration::from_millis(1),
        );
        validate_catalog(&[case], &[result], None, false)
            .expect("non-canonical legacy results remain valid");
    }

    #[test]
    fn validator_rejects_unknown_result_schema() {
        let case = delivered_case("unknown-schema");
        let mut result = CaseResult::evaluate(
            case.clone(),
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default()),
            Duration::from_millis(1),
        );
        result.schema = "cua-e2e-result/v999".to_owned();
        let errors = validate_catalog(&[case], &[result], None, false)
            .expect_err("unknown result schema should fail");
        assert!(errors
            .iter()
            .any(|error| error.contains("unsupported result schema")));
    }

    #[test]
    fn valid_catalog_renders_delivered_rollup_and_flat_schema() {
        let case = delivered_case("rendered");
        let result = CaseResult::evaluate(
            case.clone(),
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default()),
            Duration::from_millis(7),
        );
        let summary = validate_catalog(
            std::slice::from_ref(&case),
            std::slice::from_ref(&result),
            None,
            false,
        )
        .expect("valid catalog");
        assert_eq!(summary.delivered, 1);
        assert!(summary
            .markdown(
                std::slice::from_ref(&case),
                std::slice::from_ref(&result),
                None,
                None
            )
            .contains("1 delivered"));

        let value = serde_json::to_value(result).expect("serialize result");
        assert_eq!(value["schema"], RESULT_SCHEMA);
        assert_eq!(value["cell_id"], "rendered");
        assert!(value.get("case").is_none());
    }

    #[test]
    fn declared_coverage_distinguishes_statuses_and_groups_harness_actions() {
        let delivered = coverage_case(
            "electron-click-ax-background",
            "electron",
            "click",
            Targeting::Ax,
            Delivery::Background,
        );
        let mut refused = coverage_case(
            "electron-click-px-background",
            "electron",
            "click",
            Targeting::Px,
            Delivery::Background,
        )
        .expecting_refusal(vec![RefusalCode::BackgroundUnavailable]);
        refused.oracles = vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::NoLeakedInput,
        ];
        let failed = coverage_case(
            "electron-click-px-foreground",
            "electron",
            "click",
            Targeting::Px,
            Delivery::Foreground,
        );
        let grouped = coverage_case(
            "tauri-type-text-ax-background",
            "tauri",
            "type_text",
            Targeting::Ax,
            Delivery::Background,
        );

        let results = vec![
            CaseResult::evaluate(
                delivered.clone(),
                Observation::delivered(vec![OracleKind::FixtureState], Evidence::default()),
                Duration::from_millis(1),
            ),
            CaseResult::evaluate(
                refused.clone(),
                Observation::refused(
                    RefusalCode::BackgroundUnavailable,
                    vec![
                        OracleKind::FixtureState,
                        OracleKind::Focus,
                        OracleKind::ZOrder,
                        OracleKind::NoLeakedInput,
                    ],
                    "",
                    Evidence::default(),
                ),
                Duration::from_millis(1),
            ),
            CaseResult::evaluate(
                failed.clone(),
                Observation::error("driver error", Evidence::default()),
                Duration::from_millis(1),
            ),
            CaseResult::evaluate(
                grouped.clone(),
                Observation::delivered(vec![OracleKind::FixtureState], Evidence::default()),
                Duration::from_millis(1),
            ),
        ];
        let declarations = vec![delivered, refused, failed, grouped];
        let summary =
            validate_catalog(&declarations, &results, None, false).expect("valid catalog");
        let markdown = summary.markdown(&declarations, &results, None, None);

        assert!(markdown.contains("| electron | click | PASS | - | REFUSED | FAIL | - | - |"));
        assert!(markdown.contains("| tauri | type_text | PASS | - | - | - | - | - |"));
    }

    #[test]
    fn summary_records_the_exact_source_sha() {
        let case = delivered_case("source-sha");
        let result = CaseResult::evaluate(
            case.clone(),
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default()),
            Duration::from_millis(1),
        );
        let summary = validate_catalog(
            std::slice::from_ref(&case),
            std::slice::from_ref(&result),
            None,
            false,
        )
        .expect("valid catalog");
        let sha = "0123456789abcdef0123456789abcdef01234567";
        let markdown = summary.markdown(
            std::slice::from_ref(&case),
            std::slice::from_ref(&result),
            Some(sha),
            None,
        );

        assert!(markdown.contains(&format!("**Source SHA:** `{sha}`")));
    }

    #[test]
    fn declared_coverage_keeps_page_and_not_applicable_out_of_the_ax_px_grid() {
        let page = coverage_case(
            "web-evaluate-page-background",
            "web",
            "evaluate",
            Targeting::Page,
            Delivery::Background,
        );
        let not_applicable = coverage_case(
            "web-evaluate-not-applicable-background",
            "web",
            "evaluate",
            Targeting::NotApplicable,
            Delivery::Background,
        );
        let results = [page.clone(), not_applicable.clone()]
            .into_iter()
            .map(|case| {
                CaseResult::evaluate(
                    case,
                    Observation::delivered(vec![OracleKind::FixtureState], Evidence::default()),
                    Duration::from_millis(1),
                )
            })
            .collect::<Vec<_>>();
        let declarations = vec![page, not_applicable];
        let summary =
            validate_catalog(&declarations, &results, None, false).expect("valid catalog");
        let markdown = summary.markdown(&declarations, &results, None, None);

        assert!(markdown.contains(
            "| web | evaluate | - | - | - | - | Background: PASS | NotApplicable/Background: PASS |"
        ));
    }

    #[test]
    fn native_case_builders_encode_delivery_and_oracle_contracts() {
        let background =
            native_background_case("wpf", "left_click", Targeting::Ax, DriverRoute::UiaInvoke);
        assert_eq!(background.delivery, Delivery::Background);
        assert_eq!(
            background.cell_id,
            format!("{}-wpf-left-click-ax-background", std::env::consts::OS)
        );
        for oracle in [
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::Cursor,
            OracleKind::NoLeakedInput,
        ] {
            assert!(background.oracles.contains(&oracle));
        }
        background.validate().expect("background case is valid");

        let foreground = native_foreground_case(
            "wpf",
            "right_click",
            Targeting::Ax,
            DriverRoute::WindowsSendInput,
        );
        assert_eq!(foreground.delivery, Delivery::Foreground);
        assert_eq!(foreground.oracles, vec![OracleKind::FixtureState]);

        let readonly = native_readonly_case(
            "wpf",
            "ax_tree",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        );
        assert_eq!(readonly.delivery, Delivery::NotApplicable);
        assert_eq!(readonly.oracles, vec![OracleKind::AxState]);
        readonly.validate().expect("read-only case is valid");
    }

    #[test]
    fn delivered_with_fixture_state_deduplicates_the_oracle() {
        let observation = Observation::delivered_with_fixture_state(vec![
            OracleKind::Focus,
            OracleKind::FixtureState,
        ]);
        assert_eq!(
            observation.passed_oracles,
            vec![OracleKind::FixtureState, OracleKind::Focus]
        );
    }

    #[test]
    fn shared_routes_are_explicit_for_the_current_matrix() {
        let mut cells = Vec::new();
        for action in [
            "left_click",
            "right_click",
            "double_click",
            "type_text",
            "type_submit",
            "press_key",
            "hotkey",
            "scroll",
            "child_window",
        ] {
            for targeting in [Targeting::Ax, Targeting::Px] {
                for delivery in [Delivery::Background, Delivery::Foreground] {
                    cells.push((action, targeting, delivery));
                }
            }
        }
        for delivery in [Delivery::Background, Delivery::Foreground] {
            cells.push(("drag", Targeting::Px, delivery));
            cells.push(("editor_save", Targeting::Ax, delivery));
        }
        assert_eq!(cells.len(), 40);
        for (platform, display_server) in [
            (Platform::Windows, DisplayServer::Win32),
            (Platform::Macos, DisplayServer::Quartz),
            (Platform::Linux, DisplayServer::X11),
            (Platform::Linux, DisplayServer::Wayland),
        ] {
            for (action, targeting, delivery) in cells.iter().copied() {
                shared_web_route(platform, display_server, action, targeting, delivery)
                    .unwrap_or_else(|error| panic!("{error}"));
            }
        }
    }

    #[test]
    fn windows_pixel_background_route_remains_targeted_injection() {
        assert_eq!(
            shared_web_route(
                Platform::Windows,
                DisplayServer::Win32,
                "left_click",
                Targeting::Px,
                Delivery::Background,
            ),
            Ok(DriverRoute::WindowsTargetedInjection)
        );
    }

    #[test]
    fn macos_pixel_drag_routes_preserve_background_and_use_hid_for_foreground() {
        assert_eq!(
            shared_web_route(
                Platform::Macos,
                DisplayServer::Quartz,
                "drag",
                Targeting::Px,
                Delivery::Background,
            ),
            Ok(DriverRoute::MacosCgEventPid)
        );
        assert_eq!(
            shared_web_route(
                Platform::Macos,
                DisplayServer::Quartz,
                "drag",
                Targeting::Px,
                Delivery::Foreground,
            ),
            Ok(DriverRoute::MacosCgEventHid)
        );
    }

    #[test]
    fn wayland_input_routes_follow_the_session() {
        let backends = |list: &[&str]| list.iter().map(|b| (*b).to_owned()).collect::<Vec<_>>();
        let stock = wayland_input_route_for(false, &backends(&["atspi", "wlr-virtual-pointer"]));
        let portal = wayland_input_route_for(false, &backends(&["atspi", "libei-portal"]));
        let nested = wayland_input_route_for(true, &backends(&["atspi"]));
        assert_eq!(stock, DriverRoute::LinuxWaylandVirtualPointer);
        assert_eq!(portal, DriverRoute::LinuxLibei);
        assert_eq!(nested, DriverRoute::LinuxCuaCompositorInject);

        let route = |action, targeting, input| {
            shared_web_route_for_environment(
                Platform::Linux,
                DisplayServer::Wayland,
                action,
                targeting,
                Delivery::Background,
                input,
            )
        };
        for input in [stock, portal, nested] {
            assert_eq!(route("left_click", Targeting::Px, input), Ok(input));
            assert_eq!(route("hotkey", Targeting::Ax, input), Ok(input));
        }
        assert_eq!(route("type_text", Targeting::Ax, nested), Ok(nested));
        assert_eq!(
            route("type_text", Targeting::Ax, portal),
            Ok(DriverRoute::LinuxAtSpiValue)
        );
    }

    #[test]
    fn environment_v2_artifacts_remain_readable() {
        let record: EnvironmentRecord = serde_json::from_value(serde_json::json!({
            "schema": ENVIRONMENT_SCHEMA_V2,
            "platform": "linux",
            "display_server": "wayland",
            "source_sha": null,
            "status": "ready",
            "duration_ms": 1,
            "message": ""
        }))
        .expect("v2 environment record should deserialize");
        assert!(environment_schema_supported(&record.schema));
        assert_eq!(record.compositor, None);
        assert!(record.input_backends.is_empty());
    }
}
