// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! BrowserEngine — the semantic core behind the five browser tools.
//!
//! Owns the target/ref store, the CDP connection pool, and every
//! exact-or-refused decision. The platform adapter is consulted for OS
//! identity only; nothing here trusts a cached fact across a mutation
//! boundary — [`BrowserEngine::revalidate_for_mutation`] re-proves the
//! full chain (process fingerprint → native ownership/bounds → endpoint
//! ownership → CDP target type/window) before any input or navigation,
//! and [`BrowserEngine::frame_session_for_mutation`] additionally
//! re-proves the ref's frame/document identity (frame id + loader id,
//! and for OOPIFs the child target attached beneath the proven tab)
//! before the ref is touched.
//!
//! Snapshot composition (v2 DOM-ref slice):
//! - Shadow DOM is composed into the main-frame walk (`pierce: true`),
//!   skipping user-agent shadow roots.
//! - Same-process iframes are walked via `contentDocument` and their
//!   refs carry the child frame's identity from `Page.getFrameTree`.
//! - OOPIFs are reached only when `Target.setAutoAttach` capability-
//!   tests successfully on the tab's own session; child sessions are
//!   accepted solely from `Target.attachedToTarget` events scoped to
//!   that session (containment beneath the proven tab target).
//! - Whenever a frame's identity cannot be proven, its content is
//!   omitted from the snapshot — never guessed.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};

use base64::{engine::general_purpose::STANDARD as BASE64, Engine as _};
use indexmap::IndexMap;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::session::register_scoped_fallible_session_end_hook;

use super::binding::{
    cardinality_exact_candidate, correlate, correlate_with_native_windows,
    diagnose_ambiguous_window, diagnose_correlation_loss, diagnose_unbound_window,
    selected_tab_target_id, title_broke_a_bounds_tie, BindingOutcome, CdpWindowCandidate,
};
use super::cdp_ws::{CdpConnection, CdpPool};
use super::grant::{Attachment, ExistingProfileGrant, ExistingProfileGrants, GrantLookup};
use super::mutation::{MutationGates, MutationKey};
use super::platform::{
    BrowserConsentOutcome, BrowserConsentRequest, BrowserPlatform, BrowserVisualAction,
    BrowserVisualActionKind,
};
use super::prepare::{IsolatedLaunchBreaker, ManagedBrowsers};
use super::reconnect::{ReconnectGates, ReconnectKey};
use super::refusal::{BrowserRefusal, BrowserRefusalCode};
use super::semantic::{
    build_dom_index, build_layout_index, compose_accessibility_tree, parse_viewport,
    OmissionCounts, SemanticDocument, SemanticNode, DEFAULT_SEMANTIC_NODE_BUDGET,
    SEMANTIC_COMPUTED_STYLES,
};
use super::store::{
    format_ref, BrowserStore, BrowserVisibility, FrameIdentity, FrameKind, FrameRef, RefEntry,
    SemanticContinuation, SemanticScope, SnapshotRecord, TabRecord, TargetRecord,
};
use super::types::{
    BindingQuality, BrowserClassification, BrowserEngineFamily, BrowserProcessRole,
    EndpointAccessClass, NativeWindowInfo, OwnedEndpoint, Rect,
};

/// Bounds tolerance (device pixels) for native ↔ CDP window correlation.
/// Absorbs window-shadow and DIP-rounding differences.
pub const BOUNDS_TOLERANCE_PX: f64 = 8.0;

/// Cap on refs minted per snapshot — keeps snapshots bounded on
/// pathological pages. The truncation is reported in the tool output.
pub const MAX_REFS_PER_SNAPSHOT: usize = 300;
/// Hard cap for decoded tab screenshots returned through MCP. This bounds a
/// compromised or malformed endpoint before its response reaches consumers.
const MAX_BROWSER_SCREENSHOT_BYTES: usize = 16 * 1024 * 1024;

/// Reply deadline for the `Page.enable` dialog subscription, sent on a tab's
/// first attach and retried by `browser_dialog`.
pub(crate) const DIALOG_SUBSCRIPTION_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(2);

pub struct BrowserEngine {
    pub(crate) platform: Arc<dyn BrowserPlatform>,
    pub(crate) store: BrowserStore,
    pub(crate) pool: CdpPool,
    pub(crate) managed_browsers: ManagedBrowsers,
    pub(crate) isolated_launch_breaker: IsolatedLaunchBreaker,
    pub(crate) existing_profile_grants: Arc<ExistingProfileGrants>,
    pub(crate) approval_broker: Arc<crate::consent::ApprovalBroker>,
    pub(crate) protected_resource_ownership: Arc<crate::consent::ProtectedResourceOwnershipStore>,
    mutation_gates: MutationGates,
    reconnect_gates: ReconnectGates,
    session_end_hook: Mutex<Option<crate::session::SessionEndHookRegistration>>,
    weak_self: Weak<Self>,
}

fn live_engines() -> &'static Mutex<Vec<Weak<BrowserEngine>>> {
    static ENGINES: std::sync::OnceLock<Mutex<Vec<Weak<BrowserEngine>>>> =
        std::sync::OnceLock::new();
    ENGINES.get_or_init(|| Mutex::new(Vec::new()))
}

/// End every parked existing-profile grant in this process and close the
/// sockets they kept open. Used when the person revokes all driver sessions:
/// revocation must not leave an already-consented browser socket waiting for
/// the next session.
pub async fn close_parked_browser_sockets() {
    let engines: Vec<Arc<BrowserEngine>> = {
        let mut engines = live_engines().lock().unwrap();
        engines.retain(|engine| engine.strong_count() > 0);
        engines.iter().filter_map(Weak::upgrade).collect()
    };
    for engine in engines {
        engine.close_parked_sockets().await;
    }
}

fn refuse(code: BrowserRefusalCode, msg: impl Into<String>) -> BrowserRefusal {
    BrowserRefusal::new(code, msg)
}

fn authorize_live_browser_origin(
    manifest: Option<&crate::session_manifest::SessionManifest>,
    live_url: &str,
) -> Result<(), BrowserRefusal> {
    let manifest = manifest.ok_or_else(|| {
        refuse(
            BrowserRefusalCode::BrowserOriginOutsideScope,
            "the capability manifest is unavailable",
        )
    })?;
    manifest
        .authorize_browser_url(live_url)
        .map_err(|error| refuse(BrowserRefusalCode::BrowserOriginOutsideScope, error))
}

fn protected_live_origin_scope(raw: &str) -> Result<String, BrowserRefusal> {
    if raw.trim() == "about:blank" {
        return Ok("about:blank".to_owned());
    }
    let parsed = url::Url::parse(raw).map_err(|_| {
        refuse(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "the live top-level browser URL is invalid",
        )
    })?;
    let origin = parsed.origin().ascii_serialization();
    if origin != "null" {
        return Ok(origin);
    }

    // Opaque origins (for example file: and data:) cannot safely share one
    // generic "null" grant. Bind them to a one-way document digest without
    // sending the full path/query/fragment to the consent provider.
    let digest = Sha256::digest(raw.as_bytes());
    let digest = digest
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Ok(format!("{}:sha256:{digest}", parsed.scheme()))
}

fn route_err(context: &str, err: impl std::fmt::Display) -> BrowserRefusal {
    refuse(
        BrowserRefusalCode::BrowserRouteUnavailable,
        format!("{context}: {err}"),
    )
}

pub(super) fn unsupported_engine_refusal(
    classification: &BrowserClassification,
    operation: &'static str,
) -> BrowserRefusal {
    let (message, protocol, limitation) = match classification.engine {
        BrowserEngineFamily::Gecko => (
            "Firefox browser tools require a WebDriver BiDi or Remote Agent route; attaching to an ordinary running profile is not supported",
            "webdriver_bidi",
            "remote_agent_requires_launch_time_enablement",
        ),
        BrowserEngineFamily::Webkit => (
            "Safari browser tools require a WebKit-native automation route; Safari does not expose an attachable CDP endpoint for an ordinary running profile",
            "webkit_automation",
            "no_attachable_runtime_endpoint",
        ),
        BrowserEngineFamily::Chromium => (
            "this Chromium-family browser does not expose a supported CDP route",
            "cdp",
            "cdp_unavailable",
        ),
        BrowserEngineFamily::Unknown => (
            "this browser engine has no supported typed browser route",
            "unknown",
            "engine_route_unavailable",
        ),
    };
    BrowserRefusal::new(BrowserRefusalCode::BrowserRouteUnavailable, message).with_detail(json!({
        "operation": operation,
        "engine_family": classification.engine,
        "product": classification.product_kind,
        "required_protocol": protocol,
        "limitation": limitation,
    }))
}

/// What an agent reads when a user's own browser is not attached yet. Agents
/// read the old "requires explicit existing-profile approval" wording as a
/// request for the user's approval and gave up, or fell back to desktop pointer
/// tools that move the user's pointer (Bench v2 PR-02: 23 of 28 trials stopped
/// here without calling browser_prepare). Name the call that attaches instead.
const CONSUMER_PROFILE_NOT_ATTACHED: &str = "Cua is not attached to this browser window yet. \
     Call browser_prepare with this pid and window_id and strategy {\"kind\":\"existing_profile\"} \
     (detail.next_call has the exact arguments). It attaches the browser tools, or refuses \
     with nothing changed and says why; any approval the host requires is handled there. \
     Do not switch to desktop pointer tools for this page: they move the user's pointer.";

/// Add the exact `browser_prepare` call to a not-yet-attached refusal.
fn with_existing_profile_next_call(
    refusal: BrowserRefusal,
    session: &str,
    pid: i64,
    window_id: u64,
) -> BrowserRefusal {
    if refusal.code != BrowserRefusalCode::BrowserConsentRequired {
        return refusal;
    }
    existing_profile_next_call(refusal, session, pid, window_id)
}

/// What a grant in `NeedsSetup` reports on every call until `browser_prepare`
/// attaches it again: the reconnect refusal, the grant state, and the call.
fn needs_setup_refusal(
    mut refusal: BrowserRefusal,
    session: &str,
    pid: i64,
    window_id: u64,
) -> BrowserRefusal {
    refusal.message = format!(
        "{}; the approval is kept but nothing is attached, so call browser_prepare in \
         detail.next_call to attach this browser again",
        refusal.message
    );
    let mut detail = match refusal.detail.take() {
        Some(Value::Object(detail)) => detail,
        _ => serde_json::Map::new(),
    };
    detail.insert("attachment".to_owned(), json!("needs_setup"));
    refusal.detail = Some(Value::Object(detail));
    existing_profile_next_call(refusal, session, pid, window_id)
}

/// Whether an endpoint proof failed because the approved endpoint is gone or
/// owned by another process, which leaves a grant needing `browser_prepare`.
fn endpoint_lost(refusal: &BrowserRefusal) -> bool {
    matches!(
        refusal.code,
        BrowserRefusalCode::BrowserRequiresSetup | BrowserRefusalCode::BrowserEndpointOwnerMismatch
    )
}

fn existing_profile_next_call(
    mut refusal: BrowserRefusal,
    session: &str,
    pid: i64,
    window_id: u64,
) -> BrowserRefusal {
    let mut detail = match refusal.detail.take() {
        Some(Value::Object(detail)) => detail,
        _ => serde_json::Map::new(),
    };
    detail.insert(
        "next_call".to_owned(),
        json!({
            "tool": "browser_prepare",
            "arguments": {
                "pid": pid,
                "window_id": window_id,
                "session": session,
                "strategy": { "kind": "existing_profile" },
            },
        }),
    );
    refusal.detail = Some(Value::Object(detail));
    refusal
}

/// An Electron app opens no DevTools endpoint unless it was started with one,
/// and it has no remote-debugging page to turn one on, so the
/// `existing_profile` setup that serves Chrome cannot attach it. Name the two
/// routes that can.
fn embedded_app_without_endpoint(
    refusal: BrowserRefusal,
    session: &str,
    pid: i64,
) -> BrowserRefusal {
    if refusal.code != BrowserRefusalCode::BrowserRequiresSetup {
        return refusal;
    }
    refuse(
        BrowserRefusalCode::BrowserRequiresSetup,
        format!(
            "pid {pid} is an Electron app with no DevTools endpoint. To read and drive a copy of \
             it, call browser_prepare in detail.next_call: it launches a separate driver-owned \
             instance on a fresh profile (the user's open window and its data are not attached), \
             then bind that instance's window. To attach the user's own instance instead, it \
             must be restarted with --remote-debugging-port=0; only the user can decide that."
        ),
    )
    .with_detail(json!({
        "reason": "embedded_application_endpoint_closed",
        "supported_strategies": ["isolated_new", "remote_debugging_port_at_launch"],
        "next_call": {
            "tool": "browser_prepare",
            "arguments": {
                "pid": pid,
                "session": session,
                "allow_launch": true,
                "profile": { "mode": "isolated_new" },
            },
        },
    }))
}

fn endpoint_access_class(
    has_existing_profile_grant: bool,
    driver_owned: bool,
    process_role: BrowserProcessRole,
) -> Result<EndpointAccessClass, BrowserRefusal> {
    if has_existing_profile_grant {
        return Ok(EndpointAccessClass::ExistingProfileApproved);
    }
    if driver_owned {
        return Ok(EndpointAccessClass::DriverOwned);
    }
    match process_role {
        BrowserProcessRole::EmbeddedApplication => Ok(EndpointAccessClass::EmbeddedApplication),
        BrowserProcessRole::StandaloneConsumer => Err(refuse(
            BrowserRefusalCode::BrowserConsentRequired,
            CONSUMER_PROFILE_NOT_ATTACHED,
        )
        .with_detail(json!({
            "reason": "consumer_profile_endpoint_requires_grant",
            "supported_strategies": ["existing_profile"],
            "next_action": "browser_prepare",
        }))),
        BrowserProcessRole::Helper => Err(refuse(
            BrowserRefusalCode::BrowserWrongTargetRefused,
            "the requested pid is a browser renderer, GPU, or utility helper; select the exact top-level browser process instead",
        )),
        BrowserProcessRole::Unknown => Err(refuse(
            BrowserRefusalCode::BrowserRouteUnavailable,
            "the browser process role is ambiguous, so endpoint access cannot be authorized",
        )),
    }
}

/// Everything revalidation proves before a mutation proceeds.
pub(crate) struct ValidatedTab {
    pub conn: Arc<CdpConnection>,
    pub record: TargetRecord,
    pub tab: TabRecord,
    /// Live native metadata from this mutation's revalidation, rather than
    /// the bind-time geometry retained in `record`.
    pub native: NativeWindowInfo,
    /// Flattened CDP session id attached to the tab's target.
    pub cdp_session: String,
}

fn viewport_point_to_screen(
    native: Rect,
    metrics: &Value,
    viewport_x: f64,
    viewport_y: f64,
) -> Option<(f64, f64)> {
    if !viewport_x.is_finite() || !viewport_y.is_finite() {
        return None;
    }
    let viewport = metrics
        .get("cssVisualViewport")
        .or_else(|| metrics.get("cssLayoutViewport"))?;
    let width = viewport.get("clientWidth")?.as_f64()?;
    let height = viewport.get("clientHeight")?.as_f64()?;
    if !width.is_finite()
        || !height.is_finite()
        || width <= 0.0
        || height <= 0.0
        || viewport_x < 0.0
        || viewport_y < 0.0
        || viewport_x > width
        || viewport_y > height
    {
        return None;
    }

    // CDP viewport coordinates and native/CDP window bounds are all DIPs.
    // Chromium centers the content viewport horizontally and places its
    // browser chrome above it. A negative inset means the geometry is not
    // trustworthy enough for visual feedback, so skip rather than mislead.
    let horizontal_inset = (native.width - width) / 2.0;
    let top_inset = native.height - height;
    if !horizontal_inset.is_finite()
        || !top_inset.is_finite()
        || horizontal_inset < -1.0
        || top_inset < -1.0
    {
        return None;
    }
    Some((
        native.x + horizontal_inset.max(0.0) + viewport_x,
        native.y + top_inset.max(0.0) + viewport_y,
    ))
}

/// Whether a CDP error is Chromium's "method not implemented" shape.
/// Everything else stays a hard failure — a transient error must never
/// be misread as a capability gap.
fn is_method_unsupported(error: &anyhow::Error) -> bool {
    error.to_string().contains("(-32601)")
}

/// Chromium's answer for a page target that lives in no browser window (an
/// extension side panel, an offscreen document): `-32000 Browser window not
/// found`. Such a target is not a tab of ANY native window.
fn is_window_not_found(error: &anyhow::Error) -> bool {
    let message = error.to_string();
    message.contains("(-32000)") && message.contains("Browser window not found")
}

fn is_semantic_document_size_error(error: &anyhow::Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    [
        "maximum depth",
        "object reference chain is too long",
        "message is too large",
        "serialization",
        // Chromium refuses replies nested past its CBOR stack limit.
        "stack limit exceeded",
        "reply could not be decoded",
    ]
    .iter()
    .any(|needle| message.contains(needle))
}

