// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `browser_prepare`, `get_browser_state` and `browser_cdp`.

use super::cdp_ws::{CdpConnection, CdpMethodPolicy, ContextGone};
use super::engine::{BrowserEngine, Caller, PrepareAction, PrepareError, PrepareRequest};
use super::launch::IsolatedProfile;
use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use super::session_schema;
use super::state::Dialog;
use crate::protocol::ToolResult;
use crate::tool::{
    current_dispatch_authorization_context, ProtectedResourceOwnership,
    ProtectedResourceScopeError, Tool, ToolDef, ToolRegistry,
};
use crate::tool_args::ArgsExt;
use async_trait::async_trait;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use std::time::Duration;

pub fn register_browser_tools(engine: &Arc<BrowserEngine>, registry: &mut ToolRegistry) {
    registry.register(Box::new(GetBrowserStateTool::new(engine.clone())));
    registry.register(Box::new(BrowserPrepareTool::new(engine.clone())));
    registry.register(Box::new(BrowserCdpTool::new(engine.clone())));
}

/// Targets and launched browsers belong to a session whose end cleans them
/// up, so the caller must name one.
fn caller(args: &Value) -> Result<Caller, ToolResult> {
    let session = args
        .opt_str("session")
        .or_else(|| args.opt_str("_session_id"))
        .filter(|session| !session.is_empty() && session != "default")
        .ok_or_else(|| {
            ToolResult::error(
                "Browser targets and tabs belong to a session. Declare one with start_session \
                 and pass its id on this call.",
            )
        })?;
    let transport = args.opt_str("_transport_session_id");
    Ok(Caller {
        session,
        transport: transport.filter(|id| !id.is_empty()),
    })
}

/// Whether the caller accepts the browser coming to the front.
fn foreground(args: &Value) -> Result<bool, ToolResult> {
    match args.get("delivery_mode").and_then(Value::as_str) {
        None => Ok(false),
        Some(mode) if mode.eq_ignore_ascii_case("background") => Ok(false),
        Some(mode) if mode.eq_ignore_ascii_case("foreground") => Ok(true),
        Some(other) => Err(ToolResult::error(format!(
            "delivery_mode must be \"background\" or \"foreground\", got {other:?}"
        ))),
    }
}

// ── get_browser_state ───────────────────────────────────────────────────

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
                    "session": session_schema(),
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

fn invalid_state_arguments(detail: &str) -> ToolResult {
    ToolResult::error(format!("get_browser_state: {detail}")).with_structured(
        json!({"code":"invalid_arguments", "tool":"get_browser_state", "detail":detail}),
    )
}

#[async_trait]
impl Tool for GetBrowserStateTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        ownership(&self.engine, adapter == "private_observation", args)
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let known = ["pid", "window_id", "session", "refresh_target_id"];
        let mut fields = args
            .as_object()
            .into_iter()
            .flat_map(|fields| fields.keys());
        if let Some(field) = fields.find(|k| !k.starts_with('_') && !known.contains(&k.as_str())) {
            return invalid_state_arguments(&format!(
                "unexpected field {field}. Use browser_cdp to inspect a bound tab"
            ));
        }
        let refresh = match args.get("refresh_target_id") {
            None => None,
            Some(Value::String(id)) if !id.trim().is_empty() => Some(id.as_str()),
            _ => return invalid_state_arguments("refresh_target_id must be a non-empty target id"),
        };
        let (Some(pid), Some(window_id)) = (args["pid"].as_i64(), args["window_id"].as_u64())
        else {
            return invalid_state_arguments("pass pid and window_id of a native browser window");
        };
        let caller = match caller(&args) {
            Ok(caller) => caller,
            Err(error) => return error,
        };
        let target = match self.engine.bind(&caller, pid, window_id, refresh).await {
            Ok(target) => target,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let mut text = format!(
            "bound target {} (exact) with {} tab(s)",
            target.id,
            target.tabs.len()
        );
        for tab in &target.tabs {
            let active = json!(tab.active);
            text += &format!(
                "\ntab_id={} active={active} title={:?}",
                tab.tab_id, tab.title
            );
        }
        ToolResult::text(text).with_structured(json!({
            "status": "ok",
            "mode": "bind",
            "target_id": target.id,
            "binding_quality": "exact",
            "binding_route": if target.embedded { "embedded_single_page" } else { "native_cdp_window" },
            "endpoint_access_class": target.access,
            "mutation_allowed": true,
            "native_title": target.native_title,
            "tabs": target.tabs,
        }))
    }
}

