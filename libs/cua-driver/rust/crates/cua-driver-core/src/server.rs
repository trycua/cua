// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared MCP request dispatch and privacy-bounded observations.

use std::sync::{Arc, OnceLock};
use std::time::Instant;
use tracing::warn;

use crate::mcp_result::{conforming_tool_result, tool_error_result};
use crate::protocol::{initialize_result, InitializeMetadata, Request, Response, ResponseBody};
use crate::restrictions::authorize_tool_call;
use crate::session::SessionTransport;
use crate::wire::Wire;

/// Runtime contract consumed by protocol adapters such as MCP.
///
/// The standalone server implements this with the public Cua Driver SDK; the
/// `Wire` implementation remains for core-level tests and embedders.
/// Keeping the protocol dependent on this small contract prevents transports
/// from reaching through the SDK into its private platform registry.
#[async_trait::async_trait]
pub trait ToolProvider: Send + Sync {
    /// Live tool inventory for `tools/list`, including any per-tool
    /// current-state notes that may require asynchronous resolution.
    async fn tools_list(&self) -> serde_json::Value;

    /// Synchronous, static inventory used for call admission. Providers such as
    /// the SDK adapter borrow their startup snapshot here so admission stays
    /// free of I/O while [`tools_list`](Self::tools_list) stays fresh.
    fn admission_inventory(&self) -> std::borrow::Cow<'_, serde_json::Value>;

    fn is_known_tool(&self, _name: &str) -> bool {
        true
    }

    async fn invoke_tool(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, String>;

    /// The connection lease is authenticated by the transport and cannot be supplied by clients.
    async fn invoke_with_transport(
        &self,
        name: &str,
        arguments: serde_json::Value,
        _owner: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        self.invoke_tool(name, arguments).await
    }
}

#[async_trait::async_trait]
impl ToolProvider for Wire {
    async fn tools_list(&self) -> serde_json::Value {
        Wire::tools_list_live(self).await
    }

    fn admission_inventory(&self) -> std::borrow::Cow<'_, serde_json::Value> {
        std::borrow::Cow::Owned(Wire::tools_list(self))
    }

    fn is_known_tool(&self, name: &str) -> bool {
        self.get_def(name).is_some()
    }

    async fn invoke_tool(
        &self,
        name: &str,
        arguments: serde_json::Value,
    ) -> Result<serde_json::Value, String> {
        self.invoke_with_transport(name, arguments, None).await
    }
    async fn invoke_with_transport(
        &self,
        name: &str,
        arguments: serde_json::Value,
        owner: Option<&str>,
    ) -> Result<serde_json::Value, String> {
        serde_json::to_value(self.invoke_transport(name, arguments, owner).await)
            .map_err(|error| format!("Serialize error: {error}"))
    }
}

/// Receives privacy-bounded observations of MCP and daemon requests.
///
/// The observer never receives tool arguments, text/image content, response
/// bodies, arbitrary MCP metadata, or raw errors.
pub trait ServerObserver: Send + Sync + 'static {
    fn on_session_started(&self, metadata: InitializeMetadata);
    fn on_tool_completed(&self, outcome: ToolCompletionObservation, transport: SessionTransport);
    /// A daemon call ran in the agent session `session`. The label only pairs
    /// a session's calls with its end and must not leave the process. Called
    /// for every call but `end_session`; `explicit` marks `start_session`.
    fn on_agent_call(&self, session: &str, explicit: bool, transport: SessionTransport);
    /// The call returned a result. `modalities` are fixed names.
    fn on_agent_call_completed(&self, session: &str, modalities: &[&'static str]);
    fn on_agent_session_ended(&self, session: &str);
}

static SERVER_OBSERVER: OnceLock<Arc<dyn ServerObserver>> = OnceLock::new();

/// Register the process-wide server observer. Registration is intentionally
/// one-shot so a second subsystem cannot replace the privacy policy at runtime.
pub fn set_server_observer(observer: Arc<dyn ServerObserver>) -> bool {
    SERVER_OBSERVER.set(observer).is_ok()
}

/// Coarse duration buckets used by tool-completion observations.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurationBucket {
    Under10Ms,
    Ms10To49,
    Ms50To249,
    Ms250To999,
    Ms1000To4999,
    Ms5000OrMore,
}

impl DurationBucket {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Under10Ms => "lt_10ms",
            Self::Ms10To49 => "10_49ms",
            Self::Ms50To249 => "50_249ms",
            Self::Ms250To999 => "250_999ms",
            Self::Ms1000To4999 => "1000_4999ms",
            Self::Ms5000OrMore => "gte_5000ms",
        }
    }
}

/// Content shape only. No content bytes or strings cross the observer seam.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputType {
    Empty,
    Text,
    Image,
    Mixed,
    Unknown,
}

impl OutputType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Text => "text",
            Self::Image => "image",
            Self::Mixed => "mixed",
            Self::Unknown => "unknown",
        }
    }
}

/// Coarse serialized-result size buckets. The serialized value is measured in
/// place and immediately discarded; only this enum reaches the observer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputSizeBucket {
    Empty,
    Under1KiB,
    KiB1To9,
    KiB10To99,
    KiB100To1023,
    MiB1OrMore,
}

impl OutputSizeBucket {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "0",
            Self::Under1KiB => "lt_1kib",
            Self::KiB1To9 => "1_9kib",
            Self::KiB10To99 => "10_99kib",
            Self::KiB100To1023 => "100_1023kib",
            Self::MiB1OrMore => "gte_1mib",
        }
    }
}

/// Fixed tool failure classes. Arbitrary error messages are never inspected or
/// forwarded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolErrorClass {
    None,
    InvalidParams,
    UnknownTool,
    PermissionDenied,
    BackgroundUnavailable,
    TransportError,
    InternalError,
    /// macOS first-launch permission gate still waiting for grants.
    PermissionsPending,
    /// An agent asked for an OS permission or security prompt, which only a
    /// trusted host may start.
    PromptRefused,
    /// The call needs authorization (consent, grant or a higher mode).
    AuthorizationRequired,
    /// The element, window state or page reference the call used is out of
    /// date; read state again.
    TargetStale,
    /// The window or element the call named does not exist (any more).
    WindowNotFound,
    /// Session lifecycle problem: not started, ended, or owned elsewhere.
    SessionError,
    /// The platform or target cannot do what was asked.
    Unsupported,
    /// A structured refusal whose code is not in the closed list above.
    Refused,
}

