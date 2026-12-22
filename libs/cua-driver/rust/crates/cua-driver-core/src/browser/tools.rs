// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Browser state, preparation, navigation, input, and page-owned dialog tools.
//!
//! Schemas, annotations, and exact-or-refused semantics live here; OS
//! identity comes from the [`BrowserPlatform`] adapter; CDP mechanics
//! from [`super::engine`]. All structured outputs share the shape
//! `{"status": "ok" | "refused", ...}`.

use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::action_record::{
    effect_from_value_readback, ActionEffect, ActionEscalation, ActionEvidence,
    ActionExecutionRecord, ActualDelivery, EscalationKind, EvidenceKind,
};
use crate::protocol::{Content, ToolResult};
use crate::tool::{ProtectedResourceOwnership, Tool, ToolDef, ToolRegistry};
use crate::tool_args::ArgsExt;

use super::action_outcome::BrowserAction;
use super::cdp_ws::CdpConnection;
use super::download::BrowserDownloadTool;
use super::engine::{
    BrowserEngine, BrowserTabScreenshot, CaptureTabScreenshotError, TabScreenshotRequest,
    ViewportClip, DIALOG_SUBSCRIPTION_TIMEOUT,
};
use super::input::{confirm_ref_point, ref_point, refuse_in_focus_emulation, trusted_ref_point};
use super::motion_policy::BrowserMotionPolicy;
use super::platform::{
    BrowserVisualActionKind, PrepareAction, PrepareProfile, PrepareProfileMode, PrepareRequest,
    PrepareStrategy,
};
use super::pointer::BrowserPointerTool;
use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use super::session_schema as schema_session;
use super::store::BrowserActionKind;
use super::types::{BindingQuality, EndpointAccessClass};

/// Register the complete browser surface against one shared engine. Platform
/// crates call this from their `register_all` after constructing the
/// engine with their adapter.
pub fn register_browser_tools(engine: &Arc<BrowserEngine>, registry: &mut ToolRegistry) {
    registry.register(Box::new(GetBrowserStateTool::new(engine.clone())));
    registry.register(Box::new(BrowserPrepareTool::new(engine.clone())));
    registry.register(Box::new(BrowserNavigateTool::new(engine.clone())));
    registry.register(Box::new(BrowserMotionPolicyTool::new(engine.clone())));
    registry.register(Box::new(BrowserClickTool::new(engine.clone())));
    registry.register(Box::new(BrowserTypeTool::new(engine.clone())));
    registry.register(Box::new(BrowserSelectTool::new(engine.clone())));
    registry.register(Box::new(BrowserDialogTool::new(engine.clone())));
    registry.register(Box::new(BrowserSetInputFilesTool::new(engine.clone())));
    registry.register(Box::new(BrowserDownloadTool::new(engine.clone())));
    registry.register(Box::new(BrowserPointerTool::new(engine.clone())));
}

// ── Shared helpers ───────────────────────────────────────────────────────────

const DOM_CLICK_READBACK: &str = r#"function(key, lifetime) {
  const bounded = value => typeof value === 'string' ? value.slice(0, 512) : null;
  const attr = name => bounded(this.getAttribute(name));
  const state = {
    ariaPressed: attr('aria-pressed'),
    ariaSelected: attr('aria-selected'),
    ariaChecked: attr('aria-checked'),
    ariaExpanded: attr('aria-expanded'),
    ariaCurrent: attr('aria-current'),
    ariaDisabled: attr('aria-disabled'),
    disabled: 'disabled' in this ? Boolean(this.disabled) : null,
    checked: 'checked' in this ? Boolean(this.checked) : null,
    value: 'value' in this ? bounded(String(this.value)) : null,
    innerText: bounded(this.innerText)
  };
  const doc = this.ownerDocument;
  const href = doc && doc.location ? bounded(doc.location.href) : null;
  // Keep each click independent without a remote CDP handle or an extra
  // round trip. A non-enumerable JS property generates no DOM mutation.
  if (lifetime) {
    try {
      const view = doc.defaultView;
      const watch = { mutated: false };
      const observer = new view.MutationObserver(() => {
        watch.mutated = true;
        observer.disconnect();
      });
      // Also clean up on quiet pages, dialogs and interrupted dispatch.
      view.setTimeout(() => {
        observer.disconnect();
        delete this[key];
      }, lifetime);
      Object.defineProperty(this, key, { value: watch, configurable: true });
      for (const scope of new Set([doc, this.getRootNode()])) {
        observer.observe(scope, {
          subtree: true, childList: true, attributes: true, characterData: true
        });
      }
    } catch (_) { /* Target readback still works without a watch. */ }
  }
  return { state, href, mutated: Boolean(this[key]?.mutated) };
}"#;

const DOM_CLICK_READBACK_DEADLINE: Duration = Duration::from_millis(400);
/// The pre-click baseline gets a larger budget than the post-click polls: a
/// loaded Windows Edge can take longer than 400 ms to answer the first
/// `Runtime.callFunctionOn`, and a missed baseline turns a verifiable click
/// into "readback unavailable" for the whole action.
const DOM_CLICK_BASELINE_DEADLINE: Duration = Duration::from_millis(1_000);
const DOM_CLICK_READBACK_INTERVAL: Duration = Duration::from_millis(25);

struct DomClickObservation {
    effect: ActionEffect,
    readback_available: bool,
    /// The click's own handlers changed the page outside the target.
    page_changed: bool,
}

struct DomClickRead {
    state: Value,
    href: Value,
    page_mutated: bool,
}

async fn read_dom_click_state(
    conn: &CdpConnection,
    cdp: &str,
    object_id: &str,
    key: &str,
    baseline: bool,
) -> Option<DomClickRead> {
    let (budget, lifetime) = if baseline {
        (
            DOM_CLICK_BASELINE_DEADLINE,
            (DOM_CLICK_BASELINE_DEADLINE + DOM_CLICK_READBACK_DEADLINE).as_millis(),
        )
    } else {
        (DOM_CLICK_READBACK_DEADLINE, 0)
    };
    let reply = tokio::time::timeout(
        budget,
        conn.call(
            Some(cdp),
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": DOM_CLICK_READBACK,
                "arguments": [{ "value": key }, { "value": lifetime }],
                "returnByValue": true,
            }),
        ),
    )
    .await
    .ok()?
    .ok()?;
    let value = reply.pointer("/result/value")?;
    Some(DomClickRead {
        state: value
            .get("state")
            .filter(|state| state.is_object())?
            .clone(),
        href: value["href"].clone(),
        page_mutated: value["mutated"].as_bool().unwrap_or(false),
    })
}

async fn observe_dom_click(
    conn: &CdpConnection,
    cdp: &str,
    object_id: &str,
    key: &str,
    before: Option<DomClickRead>,
) -> DomClickObservation {
    let Some(before) = before else {
        return DomClickObservation {
            effect: effect_from_value_readback(false, false, false),
            readback_available: false,
            page_changed: false,
        };
    };
    let started = Instant::now();
    loop {
        if started.elapsed() >= DOM_CLICK_READBACK_DEADLINE {
            return DomClickObservation {
                effect: ActionEffect::Unverifiable,
                readback_available: true,
                page_changed: false,
            };
        }
        // The window only decides whether to start another read; each read
        // keeps a full budget. Clipping an in-flight read to the window's
        // remainder reported a slow-but-answering page as "readback
        // unavailable" instead of "state unchanged".
        if let Some(after) = read_dom_click_state(conn, cdp, object_id, key, false).await {
            // A document change can be unrelated to dispatch. It ends
            // polling but only target evidence confirms in this fallback.
            let changed = before.state != after.state;
            if changed || after.page_mutated || before.href != after.href {
                return DomClickObservation {
                    effect: if changed {
                        ActionEffect::Confirmed
                    } else {
                        ActionEffect::Unverifiable
                    },
                    readback_available: true,
                    page_changed: false,
                };
            }
        } else {
            return DomClickObservation {
                effect: effect_from_value_readback(false, false, false),
                readback_available: false,
                page_changed: false,
            };
        }
        tokio::time::sleep(DOM_CLICK_READBACK_INTERVAL).await;
    }
}

fn click_readback_action_record(
    observation: &DomClickObservation,
    action: BrowserAction,
    delivery: ActualDelivery,
) -> ActionExecutionRecord {
    let mut builder = action.record(observation.effect).actual_delivery(delivery);
    if observation.readback_available {
        builder = builder.evidence(ActionEvidence {
            kind: EvidenceKind::BrowserReadback,
            detail: if observation.page_changed {
                "the click's own handlers changed the page outside the target".to_owned()
            } else if observation.effect == ActionEffect::Confirmed {
                "bounded semantic target state changed".to_owned()
            } else {
                "bounded semantic target state remained unchanged".to_owned()
            },
        });
    }
    if observation.effect != ActionEffect::Confirmed {
        builder = builder.escalation(ActionEscalation {
            kind: EscalationKind::RetryWithPageAction,
            detail: Some(if observation.readback_available {
                "bounded semantic target state remained unchanged; application effect is unverifiable"
                    .to_owned()
            } else {
                "semantic target readback was unavailable".to_owned()
            }),
        });
    }
    builder
        .build()
        .expect("DOM click action record must satisfy the stable contract")
}

/// The public caller session id, falling back to the daemon's internal mirror.
fn session_of(args: &Value) -> String {
    args.opt_str("session")
        .or_else(|| args.opt_str("_session_id"))
        .unwrap_or_else(|| "default".into())
}

/// Target/ref minting requires an explicit (non-default) session so the
/// capability namespace has a real owner whose end event cleans it up.
fn require_explicit_session(args: &Value) -> Result<String, ToolResult> {
    let sid = session_of(args);
    if sid.is_empty() || sid == "default" {
        return Err(ToolResult::error(
            "Browser targets and page refs are session-scoped capabilities — declare an \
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

fn schema_ref() -> Value {
    json!({
        "type": "string",
        "description": "Page element ref in the p<snapshot>:<index> namespace from \
            get_browser_state. Refs are invalidated by navigation and by newer \
            snapshots of the same tab."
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
    let pid = args.get("pid").and_then(Value::as_i64).or_else(|| {
        args.get("target_id")
            .and_then(Value::as_str)
            .and_then(|target_id| engine.store.get_target(&runtime_session, target_id).ok())
            .map(|target| target.pid)
    });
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
    tool_name: &str,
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
    let requested_origin = if tool_name == "browser_navigate" {
        let requested = args
            .get("url")
            .and_then(Value::as_str)
            .ok_or_else(|| "browser_navigate requires a destination URL".to_owned())?;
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
    let action_class = match tool_name {
        "get_browser_state" => "page_observation",
        "browser_navigate" => "navigation",
        "browser_dialog" => "page_dialog_resolution",
        _ => "page_input",
    };
    let mut resource = json!({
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
    });
    if tool_name == "browser_dialog" {
        resource["dialog_id"] = args.get("dialog_id").cloned().unwrap_or(Value::Null);
        resource["dialog_action"] = args.get("action").cloned().unwrap_or(Value::Null);
        resource["delivery_mode"] = Value::String(
            args.get("delivery_mode")
                .and_then(Value::as_str)
                .unwrap_or("background")
                .to_owned(),
        );
        resource["prompt_text_present"] =
            Value::Bool(args.get("prompt_text").and_then(Value::as_str).is_some());
    }
    Ok(Some(resource))
}

fn semantic_ref_value(listed: &super::engine::SemanticListedRef) -> Value {
    json!({
        "ref": listed.external,
        "role": listed.node.role,
        "name": listed.node.name,
        "value": listed.node.value,
        "states": listed.node.states,
        "actions": listed.node.actions.iter().map(|action| action.as_str()).collect::<Vec<_>>(),
        "frame": listed.node.frame.kind.as_str(),
        "visibility": listed.node.visibility.as_str(),
    })
}

fn with_tab_screenshot(mut result: ToolResult, screenshot: BrowserTabScreenshot) -> ToolResult {
    if let Some(structured) = result.structured_content.as_mut() {
        structured["screenshot"] = json!({
            "source": "cdp_tab",
            "scope": if screenshot.clip.is_some() { "clip" } else { "viewport" },
            "mime_type": screenshot.mime_type,
            "width": screenshot.width,
            "height": screenshot.height,
            "coordinate_space": "viewport_css_px",
            "viewport_css_width": screenshot.viewport_css_width,
            "viewport_css_height": screenshot.viewport_css_height,
            "pixel_to_css_scale_x": screenshot.pixel_to_css_scale_x,
            "pixel_to_css_scale_y": screenshot.pixel_to_css_scale_y,
            "tab_activation": "not_requested",
            "window_foregrounding": "not_requested",
        });
        if let Some(clip) = screenshot.clip {
            structured["screenshot"]["clip"] = json!({
                "x": clip.x,
                "y": clip.y,
                "width": clip.width,
                "height": clip.height,
            });
            structured["screenshot"]["clip_clamped"] = json!(clip.clamped);
        }
        structured["screenshot_width"] = json!(screenshot.width);
        structured["screenshot_height"] = json!(screenshot.height);
        structured["screenshot_mime_type"] = json!(screenshot.mime_type);
    }
    let image = if screenshot.mime_type == "image/jpeg" {
        Content::image_jpeg(screenshot.data_base64)
    } else {
        Content::image_png(screenshot.data_base64)
    };
    result.content.insert(0, image);
    result
}

/// Screenshot option fields of `get_browser_state`. They apply only to a
/// snapshot-mode call that sets `include_screenshot: true`.
const SCREENSHOT_OPTION_FIELDS: [&str; 4] = [
    "screenshot_format",
    "screenshot_quality",
    "max_image_dimension",
    "screenshot_clip",
];

/// Map a failed tab capture onto the tool's two error shapes.
fn capture_error_result(error: CaptureTabScreenshotError) -> ToolResult {
    match error {
        CaptureTabScreenshotError::InvalidArguments(detail) => {
            invalid_browser_state_arguments(detail)
        }
        CaptureTabScreenshotError::Refusal(refusal) => refusal.to_tool_result(),
    }
}

/// Validate `screenshot_clip`: exactly `x`, `y`, `width`, `height`, all
/// finite, with a non-negative origin and a positive size.
fn screenshot_clip(args: &Value) -> Result<Option<ViewportClip>, ToolResult> {
    let value = match args.get("screenshot_clip") {
        None | Some(Value::Null) => return Ok(None),
        Some(value) => value,
    };
    let shape = || {
        invalid_browser_state_arguments(format!(
            "screenshot_clip must be an object with exactly x, y, width, and height as \
             finite numbers, got {value}"
        ))
    };
    let fields = value.as_object().ok_or_else(shape)?;
    if fields.len() != 4 {
        return Err(shape());
    }
    let number = |key: &str| {
        fields
            .get(key)
            .and_then(Value::as_f64)
            .filter(|number| number.is_finite())
            .ok_or_else(shape)
    };
    let clip = ViewportClip {
        x: number("x")?,
        y: number("y")?,
        width: number("width")?,
        height: number("height")?,
    };
    if clip.x < 0.0 || clip.y < 0.0 || clip.width <= 0.0 || clip.height <= 0.0 {
        return Err(invalid_browser_state_arguments(format!(
            "screenshot_clip needs x >= 0, y >= 0, width > 0, and height > 0, got {value}"
        )));
    }
    Ok(Some(clip))
}

fn invalid_browser_state_arguments(detail: impl Into<String>) -> ToolResult {
    let detail = detail.into();
    ToolResult::error(format!("get_browser_state: {detail}")).with_structured(json!({
        "code": "invalid_arguments",
        "tool": "get_browser_state",
        "detail": detail,
    }))
}

/// Error for a call that completes neither mode. `get_browser_state` has two
/// modes that the top-level schema cannot express (Bedrock rejects
/// `anyOf`/`oneOf`), so the error names both.
fn missing_mode_arguments(args: &Value) -> ToolResult {
    let have = |field: &str| present(args, field);
    let provided: Vec<&str> = ["pid", "window_id", "target_id", "tab_id"]
        .into_iter()
        .filter(|field| have(field))
        .collect();
    let given = if provided.is_empty() {
        "none of pid, window_id, target_id, tab_id were provided".to_owned()
    } else {
        format!("got only {}", provided.join(", "))
    };
    let missing = if have("pid") || have("window_id") {
        let missing: Vec<&str> = ["pid", "window_id"]
            .into_iter()
            .filter(|field| {
                !(*field == "pid" && args.get("pid").is_some_and(Value::is_i64)
                    || *field == "window_id" && args.get("window_id").is_some_and(Value::is_u64))
            })
            .collect();
        format!(
            " Bind mode is missing a valid integer {}.",
            missing.join(" and ")
        )
    } else if have("tab_id") {
        " tab_id without a string target_id cannot select snapshot mode: add target_id \
         from the prior bind call."
            .to_owned()
    } else {
        String::new()
    };
    invalid_browser_state_arguments(format!(
        "{given}. Pass either bind mode: pid + window_id (native browser window), or \
         snapshot mode: target_id + tab_id (from a prior bind call).{missing}"
    ))
}

fn present(args: &Value, field: &str) -> bool {
    args.get(field).is_some_and(|value| !value.is_null())
}

fn screenshot_options_present(args: &Value) -> bool {
    SCREENSHOT_OPTION_FIELDS
        .iter()
        .any(|field| present(args, field))
}

/// Resolve the long-edge cap and encoding for a requested tab screenshot.
/// Omitted fields keep the native-resolution PNG.
fn screenshot_request(args: &Value) -> Result<TabScreenshotRequest, ToolResult> {
    let encoding = crate::image_utils::ScreenshotEncoding::from_args(
        "screenshot_format",
        args.get("screenshot_format"),
        "screenshot_quality",
        args.get("screenshot_quality"),
    )
    .map_err(invalid_browser_state_arguments)?;
    let max_dim = match args.get("max_image_dimension") {
        None | Some(Value::Null) => 0,
        Some(value) => value
            .as_u64()
            .and_then(|dim| u32::try_from(dim).ok())
            .ok_or_else(|| {
                invalid_browser_state_arguments(format!(
                    "max_image_dimension must be an integer from 0 to {}, got {value}",
                    u32::MAX
                ))
            })?,
    };
    Ok(TabScreenshotRequest {
        max_dim,
        encoding,
        clip: screenshot_clip(args)?,
    })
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
            description: "Read-only browser inspection. Mode 1 (bind): pass pid + \
                window_id of a native browser window to classify it, correlate it to \
                a CDP target (exact-or-refuse), and mint a session-scoped target id \
                plus tab ids. Mode 2 (snapshot): pass target_id + tab_id. Provide a complete \
                pair: (pid, window_id) OR (target_id, tab_id). The \
                dom_refs_v1 compatibility format returns composed DOM refs. \
                semantic_v2 joins accessibility, DOM, layout, and viewport state; \
                ranks visible content before retained/offscreen state; and returns a \
                semantic outline, typed action refs, content refs, scoped reads, and \
                opaque continuation. Never performs setup: a browser that is not \
                attached yet refuses with browser_consent_required or \
                browser_requires_setup, and detail.next_call names the browser_prepare call \
                that attaches it. Use this route for any web page in Chrome, Edge, Brave or Dia; \
                desktop pointer tools move the user's pointer."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pid": { "type": "integer", "description": "Native browser process id (bind mode)." },
                    "window_id": { "type": "integer", "description": "Native window id owned by pid (bind mode)." },
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "session": schema_session(),
                    "snapshot_format": {
                        "type": "string",
                        "enum": ["dom_refs_v1", "semantic_v2"],
                        "description": "Versioned snapshot contract. dom_refs_v1 remains the compatibility default."
                    },
                    "scope_ref": {
                        "type": "string",
                        "description": "Current semantic/content ref whose subtree should be observed."
                    },
                    "query": {
                        "type": "string",
                        "description": "Read-only semantic match over role, accessible name, and visible text."
                    },
                    "continuation": {
                        "type": "string",
                        "description": "Opaque continuation minted by an earlier semantic_v2 response."
                    },
                    "include_screenshot": {
                        "type": "boolean",
                        "default": false,
                        "description": "Capture the exact tab viewport through CDP without selecting the tab or foregrounding its native window. Snapshot mode only. The request refuses if capture cannot be completed."
                    },
                    "include_snapshot": {
                        "type": "boolean",
                        "default": true,
                        "description": "Snapshot mode only. false returns just the requested screenshot: no DOM walk, no refs, and the tab's current snapshot and refs stay valid. Requires include_screenshot:true; refuses with snapshot_format, scope_ref, query, or continuation."
                    },
                    "screenshot_format": {
                        "type": "string",
                        "enum": ["png", "jpeg"],
                        "description": "Encoding of the requested screenshot: \"png\" (default) or \"jpeg\". Requires include_screenshot:true."
                    },
                    "screenshot_quality": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 95,
                        "description": "JPEG quality, 1-95, with screenshot_format:\"jpeg\" only. Default 85."
                    },
                    "screenshot_clip": {
                        "type": "object",
                        "additionalProperties": false,
                        "required": ["x", "y", "width", "height"],
                        "properties": {
                            "x": { "type": "number", "minimum": 0, "description": "Left edge, CSS px from the viewport's left." },
                            "y": { "type": "number", "minimum": 0, "description": "Top edge, CSS px from the viewport's top." },
                            "width": { "type": "number", "description": "Width in CSS px, greater than 0." },
                            "height": { "type": "number", "description": "Height in CSS px, greater than 0." }
                        },
                        "description": "Capture only this region of the viewport, in viewport CSS pixels from its top-left corner (the space of pixel_to_css_scale_x/y and browser_pointer). A region running past the right or bottom edge is cut to the viewport and reported with clip_clamped:true. A region with no visible part refuses. Requires include_screenshot:true."
                    },
                    "max_image_dimension": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Long-edge cap for the requested screenshot, in pixels. Omitted or 0 returns the native viewport resolution. pixel_to_css_scale_x/y describe the delivered image. Requires include_screenshot:true."
                    },
                },
                "additionalProperties": true
            }),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        };
        Self { def, engine }
    }
}