// ── browser_prepare ─────────────────────────────────────────────────────

pub struct BrowserPrepareTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserPrepareTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_prepare".into(),
            description: "Attach the browser tools to a browser. For a page in the user's \
                running Chromium browser, call it once with pid, window_id, session and strategy \
                {\"kind\":\"existing_profile\"} when get_browser_state refuses with \
                browser_consent_required or browser_requires_setup, then call get_browser_state \
                again and act with browser_cdp. It attaches, or refuses with nothing changed and \
                says why. The user must have turned remote debugging on in that browser \
                (chrome://inspect/#remote-debugging), and may have to allow the connection there; \
                the driver never changes that setting or answers for them. Attaching to a \
                user's profile also needs the runtime's authorization: --grant existing-profile \
                or an embedding host in standard mode, a matching manifest in bounded mode. \
                To launch a separate browser instead, pass allow_launch:true and profile \
                {\"mode\":\"isolated_new\"}: it uses a fresh driver-owned profile, never the \
                user's, and ends with the session (see lifecycle in the result). With pid, the \
                copy uses that process's executable; without it, an installed Chrome, Edge, Brave \
                or Chromium. An app that already offers a DevTools endpoint is reported as \
                prepared with no side effects. When a window is already ready and uniquely bound \
                (and get_browser_state is permitted), the result also includes target_id, \
                window_id, and tabs so you can call browser_cdp directly without an extra \
                get_browser_state call."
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
                        "description": "Existing-profile attachment only. background (default) refuses with background_unavailable, before any visible effect, where the browser's own prompt would come in front of the user's app. foreground accepts that, for a screen nobody else is using or when the user agreed."
                    },
                    "session": session_schema(),
                },
                // Some hosts reject anyOf/oneOf/allOf at this level, so
                // invoke enforces which fields go together.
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

fn invalid_prepare_arguments(detail: &str) -> ToolResult {
    ToolResult::error(format!("browser_prepare: {detail}")).with_structured(
        json!({"code":"invalid_arguments", "tool":"browser_prepare", "detail":detail}),
    )
}

fn prepare_request(args: &Value) -> Result<PrepareRequest, ToolResult> {
    let given = |name: &str| args.get(name).filter(|value| !value.is_null());
    let profile = given("profile")
        .map(|value| serde_json::from_value::<IsolatedProfile>(value.clone()))
        .transpose()
        .map_err(|error| {
            invalid_prepare_arguments(&format!("invalid browser profile request: {error}"))
        })?;
    let strategy = given("strategy");
    if strategy.is_some_and(|strategy| {
        !strategy.as_object().is_some_and(|object| {
            object.len() == 1
                && object.get("kind").and_then(Value::as_str) == Some("existing_profile")
        })
    }) {
        return Err(invalid_prepare_arguments(
            "invalid browser preparation strategy. Pass an object: \"strategy\": {\"kind\": \
             \"existing_profile\"}, with pid and window_id from list_windows.",
        ));
    }
    let allow_launch = args.opt_bool("allow_launch").unwrap_or(false);
    let launches = strategy.is_none() && profile.is_some() && allow_launch;
    let pid = match args.get("pid") {
        None if launches => None,
        _ if strategy.is_some() => args.opt_i64("pid"),
        _ => Some(args.require_i64("pid")?),
    };
    Ok(PrepareRequest {
        caller: caller(args)?,
        pid,
        window_id: args.opt_u64("window_id"),
        existing_profile: strategy.is_some(),
        profile,
        allow_launch,
        foreground: foreground(args)?,
    })
}

