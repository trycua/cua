// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Preparation, binding and tab commands against a deterministic CDP endpoint.

use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex as StdMutex,
};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::protocol::ToolResult;
use crate::tool::Tool;

use super::engine::BrowserEngine;
use super::mock_cdp::{MockCdpServer, MockEvent, MockHandler, MockReply};
use super::platform::{
    BrowserConsentOutcome, BrowserConsentRequest, BrowserForegroundWatch, BrowserPlatform,
    ExistingProfileSetupOutcome, ExistingProfileSetupRequest, PrepareAction, PrepareOutcome,
    PrepareRequest,
};
use super::refusal::BrowserRefusal;
use super::tools::{
    browser_protected_resource_scope, BrowserCdpTool, BrowserPrepareTool, GetBrowserStateTool,
};
use super::types::{
    BrowserClassification, BrowserEngineFamily, BrowserProcessRole, BrowserProduct,
    EndpointOwnershipMethod, EndpointOwnershipProof, EndpointTransport, NativeOwnershipMethod,
    NativeOwnershipProof, NativeTitleShape, NativeWindowInfo, OwnedEndpoint, ProcessFingerprint,
    Rect,
};

// ── Scripted Chromium fixture ────────────────────────────────────────────────

#[derive(Debug, Default)]
struct BoundsPause {
    requested: tokio::sync::Notify,
    release: Arc<tokio::sync::Notify>,
}

#[derive(Debug, Default)]
pub(super) struct FixtureState {
    pub(super) endpoint_responses:
        std::collections::VecDeque<Result<Option<OwnedEndpoint>, BrowserRefusal>>,
    pub(super) endpoint_discovery_count: usize,
    emit_rogue_attach: bool,
    pdf_viewer: bool,
    main_url: String,
    tab_sessions: u64,
    oopif_sessions: u64,
    page_sessions: Vec<String>,
    /// Extra page targets Chromium reports but cannot map to any browser
    /// window (`Browser.getWindowForTarget` → `-32000 Browser window not
    /// found`): an extension side panel, an offscreen document.
    windowless_targets: Vec<Value>,
    /// Extra page targets living in the bound window, after T1 in the
    /// browser's `Target.getTargets` order.
    sibling_tabs: Vec<Value>,
    native_peers: Option<Vec<NativeWindowInfo>>,
    /// Fail the read-only prepare probe without closing the WebSocket.
    fail_get_targets: bool,
    silent_get_targets: bool,
    probe_reply_ready: Option<Arc<tokio::sync::Notify>>,
    /// Drop the primary tab target T1 from `Target.getTargets`.
    omit_primary_target: bool,
    /// Make `Browser.getWindowForTarget` for T1 answer this CDP error.
    primary_window_error: Option<(i64, String)>,
    /// Return plausible inline bounds but a malformed explicit bounds reply.
    malformed_bounds_window: Option<i64>,
    pause_primary_bounds: Option<Arc<BoundsPause>>,
    /// A page-owned JavaScript dialog is open in T1: `Page.enable` on a tab
    /// session announces it, and the renderer answers nothing else.
    dialog_open: bool,
    /// Every incoming CDP call: (sessionId, method, params).
    calls: Vec<(Option<String>, String, Value)>,
}

type SharedState = Arc<StdMutex<FixtureState>>;

fn fixture_handler(state: SharedState) -> MockHandler {
    Arc::new(move |call| {
        let mut st = state.lock().unwrap();
        st.calls.push((
            call.session_id.clone(),
            call.method.clone(),
            call.params.clone(),
        ));
        let sess = call.session_id.clone().unwrap_or_default();
        let is_tab = sess.starts_with("tab-sess-");
        let is_oopif = sess.starts_with("oopif-sess-");

        match call.method.as_str() {
            "Target.getTargets" => {
                if st.silent_get_targets {
                    return MockReply::hang();
                }
                if st.fail_get_targets {
                    let reply = MockReply::method_not_found("Target.getTargets");
                    return match &st.probe_reply_ready {
                        Some(ready) => reply.after_notification(ready.clone()),
                        None => reply,
                    };
                }
                let mut infos: Vec<Value> = Vec::new();
                if !st.omit_primary_target {
                    infos.push(json!({
                        "targetId": "T1",
                        "type": "page",
                        "title": "Fixture",
                        "url": "https://fixture.test/",
                        "attached": false,
                    }));
                }
                infos.extend(st.sibling_tabs.iter().cloned());
                infos.extend(st.windowless_targets.iter().cloned());
                MockReply::ok(json!({ "targetInfos": infos }))
            }
            "Target.getTargetInfo" => MockReply::ok(json!({
                "targetInfo": {
                    "targetId": "T1",
                    "type": "page",
                    "title": "Fixture after navigation",
                    "url": "https://fixture.test/",
                    "attached": true,
                }
            })),
            "Browser.getWindowForTarget" => {
                let target_id = call.params["targetId"].as_str().unwrap_or("");
                let windowless = st
                    .windowless_targets
                    .iter()
                    .any(|t| t["targetId"].as_str() == Some(target_id));
                if windowless {
                    MockReply::err(-32000, "Browser window not found")
                } else if let Some((code, message)) = st.primary_window_error.clone() {
                    MockReply::err(code, &message)
                } else {
                    let window_id = st
                        .sibling_tabs
                        .iter()
                        .find(|tab| tab["targetId"].as_str() == Some(target_id))
                        .and_then(|tab| tab["windowId"].as_i64())
                        .unwrap_or(11);
                    if st.malformed_bounds_window == Some(window_id) {
                        return MockReply::ok(json!({
                            "windowId": window_id,
                            "bounds": { "left": 0, "top": 0, "width": 800, "height": 600 }
                        }));
                    }
                    MockReply::ok(json!({ "windowId": window_id }))
                }
            }
            "Browser.getWindowBounds"
                if st.malformed_bounds_window.is_some()
                    && call.params["windowId"].as_i64() == st.malformed_bounds_window =>
            {
                MockReply::ok(
                    json!({ "bounds": { "left": 0, "top": 0, "width": 800, "height": "600" } }),
                )
            }
            "Browser.getWindowBounds" => {
                let reply = MockReply::ok(json!({
                    "bounds": { "left": 0.0, "top": 0.0, "width": 800.0, "height": 600.0 }
                }));
                if call.params["windowId"] == 11 {
                    if let Some(pause) = st.pause_primary_bounds.take() {
                        pause.requested.notify_one();
                        return reply.after_notification(pause.release.clone());
                    }
                }
                reply
            }
            "Target.attachToTarget" => {
                st.tab_sessions += 1;
                MockReply::ok(json!({ "sessionId": format!("tab-sess-{}", st.tab_sessions) }))
            }
            "Page.enable" if is_tab => {
                st.page_sessions.push(sess.clone());
                let mut reply = MockReply::ok(json!({}));
                if st.dialog_open {
                    reply = reply.with_events(vec![MockEvent {
                        method: "Page.javascriptDialogOpening".into(),
                        params: json!({ "type": "alert", "message": "hi", "url": st.main_url }),
                        session_id: Some(sess.clone()),
                    }]);
                }
                reply
            }
            "Page.getFrameTree" if is_tab && st.dialog_open => MockReply::err(
                -32000,
                "the renderer is blocked by a dialog and never answers",
            ),
            "Page.getFrameTree" if is_tab => MockReply::ok(json!({
                "frameTree": {
                    "frame": {
                        "id": "F_MAIN",
                        "loaderId": "L_MAIN",
                        "mimeType": if st.pdf_viewer { "application/pdf" } else { "text/html" },
                        "url": if st.main_url.is_empty() {"https://fixture.test/"} else { &st.main_url },
                    }
                }
            })),
            "Accessibility.getFullAXTree" if is_tab && st.pdf_viewer => {
                MockReply::ok(json!({"nodes":[{"role":{"value":"Iframe"}}]}))
            }
            "Accessibility.getFullAXTree" if is_oopif => MockReply::ok(json!({"nodes": [
                {"nodeId": "oopif-root", "ignored": false,
                 "role": {"value": "RootWebArea"}, "childIds": ["oopif-input"]},
                {"nodeId": "oopif-input", "parentId": "oopif-root", "ignored": false,
                 "backendDOMNodeId": 100, "role": {"value": "textbox"},
                 "name": {"value": "Embedded input"},
                 "properties": [{"name": "editable", "value": {"value": "plaintext"}}],
                 "childIds": []}
            ]})),
            "Runtime.evaluate" if call.params["expression"] == "location.replace('/next')" => {
                let session_id = st.page_sessions.last().cloned();
                MockReply::err(-32000, "Inspected target navigated or closed").with_events(vec![
                    MockEvent {
                        method: "Page.frameNavigated".into(),
                        session_id: session_id.clone(),
                        params: json!({"frame":{"id":"F_MAIN","loaderId":"L_NEXT"}}),
                    },
                    MockEvent {
                        method: "Page.lifecycleEvent".into(),
                        session_id,
                        params: json!({"frameId":"F_MAIN","loaderId":"L_NEXT","name":"DOMContentLoaded"}),
                    },
                ])
            }
            "Runtime.evaluate"
                if call.params["expression"]
                    == "throw Error('Execution context was destroyed')" =>
            {
                MockReply::ok(
                    json!({"exceptionDetails":{"exception":{"description":"Error: Execution context was destroyed"}}}),
                )
            }
            "Runtime.evaluate"
                if call.params["expression"] == "document.visibilityState === 'visible'" =>
            {
                MockReply::ok(json!({
                    "result": {
                        "type": "boolean",
                        "value": true
                    }
                }))
            }
            "Input.insertText"
            | "Runtime.enable"
            | "Target.setDiscoverTargets"
            | "Page.setLifecycleEventsEnabled" => MockReply::ok(json!({})),
            "Page.navigate" if is_tab => MockReply::ok(json!({
                "frameId": "F_MAIN",
                "loaderId": "L_MAIN_NAVIGATED",
            })),
            "Target.setAutoAttach" if is_tab => {
                if call.params["autoAttach"].as_bool() == Some(false) {
                    return MockReply::ok(json!({}));
                }
                let mut events = Vec::new();
                if st.pdf_viewer {
                    st.oopif_sessions += 1;
                    events.push(MockEvent {
                        method: "Target.attachedToTarget".into(),
                        session_id: Some(sess.clone()),
                        params: json!({
                            "sessionId": format!("oopif-sess-{}", st.oopif_sessions),
                            "targetInfo": {
                                "targetId": "T_OOPIF",
                                "type": "iframe",
                                "url": if st.pdf_viewer {"chrome-extension://pdf/index.html"} else {"https://ads.example/frame"},
                                "attached": true,
                            },
                            "waitingForDebugger": false,
                        }),
                    });
                }
                if st.emit_rogue_attach {
                    // A child announced on a session we never proved.
                    events.push(MockEvent {
                        method: "Target.attachedToTarget".into(),
                        session_id: Some("unproven-sess".into()),
                        params: json!({
                            "sessionId": "rogue-sess",
                            "targetInfo": {
                                "targetId": "T_ROGUE",
                                "type": "iframe",
                                "url": "https://evil.example/",
                                "attached": true,
                            },
                            "waitingForDebugger": false,
                        }),
                    });
                    // A popup page target beneath the tab — wrong type.
                    events.push(MockEvent {
                        method: "Target.attachedToTarget".into(),
                        session_id: Some(sess.clone()),
                        params: json!({
                            "sessionId": "popup-sess",
                            "targetInfo": {
                                "targetId": "T_POPUP",
                                "type": "page",
                                "url": "https://fixture.test/popup",
                                "attached": true,
                            },
                            "waitingForDebugger": false,
                        }),
                    });
                }
                MockReply::ok(json!({})).with_events(events)
            }
            "Page.handleJavaScriptDialog" if is_tab => {
                st.dialog_open = false;
                MockReply::ok(json!({})).with_events(vec![MockEvent {
                    method: "Page.javascriptDialogClosed".into(),
                    session_id: Some(sess.clone()),
                    params: json!({ "result": call.params["accept"], "userInput": "" }),
                }])
            }
            other => MockReply::method_not_found(other),
        }
    })
}

/// Platform adapter pointing at the fixture endpoint: pid 1 is a
/// Chromium browser owning native window 7 at (0,0,800,600).
struct FixturePlatform {
    endpoint_state: Option<SharedState>,
    ws_url: String,
    trusted_input_limited: bool,
    managed_endpoint_visible: bool,
    process_role: BrowserProcessRole,
    managed_discovery_invoked: Arc<AtomicBool>,
    existing_endpoint_visible: Arc<AtomicBool>,
    setup_invoked: Arc<AtomicBool>,
    setup_aborted: Arc<AtomicBool>,
    stall_consent: bool,
    focus: Arc<FixtureFocus>,
}