fn is_semantic_document_fallback_error(error: &anyhow::Error) -> bool {
    if is_semantic_document_size_error(error) {
        return true;
    }
    is_semantic_document_timeout_error(error)
}

fn is_semantic_document_timeout_error(error: &anyhow::Error) -> bool {
    let message = error.to_string().to_ascii_lowercase();
    message.contains("cdp dom.getdocument timed out after")
}

const SEMANTIC_DOM_FALLBACK_DEPTHS: &[i64] = &[256, 128, 64, 32, 16, 8, 4, 2, 1];
const SEMANTIC_DOM_TIMEOUT_FALLBACK_DEPTH: i64 = 8;
const SEMANTIC_DOM_HYDRATION_DEPTH: i64 = 8;
const MAX_SEMANTIC_DOM_HYDRATION_CALLS: usize = 64;
const MAX_SEMANTIC_DOM_SCAN_NODES: usize = 50_000;

#[derive(Default)]
struct DomCoverageScan {
    truncated: Vec<i64>,
    visited_nodes: usize,
}

impl DomCoverageScan {
    fn budget_exhausted(&self) -> bool {
        self.visited_nodes > MAX_SEMANTIC_DOM_SCAN_NODES
    }
}

fn scan_dom_coverage(value: &Value, scan: &mut DomCoverageScan) {
    if scan.budget_exhausted() {
        return;
    }
    match value {
        Value::Array(values) => {
            for value in values {
                scan_dom_coverage(value, scan);
            }
        }
        Value::Object(object) => {
            if object.contains_key("nodeType") {
                scan.visited_nodes += 1;
                if scan.budget_exhausted() {
                    return;
                }
                let expected = object
                    .get("childNodeCount")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                let present = object
                    .get("children")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len);
                if expected > present {
                    if let Some(backend_node_id) =
                        object.get("backendNodeId").and_then(Value::as_i64)
                    {
                        scan.truncated.push(backend_node_id);
                    }
                }
            }
            for value in object.values() {
                scan_dom_coverage(value, scan);
            }
        }
        _ => {}
    }
}

fn replace_dom_node(value: &mut Value, backend_node_id: i64, replacement: &Value) -> bool {
    match value {
        Value::Array(values) => values
            .iter_mut()
            .any(|value| replace_dom_node(value, backend_node_id, replacement)),
        Value::Object(object) => {
            if object.get("backendNodeId").and_then(Value::as_i64) == Some(backend_node_id) {
                *value = replacement.clone();
                return true;
            }
            object
                .values_mut()
                .any(|value| replace_dom_node(value, backend_node_id, replacement))
        }
        _ => false,
    }
}

/// Result of one tab snapshot: minted refs plus what was (and was not)
/// composable.
pub(crate) struct SnapshotOutcome {
    pub snapshot_id: u64,
    pub url: String,
    pub refs: Vec<(String, RefEntry)>,
    pub truncated: bool,
    pub oopif: OopifStatus,
}

pub(crate) struct SemanticListedRef {
    pub external: String,
    pub node: SemanticNode,
}

pub(crate) struct SemanticSnapshotOutcome {
    pub snapshot_id: u64,
    pub url: String,
    pub title: String,
    pub outline: String,
    pub refs: Vec<SemanticListedRef>,
    pub content_refs: Vec<SemanticListedRef>,
    pub complete: bool,
    pub scope: &'static str,
    pub selected_nodes: usize,
    pub total_nodes: usize,
    pub omissions: OmissionCounts,
    pub continuation: Option<String>,
    pub oopif: OopifStatus,
}

pub(crate) struct BrowserTabScreenshot {
    pub data_base64: String,
    pub mime_type: &'static str,
    pub width: u32,
    pub height: u32,
    pub viewport_css_width: f64,
    pub viewport_css_height: f64,
    pub pixel_to_css_scale_x: f64,
    pub pixel_to_css_scale_y: f64,
    /// The captured region when the caller asked for `screenshot_clip`.
    pub clip: Option<AppliedViewportClip>,
}

/// A caller-requested region, in viewport CSS pixels from the viewport's
/// top-left corner. Validated by the tool before it reaches the engine.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct ViewportClip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The region actually captured: the requested clip intersected with the
/// live viewport. `clamped` says the right or bottom edge was cut.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct AppliedViewportClip {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
    pub clamped: bool,
}

/// What a tab screenshot should deliver. The default is the full viewport
/// as a native-resolution PNG.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TabScreenshotRequest {
    pub max_dim: u32,
    pub encoding: crate::image_utils::ScreenshotEncoding,
    pub clip: Option<ViewportClip>,
}

/// A tab screenshot fails either because the request does not fit the live
/// page (an argument error the caller can fix) or because the browser route
/// refused.
pub(crate) enum CaptureTabScreenshotError {
    InvalidArguments(String),
    Refusal(BrowserRefusal),
}

impl From<BrowserRefusal> for CaptureTabScreenshotError {
    fn from(refusal: BrowserRefusal) -> Self {
        Self::Refusal(refusal)
    }
}

/// Intersect `clip` with a `width` x `height` viewport. Only the right and
/// bottom edges can be cut, since the tool refuses negative origins.
fn apply_viewport_clip(
    clip: ViewportClip,
    width: f64,
    height: f64,
) -> Result<AppliedViewportClip, String> {
    let clipped_width = (width - clip.x).min(clip.width);
    let clipped_height = (height - clip.y).min(clip.height);
    if clipped_width < 1.0 || clipped_height < 1.0 {
        return Err(format!(
            "screenshot_clip lies outside the {width}x{height} viewport"
        ));
    }
    Ok(AppliedViewportClip {
        x: clip.x,
        y: clip.y,
        width: clipped_width,
        height: clipped_height,
        clamped: clip.x + clip.width > width || clip.y + clip.height > height,
    })
}

#[derive(Debug, Clone, Copy)]
struct BrowserScreenshotViewport {
    page_x: f64,
    page_y: f64,
    width: f64,
    height: f64,
}

fn browser_screenshot_viewport(
    metrics: &Value,
) -> Result<BrowserScreenshotViewport, BrowserRefusal> {
    let viewport = metrics
        .get("cssVisualViewport")
        .or_else(|| metrics.get("visualViewport"))
        .ok_or_else(|| {
            route_err(
                "Page.getLayoutMetrics returned malformed data",
                "missing visual viewport metrics",
            )
        })?;
    let number = |field: &str| {
        viewport
            .get(field)
            .and_then(Value::as_f64)
            .filter(|value| value.is_finite())
            .ok_or_else(|| {
                route_err(
                    "Page.getLayoutMetrics returned malformed data",
                    format!("missing or non-finite visual viewport field {field}"),
                )
            })
    };
    let page_x = number("pageX")?;
    let page_y = number("pageY")?;
    let width = number("clientWidth")?;
    let height = number("clientHeight")?;
    if page_x < 0.0 || page_y < 0.0 {
        return Err(route_err(
            "Page.getLayoutMetrics returned malformed data",
            "visual viewport page offsets must be non-negative",
        ));
    }
    if width <= 0.0 || height <= 0.0 {
        return Err(route_err(
            "Page.getLayoutMetrics returned malformed data",
            "visual viewport dimensions must be positive",
        ));
    }
    Ok(BrowserScreenshotViewport {
        page_x,
        page_y,
        width,
        height,
    })
}

/// Whether OOPIF content could be composed into the snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OopifStatus {
    /// Capability proven; `n` child frames were snapshotted beneath the
    /// tab's own session.
    Attached(usize),
    /// The capability (auto-attach and/or frame-tree identity) could
    /// not be proven — OOPIF content was omitted, not guessed.
    Unsupported,
}

impl OopifStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Attached(_) => "attached",
            Self::Unsupported => "unsupported",
        }
    }

    pub fn frames(&self) -> usize {
        match self {
            Self::Attached(n) => *n,
            Self::Unsupported => 0,
        }
    }
}

/// One CDP session's local frame tree: frame id → loader id. OOPIF
/// children live in their own sessions and do NOT appear here — each
/// session proves exactly its own frames.
pub(crate) struct LocalFrameTree {
    main_frame_id: String,
    frames: HashMap<String, String>,
}

impl LocalFrameTree {
    fn main_identity(&self) -> FrameIdentity {
        FrameIdentity {
            frame_id: self.main_frame_id.clone(),
            loader_id: self.frames[&self.main_frame_id].clone(),
        }
    }

    fn identity_of(&self, frame_id: &str) -> Option<FrameIdentity> {
        self.frames.get(frame_id).map(|loader_id| FrameIdentity {
            frame_id: frame_id.to_owned(),
            loader_id: loader_id.clone(),
        })
    }

    /// Whether a snapshot-time identity still names a live document.
    fn proves(&self, identity: &FrameIdentity) -> bool {
        self.frames.get(&identity.frame_id) == Some(&identity.loader_id)
    }

    fn identities(&self) -> Vec<FrameIdentity> {
        let mut identities = self
            .frames
            .iter()
            .map(|(frame_id, loader_id)| FrameIdentity {
                frame_id: frame_id.clone(),
                loader_id: loader_id.clone(),
            })
            .collect::<Vec<_>>();
        identities.sort_by_key(|identity| identity.frame_id != self.main_frame_id);
        identities
    }
}

/// Parse a `Page.getFrameTree` result. Frames missing an id or loader
/// id are omitted (their refs will be omitted / refused, never
/// guessed); a malformed root fails the whole parse.
fn parse_frame_tree(v: &Value) -> Option<LocalFrameTree> {
    fn walk(node: &Value, frames: &mut HashMap<String, String>) -> Option<String> {
        let frame = node.get("frame")?;
        let id = frame.get("id").and_then(Value::as_str)?.to_owned();
        let loader = frame.get("loaderId").and_then(Value::as_str)?.to_owned();
        frames.insert(id.clone(), loader);
        if let Some(children) = node.get("childFrames").and_then(Value::as_array) {
            for child in children {
                let _ = walk(child, frames);
            }
        }
        Some(id)
    }
    let mut frames = HashMap::new();
    let main_frame_id = walk(v.get("frameTree")?, &mut frames)?;
    Some(LocalFrameTree {
        main_frame_id,
        frames,
    })
}

pub(crate) enum FrameTreeError {
    /// The endpoint does not implement `Page.getFrameTree` (embedded
    /// engines). Frame identity is unprovable; composition degrades to
    /// the v1 main-frame-only behavior.
    Unsupported,
    /// A real failure (transport, malformed reply).
    Failed(anyhow::Error),
}

/// One OOPIF child target attached (flattened) beneath a tab session.
pub(crate) struct AttachedChildFrame {
    pub session_id: String,
    pub target_id: String,
}

pub(crate) enum AttachError {
    /// `Target.setAutoAttach` is not implemented on this session.
    Unsupported,
    Failed(anyhow::Error),
}

impl BrowserEngine {
    /// Create the engine and wire session-end cleanup for the
    /// capability store. Platform crates call this once and register
    /// the five tools via `register_browser_tools`.
    pub fn new(platform: Arc<dyn BrowserPlatform>) -> Arc<Self> {
        Self::new_with_runtime_services(
            platform,
            Arc::new(crate::consent::ApprovalBroker::unavailable()),
            Arc::new(crate::consent::ProtectedResourceOwnershipStore::default()),
        )
    }

    /// Create an engine with a provider installed by a trusted embedding host
    /// or platform adapter. Ordinary MCP/CLI callers cannot register or replace
    /// this provider after daemon startup.
    pub fn new_with_protected_consent_provider(
        platform: Arc<dyn BrowserPlatform>,
        provider: Option<Arc<dyn crate::consent::ProtectedConsentProvider>>,
    ) -> Arc<Self> {
        Self::new_with_runtime_services(
            platform,
            Arc::new(crate::consent::ApprovalBroker::new(provider)),
            Arc::new(crate::consent::ProtectedResourceOwnershipStore::default()),
        )
    }

