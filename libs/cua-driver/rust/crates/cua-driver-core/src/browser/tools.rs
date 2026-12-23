// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Prepare a browser, bind a native window and send commands to a verified tab.

use async_trait::async_trait;
use serde_json::{json, Value};
use std::sync::Arc;

use crate::protocol::ToolResult;
use crate::tool::{ProtectedResourceOwnership, Tool, ToolDef, ToolRegistry};
use crate::tool_args::ArgsExt;

use super::cdp_ws::CdpMethodPolicy;
use super::engine::BrowserEngine;
use super::platform::{
    PrepareAction, PrepareProfile, PrepareProfileMode, PrepareRequest, PrepareStrategy,
};
use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use super::session_schema as schema_session;
use super::types::BindingQuality;

/// Register the complete browser surface against one shared engine. Platform
/// crates call this from their `register_all` after constructing the
/// engine with their adapter.
pub fn register_browser_tools(engine: &Arc<BrowserEngine>, registry: &mut ToolRegistry) {
    registry.register(Box::new(GetBrowserStateTool::new(engine.clone())));
    registry.register(Box::new(BrowserPrepareTool::new(engine.clone())));
    registry.register(Box::new(BrowserCdpTool::new(engine.clone())));
}

fn session_of(args: &Value) -> String {
    args.opt_str("session")
        .or_else(|| args.opt_str("_session_id"))
        .unwrap_or_else(|| "default".into())
}

/// Target minting requires an explicit (non-default) session so the
/// capability namespace has a real owner whose end event cleans it up.
fn require_explicit_session(args: &Value) -> Result<String, ToolResult> {
    let sid = session_of(args);
    if sid.is_empty() || sid == "default" {
        return Err(ToolResult::error(
            "Browser targets and tabs are session-scoped capabilities — declare an \
             explicit session (start_session) and pass its id on this call.",
        ));
    }
    Ok(sid)
}

/// `delivery_mode` of a trusted page mutation: `background` (default)
/// refuses trusted input that would activate the browser window on platforms
/// where the trusted route cannot stay in the background; `foreground`
/// accepts that activation. Returns true for `foreground`.
pub(crate) fn parse_delivery_mode(args: &Value) -> Result<bool, String> {
    match args.get("delivery_mode").and_then(Value::as_str) {
        None => Ok(false),
        Some(mode) if mode.eq_ignore_ascii_case("background") => Ok(false),
        Some(mode) if mode.eq_ignore_ascii_case("foreground") => Ok(true),
        Some(other) => Err(format!(
            "delivery_mode must be \"background\" or \"foreground\", got {other:?}"
        )),
    }
}

fn schema_delivery_mode() -> Value {
    json!({
        "type": "string",
        "enum": ["background", "foreground"],
        "default": "background",
        "description": "background (default) refuses trusted input where it would activate the browser window, including Linux Chromium and macOS Chromium configurations whose trusted route cannot stay in the background. foreground accepts that activation, for a browser whose window nobody else is using (for example inside a sandbox)."
    })
}

fn schema_target_id() -> Value {
    json!({
        "type": "string",
        "description": "Opaque browser target id minted by get_browser_state \
            (session-scoped; never a CDP id)."
    })
}

fn schema_tab_id() -> Value {
    json!({
        "type": "string",
        "description": "Opaque tab id from get_browser_state (session-scoped)."
    })
}

pub(crate) async fn browser_resource_ownership(
    engine: &BrowserEngine,
    args: &Value,
) -> ProtectedResourceOwnership {
    let Some(session) = args
        .get("session")
        .and_then(Value::as_str)
        .filter(|session| !session.is_empty())
    else {
        return ProtectedResourceOwnership::UserOwned;
    };
    let runtime_session = crate::tool::current_dispatch_authorization_context()
        .map(|context| context.runtime_session_key(session))
        .unwrap_or_else(|| session.to_owned());
    // Tab commands derive the owner from the binding, never a supplied pid.
    let pid = match args.get("target_id") {
        Some(id) => id
            .as_str()
            .and_then(|id| engine.store.get_target(&runtime_session, id).ok())
            .map(|target| target.pid),
        None => args.get("pid").and_then(Value::as_i64),
    };
    let Some(pid) = pid else {
        return ProtectedResourceOwnership::UserOwned;
    };
    if engine
        .is_driver_owned_pid_for_session(&runtime_session, pid)
        .await
        || engine.is_driver_owned_pid_for_session(session, pid).await
    {
        ProtectedResourceOwnership::DriverOwned
    } else {
        ProtectedResourceOwnership::UserOwned
    }
}

pub(crate) async fn browser_protected_resource_scope(
    engine: &BrowserEngine,
    args: &Value,
) -> Result<Option<Value>, crate::tool::ProtectedResourceScopeError> {
    let session = args
        .get("session")
        .and_then(Value::as_str)
        .filter(|session| !session.is_empty())
        .ok_or_else(|| "the browser operation requires an explicit session".to_owned())?;
    let target_id = args
        .get("target_id")
        .and_then(Value::as_str)
        .filter(|target| !target.is_empty())
        .ok_or_else(|| "the browser operation requires an exact target_id".to_owned())?;
    let tab_id = args
        .get("tab_id")
        .and_then(Value::as_str)
        .filter(|tab| !tab.is_empty())
        .ok_or_else(|| "the browser operation requires an exact tab_id".to_owned())?;
    let runtime_session = crate::tool::current_dispatch_authorization_context()
        .map(|context| context.runtime_session_key(session))
        .unwrap_or_else(|| session.to_owned());
    let (validated, live_origin) = engine
        .attest_protected_tab(&runtime_session, target_id, tab_id)
        .await?;
    let target = validated.record;
    let tab = validated.tab;
    let navigation = (args["method"] == "Page.navigate").then_some(&args["params"]["url"]);
    let requested_origin = if let Some(destination) = navigation {
        let requested = destination
            .as_str()
            .ok_or_else(|| "browser navigation requires a destination URL".to_owned())?;
        if requested.to_ascii_lowercase().starts_with("about:") {
            Some("about:".to_owned())
        } else {
            let parsed = url::Url::parse(requested)
                .map_err(|_| "the destination URL is invalid".to_owned())?;
            Some(parsed.origin().ascii_serialization())
        }
    } else {
        None
    };
    let action_class = if navigation.is_some() {
        "navigation"
    } else {
        "tab_cdp"
    };
    Ok(Some(json!({
        "kind": "authenticated_browser_tab",
        "target_id": target_id,
        "tab_id": tab_id,
        "pid": target.pid,
        "process_fingerprint": target.fingerprint,
        "binding_generation": target.generation,
        "cdp_target_id": tab.cdp_target_id,
        "tab_generation": tab.generation,
        "live_origin": live_origin,
        "requested_origin": requested_origin,
        "action_class": action_class,
    })))
}

fn invalid_browser_state_arguments(detail: impl Into<String>) -> ToolResult {
    let detail = detail.into();
    ToolResult::error(format!("get_browser_state: {detail}")).with_structured(json!({
        "code": "invalid_arguments",
        "tool": "get_browser_state",
        "detail": detail,
    }))
}

fn format_bind_result(target_id: String, record: &super::store::TargetRecord) -> ToolResult {
    use std::fmt::Write as _;

    let tabs: Vec<Value> = record
        .tabs
        .values()
        .map(|t| {
            json!({
                "tab_id": t.tab_id,
                "title": t.title,
                "url": t.url,
                "active": t.active,
            })
        })
        .collect();
    let quality = match record.quality {
        BindingQuality::Exact => "exact",
        BindingQuality::Heuristic => "heuristic",
    };
    let binding_route = if record.cdp_window_id.is_some() {
        "native_cdp_window"
    } else {
        "embedded_single_page"
    };
    let mut text = format!(
        "bound target {target_id} ({quality}) with {} tab(s)",
        tabs.len()
    );
    for tab in record.tabs.values() {
        let active = match tab.active {
            Some(true) => "true",
            Some(false) => "false",
            None => "null",
        };
        let _ = write!(
            text,
            "\ntab_id={} active={active} title={:?}",
            tab.tab_id, tab.title
        );
    }
    ToolResult::text(text).with_structured(json!({
        "status": "ok",
        "mode": "bind",
        "target_id": target_id,
        "binding_quality": quality,
        "binding_route": binding_route,
        "endpoint_transport": record.endpoint_transport,
        "endpoint_access_class": record.endpoint_access_class,
        "mutation_allowed": record.quality == BindingQuality::Exact,
        "native_title": record.native_title,
        "tabs": tabs,
    }))
}

// ── get_browser_state ────────────────────────────────────────────────────────

pub struct GetBrowserStateTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl GetBrowserStateTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "get_browser_state".into(),
            description: "Bind a native browser window by pid and window_id. Returns a session-scoped target_id and tabs with tab_id, title, URL and active state. Use browser_cdp on an exact binding. If setup is required, follow refusal.detail.next_call to browser_prepare and retry.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pid": { "type": "integer", "description": "Native browser process id." },
                    "window_id": { "type": "integer", "description": "Native window id owned by pid." },
                    "refresh_target_id": { "type": "string", "description": "Refresh this exact binding and retain ids for tabs still in the same window." },
                    "session": schema_session(),
                },
                "required": ["pid", "window_id"],
                "additionalProperties": false
            }),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for GetBrowserStateTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        if adapter_id == "private_observation" {
            browser_resource_ownership(&self.engine, args).await
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        if let Some(field) = args.as_object().and_then(|obj| {
            obj.keys().find(|key| {
                !key.starts_with('_')
                    && !matches!(
                        key.as_str(),
                        "pid" | "window_id" | "session" | "refresh_target_id"
                    )
            })
        }) {
            return invalid_browser_state_arguments(format!(
                "unexpected field {field}. Use browser_cdp to inspect a bound tab"
            ));
        }
        let refresh = match args.get("refresh_target_id") {
            None => None,
            Some(Value::String(id)) if !id.trim().is_empty() => Some(id.as_str()),
            _ => {
                return invalid_browser_state_arguments(
                    "refresh_target_id must be a non-empty target id",
                )
            }
        };
        let (pid, window_id) = match (
            args.get("pid").and_then(Value::as_i64),
            args.get("window_id").and_then(Value::as_u64),
        ) {
            (Some(pid), Some(window_id)) => (pid, window_id),
            _ => {
                return invalid_browser_state_arguments(
                    "pass pid and window_id of a native browser window",
                )
            }
        };
        let session = match require_explicit_session(&args) {
            Ok(s) => s,
            Err(e) => return e,
        };

        let transport_session = args.opt_str("_transport_session_id");
        match self
            .engine
            .bind_native(
                &session,
                transport_session.as_deref(),
                pid,
                window_id,
                refresh,
            )
            .await
        {
            Ok((target_id, record)) => format_bind_result(target_id, &record),
            Err(refusal) => refusal.to_tool_result(),
        }
    }
}