/// Foreground model for existing-profile attachment: whether attaching
/// brings the browser forward on this "platform", which pid is in front,
/// and which restores core asked for.
#[derive(Default)]
struct FixtureFocus {
    product: Option<BrowserProduct>,
    endpoint_ready: bool,
    accept_consent: bool,
    consent_response_ready: Option<Arc<tokio::sync::Notify>>,
    consent_attempts: StdMutex<Vec<u8>>,
    attach_activates_browser: bool,
    frontmost: StdMutex<Option<i64>>,
    restores: StdMutex<Vec<(i64, i64)>>,
    /// The browser window is on another Space than the user's: the platform
    /// can guard a background attach.
    browser_off_space: bool,
    guards: StdMutex<Vec<(i64, u64)>>,
    /// Re-proofs of the approved endpoint that still find it. After them it
    /// is gone, owned by `reproof_owner` when set, or refused by the platform
    /// as owner-mismatched when `reproof_refuses`. `None` always finds it.
    reproofs_left: StdMutex<Option<usize>>,
    reproof_owner: Option<i64>,
    reproof_refuses: bool,
    /// A live background guard puts the user's app straight back when the
    /// browser brings itself forward, and records that it did.
    guard_live: Arc<AtomicBool>,
    guard_saw_activation: Arc<AtomicBool>,
    /// A live foreground watch, and whether it saw the browser come forward.
    watch_live: Arc<AtomicBool>,
    watch_saw_activation: Arc<AtomicBool>,
    /// The platform's activation notice reaches the watch only after the
    /// attach returned.
    activation_notice_late: bool,
    /// The user switches to this app after the browser came forward, before
    /// the attach returns.
    user_switches_to: Option<i64>,
    /// The user switches to this app while the attach is pending, before the
    /// browser brings itself forward.
    user_switched_away_to: Option<i64>,
}

/// Clears `live` when dropped.
struct FixtureLive(Arc<AtomicBool>);

impl FixtureLive {
    fn start(live: &Arc<AtomicBool>) -> Self {
        live.store(true, Ordering::SeqCst);
        Self(live.clone())
    }
}

impl Drop for FixtureLive {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

struct FixtureWatch {
    _live: FixtureLive,
    saw_activation: Arc<AtomicBool>,
}

impl BrowserForegroundWatch for FixtureWatch {
    fn finish(self: Box<Self>) -> bool {
        self.saw_activation.load(Ordering::SeqCst)
    }
}

#[async_trait]
impl BrowserPlatform for FixturePlatform {
    fn standalone_trusted_input_background_limitation(&self) -> Option<&'static str> {
        self.trusted_input_limited
            .then_some("fixture trusted input raises the standalone window")
    }

    fn existing_profile_attach_background_limitation(&self) -> Option<&'static str> {
        self.focus
            .attach_activates_browser
            .then_some("fixture browser comes to the front to show its consent prompt")
    }

    fn frontmost_app_pid(&self) -> Option<i64> {
        *self.focus.frontmost.lock().unwrap()
    }

    fn guard_background_attach(
        &self,
        browser_pid: i64,
        window_id: u64,
    ) -> Option<Box<dyn BrowserForegroundWatch>> {
        if !self.focus.browser_off_space {
            return None;
        }
        self.focus
            .guards
            .lock()
            .unwrap()
            .push((browser_pid, window_id));
        Some(Box::new(FixtureWatch {
            _live: FixtureLive::start(&self.focus.guard_live),
            saw_activation: self.focus.guard_saw_activation.clone(),
        }))
    }

    fn watch_browser_foreground(
        &self,
        _browser_pid: i64,
    ) -> Option<Box<dyn BrowserForegroundWatch>> {
        Some(Box::new(FixtureWatch {
            _live: FixtureLive::start(&self.focus.watch_live),
            saw_activation: self.focus.watch_saw_activation.clone(),
        }))
    }

    fn restore_frontmost_app(&self, previous_pid: i64, browser_pid: i64) -> bool {
        self.focus
            .restores
            .lock()
            .unwrap()
            .push((previous_pid, browser_pid));
        true
    }

    async fn classify_browser(&self, _pid: i64) -> Result<BrowserClassification, BrowserRefusal> {
        Ok(BrowserClassification {
            is_browser: true,
            engine: BrowserEngineFamily::Chromium,
            product_kind: self.focus.product.unwrap_or(BrowserProduct::GoogleChrome),
            product: Some("MockChrome".into()),
            channel: Some("stable".into()),
            // The mock endpoint is an explicit in-process harness, not a
            // personal standalone browser profile.
            process_role: self.process_role,
            supports_cdp: true,
        })
    }

    async fn native_window(
        &self,
        pid: i64,
        window_id: u64,
    ) -> Result<NativeWindowInfo, BrowserRefusal> {
        Ok(NativeWindowInfo {
            pid,
            window_id,
            title: "Fixture - Chrome".into(),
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

    async fn native_windows(
        &self,
        _pid: i64,
    ) -> Result<Option<Vec<NativeWindowInfo>>, BrowserRefusal> {
        Ok(self
            .endpoint_state
            .as_ref()
            .and_then(|state| state.lock().unwrap().native_peers.clone()))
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
        self.managed_discovery_invoked.store(true, Ordering::SeqCst);
        if let Some(state) = &self.endpoint_state {
            let mut state = state.lock().unwrap();
            state.endpoint_discovery_count += 1;
            if state.endpoint_responses.len() > 1 {
                return state.endpoint_responses.pop_front().unwrap();
            }
            if let Some(response) = state.endpoint_responses.front() {
                return response.clone();
            }
        }
        if !self.managed_endpoint_visible {
            return Ok(None);
        }
        self.discover_existing_profile_endpoint(pid, BrowserProduct::GoogleChrome)
            .await
    }

    async fn discover_existing_profile_endpoint(
        &self,
        pid: i64,
        _product: BrowserProduct,
    ) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
        if !self.existing_endpoint_visible.load(Ordering::SeqCst) {
            return Ok(None);
        }
        Ok(Some(OwnedEndpoint {
            ws_url: self.ws_url.clone(),
            http_port: None,
            transport: EndpointTransport::LegacyJsonVersion,
            ownership: EndpointOwnershipProof {
                method: EndpointOwnershipMethod::ListeningSocketPid,
                owner_pid: pid,
                listener_pid: None,
                detail: None,
            },
        }))
    }

    async fn reprove_existing_profile_endpoint(
        &self,
        pid: i64,
        _product: BrowserProduct,
        expected_ws_url: &str,
    ) -> Result<Option<OwnedEndpoint>, BrowserRefusal> {
        if expected_ws_url != self.ws_url {
            return Ok(None);
        }
        let mut owner_pid = pid;
        if let Some(left) = self.focus.reproofs_left.lock().unwrap().as_mut() {
            if *left > 0 {
                *left -= 1;
            } else if self.focus.reproof_refuses {
                return Err(BrowserRefusal::new(
                    super::refusal::BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                    "the fixture DevTools endpoint changed",
                ));
            } else {
                match self.focus.reproof_owner {
                    Some(owner) => owner_pid = owner,
                    None => return Ok(None),
                }
            }
        }
        Ok(Some(OwnedEndpoint {
            ws_url: self.ws_url.clone(),
            http_port: None,
            transport: EndpointTransport::LegacyJsonVersion,
            ownership: EndpointOwnershipProof {
                method: EndpointOwnershipMethod::ListeningSocketPid,
                owner_pid,
                listener_pid: None,
                detail: Some("fixture exact approved endpoint".to_owned()),
            },
        }))
    }

    async fn setup_existing_profile_endpoint(
        &self,
        request: ExistingProfileSetupRequest,
    ) -> Result<super::setup::PendingSetup, BrowserRefusal> {
        self.setup_invoked.store(true, Ordering::SeqCst);
        // With `attach_activates_browser`, the browser brings itself to the
        // front during setup, the way Chrome does to show its consent prompt.
        if self.focus.attach_activates_browser {
            if let Some(app) = self.focus.user_switched_away_to {
                *self.focus.frontmost.lock().unwrap() = Some(app);
            }
            // A browser already in front is not activated again.
            let activates = *self.focus.frontmost.lock().unwrap() != Some(request.pid);
            if activates
                && self.focus.watch_live.load(Ordering::SeqCst)
                && !self.focus.activation_notice_late
            {
                self.focus
                    .watch_saw_activation
                    .store(true, Ordering::SeqCst);
            }
            // A live guard puts the user's app straight back.
            if activates && self.focus.guard_live.load(Ordering::SeqCst) {
                self.focus
                    .guard_saw_activation
                    .store(true, Ordering::SeqCst);
            } else {
                *self.focus.frontmost.lock().unwrap() = Some(request.pid);
                if let Some(app) = self.focus.user_switches_to {
                    *self.focus.frontmost.lock().unwrap() = Some(app);
                }
            }
        }
        struct FixtureSetup(Arc<AtomicBool>);
        impl super::setup::SetupUi for FixtureSetup {
            fn commit(self: Box<Self>) -> Result<Option<bool>, BrowserRefusal> {
                Ok(Some(true))
            }
            fn rollback(self: Box<Self>, error: BrowserRefusal, _: bool) -> BrowserRefusal {
                self.0.store(true, Ordering::SeqCst);
                error
            }
        }
        Ok(super::setup::PendingSetup::new(
            ExistingProfileSetupOutcome {
                opened_setup_page: true,
                closed_setup_page: false,
                enabled_remote_debugging: true,
                used_bounded_pixel_fallback: false,
                focused_setup_address_field: true,
                foregrounded_window: false,
                injected_global_input: false,
                endpoint: Some(OwnedEndpoint {
                    ws_url: self.ws_url.clone(),
                    http_port: None,
                    transport: EndpointTransport::DevToolsActivePort,
                    ownership: EndpointOwnershipProof {
                        method: EndpointOwnershipMethod::ListeningSocketPid,
                        owner_pid: 1,
                        listener_pid: None,
                        detail: Some("fixture exact setup transition".to_owned()),
                    },
                }),
            },
            FixtureSetup(self.setup_aborted.clone()),
        ))
    }

    async fn handle_existing_profile_consent(
        &self,
        request: BrowserConsentRequest,
    ) -> Result<BrowserConsentOutcome, BrowserRefusal> {
        if self.focus.accept_consent {
            request.action.perform(|| {
                self.focus
                    .consent_attempts
                    .lock()
                    .unwrap()
                    .push(request.attempt)
            });
            if let Some(ready) = &self.focus.consent_response_ready {
                ready.notify_one();
            }
            return Ok(BrowserConsentOutcome::Accepted);
        }
        if self.stall_consent {
            tokio::time::sleep(std::time::Duration::from_secs(10)).await;
            return Ok(BrowserConsentOutcome::NotPresent);
        }
        Err(BrowserRefusal::new(
            super::refusal::BrowserRefusalCode::BrowserRouteUnavailable,
            "fixture consent prompt is unavailable",
        ))
    }

    async fn process_fingerprint(&self, pid: i64) -> Result<ProcessFingerprint, BrowserRefusal> {
        Ok(ProcessFingerprint {
            pid,
            start_time: Some(1),
            executable: None,
        })
    }

    async fn prepare_endpoint(
        &self,
        _request: PrepareRequest,
    ) -> Result<PrepareOutcome, BrowserRefusal> {
        Ok(PrepareOutcome {
            action: PrepareAction::NoOp,
            endpoint: None,
            message: "fixture: nothing to do".into(),
            prepared_pid: None,
            side_effects: Default::default(),
            attachment: None,
        })
    }
}

// ── Scaffolding ──────────────────────────────────────────────────────────────

pub(super) struct Fixture {
    pub(super) state: SharedState,
    // Kept alive for the test's duration; dropping it kills the endpoint.
    _server: MockCdpServer,
    pub(super) engine: Arc<BrowserEngine>,
    setup_invoked: Arc<AtomicBool>,
}

async fn fixture_with(configure: impl FnOnce(&mut FixtureState)) -> Fixture {
    fixture_with_platform(configure, false).await
}

async fn fixture_with_platform(
    configure: impl FnOnce(&mut FixtureState),
    trusted_input_limited: bool,
) -> Fixture {
    let mut initial = FixtureState::default();
    configure(&mut initial);
    let state = Arc::new(StdMutex::new(initial));
    let server = MockCdpServer::start(fixture_handler(state.clone())).await;
    let setup_invoked = Arc::new(AtomicBool::new(false));
    let engine = BrowserEngine::new(Arc::new(FixturePlatform {
        endpoint_state: Some(state.clone()),
        ws_url: server.ws_url(),
        trusted_input_limited,
        managed_endpoint_visible: true,
        process_role: BrowserProcessRole::EmbeddedApplication,
        managed_discovery_invoked: Arc::new(AtomicBool::new(false)),
        existing_endpoint_visible: Arc::new(AtomicBool::new(true)),
        setup_invoked: setup_invoked.clone(),
        setup_aborted: Arc::new(AtomicBool::new(false)),
        stall_consent: false,
        focus: Default::default(),
    }));
    Fixture {
        state,
        _server: server,
        engine,
        setup_invoked,
    }
}

pub(super) async fn fixture() -> Fixture {
    fixture_with(|_| {}).await
}

struct FixtureProtectedProvider {
    consent_seen: AtomicBool,
}

#[async_trait]
impl crate::consent::ProtectedConsentProvider for FixtureProtectedProvider {
    fn provider_id(&self) -> &'static str {
        "test.browser-protected-provider"
    }

    async fn request_consent(
        &self,
        request: &crate::consent::ConsentRequest,
    ) -> Result<crate::consent::ProviderDecision, String> {
        self.consent_seen.store(true, Ordering::SeqCst);
        Ok(crate::consent::ProviderDecision {
            action: crate::consent::ConsentAction::Accept,
            request_digest: request.request_digest.clone(),
        })
    }
}