impl GetBrowserStateTool {
    /// `include_snapshot: false`: capture the viewport without a DOM walk.
    /// The tab's stored snapshots are neither read nor replaced, so refs
    /// minted earlier stay resolvable.
    async fn screenshot_only(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
        request: TabScreenshotRequest,
    ) -> ToolResult {
        match self
            .engine
            .capture_tab_screenshot(session, target_id, tab_id, request)
            .await
        {
            Ok(screenshot) => with_tab_screenshot(
                ToolResult::text(format!(
                    "screenshot of {tab_id} (no snapshot taken; existing refs unchanged)"
                ))
                .with_structured(json!({
                    "status": "ok",
                    "mode": "screenshot",
                    "target_id": target_id,
                    "tab_id": tab_id,
                })),
                screenshot,
            ),
            Err(error) => capture_error_result(error),
        }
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

    async fn protected_resource_scope(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> Result<Option<Value>, crate::tool::ProtectedResourceScopeError> {
        if adapter_id == "private_observation"
            && args.get("target_id").and_then(Value::as_str).is_some()
        {
            browser_protected_resource_scope(&self.engine, args, "get_browser_state").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let include_screenshot = match args.get("include_screenshot") {
            None => false,
            Some(Value::Bool(include)) => *include,
            Some(_) => {
                return ToolResult::error(
                    "Field include_screenshot has wrong type: expected boolean",
                )
            }
        };
        let include_snapshot = match args.get("include_snapshot") {
            None | Some(Value::Null) => None,
            Some(Value::Bool(include)) => Some(*include),
            Some(_) => {
                return ToolResult::error("Field include_snapshot has wrong type: expected boolean")
            }
        };
        // Snapshot mode: target_id (+ tab_id) — uses existing capabilities.
        if let Some(target_id) = args.opt_str("target_id") {
            let session = match require_explicit_session(&args) {
                Ok(s) => s,
                Err(e) => return e,
            };
            let tab_id = match args.opt_str("tab_id") {
                Some(t) => t,
                None => {
                    return BrowserRefusal::new(
                        BrowserRefusalCode::BrowserTabRequired,
                        "snapshot mode requires both target_id and tab_id, but tab_id is missing \
                         or is not a string: pass the tab_id returned by the prior bind call alongside target_id. \
                         get_browser_state takes either bind mode (pid + window_id) or \
                         snapshot mode (target_id + tab_id)",
                    )
                    .to_tool_result()
                }
            };
            if screenshot_options_present(&args) && !include_screenshot {
                return invalid_browser_state_arguments(
                    "screenshot_format, screenshot_quality, max_image_dimension, and \
                     screenshot_clip apply only with include_screenshot: true",
                );
            }
            let screenshot = match screenshot_request(&args) {
                Ok(request) => request,
                Err(error) => return error,
            };
            if include_snapshot == Some(false) {
                if !include_screenshot {
                    return invalid_browser_state_arguments(
                        "include_snapshot: false requires include_screenshot: true",
                    );
                }
                if ["snapshot_format", "scope_ref", "query", "continuation"]
                    .iter()
                    .any(|field| present(&args, field))
                {
                    return invalid_browser_state_arguments(
                        "snapshot_format, scope_ref, query, and continuation cannot be combined \
                         with include_snapshot: false",
                    );
                }
                return self
                    .screenshot_only(&session, &target_id, &tab_id, screenshot)
                    .await;
            }
            let snapshot_format = args
                .opt_str("snapshot_format")
                .unwrap_or_else(|| "dom_refs_v1".into());
            if snapshot_format != "dom_refs_v1" && snapshot_format != "semantic_v2" {
                return ToolResult::error(format!(
                    "snapshot_format must be \"dom_refs_v1\" or \"semantic_v2\", got {snapshot_format:?}"
                ));
            }
            if snapshot_format == "dom_refs_v1"
                && (args.opt_str("scope_ref").is_some()
                    || args.opt_str("query").is_some()
                    || args.opt_str("continuation").is_some())
            {
                return ToolResult::error(
                    "scope_ref, query, and continuation require snapshot_format=\"semantic_v2\"",
                );
            }
            if snapshot_format == "semantic_v2" {
                let snapshot = match self
                    .engine
                    .snapshot_tab_semantic(
                        &session,
                        &target_id,
                        &tab_id,
                        args.opt_str("scope_ref").as_deref(),
                        args.opt_str("query").as_deref(),
                        args.opt_str("continuation").as_deref(),
                    )
                    .await
                {
                    Ok(outcome) => {
                        let refs = outcome
                            .refs
                            .iter()
                            .map(semantic_ref_value)
                            .collect::<Vec<_>>();
                        let content_refs = outcome
                            .content_refs
                            .iter()
                            .map(semantic_ref_value)
                            .collect::<Vec<_>>();
                        ToolResult::text(format!(
                            "semantic snapshot p{} of {}: {} action ref(s), {} content ref(s)",
                            outcome.snapshot_id,
                            outcome.url,
                            refs.len(),
                            content_refs.len()
                        ))
                        .with_structured(json!({
                            "status": "ok",
                            "mode": "snapshot",
                            "target_id": target_id,
                            "tab_id": tab_id,
                            "snapshot": {
                                "id": format!("p{}", outcome.snapshot_id),
                                "format": "semantic_v2",
                                "complete": outcome.complete,
                                "scope": outcome.scope,
                                "selected_nodes": outcome.selected_nodes,
                                "total_nodes": outcome.total_nodes,
                                "node_budget": super::semantic::DEFAULT_SEMANTIC_NODE_BUDGET,
                                "omitted": {
                                    "css_hidden": outcome.omissions.css_hidden,
                                    "offscreen": outcome.omissions.offscreen,
                                    "page_occluded": outcome.omissions.page_occluded,
                                    "no_layout": outcome.omissions.no_layout,
                                    "unknown": outcome.omissions.unknown,
                                    "budget": outcome.omissions.budget,
                                    "unprovable_frame": outcome.omissions.unprovable_frame,
                                    "not_rendered": outcome.omissions.not_rendered,
                                },
                                "continuation": outcome.continuation,
                                "hint": (outcome.omissions.not_rendered > 0).then_some("Chrome has not rendered this background tab, so this tree is partial. Bring the tab to the front in the browser, then re-run get_browser_state; observation never activates tabs."),
                            },
                            "page": {
                                "url": outcome.url,
                                "title": outcome.title,
                            },
                            "outline": outcome.outline,
                            "refs": refs,
                            "content_refs": content_refs,
                            "oopif": {
                                "status": outcome.oopif.as_str(),
                                "frames": outcome.oopif.frames(),
                            },
                        }))
                    }
                    Err(refusal) => return refusal.to_tool_result(),
                };
                if include_screenshot {
                    return match self
                        .engine
                        .capture_tab_screenshot(&session, &target_id, &tab_id, screenshot)
                        .await
                    {
                        Ok(screenshot) => with_tab_screenshot(snapshot, screenshot),
                        Err(error) => capture_error_result(error),
                    };
                }
                return snapshot;
            }
            let snapshot = match self
                .engine
                .snapshot_tab(&session, &target_id, &tab_id)
                .await
            {
                Ok(outcome) => {
                    let ref_list: Vec<Value> = outcome
                        .refs
                        .iter()
                        .map(|(ext, entry)| {
                            json!({
                                "ref": ext,
                                "node": entry.node_name,
                                "label": entry.label,
                                "frame": entry.frame.kind.as_str(),
                            })
                        })
                        .collect();
                    ToolResult::text(format!(
                        "snapshot p{} of {}: {} interactive element(s)",
                        outcome.snapshot_id,
                        outcome.url,
                        ref_list.len()
                    ))
                    .with_structured(json!({
                        "status": "ok",
                        "mode": "snapshot",
                        "target_id": target_id,
                        "tab_id": tab_id,
                        "snapshot_id": format!("p{}", outcome.snapshot_id),
                        "url": outcome.url,
                        "refs": ref_list,
                        "truncated": outcome.truncated,
                        "oopif": {
                            "status": outcome.oopif.as_str(),
                            "frames": outcome.oopif.frames(),
                        },
                    }))
                }
                Err(refusal) => return refusal.to_tool_result(),
            };
            if include_screenshot {
                return match self
                    .engine
                    .capture_tab_screenshot(&session, &target_id, &tab_id, screenshot)
                    .await
                {
                    Ok(screenshot) => with_tab_screenshot(snapshot, screenshot),
                    Err(error) => capture_error_result(error),
                };
            }
            return snapshot;
        }

        // Bind mode: pid + window_id. Binding never captures, so a capture
        // request refuses instead of silently returning no image.
        if include_screenshot {
            return invalid_browser_state_arguments(
                "include_screenshot requires snapshot mode: call get_browser_state \
                 again with the returned target_id and tab_id",
            );
        }
        if screenshot_options_present(&args) {
            return invalid_browser_state_arguments(
                "screenshot_format, screenshot_quality, max_image_dimension, and \
                 screenshot_clip require snapshot mode with include_screenshot: true",
            );
        }
        if include_snapshot.is_some() {
            return invalid_browser_state_arguments(
                "include_snapshot applies only in snapshot mode (target_id + tab_id)",
            );
        }
        let (pid, window_id) = match (
            args.get("pid").and_then(Value::as_i64),
            args.get("window_id").and_then(Value::as_u64),
        ) {
            (Some(pid), Some(window_id)) => (pid, window_id),
            _ => return missing_mode_arguments(&args),
        };
        let session = match require_explicit_session(&args) {
            Ok(s) => s,
            Err(e) => return e,
        };

        let transport_session = args.opt_str("_transport_session_id");
        match self
            .engine
            .bind_native(&session, transport_session.as_deref(), pid, window_id)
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
                get_browser_state again and act with browser_click, browser_type or \
                browser_pointer. It attaches, or refuses with nothing changed and says why. \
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
    let snapshot = crate::session::session_snapshot(
        session,
        owner_transport,
        crate::session::DEFAULT_SESSION_IDLE_TTL,
    )
    .filter(|snapshot| !snapshot.ending)?;
    Some(json!({
        "owner": "session",
        "idle_expires_in_seconds": snapshot.idle_ttl.as_secs(),
        "process_ends_with_session": true,
        "profile_persists_after_session": mode == PrepareProfileMode::IsolatedNamed,
    }))
}

// ── browser_motion_policy ────────────────────────────────────────────────────

pub struct BrowserMotionPolicyTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserMotionPolicyTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_motion_policy".into(),
            description: "Apply or clear the standard prefers-reduced-motion media \
                emulation for one exactly-bound driver-owned browser tab. This is an \
                explicit experimental performance/accessibility policy: it does not \
                inject CSS, freeze timers, video, canvas, or WebGL, and refuses \
                existing user profiles in v0."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "session": schema_session(),
                    "mode": {
                        "type": "string",
                        "enum": ["reduce", "default"],
                        "description": "reduce emulates prefers-reduced-motion: reduce; default clears the emulated media-feature override."
                    }
                },
                "required": ["target_id", "tab_id", "mode"],
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: true,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for BrowserMotionPolicyTool {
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
            browser_protected_resource_scope(&self.engine, args, "browser_motion_policy").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id, mode) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("mode"),
        ) {
            (Ok(target), Ok(tab), Ok(mode)) => (target, tab, mode),
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => return error,
        };
        let motion_policy = match BrowserMotionPolicy::parse(&mode) {
            Ok(policy) => policy,
            Err(error) => return ToolResult::error(error),
        };
        let session = match require_explicit_session(&args) {
            Ok(session) => session,
            Err(error) => return error,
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
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await
        {
            Ok(validated) => validated,
            Err(refusal) => return refusal.to_tool_result(),
        };

        if validated.record.endpoint_access_class != EndpointAccessClass::DriverOwned {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "browser_motion_policy v0 is limited to driver-owned isolated browser tabs; existing user profiles and embedded applications are unchanged",
            )
            .with_detail(json!({
                "reason": "motion_policy_driver_owned_only",
                "endpoint_access_class": validated.record.endpoint_access_class,
                "requested_mode": mode,
            }))
            .to_tool_result();
        }

        // Chromium keeps an emulation override only while the session that
        // set it stays attached, and revalidation attaches a fresh session
        // per call. The session that set this tab's override stays its holder,
        // even after a failed call that may have applied it, until a clear
        // succeeds or the session is gone, and both modes go to it.
        let conn = &validated.conn;
        let cdp_target_id = &validated.tab.cdp_target_id;
        let send = |cdp_session: String| async move {
            let sent = conn
                .call(
                    Some(&cdp_session),
                    "Emulation.setEmulatedMedia",
                    motion_policy.cdp_params(),
                )
                .await;
            let gone = sent.as_ref().is_err_and(is_session_not_found);
            if gone || (sent.is_ok() && motion_policy == BrowserMotionPolicy::Default) {
                conn.clear_media_override_session(cdp_target_id, &cdp_session);
            }
            (sent.map(|_| ()), gone)
        };
        let applied = match (motion_policy, conn.media_override_session(cdp_target_id)) {
            (BrowserMotionPolicy::Default, None) => Ok(()),
            (BrowserMotionPolicy::Default, Some(holder)) => match send(holder).await {
                // The holder's session ended, taking its override along.
                (Err(_), true) => Ok(()),
                (result, _) => result,
            },
            (BrowserMotionPolicy::Reduce, holder) => {
                let on_holder = match holder {
                    Some(holder) => match send(holder).await {
                        (Err(_), true) => None,
                        (result, _) => Some(result),
                    },
                    None => None,
                };
                match on_holder {
                    Some(result) => result,
                    None => {
                        // Recorded before sending, so a detach during the
                        // call removes it again.
                        conn.set_media_override_session(cdp_target_id, &validated.cdp_session);
                        send(validated.cdp_session.clone()).await.0
                    }
                }
            }
        };

        match applied {
            Ok(()) => ToolResult::text(format!("browser motion policy for {tab_id}: {mode}"))
                .with_structured(json!({
                    "status": "ok",
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "mode": mode,
                    "prefer_reduced_motion": motion_policy.prefers_reduced_motion(),
                    "browser_generation": validated.record.generation,
                    "scope": "driver_owned_tab",
                    "css_injected": false,
                })),
            Err(error) => ToolResult::error(format!("Emulation.setEmulatedMedia failed: {error}")),
        }
    }
}