#[async_trait]
impl Tool for BrowserPrepareTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let request = match prepare_request(&args) {
            Ok(request) => request,
            Err(error) => return error,
        };
        let caller = request.caller.clone();
        let named = matches!(request.profile, Some(IsolatedProfile::IsolatedNamed { .. }));
        let prepared = match self.engine.prepare(request).await {
            Ok(prepared) => prepared,
            Err(PrepareError::InvalidArguments(detail)) => {
                return invalid_prepare_arguments(&detail);
            }
            Err(PrepareError::Refusal(refusal))
                if refusal.code == BrowserRefusalCode::BackgroundUnavailable =>
            {
                return crate::delivery::background_unavailable_result_with_suggestion(
                    format!("browser_prepare refused: {}", refusal.message),
                    refusal.code.as_str(),
                    refusal.message.clone(),
                    json!({"status":"refused", "refusal":refusal}),
                    "Not blocked: use get_window_state on this window and act through the \
                     accessibility tree (set_value, click by element token). Use \
                     delivery_mode:\"foreground\" only if that fails and nobody is using the screen.",
                )
            }
            Err(PrepareError::Refusal(refusal)) => return refusal.to_tool_result(),
        };
        let launched = prepared.action == PrepareAction::LaunchedIsolatedBrowser;
        let bound = prepared.target.is_some();
        let message = match (prepared.action, bound) {
            (PrepareAction::AlreadyPrepared, true) => {
                "The app's DevTools endpoint is connected and bound. Use target_id and tabs with browser_cdp."
            }
            (PrepareAction::AlreadyPrepared, false) => "The app's DevTools endpoint is connected.",
            (PrepareAction::LaunchedIsolatedBrowser, true) => {
                "Launched a separate browser on a driver-owned profile and bound its window. Use target_id and tabs with browser_cdp."
            }
            (PrepareAction::LaunchedIsolatedBrowser, false) => {
                "Launched a separate browser on a driver-owned profile. Find its window with \
                 list_windows, then bind it with get_browser_state."
            }
            (PrepareAction::AttachedExistingProfile, true) => {
                "Attached to the running browser and bound its window. Use target_id and tabs with browser_cdp."
            }
            (PrepareAction::AttachedExistingProfile, false) => {
                "Attached to the running browser. Bind its window with get_browser_state."
            }
        };
        let mut result = json!({
            "status": "ok",
            "prepared": true,
            "action": prepared.action,
            "message": message,
            "prepared_pid": prepared.pid,
            "side_effects": {
                "launched_browser": launched,
                "created_profile": prepared.created_profile,
            },
        });
        if let Some(target) = prepared.target {
            result["window_id"] = json!(target.window_id);
            result["target_id"] = json!(target.id);
            result["tabs"] = json!(target.tabs);
        }
        if launched {
            let owner = caller.transport.as_deref().unwrap_or(&caller.session);
            let ttl = crate::session::DEFAULT_SESSION_IDLE_TTL;
            let session = crate::session::session_snapshot(&caller.session, owner, ttl);
            if let Some(session) = session.filter(|session| !session.ending) {
                result["lifecycle"] = json!({
                    "owner": "session",
                    "idle_expires_in_seconds": session.idle_ttl.as_secs(),
                    "process_ends_with_session": true,
                    "profile_persists_after_session": named,
                });
            }
        }
        ToolResult::text(format!("browser_prepare: {message}")).with_structured(result)
    }
}

// ── browser_cdp ─────────────────────────────────────────────────────────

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
                    "target_id": { "type": "string", "description": "Opaque browser target id minted by get_browser_state (session-scoped; never a CDP id)." },
                    "tab_id": { "type": "string", "description": "Opaque tab id from get_browser_state (session-scoped)." },
                    "method": { "type": "string", "description": "CDP method name (e.g. Page.navigate, Runtime.evaluate)." },
                    "params": { "type": "object", "description": "Parameters for this tab command.", "additionalProperties": true },
                    "session": session_schema(),
                    "delivery_mode": {
                        "type": "string",
                        "enum": ["background", "foreground"],
                        "default": "background",
                        "description": "background (default) refuses trusted input where it would activate the browser window, including Linux Chromium and macOS Chromium configurations whose trusted route cannot stay in the background. foreground accepts that activation, for a browser whose window nobody else is using (for example inside a sandbox)."
                    },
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