async fn protected_existing_profile_fixture() -> (Fixture, Arc<FixtureProtectedProvider>) {
    protected_existing_profile_fixture_with_consent(Default::default(), false).await
}

async fn protected_existing_profile_fixture_with_consent(
    focus: Arc<FixtureFocus>,
    stall_consent: bool,
) -> (Fixture, Arc<FixtureProtectedProvider>) {
    let state = Arc::new(StdMutex::new(FixtureState::default()));
    let server = MockCdpServer::start(fixture_handler(state.clone())).await;
    protected_existing_profile_fixture_at(server.ws_url(), state, server, focus, stall_consent)
}

fn protected_existing_profile_fixture_at(
    ws_url: String,
    state: SharedState,
    server: MockCdpServer,
    focus: Arc<FixtureFocus>,
    stall_consent: bool,
) -> (Fixture, Arc<FixtureProtectedProvider>) {
    let setup_invoked = Arc::new(AtomicBool::new(false));
    let provider = Arc::new(FixtureProtectedProvider {
        consent_seen: AtomicBool::new(false),
    });
    let engine = BrowserEngine::new_with_protected_consent_provider(
        Arc::new(FixturePlatform {
            endpoint_state: None,
            ws_url,
            trusted_input_limited: false,
            managed_endpoint_visible: false,
            process_role: BrowserProcessRole::StandaloneConsumer,
            managed_discovery_invoked: Arc::new(AtomicBool::new(false)),
            existing_endpoint_visible: Arc::new(AtomicBool::new(true)),
            setup_invoked: setup_invoked.clone(),
            setup_aborted: Arc::new(AtomicBool::new(false)),
            stall_consent,
            focus,
        }),
        Some(provider.clone()),
    );
    (
        Fixture {
            state,
            _server: server,
            engine,
            setup_invoked,
        },
        provider,
    )
}

async fn existing_profile_setup_fixture() -> (Fixture, Arc<AtomicBool>) {
    let state = Arc::new(StdMutex::new(FixtureState::default()));
    let server = MockCdpServer::start(fixture_handler(state.clone())).await;
    let setup_invoked = Arc::new(AtomicBool::new(false));
    let engine = BrowserEngine::new_with_protected_consent_provider(
        Arc::new(FixturePlatform {
            endpoint_state: None,
            ws_url: server.ws_url(),
            trusted_input_limited: false,
            managed_endpoint_visible: false,
            process_role: BrowserProcessRole::StandaloneConsumer,
            managed_discovery_invoked: Arc::new(AtomicBool::new(false)),
            existing_endpoint_visible: Arc::new(AtomicBool::new(false)),
            setup_invoked: setup_invoked.clone(),
            setup_aborted: Arc::new(AtomicBool::new(false)),
            stall_consent: false,
            focus: Default::default(),
        }),
        Some(Arc::new(FixtureProtectedProvider {
            consent_seen: AtomicBool::new(false),
        })),
    );
    (
        Fixture {
            state,
            _server: server,
            engine,
            setup_invoked: setup_invoked.clone(),
        },
        setup_invoked,
    )
}

/// Existing-profile setup fixture whose platform brings the browser forward
/// on attach, with `frontmost` in front when the call starts.
async fn foreground_attach_fixture(
    frontmost: i64,
) -> (Fixture, Arc<FixtureFocus>, Arc<FixtureProtectedProvider>) {
    attach_fixture_with_space(frontmost, false).await
}

async fn attach_fixture_with_space(
    frontmost: i64,
    browser_off_space: bool,
) -> (Fixture, Arc<FixtureFocus>, Arc<FixtureProtectedProvider>) {
    attach_fixture(FixtureFocus {
        attach_activates_browser: true,
        frontmost: StdMutex::new(Some(frontmost)),
        browser_off_space,
        ..FixtureFocus::default()
    })
    .await
}

async fn attach_fixture(
    focus: FixtureFocus,
) -> (Fixture, Arc<FixtureFocus>, Arc<FixtureProtectedProvider>) {
    let state = Arc::new(StdMutex::new(FixtureState::default()));
    let server = MockCdpServer::start(fixture_handler(state.clone())).await;
    let setup_invoked = Arc::new(AtomicBool::new(false));
    let focus = Arc::new(focus);
    let provider = Arc::new(FixtureProtectedProvider {
        consent_seen: AtomicBool::new(false),
    });
    let engine = BrowserEngine::new_with_protected_consent_provider(
        Arc::new(FixturePlatform {
            endpoint_state: None,
            ws_url: server.ws_url(),
            trusted_input_limited: false,
            managed_endpoint_visible: false,
            process_role: BrowserProcessRole::StandaloneConsumer,
            managed_discovery_invoked: Arc::new(AtomicBool::new(false)),
            existing_endpoint_visible: Arc::new(AtomicBool::new(focus.endpoint_ready)),
            setup_invoked: setup_invoked.clone(),
            setup_aborted: Arc::new(AtomicBool::new(false)),
            stall_consent: false,
            focus: focus.clone(),
        }),
        Some(provider.clone()),
    );
    (
        Fixture {
            state,
            _server: server,
            engine,
            setup_invoked,
        },
        focus,
        provider,
    )
}

fn structured(result: &ToolResult) -> &Value {
    result
        .structured_content
        .as_ref()
        .expect("structured content")
}

const SESSION: &str = "run-v2";

async fn bind(f: &Fixture) -> (String, String) {
    let tool = GetBrowserStateTool::new(f.engine.clone());
    let result = tool
        .invoke(json!({ "pid": 1, "window_id": 7, "session": SESSION }))
        .await;
    let s = structured(&result);
    assert_eq!(s["status"], "ok", "bind must succeed: {s}");
    assert_eq!(s["binding_quality"], "exact");
    let target_id = s["target_id"].as_str().unwrap().to_owned();
    let tab_id = s["tabs"][0]["tab_id"].as_str().unwrap().to_owned();
    (target_id, tab_id)
}

#[tokio::test]
async fn standalone_consumer_bind_without_grant_refuses_before_endpoint_discovery() {
    let state = Arc::new(StdMutex::new(FixtureState::default()));
    let server = MockCdpServer::start(fixture_handler(state)).await;
    let managed_discovery_invoked = Arc::new(AtomicBool::new(false));
    let setup_invoked = Arc::new(AtomicBool::new(false));
    let engine = BrowserEngine::new(Arc::new(FixturePlatform {
        endpoint_state: None,
        ws_url: server.ws_url(),
        trusted_input_limited: false,
        managed_endpoint_visible: true,
        process_role: BrowserProcessRole::StandaloneConsumer,
        managed_discovery_invoked: managed_discovery_invoked.clone(),
        existing_endpoint_visible: Arc::new(AtomicBool::new(true)),
        setup_invoked: setup_invoked.clone(),
        setup_aborted: Arc::new(AtomicBool::new(false)),
        stall_consent: false,
        focus: Default::default(),
    }));

    let result = GetBrowserStateTool::new(engine)
        .invoke(json!({ "pid": 1, "window_id": 7, "session": SESSION }))
        .await;
    let refusal = structured(&result);
    assert_eq!(refusal["status"], "refused");
    assert_eq!(refusal["refusal"]["code"], "browser_consent_required");
    assert_eq!(
        refusal["refusal"]["detail"]["reason"],
        "consumer_profile_endpoint_requires_grant"
    );
    assert_eq!(
        refusal["refusal"]["detail"]["next_action"],
        "browser_prepare"
    );
    // The refusal names the exact call that attaches, so an agent does not
    // read it as a request for the user's approval (Bench v2 PR-02).
    assert_eq!(
        refusal["refusal"]["detail"]["next_call"],
        json!({
            "tool": "browser_prepare",
            "arguments": {
                "pid": 1,
                "window_id": 7,
                "session": SESSION,
                "strategy": { "kind": "existing_profile" },
            },
        })
    );
    let message = refusal["refusal"]["message"].as_str().unwrap();
    assert!(message.contains("not attached to this browser window yet"));
    assert!(message.contains("Call browser_prepare"));
    assert!(!message.contains("approval before"));
    assert!(
        !managed_discovery_invoked.load(Ordering::SeqCst),
        "read-only bind must not inspect a consent-gated endpoint"
    );
    assert!(
        !setup_invoked.load(Ordering::SeqCst),
        "read-only bind must never invoke browser setup UI"
    );
}

#[tokio::test]
async fn approved_existing_profile_attach_claims_then_binds_one_generation() {
    // Match Chrome's per-instance toggle: the endpoint is discoverable only
    // through the approved existing-profile route, never as driver-managed.
    let (f, provider) = protected_existing_profile_fixture().await;
    let prepare = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "_transport_session_id": "transport-v2-attach",
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    let prepared = structured(&prepare);
    assert_eq!(prepared["status"], "ok", "{prepared}");
    assert_eq!(prepared["action"], "attached_existing_profile");
    assert_eq!(prepared["attachment"]["kind"], "existing_profile");
    assert_eq!(prepared["attachment"]["capabilities_invalidated"], true);
    assert_eq!(prepared["side_effects"]["displayed_consent_prompt"], false);
    assert!(provider.consent_seen.load(Ordering::SeqCst));
    assert!(!f.setup_invoked.load(Ordering::SeqCst));

    let state = GetBrowserStateTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "_transport_session_id": "transport-v2-attach"
        }))
        .await;
    assert_eq!(structured(&state)["status"], "ok", "{}", structured(&state));
    crate::session::fire_session_end("transport-v2-attach");
}

#[tokio::test]
async fn failed_prepare_probe_releases_only_the_preparing_session() {
    for with_peer in [false, true] {
        let (f, _) = protected_existing_profile_fixture().await;
        let prepare = |session: &'static str| {
            let engine = f.engine.clone();
            async move {
                let result = BrowserPrepareTool::new(engine)
                    .invoke(json!({
                        "pid": 1,
                        "window_id": 7,
                        "session": session,
                        "_transport_session_id": session,
                        "strategy": { "kind": "existing_profile" }
                    }))
                    .await;
                structured(&result).clone()
            }
        };
        if with_peer {
            let peer = prepare("prepare-probe-peer").await;
            assert_eq!(peer["status"], "ok", "{peer}");
        }
        f.state.lock().unwrap().fail_get_targets = true;
        let result = prepare("prepare-probe-failure").await;
        assert_eq!(result["status"], "refused", "{result}");
        assert_eq!(result["refusal"]["code"], "browser_reconnect_exhausted");
        assert_eq!(result["refusal"]["detail"]["retried_after_consent"], false);
        assert_eq!(f._server.accepted_connections(), 1);
        assert!(f
            .engine
            .existing_profile_grant("prepare-probe-failure", Some("prepare-probe-failure"), 1)
            .await
            .unwrap()
            .is_none());
        assert_eq!(
            f.engine
                .pool
                .shared_socket_holders(&f._server.ws_url())
                .await,
            with_peer.then_some(1),
            "failure must release this holder without evicting a peer"
        );

        f.state.lock().unwrap().fail_get_targets = false;
        let result = prepare("prepare-probe-recovery").await;
        assert_eq!(result["status"], "ok", "{result}");
        assert_eq!(
            f._server.accepted_connections(),
            if with_peer { 1 } else { 2 }
        );
        if with_peer {
            let state = GetBrowserStateTool::new(f.engine.clone())
                .invoke(json!({
                    "pid": 1, "window_id": 7,
                    "session": "prepare-probe-peer",
                    "_transport_session_id": "prepare-probe-peer"
                }))
                .await;
            assert_eq!(structured(&state)["status"], "ok", "{}", structured(&state));
            crate::session::fire_session_end("prepare-probe-peer");
        }
        crate::session::fire_session_end("prepare-probe-recovery");
    }
}