/// Chromium's answer for a command on a session that no longer exists.
fn is_session_not_found(error: &anyhow::Error) -> bool {
    error.to_string().contains("(-32001)")
}

// ── browser_navigate ─────────────────────────────────────────────────────────

pub struct BrowserNavigateTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserNavigateTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_navigate".into(),
            description: "Navigate one tab of an exactly-bound browser target to a \
                new URL (http/https/about only). Refused for heuristic bindings. \
                Navigation invalidates all p<snapshot>:<index> refs for the tab."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "url": { "type": "string", "description": "Destination URL (http:, https:, or about:)." },
                    "session": schema_session(),
                },
                "required": ["target_id", "tab_id", "url"],
                "additionalProperties": true
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for BrowserNavigateTool {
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
            browser_protected_resource_scope(&self.engine, args, "browser_navigate").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id, url) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("url"),
        ) {
            (Ok(t), Ok(tab), Ok(u)) => (t, tab, u),
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return e,
        };
        let session = match require_explicit_session(&args) {
            Ok(s) => s,
            Err(e) => return e,
        };
        let lower = url.to_ascii_lowercase();
        if !(lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("about:"))
        {
            return ToolResult::error(format!(
                "browser_navigate only accepts http/https/about URLs, got: {url}"
            ));
        }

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
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await
        {
            Ok(v) => v,
            Err(refusal) => return refusal.to_tool_result(),
        };

        match validated
            .conn
            .call(
                Some(&validated.cdp_session),
                "Page.navigate",
                json!({ "url": url }),
            )
            .await
        {
            Ok(result) => {
                if let Some(err_text) = result.get("errorText").and_then(Value::as_str) {
                    return ToolResult::error(format!("navigation failed: {err_text}"));
                }
                // Refs die with the old document.
                self.engine
                    .store
                    .invalidate_tab_snapshots(&session, &target_id, &tab_id);
                ToolResult::text(format!("navigated {tab_id} to {url}")).with_structured(json!({
                    "status": "ok",
                    "target_id": target_id,
                    "tab_id": tab_id,
                    "url": url,
                    "refs_invalidated": true,
                }))
            }
            Err(e) => ToolResult::error(format!("Page.navigate failed: {e}")),
        }
    }
}

// ── browser_click ────────────────────────────────────────────────────────────

pub struct BrowserClickTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserClickTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_click".into(),
            description: "Click a page element (by ref) or viewport coordinates in an \
                exactly-bound tab. Default route is trusted hardware-like input \
                (Input.dispatchMouseEvent), and refuses where that route cannot \
                preserve standalone-browser background posture unless \
                delivery_mode=\"foreground\" accepts that the browser window may \
                activate (including Linux Chromium configurations whose trusted route cannot stay in the background; \
                for example a browser inside a sandbox). \
                input_route=\"dom_event\" (synthetic pointer and mouse \
                down/up/click sequence at the element's center, ref required) is used only when explicitly requested; \
                it proves dispatch, not control activation, because trust-gated \
                controls may ignore synthetic events. If a click's handler opens a \
                page-owned JavaScript dialog, on either route, the call returns at once with a \
                dialog block (present, kind, dialog_id) to pass to browser_dialog. \
                Refused while a page-owned dialog is open on the tab, and for \
                heuristic bindings."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "session": schema_session(),
                    "ref": schema_ref(),
                    "x": { "type": "number", "description": "Viewport x (CSS px) — alternative to ref." },
                    "y": { "type": "number", "description": "Viewport y (CSS px) — alternative to ref." },
                    "delivery_mode": schema_delivery_mode(),
                    "input_route": {
                        "type": "string",
                        "enum": ["trusted", "dom_event"],
                        "description": "\"trusted\" (default): Input.dispatchMouseEvent. \
                            It refuses rather than foregrounding a standalone browser. \
                            \"dom_event\": synthetic full-background DOM click, only \
                            when explicitly requested. Its effect is confirmed when the \
                            target's own state changes or the click's handlers change \
                            the page; otherwise refresh page state and verify the \
                            expected postcondition."
                    },
                },
                "required": ["target_id", "tab_id"],
                "additionalProperties": true
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for BrowserClickTool {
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
            browser_protected_resource_scope(&self.engine, args, "browser_click").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let action = BrowserAction::pointer(&args);
        action.finish(self.run(args, action).await)
    }
}

impl BrowserClickTool {
    async fn run(&self, args: Value, action: BrowserAction) -> Result<ToolResult, BrowserRefusal> {
        let (target_id, tab_id) = match (args.require_str("target_id"), args.require_str("tab_id"))
        {
            (Ok(t), Ok(tab)) => (t, tab),
            (Err(e), _) | (_, Err(e)) => return Ok(e),
        };
        let session = match require_explicit_session(&args) {
            Ok(s) => s,
            Err(e) => return Ok(e),
        };
        let route = args
            .opt_str("input_route")
            .unwrap_or_else(|| "trusted".into());
        if route != "trusted" && route != "dom_event" {
            return Ok(ToolResult::error(format!(
                "input_route must be \"trusted\" or \"dom_event\", got {route:?}"
            )));
        }
        let ext_ref = args.opt_str("ref");
        let coords = match (args.opt_f64("x"), args.opt_f64("y")) {
            (Some(x), Some(y)) => Some((x, y)),
            (None, None) => None,
            _ => return Ok(ToolResult::error("pass both x and y, or neither")),
        };
        if ext_ref.is_none() && coords.is_none() {
            return Ok(ToolResult::error(
                "browser_click needs a ref or x/y coordinates",
            ));
        }
        if route == "dom_event" && ext_ref.is_none() {
            return Ok(ToolResult::error("input_route=dom_event requires a ref"));
        }
        let foreground = match parse_delivery_mode(&args) {
            Ok(f) => f,
            Err(e) => return Ok(ToolResult::error(e)),
        };

        // Resolve the ref BEFORE revalidation? No — revalidate first so a
        // stale binding refuses before we touch the page at all.
        let _mutation = self
            .engine
            .lock_mutation(&session, &target_id, &tab_id)
            .await?;
        let validated = self
            .engine
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await?;
        if route == "trusted" && !foreground && validated.record.cdp_window_id.is_some() {
            if let Some(limitation) = self
                .engine
                .platform
                .standalone_trusted_input_background_limitation()
            {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserInputTrustUnavailable,
                    format!(
                        "{limitation}; use input_route=\"dom_event\" with a ref for a synthetic full-background click, or delivery_mode=\"foreground\" to accept that the browser window may activate"
                    ),
                )
                .with_detail(json!({
                    "requested_route": "trusted",
                    "limitation": limitation,
                    "alternative_route": "dom_event",
                    "alternative_requires_ref": true,
                    "alternative_delivery_mode": "foreground",
                    "trusted_delivery_attempted": false,
                })));
            }
        }

        // A page-owned dialog blocks the renderer, so any frame revalidation
        // below would wait out its timeout. Refuse before touching the page.
        if let Some(open) = validated
            .conn
            .dialog_state(validated.tab.cdp_target_id.as_str())
        {
            let remedy = if open.detached {
                "its CDP session was detached, so browser_dialog cannot resolve it; close it in the browser"
            } else {
                "resolve it with browser_dialog before clicking"
            };
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!(
                    "a {} dialog is already open on the exact tab; {remedy}",
                    open.kind
                ),
            )
            .with_detail(json!({ "dialog": dialog_block(&open) })));
        }

        // Ref path: re-prove the ref's frame/document identity and get
        // the session (tab or contained OOPIF child) its node lives in.
        let (backend_node_id, frame_kind, cdp_session) = match &ext_ref {
            Some(r) => {
                let entry = self
                    .engine
                    .store
                    .resolve_ref(&session, &target_id, &tab_id, r)?;
                if entry.semantic && !entry.actions.contains(&BrowserActionKind::Click) {
                    return Err(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserActionUnavailable,
                        format!("semantic ref {r} does not declare the click action"),
                    ));
                }
                let frame_session = self
                    .engine
                    .frame_session_for_mutation(
                        &session,
                        &target_id,
                        &tab_id,
                        &validated,
                        &entry.frame,
                    )
                    .await?;
                (
                    Some(entry.backend_node_id),
                    Some(entry.frame.kind.as_str()),
                    frame_session,
                )
            }
            None => (None, None, validated.cdp_session.clone()),
        };

        let conn = &validated.conn;
        let cdp = cdp_session.as_str();
        let cdp_target_id = validated.tab.cdp_target_id.as_str();

        // dom_event route: explicit opt-in only.
        if route == "dom_event" {
            let backend = backend_node_id.expect("checked above");
            let resolved = match conn
                .call(
                    Some(cdp),
                    "DOM.resolveNode",
                    json!({ "backendNodeId": backend }),
                )
                .await
            {
                Ok(v) => v,
                Err(_) => {
                    return Err(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserRefStale,
                        "the ref's node no longer resolves in the live page",
                    ))
                }
            };
            let object_id = match resolved
                .get("object")
                .and_then(|o| o.get("objectId"))
                .and_then(Value::as_str)
            {
                Some(o) => o.to_owned(),
                None => {
                    return Err(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserRefStale,
                        "the ref's node has no live object in the page",
                    ))
                }
            };
            // Cursor feedback is best-effort and visual-only. A missing box
            // must not turn a valid DOM-event action into a refusal.
            if let Ok((x, y)) = ref_point(conn, cdp, backend).await {
                self.engine
                    .visualize_browser_action(
                        &session,
                        &validated,
                        cdp,
                        x,
                        y,
                        BrowserVisualActionKind::Click,
                    )
                    .await;
            }
            let key = uuid::Uuid::new_v4().to_string();
            let before = read_dom_click_state(conn, cdp, &object_id, &key, true).await;
            let click = conn.call(
                Some(cdp),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": DOM_EVENT_CLICK_SEQUENCE,
                    "awaitPromise": true,
                    "returnByValue": true,
                }),
            );
            // A sequence that threw counts nothing: its handlers' mutations
            // may not include the click's.
            let outcome = match call_until_dialog(conn, cdp_target_id, click).await {
                Ok(Ok(reply)) if reply.get("exceptionDetails").is_none() => Ok(reply
                    .pointer("/result/value/pageMutations")
                    .and_then(Value::as_u64)
                    .unwrap_or(0)),
                Ok(Ok(_)) | Err(_) => Ok(0),
                Ok(Err(error)) => Err(error),
            };
            return match (outcome, conn.dialog_state(cdp_target_id)) {
                (Ok(count), None) => {
                    let page_changed = count > 0;
                    let observation = if page_changed {
                        DomClickObservation {
                            effect: ActionEffect::Confirmed,
                            readback_available: true,
                            page_changed,
                        }
                    } else {
                        observe_dom_click(conn, cdp, &object_id, &key, before).await
                    };
                    let text = match observation.effect {
                        ActionEffect::Confirmed if observation.page_changed => format!(
                            "dispatched synthetic DOM click on {} in {tab_id}; its own handlers \
                             changed the page outside the target",
                            ext_ref.as_deref().unwrap_or("?")
                        ),
                        ActionEffect::Confirmed => format!(
                            "dispatched synthetic DOM click on {} in {tab_id}; bounded semantic \
                             readback confirmed a target-state change",
                            ext_ref.as_deref().unwrap_or("?")
                        ),
                        _ if observation.readback_available => format!(
                            "dispatched synthetic DOM click on {} in {tab_id}; bounded semantic \
                             target state remained unchanged; application effect is unverifiable. \
                             Refresh page state and verify the expected postcondition",
                            ext_ref.as_deref().unwrap_or("?")
                        ),
                        _ => format!(
                            "dispatched synthetic DOM click on {} in {tab_id}; application effect \
                             not verified because semantic target readback was unavailable. Refresh \
                             page state and verify the expected postcondition",
                            ext_ref.as_deref().unwrap_or("?")
                        ),
                    };
                    let action_record = click_readback_action_record(
                        &observation,
                        action,
                        ActualDelivery::Background,
                    );
                    Ok(ToolResult::text(text).with_action_record(action_record))
                }
                (Ok(_), Some(open)) => {
                    let text = format!(
                        "dispatched synthetic DOM click on {} in {tab_id}; its handler opened \
                         a {} dialog that is blocking the page. Inspect and resolve it with \
                         browser_dialog (dialog_id {}) before any other action on this tab",
                        ext_ref.as_deref().unwrap_or("?"),
                        open.kind,
                        dialog_capability_id(open.generation)
                    );
                    // The dialog blocks the renderer, so no readback can run.
                    Ok(ToolResult::text(text)
                        .with_structured(json!({
                            "status": "ok",
                            "effect": "unverifiable",
                            "route": "dom_event",
                            "target_id": target_id,
                            "tab_id": tab_id,
                            "ref": ext_ref,
                            "frame": frame_kind,
                            "dialog": dialog_block(&open),
                        }))
                        .with_action_record(action.opened_dialog(ActualDelivery::Background)))
                }
                (Err(e), _) => Ok(ToolResult::error(format!("DOM click failed: {e}"))),
            };
        }

        // Trusted route: resolve a click point, then Input.dispatchMouseEvent.
        // A ref's point must hit-test to the ref, or the event lands elsewhere.
        let (x, y) = match (backend_node_id, coords) {
            (Some(backend), _) => trusted_ref_point(conn, cdp, backend).await?,
            (None, Some(pt)) => pt,
            (None, None) => unreachable!("validated above"),
        };

        self.engine
            .visualize_browser_action(
                &session,
                &validated,
                cdp,
                x,
                y,
                BrowserVisualActionKind::Click,
            )
            .await;

        // A ref-targeted trusted click gets the same bounded target readback
        // as the dom_event route, so a press that misses its target is not
        // reported like one that toggled it. Coordinate clicks have no node.
        let readback_object = match backend_node_id {
            Some(backend) => conn
                .call(
                    Some(cdp),
                    "DOM.resolveNode",
                    json!({ "backendNodeId": backend }),
                )
                .await
                .ok()
                .and_then(|resolved| {
                    resolved
                        .pointer("/object/objectId")
                        .and_then(Value::as_str)
                        .map(str::to_owned)
                }),
            None => None,
        };
        let key = uuid::Uuid::new_v4().to_string();
        let before = match readback_object.as_deref() {
            Some(object_id) => read_dom_click_state(conn, cdp, object_id, &key, true).await,
            None => None,
        };
        let ref_targeted = backend_node_id.is_some();

        if let Err(error) = conn
            .call(
                Some(cdp),
                "Emulation.setFocusEmulationEnabled",
                json!({ "enabled": true }),
            )
            .await
        {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                format!(
                    "the target tab could not enter CDP focus emulation for trusted input: {error}"
                ),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        if let Some(backend) = backend_node_id {
            if let Err(refusal) = confirm_ref_point(conn, cdp, backend, (x, y)).await {
                return Err(refuse_in_focus_emulation(conn, cdp, refusal).await);
            }
        }

        let mut delivery_error = None;
        let mut opened = None;
        for (event_type, click_count) in [("mousePressed", 1), ("mouseReleased", 1)] {
            let press = conn.call(
                Some(cdp),
                "Input.dispatchMouseEvent",
                json!({
                    "type": event_type,
                    "x": x,
                    "y": y,
                    "button": "left",
                    "clickCount": click_count,
                }),
            );
            match call_until_dialog(conn, cdp_target_id, press).await {
                Ok(Ok(_)) => {}
                Ok(Err(error)) => {
                    delivery_error = Some(error);
                    break;
                }
                // Still send the release after a mousedown dialog, so the
                // page is not left with the button held.
                Err(open) => opened = Some(open),
            }
        }
        let opened = opened.or_else(|| conn.dialog_state(cdp_target_id));
        let unfocus = json!({ "enabled": false });
        let cleanup_error = if opened.is_some() {
            // The blocked renderer applies this once the dialog closes, and
            // only then replies, so send it without waiting for the reply.
            let _ = conn
                .call_with_timeout(
                    Some(cdp),
                    "Emulation.setFocusEmulationEnabled",
                    unfocus,
                    std::time::Duration::from_millis(50),
                )
                .await;
            None
        } else {
            conn.call(Some(cdp), "Emulation.setFocusEmulationEnabled", unfocus)
                .await
                .err()
        };
        if let Some(error) = delivery_error {
            // Trusted input is the contract; we never silently fall back to
            // synthetic events. Focus emulation has already been unwound.
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                format!(
                    "trusted Input route failed ({error}) — re-run with \
                     input_route=\"dom_event\" to explicitly request a synthetic click"
                ),
            ));
        }
        if let Some(error) = cleanup_error {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                format!(
                    "trusted click was acknowledged but CDP focus emulation could not be restored ({error}); delivery is unknown and must not be retried automatically"
                ),
            )
            .with_detail(json!({ "delivery": "unknown", "retryable": false })));
        }
        let delivery = if foreground {
            ActualDelivery::Foreground
        } else {
            ActualDelivery::Background
        };
        let mut structured = json!({
            "status": "ok",
            "route": "trusted",
            "delivery_mode": if foreground { "foreground" } else { "background" },
            "target_id": target_id,
            "tab_id": tab_id,
            "ref": ext_ref,
            "frame": frame_kind,
            "x": x,
            "y": y,
        });
        let Some(open) = opened else {
            let text = format!("clicked ({x:.0}, {y:.0}) in {tab_id}");
            if !ref_targeted {
                let action_record = action
                    .unverifiable(delivery)
                    .build()
                    .expect("a coordinate click record satisfies the stable contract");
                return Ok(ToolResult::text(text)
                    .with_structured(structured)
                    .with_action_record(action_record));
            }
            let observation = match readback_object.as_deref() {
                Some(object_id) => observe_dom_click(conn, cdp, object_id, &key, before).await,
                None => DomClickObservation {
                    effect: effect_from_value_readback(false, false, false),
                    readback_available: false,
                    page_changed: false,
                },
            };
            let text = match observation.effect {
                ActionEffect::Confirmed => {
                    format!("{text}; bounded semantic readback confirmed a target-state change")
                }
                _ if observation.readback_available => format!(
                    "{text}; bounded semantic target state remained unchanged; application \
                     effect is unverifiable. Refresh page state and verify the expected \
                     postcondition"
                ),
                _ => format!(
                    "{text}; application effect not verified because semantic target readback \
                     was unavailable. Refresh page state and verify the expected postcondition"
                ),
            };
            let action_record = click_readback_action_record(&observation, action, delivery);
            return Ok(ToolResult::text(text)
                .with_structured(structured)
                .with_action_record(action_record));
        };
        structured["dialog"] = dialog_block(&open);
        Ok(ToolResult::text(format!(
            "clicked ({x:.0}, {y:.0}) in {tab_id}; its handler opened a {} dialog that is \
             blocking the page. Inspect and resolve it with browser_dialog (dialog_id {}) \
             before any other action on this tab",
            open.kind,
            dialog_capability_id(open.generation)
        ))
        .with_structured(structured)
        .with_action_record(action.opened_dialog(delivery)))
    }
}

