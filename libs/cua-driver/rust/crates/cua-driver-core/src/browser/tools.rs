// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `browser_prepare`, `get_browser_state` and `browser_cdp`: one tool type
//! that parses the arguments, asks the engine and formats its answer.

use super::cdp::{CdpConnection, CdpMethodPolicy, Dialog};
use super::observe::Observation;
use super::session::{refuse, BrowserEngine, BrowserRefusalCode as Code};
use super::session::{Caller, IsolatedProfile, Preparation, Prepared};
use crate::capture_runtime::CaptureService;
use crate::protocol::ToolResult;
use crate::tool_args::ArgsExt;
use crate::wire::ToolDef;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::Duration;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    State,
    Prepare,
    Cdp,
}

pub(crate) fn definitions() -> [ToolDef; 3] {
    [Kind::State.def(), Kind::Prepare.def(), Kind::Cdp.def()]
}

// ── Definitions ─────────────────────────────────────────────────────────

fn string(description: &str) -> Value {
    json!({"type":"string", "description":description})
}

fn integer(description: &str) -> Value {
    json!({"type":"integer", "description":description})
}

fn delivery_mode(description: &str) -> Value {
    json!({"type":"string", "enum":["background", "foreground"], "default":"background",
        "description":description})
}

fn session_schema() -> Value {
    let shared = cua_driver_contract::MULTI_CALL_SESSION_DESCRIPTION;
    string(&format!(
        "{shared} Browser targets and tabs belong to the resolved lifecycle session."
    ))
}

impl Kind {
    fn def(self) -> ToolDef {
        let object = |properties: Value, required: &[&str], open: bool| {
            json!({"type":"object", "properties":properties, "required":required,
                "additionalProperties":open})
        };
        let (name, description, input_schema) = match self {
            Self::State => (
                "get_browser_state",
                STATE_TEXT,
                object(
                    json!({
                        "pid": integer("Native browser process id."),
                        "window_id": integer("Native window id owned by pid."),
                        "tab_id": string("Inspect this tab of the bound window. Defaults to the active tab."),
                        "include_snapshot":{"type":"boolean","default":false,"description":"Read the indexed Chrome accessibility tree, with viewport CSS bounds and DOM references when available."},
                        "query":{"type":"string","maxLength":super::MAX_VIEW_QUERY_CHARS,"description":"Filter accessible roles, names and descriptions by case-insensitive text. Separate alternatives with |. Implies include_snapshot."},
                        "include_screenshot":{"type":"boolean","default":false,"description":"Capture the visible page via CDP and return a session capture_id and coordinate_space."},
                        "region":crate::wire::region_schema("Clip the screenshot to a rectangle in viewport CSS pixels. Requires include_screenshot."),
                        "refresh_target_id": string("Refresh this exact binding and retain ids for tabs still in the same window."),
                        "session": session_schema(),
                    }),
                    &["pid", "window_id"],
                    false,
                ),
            ),
            Self::Prepare => (
                "browser_prepare",
                PREPARE_TEXT,
                // Some hosts reject anyOf/oneOf/allOf at this level, so the
                // call itself checks which fields go together.
                object(
                    json!({
                        "pid": integer("Browser process id to prepare. Required except for a driver-owned isolated_new/isolated_named launch with allow_launch=true."),
                        "window_id": integer("Exact native window approval anchor; required for strategy.kind=existing_profile."),
                        "allow_launch": {"type":"boolean", "description":"Allow a separate driver-owned isolated Chromium process to be launched (default false)."},
                        "profile": {
                            "type": "object",
                            "description": "Driver-owned isolated Chromium profile to launch with allow_launch=true. mode=isolated_new creates a fresh throwaway profile; mode=isolated_named reuses the named driver-owned profile. Never an existing user profile.",
                            "properties": {
                                "mode": {"type":"string", "enum":["isolated_new", "isolated_named"]},
                                "name": string("Required only for isolated_named; 1-64 path-safe ASCII characters."),
                            },
                            "required": ["mode"],
                            "additionalProperties": false
                        },
                        "strategy": {
                            "type": "object",
                            "description": "Attach to an already-running browser instead of launching one. Pass an object, {\"kind\":\"existing_profile\"}, not a string. kind=existing_profile attaches to the user's running profile at pid/window_id under the runtime's profile authorization.",
                            "properties": {"kind": {"type":"string", "enum":["existing_profile"]}},
                            "required": ["kind"],
                            "additionalProperties": false
                        },
                        "delivery_mode": delivery_mode("Existing-profile attachment only. background (default) refuses with background_unavailable, before any visible effect, where the browser's own prompt would come in front of the user's app. foreground accepts that, for a screen nobody else is using or when the user agreed."),
                        "session": session_schema(),
                    }),
                    &[],
                    true,
                ),
            ),
            Self::Cdp => (
                "browser_cdp",
                CDP_TEXT,
                object(
                    json!({
                        "target_id": string("Opaque browser target id minted by get_browser_state (session-scoped; never a CDP id)."),
                        "tab_id": string("Opaque tab id from get_browser_state (session-scoped)."),
                        "method": string("CDP method name (e.g. Page.navigate, Runtime.evaluate)."),
                        "params": {"type":"object", "description":"Parameters for this tab command.", "additionalProperties":true},
                        "session": session_schema(),
                        "delivery_mode": delivery_mode("background (default) refuses trusted input where it would activate the browser window, including Linux Chromium and macOS Chromium configurations whose trusted route cannot stay in the background. foreground accepts that activation, for a browser whose window nobody else is using (for example inside a sandbox)."),
                    }),
                    &["target_id", "tab_id", "method"],
                    false,
                ),
            ),
        };
        ToolDef {
            name: name.into(),
            description: description.into(),
            input_schema,
            read_only: self == Self::State,
            destructive: self == Self::Prepare,
            idempotent: self == Self::State,
            open_world: self != Self::State,
        }
    }
}