/// Whether `raw` is an allowed navigation URL (`http://` or `https://` with a
/// host, or `about:blank`, with no leading/trailing whitespace or control chars).
pub fn is_valid_navigation_url(raw: &str) -> bool {
    if raw != raw.trim() || raw.chars().any(char::is_control) {
        return false;
    }
    let web = |url: url::Url| matches!(url.scheme(), "http" | "https") && url.has_host();
    raw == "about:blank" || (raw.contains("://") && url::Url::parse(raw).is_ok_and(web))
}

fn validate_command(method: &str, params: &Value) -> Result<(), String> {
    if !CdpMethodPolicy::allows(method) {
        return Err(format!(
            "CDP policy blocked {method:?}. Use a supported tab command such as \
             Page.navigate, Runtime.evaluate, DOM.querySelector or Input.dispatchMouseEvent."
        ));
    }
    if !params.is_object() {
        return Err(format!("{method} requires a params object"));
    }
    let set_to_other_than =
        |name: &str, value: bool| params.get(name).is_some_and(|given| *given != value);
    match method {
        // Chromium would otherwise render arbitrarily large images.
        "Page.captureScreenshot"
            if params.get("clip").is_some()
                || set_to_other_than("captureBeyondViewport", false)
                || set_to_other_than("fromSurface", true) =>
        {
            Err("Page.captureScreenshot only supports the visible tab viewport".into())
        }
        "Page.reload" if params.get("scriptToEvaluateOnLoad").is_some() => Err(
            "Page.reload does not admit a script on load. Use Runtime.evaluate separately.".into(),
        ),
        "Page.navigate" => {
            let raw = params["url"]
                .as_str()
                .ok_or("Page.navigate requires params.url")?;
            if is_valid_navigation_url(raw) {
                Ok(())
            } else {
                Err(
                    "Page.navigate requires an absolute http:// or https:// URL or about:blank"
                        .into(),
                )
            }
        }
        _ => Ok(()),
    }
}

/// Names an evaluation that failed to parse, the only failure that is safe to
/// send again. A page can throw the same text after acting, but then Chromium
/// reports a stack.
fn parse_error(method: &str, details: &Value) -> Option<&'static str> {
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

/// A failure Chromium reports inside a successful reply.
fn failure(method: &str, result: &Value) -> Option<String> {
    if method == "Page.navigate" {
        if result["isDownload"] == true {
            return Some("Page.navigate returned a download instead of a page".into());
        }
        if let Some(error) = result["errorText"].as_str().filter(|text| !text.is_empty()) {
            return Some(format!("Page.navigate failed: {error}"));
        }
    }
    let details = result.get("exceptionDetails")?;
    let exception = &details["exception"];
    let reason = [
        &exception["description"],
        &exception["value"],
        &details["text"],
    ]
    .iter()
    .find_map(|text| text.as_str())
    .and_then(|text| text.lines().next())
    .unwrap_or("JavaScript exception");
    let line = details["lineNumber"]
        .as_u64()
        .map(|line| format!(" at line {}", line + 1));
    Some(format!(
        "{method} threw{}: {}",
        line.unwrap_or_default(),
        reason.chars().take(500).collect::<String>()
    ))
}

fn blocked(dialog: &Dialog) -> ToolResult {
    let message = format!(
        "A {} dialog is blocking this tab. Use Page.handleJavaScriptDialog with accept:true or \
         false.",
        dialog.kind
    );
    BrowserRefusal::new(BrowserRefusalCode::BrowserActionUnavailable, message)
        .with_detail(json!({"dialog":{
            "present": true,
            "kind": dialog.kind,
            "dialog_id": format!("dialog-{}", dialog.id),
            "resolvable": true,
        }}))
        .to_tool_result()
}