/// Await `call` unless a page-owned dialog opens on the tab first. The dialog
/// blocks the renderer, so the call's reply would not come until it closes.
async fn call_until_dialog(
    conn: &super::cdp_ws::CdpConnection,
    cdp_target_id: &str,
    call: impl std::future::Future<Output = anyhow::Result<Value>>,
) -> Result<anyhow::Result<Value>, super::cdp_ws::CdpDialogState> {
    tokio::pin!(call);
    loop {
        tokio::select! {
            replied = &mut call => return Ok(replied),
            _ = tokio::time::sleep(std::time::Duration::from_millis(25)) => {
                if let Some(open) = conn.dialog_state(cdp_target_id) {
                    return Err(open);
                }
            }
        }
    }
}

/// The public id for one dialog generation, shared by `browser_click` and
/// `browser_dialog` so a caller can hand the click's id straight back.
fn dialog_capability_id(generation: u64) -> String {
    format!("dialog-{generation}")
}

fn dialog_block(dialog: &super::cdp_ws::CdpDialogState) -> Value {
    json!({
        "present": true,
        "kind": dialog.kind,
        "dialog_id": dialog_capability_id(dialog.generation),
        "resolvable": !dialog.detached,
    })
}

/// Synthetic click for `input_route:"dom_event"`, evaluated ON the ref's node.
///
/// `HTMLElement.click()` fires only a bare `click` with no coordinates, so
/// apps that open rows or menus from `pointerdown`/`mousedown`/`pointerup`
/// (common in React tables and grids) ignore it. This dispatches the sequence
/// a real primary-button mouse click produces, at the element's center and on
/// the hit-tested descendant there: hover, move, down, focus, up, click. Like
/// a real click, `preventDefault()` on `pointerdown` suppresses the
/// compatibility mouse events, and on `mousedown` suppresses the focus move.
/// The events stay untrusted (`isTrusted === false`).
///
/// The phases run in one call, with a task boundary between hover, press and
/// release. The microtask checkpoint before each boundary runs every microtask
/// the previous phase's handlers queued, so hover and focus handlers, however
/// deep their promise chains, settle outside both counts. A handler that
/// re-renders between phases cannot move the press or click: all of them go
/// to the point and descendant hit-tested first. A dialog a handler opens
/// pauses the call, and the rest of the sequence runs once it is dismissed.
///
/// The press count covers `pointerdown` and `mousedown`, then focus moves; the
/// release count covers `pointerup`, `mouseup` and `click`. Each count is the
/// DOM mutations on nodes still in the page, outside the node's own subtree
/// and its ancestors' attributes (across shadow roots to their hosts, as the
/// node sits when the phase starts), from the phase's first event until the
/// microtasks its handlers queued ran. No other task can run in that span, so
/// those mutations are the handlers' own, for example a button that reveals
/// fields elsewhere without changing its own state. Each count waits a bounded 256 microtask turns, not for a later
/// task: a task boundary would let unrelated timers and network callbacks
/// change the page inside the count. A handler whose change comes later than
/// that leaves the click `unverifiable`, never falsely `confirmed`.
///
/// The boundary is a `MessageChannel` message, which background-tab timer
/// throttling does not delay.
const DOM_EVENT_CLICK_SEQUENCE: &str = "async function() { \
    const el = this; \
    const doc = el.ownerDocument; \
    const view = doc.defaultView; \
    const r = el.getBoundingClientRect(); \
    const x = r.left + r.width / 2, y = r.top + r.height / 2; \
    const root = el.getRootNode(); \
    const hit = ('elementFromPoint' in root) ? root.elementFromPoint(x, y) : null; \
    const target = (hit && el.contains(hit)) ? hit : el; \
    const sx = x + (view.screenX || 0), sy = y + (view.screenY || 0); \
    const base = { bubbles: true, cancelable: true, composed: true, view, \
        clientX: x, clientY: y, screenX: sx, screenY: sy, button: 0 }; \
    const P = (type, buttons, extra) => target.dispatchEvent(new view.PointerEvent(type, \
        { ...base, buttons, pointerId: 1, pointerType: 'mouse', isPrimary: true, \
          width: 1, height: 1, pressure: buttons ? 0.5 : 0, ...extra })); \
    const M = (type, buttons, extra) => target.dispatchEvent(new view.MouseEvent(type, \
        { ...base, buttons, detail: 0, ...extra })); \
    const nextTask = () => new Promise(resolve => { \
        const channel = new view.MessageChannel(); \
        channel.port1.onmessage = () => { channel.port1.close(); resolve(); }; \
        channel.port2.postMessage(null); \
    }); \
    const counted = async phase => { \
        const ancestors = new Set(); \
        for (let node = el; node; node = node.parentNode || node.host) ancestors.add(node); \
        const records = []; \
        const observer = new view.MutationObserver(batch => { records.push(...batch); }); \
        for (const scope of new Set([el.ownerDocument, el.getRootNode()])) observer.observe(scope, \
            { subtree: true, childList: true, attributes: true, characterData: true }); \
        const result = phase(); \
        for (let turn = 0; turn < 256; turn++) await null; \
        records.push(...observer.takeRecords()); \
        observer.disconnect(); \
        const mutations = records.filter(m => m.target.isConnected && !el.contains(m.target) \
            && !(m.type === 'attributes' && ancestors.has(m.target))).length; \
        return { result, mutations }; \
    }; \
    P('pointerover', 0); P('pointerenter', 0, { bubbles: false, cancelable: false }); \
    M('mouseover', 0); M('mouseenter', 0, { bubbles: false, cancelable: false }); \
    P('pointermove', 0); M('mousemove', 0); \
    await nextTask(); \
    const press = await counted(() => { \
        const compat = P('pointerdown', 1); \
        const focusable = (compat && M('mousedown', 1, { detail: 1 })) \
            ? target.closest('a[href],button,input,select,textarea,summary,[tabindex],[contenteditable=\"\"],[contenteditable=\"true\"]') \
            : null; \
        return { compat, focusable }; \
    }); \
    const { compat, focusable } = press.result; \
    if (focusable && typeof focusable.focus === 'function') focusable.focus({ preventScroll: true }); \
    await nextTask(); \
    const release = await counted(() => { \
        P('pointerup', 0); \
        if (compat) M('mouseup', 0, { detail: 1 }); \
        M('click', 0, { detail: 1 }); \
    }); \
    return { pageMutations: press.mutations + release.mutations }; \
}";

// ── browser_type ─────────────────────────────────────────────────────────────

/// Editability check evaluated ON the ref's node (`this`), so focus is
/// verified against the node's own root — Document or ShadowRoot — and
/// behaves the same in the main frame, composed shadow DOM,
/// same-process iframes, and OOPIF child documents.
const EDITABLE_AND_FOCUSED_CHECK: &str = "function() { \
    const root = this.getRootNode(); \
    const active = ('activeElement' in root) ? root.activeElement : null; \
    if (active !== this) return false; \
    if (this.isContentEditable) return true; \
    if (this.tagName === 'TEXTAREA') return !this.disabled && !this.readOnly; \
    if (this.tagName !== 'INPUT') return false; \
    return !this.disabled && !this.readOnly && \
        !['button','checkbox','color','file','hidden','image','radio','range','reset','submit']\
        .includes((this.type || 'text').toLowerCase()); \
}";

/// Typing readback, evaluated ON the ref's node (`this`): does the field, or
/// the element inside it that took focus, contain the text? Null when the
/// field is a password input (never probe a password input's value, so
/// readback cannot act as a substring oracle against an autofilled secret),
/// when its content is not the raw typed text (email trims, number drops a
/// partial entry), or when the element has no value.
/// A contenteditable's innerText collapses runs of spaces and turns some into
/// non-breaking spaces, so whitespace runs compare as one space there.
const TYPED_TEXT_PRESENT_CHECK: &str = r#"function(text) {
  const root = this.getRootNode && this.getRootNode();
  const active = root && root.activeElement;
  const el = active && (active === this || (this.contains && this.contains(active))) ? active : this;
  let content = null;
  let plain = (s) => s;
  if (el.tagName === 'TEXTAREA') content = el.value;
  else if (el.tagName === 'INPUT') {
    const type = typeof el.type === 'string' ? el.type.toLowerCase() : '';
    if (type === 'password') return null;
    if (['text', 'search', 'tel'].includes(type)) content = el.value;
  } else if (el.isContentEditable) {
    content = el.innerText;
    plain = (s) => s.replace(/[\s\u00a0]+/g, ' ');
  }
  if (typeof content !== 'string') return null;
  return plain(content).includes(plain(text));
}"#;

/// Bounded deadlines for best-effort `browser_type` readback, matching the
/// click readback budgets so a stalled renderer cannot hold typing for the
/// full CDP call timeout.
pub(super) const TYPED_TEXT_BASELINE_DEADLINE: Duration = DOM_CLICK_BASELINE_DEADLINE;
const TYPED_TEXT_READBACK_DEADLINE: Duration = DOM_CLICK_READBACK_DEADLINE;

/// Whether the field contains `text`, or None when it cannot say within
/// `deadline`.
async fn typed_text_present(
    conn: &CdpConnection,
    cdp: &str,
    object_id: &str,
    text: &str,
    deadline: Duration,
) -> Option<bool> {
    conn.call_with_timeout(
        Some(cdp),
        "Runtime.callFunctionOn",
        json!({
            "objectId": object_id,
            "functionDeclaration": TYPED_TEXT_PRESENT_CHECK,
            "arguments": [{ "value": text }],
            "returnByValue": true,
        }),
        deadline,
    )
    .await
    .ok()
    .and_then(|v| v["result"]["value"].as_bool())
}

/// Whether the element is a single-line field, where a newline cannot be
/// content and conventionally means "submit". A textarea or contenteditable
/// keeps a newline as text, so this is false for them.
const SINGLE_LINE_FIELD_CHECK: &str = "function() { \
    return !this.isContentEditable && this.tagName === 'INPUT'; \
}";

const FOCUS_EMULATION_READY_CHECK: &str = "function() { \
    const root = this.getRootNode(); \
    const active = ('activeElement' in root) ? root.activeElement : null; \
    return document.hasFocus() && active === this; \
}";