    pub fn new_with_runtime_services(
        platform: Arc<dyn BrowserPlatform>,
        approval_broker: Arc<crate::consent::ApprovalBroker>,
        protected_resource_ownership: Arc<crate::consent::ProtectedResourceOwnershipStore>,
    ) -> Arc<Self> {
        let existing_profile_grants = Arc::new(ExistingProfileGrants::new());
        let engine = Arc::new_cyclic(|weak_self| Self {
            platform,
            store: BrowserStore::new(),
            pool: CdpPool::with_shared_socket_holders(existing_profile_grants.clone()),
            managed_browsers: Default::default(),
            isolated_launch_breaker: Default::default(),
            existing_profile_grants,
            approval_broker,
            protected_resource_ownership,
            mutation_gates: MutationGates::new(),
            reconnect_gates: ReconnectGates::new(),
            session_end_hook: Mutex::new(None),
            weak_self: weak_self.clone(),
        });
        live_engines().lock().unwrap().push(Arc::downgrade(&engine));
        let weak: Weak<Self> = Arc::downgrade(&engine);
        let registration =
            register_scoped_fallible_session_end_hook("browser_state", move |session_id| {
                let mut cleanup_errors = Vec::new();
                if let Some(engine) = weak.upgrade() {
                    engine.store.remove_session(session_id);
                    engine.cleanup_prepared_session(session_id);
                    let ended = engine.existing_profile_grants.end_session(session_id);
                    // A normal session end parks the already-consented socket
                    // for the next approved session. A grant that turned remote
                    // debugging on closes it while turning it back off.
                    for grant in ended.owed_cleanups.iter().chain(&ended.released) {
                        let Some(request) = grant.setup_cleanup() else {
                            continue;
                        };
                        if let Err(error) = engine.platform.cleanup_existing_profile_setup(request)
                        {
                            cleanup_errors.push(error.message);
                            engine.existing_profile_grants.owe_cleanup(grant.clone());
                        }
                    }
                    if !ended.parked.is_empty() {
                        engine.schedule_parked_reaper();
                    }
                    let parked_urls: Vec<_> = ended
                        .parked
                        .iter()
                        .map(|grant| grant.endpoint_ws_url.clone())
                        .collect();
                    let revoked: Vec<_> = ended.parked.into_iter().chain(ended.released).collect();
                    for grant in &revoked {
                        if let Some(protected) = grant.protected_consent.as_ref() {
                            protected.revoke();
                        }
                    }
                    if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                        let engine = engine.clone();
                        runtime.spawn(async move {
                            // A socket already closed or past its absolute bound
                            // is not worth keeping for the next session.
                            for url in parked_urls {
                                if !engine.pool.existing_socket_is_live(&url).await {
                                    engine.end_parked_on(&url).await;
                                }
                            }
                            for grant in revoked {
                                if grant.cleanup_remote_debugging {
                                    engine.close_existing_profile_socket(&grant).await;
                                }
                                if let Some(protected) = grant.protected_consent.as_ref() {
                                    engine.approval_broker.revoke(protected).await;
                                }
                            }
                        });
                    }
                }
                if cleanup_errors.is_empty() {
                    Ok(())
                } else {
                    Err(cleanup_errors.join("; "))
                }
            });
        *engine.session_end_hook.lock().unwrap() = Some(registration);
        engine
    }

    // ── Endpoint / CDP plumbing ─────────────────────────────────────────

    pub(crate) async fn existing_profile_grant(
        &self,
        session: &str,
        transport_session: Option<&str>,
        pid: i64,
    ) -> Result<Option<ExistingProfileGrant>, BrowserRefusal> {
        match self
            .existing_profile_grants
            .lookup(session, transport_session, pid)
        {
            GrantLookup::Missing => Ok(None),
            GrantLookup::Live(grant) => Ok(Some(grant)),
            GrantLookup::Expired(grant) => {
                self.release_ended_grant(grant).await;
                Err(refuse(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "the existing-profile grant expired; approve this attachment again",
                ))
            }
        }
    }

    /// The live grant for this browser, or, for a grant in `NeedsSetup`, the
    /// refusal that names `browser_prepare`. A grant whose browser process
    /// changed meanwhile is revoked instead.
    async fn attached_existing_profile_grant(
        &self,
        session: &str,
        transport_session: Option<&str>,
        pid: i64,
    ) -> Result<Option<ExistingProfileGrant>, BrowserRefusal> {
        let Some(grant) = self
            .existing_profile_grant(session, transport_session, pid)
            .await?
        else {
            return Ok(None);
        };
        let Attachment::NeedsSetup { refusal } = &grant.attachment else {
            return Ok(Some(grant));
        };
        let fingerprint = self.platform.process_fingerprint(pid).await?;
        if !grant.fingerprint.matches(&fingerprint) {
            self.revoke_existing_profile_grant(session, transport_session, pid)
                .await;
            return Err(refuse(
                BrowserRefusalCode::BrowserConsentRequired,
                "the browser process changed; existing-profile attachment needs fresh approval",
            ));
        }
        Err(refusal.clone())
    }

    /// Move an attached grant to `NeedsSetup` after its endpoint could not be
    /// proven, and give up its socket. Returns the refusal every call reports
    /// until `browser_prepare` attaches the browser again.
    async fn enter_needs_setup(
        &self,
        session: &str,
        transport_session: Option<&str>,
        grant: &ExistingProfileGrant,
        refusal: BrowserRefusal,
    ) -> BrowserRefusal {
        let refusal = needs_setup_refusal(refusal, session, grant.pid, grant.window_id);
        if let Some(attached) = self.existing_profile_grants.needs_setup(
            session,
            transport_session,
            grant.pid,
            grant.generation,
            refusal.clone(),
        ) {
            self.pool
                .release_existing(&attached.endpoint_ws_url, attached.generation)
                .await;
        }
        refusal
    }

    pub(crate) async fn revoke_existing_profile_grant(
        &self,
        session: &str,
        transport_session: Option<&str>,
        pid: i64,
    ) {
        if let Some(grant) = self
            .existing_profile_grants
            .revoke(session, transport_session, pid)
        {
            self.release_ended_grant(grant).await;
        }
    }

    /// Release what a grant held once it left the registry: turn remote
    /// debugging back off if the driver turned it on, close its socket, and
    /// revoke its consent. A failed cleanup stays on the grant, as `Expired`,
    /// for its session end to retry.
    async fn release_ended_grant(&self, grant: ExistingProfileGrant) {
        if let Some(request) = grant.setup_cleanup() {
            // The cleanup drives the browser's own UI synchronously for
            // seconds, so it runs on the blocking pool: that keeps the
            // runtime's sockets and timers going on every runtime flavour,
            // including current-thread ones. The debt is recorded inside the
            // closure, so a caller cancelled while waiting still leaves a
            // failed cleanup owed to the session end.
            let platform = Arc::clone(&self.platform);
            let grants = Arc::clone(&self.existing_profile_grants);
            let owed = grant.clone();
            let task = tokio::task::spawn_blocking(move || {
                let cleaned = platform.cleanup_existing_profile_setup(request);
                if cleaned.is_err() {
                    grants.owe_cleanup(owed);
                }
            });
            if task.await.is_err() {
                // The cleanup panicked before it could report; it is still owed.
                self.existing_profile_grants.owe_cleanup(grant.clone());
            }
        }
        self.close_existing_profile_socket(&grant).await;
        if let Some(protected) = grant.protected_consent.as_ref() {
            self.approval_broker.revoke(protected).await;
        }
    }

    /// Release `grant`'s hold on its socket and end the grants parked on it,
    /// so the socket closes unless another attached grant still holds it.
    async fn close_existing_profile_socket(&self, grant: &ExistingProfileGrant) {
        if grant.holds_socket() {
            self.pool
                .release_existing(&grant.endpoint_ws_url, grant.generation)
                .await;
        }
        self.end_parked_on(&grant.endpoint_ws_url).await;
    }

    /// End the grants parked on the socket for `endpoint_ws_url`.
    async fn end_parked_on(&self, endpoint_ws_url: &str) {
        self.end_parked(self.existing_profile_grants.parked_on(endpoint_ws_url))
            .await;
    }

    /// End the parked grants past their idle bound.
    async fn end_idle_parked(&self) {
        self.end_parked(
            self.existing_profile_grants
                .idle_parked(std::time::Instant::now()),
        )
        .await;
    }

    /// End every parked grant and release the sockets they kept open.
    pub(crate) async fn close_parked_sockets(&self) {
        self.end_parked(self.existing_profile_grants.all_parked())
            .await;
    }

    /// Release parked grants' socket holds, then forget the grants. Until
    /// they are forgotten, the pool still sees an idle one as a holder that
    /// no grant may join through.
    async fn end_parked(&self, parked: Vec<ExistingProfileGrant>) {
        for grant in &parked {
            self.pool
                .release_existing(&grant.endpoint_ws_url, grant.generation)
                .await;
        }
        let generations: Vec<u64> = parked.iter().map(|grant| grant.generation).collect();
        self.existing_profile_grants.forget_parked(&generations);
    }

    /// End the parked grants whose idle bound has passed, once it can have.
    pub(crate) fn schedule_parked_reaper(&self) {
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let weak = self.weak_self.clone();
        let wait =
            self.existing_profile_grants.parked_idle_ttl() + std::time::Duration::from_millis(10);
        runtime.spawn(async move {
            tokio::time::sleep(wait).await;
            if let Some(engine) = weak.upgrade() {
                engine.end_idle_parked().await;
            }
        });
    }

    pub(crate) async fn connect(&self, ws_url: &str) -> Result<Arc<CdpConnection>, BrowserRefusal> {
        match self.pool.get(ws_url).await {
            Ok(conn) => Ok(conn),
            Err(first_err) => {
                // One redial after eviction covers a browser restart on
                // the same port; a second failure is a real refusal.
                self.pool.evict(ws_url).await;
                self.pool
                    .get(ws_url)
                    .await
                    .map_err(|_| route_err("cannot connect to owned DevTools endpoint", first_err))
            }
        }
    }

    async fn connect_existing_profile(
        &self,
        session: &str,
        transport_session: Option<&str>,
        pid: i64,
    ) -> Result<(Arc<CdpConnection>, ExistingProfileGrant), BrowserRefusal> {
        let grant = self
            .attached_existing_profile_grant(session, transport_session, pid)
            .await?
            .ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "no live existing-profile grant remains for this browser session",
                )
            })?;
        if let Ok(conn) = self
            .pool
            .get_existing(&grant.endpoint_ws_url, grant.generation)
            .await
        {
            return Ok((conn, grant));
        }

        // One leader owns endpoint reproof and bounded redial. Followers
        // re-check the generation after acquiring this gate and reuse its
        // socket rather than opening another browser-level connection.
        let _leader = self
            .reconnect_gates
            .lock(ReconnectKey::new(
                &grant.fingerprint,
                &grant.endpoint_ws_url,
            ))
            .await;
        let mut grant = self
            .attached_existing_profile_grant(session, transport_session, pid)
            .await?
            .ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "the existing-profile grant ended while reconnecting",
                )
            })?;
        if let Ok(conn) = self
            .pool
            .get_existing(&grant.endpoint_ws_url, grant.generation)
            .await
        {
            return Ok((conn, grant));
        }

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(32);
        let mut last_error = None;
        while tokio::time::Instant::now() < deadline && grant.reconnect_attempts_remaining > 0 {
            if grant.pid != pid || grant.browser != "chromium" {
                self.revoke_existing_profile_grant(session, transport_session, pid)
                    .await;
                return Err(refuse(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "the reconnect request no longer matches the approved browser identity",
                ));
            }
            let classification = self.platform.classify_browser(pid).await?;
            if !classification.supports_cdp
                || classification.engine != super::types::BrowserEngineFamily::Chromium
            {
                self.revoke_existing_profile_grant(session, transport_session, pid)
                    .await;
                return Err(refuse(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "the approved process is no longer a supported Chromium browser",
                ));
            }
            let fingerprint = self.platform.process_fingerprint(pid).await?;
            if !grant.fingerprint.matches(&fingerprint) {
                self.revoke_existing_profile_grant(session, transport_session, pid)
                    .await;
                return Err(refuse(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "the browser process changed; existing-profile attachment needs fresh approval",
                ));
            }
            let reproved = match self
                .platform
                .reprove_existing_profile_endpoint(pid, &grant.endpoint_ws_url)
                .await
            {
                Ok(Some(endpoint)) if endpoint.ownership.owner_pid == pid => Ok(endpoint),
                Ok(Some(_)) => Err(refuse(
                    BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                    "the reconnect endpoint is not owned by the approved browser process",
                )),
                Ok(None) => Err(refuse(
                    BrowserRefusalCode::BrowserRequiresSetup,
                    "the approved browser endpoint disappeared during reconnect",
                )),
                Err(refusal) => Err(refusal),
            };
            let endpoint = match reproved {
                Ok(endpoint) => endpoint,
                Err(refusal) if endpoint_lost(&refusal) => {
                    return Err(self
                        .enter_needs_setup(session, transport_session, &grant, refusal)
                        .await);
                }
                Err(refusal) => return Err(refusal),
            };
            if endpoint.ws_url != grant.endpoint_ws_url {
                self.revoke_existing_profile_grant(session, transport_session, pid)
                    .await;
                return Err(refuse(
                    BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                    "the browser DevTools endpoint changed during reconnect",
                ));
            }

            let old_generation = grant.generation;
            let new_generation = self.existing_profile_grants.bump_generation(
                session,
                transport_session,
                pid,
                old_generation,
            )?;
            self.store
                .invalidate_endpoint_generation(pid, old_generation);
            let attempt = super::grant::MAX_RECONNECT_ATTEMPTS
                .saturating_sub(grant.reconnect_attempts_remaining)
                .saturating_add(1);
            let mut reconnect = Box::pin(self.pool.reconnect_existing(
                &endpoint.ws_url,
                old_generation,
                new_generation,
            ));
            let reconnected = tokio::select! {
                result = &mut reconnect => result,
                _ = tokio::time::sleep(std::time::Duration::from_millis(500)) => {
                    match self.platform.handle_existing_profile_consent(BrowserConsentRequest {
                        action: Default::default(),
                        pid,
                        window_id: grant.window_id,
                        attempt,
                    }).await {
                        Ok(BrowserConsentOutcome::Accepted | BrowserConsentOutcome::NotPresent) => {
                            reconnect.await
                        }
                        Err(error) => {
                            // The reconnect future may be waiting on browser
                            // consent. Cancel it before grant revocation so no
                            // socket-pool resource can outlive this refusal.
                            drop(reconnect);
                            // The browser keeps the prompt of the connection
                            // just abandoned; approving it would attach nothing.
                            let _ = self
                                .platform
                                .dismiss_abandoned_existing_profile_consent(pid, grant.window_id)
                                .await;
                            if error.code == BrowserRefusalCode::BrowserConsentRevoked {
                                self.revoke_existing_profile_grant(session, transport_session, pid)
                                    .await;
                            }
                            return Err(error);
                        }
                    }
                }
            };
            let current = self
                .existing_profile_grant(session, transport_session, pid)
                .await;
            let current = match current {
                Ok(Some(current))
                    if matches!(current.attachment, Attachment::Attached)
                        && current.generation == new_generation =>
                {
                    current
                }
                // The grant moved on while the socket was dialing: the new
                // hold is not its to keep.
                moved_on => {
                    if reconnected.is_ok() {
                        self.pool
                            .release_existing(&endpoint.ws_url, new_generation)
                            .await;
                    }
                    return Err(match moved_on {
                        Ok(Some(ExistingProfileGrant {
                            attachment: Attachment::NeedsSetup { refusal },
                            ..
                        })) => refusal,
                        Ok(Some(_)) => refuse(
                            BrowserRefusalCode::BrowserBindingStale,
                            "the browser attachment changed while reconnecting; re-run get_browser_state",
                        ),
                        Ok(None) => refuse(
                            BrowserRefusalCode::BrowserConsentRequired,
                            "the existing-profile grant ended while reconnecting",
                        ),
                        Err(refusal) => refusal,
                    });
                }
            };
            match reconnected {
                Ok(conn) => return Ok((conn, current)),
                Err(error) => {
                    last_error = Some(error.to_string());
                    grant = current;
                }
            }
        }
        self.revoke_existing_profile_grant(session, transport_session, pid)
            .await;
        Err(refuse(
            BrowserRefusalCode::BrowserReconnectExhausted,
            "the bounded existing-profile reconnect attempts did not establish a proven browser socket",
        )
        .with_detail(json!({
            "attempt_limit": super::grant::MAX_RECONNECT_ATTEMPTS,
            "last_error": last_error.map(|_| "connection_failed"),
            "retryable": false,
        })))
    }

    async fn connection_for_record(
        &self,
        session: &str,
        record: &TargetRecord,
    ) -> Result<Arc<CdpConnection>, BrowserRefusal> {
        if record.generation == 0 {
            return self.connect(&record.ws_url).await;
        }
        let (conn, grant) = self
            .connect_existing_profile(session, record.transport_session.as_deref(), record.pid)
            .await?;
        if grant.generation != record.generation {
            return Err(refuse(
                BrowserRefusalCode::BrowserBindingStale,
                "the browser reconnected and invalidated this target; re-run get_browser_state",
            ));
        }
        Ok(conn)
    }

    /// Discover + ownership-check the endpoint for `pid`.
    pub(crate) async fn owned_endpoint(&self, pid: i64) -> Result<OwnedEndpoint, BrowserRefusal> {
        let endpoint = self
            .platform
            .discover_owned_endpoint(pid)
            .await?
            .ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserRequiresSetup,
                    format!(
                        "no owned DevTools endpoint for pid {pid} — run browser_prepare \
                     explicitly to set one up"
                    ),
                )
            })?;
        if endpoint.ownership.owner_pid != pid {
            return Err(refuse(
                BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                format!(
                    "endpoint ownership proof attributes the endpoint to pid {} but the \
                     target is pid {pid}",
                    endpoint.ownership.owner_pid
                ),
            ));
        }
        Ok(endpoint)
    }

    /// Re-prove the endpoint exposed by an explicitly approved existing
    /// profile. This route is intentionally separate from driver-managed
    /// endpoint discovery: Chrome's per-instance remote-debugging toggle can
    /// expose a PID-owned listener whose exact WebSocket path is available
    /// only through the browser's default-profile DevToolsActivePort file.
    async fn existing_profile_endpoint(
        &self,
        pid: i64,
        expected_ws_url: &str,
    ) -> Result<OwnedEndpoint, BrowserRefusal> {
        let endpoint = self
            .platform
            .reprove_existing_profile_endpoint(pid, expected_ws_url)
            .await?
            .ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserRequiresSetup,
                    "the approved existing-profile DevTools endpoint is no longer available",
                )
            })?;
        if endpoint.ownership.owner_pid != pid {
            return Err(refuse(
                BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                "the existing-profile endpoint is not owned by the approved browser process",
            ));
        }
        Ok(endpoint)
    }

    /// Re-prove a live grant's endpoint. An endpoint that is gone or owned by
    /// another process moves the grant to `NeedsSetup`.
    async fn approved_existing_profile_endpoint(
        &self,
        session: &str,
        transport_session: Option<&str>,
        grant: &ExistingProfileGrant,
    ) -> Result<OwnedEndpoint, BrowserRefusal> {
        match self
            .existing_profile_endpoint(grant.pid, &grant.endpoint_ws_url)
            .await
        {
            Err(refusal) if endpoint_lost(&refusal) => Err(self
                .enter_needs_setup(session, transport_session, grant, refusal)
                .await),
            result => result,
        }
    }

    /// List page-type CDP targets with their window geometry.
    async fn window_candidates(
        &self,
        conn: &CdpConnection,
    ) -> Result<Vec<CdpWindowCandidate>, BrowserRefusal> {
        let targets = conn
            .call(None, "Target.getTargets", json!({}))
            .await
            .map_err(|e| route_err("Target.getTargets failed", e))?;
        let infos = targets
            .get("targetInfos")
            .and_then(Value::as_array)
            .cloned()
            .ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserRouteUnavailable,
                    "Target.getTargets returned no targetInfos array",
                )
            })?;

        let mut out = Vec::new();
        for info in infos {
            if info.get("type").and_then(Value::as_str) != Some("page") {
                continue;
            }
            let url = info
                .get("url")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();
            if url.starts_with("devtools://") {
                continue;
            }
            let target_id = info
                .get("targetId")
                .and_then(Value::as_str)
                .map(str::to_owned)
                .ok_or_else(|| {
                    refuse(
                        BrowserRefusalCode::BrowserRouteUnavailable,
                        "Target.getTargets returned a page without targetId",
                    )
                })?;
            let title = info
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_owned();

            let window_geometry = match conn
                .call(
                    None,
                    "Browser.getWindowForTarget",
                    json!({ "targetId": target_id }),
                )
                .await
            {
                Ok(win) => {
                    let window_id =
                        win.get("windowId").and_then(Value::as_i64).ok_or_else(|| {
                            refuse(
                                BrowserRefusalCode::BrowserRouteUnavailable,
                                "Browser.getWindowForTarget returned no windowId",
                            )
                        })?;
                    let bounds_v = conn
                        .call(
                            None,
                            "Browser.getWindowBounds",
                            json!({ "windowId": window_id }),
                        )
                        .await
                        .map_err(|error| {
                            route_err(
                                "Browser.getWindowBounds failed while proving the native window",
                                error,
                            )
                        })?;
                    let b = bounds_v.get("bounds").ok_or_else(|| {
                        refuse(
                            BrowserRefusalCode::BrowserRouteUnavailable,
                            "Browser.getWindowBounds returned no bounds object",
                        )
                    })?;
                    let number = |field: &str| {
                        b.get(field).and_then(Value::as_f64).ok_or_else(|| {
                            refuse(
                                BrowserRefusalCode::BrowserRouteUnavailable,
                                format!("Browser.getWindowBounds returned no numeric {field}"),
                            )
                        })
                    };
                    Some((
                        window_id,
                        Rect::new(
                            number("left")?,
                            number("top")?,
                            number("width")?,
                            number("height")?,
                        ),
                    ))
                }
                // Electron's browser endpoint can omit this Browser-domain
                // method entirely. Retain only that explicit unsupported
                // shape; every transient/vanished-target error fails the
                // whole proof rather than shrinking it to a false unique set.
                Err(error) if is_method_unsupported(&error) => None,
                // A page target Chromium cannot map to any browser window (an
                // extension side panel, an offscreen document) can never be the
                // tab of the requested native window, so it is skipped: it enters
                // neither the geometry correlation nor the title tie-break. Every
                // other error still fails the whole proof.
                Err(error) if is_window_not_found(&error) => continue,
                Err(error) => {
                    return Err(route_err(
                        "Browser.getWindowForTarget failed while proving the native window",
                        error,
                    ));
                }
            };
            out.push(CdpWindowCandidate {
                cdp_target_id: target_id,
                cdp_window_id: window_geometry.map(|(window_id, _)| window_id),
                title,
                url,
                bounds: window_geometry.map(|(_, bounds)| bounds),
            });
        }
        Ok(out)
    }

    /// Attach (flattened) to a tab's target and return the CDP session id.
    async fn attach(
        &self,
        conn: &CdpConnection,
        cdp_target_id: &str,
    ) -> Result<String, BrowserRefusal> {
        let attached = conn
            .call(
                None,
                "Target.attachToTarget",
                json!({ "targetId": cdp_target_id, "flatten": true }),
            )
            .await
            .map_err(|e| {
                refuse(
                    BrowserRefusalCode::BrowserTabNotFound,
                    format!("cannot attach to tab target {cdp_target_id}: {e}"),
                )
            })?;
        let cdp_session = attached
            .get("sessionId")
            .and_then(Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserTabNotFound,
                    format!("attach to {cdp_target_id} returned no sessionId"),
                )
            })?;
        self.subscribe_dialog_events(conn, &cdp_session, cdp_target_id)
            .await;
        Ok(cdp_session)
    }

    /// Chromium reports a JavaScript dialog only to sessions that enabled the
    /// Page domain before it opened, so the first session attached to a tab
    /// subscribes on behalf of every later caller; tab sessions stay attached
    /// for the life of the connection. A renderer already blocked by a dialog
    /// nobody has seen cannot answer `Page.enable`, hence the short deadline:
    /// the subscription is best effort and `browser_dialog` retries it.
    async fn subscribe_dialog_events(
        &self,
        conn: &CdpConnection,
        cdp_session: &str,
        cdp_target_id: &str,
    ) {
        // A dialog whose session detached still blocks the page; a new
        // subscriber is the only way its close can clear the record.
        let dialog = conn.dialog_state(cdp_target_id);
        if dialog.as_ref().is_some_and(|dialog| !dialog.detached)
            || conn.has_dialog_session(cdp_target_id)
        {
            return;
        }
        conn.register_dialog_session(cdp_session, cdp_target_id);
        let enabled = conn
            .call_with_timeout(
                Some(cdp_session),
                "Page.enable",
                json!({}),
                DIALOG_SUBSCRIPTION_TIMEOUT,
            )
            .await;
        if enabled.is_err() && conn.dialog_state(cdp_target_id).is_none() {
            conn.unregister_dialog_session(cdp_session, cdp_target_id);
        }
        // A blocked renderer cannot answer Page.enable, so a reply means the
        // detached dialog closed while no session was listening.
        if let (Ok(_), Some(stale)) = (&enabled, dialog) {
            conn.clear_dialog_state(cdp_target_id, stale.generation);
        }
    }

    // ── Binding (get_browser_state, pid + window_id mode) ──────────────

    /// Classify, inspect, discover, correlate — and mint a target
    /// capability on success. `session` must already be explicit.
    pub(crate) async fn bind_native(
        &self,
        session: &str,
        transport_session: Option<&str>,
        pid: i64,
        window_id: u64,
    ) -> Result<(String, TargetRecord), BrowserRefusal> {
        let class = self.platform.classify_browser(pid).await?;
        if !class.is_browser {
            return Err(refuse(
                BrowserRefusalCode::BrowserRouteUnavailable,
                format!("pid {pid} is not a recognized browser process"),
            ));
        }
        if !class.supports_cdp {
            return Err(unsupported_engine_refusal(&class, "bind_native_window"));
        }

        let mut grant = self
            .attached_existing_profile_grant(session, transport_session, pid)
            .await?;
        let driver_owned = self.is_driver_owned_pid_for_session(session, pid).await
            || match transport_session {
                Some(owner) => self.is_driver_owned_pid_for_session(owner, pid).await,
                None => false,
            };
        let access_class = endpoint_access_class(grant.is_some(), driver_owned, class.process_role)
            .map_err(|refusal| with_existing_profile_next_call(refusal, session, pid, window_id))?;

        let native = self.native_window_checked(pid, window_id).await?;
        let fingerprint = self.platform.process_fingerprint(pid).await?;
        let endpoint = if let Some(live_grant) = &grant {
            self.approved_existing_profile_endpoint(session, transport_session, live_grant)
                .await?
        } else {
            self.owned_endpoint(pid).await.map_err(|refusal| {
                if access_class == EndpointAccessClass::EmbeddedApplication {
                    embedded_app_without_endpoint(refusal, session, pid)
                } else {
                    refusal
                }
            })?
        };
        if let Some(grant) = &grant {
            if !grant.fingerprint.matches(&fingerprint)
                || grant.endpoint_ws_url != endpoint.ws_url
                || grant.window_id != window_id
            {
                return Err(refuse(
                    BrowserRefusalCode::BrowserBindingStale,
                    "the approved browser process, endpoint, or native window changed; approve the existing profile again",
                ));
            }
        }
        let conn = if grant.is_some() {
            let (conn, live_grant) = self
                .connect_existing_profile(session, transport_session, pid)
                .await?;
            grant = Some(live_grant);
            conn
        } else {
            self.connect(&endpoint.ws_url).await?
        };
        let candidates = self.window_candidates(&conn).await?;

        let mut correlation = correlate(&native, &candidates, BOUNDS_TOLERANCE_PX);
        if matches!(correlation, BindingOutcome::Ambiguous(_)) {
            if let Some(windows) = self.platform.native_windows(pid).await? {
                correlation = correlate_with_native_windows(
                    &native,
                    &candidates,
                    &windows,
                    BOUNDS_TOLERANCE_PX,
                );
            }
        }
        let (candidate, quality) = match correlation {
            BindingOutcome::Bound {
                candidate,
                quality: BindingQuality::Exact,
            } => (candidate, BindingQuality::Exact),
            BindingOutcome::Bound {
                candidate,
                quality: BindingQuality::Heuristic,
            } => {
                let only_native_window = self
                    .platform
                    .is_only_exact_native_window(pid, window_id)
                    .await?;
                match cardinality_exact_candidate(
                    &native.title,
                    native.title_shape,
                    &candidates,
                    only_native_window,
                ) {
                    Some(exact) => (exact, BindingQuality::Exact),
                    None => (candidate, BindingQuality::Heuristic),
                }
            }
            BindingOutcome::Ambiguous(candidate_count) => {
                let loss = diagnose_ambiguous_window(&native, &candidates, BOUNDS_TOLERANCE_PX);
                return Err(refuse(
                    BrowserRefusalCode::BrowserBindingAmbiguous,
                    format!(
                        "multiple CDP targets match the native window and the title \
                         tie-break cannot pick a unique one: {}",
                        loss.hint
                    ),
                )
                .with_detail(json!({
                    "candidate_count": candidate_count,
                    "cause": loss.cause,
                    "native_bounds": native.bounds,
                })));
            }
            BindingOutcome::None => {
                let only_native_window = self
                    .platform
                    .is_only_exact_native_window(pid, window_id)
                    .await?;
                match cardinality_exact_candidate(
                    &native.title,
                    native.title_shape,
                    &candidates,
                    only_native_window,
                ) {
                    Some(exact) => (exact, BindingQuality::Exact),
                    None => {
                        let message = format!(
                            "no CDP target correlates with native window {window_id} of \
                             pid {pid} — refusing rather than guessing"
                        );
                        return Err(
                            match diagnose_unbound_window(&native, &candidates, BOUNDS_TOLERANCE_PX)
                            {
                                Some(loss) => refuse(
                                    BrowserRefusalCode::BrowserWrongTargetRefused,
                                    format!("{message}: {}", loss.hint),
                                )
                                .with_detail(json!({
                                    "cause": loss.cause,
                                    "native_bounds": native.bounds,
                                })),
                                None => {
                                    refuse(BrowserRefusalCode::BrowserWrongTargetRefused, message)
                                }
                            },
                        );
                    }
                }
            }
        };

        // Tabs = page targets living in the bound CDP window. Selection is a
        // separate proof from native-window correlation: a representative CDP
        // target is only a window handle and must never be reported as active.
        // The window title proves the selected tab when exactly one tab's title is in it. When none or several are
        // (tabs with the same title, such as restored ones never loaded, or a page whose title is still its URL),
        // the browser's own tab strip says which tab is selected. It is asked only when the window is proven without
        // its title (an exact bind that no title tie-break chose), since asking attaches to that window's selected tab.
        let window_proven = quality == BindingQuality::Exact
            && !title_broke_a_bounds_tie(&native, &candidates, BOUNDS_TOLERANCE_PX);
        let selected_cdp_target_id = match selected_tab_target_id(
            &native.title,
            native.title_shape,
            &candidates,
            candidate.cdp_window_id,
        ) {
            Some(selected) => Some(selected.to_owned()),
            None if window_proven => {
                tab_strip_selected_page(&conn, &candidates, candidate.cdp_window_id).await
            }
            None => None,
        };
        let mut tabs = IndexMap::new();
        for c in candidates.iter().filter(|c| match candidate.cdp_window_id {
            Some(window_id) => c.cdp_window_id == Some(window_id),
            None => c.cdp_target_id == candidate.cdp_target_id,
        }) {
            let tab_id = self.store.mint_tab_id();
            tabs.insert(
                tab_id.clone(),
                TabRecord {
                    tab_id,
                    cdp_target_id: c.cdp_target_id.clone(),
                    title: c.title.clone(),
                    url: c.url.clone(),
                    active: selected_cdp_target_id
                        .as_deref()
                        .map(|selected| selected == c.cdp_target_id),
                    generation: grant.as_ref().map_or(0, |grant| grant.generation),
                    snapshots: HashMap::new(),
                },
            );
        }

        let record = TargetRecord {
            target_id: String::new(),
            pid,
            window_id,
            ws_url: endpoint.ws_url.clone(),
            endpoint_owner_pid: endpoint.ownership.owner_pid,
            endpoint_transport: endpoint.transport,
            endpoint_access_class: access_class,
            generation: grant.as_ref().map_or(0, |grant| grant.generation),
            transport_session: grant
                .as_ref()
                .map(|grant| grant.transport_session.clone())
                .or_else(|| transport_session.map(str::to_owned)),
            fingerprint,
            native_title: native.title.clone(),
            native_bounds: native.bounds,
            cdp_target_id: candidate.cdp_target_id.clone(),
            cdp_window_id: candidate.cdp_window_id,
            quality,
            tabs,
        };
        let target_id = self.store.mint_target(session, record.clone());
        let record = self.store.get_target(session, &target_id)?;
        Ok((target_id, record))
    }

    pub(crate) async fn native_window_checked(
        &self,
        pid: i64,
        window_id: u64,
    ) -> Result<NativeWindowInfo, BrowserRefusal> {
        let native = self.platform.native_window(pid, window_id).await?;
        if native.ownership.owner_pid != pid {
            return Err(refuse(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                format!(
                    "native ownership proof attributes window {window_id} to pid {} — \
                     not the requested pid {pid}",
                    native.ownership.owner_pid
                ),
            ));
        }
        Ok(native)
    }

    // ── Revalidation (before every mutation) ────────────────────────────

    /// Re-prove the entire binding chain for a mutation on one tab.
    /// Exact-or-refused: heuristic bindings never reach the mutation
    /// path.
    pub(crate) async fn revalidate_for_mutation(
        &self,
        session: &str,
        target_id: &str,
        tab_id: Option<&str>,
    ) -> Result<ValidatedTab, BrowserRefusal> {
        let record = self.store.get_target(session, target_id)?;

        if record.quality != BindingQuality::Exact {
            return Err(refuse(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "this binding is heuristic (title-only) — mutations require an exact \
                 bounds- or cardinality-correlated binding",
            ));
        }

        let tab_id = tab_id.ok_or_else(|| {
            refuse(
                BrowserRefusalCode::BrowserTabRequired,
                "this operation requires an explicit tab_id from get_browser_state",
            )
        })?;
        let tab = record.tabs.get(tab_id).cloned().ok_or_else(|| {
            refuse(
                BrowserRefusalCode::BrowserTabNotFound,
                format!("tab {tab_id} is not known for target {target_id}"),
            )
        })?;

        if record.generation != tab.generation {
            return Err(refuse(
                BrowserRefusalCode::BrowserBindingStale,
                "the tab capability belongs to an older browser connection generation",
            ));
        }
        let grant = if record.generation > 0 {
            let grant = self
                .attached_existing_profile_grant(
                    session,
                    record.transport_session.as_deref(),
                    record.pid,
                )
                .await?
                .ok_or_else(|| {
                    refuse(
                        BrowserRefusalCode::BrowserConsentRequired,
                        "the existing-profile grant ended; approve and bind the browser again",
                    )
                })?;
            if grant.generation != record.generation {
                return Err(refuse(
                    BrowserRefusalCode::BrowserBindingStale,
                    "the browser connection generation changed; re-run get_browser_state",
                ));
            }
            Some(grant)
        } else {
            None
        };

        match record.endpoint_access_class {
            EndpointAccessClass::DriverOwned => {
                let lifecycle_is_live = self
                    .is_driver_owned_pid_for_session(session, record.pid)
                    .await
                    || match record.transport_session.as_deref() {
                        Some(owner) => {
                            self.is_driver_owned_pid_for_session(owner, record.pid)
                                .await
                        }
                        None => false,
                    };
                if !lifecycle_is_live {
                    return Err(refuse(
                        BrowserRefusalCode::BrowserConsentRequired,
                        "the driver-owned browser lifecycle ended; prepare and bind it again",
                    ));
                }
            }
            EndpointAccessClass::ExistingProfileApproved => {
                if record.generation == 0 {
                    return Err(refuse(
                        BrowserRefusalCode::BrowserBindingStale,
                        "the approved existing-profile binding has no live connection generation",
                    ));
                }
            }
            EndpointAccessClass::EmbeddedApplication => {
                let classification = self.platform.classify_browser(record.pid).await?;
                if classification.process_role != BrowserProcessRole::EmbeddedApplication {
                    return Err(refuse(
                        BrowserRefusalCode::BrowserBindingStale,
                        "the process is no longer proven to be the approved embedded browser host",
                    ));
                }
            }
            EndpointAccessClass::ExternalConsumerBrowser => {
                return Err(refuse(
                    BrowserRefusalCode::BrowserConsentRequired,
                    "a standalone consumer browser cannot use the generation-zero endpoint route",
                ));
            }
        }

        // 1. Process fingerprint — pid reuse / restart detection.
        let fp_now = self.platform.process_fingerprint(record.pid).await?;
        if !record.fingerprint.matches(&fp_now) {
            return Err(refuse(
                BrowserRefusalCode::BrowserBindingStale,
                format!(
                    "process fingerprint for pid {} changed since binding — the browser \
                     restarted or the pid was reused",
                    record.pid
                ),
            ));
        }

        // 2. Native window still exists and is still owned by the pid.
        let native = self
            .native_window_checked(record.pid, record.window_id)
            .await?;

        // 3. Endpoint still owned and unchanged.
        let endpoint = if let Some(grant) = &grant {
            self.approved_existing_profile_endpoint(
                session,
                record.transport_session.as_deref(),
                grant,
            )
            .await?
        } else {
            self.owned_endpoint(record.pid).await?
        };
        if endpoint.ws_url != record.ws_url {
            return Err(refuse(
                BrowserRefusalCode::BrowserBindingStale,
                "the owned DevTools endpoint changed since binding — re-run \
                 get_browser_state",
            ));
        }
        if endpoint.transport != record.endpoint_transport {
            return Err(refuse(
                BrowserRefusalCode::BrowserBindingStale,
                "the DevTools endpoint transport changed since binding; prepare and bind again",
            ));
        }

        // 4. CDP target still a page in the bound CDP window, with either
        //    matching geometry or the same singleton cardinality proof.
        let conn = self.connection_for_record(session, &record).await?;
        let candidates = self.window_candidates(&conn).await?;
        let live = candidates
            .iter()
            .find(|c| c.cdp_target_id == tab.cdp_target_id)
            .ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserTabNotFound,
                    format!("tab {tab_id} no longer has a live CDP page target"),
                )
            })?;
        if let Some(bound_window_id) = record.cdp_window_id {
            if live.cdp_window_id != Some(bound_window_id) {
                return Err(refuse(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    "the tab moved to a different browser window since binding",
                ));
            }
            let geometry_matches = live
                .bounds
                .is_some_and(|bounds| bounds.approx_eq(&native.bounds, BOUNDS_TOLERANCE_PX));
            let correlation_still_exact = if geometry_matches {
                true
            } else {
                let only_native_window = self
                    .platform
                    .is_only_exact_native_window(record.pid, record.window_id)
                    .await?;
                cardinality_exact_candidate(
                    &native.title,
                    native.title_shape,
                    &candidates,
                    only_native_window,
                )
                .is_some_and(|candidate| candidate.cdp_window_id == Some(bound_window_id))
            };
            if !correlation_still_exact {
                let loss = diagnose_correlation_loss(
                    &native,
                    Some(bound_window_id),
                    live.bounds,
                    &candidates,
                    BOUNDS_TOLERANCE_PX,
                );
                return Err(refuse(
                    BrowserRefusalCode::BrowserWrongTargetRefused,
                    format!(
                        "CDP window no longer has an exact geometry or singleton-cardinality \
                         correlation with the native window — refusing to mutate it: {}",
                        loss.hint
                    ),
                )
                .with_detail(json!({
                    "cause": loss.cause,
                    "native_bounds": native.bounds,
                    "browser_window_bounds": live.bounds,
                })));
            }
        } else if candidates.len() != 1
            || live.cdp_window_id.is_some()
            || self
                .platform
                .is_only_exact_native_window(record.pid, record.window_id)
                .await?
                != Some(true)
        {
            return Err(refuse(
                BrowserRefusalCode::BrowserWrongTargetRefused,
                "the embedded browser is no longer provably single-page and single-window",
            ));
        }

        let cdp_session = self.attach(&conn, &tab.cdp_target_id).await?;
        let dispatch_context = crate::tool::current_dispatch_authorization_context();
        if dispatch_context
            .as_deref()
            .is_some_and(|context| context.capability_manifest().is_some())
        {
            let live_url = self
                .live_top_level_url(&conn, &cdp_session, &tab.cdp_target_id)
                .await?;
            // A browser mutation admitted for a delegated session must use
            // that exact session's capability manifest. Falling back to the
            // process compatibility manifest would let a missing task-local
            // context borrow unrelated authority.
            let manifest = dispatch_context
                .as_deref()
                .ok_or_else(|| {
                    refuse(
                        BrowserRefusalCode::BrowserOriginOutsideScope,
                        "the browser authorization context is unavailable",
                    )
                })?
                .capability_manifest();
            authorize_live_browser_origin(manifest, &live_url)?;
        }
        Ok(ValidatedTab {
            conn,
            record,
            tab,
            native,
            cdp_session,
        })
    }

    /// The URL of the tab's live top-level document.
    ///
    /// The frame tree is the renderer's answer and the usual proof. While a
    /// JavaScript dialog is open the renderer is blocked and `Page.getFrameTree`
    /// never replies, so the browser process's own record of the target is
    /// used instead: the document cannot navigate until the dialog is handled.
    async fn live_top_level_url(
        &self,
        conn: &CdpConnection,
        cdp_session: &str,
        cdp_target_id: &str,
    ) -> Result<String, BrowserRefusal> {
        let (method, params, session, pointer) = if conn.dialog_state(cdp_target_id).is_some() {
            (
                "Target.getTargetInfo",
                json!({ "targetId": cdp_target_id }),
                None,
                "/targetInfo/url",
            )
        } else {
            (
                "Page.getFrameTree",
                json!({}),
                Some(cdp_session),
                "/frameTree/frame/url",
            )
        };
        let reply = conn.call(session, method, params).await.map_err(|error| {
            route_err("could not prove the live top-level browser document", error)
        })?;
        reply
            .pointer(pointer)
            .and_then(Value::as_str)
            .filter(|url| !url.is_empty())
            .map(str::to_owned)
            .ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserOriginOutsideScope,
                    "the live top-level browser origin could not be proven",
                )
            })
    }

    pub(crate) async fn attest_protected_tab(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
    ) -> Result<(ValidatedTab, String), BrowserRefusal> {
        let validated = self
            .revalidate_for_mutation(session, target_id, Some(tab_id))
            .await?;
        let live_url = self
            .live_top_level_url(
                &validated.conn,
                &validated.cdp_session,
                &validated.tab.cdp_target_id,
            )
            .await?;
        let live_origin = protected_live_origin_scope(&live_url)?;
        Ok((validated, live_origin))
    }

    /// Animate platform-owned browser feedback without coupling it to input
    /// delivery. Only main-frame viewport points are mapped: child-frame CDP
    /// coordinates are not necessarily in the top-level viewport space, and a
    /// misleading cursor is worse than no cursor.
    pub(crate) async fn visualize_browser_action(
        &self,
        session: &str,
        validated: &ValidatedTab,
        cdp_session: &str,
        viewport_x: f64,
        viewport_y: f64,
        kind: BrowserVisualActionKind,
    ) {
        // `document.visibilityState` distinguishes the selected tab without
        // focusing its native window or invoking any CDP activation command.
        // Treat an unavailable or malformed proof as inactive: omitting
        // feedback is safer than drawing a cursor over another tab.
        let tab_is_active = tab_visibility_proven(&validated.conn, &validated.cdp_session).await;

        let screen_point = if cdp_session == validated.cdp_session {
            validated
                .conn
                .call(Some(cdp_session), "Page.getLayoutMetrics", json!({}))
                .await
                .ok()
                .and_then(|metrics| {
                    viewport_point_to_screen(
                        validated.native.bounds,
                        &metrics,
                        viewport_x,
                        viewport_y,
                    )
                })
        } else {
            // Child-frame coordinates are not necessarily in the top-level
            // viewport. Still update active-tab gating, but do not guess a
            // pointer position.
            None
        };
        let (screen_x, screen_y) = screen_point
            .map(|(x, y)| (Some(x), Some(y)))
            .unwrap_or((None, None));
        self.platform
            .visualize_browser_action(BrowserVisualAction {
                session: session.to_owned(),
                window_id: validated.native.window_id,
                cdp_target_id: validated.tab.cdp_target_id.clone(),
                tab_is_active,
                screen_x,
                screen_y,
                kind,
            })
            .await;
    }

    /// Serialize the full revalidate-dispatch-verify interval by the real CDP
    /// target rather than by a caller-controlled session id.
    pub(crate) async fn lock_mutation(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
    ) -> Result<tokio::sync::OwnedMutexGuard<()>, BrowserRefusal> {
        let record = self.store.get_target(session, target_id)?;
        let tab = record.tabs.get(tab_id).ok_or_else(|| {
            refuse(
                BrowserRefusalCode::BrowserTabNotFound,
                format!("tab {tab_id} is not known for target {target_id}"),
            )
        })?;
        Ok(self
            .mutation_gates
            .lock(MutationKey::new(&record.fingerprint, &tab.cdp_target_id))
            .await)
    }

    // ── Frame identity / OOPIF plumbing ─────────────────────────────────

    /// Fetch and parse one session's local frame tree.
    async fn local_frame_tree(
        &self,
        conn: &CdpConnection,
        cdp_session: &str,
    ) -> Result<LocalFrameTree, FrameTreeError> {
        match conn
            .call(Some(cdp_session), "Page.getFrameTree", json!({}))
            .await
        {
            Ok(v) => parse_frame_tree(&v).ok_or_else(|| {
                FrameTreeError::Failed(anyhow::anyhow!(
                    "Page.getFrameTree returned a malformed frame tree"
                ))
            }),
            Err(e) if is_method_unsupported(&e) => Err(FrameTreeError::Unsupported),
            Err(e) => Err(FrameTreeError::Failed(e)),
        }
    }

    /// Capability-tested OOPIF discovery: enable flattened auto-attach
    /// on `tab_session` and collect the iframe children Chromium
    /// announces for existing targets *before* the setAutoAttach ack.
    ///
    /// Containment: only `Target.attachedToTarget` events scoped to
    /// this exact tab session are honored, and only `type == "iframe"`
    /// targets — a child announced on any other session (or a popup
    /// page target) is ignored. Each operation attaches its own fresh
    /// tab session, so the parent-session filter is per-operation
    /// unique even on the shared pooled connection.
    async fn attached_iframe_children(
        &self,
        conn: &CdpConnection,
        tab_session: &str,
    ) -> Result<Vec<AttachedChildFrame>, AttachError> {
        // Subscribe BEFORE issuing the command so pre-ack events are
        // guaranteed to be queued when the call returns.
        let mut events = conn.subscribe();
        match conn
            .call(
                Some(tab_session),
                "Target.setAutoAttach",
                json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }),
            )
            .await
        {
            Ok(_) => {}
            Err(e) if is_method_unsupported(&e) => return Err(AttachError::Unsupported),
            Err(e) => return Err(AttachError::Failed(e)),
        }
        let mut out = Vec::new();
        while let Ok(event) = events.try_recv() {
            if event.method != "Target.attachedToTarget" {
                continue;
            }
            if event.session_id.as_deref() != Some(tab_session) {
                continue; // not contained beneath the proven tab session
            }
            let info = &event.params["targetInfo"];
            if info["type"].as_str() != Some("iframe") {
                continue; // OOPIF slice covers iframes only, never popups/workers
            }
            let (Some(session_id), Some(target_id)) = (
                event.params["sessionId"].as_str(),
                info["targetId"].as_str(),
            ) else {
                continue;
            };
            out.push(AttachedChildFrame {
                session_id: session_id.to_owned(),
                target_id: target_id.to_owned(),
            });
        }
        Ok(out)
    }

    /// Re-prove a ref's frame/document identity and return the CDP
    /// session its `backendNodeId` is valid in. Called after
    /// [`Self::revalidate_for_mutation`], before the ref is touched.
    /// Any identity that cannot be re-proven is a refusal, and a stale
    /// document additionally invalidates the tab's snapshots.
    pub(crate) async fn frame_session_for_mutation(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
        validated: &ValidatedTab,
        frame: &FrameRef,
    ) -> Result<String, BrowserRefusal> {
        let conn = &validated.conn;
        let stale = |message: &str| {
            self.store
                .invalidate_tab_snapshots(session, target_id, tab_id);
            refuse(BrowserRefusalCode::BrowserRefStale, message)
        };
        let tree_err = |e: FrameTreeError| match e {
            FrameTreeError::Unsupported => refuse(
                BrowserRefusalCode::BrowserRouteUnavailable,
                "the browser no longer reports its frame tree — the ref's frame identity \
                 cannot be re-proven",
            ),
            FrameTreeError::Failed(err) => {
                route_err("Page.getFrameTree failed during frame revalidation", err)
            }
        };

        match &frame.oopif_target_id {
            None => {
                // v1-compat main-frame refs minted without a frame tree
                // carry no identity to re-check; node liveness (box
                // model / focus failures map to stale) is the backstop.
                let Some(identity) = &frame.identity else {
                    return Ok(validated.cdp_session.clone());
                };
                let tree = self
                    .local_frame_tree(conn, &validated.cdp_session)
                    .await
                    .map_err(tree_err)?;
                if tree.proves(identity) {
                    Ok(validated.cdp_session.clone())
                } else {
                    Err(stale(
                        "the ref's frame navigated or was removed since the snapshot — \
                         re-run get_browser_state to re-snapshot",
                    ))
                }
            }
            Some(oopif_target) => {
                let Some(identity) = &frame.identity else {
                    // Unreachable by construction (OOPIF refs are only
                    // minted with identity); refuse defensively.
                    return Err(refuse(
                        BrowserRefusalCode::BrowserRefStale,
                        "the OOPIF ref carries no provable frame identity",
                    ));
                };
                let children = self
                    .attached_iframe_children(conn, &validated.cdp_session)
                    .await
                    .map_err(|e| match e {
                        AttachError::Unsupported => refuse(
                            BrowserRefusalCode::BrowserRouteUnavailable,
                            "the browser no longer supports capability-tested OOPIF \
                             attachment — the ref's cross-process frame cannot be re-proven",
                        ),
                        AttachError::Failed(err) => {
                            route_err("Target.setAutoAttach failed during frame revalidation", err)
                        }
                    })?;
                let Some(child) = children.into_iter().find(|c| c.target_id == *oopif_target)
                else {
                    return Err(stale(
                        "the ref's cross-process frame is no longer attached beneath the \
                         bound tab — re-run get_browser_state to re-snapshot",
                    ));
                };
                let tree = self
                    .local_frame_tree(conn, &child.session_id)
                    .await
                    .map_err(tree_err)?;
                if tree.proves(identity) {
                    Ok(child.session_id)
                } else {
                    Err(stale(
                        "the ref's cross-process frame navigated since the snapshot — \
                         re-run get_browser_state to re-snapshot",
                    ))
                }
            }
        }
    }

    // ── Read-side: page snapshot (ref minting) ──────────────────────────

    /// Capture the exact page target's current viewport through its attached
    /// CDP session. This route never calls `Target.activateTarget`,
    /// `Page.bringToFront`, or a native foreground API, so an already-open
    /// inactive tab stays inactive.
    ///
    /// The endpoint's PNG is bounded and validated before it is decoded, then
    /// downscaled to `request.max_dim` (`0`: native) and encoded as
    /// `request.encoding`. A `request.clip` narrows the capture to that region
    /// of the viewport.
    pub(crate) async fn capture_tab_screenshot(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
        request: TabScreenshotRequest,
    ) -> Result<BrowserTabScreenshot, CaptureTabScreenshotError> {
        let record = self.store.get_target(session, target_id)?;
        let tab = record.tabs.get(tab_id).cloned().ok_or_else(|| {
            refuse(
                BrowserRefusalCode::BrowserTabNotFound,
                format!("tab {tab_id} is not known for target {target_id}"),
            )
        })?;
        let conn = self.connection_for_record(session, &record).await?;
        let cdp_session = self.attach(&conn, &tab.cdp_target_id).await?;
        let metrics = conn
            .call(Some(&cdp_session), "Page.getLayoutMetrics", json!({}))
            .await
            .map_err(|error| route_err("Page.getLayoutMetrics failed", error))?;
        let viewport = browser_screenshot_viewport(&metrics)?;
        let clip = request
            .clip
            .map(|clip| apply_viewport_clip(clip, viewport.width, viewport.height))
            .transpose()
            .map_err(CaptureTabScreenshotError::InvalidArguments)?;
        // CDP takes the clip in document coordinates: offset by the scroll.
        let (clip_x, clip_y, clip_width, clip_height) = match clip {
            Some(clip) => (clip.x, clip.y, clip.width, clip.height),
            None => (0.0, 0.0, viewport.width, viewport.height),
        };
        let response = conn
            .call(
                Some(&cdp_session),
                "Page.captureScreenshot",
                json!({
                    "format": "png",
                    "fromSurface": true,
                    "captureBeyondViewport": false,
                    "clip": {
                        "x": viewport.page_x + clip_x,
                        "y": viewport.page_y + clip_y,
                        "width": clip_width,
                        "height": clip_height,
                        "scale": 1.0,
                    },
                }),
            )
            .await
            .map_err(|error| route_err("Page.captureScreenshot failed", error))?;
        let data_base64 = response
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                route_err(
                    "Page.captureScreenshot returned malformed data",
                    "missing base64 PNG payload",
                )
            })?
            .to_owned();
        if data_base64.len() > MAX_BROWSER_SCREENSHOT_BYTES.saturating_mul(2) {
            return Err(route_err(
                "Page.captureScreenshot returned oversized data",
                "encoded payload exceeds the browser screenshot limit",
            )
            .into());
        }
        let png = BASE64.decode(&data_base64).map_err(|error| {
            route_err(
                "Page.captureScreenshot returned malformed data",
                format!("base64 decode failed: {error}"),
            )
        })?;
        if png.len() > MAX_BROWSER_SCREENSHOT_BYTES {
            return Err(route_err(
                "Page.captureScreenshot returned oversized data",
                format!(
                    "decoded PNG is {} bytes; limit is {MAX_BROWSER_SCREENSHOT_BYTES}",
                    png.len()
                ),
            )
            .into());
        }
        let (width, height) = crate::image_utils::png_dimensions(&png).map_err(|error| {
            route_err(
                "Page.captureScreenshot returned malformed data",
                format!("invalid PNG: {error}"),
            )
        })?;
        if width == 0 || height == 0 {
            return Err(route_err(
                "Page.captureScreenshot returned malformed data",
                "PNG dimensions must be non-zero",
            )
            .into());
        }
        // A PNG that needs no downscale passes through `encode` byte for
        // byte, so callers that pass no screenshot options see no change.
        let (bytes, width, height) = crate::image_utils::CapturedImage::Png(png)
            .encode(request.max_dim, request.encoding)
            .map_err(|error| route_err("browser screenshot encoding failed", error))?;
        let data_base64 = BASE64.encode(bytes);
        Ok(BrowserTabScreenshot {
            data_base64,
            mime_type: request.encoding.mime_type(),
            width,
            height,
            viewport_css_width: viewport.width,
            viewport_css_height: viewport.height,
            pixel_to_css_scale_x: clip_width / f64::from(width),
            pixel_to_css_scale_y: clip_height / f64::from(height),
            clip,
        })
    }

    /// Snapshot one tab's composed DOM (main frame + shadow DOM +
    /// same-process iframes + capability-tested OOPIFs) and mint
    /// `p<snap>:<index>` refs for interactive elements. Read-only
    /// against the page.
    pub(crate) async fn snapshot_tab(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
    ) -> Result<SnapshotOutcome, BrowserRefusal> {
        let record = self.store.get_target(session, target_id)?;
        let tab = record.tabs.get(tab_id).cloned().ok_or_else(|| {
            refuse(
                BrowserRefusalCode::BrowserTabNotFound,
                format!("tab {tab_id} is not known for target {target_id}"),
            )
        })?;
        let conn = self.connection_for_record(session, &record).await?;
        let cdp_session = self.attach(&conn, &tab.cdp_target_id).await?;

        let doc = conn
            .call(
                Some(&cdp_session),
                "DOM.getDocument",
                json!({ "depth": -1, "pierce": true }),
            )
            .await
            .map_err(|e| route_err("DOM.getDocument failed", e))?;
        let root = doc.get("root").cloned().unwrap_or(Value::Null);
        let url = root
            .get("documentURL")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();

        // Frame/document identity for the tab session's local frames.
        // Unsupported degrades to the v1-compat main-frame-only path.
        let local_tree = match self.local_frame_tree(&conn, &cdp_session).await {
            Ok(tree) => Some(tree),
            Err(FrameTreeError::Unsupported) => None,
            Err(FrameTreeError::Failed(e)) => return Err(route_err("Page.getFrameTree failed", e)),
        };

        let mut collected = Vec::new();
        let root_frame_id = root
            .get("frameId")
            .and_then(Value::as_str)
            .map(str::to_owned);
        collect_interactive(&root, root_frame_id.as_deref(), true, &mut collected);

        let mut entries: Vec<RefEntry> = Vec::new();
        for c in collected {
            let frame = match (c.in_root_frame, &local_tree) {
                (true, Some(tree)) => FrameRef {
                    kind: FrameKind::Main,
                    oopif_target_id: None,
                    identity: Some(tree.main_identity()),
                },
                (true, None) => FrameRef::main_unproven(),
                (false, Some(tree)) => {
                    let Some(identity) = c
                        .frame_id
                        .as_deref()
                        .and_then(|frame_id| tree.identity_of(frame_id))
                    else {
                        continue; // frame identity unprovable → omit
                    };
                    FrameRef {
                        kind: FrameKind::Iframe,
                        oopif_target_id: None,
                        identity: Some(identity),
                    }
                }
                // No frame tree → iframe identity unprovable → omit.
                (false, None) => continue,
            };
            entries.push(RefEntry {
                backend_node_id: c.backend_node_id,
                node_name: c.node_name,
                label: c.label,
                actions: Vec::new(),
                visibility: None,
                semantic: false,
                frame,
            });
        }

        // OOPIF children (C2): only with a provable frame tree AND a
        // successful capability test, contained beneath this tab's own
        // session. Anything unprovable is omitted, never guessed.
        let oopif = if local_tree.is_some() {
            match self.attached_iframe_children(&conn, &cdp_session).await {
                Ok(children) => {
                    let mut attached = 0usize;
                    for child in &children {
                        let Ok(child_tree) = self.local_frame_tree(&conn, &child.session_id).await
                        else {
                            continue; // identity unprovable → omit this frame
                        };
                        let Ok(child_doc) = conn
                            .call(
                                Some(&child.session_id),
                                "DOM.getDocument",
                                json!({ "depth": -1, "pierce": true }),
                            )
                            .await
                        else {
                            continue;
                        };
                        let child_root = child_doc.get("root").cloned().unwrap_or(Value::Null);
                        let child_root_frame = child_root
                            .get("frameId")
                            .and_then(Value::as_str)
                            .map(str::to_owned);
                        let mut child_collected = Vec::new();
                        collect_interactive(
                            &child_root,
                            child_root_frame.as_deref(),
                            true,
                            &mut child_collected,
                        );
                        for c in child_collected {
                            let identity = if c.in_root_frame {
                                Some(child_tree.main_identity())
                            } else {
                                c.frame_id
                                    .as_deref()
                                    .and_then(|frame_id| child_tree.identity_of(frame_id))
                            };
                            let Some(identity) = identity else { continue };
                            entries.push(RefEntry {
                                backend_node_id: c.backend_node_id,
                                node_name: c.node_name,
                                label: c.label,
                                actions: Vec::new(),
                                visibility: None,
                                semantic: false,
                                frame: FrameRef {
                                    kind: FrameKind::Oopif,
                                    oopif_target_id: Some(child.target_id.clone()),
                                    identity: Some(identity),
                                },
                            });
                        }
                        attached += 1;
                    }
                    // Contain the child sessions this read minted:
                    // stop auto-attaching (best effort).
                    let _ = conn
                        .call(
                            Some(&cdp_session),
                            "Target.setAutoAttach",
                            json!({
                                "autoAttach": false,
                                "waitForDebuggerOnStart": false,
                                "flatten": true
                            }),
                        )
                        .await;
                    for child in &children {
                        let _ = conn
                            .call(
                                Some(&cdp_session),
                                "Target.detachFromTarget",
                                json!({ "sessionId": child.session_id }),
                            )
                            .await;
                    }
                    OopifStatus::Attached(attached)
                }
                Err(AttachError::Unsupported) => OopifStatus::Unsupported,
                Err(AttachError::Failed(e)) => {
                    return Err(route_err("Target.setAutoAttach failed", e))
                }
            }
        } else {
            OopifStatus::Unsupported
        };

        let truncated = entries.len() > MAX_REFS_PER_SNAPSHOT;
        entries.truncate(MAX_REFS_PER_SNAPSHOT);
        if truncated {
            tracing::warn!(
                "browser snapshot truncated to {MAX_REFS_PER_SNAPSHOT} refs for tab {tab_id}"
            );
        }

        let snapshot_id = self.store.mint_snapshot_id();
        let mut refs = HashMap::new();
        let mut listed = Vec::new();
        for (i, entry) in entries.into_iter().enumerate() {
            let idx = i as u32;
            listed.push((format_ref(snapshot_id, idx), entry.clone()));
            refs.insert(idx, entry);
        }
        // A new snapshot supersedes prior ones for the tab: only the
        // latest namespace stays resolvable, so refs can never mix
        // across snapshots of a mutating page.
        self.store.update_target(session, target_id, |rec| {
            if let Some(tab) = rec.tabs.get_mut(tab_id) {
                tab.snapshots.clear();
                tab.snapshots.insert(
                    snapshot_id,
                    SnapshotRecord {
                        id: snapshot_id,
                        generation: record.generation,
                        url: url.clone(),
                        refs,
                        semantic: None,
                        semantic_root_identity: None,
                        continuations: HashMap::new(),
                    },
                );
            }
        });
        Ok(SnapshotOutcome {
            snapshot_id,
            url,
            refs: listed,
            truncated,
            oopif,
        })
    }

    async fn collect_semantic_session(
        &self,
        conn: &Arc<CdpConnection>,
        cdp_session: &str,
        document: &Value,
        tree: Option<&LocalFrameTree>,
        oopif_target_id: Option<&str>,
    ) -> Result<SemanticDocument, BrowserRefusal> {
        let root = document.get("root").cloned().unwrap_or(Value::Null);
        let styles = SEMANTIC_COMPUTED_STYLES
            .iter()
            .map(|value| Value::String((*value).to_owned()))
            .collect::<Vec<_>>();
        let (layout, metrics) = tokio::try_join!(
            conn.call(
                Some(cdp_session),
                "DOMSnapshot.captureSnapshot",
                json!({
                    "computedStyles": styles,
                    "includePaintOrder": true,
                    "includeDOMRects": true
                }),
            ),
            conn.call(Some(cdp_session), "Page.getLayoutMetrics", json!({})),
        )
        .map_err(|error| route_err("semantic layout collection failed", error))?;
        let dom = build_dom_index(&root);
        let layout = build_layout_index(&layout, &metrics);
        let viewport = parse_viewport(&metrics);

        let identities = tree.map(LocalFrameTree::identities).unwrap_or_default();
        let mut result = SemanticDocument::default();
        if identities.is_empty() {
            let ax = conn
                .call(Some(cdp_session), "Accessibility.getFullAXTree", json!({}))
                .await
                .map_err(|error| route_err("Accessibility.getFullAXTree failed", error))?;
            result = compose_accessibility_tree(
                &ax,
                &dom,
                &layout,
                &viewport,
                FrameRef::main_unproven(),
            );
        } else {
            for (index, identity) in identities.into_iter().enumerate() {
                let ax = conn
                    .call(
                        Some(cdp_session),
                        "Accessibility.getFullAXTree",
                        json!({ "frameId": identity.frame_id }),
                    )
                    .await
                    .map_err(|error| route_err("Accessibility.getFullAXTree failed", error))?;
                let kind = if oopif_target_id.is_some() {
                    FrameKind::Oopif
                } else if index == 0 {
                    FrameKind::Main
                } else {
                    FrameKind::Iframe
                };
                let mut frame_document = compose_accessibility_tree(
                    &ax,
                    &dom,
                    &layout,
                    &viewport,
                    FrameRef {
                        kind,
                        oopif_target_id: oopif_target_id.map(str::to_owned),
                        identity: Some(identity),
                    },
                );
                if index > 0 {
                    frame_document.css_hidden_dom_count = 0;
                }
                result.extend(frame_document);
            }
        }
        Ok(result)
    }

    async fn semantic_document(
        &self,
        conn: &Arc<CdpConnection>,
        cdp_session: &str,
    ) -> Result<(Value, bool), BrowserRefusal> {
        match conn
            .call(
                Some(cdp_session),
                "DOM.getDocument",
                json!({ "depth": -1, "pierce": true }),
            )
            .await
        {
            Ok(document) => Ok((document, true)),
            Err(error) if is_semantic_document_fallback_error(&error) => {
                // Size refusals come back at once, so a shallower read is cheap to try.
                // A timeout means the renderer is not answering, and every further read
                // would wait out the same call deadline, so the walk ends there.
                let fallback_depths: &[i64] = if is_semantic_document_timeout_error(&error) {
                    &[SEMANTIC_DOM_TIMEOUT_FALLBACK_DEPTH]
                } else {
                    SEMANTIC_DOM_FALLBACK_DEPTHS
                };
                let mut last_error = error.to_string();
                for depth in fallback_depths {
                    match conn
                        .call(
                            Some(cdp_session),
                            "DOM.getDocument",
                            json!({ "depth": depth, "pierce": true }),
                        )
                        .await
                    {
                        Ok(document) => {
                            let document = self
                                .hydrate_semantic_document(conn, cdp_session, document)
                                .await?;
                            return Ok((document, false));
                        }
                        Err(fallback) if is_semantic_document_size_error(&fallback) => {
                            last_error = fallback.to_string();
                        }
                        Err(fallback) => {
                            return Err(route_err(
                                "bounded DOM.getDocument fallback failed",
                                format!("{fallback} (after full-depth: {error})"),
                            ))
                        }
                    }
                }
                Err(route_err(
                    "bounded DOM.getDocument fallback exhausted every accepted depth",
                    last_error,
                ))
            }
            Err(error) => Err(route_err("DOM.getDocument failed", error)),
        }
    }

    async fn hydrate_semantic_document(
        &self,
        conn: &Arc<CdpConnection>,
        cdp_session: &str,
        mut document: Value,
    ) -> Result<Value, BrowserRefusal> {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut attempted = HashSet::new();
        for _ in 0..MAX_SEMANTIC_DOM_HYDRATION_CALLS {
            let mut scan = DomCoverageScan::default();
            scan_dom_coverage(&document, &mut scan);
            if scan.budget_exhausted() {
                break;
            }
            let Some(backend_node_id) = scan
                .truncated
                .into_iter()
                .find(|backend_node_id| attempted.insert(*backend_node_id))
            else {
                break;
            };
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            let response = match tokio::time::timeout(
                deadline - now,
                conn.call(
                    Some(cdp_session),
                    "DOM.describeNode",
                    json!({
                        "backendNodeId": backend_node_id,
                        "depth": SEMANTIC_DOM_HYDRATION_DEPTH,
                        "pierce": true
                    }),
                ),
            )
            .await
            {
                Err(_) => break,
                Ok(Ok(response)) => response,
                Ok(Err(error)) if is_semantic_document_size_error(&error) => continue,
                Ok(Err(error)) => {
                    return Err(route_err("DOM.describeNode hydration failed", error))
                }
            };
            let Some(node) = response.get("node") else {
                continue;
            };
            let _ = replace_dom_node(&mut document, backend_node_id, node);
        }
        Ok(document)
    }

    // These values form one semantic snapshot envelope; keeping them explicit
    // makes the stored reference index and reported metadata auditable together.
    #[allow(clippy::too_many_arguments)]
    fn semantic_outcome(
        &self,
        snapshot_id: u64,
        url: String,
        title: String,
        page: super::semantic::SemanticPage,
        document_complete: bool,
        scope: &'static str,
        oopif: OopifStatus,
        start_index: u32,
    ) -> (SemanticSnapshotOutcome, HashMap<u32, RefEntry>) {
        let mut stored_refs = HashMap::new();
        let mut refs = Vec::new();
        let mut content_refs = Vec::new();
        let selected_nodes = page.selected.len();
        for (position, node) in page.selected.iter().enumerate() {
            let Some(entry) = node.to_ref_entry() else {
                continue;
            };
            let index = start_index.saturating_add(position as u32);
            let external = format_ref(snapshot_id, index);
            stored_refs.insert(index, entry);
            let listed = SemanticListedRef {
                external,
                node: node.clone(),
            };
            if node.actions.is_empty() {
                content_refs.push(listed);
            } else {
                refs.push(listed);
            }
        }
        let complete = document_complete && page.next_offset.is_none();
        (
            SemanticSnapshotOutcome {
                snapshot_id,
                url,
                title,
                outline: page.outline,
                refs,
                content_refs,
                complete,
                scope,
                selected_nodes,
                total_nodes: page.total_nodes,
                omissions: page.omissions,
                continuation: page.next_offset.map(|_| format!("bc-{}", Uuid::new_v4())),
                oopif,
            },
            stored_refs,
        )
    }

    pub(crate) async fn snapshot_tab_semantic(
        &self,
        session: &str,
        target_id: &str,
        tab_id: &str,
        scope_ref: Option<&str>,
        query: Option<&str>,
        continuation: Option<&str>,
    ) -> Result<SemanticSnapshotOutcome, BrowserRefusal> {
        if let Some(token) = continuation {
            if scope_ref.is_some() || query.is_some() {
                return Err(refuse(
                    BrowserRefusalCode::BrowserRefStale,
                    "continuation cannot be combined with a new scope_ref or query",
                ));
            }
            let (snapshot, continuation) = self
                .store
                .resolve_semantic_continuation(session, target_id, tab_id, token)?;
            let record = self.store.get_target(session, target_id)?;
            let tab = record.tabs.get(tab_id).cloned().ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserTabNotFound,
                    format!("tab {tab_id} is not known for target {target_id}"),
                )
            })?;
            if let Some(identity) = &snapshot.semantic_root_identity {
                let conn = self.connection_for_record(session, &record).await?;
                let cdp_session = self.attach(&conn, &tab.cdp_target_id).await?;
                let tree = self.local_frame_tree(&conn, &cdp_session).await.map_err(|error| {
                    match error {
                        FrameTreeError::Unsupported => refuse(
                            BrowserRefusalCode::BrowserRouteUnavailable,
                            "the browser no longer reports its frame tree, so the semantic \n+                             continuation's document identity cannot be re-proven",
                        ),
                        FrameTreeError::Failed(error) => route_err(
                            "Page.getFrameTree failed during semantic continuation revalidation",
                            error,
                        ),
                    }
                })?;
                if !tree.proves(identity) {
                    self.store
                        .invalidate_tab_snapshots(session, target_id, tab_id);
                    return Err(refuse(
                        BrowserRefusalCode::BrowserRefStale,
                        "the page navigated since this semantic continuation was minted; \n+                         re-run get_browser_state to start a fresh snapshot",
                    ));
                }
            }
            let document = snapshot.semantic.clone().ok_or_else(|| {
                refuse(
                    BrowserRefusalCode::BrowserRefStale,
                    "the continuation no longer has semantic snapshot state",
                )
            })?;
            let page = document.page(
                continuation.offset,
                DEFAULT_SEMANTIC_NODE_BUDGET,
                continuation.query.as_deref(),
                continuation.scope.as_ref(),
            );
            let start_index = snapshot
                .refs
                .keys()
                .max()
                .copied()
                .map_or(0, |value| value.saturating_add(1));
            let oopif = if continuation.oopif_supported {
                OopifStatus::Attached(continuation.oopif_frames)
            } else {
                OopifStatus::Unsupported
            };
            let next_offset = page.next_offset;
            let title = document.document_title().unwrap_or(&tab.title).to_owned();
            let (outcome, new_refs) = self.semantic_outcome(
                snapshot.id,
                snapshot.url.clone(),
                title,
                page,
                document.complete,
                "continuation",
                oopif,
                start_index,
            );
            let next_token = outcome.continuation.clone();
            self.store.update_target(session, target_id, |record| {
                if let Some(stored) = record
                    .tabs
                    .get_mut(tab_id)
                    .and_then(|tab| tab.snapshots.get_mut(&snapshot.id))
                {
                    stored.continuations.remove(token);
                    stored.refs.extend(new_refs);
                    if let (Some(token), Some(offset)) = (next_token, next_offset) {
                        stored.continuations.insert(
                            token,
                            SemanticContinuation {
                                offset,
                                query: continuation.query.clone(),
                                scope: continuation.scope.clone(),
                                oopif_supported: continuation.oopif_supported,
                                oopif_frames: continuation.oopif_frames,
                            },
                        );
                    }
                }
            });
            return Ok(outcome);
        }

        let semantic_scope = match scope_ref {
            Some(external) => {
                let entry = self
                    .store
                    .resolve_ref(session, target_id, tab_id, external)?;
                Some(SemanticScope {
                    oopif_target_id: entry.frame.oopif_target_id,
                    backend_node_id: entry.backend_node_id,
                })
            }
            None => None,
        };
        let record = self.store.get_target(session, target_id)?;
        let tab = record.tabs.get(tab_id).cloned().ok_or_else(|| {
            refuse(
                BrowserRefusalCode::BrowserTabNotFound,
                format!("tab {tab_id} is not known for target {target_id}"),
            )
        })?;
        let conn = self.connection_for_record(session, &record).await?;
        let cdp_session = self.attach(&conn, &tab.cdp_target_id).await?;
        let (document, document_complete) = self.semantic_document(&conn, &cdp_session).await?;
        let root = document.get("root").cloned().unwrap_or(Value::Null);
        let url = root
            .get("documentURL")
            .and_then(Value::as_str)
            .unwrap_or(&tab.url)
            .to_owned();
        let local_tree = match self.local_frame_tree(&conn, &cdp_session).await {
            Ok(tree) => Some(tree),
            Err(FrameTreeError::Unsupported) => None,
            Err(FrameTreeError::Failed(error)) => {
                return Err(route_err("Page.getFrameTree failed", error))
            }
        };
        let semantic_root_identity = local_tree.as_ref().map(LocalFrameTree::main_identity);
        let mut semantic = self
            .collect_semantic_session(&conn, &cdp_session, &document, local_tree.as_ref(), None)
            .await?;
        semantic.complete &= document_complete;
        // The stored tab title is the bind-time one. Prefer the document's own
        // title, then the browser's live target title.
        let title = match semantic.document_title() {
            Some(title) => title.to_owned(),
            None => live_title(&conn, &tab.cdp_target_id, &tab.title).await,
        };

        let oopif = if local_tree.is_some() {
            match self.attached_iframe_children(&conn, &cdp_session).await {
                Ok(children) => {
                    let mut attached = 0;
                    for child in &children {
                        let child_tree = match self.local_frame_tree(&conn, &child.session_id).await
                        {
                            Ok(tree) => tree,
                            Err(_) => {
                                semantic.unprovable_frame_count += 1;
                                semantic.complete = false;
                                continue;
                            }
                        };
                        let (child_document, child_complete) =
                            match self.semantic_document(&conn, &child.session_id).await {
                                Ok(document) => document,
                                Err(_) => {
                                    semantic.unprovable_frame_count += 1;
                                    semantic.complete = false;
                                    continue;
                                }
                            };
                        match self
                            .collect_semantic_session(
                                &conn,
                                &child.session_id,
                                &child_document,
                                Some(&child_tree),
                                Some(&child.target_id),
                            )
                            .await
                        {
                            Ok(document) => {
                                let mut document = document;
                                document.complete &= child_complete;
                                semantic.extend(document);
                                attached += 1;
                            }
                            Err(_) => {
                                semantic.unprovable_frame_count += 1;
                                semantic.complete = false;
                            }
                        }
                    }
                    let _ = conn
                        .call(
                            Some(&cdp_session),
                            "Target.setAutoAttach",
                            json!({
                                "autoAttach": false,
                                "waitForDebuggerOnStart": false,
                                "flatten": true
                            }),
                        )
                        .await;
                    for child in &children {
                        let _ = conn
                            .call(
                                Some(&cdp_session),
                                "Target.detachFromTarget",
                                json!({ "sessionId": child.session_id }),
                            )
                            .await;
                    }
                    OopifStatus::Attached(attached)
                }
                Err(AttachError::Unsupported) => OopifStatus::Unsupported,
                Err(AttachError::Failed(error)) => {
                    return Err(route_err("Target.setAutoAttach failed", error))
                }
            }
        } else {
            OopifStatus::Unsupported
        };

        if !semantic.nodes.iter().any(|node| {
            matches!(
                node.visibility,
                BrowserVisibility::InViewport
                    | BrowserVisibility::NearViewport
                    | BrowserVisibility::Offscreen
            )
        }) && !tokio::time::timeout(
            std::time::Duration::from_millis(500),
            tab_visibility_proven(&conn, &cdp_session),
        )
        .await
        .unwrap_or(false)
        {
            semantic.not_rendered_count = 1;
            semantic.complete = false;
        }

        let page = semantic.page(
            0,
            DEFAULT_SEMANTIC_NODE_BUDGET,
            query,
            semantic_scope.as_ref(),
        );
        let next_offset = page.next_offset;
        let snapshot_id = self.store.mint_snapshot_id();
        let scope = if scope_ref.is_some() {
            "subtree"
        } else if query.is_some() {
            "query"
        } else {
            "viewport"
        };
        let (outcome, refs) = self.semantic_outcome(
            snapshot_id,
            url.clone(),
            title.clone(),
            page,
            semantic.complete,
            scope,
            oopif,
            0,
        );
        let continuation_token = outcome.continuation.clone();
        self.store
            .update_target(session, target_id, |stored_target| {
                if let Some(stored_tab) = stored_target.tabs.get_mut(tab_id) {
                    stored_tab.url = url.clone();
                    stored_tab.title = title;
                    let mut continuations = HashMap::new();
                    if let (Some(token), Some(offset)) = (continuation_token, next_offset) {
                        continuations.insert(
                            token,
                            SemanticContinuation {
                                offset,
                                query: query.map(str::to_owned),
                                scope: semantic_scope.clone(),
                                oopif_supported: matches!(oopif, OopifStatus::Attached(_)),
                                oopif_frames: oopif.frames(),
                            },
                        );
                    }
                    stored_tab.snapshots.clear();
                    stored_tab.snapshots.insert(
                        snapshot_id,
                        SnapshotRecord {
                            id: snapshot_id,
                            generation: record.generation,
                            url,
                            refs,
                            semantic: Some(semantic),
                            semantic_root_identity,
                            continuations,
                        },
                    );
                }
            });
        Ok(outcome)
    }
}