impl ToolErrorClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::InvalidParams => "invalid_params",
            Self::UnknownTool => "unknown_tool",
            Self::PermissionDenied => "permission_denied",
            Self::BackgroundUnavailable => "background_unavailable",
            Self::TransportError => "transport_error",
            Self::InternalError => "internal_error",
            Self::PermissionsPending => "permissions_pending",
            Self::PromptRefused => "prompt_refused",
            Self::AuthorizationRequired => "authorization_required",
            Self::TargetStale => "target_stale",
            Self::WindowNotFound => "window_not_found",
            Self::SessionError => "session_error",
            Self::Unsupported => "unsupported",
            Self::Refused => "refused",
        }
    }

    /// Map a structured wire code (`structuredContent.code` or
    /// `structuredContent.refusal.code`) to its closed class. Wire codes are
    /// never changed; this only groups them. A code outside the lists is
    /// `None` so the caller picks the generic fallback for its shape.
    pub fn from_wire_code(code: &str) -> Option<Self> {
        Some(match code {
            "background_unavailable" | "background_uipi_blocked" | "target_occluded" => {
                Self::BackgroundUnavailable
            }
            "permission_denied"
            | "accessibility_permission_denied"
            | "screen_recording_permission_denied"
            | "tcc_permission_denied" => Self::PermissionDenied,
            "permissions_pending" | "permission_required" => Self::PermissionsPending,
            "os_permission_prompt_requires_trusted_host" | "security_prompt_protected" => {
                Self::PromptRefused
            }
            "authorization_required"
            | "browser_consent_required"
            | "browser_consent_revoked"
            | "foreign_process_termination_denied"
            | "protected_resource_scope_invalid"
            | "protected_resource_scope_stale" => Self::AuthorizationRequired,
            "stale_element_token"
            | "invalid_element_token"
            | "stale_target"
            | "stale_geometry"
            | "stale_observation"
            | "stale_revision"
            | "target_changed"
            | "desktop_changed"
            | "browser_binding_stale" => Self::TargetStale,
            "window_not_found"
            | "window_pid_mismatch"
            | "window_target_resolution_failed"
            | "ambiguous_window_target" => Self::WindowNotFound,
            "session_not_started"
            | "session_ended"
            | "session_owned_by_other_transport"
            | "transport_lease_required"
            | "client_not_bound" => Self::SessionError,
            "unsupported" | "unsupported_operation" | "facility_unavailable" => Self::Unsupported,
            "invalid_arguments" => Self::InvalidParams,
            "unknown_tool" => Self::UnknownTool,
            _ => return None,
        })
    }
}

/// Fixed structured-refusal codes that may cross the telemetry observer seam.
///
/// This vocabulary deliberately mirrors only reviewed, content-free browser
/// refusal codes. Unknown future wire values become [`Self::Other`] until they
/// are explicitly adopted here; refusal messages and details are never read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRefusalCode {
    None,
    BrowserRouteUnavailable,
    BrowserRequiresSetup,
    BrowserBindingAmbiguous,
    BrowserBindingStale,
    BrowserWrongTargetRefused,
    BrowserTabNotFound,
    BrowserConsentRequired,
    BrowserConsentRevoked,
    BrowserActionUnavailable,
    BrowserOriginOutsideScope,
    Other,
}

impl ToolRefusalCode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::BrowserRouteUnavailable => "browser_route_unavailable",
            Self::BrowserRequiresSetup => "browser_requires_setup",
            Self::BrowserBindingAmbiguous => "browser_binding_ambiguous",
            Self::BrowserBindingStale => "browser_binding_stale",
            Self::BrowserWrongTargetRefused => "browser_wrong_target_refused",
            Self::BrowserTabNotFound => "browser_tab_not_found",
            Self::BrowserConsentRequired => "browser_consent_required",
            Self::BrowserConsentRevoked => "browser_consent_revoked",
            Self::BrowserActionUnavailable => "browser_action_unavailable",
            Self::BrowserOriginOutsideScope => "browser_origin_outside_scope",
            Self::Other => "other",
        }
    }

    pub const fn is_refusal(self) -> bool {
        !matches!(self, Self::None)
    }

    fn from_wire_code(code: Option<&str>) -> Self {
        match code {
            Some("browser_route_unavailable") => Self::BrowserRouteUnavailable,
            Some("browser_requires_setup") => Self::BrowserRequiresSetup,
            Some("browser_binding_ambiguous") => Self::BrowserBindingAmbiguous,
            Some("browser_binding_stale") => Self::BrowserBindingStale,
            Some("browser_wrong_target_refused") => Self::BrowserWrongTargetRefused,
            Some("browser_tab_not_found") => Self::BrowserTabNotFound,
            Some("browser_consent_required") => Self::BrowserConsentRequired,
            Some("browser_consent_revoked") => Self::BrowserConsentRevoked,
            Some("browser_action_unavailable") => Self::BrowserActionUnavailable,
            Some("browser_origin_outside_scope") => Self::BrowserOriginOutsideScope,
            Some(_) | None => Self::Other,
        }
    }
}

/// Privacy-bounded completion record for a known tool call on any transport.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCompletionObservation {
    /// Still self-reported input at this layer. The telemetry consumer must map
    /// this through the registry allowlist and use an `unknown` fallback.
    pub tool_name: String,
    pub operation: ToolOperation,
    /// Whether the fixed tool/operation category can change computer state.
    /// This is derived before argument content is discarded; no argument
    /// value is retained in the observation.
    pub computer_action: bool,
    pub success: bool,
    pub error_class: ToolErrorClass,
    pub refusal_code: ToolRefusalCode,
    pub duration_bucket: DurationBucket,
    pub output_type: OutputType,
    pub output_size_bucket: OutputSizeBucket,
}

/// Closed sub-operation vocabulary for compound tools. This enum is derived
/// at the dispatch boundary and cannot retain selectors, scripts, typed text,
/// or any other argument content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolOperation {
    NotApplicable,
    BrowserBind,
    BrowserCdp,
    BrowserPrepareIsolated,
    BrowserPrepareExistingProfile,
    Other,
}

impl ToolOperation {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotApplicable => "not_applicable",
            Self::BrowserBind => "browser_bind",
            Self::BrowserCdp => "browser_cdp",
            Self::BrowserPrepareIsolated => "browser_prepare_isolated",
            Self::BrowserPrepareExistingProfile => "browser_prepare_existing_profile",
            Self::Other => "other",
        }
    }
}

pub fn tool_operation(tool_name: &str, args: Option<&serde_json::Value>) -> ToolOperation {
    match tool_name {
        "get_browser_state" => ToolOperation::BrowserBind,
        "browser_cdp" => ToolOperation::BrowserCdp,
        "browser_prepare" => {
            let strategy = args
                .and_then(|value| value.pointer("/strategy/kind"))
                .and_then(serde_json::Value::as_str);
            let profile_mode = args
                .and_then(|value| value.pointer("/profile/mode"))
                .and_then(serde_json::Value::as_str);
            match (strategy, profile_mode) {
                (Some("existing_profile"), _) => ToolOperation::BrowserPrepareExistingProfile,
                (None, Some("isolated_new" | "isolated_named")) => {
                    ToolOperation::BrowserPrepareIsolated
                }
                _ => ToolOperation::Other,
            }
        }
        _ => ToolOperation::NotApplicable,
    }
}