// Select the element's whole content so the next insertion replaces it instead
// of appending. Returns the number of characters selected, or -1 when the node
// is not a shape we know how to select. Selection is the only clearing path
// that keeps input semantics intact: assigning `value` directly would skip the
// beforeinput/input events that frameworks bind their state to.
// Email and number inputs expose null offsets and can show text absent from
// value (whitespace or an incomplete number). Read their native selection so
// clearing never mistakes visible editing text for an empty field.
const SELECT_ALL_IN_ELEMENT: &str = "function() { \
    if (this.tagName === 'INPUT' || this.tagName === 'TEXTAREA') { \
        const value = this.value || ''; \
        if (this.tagName === 'INPUT' && (this.type === 'email' || this.type === 'number')) { \
            try { this.select(); } catch (_) { return -1; } \
            const root = this.getRootNode(); \
            if (!this.isConnected || root.activeElement !== this) return -1; \
            const owner = ('getSelection' in root) ? root : this.ownerDocument; \
            const selection = owner.getSelection(); \
            if (!selection) return -1; \
            const selected = selection.toString(); \
            if (!selected && (value.length > 0 || this.validity.badInput)) return -1; \
            return Array.from(selected).length; \
        } \
        try { this.setSelectionRange(0, value.length); } catch (e) { \
            try { this.select(); } catch (_) { return -1; } \
        } \
        if (this.selectionStart !== 0 || this.selectionEnd !== value.length) return -1; \
        return Array.from(value).length; \
    } \
    if (this.isContentEditable) { \
        const root = this.getRootNode(); \
        const owner = ('getSelection' in root) ? root : this.ownerDocument; \
        const selection = owner.getSelection(); \
        if (!selection) return -1; \
        const range = this.ownerDocument.createRange(); \
        range.selectNodeContents(this); \
        selection.removeAllRanges(); \
        selection.addRange(range); \
        return Array.from(this.textContent || '').length; \
    } \
    return -1; \
}";

/// One phase of an Enter key press carrying the full key identity.
///
/// A `keyDown` with only `key: "Enter"` reaches `event.key` handlers but
/// arrives with `code: ""` and `keyCode: 0`, so pages that check
/// `event.keyCode === 13` (still common in chat and search boxes) ignore it.
fn enter_key_event(phase: &str) -> Value {
    let mut event = json!({
        "type": phase,
        "key": "Enter",
        "code": "Enter",
        "windowsVirtualKeyCode": 13,
        "nativeVirtualKeyCode": 13,
    });
    if phase == "char" {
        event["text"] = json!("\r");
        event["unmodifiedText"] = json!("\r");
    }
    event
}

/// How far a trailing Enter got. A failed key event may still have reached
/// the page (a reply timeout or a dropped socket looks the same as a refusal),
/// so once one is sent a failure is uncertain, never "not delivered".
#[derive(Clone, Copy, PartialEq, Eq)]
enum EnterDelivery {
    NotSent,
    Uncertain,
    Pressed,
}

/// Press Enter as a complete keyDown/char/keyUp sequence.
async fn press_enter(
    conn: &CdpConnection,
    cdp: &str,
    delivery: &mut EnterDelivery,
) -> anyhow::Result<()> {
    *delivery = EnterDelivery::Uncertain;
    for phase in ["keyDown", "char", "keyUp"] {
        conn.call(Some(cdp), "Input.dispatchKeyEvent", enter_key_event(phase))
            .await?;
    }
    *delivery = EnterDelivery::Pressed;
    Ok(())
}

/// Put the element's entire content into the selection.
///
/// `browser_type` delivers through `Input.insertText` and the trusted key path,
/// and both insert at the caret. Without an explicit selection there is no way
/// to *set* a field that already holds text — a caller who tries ends up with
/// the old and the new value concatenated. Both delivery paths replace the
/// current selection, so selecting everything first turns "insert" into "set".
async fn select_all_in_element(
    conn: &CdpConnection,
    cdp: &str,
    object_id: &str,
) -> Result<usize, String> {
    let selected = conn
        .call(
            Some(cdp),
            "Runtime.callFunctionOn",
            json!({
                "objectId": object_id,
                "functionDeclaration": SELECT_ALL_IN_ELEMENT,
                "returnByValue": true,
            }),
        )
        .await
        .map_err(|error| error.to_string())?;
    match selected["result"]["value"].as_i64() {
        Some(n) if n >= 0 => Ok(n as usize),
        _ => Err("the ref is not a text input, textarea, or contenteditable \
                  element, so its content cannot be selected for replacement"
            .into()),
    }
}

/// Establish Chromium's trusted-input focus state for an inactive tab.
///
/// Selection alone is not durable in a fully occluded window: without focus
/// emulation Chromium can accept `Input.insertText` while discarding the
/// selection, silently turning replacement back into append.
async fn enter_focus_emulation(
    conn: &CdpConnection,
    cdp: &str,
    backend_node_id: i64,
    object_id: &str,
) -> Result<(), String> {
    conn.call(
        Some(cdp),
        "Emulation.setFocusEmulationEnabled",
        json!({ "enabled": true }),
    )
    .await
    .map_err(|error| error.to_string())?;

    let mut focus_error = None;
    for _ in 0..20 {
        if let Err(error) = conn
            .call(
                Some(cdp),
                "DOM.focus",
                json!({ "backendNodeId": backend_node_id }),
            )
            .await
        {
            focus_error = Some(error.to_string());
            break;
        }
        let ready = conn
            .call(
                Some(cdp),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": FOCUS_EMULATION_READY_CHECK,
                    "returnByValue": true,
                }),
            )
            .await;
        if matches!(
            ready,
            Ok(ref value) if value["result"]["value"].as_bool() == Some(true)
        ) {
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if let Err(error) = conn
                .call(
                    Some(cdp),
                    "DOM.focus",
                    json!({ "backendNodeId": backend_node_id }),
                )
                .await
            {
                focus_error = Some(error.to_string());
                break;
            }
            return Ok(());
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
    }

    let _ = conn
        .call(
            Some(cdp),
            "Emulation.setFocusEmulationEnabled",
            json!({ "enabled": false }),
        )
        .await;
    Err(format!(
        "the exact editable ref did not become focus-ready under CDP emulation{}",
        focus_error
            .map(|error| format!(": {error}"))
            .unwrap_or_default()
    ))
}

pub struct BrowserTypeTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserTypeTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_type".into(),
            description: "Type text into an exactly-bound tab via the Input domain. \
                mode=\"insert_text\" (default) uses Input.insertText; \
                mode=\"keystrokes\" dispatches per-character key events. Both insert \
                at the caret, so typing into a field that already holds text appends \
                to it; pass replace=true to set the field instead, or to clear it by \
                typing an empty string. On a single-line input, a trailing newline \
                is pressed as a real Enter (key, code, keyCode 13) after the text and \
                the result reports enter_pressed; a textarea or contenteditable keeps \
                it as content. Pass a ref to an editable element from the \
                latest snapshot. A ref is required; heuristic bindings are refused."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "session": schema_session(),
                    "text": { "type": "string", "description": "Text to type. End it with \\n to press Enter after the text on a single-line input." },
                    "ref": schema_ref(),
                    "mode": {
                        "type": "string",
                        "enum": ["insert_text", "keystrokes"],
                        "description": "insert_text (default): bulk Input.insertText. \
                            keystrokes: per-character Input.dispatchKeyEvent."
                    },
                    "replace": {
                        "type": "boolean",
                        "description": "false (default): insert at the caret, appending \
                            to whatever the field already holds. true: select the \
                            element's whole content first so the text replaces it — \
                            with an empty text this clears the field. Replacement goes \
                            through the selection, so beforeinput/input still fire and \
                            framework state stays consistent."
                    },
                },
                "required": ["target_id", "tab_id", "ref", "text"],
                "additionalProperties": true
            }),
            read_only: false,
            destructive: false,
            idempotent: false,
            open_world: true,
        };
        Self { def, engine }
    }
}

#[async_trait]
impl Tool for BrowserTypeTool {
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
            browser_protected_resource_scope(&self.engine, args, "browser_type").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let action = BrowserAction::keys(&args);
        action.finish(self.run(args, action).await)
    }
}

impl BrowserTypeTool {
    async fn run(&self, args: Value, action: BrowserAction) -> Result<ToolResult, BrowserRefusal> {
        let (target_id, tab_id, text) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("text"),
        ) {
            (Ok(t), Ok(tab), Ok(x)) => (t, tab, x),
            (Err(e), _, _) | (_, Err(e), _) | (_, _, Err(e)) => return Ok(e),
        };
        let session = match require_explicit_session(&args) {
            Ok(s) => s,
            Err(e) => return Ok(e),
        };
        let mode = args.opt_str("mode").unwrap_or_else(|| "insert_text".into());
        if mode != "insert_text" && mode != "keystrokes" {
            return Ok(ToolResult::error(format!(
                "mode must be \"insert_text\" or \"keystrokes\", got {mode:?}"
            )));
        }
        let replace = args.opt_bool("replace").unwrap_or(false);

        let _mutation = self
            .engine
            .lock_mutation(&session, &target_id, &tab_id)
            .await?;
        let validated = self
            .engine
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await?;