#[tokio::test]
async fn silent_prepare_socket_is_refused_and_released() {
    let (f, _) = protected_existing_profile_fixture().await;
    f.state.lock().unwrap().silent_get_targets = true;
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        BrowserPrepareTool::new(f.engine.clone()).invoke(json!({
            "pid": 1, "window_id": 7, "session": "prepare-silent",
            "_transport_session_id": "prepare-silent",
            "strategy": { "kind": "existing_profile" }
        })),
    )
    .await
    .expect("unavailable consent must settle without waiting for the CDP timeout");
    let result = structured(&result);
    assert_eq!(result["status"], "refused", "{result}");
    assert_eq!(result["refusal"]["code"], "browser_route_unavailable");
    assert!(f
        .state
        .lock()
        .unwrap()
        .calls
        .iter()
        .any(|(_, method, _)| method == "Target.getTargets"));
    assert_eq!(
        f.engine
            .pool
            .shared_socket_holders(&f._server.ws_url())
            .await,
        None
    );
    assert!(f
        .engine
        .existing_profile_grant("prepare-silent", Some("prepare-silent"), 1)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn cancelled_prepare_probe_releases_only_its_socket_hold() {
    for with_peer in [false, true] {
        let (f, _) =
            protected_existing_profile_fixture_with_consent(Default::default(), true).await;
        let url = f._server.ws_url();
        let peer = if with_peer {
            Some(f.engine.pool.claim_existing(&url, u64::MAX).await.unwrap())
        } else {
            None
        };
        f.state.lock().unwrap().silent_get_targets = true;
        let engine = f.engine.clone();
        let pending = tokio::spawn(async move {
            BrowserPrepareTool::new(engine)
                .invoke(json!({
                    "pid": 1, "window_id": 7, "session": "prepare-cancelled-probe",
                    "_transport_session_id": "prepare-cancelled-probe",
                    "strategy": { "kind": "existing_profile" }
                }))
                .await
        });
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            loop {
                assert!(!pending.is_finished(), "prepare must wait for a CDP reply");
                if f.state
                    .lock()
                    .unwrap()
                    .calls
                    .iter()
                    .any(|(_, method, _)| method == "Target.getTargets")
                {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loopback server must observe the pending probe");
        pending.abort();
        assert!(pending.await.unwrap_err().is_cancelled());
        tokio::time::timeout(std::time::Duration::from_secs(1), async {
            while f.engine.pool.shared_socket_holders(&url).await != with_peer.then_some(1) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("cancelling a pending probe must release its holder");
        if let Some(peer) = peer {
            let retained = f.engine.pool.get_existing(&url, u64::MAX).await.unwrap();
            assert!(Arc::ptr_eq(&peer, &retained));
            assert!(!retained.is_closed());
            f.state.lock().unwrap().silent_get_targets = false;
            retained
                .call(None, "Target.getTargets", json!({}))
                .await
                .unwrap();
            f.engine.pool.release_existing(&url, u64::MAX).await;
        }
        crate::session::fire_session_end("prepare-cancelled-probe");
    }
}

#[tokio::test]
async fn accepted_consent_retry_also_requires_a_successful_prepare_probe() {
    let ready = Arc::new(tokio::sync::Notify::new());
    let focus = Arc::new(FixtureFocus {
        accept_consent: true,
        consent_response_ready: Some(ready.clone()),
        ..Default::default()
    });
    let (f, _) = protected_existing_profile_fixture_with_consent(focus.clone(), false).await;
    {
        let mut state = f.state.lock().unwrap();
        state.fail_get_targets = true;
        // Each probe can reply only after its consent action is observed.
        // Both WebSocket handshakes themselves succeed.
        state.probe_reply_ready = Some(ready);
    }
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1, "window_id": 7, "session": "prepare-probe-retry",
            "_transport_session_id": "prepare-probe-retry",
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    let result = structured(&result);
    assert_eq!(result["status"], "refused", "{result}");
    assert_eq!(result["refusal"]["code"], "browser_reconnect_exhausted");
    assert_eq!(result["refusal"]["detail"]["retried_after_consent"], true);
    assert_eq!(result["refusal"]["detail"]["fresh_claim_failed"], true);
    assert_eq!(
        result["refusal"]["detail"]["displayed_consent_prompt"],
        true
    );
    assert_eq!(*focus.consent_attempts.lock().unwrap(), vec![1, 2]);
    assert_eq!(f._server.accepted_connections(), 2);
    assert_eq!(
        f.engine
            .pool
            .shared_socket_holders(&f._server.ws_url())
            .await,
        None
    );
    assert!(f
        .engine
        .existing_profile_grant("prepare-probe-retry", Some("prepare-probe-retry"), 1)
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn approved_existing_profile_tools_stay_within_the_reviewed_cdp_surface() {
    const TRANSPORT: &str = "transport-v2-method-policy";
    let (f, _) = protected_existing_profile_fixture().await;
    let prepare = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "_transport_session_id": TRANSPORT,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    assert_eq!(
        structured(&prepare)["status"],
        "ok",
        "{}",
        structured(&prepare)
    );

    let state = GetBrowserStateTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "_transport_session_id": TRANSPORT
        }))
        .await;
    let bound = structured(&state);
    assert_eq!(bound["status"], "ok", "{bound}");
    let target = bound["target_id"].as_str().unwrap().to_owned();
    let tab = bound["tabs"][0]["tab_id"].as_str().unwrap().to_owned();

    let tool = BrowserCdpTool::new(f.engine.clone());
    for (method, params) in [
        (
            "Runtime.evaluate",
            json!({"expression":"document.visibilityState === 'visible'"}),
        ),
        ("Input.insertText", json!({"text":"policy-check"})),
        (
            "Page.navigate",
            json!({"url":"https://fixture.test/policy-check"}),
        ),
    ] {
        let result = tool.invoke(json!({
            "target_id": target, "tab_id": tab, "session": SESSION, "method": method, "params":params,
        })).await;
        assert_eq!(structured(&result)["status"], "ok", "{method}");
    }

    let forbidden = [
        "Runtime.enable",
        "Target.setDiscoverTargets",
        "Page.addScriptToEvaluateOnNewDocument",
        "Network.enable",
        "Fetch.enable",
        "Emulation.setUserAgentOverride",
        "Emulation.setDeviceMetricsOverride",
        "Emulation.setTimezoneOverride",
    ];
    let calls = f.state.lock().unwrap().calls.clone();
    for method in forbidden {
        assert!(
            calls.iter().all(|(_, observed, _)| observed != method),
            "existing-profile operation emitted forbidden CDP method {method}: {calls:?}"
        );
    }

    crate::session::fire_session_end(TRANSPORT);
}

#[tokio::test]
async fn existing_profile_sessions_share_one_browser_connection_across_session_ends() {
    // Chrome asks the person to approve every new browser-level WebSocket.
    // Sessions for the same browser instance must therefore multiplex over
    // the one approved socket, survive each other's session end, and let a
    // later session reuse the parked socket without a new browser prompt.
    let (f, _provider) = protected_existing_profile_fixture().await;
    let prepare = |session: &'static str, transport: &'static str| {
        let engine = f.engine.clone();
        async move {
            let prepared = BrowserPrepareTool::new(engine)
                .invoke(json!({
                    "pid": 1,
                    "window_id": 7,
                    "session": session,
                    "_transport_session_id": transport,
                    "strategy": { "kind": "existing_profile" }
                }))
                .await;
            structured(&prepared).clone()
        }
    };
    let state = |session: &'static str, transport: &'static str| {
        let engine = f.engine.clone();
        async move {
            let state = GetBrowserStateTool::new(engine)
                .invoke(json!({
                    "pid": 1,
                    "window_id": 7,
                    "session": session,
                    "_transport_session_id": transport
                }))
                .await;
            structured(&state).clone()
        }
    };

    let a = prepare("shared-socket-a", "shared-transport-a").await;
    assert_eq!(a["status"], "ok", "{a}");
    let after_first_attach = f._server.accepted_connections();
    assert!(after_first_attach >= 1);

    let b = prepare("shared-socket-b", "shared-transport-b").await;
    assert_eq!(b["status"], "ok", "{b}");
    assert_eq!(b["side_effects"]["displayed_consent_prompt"], false);
    let a_state = state("shared-socket-a", "shared-transport-a").await;
    assert_eq!(a_state["status"], "ok", "{a_state}");
    let b_state = state("shared-socket-b", "shared-transport-b").await;
    assert_eq!(b_state["status"], "ok", "{b_state}");
    assert_eq!(
        f._server.accepted_connections(),
        after_first_attach,
        "a second session must not open another browser-level socket"
    );

    // Ending A must neither close nor invalidate B's use of the socket.
    crate::session::fire_session_end("shared-transport-a");
    tokio::task::yield_now().await;
    let b_state = state("shared-socket-b", "shared-transport-b").await;
    assert_eq!(b_state["status"], "ok", "{b_state}");

    // After every session ended, the next approved session reuses the
    // parked socket instead of dialing (which would prompt again).
    crate::session::fire_session_end("shared-transport-b");
    tokio::task::yield_now().await;
    let c = prepare("shared-socket-c", "shared-transport-c").await;
    assert_eq!(c["status"], "ok", "{c}");
    let c_state = state("shared-socket-c", "shared-transport-c").await;
    assert_eq!(c_state["status"], "ok", "{c_state}");
    assert_eq!(f._server.accepted_connections(), after_first_attach);
    crate::session::fire_session_end("shared-transport-c");
}

#[tokio::test]
async fn protected_provider_accepts_exact_attach_and_session_end_revokes_the_grant() {
    const PROTECTED_SESSION: &str = "protected-provider-v2";
    const PROTECTED_TRANSPORT: &str = "protected-transport-v2";
    let (f, provider) = protected_existing_profile_fixture().await;
    let prepare = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": PROTECTED_SESSION,
            "_transport_session_id": PROTECTED_TRANSPORT,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    assert_eq!(
        structured(&prepare)["status"],
        "ok",
        "{}",
        structured(&prepare)
    );
    assert!(provider.consent_seen.load(Ordering::SeqCst));

    crate::session::fire_session_end(PROTECTED_TRANSPORT);
    tokio::task::yield_now().await;

    let state = GetBrowserStateTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": PROTECTED_SESSION,
            "_transport_session_id": PROTECTED_TRANSPORT
        }))
        .await;
    assert_eq!(structured(&state)["status"], "refused");
}

#[tokio::test]
async fn an_attach_the_browser_answers_with_403_is_consent_revoked_after_one_dial() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_url = format!(
        "ws://127.0.0.1:{}/devtools/browser/declined",
        listener.local_addr().unwrap().port()
    );
    let dials = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let counted = dials.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counted.fetch_add(1, Ordering::SeqCst);
            let mut request = [0u8; 1024];
            let _ = stream.read(&mut request).await;
            let _ = stream
                .write_all(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n")
                .await;
        }
    });
    let state = Arc::new(StdMutex::new(FixtureState::default()));
    let server = MockCdpServer::start(fixture_handler(state.clone())).await;
    let (f, _provider) =
        protected_existing_profile_fixture_at(ws_url, state, server, Default::default(), false);

    let prepare = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": "declined-prompt",
            "_transport_session_id": "declined-prompt-transport",
            "strategy": { "kind": "existing_profile" }
        }))
        .await;

    let prepared = structured(&prepare);
    assert_eq!(
        prepared["refusal"]["code"], "browser_consent_revoked",
        "{prepared}"
    );
    assert_eq!(dials.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn approved_existing_profile_setup_reports_exact_side_effects() {
    let (f, setup_invoked) = existing_profile_setup_fixture().await;
    let prepare = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    let prepared = structured(&prepare);
    assert_eq!(prepared["status"], "ok", "{prepared}");
    assert!(setup_invoked.load(Ordering::SeqCst));
    assert_eq!(prepared["side_effects"]["opened_setup_page"], true);
    assert_eq!(prepared["side_effects"]["closed_setup_page"], true);
    assert_eq!(prepared["side_effects"]["enabled_remote_debugging"], true);
    assert_eq!(prepared["side_effects"]["changed_preferences"], true);
    assert_eq!(
        prepared["side_effects"]["focused_setup_address_field"],
        true
    );

    let state = GetBrowserStateTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION
        }))
        .await;
    assert_eq!(structured(&state)["status"], "ok", "{}", structured(&state));
}