const STATE_TEXT: &str = "Bind a native browser window by pid and window_id. Returns a session-scoped target_id and tabs with tab_id, title, URL and active state. Use browser_cdp on an exact binding. If setup is required, follow refusal.detail.next_call to browser_prepare and retry.";

const PREPARE_TEXT: &str = "Attach the browser tools to a browser. For a page in the user's \
    running Chromium browser, call it once with pid, window_id, session and strategy \
    {\"kind\":\"existing_profile\"} when get_browser_state refuses with \
    browser_consent_required or browser_requires_setup, then call get_browser_state \
    again and act with browser_cdp. It attaches, or refuses with nothing changed and \
    says why. The user must have turned remote debugging on in that browser \
    (chrome://inspect/#remote-debugging), and may have to allow the connection there; \
    the driver never changes that setting or answers for them. Attaching to a \
    user's profile also requires --grant existing-profile or approval from the embedding host. \
    To launch a separate browser instead, pass allow_launch:true and profile \
    {\"mode\":\"isolated_new\"}: it uses a fresh driver-owned profile, never the \
    user's, and ends with the session (see lifecycle in the result). With pid, the \
    copy uses that process's executable; without it, an installed Chrome, Edge, Brave \
    or Chromium. An app that already offers a DevTools endpoint is reported as \
    prepared with no side effects. When a window is already ready and uniquely bound \
    (and get_browser_state is permitted), the result also includes target_id, \
    window_id, and tabs so you can call browser_cdp directly without an extra \
    get_browser_state call.";

const CDP_TEXT: &str = "Send one policy-filtered Chrome DevTools Protocol command to an \
    exactly bound tab. Page.navigate accepts HTTP, HTTPS or about:blank. \
    Runtime.evaluate executes JavaScript with the page's privileges.";

// ── Shared arguments ────────────────────────────────────────────────────