        let ext_ref = match args.require_str("ref") {
            Ok(value) => value,
            Err(error) => return Ok(error),
        };
        let entry = self
            .engine
            .store
            .resolve_ref(&session, &target_id, &tab_id, &ext_ref)?;
        if entry.semantic && !entry.actions.contains(&BrowserActionKind::Type) {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!("semantic ref {ext_ref} does not declare the type action"),
            ));
        }
        // Re-prove the ref's frame identity; typing routes to the frame's
        // own session (tab, or the contained OOPIF child session).
        let cdp_session = self
            .engine
            .frame_session_for_mutation(&session, &target_id, &tab_id, &validated, &entry.frame)
            .await?;
        let conn = &validated.conn;
        let cdp = cdp_session.as_str();

        if let Err(_e) = conn
            .call(
                Some(cdp),
                "DOM.focus",
                json!({ "backendNodeId": entry.backend_node_id }),
            )
            .await
        {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserRefStale,
                "the ref's node can no longer be focused — re-snapshot the tab",
            ));
        }
        // Frame- and shadow-aware editability check: evaluated on the
        // ref's own node so it works identically for the main document,
        // shadow roots (getRootNode().activeElement), same-process
        // iframes, and OOPIF child documents.
        let object_id = match conn
            .call(
                Some(cdp),
                "DOM.resolveNode",
                json!({ "backendNodeId": entry.backend_node_id }),
            )
            .await
            .ok()
            .and_then(|resolved| {
                resolved
                    .get("object")
                    .and_then(|o| o.get("objectId"))
                    .and_then(Value::as_str)
                    .map(str::to_owned)
            }) {
            Some(o) => o,
            None => {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRefStale,
                    "the ref's node no longer resolves in the live page",
                ))
            }
        };
        let editable = conn
            .call(
                Some(cdp),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": EDITABLE_AND_FOCUSED_CHECK,
                    "returnByValue": true,
                }),
            )
            .await;
        if !matches!(
            editable,
            Ok(ref value) if value["result"]["value"].as_bool() == Some(true)
        ) {
            return Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                "the requested ref is not a focused editable element",
            ));
        }

        // A trailing newline on a single-line field is the usual way to type
        // and submit. `Input.insertText` silently drops it there, and no key
        // event fires, so split it off and press a real Enter afterwards.
        // Multiline fields keep the newline as content.
        let (text, submit_enter) = match text.strip_suffix('\n') {
            Some(rest) => {
                let single_line = conn
                    .call(
                        Some(cdp),
                        "Runtime.callFunctionOn",
                        json!({
                            "objectId": object_id,
                            "functionDeclaration": SINGLE_LINE_FIELD_CHECK,
                            "returnByValue": true,
                        }),
                    )
                    .await;
                // Guessing "multiline" on a failed probe would send the newline
                // through insertText, which a single-line input drops silently.
                match single_line
                    .ok()
                    .and_then(|value| value["result"]["value"].as_bool())
                {
                    Some(true) => (rest.to_string(), true),
                    Some(false) => (text, false),
                    None => {
                        return Err(BrowserRefusal::new(
                            BrowserRefusalCode::BrowserInputTrustUnavailable,
                            "could not tell whether the ref is a single-line field, so the \
                             trailing newline was not sent; nothing was typed",
                        ))
                    }
                }
            }
            None => (text, false),
        };

        // A field that already holds the text would read back the same whether
        // or not this call typed it, so only an absent text can be confirmed.
        // Run the baseline inside each branch after focus emulation and
        // selection succeed, right before text delivery, so refused calls do
        // not probe the field and focus handlers cannot skew the baseline.
        let should_read_back = !submit_enter && !text.is_empty();
        let read_back;

        // Give the recording a visual target before text delivery. Keep this
        // best-effort: editability/input semantics never depend on the overlay.
        if let Ok((x, y)) = ref_point(conn, cdp, entry.backend_node_id).await {
            self.engine
                .visualize_browser_action(
                    &session,
                    &validated,
                    cdp,
                    x,
                    y,
                    BrowserVisualActionKind::Type,
                )
                .await;
        }

        let requested_chars = text.chars().count();
        let mut replaced_chars = 0usize;
        let mut enter = EnterDelivery::NotSent;
        let (typed, delivered_chars) = if mode == "insert_text" {
            // Replacement and the trailing Enter are key-path input, which an
            // inactive tab drops without focus emulation.
            let emulate_focus = replace || submit_enter;
            if emulate_focus {
                if let Err(detail) =
                    enter_focus_emulation(conn, cdp, entry.backend_node_id, &object_id).await
                {
                    return Err(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserInputTrustUnavailable,
                        format!("the inactive tab could not prepare trusted key input: {detail}"),
                    ));
                }
            }
            if replace {
                match select_all_in_element(conn, cdp, &object_id).await {
                    Ok(n) => replaced_chars = n,
                    Err(detail) => {
                        let _ = conn
                            .call(
                                Some(cdp),
                                "Emulation.setFocusEmulationEnabled",
                                json!({ "enabled": false }),
                            )
                            .await;
                        return Err(BrowserRefusal::new(
                            BrowserRefusalCode::BrowserActionUnavailable,
                            format!("replace=true could not select the ref's content: {detail}"),
                        ));
                    }
                }
            }
            read_back = should_read_back
                && typed_text_present(conn, cdp, &object_id, &text, TYPED_TEXT_BASELINE_DEADLINE)
                    .await
                    == Some(false);
            // An empty insertText is a no-op, so "clear the field" needs an
            // explicit deletion of the selection we just made. Delete keeps the
            // same event path as typing; it is not a value assignment.
            let mut call = if replace && text.is_empty() {
                if replaced_chars == 0 {
                    Ok(json!({}))
                } else {
                    match conn
                        .call(
                            Some(cdp),
                            "Input.dispatchKeyEvent",
                            json!({
                                "type": "keyDown",
                                "key": "Delete",
                                "code": "Delete",
                                "windowsVirtualKeyCode": 46,
                                "nativeVirtualKeyCode": 46,
                            }),
                        )
                        .await
                    {
                        Ok(_) => {
                            conn.call(
                                Some(cdp),
                                "Input.dispatchKeyEvent",
                                json!({
                                    "type": "keyUp",
                                    "key": "Delete",
                                    "code": "Delete",
                                    "windowsVirtualKeyCode": 46,
                                    "nativeVirtualKeyCode": 46,
                                }),
                            )
                            .await
                        }
                        Err(error) => Err(error),
                    }
                }
            } else {
                conn.call(Some(cdp), "Input.insertText", json!({ "text": text }))
                    .await
            };
            let inserted = call.is_ok();
            if inserted && submit_enter {
                if let Err(error) = press_enter(conn, cdp, &mut enter).await {
                    call = Err(error);
                }
            }
            if emulate_focus {
                if let Err(error) = conn
                    .call(
                        Some(cdp),
                        "Emulation.setFocusEmulationEnabled",
                        json!({ "enabled": false }),
                    )
                    .await
                {
                    call = Err(error);
                }
            }
            match call {
                Ok(_) => (Ok(()), requested_chars),
                Err(error) => (Err(error), if inserted { requested_chars } else { 0 }),
            }
        } else {
            if let Err(error) = conn
                .call(
                    Some(cdp),
                    "Emulation.setFocusEmulationEnabled",
                    json!({ "enabled": true }),
                )
                .await
            {
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserInputTrustUnavailable,
                    format!(
                        "the inactive tab could not enter CDP focus emulation for trusted keystrokes: {error}"
                    ),
                ));
            }
            let mut focus_ready = false;
            let mut focus_error = None;
            for _ in 0..20 {
                if let Err(error) = conn
                    .call(
                        Some(cdp),
                        "DOM.focus",
                        json!({ "backendNodeId": entry.backend_node_id }),
                    )
                    .await
                {
                    focus_error = Some(error);
                    break;
                }
                let ready = conn
                    .call(
                        Some(cdp),
                        "Runtime.callFunctionOn",
                        json!({
                            "objectId": object_id,
                            "functionDeclaration": FOCUS_EMULATION_READY_CHECK,
                            "returnByValue": true,
                        }),
                    )
                    .await;
                if matches!(
                    ready,
                    Ok(ref value) if value["result"]["value"].as_bool() == Some(true)
                ) {
                    focus_ready = true;
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(25)).await;
            }
            if !focus_ready {
                let _ = conn
                    .call(
                        Some(cdp),
                        "Emulation.setFocusEmulationEnabled",
                        json!({ "enabled": false }),
                    )
                    .await;
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserInputTrustUnavailable,
                    format!(
                        "the exact editable ref did not become focus-ready under CDP emulation{}",
                        focus_error
                            .as_ref()
                            .map(|error| format!(": {error}"))
                            .unwrap_or_default()
                    ),
                ));
            }
            // Chromium acknowledges focus emulation before every renderer's
            // trusted-input path is ready. Edge on Linux can otherwise drop
            // the first one or two characters while still returning success.
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
            if let Err(error) = conn
                .call(
                    Some(cdp),
                    "DOM.focus",
                    json!({ "backendNodeId": entry.backend_node_id }),
                )
                .await
            {
                let _ = conn
                    .call(
                        Some(cdp),
                        "Emulation.setFocusEmulationEnabled",
                        json!({ "enabled": false }),
                    )
                    .await;
                return Err(BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRefStale,
                    format!("the exact editable ref became stale before trusted typing: {error}"),
                ));
            }
            // Select AFTER the last DOM.focus above: re-focusing a node drops
            // the selection again, so selecting any earlier would silently
            // degrade replace=true back to append.
            if replace {
                match select_all_in_element(conn, cdp, &object_id).await {
                    Ok(n) => replaced_chars = n,
                    Err(detail) => {
                        // Leave focus emulation the way we found it, exactly as
                        // the other early returns in this branch do.
                        let _ = conn
                            .call(
                                Some(cdp),
                                "Emulation.setFocusEmulationEnabled",
                                json!({ "enabled": false }),
                            )
                            .await;
                        return Err(BrowserRefusal::new(
                            BrowserRefusalCode::BrowserActionUnavailable,
                            format!("replace=true could not select the ref's content: {detail}"),
                        ));
                    }
                }
            }
            read_back = should_read_back
                && typed_text_present(conn, cdp, &object_id, &text, TYPED_TEXT_BASELINE_DEADLINE)
                    .await
                    == Some(false);
            let mut result = Ok(());
            let mut delivered = 0;
            // No characters to type means the selection has to go away by
            // itself; the loop below would leave the old content selected but
            // present, and "cleared" would be a false report.
            if replace && text.is_empty() && replaced_chars > 0 {
                for phase in ["keyDown", "keyUp"] {
                    if let Err(error) = conn
                        .call(
                            Some(cdp),
                            "Input.dispatchKeyEvent",
                            json!({
                                "type": phase,
                                "key": "Delete",
                                "code": "Delete",
                                "windowsVirtualKeyCode": 46,
                                "nativeVirtualKeyCode": 46,
                            }),
                        )
                        .await
                    {
                        result = Err(error);
                        break;
                    }
                }
            }
            for ch in text.chars() {
                let (down_params, char_params, up_params) = if ch == '\n' {
                    (
                        enter_key_event("keyDown"),
                        enter_key_event("char"),
                        enter_key_event("keyUp"),
                    )
                } else {
                    let key = ch.to_string();
                    (
                        json!({ "type": "keyDown", "key": key }),
                        json!({
                            "type": "char",
                            "key": key,
                            "text": key,
                            "unmodifiedText": key,
                        }),
                        json!({ "type": "keyUp", "key": key }),
                    )
                };
                let down = conn
                    .call(Some(cdp), "Input.dispatchKeyEvent", down_params)
                    .await;
                let character = if down.is_ok() {
                    conn.call(Some(cdp), "Input.dispatchKeyEvent", char_params)
                        .await
                } else {
                    Ok(json!({}))
                };
                let up = conn
                    .call(Some(cdp), "Input.dispatchKeyEvent", up_params)
                    .await;
                if let Err(e) = down.and(character).and(up) {
                    result = Err(e);
                    break;
                }
                delivered += 1;
                tokio::time::sleep(std::time::Duration::from_millis(15)).await;
            }
            if result.is_ok() && submit_enter {
                if let Err(error) = press_enter(conn, cdp, &mut enter).await {
                    result = Err(error);
                }
            }
            if let Err(error) = conn
                .call(
                    Some(cdp),
                    "Emulation.setFocusEmulationEnabled",
                    json!({ "enabled": false }),
                )
                .await
            {
                result = Err(error);
            }
            (result, delivered)
        };

        let enter_pressed = enter == EnterDelivery::Pressed;
        // Read the field back in the same call, so a caller learns whether the
        // text landed without a separate page read. Not after Enter: the page
        // may already be submitting, and the field may be gone or cleared.
        let text_present = if typed.is_ok() && read_back {
            typed_text_present(conn, cdp, &object_id, &text, TYPED_TEXT_READBACK_DEADLINE).await
        } else {
            None
        };
        let delivered_count = u32::try_from(delivered_chars).unwrap_or(u32::MAX);
        match typed {
            Ok(()) => Ok(ToolResult::text(format!(
                "typed {requested_chars} char(s) into {tab_id}{}{}",
                if replace {
                    format!(", replacing {replaced_chars} char(s)")
                } else {
                    String::new()
                },
                if enter_pressed {
                    " and pressed Enter"
                } else {
                    ""
                }
            ))
            .with_structured(json!({
                "status": "ok",
                "target_id": target_id,
                "tab_id": tab_id,
                "ref": ext_ref,
                "frame": entry.frame.kind.as_str(),
                "mode": mode,
                "chars": requested_chars,
                "requested_chars": requested_chars,
                "delivered_chars": delivered_chars,
                // Report what was displaced, not just what was sent: a caller
                // that asked to replace needs to distinguish "set an empty
                // field" from "overwrote something" without re-reading the page.
                "replace": replace,
                "replaced_chars": replaced_chars,
                // A trailing newline on a single-line field is pressed as a
                // real Enter rather than typed; say so instead of counting it.
                "enter_pressed": enter_pressed,
            }))
            .with_action_record(action.typed(text_present, delivered_count))),
            Err(e) => {
                let refusal = BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputIncomplete,
                if enter == EnterDelivery::Uncertain {
                    format!(
                        "trusted Input typed all {requested_chars} character(s), but the \
                         trailing Enter key press failed partway, so the page may or may not \
                         have acted on it; read the page before retrying: {e}"
                    )
                } else if enter_pressed {
                    // Only the focus-emulation cleanup after the Enter failed.
                    format!(
                        "trusted Input typed all {requested_chars} character(s) and pressed \
                         Enter, but focus emulation could not be turned off: {e}"
                    )
                } else {
                    format!(
                        "trusted Input typing stopped after {delivered_chars} of {requested_chars} character(s): {e}"
                    )
                },
            )
            .with_detail(json!({
                "requested_chars": requested_chars,
                "delivered_chars": delivered_chars,
                "enter_pressed": enter_pressed,
                "enter_uncertain": enter == EnterDelivery::Uncertain,
                "retryable": false,
            }));
                if delivered_count == 0 {
                    return Err(refusal);
                }
                // A proven prefix landed: the call is partly done, not refused.
                Ok(refusal
                    .to_tool_result()
                    .with_action_record(action.partial(delivered_count)))
            }
        }
    }
}

const SELECT_NATIVE_OPTION: &str = "function(field, wanted) { \
    const view = this.ownerDocument && this.ownerDocument.defaultView; \
    if (!view || !(this instanceof view.HTMLSelectElement)) \
        return { refused: 'the ref is not a native HTML select element' }; \
    if (this.multiple) return { refused: 'multiple-selection select elements are not supported' }; \
    if (this.matches(':disabled')) return { refused: 'the select element is disabled' }; \
    const matches = Array.from(this.options).filter((option) => option[field] === wanted); \
    if (matches.length !== 1) \
        return { refused: `${matches.length} options match the requested ${field}; exactly one must` }; \
    const option = matches[0]; \
    if (option.matches(':disabled')) return { refused: 'the matching option is disabled' }; \
    const changed = !option.selected; \
    if (changed) { \
        option.selected = true; \
        this.dispatchEvent(new view.Event('input', { bubbles: true, composed: true })); \
        this.dispatchEvent(new view.Event('change', { bubbles: true })); \
    } \
    const current = this.options[this.selectedIndex]; \
    return { changed, value: this.value, label: current ? current.label : null }; \
}";

pub struct BrowserSelectTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserSelectTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        let def = ToolDef {
            name: "browser_select".into(),
            description: "Select one option of a native HTML <select> ref on an exactly-bound \
                tab without opening its popup. Pass exactly one of label or value; exactly one \
                option must equal it. Refuses non-native, multiple-selection, and disabled \
                selects, disabled options, and zero or ambiguous matches before changing \
                anything. A change dispatches bubbling input and change events; they are \
                synthetic, so verify the page accepted the selection. Selecting the option \
                that is already selected dispatches no events."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "target_id": schema_target_id(),
                    "tab_id": schema_tab_id(),
                    "session": schema_session(),
                    "ref": schema_ref(),
                    "label": {
                        "type": "string",
                        "description": "Exact visible label of the option to select."
                    },
                    "value": {
                        "type": "string",
                        "description": "Exact value attribute of the option to select."
                    },
                },
                "required": ["target_id", "tab_id", "ref"],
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

#[async_trait]
impl Tool for BrowserSelectTool {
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
            browser_protected_resource_scope(&self.engine, args, "browser_select").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id, ext_ref) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("ref"),
        ) {
            (Ok(target), Ok(tab), Ok(ext_ref)) => (target, tab, ext_ref),
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => return error,
        };
        let (field, wanted) = match (args.opt_str("label"), args.opt_str("value")) {
            (Some(label), None) => ("label", label),
            (None, Some(value)) => ("value", value),
            _ => return ToolResult::error("pass exactly one of label or value"),
        };
        let session = match require_explicit_session(&args) {
            Ok(session) => session,
            Err(error) => return error,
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
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await
        {
            Ok(validated) => validated,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let entry = match self
            .engine
            .store
            .resolve_ref(&session, &target_id, &tab_id, &ext_ref)
        {
            Ok(entry) => entry,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let cdp_session = match self
            .engine
            .frame_session_for_mutation(&session, &target_id, &tab_id, &validated, &entry.frame)
            .await
        {
            Ok(session) => session,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let conn = &validated.conn;
        let object_id = match conn
            .call(
                Some(&cdp_session),
                "DOM.resolveNode",
                json!({ "backendNodeId": entry.backend_node_id }),
            )
            .await
            .ok()
            .and_then(|resolved| resolved["object"]["objectId"].as_str().map(str::to_owned))
        {
            Some(object_id) => object_id,
            None => {
                return BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRefStale,
                    "the ref's node no longer resolves in the live page",
                )
                .to_tool_result()
            }
        };
        let outcome = match conn
            .call(
                Some(&cdp_session),
                "Runtime.callFunctionOn",
                json!({
                    "objectId": object_id,
                    "functionDeclaration": SELECT_NATIVE_OPTION,
                    "arguments": [{ "value": field }, { "value": wanted }],
                    "returnByValue": true,
                }),
            )
            .await
        {
            Ok(reply) => reply["result"]["value"].clone(),
            Err(error) => {
                return BrowserRefusal::new(
                    BrowserRefusalCode::BrowserActionUnavailable,
                    format!("the select script could not run on the ref: {error}"),
                )
                .to_tool_result()
            }
        };
        if let Some(reason) = outcome["refused"].as_str() {
            return BrowserRefusal::new(BrowserRefusalCode::BrowserActionUnavailable, reason)
                .to_tool_result();
        }
        let Some(changed) = outcome["changed"].as_bool() else {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                "the select script failed before reporting a selection",
            )
            .to_tool_result();
        };
        ToolResult::text(if changed {
            format!(
                "selected {} in {tab_id} and dispatched synthetic input and change events",
                outcome["label"]
            )
        } else {
            format!("{} was already selected in {tab_id}", outcome["label"])
        })
        .with_structured(json!({
            "status": "ok",
            "target_id": target_id,
            "tab_id": tab_id,
            "ref": ext_ref,
            "frame": entry.frame.kind.as_str(),
            "changed": changed,
            "value": outcome["value"],
            "label": outcome["label"],
        }))
    }
}

// ── browser_dialog ──────────────────────────────────────────────────────────

pub struct BrowserDialogTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserDialogTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        Self {
            def: ToolDef {
                name: "browser_dialog".into(),
                description: "Inspect or resolve a page-owned JavaScript alert, confirm, prompt, or beforeunload dialog on one exactly-bound tab. This never handles browser permission UI, extension UI, native dialogs, or file pickers. Inspect returns an opaque dialog_id; accept/dismiss require that exact current id. Resolution defaults to background delivery; Linux callers must explicitly request foreground delivery because Chromium's native modal cannot be resolved there without changing foreground posture.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "target_id": schema_target_id(),
                        "tab_id": schema_tab_id(),
                        "session": schema_session(),
                        "action": { "type": "string", "enum": ["inspect", "accept", "dismiss"], "description": "inspect returns the current dialog and its dialog_id; accept or dismiss resolves that exact dialog." },
                        "dialog_id": { "type": "string", "description": "Opaque current dialog generation returned by action=inspect." },
                        "prompt_text": { "type": "string", "description": "Sensitive response text, valid only when accepting a prompt dialog." },
                        "delivery_mode": {
                            "type": "string",
                            "enum": ["background", "foreground"],
                            "default": "background",
                            "description": "Requested foreground posture for accept/dismiss. Linux Chromium requires foreground; inspect is read-only."
                        }
                    },
                    "required": ["target_id", "tab_id", "action"],
                    "additionalProperties": true
                }),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: true,
            },
            engine,
        }
    }
}