#[tokio::test]
async fn manual_setup_precedes_foreground_advice_and_never_opens_setup_ui() {
    for (endpoint_ready, frontmost, expected) in [
        (false, 99, "browser_requires_setup"),
        (false, 1, "browser_requires_setup"),
        (true, 99, "background_unavailable"),
        (true, 1, "attached_existing_profile"),
    ] {
        let (f, _, provider) = attach_fixture(FixtureFocus {
            product: Some(BrowserProduct::Helium),
            endpoint_ready,
            attach_activates_browser: true,
            frontmost: StdMutex::new(Some(frontmost)),
            ..FixtureFocus::default()
        })
        .await;
        let result = BrowserPrepareTool::new(f.engine.clone())
            .invoke(json!({
                "pid":1, "window_id":7, "session":SESSION,
                "strategy":{"kind":"existing_profile"}
            }))
            .await;
        let data = structured(&result);
        assert!(!f.setup_invoked.load(Ordering::SeqCst));
        if expected == "attached_existing_profile" {
            assert_eq!(data["action"], expected, "{data}");
        } else {
            assert_eq!(data["refusal"]["code"], expected, "{data}");
            assert!(!provider.consent_seen.load(Ordering::SeqCst));
            assert!(f.state.lock().unwrap().calls.is_empty());
        }
        if !endpoint_ready {
            let message = data["refusal"]["message"].as_str().unwrap();
            assert!(
                message.contains("helium://inspect/#remote-debugging"),
                "{message}"
            );
            assert!(!message.contains("foreground"));
        }
    }
}

#[tokio::test]
async fn background_existing_profile_attach_refuses_before_any_visible_effect() {
    // pid 99 (the user's app) is in front; attaching would bring pid 1 forward.
    let (f, focus, provider) = foreground_attach_fixture(99).await;
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    assert_eq!(result.is_error, Some(true));
    let refused = structured(&result);
    assert_eq!(refused["code"], "background_unavailable", "{refused}");
    assert_eq!(refused["escalation"]["recommended"], "foreground");
    let suggestion = refused["suggestion"].as_str().unwrap();
    assert!(
        suggestion.starts_with("Not blocked: use get_window_state"),
        "the refusal must lead with the working route: {suggestion}"
    );
    let message = refused["refusal"]["message"].as_str().unwrap();
    assert!(message.contains("use get_window_state"), "{message}");
    assert_eq!(refused["status"], "refused");
    assert_eq!(refused["refusal"]["code"], "background_unavailable");
    assert_eq!(refused["refusal"]["detail"]["frontmost_pid"], 99);
    assert_eq!(refused["refusal"]["detail"]["visible_effects"], false);
    assert!(
        !f.setup_invoked.load(Ordering::SeqCst),
        "a background refusal must not open the setup page"
    );
    assert!(
        !provider.consent_seen.load(Ordering::SeqCst),
        "a background refusal must not ask for consent"
    );
    assert!(focus.restores.lock().unwrap().is_empty());
}

#[tokio::test]
async fn background_existing_profile_attach_runs_guarded_when_the_browser_is_off_space() {
    // pid 99 (the user's app) is in front on its Space; the browser window is
    // on another Space, so the platform guards a background attach.
    let (f, focus, _) = attach_fixture_with_space(99, true).await;
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    let prepared = structured(&result);
    assert_eq!(prepared["status"], "ok", "{prepared}");
    assert_eq!(prepared["action"], "attached_existing_profile");
    assert!(f.setup_invoked.load(Ordering::SeqCst));
    assert_eq!(*focus.guards.lock().unwrap(), vec![(1, 7)]);
    // The user's app is brought back if the browser is left in front.
    assert_eq!(*focus.restores.lock().unwrap(), vec![(99, 1)]);
    assert_eq!(prepared["side_effects"]["restored_frontmost_app"], true);
    // The browser came forward on its own while the guard ran (trycua/cua#4810).
    assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
}

#[tokio::test]
async fn guarded_existing_profile_attach_reports_a_reverted_activation_without_its_notice() {
    // The guard reverted the browser's activation before the platform's
    // activation notice arrived.
    let (f, _, _) = attach_fixture(FixtureFocus {
        attach_activates_browser: true,
        frontmost: StdMutex::new(Some(99)),
        browser_off_space: true,
        activation_notice_late: true,
        ..FixtureFocus::default()
    })
    .await;
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    let prepared = structured(&result);
    assert_eq!(prepared["status"], "ok", "{prepared}");
    assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
}

#[tokio::test]
async fn background_existing_profile_attach_on_the_users_space_still_refuses() {
    let (f, focus, _) = attach_fixture_with_space(99, false).await;
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    let refused = structured(&result);
    assert_eq!(refused["code"], "background_unavailable", "{refused}");
    assert_eq!(
        refused["refusal"]["detail"]["background_attach_requires"],
        "browser_window_on_another_space"
    );
    assert!(!f.setup_invoked.load(Ordering::SeqCst));
    assert!(focus.guards.lock().unwrap().is_empty());
}

#[tokio::test]
async fn foreground_existing_profile_attach_does_not_use_the_background_guard() {
    let (f, focus, _) = attach_fixture_with_space(99, true).await;
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "delivery_mode": "foreground",
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    assert_eq!(structured(&result)["status"], "ok");
    assert!(focus.guards.lock().unwrap().is_empty());
}

#[tokio::test]
async fn existing_profile_attach_proceeds_when_the_browser_is_already_in_front() {
    let (f, focus, _) = foreground_attach_fixture(1).await;
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    let prepared = structured(&result);
    assert_eq!(prepared["status"], "ok", "{prepared}");
    assert!(f.setup_invoked.load(Ordering::SeqCst));
    assert_eq!(prepared["side_effects"]["restored_frontmost_app"], false);
    // Already in front, so the attach did not bring it forward.
    assert_eq!(prepared["side_effects"]["foregrounded_window"], false);
    assert!(focus.restores.lock().unwrap().is_empty());
}

#[tokio::test]
async fn existing_profile_attach_reports_a_browser_that_came_forward_again() {
    // The browser is in front when the call starts, the user switches away
    // while it is pending, and the browser brings itself forward again.
    let (f, _, _) = attach_fixture(FixtureFocus {
        attach_activates_browser: true,
        frontmost: StdMutex::new(Some(1)),
        user_switched_away_to: Some(99),
        ..FixtureFocus::default()
    })
    .await;
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    let prepared = structured(&result);
    assert_eq!(prepared["status"], "ok", "{prepared}");
    assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
}

#[tokio::test]
async fn foreground_existing_profile_attach_brings_the_previous_app_back() {
    let (f, focus, _) = foreground_attach_fixture(99).await;
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "delivery_mode": "foreground",
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    let prepared = structured(&result);
    assert_eq!(prepared["status"], "ok", "{prepared}");
    assert!(f.setup_invoked.load(Ordering::SeqCst));
    assert_eq!(prepared["side_effects"]["restored_frontmost_app"], true);
    // The browser came to the front during setup, outside any setup step
    // that reports it (trycua/cua#4810).
    assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
    assert_eq!(*focus.restores.lock().unwrap(), vec![(99, 1)]);
}

#[tokio::test]
async fn foreground_existing_profile_attach_reports_a_browser_that_lost_the_front_again() {
    // The browser comes forward during setup, then the user switches to
    // another app before the attach returns.
    let (f, _, _) = attach_fixture(FixtureFocus {
        attach_activates_browser: true,
        frontmost: StdMutex::new(Some(99)),
        user_switches_to: Some(42),
        ..FixtureFocus::default()
    })
    .await;
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "delivery_mode": "foreground",
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    let prepared = structured(&result);
    assert_eq!(prepared["status"], "ok", "{prepared}");
    assert_eq!(prepared["side_effects"]["foregrounded_window"], true);
}

#[tokio::test]
async fn existing_profile_attach_rejects_an_unknown_delivery_mode() {
    let (f, _, _) = foreground_attach_fixture(99).await;
    let result = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "delivery_mode": "auto",
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    assert_eq!(result.is_error, Some(true));
    assert!(!f.setup_invoked.load(Ordering::SeqCst));
}

#[tokio::test]
async fn refused_consent_cancels_stalled_claim_before_revoking_grant() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stalled_server = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    });
    let engine = BrowserEngine::new_with_protected_consent_provider(
        Arc::new(FixturePlatform {
            endpoint_state: None,
            ws_url: format!("ws://{address}/devtools/browser"),
            trusted_input_limited: false,
            managed_endpoint_visible: false,
            process_role: BrowserProcessRole::StandaloneConsumer,
            managed_discovery_invoked: Arc::new(AtomicBool::new(false)),
            existing_endpoint_visible: Arc::new(AtomicBool::new(false)),
            setup_invoked: Arc::new(AtomicBool::new(false)),
            setup_aborted: Arc::new(AtomicBool::new(false)),
            stall_consent: false,
            focus: Default::default(),
        }),
        Some(Arc::new(FixtureProtectedProvider {
            consent_seen: AtomicBool::new(false),
        })),
    );
    let prepared = tokio::time::timeout(
        std::time::Duration::from_secs(3),
        BrowserPrepareTool::new(engine).invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "strategy": { "kind": "existing_profile" }
        })),
    )
    .await
    .expect("a refused consent route must not deadlock grant revocation");
    assert_eq!(structured(&prepared)["status"], "refused");
    assert_eq!(
        structured(&prepared)["refusal"]["code"],
        "browser_route_unavailable"
    );
    stalled_server.abort();
}

#[tokio::test]
async fn cancelled_prepare_aborts_the_exact_pending_setup() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let stalled_server = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(std::time::Duration::from_secs(10)).await;
    });
    let setup_aborted = Arc::new(AtomicBool::new(false));
    let engine = BrowserEngine::new_with_protected_consent_provider(
        Arc::new(FixturePlatform {
            endpoint_state: None,
            ws_url: format!("ws://{address}/devtools/browser"),
            trusted_input_limited: false,
            managed_endpoint_visible: false,
            process_role: BrowserProcessRole::StandaloneConsumer,
            managed_discovery_invoked: Arc::new(AtomicBool::new(false)),
            existing_endpoint_visible: Arc::new(AtomicBool::new(false)),
            setup_invoked: Arc::new(AtomicBool::new(false)),
            setup_aborted: setup_aborted.clone(),
            stall_consent: true,
            focus: Default::default(),
        }),
        Some(Arc::new(FixtureProtectedProvider {
            consent_seen: AtomicBool::new(false),
        })),
    );
    let cancelled = tokio::time::timeout(
        std::time::Duration::from_millis(750),
        BrowserPrepareTool::new(engine).invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "strategy": { "kind": "existing_profile" }
        })),
    )
    .await;
    assert!(
        cancelled.is_err(),
        "fixture must cancel during consent handling"
    );
    tokio::time::timeout(std::time::Duration::from_secs(1), async {
        while !setup_aborted.load(Ordering::SeqCst) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("dropping prepare must schedule exact pending-setup rollback");
    stalled_server.abort();
}

struct DecliningProtectedProvider;

#[async_trait]
impl crate::consent::ProtectedConsentProvider for DecliningProtectedProvider {
    fn provider_id(&self) -> &'static str {
        "test.browser-declining-provider"
    }

    async fn request_consent(
        &self,
        request: &crate::consent::ConsentRequest,
    ) -> Result<crate::consent::ProviderDecision, String> {
        Ok(crate::consent::ProviderDecision {
            action: crate::consent::ConsentAction::Decline,
            request_digest: request.request_digest.clone(),
        })
    }
}