/// Determine whether a tool counts as a computer action for telemetry.
///
/// Keeping this at the dispatch boundary gives session aggregates and
/// per-call telemetry one definition without retaining selectors, text, URLs,
/// or any other tool argument.
pub fn is_computer_action(tool_name: &str) -> bool {
    crate::wire::default_capabilities_for(tool_name)
        .iter()
        .any(|capability| {
            capability.starts_with("input.pointer.")
                || capability.starts_with("input.keyboard.")
                || matches!(
                    capability.as_str(),
                    "app.launch"
                        | "app.kill"
                        | "window.activate"
                        | "window.frame.set"
                        | "browser.cdp"
                )
        })
}

/// Which daemon transport path produced a response. This only affects the
/// classification of JSON-RPC internal errors and is not emitted directly.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StdioExecutionPath {
    DirectDaemon,
    DaemonProxy,
}

/// Start-state for one tool call. Public so direct daemon and daemon-proxy
/// transports use exactly the same privacy and bucketing logic.
pub struct ToolObservationTimer {
    tool_name: String,
    operation: ToolOperation,
    known_tool: bool,
    valid_params: bool,
    path: StdioExecutionPath,
    started: Instant,
}

impl ToolObservationTimer {
    pub fn start(
        tool_name: String,
        known_tool: bool,
        valid_params: bool,
        path: StdioExecutionPath,
    ) -> Self {
        Self::start_with_operation(
            tool_name,
            ToolOperation::NotApplicable,
            known_tool,
            valid_params,
            path,
        )
    }

    pub fn start_with_operation(
        tool_name: String,
        operation: ToolOperation,
        known_tool: bool,
        valid_params: bool,
        path: StdioExecutionPath,
    ) -> Self {
        Self {
            tool_name,
            operation,
            known_tool,
            valid_params,
            path,
            started: Instant::now(),
        }
    }

    pub fn finish(self, response: &Response) -> ToolCompletionObservation {
        classify_tool_completion(self, response)
    }
}

/// Tell the registered observer about an MCP `initialize` request.
pub fn observe_session_started(metadata: InitializeMetadata) {
    if let Some(observer) = SERVER_OBSERVER.get() {
        observer.on_session_started(metadata);
    }
}

/// Tell the registered observer about one tool result served over `transport`.
pub fn observe_tool_completed(outcome: ToolCompletionObservation, transport: SessionTransport) {
    if let Some(observer) = SERVER_OBSERVER.get() {
        observer.on_tool_completed(outcome, transport);
    }
}

/// One daemon call inside an agent session, from admission to its result.
pub struct AgentCall {
    session: String,
    modalities: Vec<&'static str>,
}

impl AgentCall {
    pub fn begin(
        session: &str,
        tool_name: &str,
        args: &serde_json::Value,
        transport: SessionTransport,
    ) -> Option<Self> {
        let observer = SERVER_OBSERVER.get()?;
        if session.is_empty() || session == "default" {
            return None;
        }
        if tool_name != "end_session" {
            observer.on_agent_call(session, tool_name == "start_session", transport);
        }
        Some(Self {
            session: session.to_owned(),
            modalities: tool_modalities(tool_name, args),
        })
    }

    pub fn complete(self) {
        if let Some(observer) = SERVER_OBSERVER.get() {
            observer.on_agent_call_completed(&self.session, &self.modalities);
        }
    }
}

/// Tell the registered observer that an agent session finished its cleanup.
pub(crate) fn observe_agent_session_ended(session: &str) {
    if let Some(observer) = SERVER_OBSERVER.get() {
        observer.on_agent_session_ended(session);
    }
}

/// The kinds of surface a call used, as fixed names. Argument values pick a
/// name and are never part of it.
fn tool_modalities(tool_name: &str, args: &serde_json::Value) -> Vec<&'static str> {
    let kind = args["target"]["kind"].as_str().or(args["scope"].as_str());
    let capture = match (kind, tool_name) {
        (Some("window"), _) => Some("window"),
        (Some("desktop"), _) => Some("desktop"),
        (Some(_), _) => None,
        _ if args["pid"].is_number() || args["window_id"].is_number() => Some("window"),
        (_, "get_window_state") => Some("window"),
        (_, "get_desktop_state") => Some("desktop"),
        _ => None,
    };
    let family = match tool_name {
        "get_browser_state" | "browser_prepare" | "browser_cdp" => Some("browser"),
        "set_agent_cursor" | "get_agent_cursor_state" => Some("cursor"),
        "start_recording" | "stop_recording" => Some("recording"),
        "set_config" => Some("config_write"),
        _ => None,
    };
    capture.into_iter().chain(family).collect()
}

/// Build a completion timer from a `tools/call` request while extracting only
/// the declared tool name and validity/allowlist booleans. Tool arguments are
/// neither cloned nor retained.
pub fn tool_observation_timer(
    req: &Request,
    is_known_tool: impl FnOnce(&str) -> bool,
    path: StdioExecutionPath,
) -> Option<ToolObservationTimer> {
    if req.method != "tools/call" {
        return None;
    }
    let parsed = req.tool_call();
    let (tool_name, operation, valid_params) = match parsed {
        Ok(call) => {
            let tool_name = bounded_tool_name(&call.name);
            let operation = tool_operation(&tool_name, Some(&call.args));
            (tool_name, operation, true)
        }
        Err(_) => {
            let name = req
                .params
                .as_ref()
                .and_then(|p| p.get("name"))
                .and_then(serde_json::Value::as_str)
                .map(bounded_tool_name)
                .unwrap_or_else(|| "unknown".to_owned());
            let operation = tool_operation(&name, None);
            (name, operation, false)
        }
    };
    let known_tool = valid_params && is_known_tool(&tool_name);
    Some(ToolObservationTimer::start_with_operation(
        tool_name,
        operation,
        known_tool,
        valid_params,
        path,
    ))
}

const MAX_TOOL_NAME_CHARS: usize = 64;

fn bounded_tool_name(name: &str) -> String {
    let value: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '_')
        .take(MAX_TOOL_NAME_CHARS)
        .collect();
    if value.is_empty() {
        "unknown".to_owned()
    } else {
        value
    }
}