impl BrowserCdpTool {
    async fn send(&self, args: &Value, method: &str) -> Result<ToolResult, BrowserRefusal> {
        let arg = |name: &str| args[name].as_str().unwrap_or_default();
        let caller = match caller(args) {
            Ok(caller) => caller,
            Err(error) => return Ok(error),
        };
        let params = args.get("params").cloned().unwrap_or_else(|| json!({}));
        if let Err(reason) = validate_command(method, &params) {
            return Ok(ToolResult::error(reason));
        }
        let foreground = match foreground(args) {
            Ok(foreground) => foreground,
            Err(error) => return Ok(error),
        };
        let (target, tab) = self
            .engine
            .tab(&caller.session, arg("target_id"), arg("tab_id"))?;
        let activates = method == "Page.bringToFront"
            || method.starts_with("Input.")
                && !target.embedded
                && self.engine.platform.input_activates();
        if activates && !foreground {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BackgroundUnavailable,
                format!("{method} may activate the browser. Foreground delivery requires host approval."),
            ));
        }
        let (conn, page) = (&target.conn, tab.page.as_str());
        let session = conn.page_session(page).await.map_err(|error| {
            if conn.is_closed() {
                return BrowserRefusal::binding_stale("the browser closed");
            }
            let message = format!("tab {} is no longer open: {error}", tab.tab_id);
            BrowserRefusal::new(BrowserRefusalCode::BrowserTabNotFound, message)
        })?;
        let pages = conn.pages();
        let commands = pages.commands(page);
        let _turn = commands.lock().await;
        self.engine.authorize_origin(&target, &tab).await?;
        let before = pages.settled(page, None).await;
        let dialog = pages.dialog(page);
        let handling = method == "Page.handleJavaScriptDialog";
        let full_tree = method == "Accessibility.getFullAXTree" && params == json!({});
        let result = match (&dialog, handling) {
            (Some(open), false) => return Ok(blocked(open)),
            (None, true) => {
                return Ok(ToolResult::error(
                    "Page.handleJavaScriptDialog: no open dialog on this tab",
                ))
            }
            (Some(open), true) => {
                let result = conn.call(Some(&session), method, params).await;
                if result.is_ok() {
                    pages.dialog_handled(page, open.id);
                }
                result
            }
            (None, false) => match conn.call_until_dialog(page, &session, method, params).await {
                Ok(result) => result,
                Err(open) => return Ok(blocked(&open)),
            },
        };
        // Evaluated code and input can replace the document as well as
        // Page.navigate, so the events decide whether one did.
        let interrupted = result
            .as_ref()
            .is_err_and(|error| error.is::<ContextGone>());
        let after = pages.settled(page, before.filter(|_| interrupted)).await;
        let result = match result {
            Ok(result) => result,
            Err(_) if interrupted && after > before => {
                return Ok(ToolResult::text("ok").with_structured(json!({
                    "status":"ok", "nav_epoch":after, "interrupted_by_navigation":true
                })))
            }
            Err(error) => return Ok(ToolResult::error(error.to_string())),
        };
        if let Some(message) = failure(method, &result) {
            let error = ToolResult::error(message);
            return Ok(match parse_error(method, &result["exceptionDetails"]) {
                Some(code) => error.with_structured(json!({"code":code})),
                None => error,
            });
        }
        let mut receipt = json!({"status":"ok", "nav_epoch":after});
        if full_tree && hides_a_frame(&result) {
            if let Some(viewer) = pdf_viewer_tree(conn, &session).await {
                receipt["pdf_viewer"] = viewer;
            }
        }
        receipt["result"] = result;
        Ok(ToolResult::text("ok").with_structured(receipt))
    }
}

#[async_trait]
impl Tool for BrowserCdpTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        ownership(&self.engine, adapter == "browser_bound_input", args)
    }

    async fn protected_resource_scope(
        &self,
        adapter: &str,
        args: &Value,
    ) -> Result<Option<Value>, ProtectedResourceScopeError> {
        match adapter {
            "browser_bound_input" => Ok(Some(tab_scope(&self.engine, args).await?)),
            _ => Ok(None),
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        for name in ["target_id", "tab_id"] {
            if let Err(error) = args.require_str(name) {
                return error;
            }
        }
        let method = match args.require_str("method") {
            Ok(method) => method,
            Err(error) => return error,
        };
        match self.send(&args, &method).await {
            Ok(result) => result,
            Err(refusal) => refusal.to_tool_result(),
        }
    }
}