// ── browser_prepare ──────────────────────────────────────────────────────────

pub struct BrowserPrepareTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserPrepareTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_prepare".into(),
            description: "Attach the browser tools to a browser. For a page in the user's \
                running Chrome, Edge, Brave or Dia (macOS), call it once with pid, window_id, session and \
                strategy {\"kind\":\"existing_profile\"} when get_browser_state refuses with \
                browser_consent_required or browser_requires_setup; then call \
                get_browser_state again and act with browser_cdp. It attaches, or refuses with nothing changed and says why. \
                Explicitly prepare an owned DevTools endpoint for a browser. \
                pid is required for an existing process or existing-profile attachment, \
                and optional only for allow_launch=true with an isolated profile. Existing \
                endpoints are detected without side effects. Acting setup \
                for an isolated profile follows the runtime permission mode and optional \
                capability manifest. It requires allow_launch=true, launches a separate browser, and never \
                copies, modifies, or terminates the requested user profile. Without pid, only a \
                platform-attested system Chrome/Edge installation (or a root-owned package \
                payload on Linux) is eligible; redirects and user-controlled locations fail closed. Existing-profile \
                attachment is explicit and follows the runtime's immutable permission mode: \
                standard requires an explicit --grant existing-profile launch grant or an \
                embedding authorization host, bounded requires a launch-approved exact resource \
                manifest, and unrestricted requires explicit trusted startup risk acceptance. \
                Ordinary MCP transport approval never proves profile authorization. On proven platforms, an \
                authorized request also permits one bounded exact-window setup: \
                open the recognized browser product's fixed remote-debugging page, toggle \
                its uniquely matched per-instance checkbox, prove the PID-owned loopback \
                endpoint, and close the temporary tab. Every visible effect is reported; \
                ambiguity is refused. Where attaching would bring the browser in front of \
                the user's app (macOS Chrome shows its own remote-debugging prompt in front \
                whenever the driver opens a new browser connection; sessions for the same \
                browser share one approved connection, kept for up to 30 minutes idle and \
                8 hours in total, so later sessions do not prompt again), existing-profile \
                attachment refuses with \
                background_unavailable unless delivery_mode is \"foreground\" (the app that \
                was in front is brought back afterwards) or the browser window is on another \
                Space than the user's, where it attaches in the background while the driver \
                reverts the browser's own brief activations. A driver-owned isolated launch \
                result carries an advisory lifecycle object: the browser process ends with the \
                calling session after idle_expires_in_seconds without session activity, an \
                isolated_named profile persists after the session and an isolated_new profile \
                does not, and explicit end, disconnect, revocation or shutdown end it earlier."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pid": { "type": "integer", "description": "Browser process id to prepare. Required except for a driver-owned isolated_new/isolated_named launch with allow_launch=true." },
                    "window_id": { "type": "integer", "description": "Exact native window approval anchor; required for strategy.kind=existing_profile." },
                    "allow_launch": {
                        "type": "boolean",
                        "description": "Allow a separate driver-owned isolated Chromium process to be launched (default false)."
                    },
                    "profile": {
                        "type": "object",
                        "description": "Driver-owned isolated Chromium profile to launch with allow_launch=true. mode=isolated_new creates a fresh throwaway profile; mode=isolated_named reuses the named driver-owned profile. Never an existing user profile.",
                        "properties": {
                            "mode": { "type": "string", "enum": ["isolated_new", "isolated_named"] },
                            "name": { "type": "string", "description": "Required only for isolated_named; 1-64 path-safe ASCII characters." }
                        },
                        "required": ["mode"],
                        "additionalProperties": false
                    },
                    "strategy": {
                        "type": "object",
                        "description": "Attach to an already-running browser instead of launching one. Pass an object, {\"kind\":\"existing_profile\"}, not a string. kind=existing_profile attaches to the user's running profile at pid/window_id under the runtime's profile authorization.",
                        "properties": {
                            "kind": { "type": "string", "enum": ["existing_profile"] }
                        },
                        "required": ["kind"],
                        "additionalProperties": false
                    },
                    "delivery_mode": {
                        "type": "string",
                        "enum": ["background", "foreground"],
                        "default": "background",
                        "description": "Existing-profile attachment only. background (default) attaches in the background when the browser window is on another Space than the user's, and otherwise refuses with background_unavailable, before any visible effect, where attaching would bring the browser in front of the user's app. foreground accepts that, for a screen nobody else is using or when the user agreed; the app that was in front is brought back afterwards."
                    },
                    "session": schema_session(),
                },
                // Keep the top-level input schema a plain object. Bedrock rejects
                // anyOf/oneOf/allOf at this level, so the conditional pid/profile
                // contract is described above and enforced by invoke instead.
                "required": [],
                "additionalProperties": true
            }),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for BrowserPrepareTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let session = match require_explicit_session(&args) {
            Ok(session) => session,
            Err(error) => return error,
        };
        let profile = match args.get("profile") {
            None | Some(Value::Null) => None,
            Some(value) => match serde_json::from_value::<PrepareProfile>(value.clone()) {
                Ok(profile) => Some(profile),
                Err(error) => {
                    return ToolResult::error(format!("invalid browser profile request: {error}"))
                }
            },
        };
        let strategy = match args.get("strategy") {
            None | Some(Value::Null) => None,
            Some(value) => match serde_json::from_value::<PrepareStrategy>(value.clone()) {
                Ok(strategy) => Some(strategy),
                Err(error) => {
                    return ToolResult::error(format!(
                        "invalid browser preparation strategy ({error}). Pass an object: \
                         \"strategy\": {{\"kind\": \"existing_profile\"}}, with pid and \
                         window_id from list_windows."
                    ))
                }
            },
        };
        let allow_launch = args.opt_bool("allow_launch").unwrap_or(false);
        let foreground = match parse_delivery_mode(&args) {
            Ok(foreground) => foreground,
            Err(error) => return ToolResult::error(error),
        };
        let pid = match args.get("pid") {
            None => None,
            Some(_) => match args.require_i64("pid") {
                Ok(pid) => Some(pid),
                Err(error) => return error,
            },
        };
        let pid_optional = strategy.is_none() && profile.is_some() && allow_launch;
        if pid.is_none() && !pid_optional {
            return match args.require_i64("pid") {
                Ok(_) => unreachable!("pid was already parsed"),
                Err(error) => error,
            };
        }
        let profile_mode = profile.as_ref().map(|profile| profile.mode);
        let transport_session = args.opt_str("_transport_session_id");
        let owner_transport = transport_session
            .clone()
            .filter(|owner| !owner.is_empty())
            .unwrap_or_else(|| session.clone());
        let request = PrepareRequest {
            pid,
            window_id: args.opt_u64("window_id"),
            session: session.clone(),
            transport_session,
            strategy,
            profile,
            allow_launch,
            foreground,
        };
        match self.engine.prepare_browser(request).await {
            Ok(outcome) => {
                let prepared = outcome.endpoint.is_some();
                let lifecycle = profile_mode
                    .filter(|_| outcome.action == PrepareAction::LaunchedIsolatedBrowser)
                    .and_then(|mode| isolated_session_lifecycle(&session, &owner_transport, mode));
                let text = format!(
                    "browser_prepare: {} — {}",
                    if prepared {
                        "endpoint available"
                    } else {
                        "no endpoint"
                    },
                    outcome.message
                );
                let mut structured = json!({
                    "status": "ok",
                    "prepared": prepared,
                    "action": outcome.action,
                    "message": outcome.message,
                    // The ws_url itself stays internal; expose only proof metadata.
                    "endpoint_ownership": outcome.endpoint.map(|e| e.ownership),
                    "prepared_pid": outcome.prepared_pid,
                    "side_effects": outcome.side_effects,
                    "attachment": outcome.attachment,
                });
                if let Some(lifecycle) = lifecycle {
                    structured["lifecycle"] = lifecycle;
                }
                ToolResult::text(text).with_structured(structured)
            }
            Err(refusal) if refusal.code == BrowserRefusalCode::BackgroundUnavailable => {
                let reason = refusal
                    .detail
                    .as_ref()
                    .and_then(|detail| detail.get("limitation"))
                    .and_then(Value::as_str)
                    .unwrap_or("attaching would bring the browser to the front")
                    .to_owned();
                crate::delivery::background_unavailable_result_with_suggestion(
                    format!("browser_prepare refused: {}", refusal.message),
                    refusal.code.as_str(),
                    reason,
                    json!({
                        "status": "refused",
                        "refusal": refusal,
                    }),
                    BROWSER_PREPARE_BACKGROUND_SUGGESTION,
                )
            }
            Err(refusal) => refusal.to_tool_result(),
        }
    }
}

/// `browser_prepare` is optional: the page's accessibility tree is a working
/// background route, so the refusal leads with it.
const BROWSER_PREPARE_BACKGROUND_SUGGESTION: &str = "Not blocked: use get_window_state on this window and act through the accessibility tree (set_value, click by element token). If the first read shows only browser chrome and no AXWebArea, read the window again after a moment. Use delivery_mode:\"foreground\" only if that fails and nobody is using the screen.";

fn isolated_session_lifecycle(
    session: &str,
    owner_transport: &str,
    mode: PrepareProfileMode,
) -> Option<Value> {
    isolated_session_lifecycle_with_default_ttl(
        session,
        owner_transport,
        mode,
        crate::session::default_session_idle_ttl(),
    )
}

fn isolated_session_lifecycle_with_default_ttl(
    session: &str,
    owner_transport: &str,
    mode: PrepareProfileMode,
    default_ttl: std::time::Duration,
) -> Option<Value> {
    let snapshot = crate::session::session_snapshot(session, owner_transport, default_ttl)
        .filter(|snapshot| !snapshot.ending)?;
    Some(json!({
        "owner": "session",
        "idle_expires_in_seconds": snapshot.idle_ttl.as_secs(),
        "process_ends_with_session": true,
        "profile_persists_after_session": mode == PrepareProfileMode::IsolatedNamed,
    }))
}

// ── browser_cdp ──────────────────────────────────────────────────────────────

pub struct BrowserCdpTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserCdpTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_cdp".into(),
            description: "Send one policy-filtered Chrome DevTools Protocol command to an \
                exactly bound tab. Page.navigate accepts HTTP, HTTPS or about:blank. \
                Runtime.evaluate executes JavaScript with the page's privileges."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "method": { "type": "string", "description": "CDP method name (e.g. Page.navigate, Runtime.evaluate)." },
                    "params": { "type": "object", "description": "Parameters for this tab command.", "additionalProperties": true },
                    "session": schema_session(),
                    "delivery_mode": schema_delivery_mode(),
                },
                "required": ["target_id", "tab_id", "method"],
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        };
        Self { def, engine }
    }
}