#[async_trait]
impl Tool for BrowserDialogTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn protected_resource_ownership(
        &self,
        adapter_id: &str,
        args: &Value,
    ) -> ProtectedResourceOwnership {
        if matches!(
            adapter_id,
            "private_observation" | "browser_consequential_action"
        ) {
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
        if matches!(
            adapter_id,
            "private_observation" | "browser_consequential_action"
        ) {
            browser_protected_resource_scope(&self.engine, args, "browser_dialog").await
        } else {
            Ok(None)
        }
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id, action) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("action"),
        ) {
            (Ok(target), Ok(tab), Ok(action)) => (target, tab, action),
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => return error,
        };
        if !matches!(action.as_str(), "inspect" | "accept" | "dismiss") {
            return ToolResult::error("action must be inspect, accept, or dismiss");
        }
        let delivery_mode = args
            .opt_str("delivery_mode")
            .unwrap_or_else(|| "background".into());
        if !matches!(delivery_mode.as_str(), "background" | "foreground") {
            return ToolResult::error("delivery_mode must be background or foreground");
        }
        let session = match require_explicit_session(&args) {
            Ok(session) => session,
            Err(error) => return error,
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
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await
        {
            Ok(validated) => validated,
            Err(refusal) => return refusal.to_tool_result(),
        };
        if cfg!(target_os = "linux") && action != "inspect" && delivery_mode == "background" {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserInputTrustUnavailable,
                "Chromium's native JavaScript modal cannot be resolved on Linux without changing foreground posture; retry with delivery_mode=\"foreground\"",
            )
            .with_detail(json!({ "supported_delivery_mode": "foreground" }))
            .to_tool_result();
        }
        let conn = &validated.conn;
        let cdp_session = validated.cdp_session.as_str();
        let cdp_target_id = validated.tab.cdp_target_id.as_str();
        if conn.dialog_state(cdp_target_id).is_none() && !conn.has_dialog_session(cdp_target_id) {
            // Register before Page.enable so an opening event delivered before
            // the command reply is still attributed to the exact target. A
            // renderer blocked by an unseen dialog never answers, so use the
            // short subscription deadline rather than the full call timeout.
            conn.register_dialog_session(cdp_session, cdp_target_id);
            if let Err(error) = conn
                .call_with_timeout(
                    Some(cdp_session),
                    "Page.enable",
                    json!({}),
                    DIALOG_SUBSCRIPTION_TIMEOUT,
                )
                .await
            {
                if conn.dialog_state(cdp_target_id).is_none() {
                    conn.unregister_dialog_session(cdp_session, cdp_target_id);
                    return BrowserRefusal::new(
                        BrowserRefusalCode::BrowserActionUnavailable,
                        format!("the exact tab does not expose JavaScript dialog events: {error}"),
                    )
                    .to_tool_result();
                }
            }
            tokio::task::yield_now().await;
        }

        let Some(dialog) = conn.dialog_state(cdp_target_id) else {
            return if action == "inspect" {
                ToolResult::text(format!(
                    "no page-owned JavaScript dialog is open in {tab_id}"
                ))
                .with_structured(json!({
                    "status": "ok", "target_id": target_id, "tab_id": tab_id,
                    "present": false
                }))
            } else {
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserActionUnavailable,
                    "no current page-owned JavaScript dialog exists on the exact tab",
                )
                .to_tool_result()
            };
        };
        let dialog_id = dialog_capability_id(dialog.generation);
        if action == "inspect" {
            return ToolResult::text(format!("{} dialog is open in {tab_id}", dialog.kind))
                .with_structured(json!({
                    "status": "ok", "target_id": target_id, "tab_id": tab_id,
                    "present": true, "dialog_id": dialog_id, "kind": dialog.kind,
                    "resolvable": !dialog.detached
                }));
        }
        if dialog.detached {
            // Chromium lets only the session that saw the dialog open resolve
            // it; every other session is told none is showing.
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                "the dialog's CDP session was detached, so the driver cannot resolve it; close it in the browser",
            )
            .with_detail(json!({ "dialog": dialog_block(&dialog) }))
            .to_tool_result();
        }

        let supplied_id = match args.require_str("dialog_id") {
            Ok(id) => id,
            Err(error) => return error,
        };
        if supplied_id != dialog_id {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                "the dialog capability is stale or belongs to another dialog",
            )
            .to_tool_result();
        }
        let prompt_text = args.opt_str("prompt_text");
        if prompt_text.is_some() && (action != "accept" || dialog.kind != "prompt") {
            return ToolResult::error("prompt_text is valid only when accepting a prompt dialog");
        }
        let mut params = json!({ "accept": action == "accept" });
        if let Some(text) = prompt_text {
            params["promptText"] = Value::String(text);
        }
        match conn
            .call(
                Some(&dialog.session_id),
                "Page.handleJavaScriptDialog",
                params,
            )
            .await
        {
            Ok(_) => {
                conn.clear_dialog_state(cdp_target_id, dialog.generation);
                ToolResult::text(format!("{action}ed {} dialog in {tab_id}", dialog.kind))
                    .with_structured(json!({
                        "status": "ok", "target_id": target_id, "tab_id": tab_id,
                        "dialog_id": dialog_id, "kind": dialog.kind, "action": action
                    }))
            }
            // The journal only mirrors Chromium. If the close event was lost,
            // the dialog's own session saying none is showing wins.
            Err(error)
                if error.to_string().contains("(-32602)")
                    && error.to_string().contains("No dialog is showing") =>
            {
                conn.clear_dialog_state(cdp_target_id, dialog.generation);
                BrowserRefusal::new(
                    BrowserRefusalCode::BrowserActionUnavailable,
                    "the dialog is no longer showing on the exact tab; refresh page state",
                )
                .with_detail(json!({ "dialog": { "present": false } }))
                .to_tool_result()
            }
            Err(error) => BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!("the exact JavaScript dialog could not be resolved: {error}"),
            )
            .to_tool_result(),
        }
    }
}

// ── browser_set_input_files ─────────────────────────────────────────────────

pub struct BrowserSetInputFilesTool {
    def: ToolDef,
    engine: Arc<BrowserEngine>,
}

impl BrowserSetInputFilesTool {
    pub fn new(engine: Arc<BrowserEngine>) -> Self {
        Self {
            def: ToolDef {
                name: "browser_set_input_files".into(),
                description: "Assign one or more explicit absolute local files to an exact live <input type=file> ref through CDP. This bypasses native file pickers, rejects symlinks and non-regular files, and never returns local paths.".into(),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "target_id": schema_target_id(),
                        "tab_id": schema_tab_id(),
                        "session": schema_session(),
                        "ref": schema_ref(),
                        "files": {
                            "type": "array", "minItems": 1, "maxItems": 32,
                            "description": "Absolute paths of 1 to 32 local regular files to assign to the input.",
                            "items": { "type": "string", "description": "Absolute path to one local regular file." }
                        }
                    },
                    "required": ["target_id", "tab_id", "ref", "files"],
                    "additionalProperties": true
                }),
                read_only: false,
                destructive: false,
                idempotent: false,
                open_world: true,
            },
            engine,
        }
    }
}

fn validated_upload_paths(args: &Value) -> Result<Vec<String>, ToolResult> {
    let Some(files) = args.get("files").and_then(Value::as_array) else {
        return Err(ToolResult::error(
            "files must be a non-empty array of absolute paths",
        ));
    };
    if files.is_empty() || files.len() > 32 {
        return Err(ToolResult::error(
            "files must contain between 1 and 32 paths",
        ));
    }
    files
        .iter()
        .map(|value| {
            let raw = value
                .as_str()
                .ok_or_else(|| ToolResult::error("every files entry must be a string"))?;
            let path = std::path::Path::new(raw);
            if !path.is_absolute() {
                return Err(ToolResult::error("every upload path must be absolute"));
            }
            let metadata = std::fs::symlink_metadata(path)
                .map_err(|_| ToolResult::error("an approved upload path does not exist"))?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(ToolResult::error(
                    "upload paths must name regular files directly, not links or directories",
                ));
            }
            std::fs::canonicalize(path)
                .map(|path| path.to_string_lossy().into_owned())
                .map_err(|_| ToolResult::error("an upload path could not be canonicalized"))
        })
        .collect()
}

#[async_trait]
impl Tool for BrowserSetInputFilesTool {
    fn def(&self) -> &ToolDef {
        &self.def
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        let (target_id, tab_id, ext_ref) = match (
            args.require_str("target_id"),
            args.require_str("tab_id"),
            args.require_str("ref"),
        ) {
            (Ok(target), Ok(tab), Ok(ext_ref)) => (target, tab, ext_ref),
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => return error,
        };
        let files = match validated_upload_paths(&args) {
            Ok(files) => files,
            Err(error) => return error,
        };
        let session = match require_explicit_session(&args) {
            Ok(session) => session,
            Err(error) => return error,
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
            .revalidate_for_mutation(&session, &target_id, Some(&tab_id))
            .await
        {
            Ok(validated) => validated,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let entry = match self
            .engine
            .store
            .resolve_ref(&session, &target_id, &tab_id, &ext_ref)
        {
            Ok(entry) => entry,
            Err(refusal) => return refusal.to_tool_result(),
        };
        if entry.semantic && !entry.actions.contains(&BrowserActionKind::Upload) {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                "the semantic ref is not a file-upload control",
            )
            .to_tool_result();
        }
        let cdp_session = match self
            .engine
            .frame_session_for_mutation(&session, &target_id, &tab_id, &validated, &entry.frame)
            .await
        {
            Ok(session) => session,
            Err(refusal) => return refusal.to_tool_result(),
        };
        let described = match validated
            .conn
            .call(
                Some(&cdp_session),
                "DOM.describeNode",
                json!({ "backendNodeId": entry.backend_node_id }),
            )
            .await
        {
            Ok(node) => node,
            Err(_) => {
                return BrowserRefusal::new(
                    BrowserRefusalCode::BrowserRefStale,
                    "the upload ref no longer resolves in the live page",
                )
                .to_tool_result()
            }
        };
        let node = &described["node"];
        let attributes = node["attributes"].as_array().cloned().unwrap_or_default();
        let is_file_input = node["nodeName"]
            .as_str()
            .is_some_and(|name| name.eq_ignore_ascii_case("input"))
            && attributes.chunks_exact(2).any(|pair| {
                pair[0]
                    .as_str()
                    .is_some_and(|name| name.eq_ignore_ascii_case("type"))
                    && pair[1]
                        .as_str()
                        .is_some_and(|value| value.eq_ignore_ascii_case("file"))
            });
        if !is_file_input {
            return BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                "the live ref is not an input[type=file] element",
            )
            .to_tool_result();
        }
        match validated
            .conn
            .call(
                Some(&cdp_session),
                "DOM.setFileInputFiles",
                json!({ "backendNodeId": entry.backend_node_id, "files": files }),
            )
            .await
        {
            Ok(_) => ToolResult::text(format!("assigned {} file(s) in {tab_id}", files.len()))
                .with_structured(json!({
                    "status": "ok", "target_id": target_id, "tab_id": tab_id,
                    "ref": ext_ref, "frame": entry.frame.kind.as_str(), "file_count": files.len()
                })),
            Err(error) => BrowserRefusal::new(
                BrowserRefusalCode::BrowserActionUnavailable,
                format!("the browser refused the exact file input assignment: {error}"),
            )
            .to_tool_result(),
        }
    }
}