/// Whether an accessibility tree is a frame around a document it leaves out.
fn hides_a_frame(tree: &Value) -> bool {
    let named = |node: &Value| {
        node["name"]["value"]
            .as_str()
            .is_some_and(|name| !name.is_empty())
    };
    tree["nodes"].as_array().is_some_and(|nodes| {
        nodes.iter().any(|node| node["role"]["value"] == "Iframe") && !nodes.iter().any(named)
    })
}

/// Chromium's PDF viewer draws in the process of an extension frame. Read its
/// tree when the tab shows a PDF and that frame is the only one.
async fn pdf_viewer_tree(conn: &CdpConnection, session: &str) -> Option<Value> {
    let tree = conn
        .call(Some(session), "Page.getFrameTree", json!({}))
        .await
        .ok()?;
    if tree["frameTree"]["frame"]["mimeType"] != "application/pdf" {
        return None;
    }
    let auto_attach = |on: bool| {
        let params = json!({"autoAttach":on, "waitForDebuggerOnStart":false, "flatten":true});
        conn.call(Some(session), "Target.setAutoAttach", params)
    };
    let mut events = conn.subscribe();
    auto_attach(true).await.ok()?;
    let mut frames = std::iter::from_fn(|| events.try_recv().ok()).filter(|event| {
        event.method == "Target.attachedToTarget"
            && event.session_id.as_deref() == Some(session)
            && event.params["targetInfo"]["type"] == "iframe"
    });
    let viewer = match (frames.next(), frames.next()) {
        (Some(frame), None)
            if frame.params["targetInfo"]["url"]
                .as_str()
                .is_some_and(|url| url.starts_with("chrome-extension://")) =>
        {
            let (method, limit) = ("Accessibility.getFullAXTree", Duration::from_millis(750));
            let viewer = frame.params["sessionId"].as_str();
            conn.call_with_timeout(viewer, method, json!({}), limit)
                .await
                .ok()
        }
        _ => None,
    };
    // Also detaches the frame's session.
    let _ = auto_attach(false).await;
    viewer
}

// ── Authorization facts for the dispatcher ──────────────────────────────

fn runtime_session(session: &str) -> String {
    current_dispatch_authorization_context().map_or_else(
        || session.to_owned(),
        |context| context.runtime_session_key(session),
    )
}

fn ownership(engine: &BrowserEngine, applies: bool, args: &Value) -> ProtectedResourceOwnership {
    let session = args["session"].as_str().unwrap_or_default();
    let runtime = runtime_session(session);
    // A tab command's browser comes from its binding, never from its caller.
    let pid = match args.get("target_id") {
        Some(id) => engine
            .target(&runtime, id.as_str().unwrap_or_default())
            .map_or(None, |target| Some(target.pid)),
        None => args["pid"].as_i64(),
    };
    let owned = |pid| engine.owns_browser(&runtime, pid) || engine.owns_browser(session, pid);
    if applies && !session.is_empty() && pid.is_some_and(owned) {
        ProtectedResourceOwnership::DriverOwned
    } else {
        ProtectedResourceOwnership::UserOwned
    }
}

/// What an approval of a command on this tab covers.
async fn tab_scope(
    engine: &BrowserEngine,
    args: &Value,
) -> Result<Value, ProtectedResourceScopeError> {
    let given = |name: &str| {
        args[name]
            .as_str()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| format!("the browser operation requires {name}"))
    };
    let session = runtime_session(given("session")?);
    let (target, tab) = engine.tab(&session, given("target_id")?, given("tab_id")?)?;
    let live = engine.live_url(&target, &tab).await?;
    let navigates = args["method"] == "Page.navigate";
    let requested = match args["params"]["url"].as_str().filter(|_| navigates) {
        Some(url) if url.to_ascii_lowercase().starts_with("about:") => Some("about:".to_owned()),
        Some(url) => Some(
            url::Url::parse(url)
                .map_err(|_| "the destination URL is invalid")?
                .origin()
                .ascii_serialization(),
        ),
        None if navigates => return Err("browser navigation requires a destination URL".into()),
        None => None,
    };
    Ok(json!({
        "kind": "authenticated_browser_tab",
        "target_id": target.id,
        "tab_id": tab.tab_id,
        "pid": target.pid,
        "cdp_target_id": tab.page,
        "live_origin": origin_scope(&live)?,
        "requested_origin": requested,
        "action_class": if navigates { "navigation" } else { "tab_cdp" },
    }))
}