/// The sessions [`tab_strip_selected_page`] opens: the tab's and, beneath it, its page's. They are always detached
/// from a task of their own, which [`ProbeSessions::detach`] waits for, and which runs to its end even if the bind is
/// dropped meanwhile; a bind dropped before that spawns it on drop.
struct ProbeSessions {
    conn: Arc<CdpConnection>,
    tab: Option<String>,
    page: Option<String>,
}

impl ProbeSessions {
    fn spawn_detach(&mut self) -> Option<tokio::task::JoinHandle<()>> {
        let (Some(tab), page) = (self.tab.take(), self.page.take()) else {
            return None;
        };
        let conn = Arc::clone(&self.conn);
        let runtime = tokio::runtime::Handle::try_current().ok()?;
        Some(runtime.spawn(async move { detach_probe(&conn, tab, page).await }))
    }

    async fn detach(&mut self) {
        if let Some(detaching) = self.spawn_detach() {
            let _ = detaching.await;
        }
    }
}

impl Drop for ProbeSessions {
    fn drop(&mut self) {
        self.spawn_detach();
    }
}

/// Detaches a probe's page session on its tab's session, then the tab's; a failed detach is tried once more.
async fn detach_probe(conn: &CdpConnection, tab: String, page: Option<String>) {
    if let Some(page) = page {
        if !detach_session(conn, Some(&tab), &page).await {
            detach_session(conn, Some(&tab), &page).await;
        }
    }
    if !detach_session(conn, None, &tab).await {
        detach_session(conn, None, &tab).await;
    }
}