pub(super) fn invalid_arguments(tool: &str, detail: &str) -> ToolResult {
    let code = json!({"code":"invalid_arguments", "tool":tool, "detail":detail});
    ToolResult::error(format!("{tool}: {detail}")).with_structured(code)
}

fn foreground(args: &Value) -> Result<bool, ToolResult> {
    match args["delivery_mode"].as_str() {
        None => Ok(false),
        Some(mode) if mode.eq_ignore_ascii_case("background") => Ok(false),
        Some(mode) if mode.eq_ignore_ascii_case("foreground") => Ok(true),
        Some(other) => Err(ToolResult::error(format!(
            "delivery_mode must be \"background\" or \"foreground\", got {other:?}"
        ))),
    }
}

pub(crate) struct BrowserCommand(Caller, Action);
enum Action {
    State(i64, u64, Observation),
    Prepare(Preparation, bool),
    Cdp(TabTarget, String, Value, bool),
}
impl BrowserCommand {
    pub(crate) fn decode(
        name: &str,
        args: &Value,
        session: &str,
        owner: &str,
        client: std::sync::Arc<crate::driver::Client>,
        policies: crate::policy::Policies,
        host: bool,
    ) -> Result<Self, ToolResult> {
        let caller = Caller {
            session: session.to_owned(),
            transport: Some(owner.to_owned()),
            client,
            policies,
            until: None,
            origin: None,
            approved: false,
            host,
        };
        let action = match name {
            "get_browser_state" => {
                let invalid = |detail: &str| invalid_arguments("get_browser_state", detail);
                let (Some(pid), Some(window_id)) = (args.opt_i64("pid"), args.opt_u64("window_id"))
                else {
                    return Err(invalid("pass pid and window_id of a native browser window"));
                };
                Action::State(pid, window_id, Observation::decode(args)?)
            }
            "browser_prepare" => {
                let invalid = |detail: &str| invalid_arguments("browser_prepare", detail);
                let given = |name: &str| args.get(name).filter(|value| !value.is_null());
                let profile = given("profile").map(|value| serde_json::from_value(value.clone()));
                let profile: Option<IsolatedProfile> = profile.transpose().map_err(|error| {
                    invalid(&format!("invalid browser profile request: {error}"))
                })?;
                let strategy = given("strategy");
                if strategy.is_some_and(|strategy| *strategy != json!({"kind":"existing_profile"}))
                {
                    return Err(invalid(
                "invalid browser preparation strategy. Pass an object: \"strategy\": {\"kind\": \
                 \"existing_profile\"}, with pid and window_id from list_windows.",
            ));
                }
                let allow_launch = args.bool_or("allow_launch", false);
                let launches = strategy.is_none() && profile.is_some() && allow_launch;
                let pid = match args.get("pid") {
                    None if launches => None,
                    _ if strategy.is_some() => args.opt_i64("pid"),
                    _ => Some(args.require_i64("pid")?),
                };
                let persists = matches!(profile, Some(IsolatedProfile::IsolatedNamed { .. }));
                let foreground = foreground(args)?;
                let window_id = args.opt_u64("window_id");
                let existing =
                    match (strategy, pid, window_id, &profile) {
                        (None, ..) => None,
                        (_, Some(pid), Some(window_id), None) if !allow_launch => {
                            Some((pid, window_id))
                        }
                        _ => return Err(invalid(
                            "strategy existing_profile needs the pid and window_id of the running \
                     browser, and no profile or allow_launch",
                        )),
                    };
                let ask = Preparation {
                    pid,
                    window_id,
                    existing,
                    profile,
                    allow_launch,
                    foreground,
                };
                Action::Prepare(ask, persists)
            }
            _ => {
                let target = TabTarget::new(
                    args.require_str("target_id")?,
                    args.require_str("tab_id")?,
                    args,
                );
                let method = args.require_str("method")?;
                let params = args.get("params").cloned().unwrap_or_else(|| json!({}));
                validate_command(&method, &params).map_err(ToolResult::error)?;
                let foreground = foreground(args)?;
                Action::Cdp(target, method, params, foreground)
            }
        };
        Ok(Self(caller, action))
    }
    pub(crate) fn existing_profile(&self) -> bool {
        matches!(&self.1, Action::Prepare(p, _) if p.existing.is_some())
    }
    pub(crate) fn tab(&self) -> Option<&TabTarget> {
        match &self.1 {
            Action::Cdp(target, ..) => Some(target),
            _ => None,
        }
    }
    pub(crate) fn approved(&mut self, until: Option<std::time::Instant>, origin: Option<String>) {
        self.0.approved = true;
        self.0.until = until;
        self.0.origin = origin;
    }
}
impl BrowserEngine {
    pub(crate) async fn run(
        &self,
        BrowserCommand(caller, action): BrowserCommand,
        captures: &CaptureService,
    ) -> ToolResult {
        match action {
            Action::State(pid, window, observation) => {
                self.state(caller, pid, window, observation, captures).await
            }
            Action::Prepare(ask, persists) => self.prepare_browser(caller, ask, persists).await,
            Action::Cdp(target, method, params, foreground) => {
                self.cdp(
                    caller,
                    target.target,
                    target.tab,
                    &method,
                    params,
                    foreground,
                )
                .await
            }
        }
        .unwrap_or_else(|r| r)
    }
    async fn state(
        &self,
        caller: Caller,
        pid: i64,
        window_id: u64,
        observation: Observation,
        captures: &CaptureService,
    ) -> Result<ToolResult, ToolResult> {
        let window = self
            .bind(
                &caller,
                pid,
                window_id,
                observation.refresh_target_id.as_deref(),
            )
            .await?;
        let (id, tabs) = (&window.id, &window.tabs);
        let mut text = format!("bound target {id} (exact) with {} tab(s)", tabs.len());
        for tab in tabs {
            let active = json!(tab.active);
            text += &format!(
                "\ntab_id={} active={active} title={:?}",
                tab.tab_id, tab.title
            );
        }
        let mut binding = json!({
            "status": "ok",
            "mode": "bind",
            "target_id": id,
            "binding_quality": "exact",
            "binding_route": if window.embedded { "embedded_single_page" } else { "native_cdp_window" },
            "endpoint_access_class": window.access,
            "mutation_allowed": true,
            "native_title": window.title,
            "tabs": tabs,
        });
        let image = observation
            .read(self, &caller, &window, captures, &mut binding)
            .await?;
        if let Some(tab) = binding["tab_id"].as_str() {
            text.push_str(&format!("\nSelected tab_id={tab}"));
        }
        if let Some(snapshot) = binding["snapshot"].as_str() {
            text.push('\n');
            text.push_str(snapshot);
        }
        if let Some(id) = binding["capture_id"].as_str() {
            crate::window_state_view::append_capture_id(&mut text, id);
        }
        let mut result = ToolResult::text(text).with_structured(binding);
        result.content.extend(image);
        Ok(result)
    }