fn validate_tab_command(method: &str, params: &Value) -> Result<(), String> {
    if !CdpMethodPolicy::allows_tab_command(method) {
        return Err(format!(
            "CDP policy blocked {method:?}. Use a supported tab command such as \
             Page.navigate, Runtime.evaluate, DOM.querySelector or Input.dispatchMouseEvent."
        ));
    }
    if !params.is_object() {
        return Err(format!("{method} requires a params object"));
    }
    // Keep captures within the tab viewport. Chrome otherwise permits
    // arbitrarily large off-screen rasters through clip and scale.
    if method == "Page.captureScreenshot"
        && (params.get("clip").is_some()
            || params
                .get("captureBeyondViewport")
                .is_some_and(|v| v != false)
            || params.get("fromSurface").is_some_and(|v| v != true))
    {
        return Err("Page.captureScreenshot only supports the visible tab viewport".into());
    }
    if method == "Page.reload" && params.get("scriptToEvaluateOnLoad").is_some() {
        return Err(
            "Page.reload does not admit a script on load. Use Runtime.evaluate separately.".into(),
        );
    }
    if method == "Page.navigate" {
        let raw = params["url"]
            .as_str()
            .ok_or("Page.navigate requires params.url")?;
        let valid = raw == "about:blank"
            || raw.split_once("://").is_some_and(|(scheme, _)| {
                (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
                    && url::Url::parse(raw).is_ok_and(|url| url.has_host())
            });
        if !valid {
            return Err(
                "Page.navigate requires an absolute http:// or https:// URL or about:blank".into(),
            );
        }
    }
    Ok(())
}

// Only a parse failure is safe to retry. A page can throw a lookalike
// SyntaxError after performing an action, in which case Chrome reports a stack.
fn eval_parse_error(method: &str, details: &Value) -> Option<&'static str> {
    if method != "Runtime.evaluate" || details.get("stackTrace").is_some() {
        return None;
    }
    match details["exception"]["description"].as_str()? {
        "SyntaxError: Illegal return statement" => Some("illegal_return"),
        "SyntaxError: await is only valid in async functions and the top level bodies of modules" => {
            Some("top_level_await")
        }
        _ => None,
    }
}

fn cdp_failure(method: &str, result: &Value) -> Option<String> {
    if method == "Page.navigate" {
        if result["isDownload"] == true {
            return Some("Page.navigate returned a download instead of a page".into());
        }
        if let Some(error) = result["errorText"].as_str().filter(|s| !s.is_empty()) {
            return Some(format!("Page.navigate failed: {error}"));
        }
    }
    let details = result.get("exceptionDetails")?;
    let reason = details["exception"]["description"]
        .as_str()
        .or_else(|| details["exception"]["value"].as_str())
        .or_else(|| details["text"].as_str())
        .unwrap_or("JavaScript exception")
        .lines()
        .next()
        .unwrap_or_default();
    let location = details["lineNumber"]
        .as_u64()
        .map_or(String::new(), |line| {
            format!(" at line {}", line.saturating_add(1))
        });
    Some(format!(
        "{method} threw{location}: {}",
        reason.chars().take(500).collect::<String>()
    ))
}

#[async_trait]
impl Tool for BrowserCdpTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        if adapter_id == "browser_bound_input" {
            browser_resource_ownership(&self.engine, args).await
        } else {
            ProtectedResourceOwnership::UserOwned
        }
    }

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, crate::tool::ProtectedResourceScopeError> {
        if adapter_id == "browser_bound_input" {
            browser_protected_resource_scope(&self.engine, args).await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id, method) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("method"),
        ) {
            (Ok(t), Ok(tab), Ok(m)) => (t, tab, m),
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return e,
        };
        let session = match require_explicit_session(&args) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let params = args.get("params").cloned().unwrap_or_else(|| json!({}));
        if let Err(reason) = validate_tab_command(&method, &params) {
            return ToolResult::error(reason);
        }
        let foreground = match parse_delivery_mode(&args) {
            Ok(foreground) => foreground,
            Err(error) => return ToolResult::error(error),
        };
        let _mutation = match self
            .engine
            .lock_mutation(&session, &target_id, &tab_id)
            .await
        {
            Ok(guard) => guard,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let validated = match self
            .engine
            .validate_tab(&session, &target_id, &tab_id)
            .await
        {
            Ok(v) => v,
            Err(refusal) => return refusal.to_tool_result(),
        };
        if !foreground
            && (method == "Page.bringToFront"
                || (method.starts_with("Input.")
                    && validated.record.cdp_window_id.is_some()
                    && self
                        .engine
                        .platform
                        .standalone_trusted_input_background_limitation()
                        .is_some()))
        {
            return BrowserRefusal::new(BrowserRefusalCode::BackgroundUnavailable,
                format!("{method} may activate the browser. Foreground delivery requires host approval."))
                .to_tool_result();
        }
        let conn = &validated.conn;
        let target = &validated.tab.cdp_target_id;
        let state = conn.browser_state();
        let handling = method == "Page.handleJavaScriptDialog";
        if !handling && conn.dialog_state(target).is_none() {
            state.enable(conn, target).await;
        }
        let before = state.settled(target, None).await;
        let dialog = conn.dialog_state(target);
        let blocked = |dialog: &super::cdp_ws::CdpDialogState| {
            let hint = if dialog.detached {
                "Close it in the browser."
            } else {
                "Use Page.handleJavaScriptDialog with accept:true or false."
            };
            BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!("A {} dialog is blocking this tab. {hint}", dialog.kind),
            )
            .with_detail(json!({"dialog":dialog_block(dialog)}))
            .to_tool_result()
        };
        let cdp_session = match &dialog {
            Some(open) if !handling || open.detached => return blocked(open),
            Some(open) => &open.session_id,
            None if handling => {
                return ToolResult::error("Page.handleJavaScriptDialog: no open dialog on this tab")
            }
            None => &validated.cdp_session,
        };
        let full_tree = method == "Accessibility.getFullAXTree" && params == json!({});
        let result = if handling {
            conn.call(Some(cdp_session), &method, params).await
        } else {
            // Page code and input can open a modal before Chrome replies.
            // Preserve the exact dialog session so a later step can resolve it.
            match conn
                .call_until_dialog(target, cdp_session, &method, params)
                .await
            {
                Ok(result) => result,
                Err(open) => return blocked(&open),
            }
        };
        let interrupted = result
            .as_ref()
            .is_err_and(|e| e.is::<super::cdp_ws::ContextGone>());
        if result.is_ok() {
            if let Some(open) = dialog {
                conn.clear_dialog_state(target, open.generation);
            }
        }
        // The event stream, not the spelling of a command, determines
        // whether it replaced a document (including eval and trusted input).
        let after = state
            .settled(target, if interrupted { before } else { None })
            .await;
        let navigated = matches!((before, after), (Some(a), Some(b)) if b > a);
        let result = match result {
            Ok(result) => result,
            Err(_) if interrupted && navigated => {
                return ToolResult::text("ok").with_structured(json!({
                    "status":"ok", "nav_epoch":after, "interrupted_by_navigation":true
                }));
            }
            Err(error) => return ToolResult::error(error.to_string()),
        };
        if let Some(error) = cdp_failure(&method, &result) {
            if let Some(code) = eval_parse_error(&method, &result["exceptionDetails"]) {
                return ToolResult::error(error).with_structured(json!({"code":code}));
            }
            return ToolResult::error(error);
        }
        let mut receipt = json!({"status":"ok", "nav_epoch":after});
        if full_tree
            && result["nodes"].as_array().is_some_and(|nodes| {
                nodes.iter().any(|n| n["role"]["value"] == "Iframe")
                    && !nodes
                        .iter()
                        .any(|n| n["name"]["value"].as_str().is_some_and(|v| !v.is_empty()))
            })
        {
            if let Some(viewer) = self.engine.pdf_viewer_tree(&validated).await {
                receipt["pdf_viewer"] = viewer;
            }
        }
        // Keep the raw response intact even when a PDF viewer was found.
        receipt["result"] = result;
        ToolResult::text("ok").with_structured(receipt)
    }
}