#[cfg(all(test, feature = "script"))]
pub(super) fn eval_typed_text_check_in_js(declaration: &str, body: &str) -> Value {
    let runtime = rquickjs::Runtime::new().expect("quickjs runtime");
    let context = rquickjs::Context::full(&runtime).expect("quickjs context");
    context.with(|ctx| {
        let script =
            format!("const check = ({declaration}); JSON.stringify((() => {{ {body} }})())");
        let encoded: String = ctx
            .eval(script)
            .expect("evaluate typed_text_present check in QuickJS");
        serde_json::from_str(&encoded).expect("decode QuickJS JSON result")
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
        for action in cua_driver_contract::ACTION_RESULT_TOOLS
            .iter()
            .filter(|name| name.starts_with("browser_"))
        {
            assert!(names.iter().any(|name| name == action), "{action}");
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
            state.def().input_schema["properties"]["include_screenshot"]["default"],
            false
        );

        let prepare = BrowserPrepareTool::new(e.clone());
        assert!(prepare.def().destructive);
        assert!(!prepare.def().idempotent);
        let prepare_properties = prepare.def().input_schema["properties"]
            .as_object()
            .expect("browser_prepare properties");
        assert!(!prepare_properties.contains_key("consent"));
        assert!(!prepare_properties.contains_key("allow_restart"));
        assert!(!prepare_properties.contains_key("approval_token"));

        let dialog = BrowserDialogTool::new(e.clone());
        assert_eq!(
            dialog.def().input_schema["properties"]["delivery_mode"]["default"],
            "background"
        );

        for (def, name) in [
            (
                BrowserPrepareTool::new(e.clone()).def().clone(),
                "browser_prepare",
            ),
            (
                BrowserNavigateTool::new(e.clone()).def().clone(),
                "browser_navigate",
            ),
            (
                BrowserMotionPolicyTool::new(e.clone()).def().clone(),
                "browser_motion_policy",
            ),
            (
                BrowserClickTool::new(e.clone()).def().clone(),
                "browser_click",
            ),
            (
                BrowserTypeTool::new(e.clone()).def().clone(),
                "browser_type",
            ),
            (
                BrowserSelectTool::new(e.clone()).def().clone(),
                "browser_select",
            ),
            (
                BrowserDialogTool::new(e.clone()).def().clone(),
                "browser_dialog",
            ),
            (
                BrowserSetInputFilesTool::new(e.clone()).def().clone(),
                "browser_set_input_files",
            ),
            (
                BrowserDownloadTool::new(e.clone()).def().clone(),
                "browser_download",
            ),
            (
                BrowserPointerTool::new(e.clone()).def().clone(),
                "browser_pointer",
            ),
        ] {
            assert_eq!(def.name, name);
            assert!(!def.read_only, "{name} is a mutation");
            assert!(def.input_schema["properties"].is_object(), "{name} schema");
        }
        // Every browser mutation can affect web or browser state outside the
        // client, even when the immediate delivery route is local CDP.
        for def in [
            BrowserPrepareTool::new(e.clone()).def().clone(),
            BrowserNavigateTool::new(e.clone()).def().clone(),
            BrowserMotionPolicyTool::new(e.clone()).def().clone(),
            BrowserClickTool::new(e.clone()).def().clone(),
            BrowserTypeTool::new(e.clone()).def().clone(),
            BrowserSelectTool::new(e.clone()).def().clone(),
            BrowserDialogTool::new(e.clone()).def().clone(),
            BrowserSetInputFilesTool::new(e.clone()).def().clone(),
            BrowserDownloadTool::new(e.clone()).def().clone(),
            BrowserPointerTool::new(e.clone()).def().clone(),
        ] {
            assert!(def.open_world, "{} can affect open-world state", def.name);
        }
        assert!(BrowserDownloadTool::new(e.clone()).def().destructive);
    }

    #[test]
    fn upload_paths_are_absolute_regular_files_and_outputs_need_no_path() {
        let path = std::env::temp_dir().join(format!("cua-upload-{}.txt", uuid::Uuid::new_v4()));
        std::fs::write(&path, b"fixture").unwrap();
        let args = json!({ "files": [path.to_string_lossy()] });
        let validated = validated_upload_paths(&args).unwrap();
        assert_eq!(validated.len(), 1);
        assert!(std::path::Path::new(&validated[0]).is_absolute());
        assert!(validated_upload_paths(&json!({ "files": ["relative.txt"] })).is_err());
        std::fs::remove_file(path).unwrap();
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
    async fn snapshot_rejects_non_boolean_include_screenshot() {
        let result = GetBrowserStateTool::new(engine())
            .invoke(json!({
                "target_id": "bt-fixture",
                "tab_id": "tab-fixture",
                "session": "browser-run",
                "include_screenshot": "yes"
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(matches!(
            &result.content[0],
            Content::Text { text, .. } if text.contains("expected boolean")
        ));
    }

    async fn invalid_arguments_detail(args: Value) -> String {
        let result = GetBrowserStateTool::new(engine()).invoke(args).await;
        assert_eq!(result.is_error, Some(true));
        let structured = structured(&result);
        assert_eq!(structured["code"], "invalid_arguments", "{structured}");
        assert_eq!(structured["tool"], "get_browser_state");
        structured["detail"].as_str().expect("detail").to_owned()
    }

    #[tokio::test]
    async fn incomplete_mode_arguments_name_both_modes() {
        let cases = [
            json!({}),
            json!({ "session": "run-1" }),
            json!({ "pid": 1, "session": "run-1" }),
            json!({ "window_id": 7, "session": "run-1" }),
            json!({ "tab_id": "tab-fixture", "session": "run-1" }),
            json!({ "pid": 1, "tab_id": "tab-fixture", "session": "run-1" }),
            json!({ "window_id": 7, "tab_id": "tab-fixture", "session": "run-1" }),
            json!({ "pid": "1", "window_id": 7, "session": "run-1" }),
            json!({ "pid": 1, "window_id": "7", "session": "run-1" }),
            json!({ "pid": true, "window_id": 7 }),
            json!({ "pid": 1.5, "window_id": 7 }),
            json!({ "pid": u64::MAX, "window_id": 7 }),
            json!({ "pid": 1, "window_id": -1 }),
            json!({ "pid": 1, "window_id": 7.5 }),
            json!({ "pid": null, "window_id": null, "target_id": null, "tab_id": null }),
        ];
        for args in cases {
            let detail = invalid_arguments_detail(args.clone()).await;
            assert!(
                detail.contains("pid + window_id") && detail.contains("target_id + tab_id"),
                "{args}: {detail}"
            );
        }
        let detail = invalid_arguments_detail(json!({ "pid": 1 })).await;
        assert!(detail.contains("got only pid"), "{detail}");
        assert!(
            detail.contains("missing a valid integer window_id"),
            "{detail}"
        );
        let detail = invalid_arguments_detail(json!({ "window_id": 7 })).await;
        assert!(detail.contains("missing a valid integer pid"), "{detail}");
        for args in [
            json!({ "tab_id": "t" }),
            json!({ "tab_id": "t", "target_id": null }),
            json!({ "tab_id": "t", "target_id": 7 }),
        ] {
            let detail = invalid_arguments_detail(args).await;
            assert!(detail.contains("add target_id"), "{detail}");
            assert!(detail.contains("string target_id"), "{detail}");
        }
        let detail = invalid_arguments_detail(json!({})).await;
        assert!(detail.contains("none of"), "{detail}");
    }

    #[tokio::test]
    async fn target_without_tab_names_both_modes_and_keeps_refusal_code() {
        for args in [
            json!({ "target_id": "bt-fixture", "session": "run-1" }),
            json!({ "target_id": "bt-fixture", "tab_id": null, "session": "run-1" }),
            json!({ "target_id": "bt-fixture", "tab_id": 7, "session": "run-1" }),
            json!({ "target_id": "bt-fixture", "pid": 1, "window_id": 7, "session": "run-1" }),
        ] {
            let result = GetBrowserStateTool::new(engine()).invoke(args).await;
            let s = structured(&result);
            let message = s["refusal"]["message"].as_str().expect("refusal message");
            assert_eq!(s["status"], "refused", "{s}");
            assert_eq!(s["refusal"]["code"], "browser_tab_required", "{s}");
            assert!(
                message.contains("pid + window_id") && message.contains("target_id + tab_id"),
                "{s}"
            );
            assert!(message.contains("string"), "{s}");
        }
    }

    #[tokio::test]
    async fn complete_modes_keep_their_existing_routing() {
        for (args, code) in [
            (
                json!({ "pid": 2, "window_id": 7, "session": "run-1" }),
                "browser_route_unavailable",
            ),
            (
                json!({ "target_id": "bt-fixture", "tab_id": "tab-fixture", "session": "run-1" }),
                "browser_binding_stale",
            ),
            // A target_id still selects snapshot mode even with bind fields.
            (
                json!({ "pid": 2, "window_id": 7, "target_id": "bt-fixture", "tab_id": "tab-fixture", "session": "run-1" }),
                "browser_binding_stale",
            ),
        ] {
            let result = GetBrowserStateTool::new(engine()).invoke(args).await;
            let s = structured(&result);
            assert_eq!(s["status"], "refused", "{s}");
            assert_eq!(s["refusal"]["code"], code, "{s}");
        }
    }

    #[tokio::test]
    async fn screenshot_options_refuse_without_a_requested_screenshot() {
        for options in [
            json!({"screenshot_format": "jpeg"}),
            json!({"screenshot_quality": 80}),
            json!({"max_image_dimension": 1280}),
            json!({"screenshot_clip": {"x": 0, "y": 0, "width": 10, "height": 10}}),
            json!({"include_screenshot": false, "screenshot_format": "png"}),
        ] {
            let mut args = json!({
                "target_id": "bt-fixture",
                "tab_id": "tab-fixture",
                "session": "browser-run"
            });
            for (key, value) in options.as_object().unwrap() {
                args[key] = value.clone();
            }
            assert_eq!(
                invalid_arguments_detail(args).await,
                "screenshot_format, screenshot_quality, max_image_dimension, and screenshot_clip \
                 apply only with include_screenshot: true"
            );
        }
    }

    #[tokio::test]
    async fn screenshot_quality_refuses_without_jpeg() {
        assert_eq!(
            invalid_arguments_detail(json!({
                "target_id": "bt-fixture",
                "tab_id": "tab-fixture",
                "session": "browser-run",
                "include_screenshot": true,
                "screenshot_quality": 80
            }))
            .await,
            "screenshot_quality applies only with screenshot_format: \"jpeg\""
        );
    }

    #[tokio::test]
    async fn bind_mode_refuses_a_screenshot_request_it_cannot_capture() {
        assert_eq!(
            invalid_arguments_detail(json!({
                "pid": 4242,
                "window_id": 7,
                "session": "browser-run",
                "include_screenshot": true
            }))
            .await,
            "include_screenshot requires snapshot mode: call get_browser_state again with the \
             returned target_id and tab_id"
        );
        for field in [
            "screenshot_format",
            "screenshot_quality",
            "max_image_dimension",
            "screenshot_clip",
        ] {
            let value = match field {
                "screenshot_format" => json!("jpeg"),
                "screenshot_clip" => json!({"x": 0, "y": 0, "width": 10, "height": 10}),
                _ => json!(80),
            };
            let mut args = json!({"pid": 4242, "window_id": 7, "session": "browser-run"});
            args[field] = value;
            assert_eq!(
                invalid_arguments_detail(args).await,
                "screenshot_format, screenshot_quality, max_image_dimension, and screenshot_clip \
                 require snapshot mode with include_screenshot: true"
            );
        }
    }

    #[tokio::test]
    async fn screenshot_clip_refuses_a_malformed_region_before_any_capture() {
        let shape = |got: &str| {
            format!(
                "screenshot_clip must be an object with exactly x, y, width, and height as finite \
                 numbers, got {got}"
            )
        };
        let range = |got: &str| {
            format!("screenshot_clip needs x >= 0, y >= 0, width > 0, and height > 0, got {got}")
        };
        for (clip, expected) in [
            (json!([0, 0, 10, 10]), shape("[0,0,10,10]")),
            (
                json!({"x": 0, "y": 0, "width": 10}),
                shape(r#"{"width":10,"x":0,"y":0}"#),
            ),
            (
                json!({"x": 0, "y": 0, "width": 10, "height": 10, "scale": 2}),
                shape(r#"{"height":10,"scale":2,"width":10,"x":0,"y":0}"#),
            ),
            (
                json!({"x": 0, "y": 0, "w": 10, "height": 10}),
                shape(r#"{"height":10,"w":10,"x":0,"y":0}"#),
            ),
            (
                json!({"x": "0", "y": 0, "width": 10, "height": 10}),
                shape(r#"{"height":10,"width":10,"x":"0","y":0}"#),
            ),
            (
                json!({"x": f64::NAN, "y": 0, "width": 10, "height": 10}),
                shape(r#"{"height":10,"width":10,"x":null,"y":0}"#),
            ),
            (
                json!({"x": -1, "y": 0, "width": 10, "height": 10}),
                range(r#"{"height":10,"width":10,"x":-1,"y":0}"#),
            ),
            (
                json!({"x": 0, "y": 0, "width": 0, "height": 10}),
                range(r#"{"height":10,"width":0,"x":0,"y":0}"#),
            ),
            (
                json!({"x": 0, "y": 0, "width": 10, "height": -5}),
                range(r#"{"height":-5,"width":10,"x":0,"y":0}"#),
            ),
        ] {
            assert_eq!(
                invalid_arguments_detail(json!({
                    "target_id": "bt-fixture",
                    "tab_id": "tab-fixture",
                    "session": "browser-run",
                    "include_screenshot": true,
                    "screenshot_clip": clip
                }))
                .await,
                expected
            );
        }
    }

    #[tokio::test]
    async fn bind_mode_still_rejects_a_non_boolean_include_screenshot() {
        let result = GetBrowserStateTool::new(engine())
            .invoke(json!({
                "pid": 4242,
                "window_id": 7,
                "session": "browser-run",
                "include_screenshot": "yes"
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(matches!(
            &result.content[0],
            Content::Text { text, .. } if text == "Field include_screenshot has wrong type: expected boolean"
        ));
    }

    #[tokio::test]
    async fn bind_mode_refuses_include_snapshot() {
        for include_snapshot in [false, true] {
            assert_eq!(
                invalid_arguments_detail(json!({
                    "pid": 4242,
                    "window_id": 7,
                    "session": "browser-run",
                    "include_snapshot": include_snapshot
                }))
                .await,
                "include_snapshot applies only in snapshot mode (target_id + tab_id)"
            );
        }
    }

    #[tokio::test]
    async fn include_snapshot_false_requires_a_screenshot() {
        assert_eq!(
            invalid_arguments_detail(json!({
                "target_id": "bt-fixture",
                "tab_id": "tab-fixture",
                "session": "browser-run",
                "include_snapshot": false
            }))
            .await,
            "include_snapshot: false requires include_screenshot: true"
        );
    }

    #[tokio::test]
    async fn include_snapshot_false_refuses_snapshot_shaping_fields() {
        for (field, value) in [
            ("snapshot_format", json!("semantic_v2")),
            ("scope_ref", json!("p1:1")),
            ("query", json!("Reply")),
            ("continuation", json!("next")),
        ] {
            let mut args = json!({
                "target_id": "bt-fixture",
                "tab_id": "tab-fixture",
                "session": "browser-run",
                "include_snapshot": false,
                "include_screenshot": true
            });
            args[field] = value;
            assert_eq!(
                invalid_arguments_detail(args).await,
                "snapshot_format, scope_ref, query, and continuation cannot be combined with \
                 include_snapshot: false",
                "{field}"
            );
        }
    }

    #[tokio::test]
    async fn non_boolean_include_snapshot_is_a_type_error() {
        let result = GetBrowserStateTool::new(engine())
            .invoke(json!({
                "target_id": "bt-fixture",
                "tab_id": "tab-fixture",
                "session": "browser-run",
                "include_snapshot": "no"
            }))
            .await;
        assert_eq!(result.is_error, Some(true));
        assert!(matches!(
            &result.content[0],
            Content::Text { text, .. } if text == "Field include_snapshot has wrong type: expected boolean"
        ));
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
            evict_idle_with_prefix(Duration::ZERO, &owner),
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
            crate::session::evict_idle_with_prefix(Duration::ZERO, &session),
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
            crate::session::evict_idle_with_prefix(Duration::ZERO, &session),
            vec![session.clone()]
        );
        assert!(ownership.reprove_driver_owned_process(&session, &reused));
        crate::session::end_session(&session);
    }

    #[tokio::test]
    async fn mutations_on_unknown_targets_refuse_binding_stale() {
        let e = engine();
        for result in [
            BrowserNavigateTool::new(e.clone())
                .invoke(json!({
                    "target_id": "bt999", "tab_id": "tab1",
                    "url": "https://example.test", "_session_id": "run-1"
                }))
                .await,
            BrowserClickTool::new(e.clone())
                .invoke(json!({
                    "target_id": "bt999", "tab_id": "tab1", "ref": "p1:0",
                    "_session_id": "run-1"
                }))
                .await,
            BrowserTypeTool::new(e)
                .invoke(json!({
                    "target_id": "bt999", "tab_id": "tab1", "text": "hi",
                    "_session_id": "run-1"
                }))
                .await,
        ] {
            assert_eq!(
                structured(&result)["refusal"]["code"],
                "browser_binding_stale",
                "unknown capability must refuse, not error"
            );
        }
    }

    #[tokio::test]
    async fn mutations_reject_bad_url_and_bad_route_before_binding() {
        let e = engine();
        let nav = BrowserNavigateTool::new(e.clone())
            .invoke(json!({
                "target_id": "bt1", "tab_id": "tab1", "url": "file:///etc/passwd",
                "_session_id": "run-1"
            }))
            .await;
        assert_eq!(nav.is_error, Some(true));

        let click = BrowserClickTool::new(e)
            .invoke(json!({
                "target_id": "bt1", "tab_id": "tab1", "ref": "p1:0",
                "input_route": "sneaky", "_session_id": "run-1"
            }))
            .await;
        assert_eq!(click.is_error, Some(true));
    }

    #[tokio::test]
    async fn heuristic_bindings_refuse_mutation() {
        use crate::browser::types::{BindingQuality, Rect};
        use indexmap::IndexMap;
        use std::collections::HashMap;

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
                snapshots: HashMap::new(),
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

        let result = BrowserTypeTool::new(e)
            .invoke(json!({
                "target_id": target_id, "tab_id": tab_id, "text": "hi",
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
        use std::collections::HashMap;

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
                snapshots: HashMap::new(),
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

        let result = BrowserNavigateTool::new(e)
            .invoke(json!({
                "target_id": target_id, "tab_id": tab_id,
                "url": "https://example.test", "_session_id": "run-1"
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
        use std::collections::HashMap;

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
                    snapshots: HashMap::new(),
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

    #[cfg(feature = "script")]
    #[test]
    fn typed_text_present_check_skips_password_inputs_and_reads_plain_fields() {
        let check_input = |type_expr: &str, value: &str, probe: &str| {
            let value_js = serde_json::to_string(value).unwrap();
            let probe_js = serde_json::to_string(probe).unwrap();
            eval_typed_text_check_in_js(
                TYPED_TEXT_PRESENT_CHECK,
                &format!(
                    "let readValue = false; \
                     const el = {{ tagName: 'INPUT', {type_expr} \
                     get value() {{ readValue = true; return {value_js}; }} }}; \
                     return {{ result: check.call(el, {probe_js}), readValue }};"
                ),
            )
        };

        for input_type in ["password", "PASSWORD", "Password"] {
            let type_expr = format!("type: {},", serde_json::to_string(input_type).unwrap());
            for probe in ["hunter", "2", "zzz"] {
                let out = check_input(&type_expr, "hunter2", probe);
                assert_eq!(
                    out,
                    json!({ "result": Value::Null, "readValue": false }),
                    "type={input_type} probe={probe:?}"
                );
            }
        }

        let nested_password = eval_typed_text_check_in_js(
            TYPED_TEXT_PRESENT_CHECK,
            "let readValue = false; \
             const child = { tagName: 'INPUT', type: 'password', \
             get value() { readValue = true; return 'hunter2'; } }; \
             const root = { activeElement: child }; \
             const host = { tagName: 'DIV', getRootNode: () => root, contains: (n) => n === child }; \
             return { result: check.call(host, 'hunter'), readValue };",
        );
        assert_eq!(
            nested_password,
            json!({ "result": Value::Null, "readValue": false })
        );

        for input_type in ["text", "TEXT", "search", "tel"] {
            let type_expr = format!("type: {},", serde_json::to_string(input_type).unwrap());
            assert_eq!(
                check_input(&type_expr, "hello world", "hello"),
                json!({ "result": true, "readValue": true }),
                "type={input_type}"
            );
            assert_eq!(
                check_input(&type_expr, "hello world", "bye"),
                json!({ "result": false, "readValue": true }),
                "type={input_type}"
            );
        }

        for type_expr in ["type: 'email',", "type: 'number',", "type: null,", ""] {
            assert_eq!(
                check_input(type_expr, "value", "val"),
                json!({ "result": Value::Null, "readValue": false }),
                "type_expr={type_expr}"
            );
        }

        let textarea = eval_typed_text_check_in_js(
            TYPED_TEXT_PRESENT_CHECK,
            "const el = { tagName: 'TEXTAREA', value: 'line one' }; \
             return [check.call(el, 'one'), check.call(el, 'two')];",
        );
        assert_eq!(textarea, json!([true, false]));

        let contenteditable = eval_typed_text_check_in_js(
            TYPED_TEXT_PRESENT_CHECK,
            "const el = { tagName: 'DIV', isContentEditable: true, innerText: 'a\\u00a0\\u00a0b ' }; \
             return [check.call(el, 'a  b '), check.call(el, 'a b '), check.call(el, 'c')];",
        );
        assert_eq!(contenteditable, json!([true, true, false]));
    }

    #[tokio::test]
    async fn typed_text_present_degrades_to_none_on_null_and_timeout() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::browser::mock_cdp::{MockCdpServer, MockReply};

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_for_handler = calls.clone();
        let server = MockCdpServer::start(Arc::new(move |call| {
            assert_eq!(call.method, "Runtime.callFunctionOn");
            match calls_for_handler.fetch_add(1, Ordering::SeqCst) {
                0 => MockReply::ok(json!({ "result": { "value": Value::Null } })),
                1 => MockReply::hang(),
                _ => MockReply::ok(json!({ "result": { "value": true } })),
            }
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();

        assert_eq!(
            typed_text_present(&conn, "tab-sess-1", "obj-1", "hi", Duration::from_secs(1)).await,
            None
        );

        let timed_out = tokio::time::timeout(
            Duration::from_secs(1),
            typed_text_present(
                &conn,
                "tab-sess-1",
                "obj-1",
                "hi",
                Duration::from_millis(50),
            ),
        )
        .await
        .expect("timed-out readback must return within its bounded deadline");
        assert_eq!(timed_out, None);

        assert_eq!(
            typed_text_present(&conn, "tab-sess-1", "obj-1", "hi", Duration::from_secs(1)).await,
            Some(true)
        );
        assert_eq!(calls.load(Ordering::SeqCst), 3);
    }
}