    async fn prepare_browser(
        &self,
        caller: Caller,
        ask: Preparation,
        persists: bool,
    ) -> Result<ToolResult, ToolResult> {
        let pid = ask.pid;
        let prepared = self.prepare(&caller, ask).await;
        let (prepared, window) = prepared.map_err(|refusal| {
            if refusal.code != Code::BackgroundUnavailable {
                return ToolResult::from(refusal);
            }
            crate::wire::browser_not_prepared(&refusal)
        })?;
        let (action, done, bound, next) = match prepared {
            Prepared::Already => (
                "already_prepared",
                "The app's DevTools endpoint is connected",
                "and bound",
                "",
            ),
            Prepared::Attached => (
                "attached_existing_profile",
                "Attached to the running browser",
                "and bound its window",
                " Bind its window with get_browser_state.",
            ),
            Prepared::Launched { .. } => (
                "launched_isolated_browser",
                "Launched a separate browser on a driver-owned profile",
                "and bound its window",
                " Find its window with list_windows, then bind it with get_browser_state.",
            ),
        };
        let message = match window {
            Some(_) => format!("{done} {bound}. Use target_id and tabs with browser_cdp."),
            None => format!("{done}.{next}"),
        };
        let mut result = json!({
            "status": "ok",
            "prepared": true,
            "action": action,
            "message": message,
            "prepared_pid": pid,
            "side_effects": {"launched_browser":false, "created_profile":false},
        });
        if let Some(window) = window {
            result["window_id"] = json!(window.window_id);
            result["target_id"] = json!(window.id);
            result["tabs"] = json!(window.tabs);
        }
        if let Prepared::Launched {
            pid,
            created_profile,
        } = prepared
        {
            result["prepared_pid"] = json!(pid);
            result["side_effects"] =
                json!({"launched_browser":true, "created_profile":created_profile});
            let owner = caller.transport.as_deref().unwrap_or(&caller.session);
            let ttl = crate::session::DEFAULT_SESSION_IDLE_TTL;
            let session = crate::session::session_snapshot(&caller.session, owner, ttl);
            if let Some(session) = session.filter(|session| !session.ending) {
                result["lifecycle"] = json!({
                    "owner": "session",
                    "idle_expires_in_seconds": session.idle_ttl.as_secs(),
                    "process_ends_with_session": true,
                    "profile_persists_after_session": persists,
                });
            }
        }
        Ok(ToolResult::text(format!("browser_prepare: {message}")).with_structured(result))
    }