fn dialog_block(dialog: &super::cdp_ws::CdpDialogState) -> Value {
    json!({
        "present": true,
        "kind": dialog.kind,
        "dialog_id": format!("dialog-{}", dialog.generation),
        "resolvable": !dialog.detached,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::browser::platform::{
        BrowserPlatform, PrepareAction, PrepareOutcome, PrepareRequest,
    };
    use crate::browser::types::{
        BrowserClassification, BrowserEngineFamily, BrowserProduct, NativeWindowInfo,
        OwnedEndpoint, ProcessFingerprint,
    };
    use crate::protocol::Content;

    /// Minimal adapter: pid 1 is a CDP-capable browser with no endpoint
    /// (setup required); pid 2 is not a browser; pid 3 is Safari-like
    /// (browser, no CDP). Prepare requires consent.
    #[derive(Default)]
    struct MockPlatform {
        devtools: Option<std::net::TcpListener>,
        launch_delay: std::time::Duration,
        /// Start time reported for every pid; a change stands for pid reuse.
        start_time: std::sync::atomic::AtomicU64,
        /// What the isolated-launch tests observe and control.
        launches: Arc<LaunchSignals>,
    }

    /// Isolated launches the mock performed, and a stand-in for an OS
    /// security prompt (a macOS keychain prompt) on screen.
    #[derive(Default)]
    struct LaunchSignals {
        spawned: std::sync::atomic::AtomicUsize,
        prompt_open: std::sync::atomic::AtomicBool,
        /// Each launched browser raises a prompt, as a Chromium that reads
        /// its keychain secret does.
        prompt_on_launch: std::sync::atomic::AtomicBool,
        /// What `managed_extension_policy` reports for every executable.
        managed_extension_policy: std::sync::Mutex<Option<String>>,
        /// The arguments of each isolated browser command core built.
        launched_args: std::sync::Mutex<Vec<Vec<String>>>,
        /// Optional foreground simulation for isolated launch tests.
        #[cfg(unix)]
        focus: std::sync::Mutex<Option<MockLaunchFocus>>,
    }

    #[cfg(unix)]
    #[derive(Clone, Default)]
    struct MockLaunchFocus {
        /// Frontmost PID returned by `frontmost_app_pid` before and after launch.
        frontmost: Option<i64>,
        /// If `true`, `spawn_isolated_browser` switches `frontmost` to the spawned child PID.
        steal_on_spawn: bool,
        /// If `Some(pid)`, `spawn_isolated_browser` switches `frontmost` to this third app
        /// (after `steal_on_spawn` when both are set).
        switch_to_third_app: Option<i64>,
        /// Value returned by `watch_browser_foreground`'s `finish()`.
        watch_saw_activation: bool,
        /// Value returned by `IsolatedBrowserProcess::finish_launch_foreground()`.
        guard_report: crate::browser::IsolatedLaunchForeground,
        /// Value returned by `restore_frontmost_app`.
        restore_succeeds: bool,
        /// Recorded `(previous_pid, browser_pid)` restore calls.
        restores: Vec<(i64, i64)>,
        /// Recorded `runtime_pid` passed to `finish_launch_foreground`.
        finished_runtime_pids: Vec<Option<i64>>,
    }

    #[cfg(unix)]
    struct MockForegroundWatch(bool);

    #[cfg(unix)]
    impl crate::browser::BrowserForegroundWatch for MockForegroundWatch {
        fn finish(self: Box<Self>) -> bool {
            self.0
        }
    }

    #[cfg(unix)]
    struct ObservedMockChild {
        inner: std::process::Child,
        launches: Arc<LaunchSignals>,
    }

    #[cfg(unix)]
    impl crate::browser::IsolatedBrowserProcess for ObservedMockChild {
        fn id(&self) -> u32 {
            self.inner.id()
        }

        fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
            self.inner.try_wait()
        }

        fn kill(&mut self) -> std::io::Result<()> {
            self.inner.kill()
        }

        fn wait(&mut self) -> std::io::Result<std::process::ExitStatus> {
            self.inner.wait()
        }

        fn finish_launch_foreground(
            &mut self,
            runtime_pid: Option<i64>,
        ) -> crate::browser::IsolatedLaunchForeground {
            let mut guard = self.launches.focus.lock().unwrap();
            let Some(focus) = guard.as_mut() else {
                return crate::browser::IsolatedLaunchForeground::default();
            };
            focus.finished_runtime_pids.push(runtime_pid);
            focus.guard_report
        }
    }

    impl MockPlatform {
        fn devtools_endpoint(&self, pid: i64) -> Option<OwnedEndpoint> {
            use crate::browser::types::{
                EndpointOwnershipMethod, EndpointOwnershipProof, EndpointTransport,
            };
            let port = self.devtools.as_ref()?.local_addr().unwrap().port();
            Some(OwnedEndpoint {
                ws_url: format!("ws://127.0.0.1:{port}/devtools/browser/mock"),
                http_port: Some(port),
                transport: EndpointTransport::DevToolsActivePort,
                ownership: EndpointOwnershipProof {
                    method: EndpointOwnershipMethod::DevtoolsActivePortsFile,
                    owner_pid: pid,
                    listener_pid: None,
                    detail: None,
                },
            })
        }
    }

    #[async_trait]
    impl BrowserPlatform for MockPlatform {
        async fn classify_browser(
            &self,
            pid: i64,
        ) -> Result<BrowserClassification, BrowserRefusal> {
            Ok(match pid {
                1 => BrowserClassification {
                    is_browser: true,
                    engine: BrowserEngineFamily::Chromium,
                    product_kind: BrowserProduct::GoogleChrome,
                    product: Some("MockChrome".into()),
                    channel: Some("stable".into()),
                    process_role: crate::browser::types::BrowserProcessRole::StandaloneConsumer,
                    supports_cdp: true,
                },
                3 => BrowserClassification {
                    is_browser: true,
                    engine: BrowserEngineFamily::Webkit,
                    product_kind: BrowserProduct::Safari,
                    product: Some("MockSafari".into()),
                    channel: None,
                    process_role: crate::browser::types::BrowserProcessRole::StandaloneConsumer,
                    supports_cdp: false,
                },
                4 => BrowserClassification {
                    is_browser: true,
                    engine: BrowserEngineFamily::Gecko,
                    product_kind: BrowserProduct::Firefox,
                    product: Some("MockFirefox".into()),
                    channel: None,
                    process_role: crate::browser::types::BrowserProcessRole::StandaloneConsumer,
                    supports_cdp: false,
                },
                5 => BrowserClassification {
                    is_browser: true,
                    engine: BrowserEngineFamily::Chromium,
                    product_kind: BrowserProduct::Electron,
                    product: Some("Obsidian".into()),
                    channel: None,
                    process_role: crate::browser::types::BrowserProcessRole::EmbeddedApplication,
                    supports_cdp: true,
                },
                _ => BrowserClassification {
                    is_browser: false,
                    engine: BrowserEngineFamily::Unknown,
                    product_kind: BrowserProduct::Other,
                    product: None,
                    channel: None,
                    process_role: crate::browser::types::BrowserProcessRole::Unknown,
                    supports_cdp: false,
                },
            })
        }

        async fn native_window(
            &self,
            pid: i64,
            window_id: u64,
        ) -> Result<NativeWindowInfo, BrowserRefusal> {
            assert!(
                !matches!(pid, 3 | 4),
                "unsupported browser engines must refuse before native-window probing"
            );
            use crate::browser::types::{
                NativeOwnershipMethod, NativeOwnershipProof, NativeTitleShape, Rect,
            };
            Ok(NativeWindowInfo {
                pid,
                window_id,
                title: "Mock - Chrome".into(),
                bounds: Rect::new(0.0, 0.0, 800.0, 600.0),
                geometry_exact: true,
                ownership: NativeOwnershipProof {
                    method: NativeOwnershipMethod::WindowServerOwner,
                    owner_pid: pid,
                    detail: None,
                },
                title_shape: NativeTitleShape::Full,
            })
        }

        async fn is_only_exact_native_window(
            &self,
            _pid: i64,
            _window_id: u64,
        ) -> Result<Option<bool>, BrowserRefusal> {
            Ok(Some(true))
        }

        async fn discover_owned_endpoint(
            &self,
            pid: i64,
        ) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
            Ok(self.devtools_endpoint(pid))
        }

        async fn process_fingerprint(
            &self,
            pid: i64,
        ) -> Result<ProcessFingerprint, BrowserRefusal> {
            Ok(ProcessFingerprint {
                pid,
                start_time: Some(1 + self.start_time.load(std::sync::atomic::Ordering::SeqCst)),
                executable: None,
            })
        }

        async fn prepare_endpoint(
            &self,
            request: PrepareRequest,
        ) -> Result<PrepareOutcome, BrowserRefusal> {
            let pid = request.pid.expect("prepare_endpoint receives a pid");
            let endpoint = self.devtools_endpoint(pid).ok_or_else(|| {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRequiresSetup,
                    "mock endpoint needs acting setup",
                )
            })?;
            Ok(PrepareOutcome {
                action: PrepareAction::AlreadyPrepared,
                endpoint: Some(endpoint),
                message: "mock endpoint already exists".into(),
                prepared_pid: Some(pid),
                side_effects: Default::default(),
                attachment: None,
            })
        }

        fn isolated_browser_executable(&self) -> Result<String, BrowserRefusal> {
            match self.devtools {
                Some(_) => Ok("sleep".into()),
                None => Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    "mock has no isolated browser executable",
                )),
            }
        }

        fn security_prompt_open(&self) -> bool {
            self.launches
                .prompt_open
                .load(std::sync::atomic::Ordering::SeqCst)
        }

        fn managed_extension_policy(&self, _executable: &str) -> Option<String> {
            self.launches
                .managed_extension_policy
                .lock()
                .unwrap()
                .clone()
        }

        fn spawn_isolated_browser(
            &self,
            command: std::process::Command,
            profile: &std::path::Path,
        ) -> Result<Box<dyn crate::browser::platform::IsolatedBrowserProcess>, BrowserRefusal>
        {
            use std::sync::atomic::Ordering;
            self.launches.spawned.fetch_add(1, Ordering::SeqCst);
            self.launches.launched_args.lock().unwrap().push(
                command
                    .get_args()
                    .map(|arg| arg.to_string_lossy().into_owned())
                    .collect(),
            );
            if self.launches.prompt_on_launch.load(Ordering::SeqCst) {
                self.launches.prompt_open.store(true, Ordering::SeqCst);
            }
            std::thread::sleep(self.launch_delay);
            let port = self.devtools.as_ref().unwrap().local_addr().unwrap().port();
            std::fs::write(
                profile.join("DevToolsActivePort"),
                format!("{port}\n/devtools/browser/mock\n"),
            )
            .unwrap();
            let mut stand_in = std::process::Command::new("sleep");
            stand_in.arg("30");
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut stand_in, 0);
            let child = stand_in.spawn().unwrap();
            #[cfg(unix)]
            {
                let child_pid = i64::from(child.id());
                if let Some(focus) = self.launches.focus.lock().unwrap().as_mut() {
                    if focus.steal_on_spawn {
                        focus.frontmost = Some(child_pid);
                    }
                    if let Some(third) = focus.switch_to_third_app {
                        focus.frontmost = Some(third);
                    }
                }
                Ok(Box::new(ObservedMockChild {
                    inner: child,
                    launches: Arc::clone(&self.launches),
                }))
            }
            #[cfg(not(unix))]
            Ok(Box::new(child))
        }

        #[cfg(unix)]
        fn frontmost_app_pid(&self) -> Option<i64> {
            self.launches
                .focus
                .lock()
                .unwrap()
                .as_ref()
                .and_then(|focus| focus.frontmost)
        }

        #[cfg(unix)]
        fn watch_browser_foreground(
            &self,
            _browser_pid: i64,
        ) -> Option<Box<dyn crate::browser::BrowserForegroundWatch>> {
            let saw = self
                .launches
                .focus
                .lock()
                .unwrap()
                .as_ref()?
                .watch_saw_activation;
            Some(Box::new(MockForegroundWatch(saw)))
        }

        #[cfg(unix)]
        fn restore_frontmost_app(&self, previous_pid: i64, browser_pid: i64) -> bool {
            let mut guard = self.launches.focus.lock().unwrap();
            let Some(focus) = guard.as_mut() else {
                return false;
            };
            focus.restores.push((previous_pid, browser_pid));
            if focus.restore_succeeds {
                focus.frontmost = Some(previous_pid);
                true
            } else {
                false
            }
        }
    }

    fn engine() -> Arc<BrowserEngine> {
        BrowserEngine::new(Arc::new(MockPlatform::default()))
    }

    /// Browser tools never take the desktop lane, so no call can hold it
    /// while it waits for a browser mutation gate. The exemption is the
    /// contract's, not an adapter attestation, so it holds for every
    /// argument shape.
    #[test]
    fn no_registered_browser_tool_takes_the_desktop_lane() {
        let mut registry = ToolRegistry::new();
        register_browser_tools(&engine(), &mut registry);
        let names: Vec<String> = registry.tool_names().map(str::to_owned).collect();
        assert_eq!(names.len(), 3);
        for name in ["browser_prepare", "get_browser_state", "browser_cdp"] {
            assert!(names.iter().any(|n| n == name), "{name}");
        }
        for name in &names {
            let tool = registry.registered_tool(name).unwrap();
            for args in [
                json!({}),
                json!({"pid": 10, "window_id": 20}),
                json!({"pid": 10, "window_id": 20, "scope": "desktop"}),
                json!({"pid": 10, "delivery_mode": "foreground"}),
            ] {
                let independent = tool.has_independent_input_lane(&args);
                assert!(!independent, "{name} {args}");
                assert!(
                    !crate::tool::requires_desktop_coordination(name, &args, independent),
                    "{name} {args}"
                );
            }
        }
    }

    #[cfg(unix)]
    fn launching_engine() -> Arc<BrowserEngine> {
        slow_launching_engine(std::time::Duration::ZERO)
    }

    #[cfg(unix)]
    fn slow_launching_engine(launch_delay: std::time::Duration) -> Arc<BrowserEngine> {
        observed_launching_engine(launch_delay, Arc::default())
    }

    #[cfg(unix)]
    fn observed_launching_engine(
        launch_delay: std::time::Duration,
        launches: Arc<LaunchSignals>,
    ) -> Arc<BrowserEngine> {
        static PROFILE_ROOT: std::sync::Once = std::sync::Once::new();
        PROFILE_ROOT.call_once(|| {
            std::env::set_var(
                "CUA_DRIVER_BROWSER_PROFILE_ROOT",
                std::env::temp_dir().join("cua-browser-tools-profiles"),
            )
        });
        BrowserEngine::new(Arc::new(MockPlatform {
            devtools: Some(std::net::TcpListener::bind("127.0.0.1:0").unwrap()),
            launch_delay,
            launches,
            ..MockPlatform::default()
        }))
    }

    #[cfg(unix)]
    fn start_lifecycle_session(idle_ttl: Option<std::time::Duration>) -> (String, String) {
        use crate::session::{SessionClientKind, SessionTransport};
        let session = format!("browser-lifecycle-{}", uuid::Uuid::new_v4());
        let owner = format!("browser-lifecycle-owner-{}", uuid::Uuid::new_v4());
        match idle_ttl {
            Some(ttl) => crate::session::activate_session_with_ttl(
                &session,
                None,
                &owner,
                false,
                SessionTransport::McpStdio,
                SessionClientKind::Mcp,
                ttl,
            ),
            None => crate::session::activate_session(
                &session,
                None,
                &owner,
                false,
                SessionTransport::McpStdio,
                SessionClientKind::Mcp,
            ),
        }
        .unwrap();
        (session, owner)
    }

    #[cfg(unix)]
    async fn prepare_isolated(
        engine: &Arc<BrowserEngine>,
        session: &str,
        owner: &str,
        profile: Value,
    ) -> Value {
        let result = BrowserPrepareTool::new(engine.clone())
            .invoke(json!({
                "allow_launch": true,
                "profile": profile,
                "session": session,
                "_transport_session_id": owner
            }))
            .await;
        let structured = structured(&result).clone();
        assert_eq!(
            structured["action"], "launched_isolated_browser",
            "{structured}"
        );
        structured
    }

    fn structured(result: &ToolResult) -> &Value {
        result
            .structured_content
            .as_ref()
            .expect("structured content")
    }

    #[test]
    fn tool_annotations_and_schemas() {
        let e = engine();
        let state = GetBrowserStateTool::new(e.clone());
        assert!(
            state.def().read_only,
            "get_browser_state must be strictly read-only"
        );
        assert!(state.def().idempotent);
        assert_eq!(
            state.def().input_schema["required"],
            json!(["pid", "window_id"])
        );
        assert_eq!(state.def().input_schema["additionalProperties"], false);
        assert_eq!(
            state.def().input_schema["properties"]
                .as_object()
                .unwrap()
                .len(),
            4
        );

        let prepare = BrowserPrepareTool::new(e.clone());
        assert!(prepare.def().destructive);
        assert!(!prepare.def().idempotent);
        let prepare_properties = prepare.def().input_schema["properties"]
            .as_object()
            .expect("browser_prepare properties");
        assert!(!prepare_properties.contains_key("consent"));
        assert!(!prepare_properties.contains_key("allow_restart"));

        let cdp = BrowserCdpTool::new(e);
        for tool in [prepare.def(), cdp.def()] {
            assert!(tool.open_world);
            assert!(!tool.read_only);
            assert!(!tool.idempotent);
        }
        assert_eq!(
            cdp.def().input_schema["required"],
            json!(["target_id", "tab_id", "method"])
        );
    }

    #[tokio::test]
    async fn bind_requires_an_explicit_session() {
        let e = engine();
        let tool = GetBrowserStateTool::new(e);
        for args in [
            json!({ "pid": 1, "window_id": 7 }),
            json!({ "pid": 1, "window_id": 7, "_session_id": "default" }),
        ] {
            let result = tool.invoke(args).await;
            assert_eq!(result.is_error, Some(true));
        }
    }

    #[tokio::test]
    async fn bind_requires_a_complete_native_anchor_and_valid_refresh() {
        let tool = GetBrowserStateTool::new(engine());
        for args in [
            json!({"pid": 1}),
            json!({"window_id": 7}),
            json!({"pid": 1, "window_id": 7, "refresh_target_id": ""}),
            json!({"pid": 1, "window_id": 7, "tab_id": "tab-other"}),
            json!({"pid": 1, "window_id": 7, "session": "s", "snapshot_format": "unsupported"}),
            json!({"pid": 1, "window_id": 7, "session": "s", "include_screenshot": true}),
            json!({"target_id": "bt-other", "tab_id": "tab-other"}),
        ] {
            let result = tool.invoke(args).await;
            assert_eq!(result.is_error, Some(true));
            assert_eq!(structured(&result)["code"], "invalid_arguments");
        }
    }

    #[tokio::test]
    async fn public_session_field_is_the_primary_capability_namespace() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 2, "window_id": 7, "session": "public-run" }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_route_unavailable"
        );
        assert_ne!(
            result.is_error,
            Some(true),
            "public session must pass capability-namespace validation"
        );
    }

    #[tokio::test]
    async fn non_browser_pid_refuses_route_unavailable() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 2, "window_id": 7, "_session_id": "run-1" }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_route_unavailable"
        );
    }

    #[tokio::test]
    async fn cdp_less_browser_refuses_route_unavailable() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 3, "window_id": 7, "_session_id": "run-1" }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_route_unavailable"
        );
        assert_eq!(
            structured(&result)["refusal"]["detail"]["engine_family"],
            "webkit"
        );
        assert_eq!(
            structured(&result)["refusal"]["detail"]["product"],
            "safari"
        );
        assert_eq!(
            structured(&result)["refusal"]["detail"]["limitation"],
            "no_attachable_runtime_endpoint"
        );
    }

    #[tokio::test]
    async fn firefox_refusal_names_the_required_protocol_without_probing_the_window() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 4, "window_id": 7, "_session_id": "run-1" }))
            .await;
        let refusal = &structured(&result)["refusal"];
        assert_eq!(refusal["code"], "browser_route_unavailable");
        assert_eq!(refusal["detail"]["engine_family"], "gecko");
        assert_eq!(refusal["detail"]["product"], "firefox");
        assert_eq!(refusal["detail"]["required_protocol"], "webdriver_bidi");
        assert_eq!(
            refusal["detail"]["limitation"],
            "remote_agent_requires_launch_time_enablement"
        );
    }

    #[tokio::test]
    async fn electron_app_without_endpoint_names_the_isolated_launch() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 5, "window_id": 7, "_session_id": "run-1" }))
            .await;
        let refusal = &structured(&result)["refusal"];
        assert_eq!(refusal["code"], "browser_requires_setup");
        assert_eq!(
            refusal["detail"]["reason"],
            "embedded_application_endpoint_closed"
        );
        assert!(refusal["message"]
            .as_str()
            .unwrap()
            .contains("--remote-debugging-port"));
        assert_eq!(
            refusal["detail"]["next_call"],
            json!({
                "tool": "browser_prepare",
                "arguments": {
                    "pid": 5,
                    "session": "run-1",
                    "allow_launch": true,
                    "profile": { "mode": "isolated_new" },
                },
            })
        );
    }

    #[tokio::test]
    async fn standalone_consumer_refuses_existing_profile_approval_without_preparing() {
        let tool = GetBrowserStateTool::new(engine());
        let result = tool
            .invoke(json!({ "pid": 1, "window_id": 7, "_session_id": "run-1" }))
            .await;
        let s = structured(&result);
        assert_eq!(s["status"], "refused");
        assert_eq!(s["refusal"]["code"], "browser_consent_required");
        assert_eq!(
            s["refusal"]["detail"]["reason"],
            "consumer_profile_endpoint_requires_grant"
        );
        assert_eq!(s["refusal"]["detail"]["next_action"], "browser_prepare");
    }

    #[tokio::test]
    async fn isolated_prepare_uses_runtime_authorization_without_a_token() {
        let tool = BrowserPrepareTool::new(engine());
        let result = tool
            .invoke(json!({
                "pid": 1,
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
                "session": "run-1"
            }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_route_unavailable"
        );
    }

    #[tokio::test]
    async fn isolated_launch_accepts_omitted_pid() {
        let tool = BrowserPrepareTool::new(engine());
        let result = tool
            .invoke(json!({
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
                "session": "pid-free-isolated-run"
            }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_route_unavailable"
        );
    }

    #[tokio::test]
    async fn pid_remains_required_without_a_complete_isolated_launch_request() {
        let tool = BrowserPrepareTool::new(engine());
        for request in [
            json!({
                "allow_launch": true,
                "session": "pid-free-without-profile"
            }),
            json!({
                "profile": { "mode": "isolated_new" },
                "session": "pid-free-without-allow-launch"
            }),
            json!({
                "window_id": 7,
                "strategy": { "kind": "existing_profile" },
                "session": "existing-profile-without-pid"
            }),
            json!({
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
                "strategy": { "kind": "existing_profile" },
                "session": "conflicting-strategy-without-pid"
            }),
        ] {
            let result = tool.invoke(request).await;
            assert_eq!(result.is_error, Some(true));
            let body = serde_json::to_string(&result.content).expect("serialize tool error");
            assert!(
                body.contains("Missing required integer field: pid"),
                "{body}"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn existing_profile_requests_never_launch_a_browser() {
        let launches = Arc::new(LaunchSignals::default());
        let tool = BrowserPrepareTool::new(observed_launching_engine(
            std::time::Duration::ZERO,
            launches.clone(),
        ));
        for request in [
            json!({
                "pid": 1,
                "window_id": 7,
                "strategy": { "kind": "existing_profile" },
                "session": "existing-never-launches"
            }),
            json!({
                "pid": 1,
                "window_id": 7,
                "allow_launch": true,
                "strategy": { "kind": "existing_profile" },
                "session": "existing-never-launches"
            }),
            json!({
                "pid": 1,
                "window_id": 7,
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
                "strategy": { "kind": "existing_profile" },
                "session": "existing-never-launches"
            }),
        ] {
            let result = tool.invoke(request).await;
            assert_eq!(structured(&result)["status"], "refused", "{result:?}");
        }
        assert_eq!(
            launches.spawned.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "the user's own profile must never be launched or relaunched"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn isolated_launch_keeps_extensions_only_under_managed_extension_policy() {
        let launches = Arc::new(LaunchSignals::default());
        let engine = observed_launching_engine(std::time::Duration::ZERO, launches.clone());
        // One named profile, launched and then relaunched under the policy.
        let name = format!("managed-extensions-{}", uuid::Uuid::new_v4().simple());
        let switches = [
            "--disable-background-networking",
            "--disable-component-update",
            "--disable-extensions",
        ];
        for (policy, kept) in [
            (None, true),
            (
                Some("/etc/opt/chrome/policies/managed/extensions.json".to_owned()),
                false,
            ),
        ] {
            *launches.managed_extension_policy.lock().unwrap() = policy;
            let (session, owner) = start_lifecycle_session(None);
            prepare_isolated(
                &engine,
                &session,
                &owner,
                json!({ "mode": "isolated_named", "name": name }),
            )
            .await;
            crate::session::end_session(&session);
            let args = launches.launched_args.lock().unwrap().pop().unwrap();
            for switch in switches {
                assert_eq!(
                    args.iter().any(|arg| arg == switch),
                    kept,
                    "{switch}: {args:?}"
                );
            }
            assert!(args.iter().any(|arg| arg == "--disable-default-apps"));
        }
        let root = std::env::var_os("CUA_DRIVER_BROWSER_PROFILE_ROOT").unwrap();
        std::fs::remove_dir_all(std::path::Path::new(&root).join(name)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_open_security_prompt_blocks_isolated_launches() {
        use std::sync::atomic::Ordering;
        let launches = Arc::new(LaunchSignals::default());
        launches.prompt_open.store(true, Ordering::SeqCst);
        let tool = BrowserPrepareTool::new(observed_launching_engine(
            std::time::Duration::ZERO,
            launches.clone(),
        ));
        for _ in 0..5 {
            let result = tool
                .invoke(json!({
                    "allow_launch": true,
                    "profile": { "mode": "isolated_new" },
                    "session": "prompt-already-open"
                }))
                .await;
            let refusal = &structured(&result)["refusal"];
            assert_eq!(refusal["code"], "browser_route_unavailable", "{refusal}");
            assert_eq!(refusal["detail"]["reason"], "security_prompt_open");
        }
        assert_eq!(launches.spawned.load(Ordering::SeqCst), 0);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_prompt_raised_by_a_launch_stops_it_and_further_launches() {
        use std::sync::atomic::Ordering;
        let launches = Arc::new(LaunchSignals::default());
        launches.prompt_on_launch.store(true, Ordering::SeqCst);
        let tool = BrowserPrepareTool::new(observed_launching_engine(
            std::time::Duration::ZERO,
            launches.clone(),
        ));
        let request = json!({
            "allow_launch": true,
            "profile": { "mode": "isolated_new" },
            "session": "prompt-on-launch"
        });
        let first = tool.invoke(request.clone()).await;
        let refusal = &structured(&first)["refusal"];
        assert_eq!(
            refusal["detail"]["reason"], "security_prompt_appeared",
            "{refusal}"
        );
        assert_eq!(launches.spawned.load(Ordering::SeqCst), 1);

        // Even after the person dismisses the prompt, an immediate retry is
        // held back instead of raising the next prompt.
        launches.prompt_open.store(false, Ordering::SeqCst);
        let retry = tool.invoke(request).await;
        let refusal = &structured(&retry)["refusal"];
        assert_eq!(
            refusal["detail"]["reason"], "isolated_launch_backoff",
            "{refusal}"
        );
        assert_eq!(launches.spawned.load(Ordering::SeqCst), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn isolated_launch_preserves_and_reports_foreground_accurately() {
        use crate::browser::IsolatedLaunchForeground;

        let run = |focus: MockLaunchFocus| async move {
            let launches = Arc::new(LaunchSignals::default());
            *launches.focus.lock().unwrap() = Some(focus);
            let engine = observed_launching_engine(std::time::Duration::ZERO, launches.clone());
            let (session, owner) = start_lifecycle_session(None);
            let prepared =
                prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" }))
                    .await;
            let pid = prepared["prepared_pid"].as_i64().unwrap();
            crate::session::end_session(&session);
            let final_focus = launches.focus.lock().unwrap().clone().unwrap();
            (prepared, pid, final_focus)
        };

        // Prior foreground never stolen -> both false, no restore.
        let (prepared, pid, focus) = run(MockLaunchFocus {
            frontmost: Some(99),
            ..Default::default()
        })
        .await;
        assert_eq!(prepared["side_effects"]["foregrounded_window"], false);
        assert_eq!(prepared["side_effects"]["restored_frontmost_app"], false);
        assert!(focus.restores.is_empty());
        assert_eq!(focus.finished_runtime_pids, vec![Some(pid)]);
        assert_eq!(focus.frontmost, Some(99));

        // Browser steals foreground and restore succeeds -> both true (matches #7884 contract).
        let (prepared, pid, focus) = run(MockLaunchFocus {
            frontmost: Some(99),
            steal_on_spawn: true,
            restore_succeeds: true,
            ..Default::default()
        })
        .await;
        assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
        assert_eq!(prepared["side_effects"]["restored_frontmost_app"], true);
        assert_eq!(focus.restores, vec![(99, pid)]);
        assert_eq!(focus.frontmost, Some(99));

        // Platform launch guard already restored the prior app before prepare finished.
        let (prepared, _pid, focus) = run(MockLaunchFocus {
            frontmost: Some(99),
            guard_report: IsolatedLaunchForeground {
                came_forward: true,
                restored_frontmost: true,
                may_restore: true,
            },
            ..Default::default()
        })
        .await;
        assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
        assert_eq!(prepared["side_effects"]["restored_frontmost_app"], true);
        assert!(focus.restores.is_empty());

        // Guard restored earlier, then browser popped back and final restore fails.
        let (prepared, pid, focus) = run(MockLaunchFocus {
            frontmost: Some(99),
            steal_on_spawn: true,
            guard_report: IsolatedLaunchForeground {
                came_forward: true,
                restored_frontmost: true,
                may_restore: true,
            },
            restore_succeeds: false,
            ..Default::default()
        })
        .await;
        assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
        assert_eq!(prepared["side_effects"]["restored_frontmost_app"], false);
        assert_eq!(focus.restores, vec![(99, pid)]);

        // Browser steals foreground and restore fails -> remains foreground, reported honestly.
        let (prepared, pid, focus) = run(MockLaunchFocus {
            frontmost: Some(99),
            steal_on_spawn: true,
            restore_succeeds: false,
            ..Default::default()
        })
        .await;
        assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
        assert_eq!(prepared["side_effects"]["restored_frontmost_app"], false);
        assert_eq!(focus.restores, vec![(99, pid)]);
        assert_eq!(focus.frontmost, Some(pid));

        // User switches to a third app mid-launch without browser stealing -> untouched.
        let (prepared, _pid, focus) = run(MockLaunchFocus {
            frontmost: Some(99),
            switch_to_third_app: Some(77),
            restore_succeeds: true,
            ..Default::default()
        })
        .await;
        assert_eq!(prepared["side_effects"]["foregrounded_window"], false);
        assert_eq!(prepared["side_effects"]["restored_frontmost_app"], false);
        assert!(focus.restores.is_empty());
        assert_eq!(focus.frontmost, Some(77));

        // Browser briefly stole foreground, then user switched to a third app -> untouched.
        let (prepared, _pid, focus) = run(MockLaunchFocus {
            frontmost: Some(99),
            steal_on_spawn: true,
            switch_to_third_app: Some(77),
            watch_saw_activation: true,
            restore_succeeds: true,
            ..Default::default()
        })
        .await;
        assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
        assert_eq!(prepared["side_effects"]["restored_frontmost_app"], false);
        assert!(focus.restores.is_empty());
        assert_eq!(focus.frontmost, Some(77));

        // Guard stood down (e.g. user clicked the launched browser) -> no restore.
        let (prepared, pid, focus) = run(MockLaunchFocus {
            frontmost: Some(99),
            steal_on_spawn: true,
            guard_report: IsolatedLaunchForeground {
                came_forward: true,
                restored_frontmost: false,
                may_restore: false,
            },
            restore_succeeds: true,
            ..Default::default()
        })
        .await;
        assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
        assert_eq!(prepared["side_effects"]["restored_frontmost_app"], false);
        assert!(focus.restores.is_empty());
        assert_eq!(focus.frontmost, Some(pid));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_isolated_launch_records_foreground_steal_and_restores_prior() {
        use std::sync::atomic::Ordering;
        let launches = Arc::new(LaunchSignals::default());
        launches.prompt_on_launch.store(true, Ordering::SeqCst);
        *launches.focus.lock().unwrap() = Some(MockLaunchFocus {
            frontmost: Some(99),
            steal_on_spawn: true,
            restore_succeeds: true,
            ..Default::default()
        });
        let tool = BrowserPrepareTool::new(observed_launching_engine(
            std::time::Duration::ZERO,
            launches.clone(),
        ));
        let response = tool
            .invoke(json!({
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
                "session": "prompt-on-launch-with-steal"
            }))
            .await;
        let refusal = &structured(&response)["refusal"];
        assert_eq!(refusal["detail"]["reason"], "security_prompt_appeared");
        assert_eq!(refusal["detail"]["foregrounded_window"], true);
        assert_eq!(refusal["detail"]["restored_frontmost_app"], true);
        let focus = launches.focus.lock().unwrap().clone().unwrap();
        assert_eq!(focus.finished_runtime_pids, vec![None]);
        assert_eq!(focus.restores.len(), 1);
        assert_eq!(focus.restores[0].0, 99);
    }

    #[tokio::test]
    async fn existing_profile_requires_runtime_authorization() {
        let tool = BrowserPrepareTool::new(engine());
        let result = tool
            .invoke(json!({
                "pid": 1,
                "window_id": 7,
                "strategy": { "kind": "existing_profile" },
                "session": "existing-profile-run"
            }))
            .await;
        let structured = structured(&result);
        assert_eq!(structured["refusal"]["code"], "browser_consent_required");
        assert_eq!(
            structured["refusal"]["detail"]["authorization_required"],
            true
        );
    }

    #[tokio::test]
    async fn existing_strategy_conflicts_fail_before_platform_setup() {
        let tool = BrowserPrepareTool::new(engine());
        let result = tool
            .invoke(json!({
                "pid": 1,
                "window_id": 7,
                "strategy": { "kind": "existing_profile" },
                "profile": { "mode": "isolated_new" },
                "session": "existing-conflict"
            }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_consent_required"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn isolated_new_publishes_the_session_effective_idle_ttl() {
        let engine = launching_engine();
        for (idle_ttl, expected) in [
            (None, crate::session::DEFAULT_SESSION_IDLE_TTL.as_secs()),
            (Some(std::time::Duration::from_secs(1234)), 1234),
        ] {
            let (session, owner) = start_lifecycle_session(idle_ttl);
            let prepared =
                prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" }))
                    .await;
            assert_eq!(
                prepared["lifecycle"],
                json!({
                    "owner": "session",
                    "idle_expires_in_seconds": expected,
                    "process_ends_with_session": true,
                    "profile_persists_after_session": false
                })
            );
            crate::session::end_session(&session);
        }
    }

    #[test]
    fn isolated_session_lifecycle_uses_configured_default_and_narrows_with_session_ttl() {
        let (default_session, default_owner) = start_lifecycle_session(None);
        let custom_default = std::time::Duration::from_secs(1800);
        let lifecycle = isolated_session_lifecycle_with_default_ttl(
            &default_session,
            &default_owner,
            PrepareProfileMode::IsolatedNew,
            custom_default,
        )
        .expect("live session has lifecycle");
        assert_eq!(lifecycle["idle_expires_in_seconds"], 1800);
        assert_eq!(lifecycle["profile_persists_after_session"], false);
        crate::session::end_session(&default_session);

        // When the session itself carries a narrowed TTL (e.g. from a bounded
        // manifest idle_timeout < configured TTL), that narrowed TTL wins.
        let (narrow_session, narrow_owner) =
            start_lifecycle_session(Some(std::time::Duration::from_secs(120)));
        let narrowed = isolated_session_lifecycle_with_default_ttl(
            &narrow_session,
            &narrow_owner,
            PrepareProfileMode::IsolatedNamed,
            custom_default,
        )
        .expect("live session has lifecycle");
        assert_eq!(narrowed["idle_expires_in_seconds"], 120);
        assert_eq!(narrowed["profile_persists_after_session"], true);
        crate::session::end_session(&narrow_session);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn preparation_longer_than_the_idle_ttl_still_publishes_the_ttl() {
        let engine = slow_launching_engine(std::time::Duration::from_millis(2100));
        let (session, owner) = start_lifecycle_session(Some(std::time::Duration::from_secs(1)));
        let prepared =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        assert_eq!(prepared["lifecycle"]["idle_expires_in_seconds"], 1);
        crate::session::end_session(&session);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ending_session_gets_no_lifecycle() {
        use crate::session::{SessionClientKind, SessionTransport};
        let engine = launching_engine();
        let (session, owner) = start_lifecycle_session(None);
        let live =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        assert_eq!(live["lifecycle"]["owner"], "session", "{live}");
        let guard = crate::session::begin_session_dispatch(
            &session,
            None,
            &owner,
            false,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .unwrap();
        assert!(crate::session::end_session_for_owner(&session, &owner));
        let prepared =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        assert!(prepared.get("lifecycle").is_none(), "{prepared}");
        drop(guard);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn isolated_named_profile_persists_after_session() {
        let engine = launching_engine();
        let (session, owner) = start_lifecycle_session(None);
        let name = format!("lifecycle-{}", uuid::Uuid::new_v4().simple());
        let prepared = prepare_isolated(
            &engine,
            &session,
            &owner,
            json!({ "mode": "isolated_named", "name": name }),
        )
        .await;
        assert_eq!(
            prepared["lifecycle"]["profile_persists_after_session"],
            true
        );
        assert_eq!(prepared["lifecycle"]["process_ends_with_session"], true);
        crate::session::end_session(&session);
        let root = std::env::var_os("CUA_DRIVER_BROWSER_PROFILE_ROOT").unwrap();
        std::fs::remove_dir_all(std::path::Path::new(&root).join(name)).unwrap();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn lifecycle_requires_a_driver_launch_owned_by_a_visible_session() {
        let engine = launching_engine();
        let (session, owner) = start_lifecycle_session(None);
        let discovered = BrowserPrepareTool::new(engine.clone())
            .invoke(json!({
                "pid": 1,
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
                "session": session,
                "_transport_session_id": owner
            }))
            .await;
        let discovered = structured(&discovered);
        assert_eq!(discovered["action"], "already_prepared");
        assert!(discovered.get("lifecycle").is_none(), "{discovered}");

        let foreign_owner = format!("browser-lifecycle-foreign-{}", uuid::Uuid::new_v4());
        let foreign = prepare_isolated(
            &engine,
            &session,
            &foreign_owner,
            json!({ "mode": "isolated_new" }),
        )
        .await;
        assert!(foreign.get("lifecycle").is_none(), "{foreign}");

        let owned =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        assert_eq!(owned["lifecycle"]["owner"], "session");
        crate::session::end_session(&session);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_implicit_transport_session_keeps_a_live_sessions_browser() {
        use crate::session::{
            activate_session, end_sessions_for_owner, evict_idle_with_prefix, SessionClientKind,
            SessionEndReason, SessionTransport,
        };
        let engine = launching_engine();
        let (session, owner) = start_lifecycle_session(None);
        // A call without a `session` starts an episode keyed by the transport.
        activate_session(
            &owner,
            None,
            &owner,
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .unwrap();
        let prepared =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        let pid = prepared["prepared_pid"].as_i64().expect("prepared pid");

        assert_eq!(
            evict_idle_with_prefix(std::time::Duration::ZERO, &owner),
            vec![owner.clone()]
        );
        assert!(engine.is_driver_owned_pid_for_session(&session, pid).await);

        end_sessions_for_owner(&owner, SessionEndReason::ProcessExit);
        assert!(!engine.is_driver_owned_pid_for_session(&session, pid).await);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn an_idle_end_reaps_the_browser_and_forgets_its_pid() {
        // The killed browser's pid can be reused by a user's browser, so no
        // launch record for it may outlive the idle sweep.
        let engine = launching_engine();
        let (session, owner) = start_lifecycle_session(None);
        let prepared =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        let pid = prepared["prepared_pid"].as_i64().expect("prepared pid");
        let launched_app = pid + 1;
        let ownership = engine.protected_resource_ownership.clone();
        ownership.mark_driver_owned_pid(&session, launched_app);
        let args = json!({ "session": session, "pid": pid });
        assert_eq!(
            browser_resource_ownership(&engine, &args).await,
            ProtectedResourceOwnership::DriverOwned
        );

        assert_eq!(
            crate::session::evict_idle_with_prefix(std::time::Duration::ZERO, &session),
            vec![session.clone()]
        );

        assert!(!ownership.is_driver_owned_pid(&session, pid));
        assert!(!ownership.is_driver_owned_pid(&owner, pid));
        assert_eq!(
            browser_resource_ownership(&engine, &args).await,
            ProtectedResourceOwnership::UserOwned
        );
        // Records the browser engine did not create stay for the registry.
        assert!(ownership.is_driver_owned_pid(&session, launched_app));
        crate::session::end_session(&session);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_reused_browser_pid_is_not_driver_owned() {
        let platform = Arc::new(MockPlatform {
            devtools: Some(std::net::TcpListener::bind("127.0.0.1:0").unwrap()),
            ..MockPlatform::default()
        });
        launching_engine();
        let engine = BrowserEngine::new(platform.clone());
        let (session, owner) = start_lifecycle_session(None);
        let prepared =
            prepare_isolated(&engine, &session, &owner, json!({ "mode": "isolated_new" })).await;
        let pid = prepared["prepared_pid"].as_i64().expect("prepared pid");
        let args = json!({ "session": session, "pid": pid });
        assert_eq!(
            browser_resource_ownership(&engine, &args).await,
            ProtectedResourceOwnership::DriverOwned
        );

        // The browser exits and the session's next launch_app gets its pid.
        platform
            .start_time
            .store(1, std::sync::atomic::Ordering::SeqCst);
        let reused = ProcessFingerprint {
            pid,
            start_time: Some(2),
            executable: None,
        };
        let ownership = engine.protected_resource_ownership.clone();
        ownership.mark_driver_owned_process(&session, reused.clone());
        assert_eq!(
            browser_resource_ownership(&engine, &args).await,
            ProtectedResourceOwnership::UserOwned
        );

        // Reaping the browser forgets only its own launch, not the app's.
        assert_eq!(
            crate::session::evict_idle_with_prefix(std::time::Duration::ZERO, &session),
            vec![session.clone()]
        );
        assert!(ownership.reprove_driver_owned_process(&session, &reused));
        crate::session::end_session(&session);
    }

    #[test]
    fn tab_policy_blocks_privileged_and_untargeted_commands() {
        for method in [
            "Network.getCookies",
            "Network.getAllCookies",
            "Network.setCookie",
            "Storage.getCookies",
            "Storage.clearDataForOrigin",
            "DOMStorage.getDOMStorageItems",
            "Browser.setDownloadBehavior",
            "Page.setDownloadBehavior",
            "Browser.cancelDownload",
            "Fetch.enable",
            "Debugger.enable",
            "DOM.setFileInputFiles",
            "Browser.close",
            "Browser.crash",
            "Target.sendMessageToTarget",
            "Target.attachToTarget",
            "Target.getTargets",
            "Page.close",
            "Page.crash",
            "Page.setLifecycleEventsEnabled",
            "Runtime.enable",
            "Target.setDiscoverTargets",
            "Page.addScriptToEvaluateOnNewDocument",
            "Unknown.method",
        ] {
            let error = validate_tab_command(method, &json!({})).unwrap_err();
            assert!(
                error.contains("policy blocked") && error.contains(method),
                "{error}"
            );
        }
        for method in [
            "Page.captureScreenshot",
            "Runtime.evaluate",
            "DOM.querySelector",
            "Input.insertText",
            "Page.handleJavaScriptDialog",
            "Emulation.setEmulatedMedia",
            "Accessibility.getFullAXTree",
        ] {
            validate_tab_command(method, &json!({})).unwrap();
            assert!(validate_tab_command(method, &json!([])).is_err());
        }
    }

    #[test]
    fn tab_capture_stays_within_the_visible_viewport() {
        let validate = |params| validate_tab_command("Page.captureScreenshot", &params);
        validate(json!({"format": "png", "fromSurface": true, "captureBeyondViewport": false}))
            .unwrap();
        for params in [
            json!({"clip": {"x":0, "y":0, "width":100, "height":100, "scale":10}}),
            json!({"captureBeyondViewport": true}),
            json!({"fromSurface": false}),
        ] {
            assert!(validate(params).unwrap_err().contains("viewport"));
        }
    }

    #[test]
    fn tab_navigation_requires_an_absolute_web_url_and_reports_renderer_errors() {
        for url in [
            "https://example.test/",
            "HTTP://example.test",
            "about:blank",
        ] {
            validate_tab_command("Page.navigate", &json!({"url": url})).unwrap();
        }
        for url in [
            "javascript:void(0)",
            "data:,abc",
            "file:///tmp",
            "chrome://version",
            "https://",
            "//example.test",
            "about:settings",
            "",
        ] {
            assert!(
                validate_tab_command("Page.navigate", &json!({"url":url})).is_err(),
                "{url}"
            );
        }
        assert!(validate_tab_command("Page.navigate", &json!({})).is_err());
        assert_eq!(
            cdp_failure("Page.navigate", &json!({"errorText":"net::ERR_ABORTED"})).unwrap(),
            "Page.navigate failed: net::ERR_ABORTED"
        );
        assert_eq!(cdp_failure("Runtime.evaluate", &json!({"exceptionDetails":{
            "text":"Uncaught", "lineNumber":1, "exception":{"description":"TypeError: no match\n at fn()"}
        }})).unwrap(), "Runtime.evaluate threw at line 2: TypeError: no match");
    }

    #[test]
    fn eval_retry_requires_a_recognized_parser_error_without_a_stack() {
        for (description, code) in [
            ("SyntaxError: Illegal return statement", "illegal_return"),
            (
                "SyntaxError: await is only valid in async functions and the top level bodies of modules",
                "top_level_await",
            ),
        ] {
            let mut details = json!({"exception":{"description":description}});
            assert_eq!(eval_parse_error("Runtime.evaluate", &details), Some(code));
            assert_eq!(eval_parse_error("Runtime.callFunctionOn", &details), None);
            details["stackTrace"] = json!({"callFrames":[]});
            assert_eq!(eval_parse_error("Runtime.evaluate", &details), None);
        }
        let other = json!({"exception":{"description":"SyntaxError: Unexpected token"}});
        assert_eq!(eval_parse_error("Runtime.evaluate", &other), None);
    }

    #[tokio::test]
    async fn commands_on_unknown_targets_refuse_binding_stale() {
        let tool = BrowserCdpTool::new(engine());
        for (method, params) in [
            ("Runtime.evaluate", json!({"expression":"1"})),
            ("Page.navigate", json!({"url":"https://example.test"})),
            ("Input.insertText", json!({"text":"hi"})),
        ] {
            let result = tool
                .invoke(json!({
                    "target_id": "bt999", "tab_id": "tab1", "method": method,
                    "params": params, "_session_id": "run-1"
                }))
                .await;
            assert_eq!(
                structured(&result)["refusal"]["code"],
                "browser_binding_stale"
            );
        }
    }

    #[tokio::test]
    async fn heuristic_bindings_refuse_mutation() {
        use crate::browser::types::{BindingQuality, Rect};
        use indexmap::IndexMap;

        let e = engine();
        // Seed a heuristic binding directly into the store.
        let mut tabs = IndexMap::new();
        let tab_id = e.store.mint_tab_id();
        tabs.insert(
            tab_id.clone(),
            crate::browser::store::TabRecord {
                tab_id: tab_id.clone(),
                cdp_target_id: "CDPX".into(),
                title: "Mock".into(),
                url: "https://example.test".into(),
                active: Some(true),
                generation: 0,
            },
        );
        let target_id = e.store.mint_target(
            "run-1",
            crate::browser::store::TargetRecord {
                target_id: String::new(),
                pid: 1,
                window_id: 7,
                ws_url: "ws://127.0.0.1:9222/devtools/browser/x".into(),
                endpoint_owner_pid: 1,
                endpoint_transport: crate::browser::types::EndpointTransport::LegacyJsonVersion,
                endpoint_access_class:
                    crate::browser::types::EndpointAccessClass::EmbeddedApplication,
                generation: 0,
                transport_session: None,
                fingerprint: ProcessFingerprint {
                    pid: 1,
                    start_time: Some(1),
                    executable: None,
                },
                native_title: "Mock - Chrome".into(),
                native_bounds: Rect::new(0.0, 0.0, 800.0, 600.0),
                cdp_target_id: "CDPX".into(),
                cdp_window_id: Some(5),
                quality: BindingQuality::Heuristic,
                tabs,
            },
        );

        let result = BrowserCdpTool::new(e)
            .invoke(json!({
                "target_id": target_id, "tab_id": tab_id, "method":"Input.insertText", "params":{"text":"hi"},
                "_session_id": "run-1"
            }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_wrong_target_refused",
            "heuristic bindings are read-only"
        );
    }

    #[tokio::test]
    async fn stale_fingerprint_refuses_before_any_cdp_traffic() {
        use crate::browser::types::{BindingQuality, Rect};
        use indexmap::IndexMap;

        let e = engine();
        let mut tabs = IndexMap::new();
        let tab_id = e.store.mint_tab_id();
        tabs.insert(
            tab_id.clone(),
            crate::browser::store::TabRecord {
                tab_id: tab_id.clone(),
                cdp_target_id: "CDPX".into(),
                title: "Mock".into(),
                url: "https://example.test".into(),
                active: Some(true),
                generation: 0,
            },
        );
        // Bound fingerprint has start_time 999; MockPlatform now reports 1.
        let target_id = e.store.mint_target(
            "run-1",
            crate::browser::store::TargetRecord {
                target_id: String::new(),
                pid: 1,
                window_id: 7,
                ws_url: "ws://127.0.0.1:9222/devtools/browser/x".into(),
                endpoint_owner_pid: 1,
                endpoint_transport: crate::browser::types::EndpointTransport::LegacyJsonVersion,
                endpoint_access_class:
                    crate::browser::types::EndpointAccessClass::EmbeddedApplication,
                generation: 0,
                transport_session: None,
                fingerprint: ProcessFingerprint {
                    pid: 1,
                    start_time: Some(999),
                    executable: None,
                },
                native_title: "Mock - Chrome".into(),
                native_bounds: Rect::new(0.0, 0.0, 800.0, 600.0),
                cdp_target_id: "CDPX".into(),
                cdp_window_id: Some(5),
                quality: BindingQuality::Exact,
                tabs,
            },
        );

        let result = BrowserCdpTool::new(e)
            .invoke(json!({
                "target_id": target_id, "tab_id": tab_id,
                "method":"Page.navigate", "params":{"url": "https://example.test"}, "_session_id": "run-1"
            }))
            .await;
        assert_eq!(
            structured(&result)["refusal"]["code"],
            "browser_binding_stale"
        );
    }

    #[tokio::test]
    async fn session_end_hook_drops_the_capability_namespace() {
        use crate::browser::types::{BindingQuality, Rect};

        let e = engine();
        let sid = "browser-store-cleanup-session-771";
        e.store.mint_target(
            sid,
            crate::browser::store::TargetRecord {
                target_id: String::new(),
                pid: 1,
                window_id: 7,
                ws_url: "ws://127.0.0.1:9222/devtools/browser/x".into(),
                endpoint_owner_pid: 1,
                endpoint_transport: crate::browser::types::EndpointTransport::LegacyJsonVersion,
                endpoint_access_class:
                    crate::browser::types::EndpointAccessClass::EmbeddedApplication,
                generation: 0,
                transport_session: None,
                fingerprint: ProcessFingerprint {
                    pid: 1,
                    start_time: Some(1),
                    executable: None,
                },
                native_title: "T".into(),
                native_bounds: Rect::new(0.0, 0.0, 1.0, 1.0),
                cdp_target_id: "C".into(),
                cdp_window_id: Some(1),
                quality: BindingQuality::Exact,
                tabs: indexmap::IndexMap::new(),
            },
        );
        assert_eq!(e.store.target_count(sid), 1);
        crate::session::fire_session_end(sid);
        assert_eq!(
            e.store.target_count(sid),
            0,
            "session end must clean the store"
        );
    }

    #[test]
    fn bind_result_text_lists_tab_ids_active_state_and_titles() {
        use crate::browser::types::{BindingQuality, Rect};
        use indexmap::IndexMap;

        let mut tabs = IndexMap::new();
        for (id, title, active) in [
            ("tab-1", "Home Page", Some(true)),
            ("tab-2", "Line\nBreak", Some(false)),
            ("tab-3", "Unknown Active", None),
        ] {
            tabs.insert(
                id.into(),
                crate::browser::store::TabRecord {
                    tab_id: id.into(),
                    cdp_target_id: format!("cdp-{id}"),
                    title: title.into(),
                    url: format!("https://example.test/{id}"),
                    active,
                    generation: 0,
                },
            );
        }

        let record = crate::browser::store::TargetRecord {
            target_id: "bt-123".into(),
            pid: 42,
            window_id: 7,
            ws_url: "ws://127.0.0.1:9222/devtools/browser/x".into(),
            endpoint_owner_pid: 42,
            endpoint_transport: crate::browser::types::EndpointTransport::DevToolsActivePort,
            endpoint_access_class: crate::browser::types::EndpointAccessClass::EmbeddedApplication,
            generation: 1,
            transport_session: None,
            fingerprint: ProcessFingerprint {
                pid: 42,
                start_time: Some(1),
                executable: None,
            },
            native_title: "Home Page - Edge".into(),
            native_bounds: Rect::new(0.0, 0.0, 1280.0, 800.0),
            cdp_target_id: "cdp-tab-1".into(),
            cdp_window_id: Some(5),
            quality: BindingQuality::Exact,
            tabs,
        };

        let result = format_bind_result("bt-123".into(), &record);
        let text = match &result.content[0] {
            Content::Text { text, .. } => text,
            other => panic!("expected text content, got {other:?}"),
        };
        assert_eq!(
            text,
            concat!(
                "bound target bt-123 (exact) with 3 tab(s)\n",
                "tab_id=tab-1 active=true title=\"Home Page\"\n",
                "tab_id=tab-2 active=false title=\"Line\\nBreak\"\n",
                "tab_id=tab-3 active=null title=\"Unknown Active\""
            )
        );
        assert_eq!(
            structured(&result)["tabs"]
                .as_array()
                .unwrap()
                .iter()
                .map(|tab| tab["tab_id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            vec!["tab-1", "tab-2", "tab-3"]
        );

        let mut empty_record = record;
        empty_record.tabs.clear();
        let empty_result = format_bind_result("bt-empty".into(), &empty_record);
        let empty_text = match &empty_result.content[0] {
            Content::Text { text, .. } => text,
            other => panic!("expected text content, got {other:?}"),
        };
        assert_eq!(empty_text, "bound target bt-empty (exact) with 0 tab(s)");
    }
}