/// Detaches `session`, on `on` (the session it was attached beneath) or at the browser; whether the browser said so.
async fn detach_session(conn: &CdpConnection, on: Option<&str>, session: &str) -> bool {
    let params = json!({ "sessionId": session });
    conn.call_with_timeout(on, "Target.detachFromTarget", params, TAB_STRIP_TIMEOUT)
        .await
        .is_ok()
}

/// How long the browser has to answer each step of [`tab_strip_selected_page`].
const TAB_STRIP_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(1);

/// The page of the tab selected in `cdp_window_id`'s tab strip, as the browser says it: the one `tab` target of that
/// window whose `embedderData.tabActive` is true (Chromium exposes it), and the page that tab holds, found by
/// auto-attaching that tab's page without pausing it, then detaching. Nothing runs in a page and no tab is
/// selected; attaching is what a read of that page does too. None when the browser does not say (no tab targets,
/// none marked `tabActive`, or not exactly one selected tab in the window) or when the page is not one of
/// `candidates` in that window.
async fn tab_strip_selected_page(
    conn: &Arc<CdpConnection>,
    candidates: &[CdpWindowCandidate],
    cdp_window_id: Option<i64>,
) -> Option<String> {
    let window_id = cdp_window_id?;
    let call = |session: Option<&str>, method: &'static str, params: Value| {
        let session = session.map(str::to_owned);
        async move {
            conn.call_with_timeout(session.as_deref(), method, params, TAB_STRIP_TIMEOUT)
                .await
                .ok()
        }
    };
    let tabs = call(
        None,
        "Target.getTargets",
        json!({ "filter": [{ "type": "tab" }] }),
    )
    .await?;
    // Each window's selected tab, asked for its window at once.
    let asked = tabs
        .get("targetInfos")?
        .as_array()?
        .iter()
        .filter(|tab| {
            tab["type"].as_str() == Some("tab")
                && tab
                    .pointer("/embedderData/tabActive")
                    .and_then(Value::as_bool)
                    == Some(true)
        })
        .filter_map(|tab| tab["targetId"].as_str())
        .map(|id| async move {
            let window = call(
                None,
                "Browser.getWindowForTarget",
                json!({ "targetId": id }),
            )
            .await;
            (window.and_then(|w| w.get("windowId").and_then(Value::as_i64)) == Some(window_id))
                .then(|| id.to_owned())
        });
    let selected = futures_util::future::join_all(asked)
        .await
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();
    let [tab] = selected.as_slice() else {
        return None;
    };

    let mut events = conn.subscribe();
    let attached = call(
        None,
        "Target.attachToTarget",
        json!({ "targetId": tab, "flatten": true }),
    )
    .await?;
    let tab_session = attached
        .get("sessionId")
        .and_then(Value::as_str)?
        .to_owned();
    // Detached however this ends: at once below, or, if the bind is dropped first, from a task of its own.
    let mut probe = ProbeSessions {
        conn: Arc::clone(conn),
        tab: Some(tab_session.clone()),
        page: None,
    };
    let page = async {
        call(
            Some(&tab_session),
            "Target.setAutoAttach",
            json!({ "autoAttach": true, "waitForDebuggerOnStart": false, "flatten": true }),
        )
        .await?;
        let deadline = tokio::time::Instant::now() + TAB_STRIP_TIMEOUT;
        loop {
            let event = tokio::time::timeout_at(deadline, events.recv())
                .await
                .ok()??;
            if event.method != "Target.attachedToTarget"
                || event.session_id.as_deref() != Some(tab_session.as_str())
            {
                continue;
            }
            let info = event.params.get("targetInfo")?;
            let page_session = event
                .params
                .get("sessionId")
                .and_then(Value::as_str)
                .map(str::to_owned);
            // The tab's primary page: a prerender it holds is attached too, as a page with a subtype.
            if info["type"].as_str() != Some("page") || info.get("subtype").is_some() {
                if let Some(other) = page_session {
                    call(
                        Some(&tab_session),
                        "Target.detachFromTarget",
                        json!({ "sessionId": other }),
                    )
                    .await;
                }
                continue;
            }
            probe.page.clone_from(&page_session);
            break Some(info["targetId"].as_str()?.to_owned());
        }
    }
    .await;
    probe.detach().await;
    let page = page?;
    candidates
        .iter()
        .any(|c| c.cdp_window_id == Some(window_id) && c.cdp_target_id == page)
        .then_some(page)
}