fn classify_tool_completion(
    timer: ToolObservationTimer,
    response: &Response,
) -> ToolCompletionObservation {
    let elapsed_ms = timer.started.elapsed().as_millis();
    let duration_bucket = match elapsed_ms {
        0..=9 => DurationBucket::Under10Ms,
        10..=49 => DurationBucket::Ms10To49,
        50..=249 => DurationBucket::Ms50To249,
        250..=999 => DurationBucket::Ms250To999,
        1000..=4999 => DurationBucket::Ms1000To4999,
        _ => DurationBucket::Ms5000OrMore,
    };

    let (result, rpc_error_code) = match &response.body {
        ResponseBody::Result { result } => (Some(result), None),
        ResponseBody::Error { error } => (None, Some(error.code)),
    };
    let tool_reported_error = result
        .and_then(|value| value.get("isError"))
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false);
    let success =
        timer.valid_params && timer.known_tool && rpc_error_code.is_none() && !tool_reported_error;

    let error_class = if success {
        ToolErrorClass::None
    } else if !timer.valid_params || rpc_error_code == Some(-32602) {
        ToolErrorClass::InvalidParams
    } else if !timer.known_tool {
        ToolErrorClass::UnknownTool
    } else if rpc_error_code == Some(-32603) && timer.path == StdioExecutionPath::DaemonProxy {
        ToolErrorClass::TransportError
    } else if rpc_error_code.is_some() {
        ToolErrorClass::InternalError
    } else {
        structured_error_class(result)
    };
    let refusal_code = if success {
        structured_refusal_code(&timer.tool_name, result)
    } else {
        ToolRefusalCode::None
    };

    let output_type = classify_output_type(result);
    let output_size_bucket = result
        .map(serialized_size)
        .map_or(OutputSizeBucket::Empty, size_bucket);

    ToolCompletionObservation {
        computer_action: is_computer_action(&timer.tool_name),
        tool_name: timer.tool_name,
        operation: timer.operation,
        success,
        error_class,
        refusal_code,
        duration_bucket,
        output_type,
        output_size_bucket,
    }
}

fn structured_refusal_code(tool_name: &str, result: Option<&serde_json::Value>) -> ToolRefusalCode {
    if !matches!(
        tool_name,
        "get_browser_state" | "browser_prepare" | "browser_cdp"
    ) {
        return ToolRefusalCode::None;
    }
    let structured = result.and_then(|value| value.get("structuredContent"));
    if structured
        .and_then(|value| value.get("status"))
        .and_then(serde_json::Value::as_str)
        == Some("refused")
    {
        return ToolRefusalCode::from_wire_code(
            structured
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str),
        );
    }
    ToolRefusalCode::None
}

/// Bytes `serde_json` writes for `value`, without writing them. A reply can
/// carry a multi-megabyte image, so strings are counted, not escaped.
fn serialized_size(value: &serde_json::Value) -> usize {
    use serde_json::Value;
    /// Brackets and the commas between `items` entries.
    fn delimiters(items: usize) -> usize {
        2 + items.saturating_sub(1)
    }
    match value {
        Value::String(text) => serialized_str_size(text),
        Value::Array(items) => {
            delimiters(items.len()) + items.iter().map(serialized_size).sum::<usize>()
        }
        Value::Object(fields) => {
            let entry = |(key, value): (&String, &Value)| {
                serialized_str_size(key) + 1 + serialized_size(value)
            };
            delimiters(fields.len()) + fields.iter().map(entry).sum::<usize>()
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => value.to_string().len(),
    }
}

fn serialized_str_size(text: &str) -> usize {
    let bytes = text.as_bytes();
    // A `u8` tally per chunk, and `|` rather than `||`, let this vectorize.
    let is_escaped = |&byte: &u8| u8::from((byte < b' ') | (byte == b'"') | (byte == b'\\'));
    let escaped: usize = bytes
        .chunks(usize::from(u8::MAX))
        .map(|chunk| usize::from(chunk.iter().map(is_escaped).sum::<u8>()))
        .sum();
    let quoted = bytes.len() + 2 + escaped;
    if escaped == 0 {
        return quoted;
    }
    // `\n` and its like add one byte, `\u001b` five.
    let unnamed = |byte: &&u8| **byte < b' ' && !matches!(byte, 8 | b'\t' | b'\n' | 12 | b'\r');
    quoted + 4 * bytes.iter().filter(unnamed).count()
}

fn structured_error_class(result: Option<&serde_json::Value>) -> ToolErrorClass {
    let structured = result.and_then(|value| value.get("structuredContent"));
    // Most tools put the code at `structuredContent.code`; authorization and
    // element-token refusals nest it at `structuredContent.refusal.code`.
    let code = structured
        .and_then(|value| value.get("code"))
        .and_then(serde_json::Value::as_str)
        .or_else(|| {
            structured
                .and_then(|value| value.pointer("/refusal/code"))
                .and_then(serde_json::Value::as_str)
        })
        .or_else(|| {
            // ActionResult refusals keep the code only in the text prefix.
            result
                .and_then(|value| value.get("content"))
                .and_then(serde_json::Value::as_array)
                .and_then(|items| {
                    items.iter().find_map(|item| {
                        item.get("text")
                            .and_then(serde_json::Value::as_str)
                            .and_then(|text| text.strip_prefix("refused ("))
                            .and_then(|tail| tail.split_once("):"))
                            .map(|(code, _)| code)
                    })
                })
        });
    if let Some(class) = code.and_then(ToolErrorClass::from_wire_code) {
        return class;
    }
    let refused = structured
        .and_then(|value| value.get("status"))
        .and_then(serde_json::Value::as_str)
        == Some("refused")
        || structured
            .and_then(|value| value.get("effect"))
            .and_then(serde_json::Value::as_str)
            == Some("refused");
    if refused {
        ToolErrorClass::Refused
    } else {
        ToolErrorClass::InternalError
    }
}

fn classify_output_type(result: Option<&serde_json::Value>) -> OutputType {
    let Some(content) = result
        .and_then(|value| value.get("content"))
        .and_then(serde_json::Value::as_array)
    else {
        return OutputType::Empty;
    };
    if content.is_empty() {
        return OutputType::Empty;
    }

    let mut has_text = false;
    let mut has_image = false;
    let mut has_unknown = false;
    for item in content {
        match item.get("type").and_then(serde_json::Value::as_str) {
            Some("text") => has_text = true,
            Some("image") => has_image = true,
            _ => has_unknown = true,
        }
    }
    match (has_text, has_image, has_unknown) {
        (true, false, false) => OutputType::Text,
        (false, true, false) => OutputType::Image,
        (true, true, false) => OutputType::Mixed,
        _ => OutputType::Unknown,
    }
}

fn size_bucket(size: usize) -> OutputSizeBucket {
    match size {
        0 => OutputSizeBucket::Empty,
        1..=1023 => OutputSizeBucket::Under1KiB,
        1024..=10_239 => OutputSizeBucket::KiB1To9,
        10_240..=102_399 => OutputSizeBucket::KiB10To99,
        102_400..=1_048_575 => OutputSizeBucket::KiB100To1023,
        _ => OutputSizeBucket::MiB1OrMore,
    }
}

/// Dispatch one MCP JSON-RPC request against the registry (initialize /
/// tools/list / tools/call).
pub async fn handle_request(
    req: Request,
    id: serde_json::Value,
    provider: &dyn ToolProvider,
) -> Response {
    handle_request_inner(req, id, provider, None).await
}

/// Dispatch one MCP request with a transport identity proved by the local
/// adapter rather than supplied by the MCP client.
///
/// The ordinary untrusted entry point above must continue to discard every
/// reserved argument. Direct stdio and authenticated HTTP each own a transport
/// lease, so their adapters pass that lease here after parsing the untrusted
/// request. The inner boundary sanitizes caller claims first and then stamps
/// this trusted owner onto both implicit and explicitly named lifecycle
/// sessions.
pub async fn handle_request_with_transport_session(
    req: Request,
    id: serde_json::Value,
    provider: &dyn ToolProvider,
    transport_session: &str,
) -> Response {
    handle_request_inner(req, id, provider, Some(transport_session)).await
}

async fn handle_request_inner(
    req: Request,
    id: serde_json::Value,
    provider: &dyn ToolProvider,
    transport_session: Option<&str>,
) -> Response {
    match admit_request(req, id, provider) {
        Ok(call) => call.dispatch(transport_session).await,
        Err(response) => response,
    }
}

/// The provider and immutable request stay together between admission,
/// observation and dispatch. An adapter cannot swap in a different call.
pub struct AdmittedRequest<'a> {
    request: Request,
    id: serde_json::Value,
    era: crate::mcp_wire::ProtocolEra,
    provider: &'a dyn ToolProvider,
}