#[tokio::test]
async fn declined_consent_rolls_back_pending_setup_before_refusing() {
    let setup_aborted = Arc::new(AtomicBool::new(false));
    let engine = BrowserEngine::new_with_protected_consent_provider(
        Arc::new(FixturePlatform {
            endpoint_state: None,
            ws_url: "ws://127.0.0.1:9/devtools/browser".to_owned(),
            trusted_input_limited: false,
            managed_endpoint_visible: false,
            process_role: BrowserProcessRole::StandaloneConsumer,
            managed_discovery_invoked: Arc::new(AtomicBool::new(false)),
            existing_endpoint_visible: Arc::new(AtomicBool::new(false)),
            setup_invoked: Arc::new(AtomicBool::new(false)),
            setup_aborted: setup_aborted.clone(),
            stall_consent: false,
            focus: Default::default(),
        }),
        Some(Arc::new(DecliningProtectedProvider)),
    );
    let refused = BrowserPrepareTool::new(engine)
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": SESSION,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    assert_eq!(
        structured(&refused)["refusal"]["code"],
        "browser_consent_required",
        "{}",
        structured(&refused)
    );
    // Checked before yielding: a rollback left to the Drop backstop would
    // only be spawned, not finished, when the refusal returns.
    assert!(
        setup_aborted.load(Ordering::SeqCst),
        "declined consent must roll back the pending setup before refusing"
    );
}

fn recorded_calls(f: &Fixture, method: &str) -> Vec<(Option<String>, Value)> {
    f.state
        .lock()
        .unwrap()
        .calls
        .iter()
        .filter(|(_, m, _)| m == method)
        .map(|(s, _, p)| (s.clone(), p.clone()))
        .collect()
}

#[tokio::test]
async fn pdf_viewer_ax_is_scoped_to_the_verified_tab_and_preserves_the_raw_tree() {
    let f = fixture_with(|st| {
        st.pdf_viewer = true;
        st.emit_rogue_attach = true;
    })
    .await;
    let (target, tab) = bind(&f).await;
    let tool = BrowserCdpTool::new(f.engine.clone());
    let mut args = json!({
        "target_id":target, "tab_id":tab, "session":SESSION, "method":"Accessibility.getFullAXTree"
    });
    for _ in 0..2 {
        let reply = tool.invoke(args.clone()).await;
        let data = structured(&reply);
        assert_eq!(data["result"]["nodes"][0]["role"]["value"], "Iframe");
        assert_eq!(
            data["pdf_viewer"]["nodes"][1]["name"]["value"],
            "Embedded input"
        );
    }
    args["params"] = json!({"frameId":"F_MAIN"});
    let reply = tool.invoke(args).await;
    let data = structured(&reply);
    assert!(data.get("pdf_viewer").is_none());
    let auto = recorded_calls(&f, "Target.setAutoAttach");
    assert_eq!(auto.len(), 4);
    assert_eq!(auto.last().unwrap().1["autoAttach"], false);
    let trees = recorded_calls(&f, "Accessibility.getFullAXTree");
    assert_eq!(trees.len(), 5);
    assert!(trees[1].0.as_deref().unwrap().starts_with("oopif-sess-"));
    assert!(trees[3].0.as_deref().unwrap().starts_with("oopif-sess-"));
}

#[tokio::test]
async fn raw_tab_commands_keep_one_attachment_and_revalidate_every_call() {
    let f = fixture().await;
    let (target, tab) = bind(&f).await;
    let tool = BrowserCdpTool::new(f.engine.clone());
    let args = json!({
        "target_id":target, "tab_id":tab, "session":SESSION,
        "method":"Runtime.evaluate", "params":{"expression":"document.visibilityState === 'visible'"}
    });
    let first = tool.invoke(args.clone()).await;
    assert_eq!(structured(&first)["result"]["result"]["value"], true);
    let refreshed = GetBrowserStateTool::new(f.engine.clone())
        .invoke(json!({
            "session": SESSION, "pid":1, "window_id":7, "refresh_target_id":target
        }))
        .await;
    assert_eq!(structured(&refreshed)["tabs"][0]["tab_id"], tab);
    assert_eq!(f.engine.store.target_count(SESSION), 1);
    let mut nav = args.clone();
    nav["method"] = json!("Page.navigate");
    nav["params"] = json!({"url":"https://fixture.test/next"});
    let scope = browser_protected_resource_scope(&f.engine, &nav)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scope["requested_origin"], "https://fixture.test");
    assert_eq!(scope["action_class"], "navigation");
    let moved = tool.invoke(nav).await;
    assert_eq!(structured(&moved)["result"]["loaderId"], "L_MAIN_NAVIGATED");
    assert_eq!(recorded_calls(&f, "Target.attachToTarget").len(), 1);
    assert!(recorded_calls(&f, "Target.getTargets").len() >= 4);
    let first_session = &recorded_calls(&f, "Runtime.evaluate")[0].0;
    assert!(first_session.is_some());
    assert_eq!(&recorded_calls(&f, "Page.navigate")[0].0, first_session);
    let mut denied = args.clone();
    denied["method"] = json!("DOM.setFileInputFiles");
    assert_eq!(tool.invoke(denied).await.is_error, Some(true));
    assert!(recorded_calls(&f, "DOM.setFileInputFiles").is_empty());
    let mut stale = args;
    stale["session"] = json!("unrelated-session");
    assert_eq!(
        structured(&tool.invoke(stale).await)["refusal"]["code"],
        "browser_binding_stale"
    );
    assert_eq!(recorded_calls(&f, "Runtime.evaluate").len(), 1);
}

#[tokio::test]
async fn command_uses_ordered_main_frame_events_without_probing_or_replaying() {
    let f = fixture().await;
    let (target, tab) = bind(&f).await;
    let tool = BrowserCdpTool::new(f.engine.clone());
    let command = |expr: &str| {
        json!({
            "target_id":target, "tab_id":tab, "session":SESSION,
            "method":"Runtime.evaluate", "params":{"expression":expr}
        })
    };
    let result = tool.invoke(command("location.replace('/next')")).await;
    let data = structured(&result);
    assert_eq!(data["interrupted_by_navigation"], true, "{data}");
    assert_eq!(data["nav_epoch"], 1);
    let threw = tool
        .invoke(command("throw Error('Execution context was destroyed')"))
        .await;
    assert_eq!(threw.is_error, Some(true));
    assert_eq!(
        recorded_calls(&f, "Page.setLifecycleEventsEnabled").len(),
        1
    );
    assert!(recorded_calls(&f, "Page.getFrameTree").is_empty());
    assert_eq!(recorded_calls(&f, "Runtime.evaluate").len(), 2);
}

#[tokio::test]
async fn navigation_targets_an_inactive_tab_without_activating_it() {
    let f = fixture().await;
    let (target, tab) = bind(&f).await;
    let result = BrowserCdpTool::new(f.engine.clone())
        .invoke(json!({
            "target_id": target,
            "tab_id": tab,
            "method":"Page.navigate", "params":{"url": "https://fixture.test/background-navigation"},
            "session": SESSION,
        }))
        .await;

    let structured = result
        .structured_content
        .as_ref()
        .expect("navigation structured content");
    assert_eq!(structured["status"], "ok", "{structured}");
    let navigate = recorded_calls(&f, "Page.navigate");
    assert_eq!(navigate.len(), 1, "{navigate:?}");
    assert_eq!(
        navigate[0].1["url"],
        "https://fixture.test/background-navigation"
    );
    assert!(recorded_calls(&f, "Page.bringToFront").is_empty());
    assert!(recorded_calls(&f, "Target.activateTarget").is_empty());
}

#[tokio::test]
async fn stale_profile_path_redials_only_the_exact_endpoint() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
    let f = fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let mut server = tokio::spawn(async move {
        let mut paths = Vec::new();
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.unwrap();
            let result =
                tokio_tungstenite::accept_hdr_async(stream, |request: &Request, _: Response| {
                    paths.push(request.uri().path().to_owned());
                    Err(tokio_tungstenite::tungstenite::http::Response::builder()
                        .status(404)
                        .body(Some("stale browser path".to_owned()))
                        .unwrap())
                })
                .await;
            assert!(result.is_err());
        }
        paths
    });
    f.state
        .lock()
        .unwrap()
        .endpoint_responses
        .push_back(Ok(Some(OwnedEndpoint {
            ws_url: format!("ws://127.0.0.1:{port}/devtools/browser/stale"),
            http_port: Some(port),
            transport: EndpointTransport::DevToolsActivePort,
            ownership: EndpointOwnershipProof {
                method: EndpointOwnershipMethod::DevtoolsActivePortsFile,
                owner_pid: 1,
                listener_pid: None,
                detail: None,
            },
        })));
    let exchange = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        let result = GetBrowserStateTool::new(f.engine.clone())
            .invoke(json!({ "pid": 1, "window_id": 7, "session": SESSION }))
            .await;
        (result, (&mut server).await.unwrap())
    })
    .await;
    server.abort();
    let (result, paths) = exchange.expect("both exact-path attempts must finish");
    assert_eq!(
        structured(&result)["refusal"]["code"],
        "browser_route_unavailable"
    );
    assert_eq!(paths, ["/devtools/browser/stale"; 2]);
    assert!(f.state.lock().unwrap().calls.is_empty());
}

#[tokio::test]
async fn owned_endpoint_transitions_refuse_before_dispatch() {
    use super::refusal::BrowserRefusalCode;
    for initial in [
        EndpointTransport::LegacyJsonVersion,
        EndpointTransport::DevToolsActivePort,
    ] {
        for change in ["transport", "url", "missing", "malformed", "unreadable"] {
            let f = fixture().await;
            let endpoint = OwnedEndpoint {
                ws_url: f._server.ws_url(),
                http_port: None,
                transport: initial,
                ownership: EndpointOwnershipProof {
                    method: EndpointOwnershipMethod::ListeningSocketPid,
                    owner_pid: 1,
                    listener_pid: None,
                    detail: None,
                },
            };
            f.state
                .lock()
                .unwrap()
                .endpoint_responses
                .push_back(Ok(Some(endpoint.clone())));
            let (target, tab) = bind(&f).await;
            let mut changed = endpoint;
            let (response, code) = match change {
                "transport" => {
                    changed.transport = if initial == EndpointTransport::LegacyJsonVersion {
                        EndpointTransport::DevToolsActivePort
                    } else {
                        EndpointTransport::LegacyJsonVersion
                    };
                    (Ok(Some(changed)), "browser_binding_stale")
                }
                "url" => {
                    changed.ws_url.push_str("-changed");
                    (Ok(Some(changed)), "browser_binding_stale")
                }
                "missing" => (Ok(None), "browser_requires_setup"),
                "malformed" => (
                    Err(BrowserRefusal::new(
                        BrowserRefusalCode::BrowserEndpointOwnerMismatch,
                        "malformed profile",
                    )),
                    "browser_endpoint_owner_mismatch",
                ),
                _ => (
                    Err(BrowserRefusal::route_unavailable("unreadable profile")),
                    "browser_route_unavailable",
                ),
            };
            f.state.lock().unwrap().endpoint_responses = [response].into();
            let result = BrowserCdpTool::new(f.engine.clone())
                .invoke(json!({
                    "target_id": target, "tab_id": tab, "method":"Input.dispatchMouseEvent", "params":{"type":"mouseMoved","x":1,"y":1}, "session": SESSION
                }))
                .await;
            assert_eq!(
                structured(&result)["refusal"]["code"],
                code,
                "{initial:?} {change}: {}",
                structured(&result)
            );
            assert!(recorded_calls(&f, "Input.dispatchMouseEvent").is_empty());
        }
    }
}

// Protected origin attestation and dialog handling.

#[tokio::test]
async fn protected_browser_scope_reproves_live_origin_and_omits_sensitive_url_text() {
    let f = fixture().await;
    let (target, tab) = bind(&f).await;
    let args = json!({
        "target_id": target,
        "tab_id": tab,
        "session": SESSION,
        "method":"Runtime.evaluate",
    });

    let first = browser_protected_resource_scope(&f.engine, &args)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(first["live_origin"], "https://fixture.test");
    assert!(
        !first.to_string().contains("secret"),
        "the resource must not contain a full URL"
    );
    assert_eq!(first["action_class"], "tab_cdp");

    f.state.lock().unwrap().main_url = "https://bank.example/transfer?secret=one-time-token".into();
    let second = browser_protected_resource_scope(&f.engine, &args)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second["live_origin"], "https://bank.example");
    assert_ne!(
        first, second,
        "cross-origin navigation must rotate the grant scope"
    );
    assert!(
        !second.to_string().contains("one-time-token"),
        "query text must never reach the consent resource"
    );
}