    async fn cdp(
        &self,
        caller: Caller,
        target: String,
        tab: String,
        method: &str,
        params: Value,
        foreground: bool,
    ) -> Result<ToolResult, ToolResult> {
        let (window, tab) = self.tab(&caller.session, &target, &tab)?;
        let input = method.starts_with("Input.") && !window.embedded;
        let activates = input && self.platform.input_activates();
        if (activates || method == "Page.bringToFront") && !foreground {
            let message = format!(
                "{method} may activate the browser. Foreground delivery requires host approval."
            );
            return Err(refuse(Code::BackgroundUnavailable, message).into());
        }
        let cdp = &window.cdp;
        let page = cdp.page(&tab.target).await.map_err(|error| {
            if cdp.is_closed() {
                return refuse(
                    Code::BrowserBindingStale,
                    "the browser closed; call list_windows for a current browser window",
                );
            }
            let message = format!(
                "tab {} is no longer open: {error}. Call get_browser_state for current tabs",
                tab.tab_id
            );
            refuse(Code::BrowserTabNotFound, message)
        })?;
        let _turn = page.turn.lock().await;
        self.authorize_origin(&caller, cdp, &tab).await?;
        let before = page.settled(None).await;
        let full_tree = method == "Accessibility.getFullAXTree" && params == json!({});
        let result = match (page.dialog(), method == "Page.handleJavaScriptDialog") {
            (Some(open), false) => return Err(blocked(&open)),
            (None, true) => {
                let message = "Page.handleJavaScriptDialog: no open dialog on this tab";
                return Err(ToolResult::error(message));
            }
            (Some(open), true) => {
                let result = cdp.call(Some(&page.session), method, params).await;
                if result.is_ok() {
                    page.dialog_handled(open.id);
                }
                result
            }
            (None, false) => cdp
                .call_until_dialog(&page, method, params)
                .await
                .map_err(|open| blocked(&open))?,
        };
        // Evaluated code and input can replace the document as well as
        // Page.navigate, so the events decide whether one did.
        let interrupted = result.as_ref().is_err_and(|error| error.document_gone());
        let after = page.settled(before.filter(|_| interrupted)).await;
        let mut receipt = json!({"status":"ok", "nav_epoch":after});
        let result = match result {
            Ok(result) => result,
            Err(_) if interrupted && after > before => {
                receipt["interrupted_by_navigation"] = json!(true);
                return Ok(ToolResult::text("ok").with_structured(receipt));
            }
            Err(error) => return Err(ToolResult::error(error.to_string())),
        };
        if let Some(message) = failure(method, &result) {
            let error = ToolResult::error(message);
            return Err(match parse_error(method, &result["exceptionDetails"]) {
                Some(code) => error.with_structured(json!({"code":code})),
                None => error,
            });
        }
        if full_tree && hides_a_frame(&result) {
            if let Some(viewer) = pdf_viewer_tree(cdp, &page.session).await {
                receipt["pdf_viewer"] = viewer;
            }
        }
        receipt["result"] = result;
        Ok(ToolResult::text("ok").with_structured(receipt))
    }
}