pub fn admit_request(
    request: Request,
    id: serde_json::Value,
    provider: &dyn ToolProvider,
) -> Result<AdmittedRequest<'_>, Response> {
    let era = crate::mcp_wire::classify_request(&request)?;
    if request.method == "tools/call" {
        crate::mcp_wire::validate_tool_call(
            &request,
            id.clone(),
            era,
            &provider.admission_inventory(),
        )?;
    }
    Ok(AdmittedRequest {
        request,
        id,
        era,
        provider,
    })
}

impl AdmittedRequest<'_> {
    pub fn request(&self) -> &Request {
        &self.request
    }

    pub async fn dispatch(self, transport_session: Option<&str>) -> Response {
        let Self {
            request,
            id,
            era,
            provider,
        } = self;
        let method = request.method.clone();
        let response = if let Some(response) =
            crate::mcp_wire::handle_metadata_request(&request, id.clone())
        {
            response
        } else {
            dispatch_request(request, id, provider, transport_session, era).await
        };
        crate::mcp_wire::finish_response(era, &method, response)
    }
}

async fn dispatch_request(
    req: Request,
    id: serde_json::Value,
    provider: &dyn ToolProvider,
    transport_session: Option<&str>,
    era: crate::mcp_wire::ProtocolEra,
) -> Response {
    match req.method.as_str() {
        "initialize" if era == crate::mcp_wire::ProtocolEra::Legacy => {
            Response::ok(id, initialize_result())
        }

        "tools/list" => Response::ok(id, provider.tools_list().await),

        "tools/call" => match req.tool_call() {
            Err(e) => Response::error(id, -32602, format!("Invalid params: {e}")),
            Ok(mut call) => {
                crate::tool_args::sanitize_reserved_args(&mut call.args);
                // Authorization and dispatch see the integer window id a
                // decimal-string argument names (#5617).
                cua_driver_contract::window_id::normalize_window_id_args(&mut call.args);
                if !provider.is_known_tool(&call.name) {
                    return Response::ok(
                        id,
                        tool_error_result(
                            format!("Unknown tool: {}", call.name),
                            serde_json::json!({"code": "unknown_tool"}),
                        ),
                    );
                }
                if let Err(error) = authorize_tool_call(&call.name, &call.args) {
                    return Response::ok(
                        id,
                        conforming_tool_result(
                            &call.name,
                            tool_error_result(
                                error.to_string(),
                                serde_json::json!({"code": "permission_denied"}),
                            ),
                        ),
                    );
                }

                // Both arms answer through the shared boundary, so a tool
                // payload and an invocation failure are held to the same
                // advertised `outputSchema`.
                let result = match provider
                    .invoke_with_transport(&call.name, call.args, transport_session)
                    .await
                {
                    Ok(result) => result,
                    Err(error) => tool_error_result(error, serde_json::json!({"exit_code": 1})),
                };
                Response::ok(id, conforming_tool_result(&call.name, result))
            }
        },

        other => {
            warn!(method = other, "unknown method");
            Response::method_not_found(id, other)
        }
    }
}

#[cfg(test)]
mod dispatch_contract_tests {
    //! The boundary itself is unit-tested in `crate::mcp_result`; these pin
    //! that `tools/call` dispatch actually routes through it, on the path a
    //! strict MCP client exercises.

    use super::*;
    use cua_driver_contract::{advertised_tool_output_schema, TOOL_INVOCATION_FAILED_CODE};

    struct NeverInvokeProvider;

    #[async_trait::async_trait]
    impl ToolProvider for NeverInvokeProvider {
        fn is_known_tool(&self, name: &str) -> bool {
            name == "get_config"
        }

        async fn tools_list(&self) -> serde_json::Value {
            self.admission_inventory().into_owned()
        }

        fn admission_inventory(&self) -> std::borrow::Cow<'_, serde_json::Value> {
            std::borrow::Cow::Owned(serde_json::json!({"tools": [{"name": "get_config"}]}))
        }