#[tokio::test]
async fn an_open_dialog_moves_the_origin_proof_off_the_blocked_renderer() {
    let f = fixture_with(|st| st.dialog_open = true).await;
    let (target, tab) = bind(&f).await;
    let args = json!({ "target_id": target, "tab_id": tab, "session": SESSION, "method":"Page.handleJavaScriptDialog" });

    let scope = browser_protected_resource_scope(&f.engine, &args)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(scope["live_origin"], "https://fixture.test");
    assert!(
        recorded_calls(&f, "Page.getFrameTree").is_empty(),
        "a renderer blocked by a dialog must not be asked for its frame tree"
    );
    assert_eq!(recorded_calls(&f, "Target.getTargetInfo").len(), 1);

    browser_protected_resource_scope(&f.engine, &args)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        recorded_calls(&f, "Page.enable").len(),
        1,
        "the first tab session subscribes to dialog events for every later caller"
    );
}

#[tokio::test]
async fn cdp_only_resolves_dialogs_on_the_owning_session() {
    let f = fixture_with(|st| st.dialog_open = true).await;
    let (target, tab) = bind(&f).await;
    let tool = BrowserCdpTool::new(f.engine.clone());
    let mut args = json!({"target_id":target,"tab_id":tab,"session":SESSION,"method":"Runtime.evaluate","params":{"expression":"document.visibilityState === 'visible'"}});
    let blocked = tool.invoke(args.clone()).await;
    let refusal = &structured(&blocked)["refusal"];
    assert_eq!(refusal["code"], "browser_action_unavailable");
    assert_eq!(refusal["detail"]["dialog"]["kind"], "alert");
    assert!(recorded_calls(&f, "Runtime.evaluate").is_empty());
    let close = json!({"target_id":target,"tab_id":tab,"session":SESSION,"method":"Page.handleJavaScriptDialog","params":{"accept":false}});
    assert_eq!(
        structured(&tool.invoke(close.clone()).await)["status"],
        "ok"
    );
    assert_eq!(tool.invoke(close).await.is_error, Some(true));
    assert_eq!(
        recorded_calls(&f, "Page.handleJavaScriptDialog")[0].0,
        recorded_calls(&f, "Page.enable")[0].0
    );
    assert_eq!(structured(&tool.invoke(args.take()).await)["status"], "ok");
}

#[tokio::test]
async fn trusted_input_respects_the_platform_background_limit() {
    let f = fixture_with_platform(|_| {}, true).await;
    let (target, tab) = bind(&f).await;
    let tool = BrowserCdpTool::new(f.engine.clone());
    let mut args = json!({"target_id":target,"tab_id":tab,"session":SESSION,"method":"Input.insertText","params":{"text":"ok"}});
    let refused = tool.invoke(args.clone()).await;
    assert_eq!(
        structured(&refused)["refusal"]["code"],
        "background_unavailable"
    );
    assert!(recorded_calls(&f, "Input.insertText").is_empty());
    args["delivery_mode"] = json!("foreground");
    assert_eq!(structured(&tool.invoke(args).await)["status"], "ok");
    assert_eq!(recorded_calls(&f, "Input.insertText").len(), 1);
}

#[tokio::test]
async fn a_stale_binding_keeps_its_refusal_code_through_scope_attestation() {
    use crate::authorization::PermissionMode;
    use crate::session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling};

    let f = fixture().await;
    let mut registry = crate::tool::ToolRegistry::new_with_protected_consent_provider(Some(
        Arc::new(FixtureProtectedProvider {
            consent_seen: AtomicBool::new(false),
        }),
    ));
    super::tools::register_browser_tools(&f.engine, &mut registry);
    let ceiling = SessionModeCeiling::for_trusted_sessions(
        [PermissionMode::Standard],
        false,
        std::time::Duration::from_secs(60),
        std::time::Duration::from_secs(30),
    )
    .unwrap();
    let context = SessionAuthorizationRegistry::with_ceiling(ceiling)
        .compatibility_context(PermissionMode::Standard, None)
        .unwrap();
    let args = json!({
        "target_id": "bt-gone",
        "tab_id": "tab-gone",
        "method":"Runtime.evaluate", "params":{"expression":"1"},
        "session": SESSION,
    });

    {
        let tool = "browser_cdp";
        let result = registry
            .invoke_with_context(tool, args.clone(), context.clone())
            .await;
        let refusal = &result.structured_content.unwrap()["refusal"];
        assert_eq!(refusal["code"], "browser_binding_stale", "{tool}");
        assert!(
            refusal["message"].as_str().unwrap().contains("bt-gone"),
            "{tool}"
        );
    }
}

fn side_panel_target() -> Value {
    json!({
        "targetId": "T_SIDEPANEL",
        "type": "page",
        "title": "Claude",
        "url": "chrome-extension://fcoeoabgfenejglbffodgkkbkcdhcgfn/sidepanel.html?tabId=42",
        "attached": false,
    })
}

async fn bind_result(f: &Fixture) -> Value {
    let tool = GetBrowserStateTool::new(f.engine.clone());
    let result = tool
        .invoke(json!({ "pid": 1, "window_id": 7, "session": SESSION }))
        .await;
    structured(&result).clone()
}

#[tokio::test]
async fn windowless_side_panel_target_is_skipped_and_bind_stays_exact() {
    let f = fixture_with(|st| st.windowless_targets.push(side_panel_target())).await;
    let s = bind_result(&f).await;
    assert_eq!(s["status"], "ok", "bind must succeed: {s}");
    assert_eq!(s["binding_quality"], "exact");
    let tabs = s["tabs"].as_array().expect("tabs");
    assert_eq!(
        tabs.len(),
        1,
        "the side panel is not a tab of the bound window: {s}"
    );
    assert_eq!(tabs[0]["url"], "https://fixture.test/");
    // The window-less target was asked for its window (and skipped), never attached to.
    let st = f.state.lock().unwrap();
    assert!(st
        .calls
        .iter()
        .any(|(_, m, p)| { m == "Browser.getWindowForTarget" && p["targetId"] == "T_SIDEPANEL" }));
    assert!(!st
        .calls
        .iter()
        .any(|(_, m, p)| { m == "Target.attachToTarget" && p["targetId"] == "T_SIDEPANEL" }));
}

#[tokio::test]
async fn bound_tabs_keep_the_browser_order_across_binds() {
    let urls: Vec<String> = (1..=35).map(|n| format!("https://tab{n}.test/")).collect();
    let f = fixture_with(|st| {
        for (n, url) in urls.iter().enumerate().skip(1) {
            st.sibling_tabs.push(json!({
                "targetId": format!("T_SIBLING_{n}"),
                "type": "page",
                "title": format!("Sibling {n}"),
                "url": url,
                "attached": false,
            }));
        }
    })
    .await;
    let mut expected = vec!["https://fixture.test/".to_owned()];
    expected.extend(urls.into_iter().skip(1));
    for _ in 0..2 {
        let s = bind_result(&f).await;
        assert_eq!(s["status"], "ok", "{s}");
        let listed: Vec<&str> = s["tabs"]
            .as_array()
            .expect("tabs")
            .iter()
            .map(|t| t["url"].as_str().unwrap())
            .collect();
        assert_eq!(listed, expected, "{s}");
        assert_eq!(s["tabs"][0]["active"], true, "{s}");
    }

    // Each page needs a window id before its bounds request can start.
    let mut waiting_for_bounds = 0;
    let mut peak = 0;
    for (_, method, _) in &f.state.lock().unwrap().calls {
        match method.as_str() {
            "Browser.getWindowForTarget" => waiting_for_bounds += 1,
            "Browser.getWindowBounds" => waiting_for_bounds -= 1,
            _ => continue,
        }
        peak = peak.max(waiting_for_bounds);
    }
    assert_eq!(waiting_for_bounds, 0);
    assert!((2..=16).contains(&peak), "peak window lookups: {peak}");
}

#[tokio::test]
async fn revalidation_checks_the_bound_tab_after_a_slow_sibling() {
    for moved in [false, true] {
        let f = fixture_with(|st| {
            st.omit_primary_target = true;
            st.sibling_tabs.push(json!({
                "type": "page", "targetId": "B", "windowId": 22,
                "title": "Fixture", "url": "https://fixture.test/"
            }));
        })
        .await;
        let (target, tab) = bind(&f).await;
        let pause = Arc::new(BoundsPause::default());
        {
            let mut st = f.state.lock().unwrap();
            // T1 now precedes B. Its bounds reply blocks the end of the walk.
            st.omit_primary_target = false;
            st.pause_primary_bounds = Some(pause.clone());
            st.calls.clear();
        }
        let tool = BrowserCdpTool::new(f.engine.clone());
        let navigate = tool.invoke(json!({
            "target_id": target, "tab_id": tab, "session": SESSION,
            "method": "Page.navigate", "params": {"url": "https://fixture.test/next"}
        }));
        let release = async {
            pause.requested.notified().await;
            if moved {
                f.state.lock().unwrap().sibling_tabs[0]["windowId"] = json!(33);
            }
            pause.release.notify_one();
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(navigate, release)
        })
        .await
        .expect("validation must read the sibling and finish");
        let result = structured(&result);
        let sent = recorded_calls(&f, "Page.navigate");
        assert_eq!(recorded_calls(&f, "Browser.getWindowForTarget").len(), 2);
        assert_eq!(recorded_calls(&f, "Browser.getWindowBounds").len(), 2);
        if moved {
            assert_eq!(
                result["refusal"]["code"], "browser_wrong_target_refused",
                "{result}"
            );
            assert!(sent.is_empty(), "{sent:?}");
        } else {
            assert_eq!(result["status"], "ok", "{result}");
            assert_eq!(sent.len(), 1);
        }
    }
}

#[tokio::test]
async fn revalidation_refuses_the_first_bad_window_even_after_finding_the_bound_tab() {
    for malformed in [11, 22] {
        let f = fixture().await;
        let (target, tab) = bind(&f).await;
        {
            let mut st = f.state.lock().unwrap();
            st.malformed_bounds_window = Some(malformed);
            st.sibling_tabs = vec![
                json!({"type": "worker"}),
                json!({"type": "page", "url": "devtools://devtools/"}),
                json!({"type": "page", "targetId": "OTHER", "windowId": 22}),
                // This later error is visible before the window lookup finishes.
                json!({"type": "page"}),
            ];
        }
        let result = BrowserCdpTool::new(f.engine.clone())
            .invoke(json!({
                "target_id": target, "tab_id": tab, "session": SESSION,
                "method": "Page.navigate", "params": {"url": "https://fixture.test/next"}
            }))
            .await;
        let refusal = &structured(&result)["refusal"];
        assert_eq!(refusal["code"], "browser_route_unavailable", "{refusal}");
        assert_eq!(
            refusal["message"],
            "Browser.getWindowBounds returned no numeric height"
        );
        assert!(recorded_calls(&f, "Page.navigate").is_empty());
    }
}

#[tokio::test]
async fn only_windowless_targets_refuse_wrong_target_never_route_unavailable() {
    let f = fixture_with(|st| {
        st.omit_primary_target = true;
        st.windowless_targets.push(side_panel_target());
    })
    .await;
    let s = bind_result(&f).await;
    assert_eq!(s["status"], "refused", "{s}");
    assert_eq!(
        s["refusal"]["code"], "browser_wrong_target_refused",
        "no windowed candidate → refuse rather than guess, and never a route failure: {s}"
    );
}

#[tokio::test]
async fn other_window_lookup_errors_still_fail_the_whole_proof() {
    let f = fixture_with(|st| {
        st.primary_window_error = Some((-32000, "Target closed".into()));
    })
    .await;
    let s = bind_result(&f).await;
    assert_eq!(s["status"], "refused", "{s}");
    assert_eq!(s["refusal"]["code"], "browser_route_unavailable", "{s}");
    assert!(
        s["refusal"]["message"]
            .as_str()
            .unwrap_or("")
            .contains("Browser.getWindowForTarget failed while proving the native window"),
        "{s}"
    );
}

#[tokio::test]
async fn method_unsupported_keeps_the_electron_none_path() {
    // Electron omits the Browser domain method entirely: the candidate keeps a
    // None geometry and binds through the single-page, single-native-window
    // cardinality proof; the window-less skip must not drop it.
    let f = fixture_with(|st| {
        st.primary_window_error =
            Some((-32601, "'Browser.getWindowForTarget' wasn't found".into()));
    })
    .await;
    let s = bind_result(&f).await;
    assert_eq!(s["status"], "ok", "{s}");
    assert_eq!(s["binding_quality"], "exact", "{s}");
    let tabs = s["tabs"].as_array().expect("tabs");
    assert_eq!(tabs.len(), 1, "{s}");
    assert_eq!(tabs[0]["url"], "https://fixture.test/");
}