// ── Tab commands ────────────────────────────────────────────────────────

/// Whether a tab may be sent to `raw`: an absolute web address or about:blank.
pub fn is_valid_navigation_url(raw: &str) -> bool {
    let web = |url: url::Url| matches!(url.scheme(), "http" | "https") && url.has_host();
    let exact = raw == raw.trim() && !raw.chars().any(char::is_control);
    raw == "about:blank" || exact && raw.contains("://") && url::Url::parse(raw).is_ok_and(web)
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
pub(super) fn failure(method: &str, result: &Value) -> Option<String> {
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

pub(super) fn blocked(dialog: &Dialog) -> ToolResult {
    let kind = &dialog.kind;
    let message = format!(
        "A {kind} dialog is blocking this tab. Use Page.handleJavaScriptDialog with accept:true or \
         false."
    );
    let id = format!("dialog-{}", dialog.id);
    refuse(Code::BrowserActionUnavailable, message)
        .with_detail(
            json!({"dialog":{"present":true, "kind":kind, "dialog_id":id, "resolvable":true}}),
        )
        .into()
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

/// The identifiers needed to check an authenticated tab. Keep the page
/// address out of the result, including for a navigation.
pub(crate) struct TabTarget {
    target: String,
    tab: String,
    destination: Result<Option<String>, &'static str>,
}

impl TabTarget {
    fn new(target: String, tab: String, args: &Value) -> Self {
        // Report navigation errors only after checking the live tab. The
        // requested address itself never needs to enter the approval scope.
        let destination = if args["method"] == "Page.navigate" {
            match args["params"]["url"].as_str() {
                Some(url) if url.to_ascii_lowercase().starts_with("about:") => {
                    Ok(Some("about:".into()))
                }
                Some(url) => url::Url::parse(url)
                    .map(|url| Some(url.origin().ascii_serialization()))
                    .map_err(|_| "the destination URL is invalid"),
                None => Err("browser navigation requires a destination URL"),
            }
        } else {
            Ok(None)
        };
        Self {
            target,
            tab,
            destination,
        }
    }

    // Host overrides don't use the native CDP argument validator. Missing
    // identities are refused by origins() after the resource checks.
    pub(crate) fn for_host(args: &Value) -> Self {
        Self::new(
            args.opt_str("target_id").unwrap_or_default(),
            args.opt_str("tab_id").unwrap_or_default(),
            args,
        )
    }

    pub(crate) async fn origins(
        &self,
        session: &str,
        engine: &BrowserEngine,
    ) -> Result<(String, Option<String>), String> {
        for (name, id) in [("target_id", &self.target), ("tab_id", &self.tab)] {
            if id.is_empty() {
                return Err(format!("the browser operation requires {name}"));
            }
        }
        let (window, tab) = engine
            .tab(session, &self.target, &self.tab)
            .map_err(|e| e.message)?;
        let live = engine
            .live_url(&window.cdp, &tab)
            .await
            .map_err(|e| e.message)?;
        let requested = self.destination.clone()?;
        Ok((origin_scope(&live)?, requested))
    }
}

pub(super) fn origin_scope(raw: &str) -> Result<String, String> {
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