async fn tab_visibility_proven(conn: &CdpConnection, cdp_session: &str) -> bool {
    conn.call(
        Some(cdp_session),
        "Runtime.evaluate",
        json!({
            "expression": "document.visibilityState === 'visible'",
            "returnByValue": true,
            "awaitPromise": false,
        }),
    )
    .await
    .ok()
    .and_then(|result| result.pointer("/result/value").and_then(Value::as_bool))
    .unwrap_or(false)
}

/// Attribute names that make an element interactive-enough to ref.
const INTERACTIVE_ATTRS: &[&str] = &["onclick", "role", "contenteditable", "tabindex", "href"];
/// Element names always considered interactive.
const INTERACTIVE_TAGS: &[&str] = &[
    "a", "button", "input", "select", "textarea", "option", "summary", "label",
];
/// Attributes surfaced into the human-readable ref label.
const LABEL_ATTRS: &[&str] = &[
    "aria-label",
    "placeholder",
    "name",
    "id",
    "type",
    "value",
    "href",
    "role",
];

/// One interactive element found by the composed DOM walk, before
/// frame identity has been resolved against the frame tree.
struct CollectedNode {
    backend_node_id: i64,
    node_name: String,
    label: Option<String>,
    /// Frame id of the containing frame when known (from the iframe
    /// element's / document's `frameId`).
    frame_id: Option<String>,
    /// Whether the node lives in the session's root frame (as opposed
    /// to a descended same-process `contentDocument`).
    in_root_frame: bool,
}