fn origin_scope(raw: &str) -> Result<String, String> {
    if raw == "about:blank" {
        return Ok(raw.to_owned());
    }
    let url = url::Url::parse(raw).map_err(|_| "the tab's current address is invalid")?;
    let origin = url.origin().ascii_serialization();
    if origin != "null" {
        return Ok(origin);
    }
    // Documents without an origin, such as files, must not share an approval,
    // and the approver should not see the whole address.
    Ok(format!("{}:sha256:{:x}", url.scheme(), Sha256::digest(raw)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn navigation_takes_only_absolute_web_addresses() {
        let navigate = |url| validate_command("Page.navigate", &json!({"url":url}));
        for url in [
            "https://example.test/",
            "HTTP://example.test",
            "about:blank",
        ] {
            assert_eq!(navigate(url), Ok(()), "{url}");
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
            assert!(navigate(url).is_err(), "{url}");
        }
        assert!(validate_command("Page.navigate", &json!({})).is_err());
    }

    #[test]
    fn commands_stay_inside_the_tab() {
        for (method, params, allowed) in [
            ("Runtime.evaluate", json!({}), true),
            ("Runtime.evaluate", json!([]), false),
            ("Network.getCookies", json!({}), false),
            ("Page.reload", json!({"ignoreCache":true}), true),
            ("Page.reload", json!({"scriptToEvaluateOnLoad":"1"}), false),
            (
                "Page.captureScreenshot",
                json!({"format":"png", "fromSurface":true, "captureBeyondViewport":false}),
                true,
            ),
            (
                "Page.captureScreenshot",
                json!({"fromSurface":false}),
                false,
            ),
            (
                "Page.captureScreenshot",
                json!({"captureBeyondViewport":true}),
                false,
            ),
            ("Page.captureScreenshot", json!({"clip":{}}), false),
        ] {
            let valid = validate_command(method, &params).is_ok();
            assert_eq!(valid, allowed, "{method} {params}");
        }
    }

    #[test]
    fn failures_inside_a_reply_are_reported() {
        let navigate = |reply| failure("Page.navigate", &reply);
        assert_eq!(
            navigate(json!({"errorText":"net::ERR_ABORTED"})).unwrap(),
            "Page.navigate failed: net::ERR_ABORTED"
        );
        assert!(navigate(json!({"isDownload":true})).is_some());
        assert!(navigate(json!({"frameId":"f", "errorText":""})).is_none());
        let threw = json!({"exceptionDetails":{"text":"Uncaught", "lineNumber":1,
            "exception":{"description":"TypeError: no match\n at fn()"}}});
        assert_eq!(
            failure("Runtime.evaluate", &threw).unwrap(),
            "Runtime.evaluate threw at line 2: TypeError: no match"
        );
    }

    #[test]
    fn only_code_that_never_ran_is_named_a_parse_error() {
        let illegal = "SyntaxError: Illegal return statement";
        let mut details = json!({"exception":{"description":illegal}});
        assert_eq!(
            parse_error("Runtime.evaluate", &details),
            Some("illegal_return")
        );
        assert_eq!(parse_error("Runtime.callFunctionOn", &details), None);
        details["stackTrace"] = json!({"callFrames":[]});
        assert_eq!(parse_error("Runtime.evaluate", &details), None);
    }

    #[test]
    fn an_origin_scope_never_shows_an_address() {
        let scope = |url| origin_scope(url).unwrap();
        assert_eq!(
            scope("https://a.test:8443/x?token=1"),
            "https://a.test:8443"
        );
        assert_eq!(scope("about:blank"), "about:blank");
        let file = scope("file:///home/me/secret.html");
        assert!(file.starts_with("file:sha256:") && !file.contains("secret"));
        assert_ne!(file, scope("file:///home/me/other.html"));
        assert!(origin_scope("not a url").is_err());
    }
}