fn same_bounds_peer_fixture(st: &mut FixtureState, peer_title: &str) {
    st.sibling_tabs = vec![
        json!({"targetId":"PEER_SELECTED", "type":"page", "title":"Other page", "url":"https://peer.test/", "windowId":22}),
        json!({"targetId":"PEER_BACKGROUND", "type":"page", "title":"Fixture", "url":"https://background.test/", "windowId":22}),
    ];
    let native = |window_id, title: &str| NativeWindowInfo {
        pid: 1,
        window_id,
        title: title.into(),
        bounds: Rect::new(0.0, 0.0, 800.0, 600.0),
        geometry_exact: true,
        ownership: NativeOwnershipProof {
            method: NativeOwnershipMethod::WindowServerOwner,
            owner_pid: 1,
            detail: None,
        },
        title_shape: NativeTitleShape::Full,
    };
    st.native_peers = Some(vec![native(7, "Fixture - Chrome"), native(8, peer_title)]);
}

#[tokio::test]
async fn same_bounds_peer_background_tab_does_not_prevent_binding() {
    let f = fixture_with(|st| same_bounds_peer_fixture(st, "Other page - Chrome")).await;
    let s = bind_result(&f).await;
    assert_eq!(s["status"], "ok", "{s}");
    assert_eq!(s["binding_quality"], "exact");
    assert_eq!(s["tabs"].as_array().unwrap().len(), 1, "{s}");
    assert_eq!(s["tabs"][0]["url"], "https://fixture.test/");
    let calls = &f.state.lock().unwrap().calls;
    assert!(!calls
        .iter()
        .any(|(_, method, _)| method == "Target.activateTarget" || method == "Page.bringToFront"));
    assert!(!calls
        .iter()
        .any(|(_, method, params)| method == "Target.attachToTarget"
            && params["targetId"]
                .as_str()
                .is_some_and(|id| id.starts_with("PEER_"))));
}

#[tokio::test]
async fn same_bounds_peer_duplicate_selected_title_still_refuses() {
    let f = fixture_with(|st| same_bounds_peer_fixture(st, "Fixture - Chrome")).await;
    let s = bind_result(&f).await;
    assert_eq!(s["refusal"]["code"], "browser_binding_ambiguous", "{s}");
    // The refusal names the cause so the caller can fix it (trycua/cua#8714).
    assert_eq!(
        s["refusal"]["detail"]["cause"], "windows_share_frame",
        "{s}"
    );
    assert!(!f
        .state
        .lock()
        .unwrap()
        .calls
        .iter()
        .any(|(_, method, _)| method == "Target.attachToTarget"));
}

#[tokio::test]
async fn same_bounds_without_a_complete_native_snapshot_still_refuses() {
    let f = fixture_with(|st| {
        same_bounds_peer_fixture(st, "Other page - Chrome");
        st.native_peers = None;
    })
    .await;
    let s = bind_result(&f).await;
    assert_eq!(s["refusal"]["code"], "browser_binding_ambiguous", "{s}");
}

fn needs_setup_focus(reproofs_left: usize, reproof_owner: Option<i64>) -> Arc<FixtureFocus> {
    Arc::new(FixtureFocus {
        reproofs_left: StdMutex::new(Some(reproofs_left)),
        reproof_owner,
        ..Default::default()
    })
}

async fn attach_existing_profile(f: &Fixture, session: &str, transport: &str) -> Value {
    let prepared = BrowserPrepareTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": session,
            "_transport_session_id": transport,
            "strategy": { "kind": "existing_profile" }
        }))
        .await;
    structured(&prepared).clone()
}

async fn existing_profile_state(f: &Fixture, session: &str, transport: &str) -> Value {
    let state = GetBrowserStateTool::new(f.engine.clone())
        .invoke(json!({
            "pid": 1,
            "window_id": 7,
            "session": session,
            "_transport_session_id": transport
        }))
        .await;
    structured(&state).clone()
}

fn assert_needs_setup(state: &Value, code: &str, session: &str) {
    assert_eq!(state["status"], "refused", "{state}");
    let refusal = &state["refusal"];
    assert_eq!(refusal["code"], code, "{refusal}");
    assert_eq!(refusal["detail"]["attachment"], "needs_setup", "{refusal}");
    assert_eq!(
        refusal["detail"]["next_call"],
        json!({
            "tool": "browser_prepare",
            "arguments": {
                "pid": 1,
                "window_id": 7,
                "session": session,
                "strategy": { "kind": "existing_profile" },
            },
        }),
        "{refusal}"
    );
}

#[tokio::test]
async fn get_browser_state_reports_a_lost_endpoint_as_needs_setup_until_prepare() {
    for (owner, code, transport) in [
        (None, "browser_requires_setup", "needs-setup-gone"),
        (
            Some(99),
            "browser_endpoint_owner_mismatch",
            "needs-setup-owner",
        ),
    ] {
        let focus = needs_setup_focus(usize::MAX, owner);
        let (f, _) = protected_existing_profile_fixture_with_consent(focus.clone(), false).await;
        let prepared = attach_existing_profile(&f, transport, transport).await;
        assert_eq!(prepared["status"], "ok", "{prepared}");
        let state = existing_profile_state(&f, transport, transport).await;
        assert_eq!(state["status"], "ok", "{state}");

        // The endpoint is gone, or another process owns it.
        *focus.reproofs_left.lock().unwrap() = Some(0);
        let state = existing_profile_state(&f, transport, transport).await;
        assert_needs_setup(&state, code, transport);
        let grant = f
            .engine
            .existing_profile_grant(transport, Some(transport), 1)
            .await
            .unwrap()
            .expect("the approval is kept");
        assert!(matches!(
            grant.attachment,
            super::grant::Attachment::NeedsSetup { .. }
        ));
        assert_eq!(
            f.engine
                .pool
                .shared_socket_holders(&f._server.ws_url())
                .await,
            None,
            "a grant that needs setup holds no socket"
        );

        // Even once the endpoint is back, only browser_prepare attaches again.
        *focus.reproofs_left.lock().unwrap() = None;
        let state = existing_profile_state(&f, transport, transport).await;
        assert_needs_setup(&state, code, transport);

        let prepared = attach_existing_profile(&f, transport, transport).await;
        assert_eq!(prepared["status"], "ok", "{prepared}");
        let state = existing_profile_state(&f, transport, transport).await;
        assert_eq!(state["status"], "ok", "{state}");
        crate::session::fire_session_end(transport);
    }
}

#[tokio::test]
async fn a_reconnect_that_cannot_prove_the_endpoint_needs_setup() {
    const TRANSPORT: &str = "needs-setup-reconnect";
    // The bind proves the endpoint once; the reconnect's proof finds it gone.
    let focus = needs_setup_focus(usize::MAX, None);
    let (f, _) = protected_existing_profile_fixture_with_consent(focus.clone(), false).await;
    let prepared = attach_existing_profile(&f, TRANSPORT, TRANSPORT).await;
    assert_eq!(prepared["status"], "ok", "{prepared}");
    let grant = f
        .engine
        .existing_profile_grant(TRANSPORT, Some(TRANSPORT), 1)
        .await
        .unwrap()
        .unwrap();
    // The socket is lost, so the next call has to reconnect.
    f.engine
        .pool
        .release_existing(&grant.endpoint_ws_url, grant.generation)
        .await;
    *focus.reproofs_left.lock().unwrap() = Some(1);

    let state = existing_profile_state(&f, TRANSPORT, TRANSPORT).await;
    assert_needs_setup(&state, "browser_requires_setup", TRANSPORT);
    let grant = f
        .engine
        .existing_profile_grant(TRANSPORT, Some(TRANSPORT), 1)
        .await
        .unwrap()
        .expect("the approval is kept");
    assert!(matches!(
        grant.attachment,
        super::grant::Attachment::NeedsSetup { .. }
    ));
    assert_eq!(
        grant.reconnect_attempts_remaining,
        super::grant::MAX_RECONNECT_ATTEMPTS
    );
    crate::session::fire_session_end(TRANSPORT);
}

#[tokio::test]
async fn an_ended_session_parks_its_socket_until_every_session_is_revoked() {
    const TRANSPORT: &str = "parked-revoke-all";
    let (f, _) = protected_existing_profile_fixture().await;
    let prepared = attach_existing_profile(&f, TRANSPORT, TRANSPORT).await;
    assert_eq!(prepared["status"], "ok", "{prepared}");
    let url = f._server.ws_url();

    crate::session::fire_session_end(TRANSPORT);
    assert_eq!(
        f.engine.pool.shared_socket_holders(&url).await,
        Some(1),
        "the parked grant keeps the consented socket open"
    );
    assert!(f
        .engine
        .existing_profile_grant(TRANSPORT, Some(TRANSPORT), 1)
        .await
        .unwrap()
        .is_none());

    f.engine.close_parked_sockets().await;
    assert_eq!(f.engine.pool.shared_socket_holders(&url).await, None);
}

#[tokio::test]
async fn revoking_a_grant_also_closes_the_socket_an_ended_session_parked() {
    let (f, _) = protected_existing_profile_fixture().await;
    let parked =
        attach_existing_profile(&f, "parked-then-revoked-a", "parked-then-revoked-a").await;
    assert_eq!(parked["status"], "ok", "{parked}");
    crate::session::fire_session_end("parked-then-revoked-a");
    let joined =
        attach_existing_profile(&f, "parked-then-revoked-b", "parked-then-revoked-b").await;
    assert_eq!(joined["status"], "ok", "{joined}");
    assert_eq!(joined["side_effects"]["displayed_consent_prompt"], false);
    let url = f._server.ws_url();
    assert_eq!(f.engine.pool.shared_socket_holders(&url).await, Some(2));

    // A security end of the only attached grant closes the socket, as it
    // did when a parked socket had no holder at all.
    f.engine
        .revoke_existing_profile_grant("parked-then-revoked-b", Some("parked-then-revoked-b"), 1)
        .await;
    assert_eq!(f.engine.pool.shared_socket_holders(&url).await, None);
    crate::session::fire_session_end("parked-then-revoked-b");
}

#[tokio::test]
async fn a_reconnect_whose_platform_proof_refuses_the_owner_needs_setup() {
    const TRANSPORT: &str = "needs-setup-reconnect-refused";
    let focus = Arc::new(FixtureFocus {
        reproof_refuses: true,
        ..Default::default()
    });
    let (f, _) = protected_existing_profile_fixture_with_consent(focus.clone(), false).await;
    let prepared = attach_existing_profile(&f, TRANSPORT, TRANSPORT).await;
    assert_eq!(prepared["status"], "ok", "{prepared}");
    let grant = f
        .engine
        .existing_profile_grant(TRANSPORT, Some(TRANSPORT), 1)
        .await
        .unwrap()
        .unwrap();
    f.engine
        .pool
        .release_existing(&grant.endpoint_ws_url, grant.generation)
        .await;
    // The bind's proof passes; the reconnect's proof is refused.
    *focus.reproofs_left.lock().unwrap() = Some(1);

    let state = existing_profile_state(&f, TRANSPORT, TRANSPORT).await;
    assert_needs_setup(&state, "browser_endpoint_owner_mismatch", TRANSPORT);
    crate::session::fire_session_end(TRANSPORT);
}

#[tokio::test]
async fn a_session_end_ends_every_parked_hold_on_a_socket_that_is_already_gone() {
    let (f, _) = protected_existing_profile_fixture().await;
    let generation = |session: &'static str| {
        let engine = f.engine.clone();
        async move {
            engine
                .existing_profile_grant(session, Some(session), 1)
                .await
                .unwrap()
                .unwrap()
                .generation
        }
    };
    let a = attach_existing_profile(&f, "park-dead-socket-a", "park-dead-socket-a").await;
    assert_eq!(a["status"], "ok", "{a}");
    let a_generation = generation("park-dead-socket-a").await;
    let b = attach_existing_profile(&f, "park-dead-socket-b", "park-dead-socket-b").await;
    assert_eq!(b["status"], "ok", "{b}");
    let b_generation = generation("park-dead-socket-b").await;
    crate::session::fire_session_end("park-dead-socket-a");
    assert!(f
        .engine
        .existing_profile_grants
        .all_parked()
        .iter()
        .any(|parked| parked.generation == a_generation));

    // The socket goes away while B still uses it; then B's session ends.
    let url = f._server.ws_url();
    f.engine.pool.release_existing(&url, a_generation).await;
    f.engine.pool.release_existing(&url, b_generation).await;
    crate::session::fire_session_end("park-dead-socket-b");
    tokio::time::timeout(std::time::Duration::from_secs(5), async {
        while !f.engine.existing_profile_grants.all_parked().is_empty() {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("no grant stays parked on a socket that is gone");
}