/// Walk a pierced `DOM.getDocument` node tree collecting interactive
/// elements in document order. Composition rules:
/// - `shadowRoots` are descended (composed into their host's frame),
///   except user-agent shadow roots (internal control chrome).
/// - Same-process iframes are descended via `contentDocument`, tagged
///   with the child frame's id.
/// - OOPIF placeholders (iframe elements without a `contentDocument`)
///   are NOT descended here — they are reached only through
///   capability-tested child sessions.
fn collect_interactive(
    node: &Value,
    frame_id: Option<&str>,
    in_root_frame: bool,
    out: &mut Vec<CollectedNode>,
) {
    let node_type = node.get("nodeType").and_then(Value::as_i64).unwrap_or(0);
    if node_type == 1 {
        let name = node
            .get("nodeName")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase();
        let attrs: Vec<String> = node
            .get("attributes")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(Value::as_str)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let attr = |key: &str| -> Option<&str> {
            attrs
                .chunks_exact(2)
                .find(|kv| kv[0].eq_ignore_ascii_case(key))
                .map(|kv| kv[1].as_str())
        };
        let closed_select = name == "select"
            && attr("multiple").is_none()
            && attr("size").and_then(|size| size.trim().parse::<u32>().ok()) <= Some(1);
        let interactive = INTERACTIVE_TAGS.contains(&name.as_str())
            || INTERACTIVE_ATTRS.iter().any(|a| attr(a).is_some());
        if interactive {
            if let Some(backend) = node.get("backendNodeId").and_then(Value::as_i64) {
                let label = LABEL_ATTRS
                    .iter()
                    .filter_map(|k| attr(k).map(|v| format!("{k}={v}")))
                    .collect::<Vec<_>>()
                    .join(" ");
                out.push(CollectedNode {
                    backend_node_id: backend,
                    node_name: name,
                    label: (!label.is_empty()).then_some(label),
                    frame_id: frame_id.map(str::to_owned),
                    in_root_frame,
                });
            }
        }
        if closed_select {
            return;
        }
    }
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            collect_interactive(child, frame_id, in_root_frame, out);
        }
    }
    if let Some(shadow_roots) = node.get("shadowRoots").and_then(Value::as_array) {
        for shadow_root in shadow_roots {
            if shadow_root.get("shadowRootType").and_then(Value::as_str) == Some("user-agent") {
                continue;
            }
            collect_interactive(shadow_root, frame_id, in_root_frame, out);
        }
    }
    if let Some(content_document) = node.get("contentDocument") {
        // Same-process iframe. The child frame id lives on the iframe
        // element (and again on the content document); without it the
        // frame's identity is unprovable and its refs get omitted.
        let child_frame_id = node
            .get("frameId")
            .or_else(|| content_document.get("frameId"))
            .and_then(Value::as_str);
        collect_interactive(content_document, child_frame_id, false, out);
    }
}