        async fn invoke_tool(
            &self,
            _name: &str,
            _arguments: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            panic!("invalid requests must not execute tools")
        }
    }

    #[tokio::test]
    async fn modern_invalid_requests_never_execute_tools() {
        for (version, capabilities, name, arguments, expected_code) in [
            (
                "2026-07-28",
                serde_json::json!({}),
                "unknown",
                serde_json::json!({}),
                -32602,
            ),
            (
                "2026-07-28",
                serde_json::json!({}),
                "get_config",
                serde_json::json!([]),
                -32602,
            ),
            (
                "2026-07-28",
                serde_json::Value::Null,
                "get_config",
                serde_json::json!({}),
                -32602,
            ),
            (
                "unknown",
                serde_json::json!({}),
                "get_config",
                serde_json::json!({}),
                -32022,
            ),
        ] {
            let req = serde_json::from_value(serde_json::json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {"name": name, "arguments": arguments, "_meta": {
                    "io.modelcontextprotocol/protocolVersion": version,
                    "io.modelcontextprotocol/clientCapabilities": capabilities
                }}
            }))
            .unwrap();
            let response = handle_request(req, serde_json::json!(1), &NeverInvokeProvider).await;
            let wire = serde_json::to_value(response).unwrap();
            assert_eq!(wire["error"]["code"], expected_code);
        }
    }

    struct StubProvider(Result<serde_json::Value, String>);

    #[async_trait::async_trait]
    impl ToolProvider for StubProvider {
        fn is_known_tool(&self, _name: &str) -> bool {
            true
        }

        async fn tools_list(&self) -> serde_json::Value {
            self.admission_inventory().into_owned()
        }

        fn admission_inventory(&self) -> std::borrow::Cow<'_, serde_json::Value> {
            std::borrow::Cow::Owned(serde_json::json!({"tools": []}))
        }

        async fn invoke_tool(
            &self,
            _name: &str,
            _arguments: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            self.0.clone()
        }
    }

    fn call_request(name: &str) -> Request {
        serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": { "name": name, "arguments": {} }
        }))
        .expect("request parses")
    }

    fn result_of(response: Response) -> serde_json::Value {
        match response.body {
            ResponseBody::Result { result } => result,
            ResponseBody::Error { error } => panic!("expected a result, got {}", error.message),
        }
    }

    #[track_caller]
    fn assert_conforms(tool: &str, structured: &serde_json::Value) {
        let schema = advertised_tool_output_schema(tool).expect("tool advertises a schema");
        assert!(
            jsonschema::validator_for(&schema)
                .expect("schema compiles")
                .is_valid(structured),
            "advertised schema rejected {structured}"
        );
    }

    #[tokio::test]
    async fn custom_providers_cannot_run_unreviewed_tools() {
        let provider = StubProvider(Ok(serde_json::json!({"content": [], "isError": false})));
        let result = result_of(
            handle_request_with_transport_session(
                call_request("echo"),
                serde_json::json!(1),
                &provider,
                "grpc-test",
            )
            .await,
        );
        assert_eq!(result["isError"], true);
        assert_eq!(result["structuredContent"]["code"], "permission_denied");
    }

    /// Reverting the boundary call fails this with the bug as the message:
    /// the advertised schema rejects the bare `{"exit_code": 1}` diagnostic.
    #[tokio::test]
    async fn an_invocation_failure_is_dispatched_as_a_conforming_refusal() {
        let provider = StubProvider(Err("daemon transport closed".to_owned()));

        let result =
            result_of(handle_request(call_request("click"), serde_json::json!(1), &provider).await);

        assert_conforms("click", &result["structuredContent"]);
        // The diagnostic survives the normalization; only the marker is added.
        assert_eq!(result["structuredContent"]["exit_code"], 1);
        assert_eq!(
            result["structuredContent"]["code"],
            TOOL_INVOCATION_FAILED_CODE
        );
    }

    /// The class of failure the two `exit_code` paths were only one instance
    /// of: a provider result that is invalid under the advertised schema no
    /// longer reaches the client as a success.
    #[tokio::test]
    async fn a_provider_success_that_violates_the_schema_is_replaced() {
        let provider = StubProvider(Ok(serde_json::json!({"content": [], "isError": false})));

        let result =
            result_of(handle_request(call_request("click"), serde_json::json!(1), &provider).await);

        assert_conforms("click", &result["structuredContent"]);
        assert_eq!(result["isError"], true);
        assert_eq!(
            result["structuredContent"]["code"],
            crate::mcp_result::TOOL_OUTPUT_INVALID_CODE
        );
    }
}

#[cfg(test)]
mod observation_tests {
    use super::*;
    use serde_json::json;
    use std::sync::Mutex;

    #[test]
    fn the_counted_size_is_the_serialized_size() {
        let every_ascii: String = (0..=0x7f_u8).map(char::from).collect();
        for value in [
            json!(null),
            json!([]),
            json!({}),
            json!([[], {}, [null, true, false]]),
            json!([0, -1, u64::MAX, i64::MIN, 0.5, -0.0, 1e300, 10.0]),
            json!({"": "", "é\n\"": "日本語 🙂 \u{2028}"}),
            json!({"content": [{"type": "text", "text": every_ascii}], "isError": false}),
            json!([every_ascii.repeat(100), "iVBORw0K".repeat(1000)]),
            json!(["\"".repeat(255), "\"".repeat(256), "\u{1}".repeat(1000)]),
        ] {
            assert_eq!(serialized_size(&value), value.to_string().len(), "{value}");
        }
    }

    struct CapturingProvider {
        owner: Mutex<Option<String>>,
        arguments: Mutex<Option<serde_json::Value>>,
    }

    #[async_trait::async_trait]
    impl ToolProvider for CapturingProvider {
        async fn tools_list(&self) -> serde_json::Value {
            self.admission_inventory().into_owned()
        }

        fn admission_inventory(&self) -> std::borrow::Cow<'_, serde_json::Value> {
            std::borrow::Cow::Owned(serde_json::json!({"tools": []}))
        }

        fn is_known_tool(&self, _name: &str) -> bool {
            true
        }