/// The page title as the browser reports it now (`Target.getTargetInfo`),
/// or `fallback` (the title recorded at bind time) when it cannot say.
async fn live_title(conn: &Arc<CdpConnection>, cdp_target_id: &str, fallback: &str) -> String {
    match conn
        .call(
            None,
            "Target.getTargetInfo",
            json!({ "targetId": cdp_target_id }),
        )
        .await
    {
        Ok(info) => info
            .pointer("/targetInfo/title")
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| fallback.to_owned()),
        Err(_) => fallback.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dom_coverage_scan_collects_at_the_budget_and_stops_past_it() {
        let truncated = |backend_node_id: i64| {
            json!({
                "nodeType": 1,
                "backendNodeId": backend_node_id,
                "childNodeCount": 1,
                "children": [],
            })
        };
        let siblings = json!([truncated(101), truncated(102), truncated(103)]);
        let mut scan = DomCoverageScan {
            visited_nodes: MAX_SEMANTIC_DOM_SCAN_NODES - 1,
            ..DomCoverageScan::default()
        };

        scan_dom_coverage(&siblings, &mut scan);

        assert_eq!(scan.truncated, vec![101]);
        assert_eq!(scan.visited_nodes, MAX_SEMANTIC_DOM_SCAN_NODES + 1);
        assert!(scan.budget_exhausted());
    }

    /// A platform whose remote-debugging cleanup blocks the calling thread
    /// for `delay` and then fails, as a stuck browser UI would.
    struct SlowCleanupPlatform {
        delay: std::time::Duration,
        started: std::sync::atomic::AtomicBool,
    }

    #[async_trait::async_trait]
    impl BrowserPlatform for SlowCleanupPlatform {
        fn cleanup_existing_profile_setup(
            &self,
            _request: super::super::platform::ExistingProfileSetupRequest,
        ) -> Result<bool, BrowserRefusal> {
            self.started
                .store(true, std::sync::atomic::Ordering::SeqCst);
            std::thread::sleep(self.delay);
            Err(BrowserRefusal::new(
                BrowserRefusalCode::BrowserRequiresSetup,
                "cleanup failed",
            ))
        }

        async fn classify_browser(&self, _: i64) -> Result<BrowserClassification, BrowserRefusal> {
            unreachable!()
        }
        async fn native_window(&self, _: i64, _: u64) -> Result<NativeWindowInfo, BrowserRefusal> {
            unreachable!()
        }
        async fn is_only_exact_native_window(
            &self,
            _: i64,
            _: u64,
        ) -> Result<Option<bool>, BrowserRefusal> {
            unreachable!()
        }
        async fn discover_owned_endpoint(
            &self,
            _: i64,
        ) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
            unreachable!()
        }
        async fn process_fingerprint(
            &self,
            _: i64,
        ) -> Result<crate::browser::types::ProcessFingerprint, BrowserRefusal> {
            unreachable!()
        }
        async fn prepare_endpoint(
            &self,
            _: crate::browser::platform::PrepareRequest,
        ) -> Result<crate::browser::platform::PrepareOutcome, BrowserRefusal> {
            unreachable!()
        }
    }

    fn engine_with_owed_cleanup(
        delay: std::time::Duration,
    ) -> (Arc<BrowserEngine>, Arc<SlowCleanupPlatform>) {
        let platform = Arc::new(SlowCleanupPlatform {
            delay,
            started: Default::default(),
        });
        let engine = BrowserEngine::new(platform.clone());
        let grant = engine.existing_profile_grants.mint(
            "s",
            None,
            42,
            9,
            crate::browser::types::ProcessFingerprint {
                pid: 42,
                start_time: Some(7),
                executable: Some("chrome".to_owned()),
            },
            "chromium".to_owned(),
            crate::browser::types::BrowserProduct::GoogleChrome,
            "ws://127.0.0.1:1/devtools/browser/x".to_owned(),
            true,
            None,
        );
        assert!(grant.setup_cleanup().is_some());
        (engine, platform)
    }

    #[test]
    fn semantic_outcome_counts_selected_nodes_not_emitted_refs() {
        use super::super::semantic::{compose_accessibility_tree, LayoutIndex, Viewport};
        use crate::browser::store::FrameRef;

        let engine = BrowserEngine::new(Arc::new(SlowCleanupPlatform {
            delay: std::time::Duration::ZERO,
            started: Default::default(),
        }));
        let document = compose_accessibility_tree(
            &serde_json::json!({"nodes": [
                {"nodeId": "1", "role": {"value": "group"},
                 "name": {"value": "Container"}, "backendDOMNodeId": 101,
                 "childIds": ["2"]},
                {"nodeId": "2", "parentId": "1", "role": {"value": "button"},
                 "name": {"value": "Unreferenced"}}
            ]}),
            &Default::default(),
            &LayoutIndex::default(),
            &Viewport::default(),
            FrameRef::main_unproven(),
        );
        let outcome = |page| {
            engine
                .semantic_outcome(
                    1,
                    String::new(),
                    String::new(),
                    page,
                    true,
                    "page",
                    OopifStatus::Unsupported,
                    0,
                )
                .0
        };

        let matched = outcome(document.page(0, 300, Some("Unreferenced"), None));
        assert_eq!(matched.selected_nodes, 1);
        assert!(matched.refs.is_empty() && matched.content_refs.is_empty());
        assert_eq!(
            matched.outline,
            "- group \"Container\"\n  - button \"Unreferenced\""
        );

        let past_end = outcome(document.page(2, 300, None, None));
        assert_eq!(past_end.selected_nodes, 0);
        assert_eq!(past_end.total_nodes, 2);
        assert!(past_end.complete);
    }

    /// How long a 10 ms timer task takes to fire while a grant's cleanup
    /// blocks its thread for 1.5 s.
    async fn timer_latency_during_cleanup() -> std::time::Duration {
        let (engine, platform) = engine_with_owed_cleanup(std::time::Duration::from_millis(1500));
        let revoke = tokio::spawn({
            let engine = engine.clone();
            async move { engine.revoke_existing_profile_grant("s", None, 42).await }
        });
        while !platform.started.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        let started = std::time::Instant::now();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        let latency = started.elapsed();
        revoke.await.unwrap();
        // A failed cleanup stays owed to the session end.
        assert_eq!(
            engine
                .existing_profile_grants
                .end_session("s")
                .owed_cleanups
                .len(),
            1
        );
        latency
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 1)]
    async fn ended_grant_cleanup_keeps_a_multi_thread_runtime_running() {
        assert!(timer_latency_during_cleanup().await < std::time::Duration::from_millis(1000));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn ended_grant_cleanup_keeps_a_current_thread_runtime_running() {
        assert!(timer_latency_during_cleanup().await < std::time::Duration::from_millis(1000));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn a_cancelled_release_still_owes_a_failed_cleanup() {
        let (engine, platform) = engine_with_owed_cleanup(std::time::Duration::from_millis(300));
        let revoke = tokio::spawn({
            let engine = engine.clone();
            async move { engine.revoke_existing_profile_grant("s", None, 42).await }
        });
        while !platform.started.load(std::sync::atomic::Ordering::SeqCst) {
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
        revoke.abort();
        let _ = revoke.await;
        tokio::time::sleep(std::time::Duration::from_millis(600)).await;
        assert_eq!(
            engine
                .existing_profile_grants
                .end_session("s")
                .owed_cleanups
                .len(),
            1
        );
    }

    #[test]
    fn reply_depth_refusals_take_the_bounded_dom_fallback() {
        for message in [
            // Verbatim from Chrome 156 for a page about 150 elements deep.
            "CDP DOM.getDocument failed (-32000): Failed to convert response to JSON: \
             CBOR: stack limit exceeded at position 20082",
            "CDP DOM.getDocument reply could not be decoded: it nests 600 levels deep, \
             above the 512-level limit",
        ] {
            let error = anyhow::anyhow!(message);
            assert!(is_semantic_document_fallback_error(&error), "{message}");
            assert!(!is_semantic_document_timeout_error(&error), "{message}");
        }
    }

    #[test]
    fn endpoint_access_policy_requires_grants_for_standalone_consumers() {
        assert_eq!(
            endpoint_access_class(true, false, BrowserProcessRole::StandaloneConsumer).unwrap(),
            EndpointAccessClass::ExistingProfileApproved
        );
        assert_eq!(
            endpoint_access_class(false, true, BrowserProcessRole::StandaloneConsumer).unwrap(),
            EndpointAccessClass::DriverOwned
        );
        assert_eq!(
            endpoint_access_class(false, false, BrowserProcessRole::EmbeddedApplication).unwrap(),
            EndpointAccessClass::EmbeddedApplication
        );

        let consumer = endpoint_access_class(false, false, BrowserProcessRole::StandaloneConsumer)
            .unwrap_err();
        assert_eq!(consumer.code, BrowserRefusalCode::BrowserConsentRequired);
        assert_eq!(
            consumer.detail.unwrap()["reason"],
            "consumer_profile_endpoint_requires_grant"
        );
        assert_eq!(
            endpoint_access_class(false, false, BrowserProcessRole::Helper)
                .unwrap_err()
                .code,
            BrowserRefusalCode::BrowserWrongTargetRefused
        );
        assert_eq!(
            endpoint_access_class(false, false, BrowserProcessRole::Unknown)
                .unwrap_err()
                .code,
            BrowserRefusalCode::BrowserRouteUnavailable
        );
    }

    #[test]
    fn viewport_point_maps_below_browser_chrome_in_live_native_bounds() {
        let point = viewport_point_to_screen(
            Rect::new(100.0, 50.0, 1000.0, 800.0),
            &json!({
                "cssVisualViewport": {
                    "clientWidth": 980.0,
                    "clientHeight": 700.0
                }
            }),
            240.0,
            120.0,
        );
        assert_eq!(point, Some((350.0, 270.0)));
    }

    #[test]
    fn viewport_point_refuses_untrustworthy_or_out_of_view_geometry() {
        let native = Rect::new(0.0, 0.0, 800.0, 600.0);
        assert_eq!(
            viewport_point_to_screen(
                native,
                &json!({"cssVisualViewport":{"clientWidth":900.0,"clientHeight":600.0}}),
                10.0,
                10.0,
            ),
            None
        );
        assert_eq!(
            viewport_point_to_screen(
                native,
                &json!({"cssVisualViewport":{"clientWidth":800.0,"clientHeight":500.0}}),
                801.0,
                10.0,
            ),
            None
        );
    }

    fn fixture_doc() -> Value {
        json!({
            "nodeType": 9,
            "nodeName": "#document",
            "frameId": "F_MAIN",
            "children": [{
                "nodeType": 1,
                "nodeName": "HTML",
                "backendNodeId": 1,
                "children": [
                    {
                        "nodeType": 1,
                        "nodeName": "BUTTON",
                        "backendNodeId": 10,
                        "attributes": ["aria-label", "Submit"],
                    },
                    {
                        "nodeType": 1,
                        "nodeName": "DIV",
                        "backendNodeId": 11,
                        "shadowRoots": [{
                            "nodeType": 11,
                            "nodeName": "#document-fragment",
                            "shadowRootType": "open",
                            "backendNodeId": 12,
                            "children": [{
                                "nodeType": 1,
                                "nodeName": "BUTTON",
                                "backendNodeId": 20,
                                "attributes": ["aria-label", "Shadow Go"],
                            }]
                        }]
                    },
                    {
                        "nodeType": 1,
                        "nodeName": "INPUT",
                        "backendNodeId": 21,
                        "attributes": ["type", "text"],
                        "shadowRoots": [{
                            "nodeType": 11,
                            "nodeName": "#document-fragment",
                            "shadowRootType": "user-agent",
                            "backendNodeId": 23,
                            "children": [{
                                "nodeType": 1,
                                "nodeName": "DIV",
                                "backendNodeId": 22,
                                "attributes": ["role", "button"],
                            }]
                        }]
                    },
                    {
                        "nodeType": 1,
                        "nodeName": "SPAN",
                        "backendNodeId": 24,
                    },
                    {
                        "nodeType": 1,
                        "nodeName": "IFRAME",
                        "backendNodeId": 13,
                        "frameId": "F_IFRAME",
                        "contentDocument": {
                            "nodeType": 9,
                            "nodeName": "#document",
                            "frameId": "F_IFRAME",
                            "children": [{
                                "nodeType": 1,
                                "nodeName": "BUTTON",
                                "backendNodeId": 30,
                                "attributes": ["id", "inner-btn"],
                            }]
                        }
                    },
                    {
                        "nodeType": 1,
                        "nodeName": "IFRAME",
                        "backendNodeId": 14,
                        "frameId": "F_OOPIF",
                    }
                ]
            }]
        })
    }

    #[test]
    fn collector_composes_shadow_dom_and_same_process_iframes() {
        let doc = fixture_doc();
        let mut out = Vec::new();
        collect_interactive(&doc, Some("F_MAIN"), true, &mut out);
        let backends: Vec<i64> = out.iter().map(|e| e.backend_node_id).collect();
        assert_eq!(
            backends,
            vec![10, 20, 21, 30],
            "main button + open-shadow button + input + same-process iframe button; \
             no span, no user-agent shadow content, no OOPIF placeholder descent"
        );
        assert_eq!(out[0].label.as_deref(), Some("aria-label=Submit"));

        let shadow = out.iter().find(|e| e.backend_node_id == 20).unwrap();
        assert!(
            shadow.in_root_frame,
            "shadow DOM composes into its host frame"
        );
        assert_eq!(shadow.frame_id.as_deref(), Some("F_MAIN"));

        let inner = out.iter().find(|e| e.backend_node_id == 30).unwrap();
        assert!(!inner.in_root_frame);
        assert_eq!(inner.frame_id.as_deref(), Some("F_IFRAME"));
    }

    #[test]
    fn collector_refs_a_closed_select_without_its_options() {
        let option = |backend: i64| {
            json!({"nodeType": 1, "nodeName": "OPTION", "backendNodeId": backend,
                   "attributes": ["value", format!("c{backend}")]})
        };
        let doc = json!({
            "nodeType": 9,
            "nodeName": "#document",
            "frameId": "F_MAIN",
            "children": [
                {"nodeType": 1, "nodeName": "SELECT", "backendNodeId": 1,
                 "attributes": ["name", "country"],
                 "children": (100..250).map(option).collect::<Vec<_>>()},
                {"nodeType": 1, "nodeName": "SELECT", "backendNodeId": 2,
                 "attributes": ["name", "tags", "multiple", ""],
                 "children": [option(300), option(301)]},
                {"nodeType": 1, "nodeName": "SELECT", "backendNodeId": 3,
                 "attributes": ["name", "list", "size", "4"],
                 "children": [option(400)]},
                {"nodeType": 1, "nodeName": "BUTTON", "backendNodeId": 4,
                 "attributes": ["type", "submit"]}
            ]
        });
        let mut out = Vec::new();
        collect_interactive(&doc, Some("F_MAIN"), true, &mut out);
        let backends: Vec<i64> = out.iter().map(|e| e.backend_node_id).collect();
        assert_eq!(backends, vec![1, 2, 300, 301, 3, 400, 4]);
    }

    #[test]
    fn parse_frame_tree_maps_frames_and_omits_malformed_children() {
        let tree = parse_frame_tree(&json!({
            "frameTree": {
                "frame": { "id": "F_MAIN", "loaderId": "L1", "url": "https://a.test/" },
                "childFrames": [
                    { "frame": { "id": "F_CHILD", "loaderId": "L2" } },
                    { "frame": { "id": "F_NO_LOADER" } }
                ]
            }
        }))
        .expect("valid tree");
        assert!(tree.proves(&FrameIdentity {
            frame_id: "F_MAIN".into(),
            loader_id: "L1".into()
        }));
        assert!(tree.proves(&FrameIdentity {
            frame_id: "F_CHILD".into(),
            loader_id: "L2".into()
        }));
        assert!(!tree.proves(&FrameIdentity {
            frame_id: "F_CHILD".into(),
            loader_id: "L9".into()
        }));
        assert!(
            tree.identity_of("F_NO_LOADER").is_none(),
            "a frame without a loader id is unprovable and omitted"
        );
        assert_eq!(tree.main_identity().frame_id, "F_MAIN");

        assert!(
            parse_frame_tree(&json!({ "frameTree": { "frame": { "id": "x" } } })).is_none(),
            "a root without a loader id fails the parse"
        );
        assert!(parse_frame_tree(&json!({})).is_none());
    }

    #[cfg(feature = "yaml")]
    #[test]
    fn live_browser_origin_decision_refuses_redirect_outside_manifest_scope() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("session-policy.yaml");
        std::fs::write(
            &path,
            r#"
version: 1
mode: bounded
expires_after: 1h
idle_timeout: 10m
resources:
  browser:
    origins: [https://app.example.com]
allow:
  tools: [browser_navigate, browser_click]
"#,
        )
        .unwrap();
        let manifest = crate::session_manifest::load_manifest(&path).unwrap();

        authorize_live_browser_origin(Some(&manifest), "https://app.example.com/work").unwrap();
        let refusal =
            authorize_live_browser_origin(Some(&manifest), "https://attacker.example/redirected")
                .unwrap_err();
        assert_eq!(refusal.code, BrowserRefusalCode::BrowserOriginOutsideScope);
        assert!(authorize_live_browser_origin(None, "https://app.example.com").is_err());
    }
}