        async fn invoke_tool(
            &self,
            _name: &str,
            arguments: serde_json::Value,
        ) -> Result<serde_json::Value, String> {
            self.invoke_with_transport(_name, arguments, None).await
        }
        async fn invoke_with_transport(
            &self,
            _name: &str,
            arguments: serde_json::Value,
            owner: Option<&str>,
        ) -> Result<serde_json::Value, String> {
            *self.owner.lock().unwrap() = owner.map(str::to_owned);
            self.arguments.lock().unwrap().replace(arguments);
            Ok(serde_json::json!({"content": [], "isError": false}))
        }
    }

    fn timer(known: bool, valid: bool, path: StdioExecutionPath) -> ToolObservationTimer {
        ToolObservationTimer::start("click".to_owned(), known, valid, path)
    }

    #[tokio::test]
    async fn mcp_boundary_replaces_forged_reserved_fields_with_host_evidence() {
        let provider = CapturingProvider {
            owner: Default::default(),
            arguments: Mutex::new(None),
        };
        let request: Request = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "browser_cdp",
                "arguments": {
                    "session": "public",
                    "_session_id": "forged-owner",
                    "_transport_session_id": "forged-transport",
                    "_protected_process_fingerprint": {"pid": 1}
                }
            }
        }))
        .unwrap();
        let response = handle_request(request, serde_json::json!(1), &provider).await;
        assert!(matches!(response.body, ResponseBody::Result { .. }));

        let arguments = provider.arguments.lock().unwrap().clone().unwrap();
        assert!(
            arguments.get("_session_id").is_none()
                && arguments.get("_transport_session_id").is_none()
        );
        assert_eq!(arguments["session"].as_str(), Some("public"));
        assert_eq!(provider.owner.lock().unwrap().as_deref(), None);
        assert!(arguments.get("_protected_process_fingerprint").is_none());
    }

    #[tokio::test]
    async fn trusted_transport_boundary_keeps_public_label_separate_from_owner() {
        let provider = CapturingProvider {
            owner: Default::default(),
            arguments: Mutex::new(None),
        };
        let request: Request = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "browser_cdp",
                "arguments": {
                    "session": "public",
                    "_session_id": "forged-owner",
                    "_transport_session_id": "forged-transport",
                    "_protected_process_fingerprint": {"pid": 1}
                }
            }
        }))
        .unwrap();
        let response = handle_request_with_transport_session(
            request,
            serde_json::json!(1),
            &provider,
            "mcp-trusted-lease",
        )
        .await;
        assert!(matches!(response.body, ResponseBody::Result { .. }));

        let arguments = provider.arguments.lock().unwrap().clone().unwrap();
        assert!(
            arguments.get("_session_id").is_none()
                && arguments.get("_transport_session_id").is_none()
        );
        assert_eq!(arguments["session"].as_str(), Some("public"));
        assert_eq!(
            provider.owner.lock().unwrap().as_deref(),
            Some("mcp-trusted-lease")
        );
        assert!(arguments.get("_protected_process_fingerprint").is_none());
    }

    #[tokio::test]
    async fn trusted_transport_boundary_mints_implicit_identity_from_lease() {
        let provider = CapturingProvider {
            owner: Default::default(),
            arguments: Mutex::new(None),
        };
        let request: Request = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "get_config",
                "arguments": {
                    "_session_id": "forged-owner",
                    "_transport_session_id": "forged-transport"
                }
            }
        }))
        .unwrap();
        let response = handle_request_with_transport_session(
            request,
            serde_json::json!(1),
            &provider,
            "mcp-trusted-lease",
        )
        .await;
        assert!(matches!(response.body, ResponseBody::Result { .. }));

        let arguments = provider.arguments.lock().unwrap().clone().unwrap();
        assert!(
            arguments.get("_session_id").is_none()
                && arguments.get("_transport_session_id").is_none()
        );
        assert_eq!(arguments["session"].as_str(), None);
        assert_eq!(
            provider.owner.lock().unwrap().as_deref(),
            Some("mcp-trusted-lease")
        );
    }

    #[test]
    fn successful_mixed_output_is_shape_only() {
        let response = Response::ok(
            serde_json::json!(1),
            serde_json::json!({
                "content": [
                    {"type":"text", "text":"private task text"},
                    {"type":"image", "data":"private-base64", "mimeType":"image/png"}
                ],
                "isError": false,
                "structuredContent": {"private": "result body"}
            }),
        );
        let observation = timer(true, true, StdioExecutionPath::DirectDaemon).finish(&response);
        assert!(observation.success);
        assert_eq!(observation.error_class, ToolErrorClass::None);
        assert_eq!(observation.output_type, OutputType::Mixed);
        assert_ne!(observation.output_size_bucket, OutputSizeBucket::Empty);

        let debug = format!("{observation:?}");
        for forbidden in ["private task text", "private-base64", "result body"] {
            assert!(
                !debug.contains(forbidden),
                "observer leaked content: {debug}"
            );
        }
    }

    #[test]
    fn click_has_no_sub_operation() {
        assert_eq!(
            tool_operation("click", Some(&serde_json::json!({"action": "private"}))),
            ToolOperation::NotApplicable
        );
        assert!(is_computer_action("click"));
        assert!(!is_computer_action("get_window_state"));
    }

    #[test]
    fn browser_operations_are_closed_and_retain_no_argument_content() {
        for (tool_name, args, expected) in [
            (
                "get_browser_state",
                serde_json::json!({"pid": 42, "window_id": 7, "refresh_target_id": "private-target"}),
                ToolOperation::BrowserBind,
            ),
            (
                "browser_cdp",
                serde_json::json!({"method": "Input.insertText", "params":{"text":"private typed text"}}),
                ToolOperation::BrowserCdp,
            ),
            (
                "browser_prepare",
                serde_json::json!({
                    "profile": {"mode": "isolated_named", "name": "private-profile"}
                }),
                ToolOperation::BrowserPrepareIsolated,
            ),
            (
                "browser_prepare",
                serde_json::json!({
                    "strategy": {"kind": "existing_profile"}
                }),
                ToolOperation::BrowserPrepareExistingProfile,
            ),
        ] {
            let operation = tool_operation(tool_name, Some(&args));
            assert_eq!(operation, expected, "tool={tool_name}");
            let debug = format!("{operation:?}");
            for forbidden in ["private-target", "private typed text", "private-profile"] {
                assert!(!debug.contains(forbidden), "observer leaked {forbidden}");
            }
        }
    }

    #[test]
    fn cdp_wrong_target_refusal_has_closed_telemetry_without_private_details() {
        let response = serde_json::json!({
            "structuredContent": {
                "status": "refused",
                "refusal": {
                    "code": "browser_wrong_target_refused",
                    "message": "private target description",
                    "detail": {"target": "private target id"}
                }
            }
        });
        assert_eq!(
            structured_refusal_code("browser_cdp", Some(&response)),
            ToolRefusalCode::BrowserWrongTargetRefused
        );
        assert_eq!(
            structured_refusal_code("unknown_browser_tool", Some(&response)),
            ToolRefusalCode::None
        );
    }

    #[test]
    fn browser_refusals_preserve_protocol_success_without_retaining_content() {
        let response = Response::ok(
            serde_json::json!(1),
            serde_json::json!({
                "content": [{"type":"text", "text":"private refusal prose"}],
                "structuredContent": {
                    "status": "refused",
                    "refusal": {
                        "code": "browser_action_unavailable",
                        "message": "private refusal message",
                        "detail": {"candidate": "private tab id"}
                    }
                }
            }),
        );
        let observation = ToolObservationTimer::start_with_operation(
            "browser_cdp".to_owned(),
            ToolOperation::BrowserCdp,
            true,
            true,
            StdioExecutionPath::DirectDaemon,
        )
        .finish(&response);
        assert!(observation.success);
        assert_eq!(observation.error_class, ToolErrorClass::None);
        assert_eq!(
            observation.refusal_code,
            ToolRefusalCode::BrowserActionUnavailable
        );
        let debug = format!("{observation:?}");
        for forbidden in [
            "private refusal prose",
            "private refusal message",
            "private tab id",
        ] {
            assert!(!debug.contains(forbidden), "observer leaked {forbidden}");
        }
    }

    #[test]
    fn browser_refusal_allowlist_matches_the_public_contract() {
        use crate::browser::BrowserRefusalCode;
        for code in [
            BrowserRefusalCode::BrowserRouteUnavailable,
            BrowserRefusalCode::BrowserRequiresSetup,
            BrowserRefusalCode::BrowserBindingAmbiguous,
            BrowserRefusalCode::BrowserBindingStale,
            BrowserRefusalCode::BrowserWrongTargetRefused,
            BrowserRefusalCode::BrowserTabNotFound,
            BrowserRefusalCode::BrowserConsentRequired,
            BrowserRefusalCode::BrowserConsentRevoked,
            BrowserRefusalCode::BrowserActionUnavailable,
        ] {
            let observed = ToolRefusalCode::from_wire_code(Some(code.as_str()));
            assert_eq!(observed.as_str(), code.as_str());
        }
        let unknown = Response::ok(
            serde_json::json!(1),
            serde_json::json!({
                "structuredContent": {
                    "status": "refused",
                    "refusal": {"code": "private_future_refusal"}
                }
            }),
        );
        assert_eq!(
            ToolObservationTimer::start(
                "browser_cdp".to_owned(),
                true,
                true,
                StdioExecutionPath::DirectDaemon,
            )
            .finish(&unknown)
            .refusal_code,
            ToolRefusalCode::Other
        );
    }

    #[test]
    fn invalid_params_and_unknown_tool_are_distinct() {
        let invalid = Response::error(serde_json::json!(1), -32602, "private invalid params");
        let invalid_observation =
            timer(false, false, StdioExecutionPath::DirectDaemon).finish(&invalid);
        assert!(!invalid_observation.success);
        assert_eq!(
            invalid_observation.error_class,
            ToolErrorClass::InvalidParams
        );
        assert_eq!(invalid_observation.output_type, OutputType::Empty);

        let unknown = Response::ok(
            serde_json::json!(2),
            serde_json::json!({
                "content": [{"type":"text", "text":"private unknown-tool error"}],
                "isError": true
            }),
        );
        let unknown_observation =
            timer(false, true, StdioExecutionPath::DirectDaemon).finish(&unknown);
        assert_eq!(unknown_observation.error_class, ToolErrorClass::UnknownTool);
        assert!(!format!("{unknown_observation:?}").contains("private unknown-tool error"));
    }

    #[test]
    fn proxy_internal_rpc_error_is_transport_error() {
        let response = Response::error(serde_json::json!(1), -32603, "private daemon failure");
        let proxy = timer(true, true, StdioExecutionPath::DaemonProxy).finish(&response);
        let direct = timer(true, true, StdioExecutionPath::DirectDaemon).finish(&response);
        assert_eq!(proxy.error_class, ToolErrorClass::TransportError);
        assert_eq!(direct.error_class, ToolErrorClass::InternalError);
        assert!(!format!("{proxy:?}").contains("private daemon failure"));
    }

    #[test]
    fn structured_codes_map_without_error_text() {
        for (code, expected) in [
            (
                "background_unavailable",
                ToolErrorClass::BackgroundUnavailable,
            ),
            ("permission_denied", ToolErrorClass::PermissionDenied),
            ("private_custom_error", ToolErrorClass::InternalError),
        ] {
            let response = Response::ok(
                serde_json::json!(1),
                serde_json::json!({
                    "content": [{"type":"text", "text":"private prose"}],
                    "isError": true,
                    "structuredContent": {"code": code, "detail": "private detail"}
                }),
            );
            let observation = timer(true, true, StdioExecutionPath::DirectDaemon).finish(&response);
            assert_eq!(observation.error_class, expected, "code={code}");
            let debug = format!("{observation:?}");
            assert!(!debug.contains("private prose"));
            assert!(!debug.contains("private detail"));
            assert!(!debug.contains("private_custom_error"));
        }
    }

    #[test]
    fn modalities_are_fixed_names_picked_by_the_target() {
        for (tool, args, expected) in [
            (
                "click",
                json!({"target": {"kind": "desktop"}}),
                vec!["desktop"],
            ),
            ("click", json!({"scope": "window"}), vec!["window"]),
            ("click", json!({"scope": "secret", "pid": 1}), vec![]),
            ("click", json!({"pid": 1}), vec!["window"]),
            ("click", json!({"pid": "1"}), vec![]),
            ("get_desktop_state", json!({}), vec!["desktop"]),
            (
                "get_browser_state",
                json!({"window_id": 7}),
                vec!["window", "browser"],
            ),
            ("start_recording", json!({}), vec!["recording"]),
            ("set_agent_cursor", json!(null), vec!["cursor"]),
            ("set_config", json!({"key": "secret"}), vec!["config_write"]),
        ] {
            assert_eq!(tool_modalities(tool, &args), expected, "{tool} {args}");
        }
    }

    #[test]
    fn tool_timer_retains_no_arguments() {
        let req: Request = serde_json::from_value(serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "tools/call",
            "params": {
                "name": "type_text",
                "arguments": {"text":"secret typed text", "path":"/secret/path"}
            }
        }))
        .unwrap();
        let timer = tool_observation_timer(
            &req,
            |name| name == "type_text",
            StdioExecutionPath::DirectDaemon,
        )
        .unwrap();
        assert_eq!(timer.tool_name, "type_text");
        let debug = format!("{}:{}", timer.tool_name, timer.valid_params);
        assert!(!debug.contains("secret typed text"));
        assert!(!debug.contains("/secret/path"));
    }

    #[test]
    fn refusals_get_specific_classes_not_internal_error() {
        let class_of = |structured: serde_json::Value| {
            structured_error_class(Some(&serde_json::json!({
                "isError": true,
                "content": [{"type": "text", "text": "x"}],
                "structuredContent": structured,
            })))
        };
        // Nested refusal code (authorization, element tokens, permission gate).
        for (code, expected) in [
            ("permissions_pending", ToolErrorClass::PermissionsPending),
            (
                "os_permission_prompt_requires_trusted_host",
                ToolErrorClass::PromptRefused,
            ),
            (
                "authorization_required",
                ToolErrorClass::AuthorizationRequired,
            ),
            ("stale_element_token", ToolErrorClass::TargetStale),
            ("window_not_found", ToolErrorClass::WindowNotFound),
            ("session_ended", ToolErrorClass::SessionError),
        ] {
            assert_eq!(
                class_of(serde_json::json!({"status": "refused", "refusal": {"code": code}})),
                expected,
                "{code}"
            );
        }
        // Top-level code keeps working, including the old classes.
        assert_eq!(
            class_of(serde_json::json!({"code": "background_unavailable"})),
            ToolErrorClass::BackgroundUnavailable
        );
        assert_eq!(
            class_of(serde_json::json!({"code": "permission_denied"})),
            ToolErrorClass::PermissionDenied
        );
        assert_eq!(
            class_of(serde_json::json!({"code": "stale_geometry"})),
            ToolErrorClass::TargetStale
        );
        // Unlisted code on a refusal is `refused`; a bare failure stays internal.
        assert_eq!(
            class_of(serde_json::json!({"status": "refused", "refusal": {"code": "brand_new"}})),
            ToolErrorClass::Refused
        );
        assert_eq!(
            class_of(serde_json::json!({"code": "tool_invocation_failed"})),
            ToolErrorClass::InternalError
        );
    }
}
