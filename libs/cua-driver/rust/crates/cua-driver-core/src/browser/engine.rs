// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Connects sessions to browsers and native windows to their tabs. An open
//! connection proves its browser still runs, so commands re-check nothing
//! about the process.

use super::cdp_ws::{declined, CdpConnection};
use super::endpoint::{self, Endpoint};
use super::launch::{launch, IsolatedProfile, Launched};
use super::platform::BrowserPlatform;
use super::refusal::{BrowserRefusal, BrowserRefusalCode as Code};
use super::types::*;
use crate::authorization::{launch_grant_enabled, PermissionMode, RiskClass};
use crate::consent::{ApprovalBroker, ProtectedConsentProvider, ProtectedResourceOwnershipStore};
use crate::session::{episode_status, EpisodeStatus, HookRegistration};
use crate::tool::current_dispatch_authorization_context;
use futures_util::future::join_all;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

/// How long a person has to answer the browser's own debugging prompt.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(120);
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
/// Short bound for probing `document.visibilityState` when disambiguating tabs.
const VISIBILITY_TIMEOUT: Duration = Duration::from_millis(500);
/// Maximum candidate tabs probed for visibility in one pass; above this limit
/// binding skips probing and fails closed instead of flooding CDP.
const MAX_VISIBILITY_PROBE_TABS: usize = 32;
/// Maximum concurrent visibility probes sent over one CDP WebSocket at a time.
const VISIBILITY_PROBE_CONCURRENCY: usize = 8;

/// One session's use of one browser. Ending the session removes it, which
/// closes the connection and ends a browser the driver started.
struct Route {
    /// The public session, then the transport that owns it.
    owners: Vec<String>,
    pid: i64,
    url: String,
    access: EndpointAccessClass,
    conn: Arc<CdpConnection>,
    launched: Option<(Launched, ProcessFingerprint)>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Tab {
    pub tab_id: String,
    pub title: String,
    pub url: String,
    pub active: Option<bool>,
    /// CDP target id, never shown to callers.
    #[serde(skip)]
    pub page: String,
}

/// A native window and the browser tabs in it.
#[derive(Clone)]
pub(super) struct Target {
    pub id: String,
    pub session: String,
    pub pid: i64,
    pub window_id: u64,
    pub native_title: String,
    pub access: EndpointAccessClass,
    /// Electron pages belong to no CDP window.
    pub embedded: bool,
    pub conn: Arc<CdpConnection>,
    pub tabs: Vec<Tab>,
}

#[derive(Default)]
struct State {
    routes: Vec<Route>,
    targets: HashMap<String, Arc<Target>>,
}

pub struct BrowserEngine {
    pub(super) platform: Arc<dyn BrowserPlatform>,
    broker: Arc<ApprovalBroker>,
    owned: Arc<ProtectedResourceOwnershipStore>,
    state: Mutex<State>,
    /// Sessions that want the same browser share one connection, and so one
    /// prompt.
    dialing: tokio::sync::Mutex<()>,
    session_end: OnceLock<HookRegistration>,
}

/// The caller's session and the transport it arrived on.
#[derive(Debug, Clone)]
pub(super) struct Caller {
    pub session: String,
    pub transport: Option<String>,
}

pub(super) struct PrepareRequest {
    pub caller: Caller,
    pub pid: Option<i64>,
    pub window_id: Option<u64>,
    pub existing_profile: bool,
    pub profile: Option<IsolatedProfile>,
    pub allow_launch: bool,
    pub foreground: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum PrepareAction {
    AlreadyPrepared,
    LaunchedIsolatedBrowser,
    AttachedExistingProfile,
}

pub(super) struct Prepared {
    pub action: PrepareAction,
    pub pid: i64,
    pub created_profile: bool,
    pub target: Option<Arc<Target>>,
}

#[derive(Debug)]
pub(super) enum PrepareError {
    InvalidArguments(String),
    Refusal(BrowserRefusal),
}

impl From<BrowserRefusal> for PrepareError {
    fn from(refusal: BrowserRefusal) -> Self {
        Self::Refusal(refusal)
    }
}

impl BrowserEngine {
    pub fn new(platform: Arc<dyn BrowserPlatform>) -> Arc<Self> {
        Self::new_with_protected_consent_provider(platform, None)
    }

    pub fn new_with_protected_consent_provider(
        platform: Arc<dyn BrowserPlatform>,
        provider: Option<Arc<dyn ProtectedConsentProvider>>,
    ) -> Arc<Self> {
        let broker = Arc::new(ApprovalBroker::new(provider));
        Self::new_with_runtime_services(platform, broker, Default::default())
    }

    pub fn new_with_runtime_services(
        platform: Arc<dyn BrowserPlatform>,
        broker: Arc<ApprovalBroker>,
        owned: Arc<ProtectedResourceOwnershipStore>,
    ) -> Arc<Self> {
        let engine = Arc::new(Self {
            platform,
            broker,
            owned,
            state: Default::default(),
            dialing: Default::default(),
            session_end: OnceLock::new(),
        });
        let weak = Arc::downgrade(&engine);
        let hook = crate::session::register_scoped_session_end_hook(move |session| {
            if let Some(engine) = weak.upgrade() {
                engine.end_session(session);
            }
        });
        let _ = engine.session_end.set(hook);
        engine
    }

    fn end_session(&self, ended: &str) {
        let mut state = self.state.lock().unwrap();
        // A transport may outlive or precede the public session it carried.
        let (ended_routes, routes): (Vec<_>, Vec<_>) = std::mem::take(&mut state.routes)
            .into_iter()
            .partition(|route| {
                route.owners[0] == ended
                    || (route.owners[1..].iter().any(|owner| owner == ended)
                        && !matches!(
                            episode_status(&route.owners[0]),
                            EpisodeStatus::Live(_) | EpisodeStatus::Ending(_)
                        ))
            });
        state.routes = routes;
        let State { routes, targets } = &mut *state;
        targets.retain(|_, target| {
            target.session != ended && routes.iter().any(|r| Arc::ptr_eq(&r.conn, &target.conn))
        });
        drop(state);
        for route in ended_routes {
            if let Some((_, process)) = &route.launched {
                for owner in &route.owners {
                    self.owned.remove_process(owner, process);
                }
            }
        }
    }

    fn route(
        &self,
        caller: &Caller,
        pid: i64,
    ) -> Option<(Arc<CdpConnection>, EndpointAccessClass)> {
        let owns =
            |owner: &String| *owner == caller.session || Some(owner) == caller.transport.as_ref();
        let mut state = self.state.lock().unwrap();
        state.routes.retain(|route| !route.conn.is_closed());
        let route = state
            .routes
            .iter()
            .find(|route| route.pid == pid && route.owners.iter().any(owns))?;
        Some((route.conn.clone(), route.access))
    }

    fn add_route(
        &self,
        caller: &Caller,
        pid: i64,
        access: EndpointAccessClass,
        url: String,
        conn: Arc<CdpConnection>,
        launched: Option<(Launched, ProcessFingerprint)>,
    ) {
        let mut owners = vec![caller.session.clone()];
        owners.extend(caller.transport.clone().filter(|t| *t != caller.session));
        if let Some((_, process)) = &launched {
            for owner in &owners {
                self.owned.mark_driver_owned_process(owner, process.clone());
            }
        }
        self.state.lock().unwrap().routes.push(Route {
            owners,
            pid,
            url,
            access,
            conn,
            launched,
        });
    }

    pub(super) fn owns_browser(&self, session: &str, pid: i64) -> bool {
        let caller = Caller {
            session: session.to_owned(),
            transport: None,
        };
        self.route(&caller, pid)
            .is_some_and(|(_, access)| access == EndpointAccessClass::DriverOwned)
    }

    pub(super) fn target(&self, session: &str, id: &str) -> Result<Arc<Target>, BrowserRefusal> {
        let state = self.state.lock().unwrap();
        state
            .targets
            .get(id)
            .filter(|target| target.session == session && !target.conn.is_closed())
            .cloned()
            .ok_or_else(|| {
                BrowserRefusal::binding_stale(format!(
                    "target {id} is not bound in this session, or its browser closed"
                ))
            })
    }

    pub(super) fn tab(
        &self,
        session: &str,
        target: &str,
        tab: &str,
    ) -> Result<(Arc<Target>, Tab), BrowserRefusal> {
        let target = self.target(session, target)?;
        let found = target
            .tabs
            .iter()
            .find(|known| known.tab_id == tab)
            .cloned();
        let tab = found.ok_or_else(|| {
            let message = format!("tab {tab} is not known for target {}", target.id);
            BrowserRefusal::new(Code::BrowserTabNotFound, message)
        })?;
        Ok((target, tab))
    }

    // ── Preparing ───────────────────────────────────────────────────────

    pub(super) async fn prepare(&self, request: PrepareRequest) -> Result<Prepared, PrepareError> {
        if request.existing_profile {
            return self.attach_existing(request).await;
        }
        let mut executable = None;
        if let Some(pid) = request.pid {
            if self.route(&request.caller, pid).is_some() {
                let target = self
                    .try_bind_already_prepared(&request.caller, pid, request.window_id)
                    .await;
                return Ok(Prepared {
                    action: PrepareAction::AlreadyPrepared,
                    pid,
                    created_profile: false,
                    target,
                });
            }
            let process = self.cdp_process(pid).await?;
            if process.classification.process_role == BrowserProcessRole::EmbeddedApplication
                && self
                    .attach_embedded(&request.caller, pid, &process)
                    .await?
                    .is_some()
            {
                let target = self
                    .try_bind_already_prepared(&request.caller, pid, request.window_id)
                    .await;
                return Ok(Prepared {
                    action: PrepareAction::AlreadyPrepared,
                    pid,
                    created_profile: false,
                    target,
                });
            }
            executable = self.platform.process_fingerprint(pid).await?.executable;
        }
        let profile = request.profile.filter(|_| request.allow_launch).ok_or_else(|| {
            BrowserRefusal::new(
                Code::BrowserRequiresSetup,
                "nothing is attached. Pass allow_launch:true and profile {\"mode\":\"isolated_new\"} \
                 to launch a separate browser, or strategy {\"kind\":\"existing_profile\"} to attach \
                 to a running one",
            )
        })?;
        self.authorize_isolated(&profile)?;
        let executable = executable
            .map(PathBuf::from)
            .or_else(|| {
                self.platform
                    .executables()
                    .into_iter()
                    .find(|p| p.is_file())
            })
            .ok_or_else(|| {
                BrowserRefusal::route_unavailable(
                    "no installed Chrome, Edge, Brave or Chromium was found",
                )
            })?;
        let path = profile.path()?;
        let created_profile = !path.exists();
        let temporary = profile == IsolatedProfile::IsolatedNew;
        let (browser, pid, conn, url) =
            launch(self.platform.as_ref(), &executable, path, temporary).await?;
        let process = self.platform.process_fingerprint(pid).await?;
        self.add_route(
            &request.caller,
            pid,
            EndpointAccessClass::DriverOwned,
            url,
            Arc::new(conn),
            Some((browser, process)),
        );
        let target = self
            .try_bind_after_prepare(&request.caller, pid, None, true)
            .await;
        Ok(Prepared {
            action: PrepareAction::LaunchedIsolatedBrowser,
            pid,
            created_profile,
            target,
        })
    }

    /// Attach to a browser that holds a person's own profile.
    async fn attach_existing(&self, request: PrepareRequest) -> Result<Prepared, PrepareError> {
        let (pid, window_id) = match (request.pid, request.window_id, &request.profile) {
            (Some(pid), Some(window_id), None) if !request.allow_launch => (pid, window_id),
            _ => return Err(PrepareError::InvalidArguments(
                "strategy existing_profile needs the pid and window_id of the running browser, \
                     and no profile or allow_launch"
                    .to_owned(),
            )),
        };
        let ask = self.authorize_existing(pid, window_id)?;
        let process = self.cdp_process(pid).await?;
        self.window(pid, window_id).await?;
        if self.route(&request.caller, pid).is_some() {
            let target = self.try_bind_ready(&request.caller, pid, window_id).await;
            return Ok(Prepared {
                action: PrepareAction::AttachedExistingProfile,
                pid,
                created_profile: false,
                target,
            });
        }
        let product = process.classification.product_kind;
        let url = match endpoint::discover(self.platform.as_ref(), pid, &process).await {
            Endpoint::Open(url) => url,
            Endpoint::Closed => return Err(remote_debugging_off(&process.classification).into()),
            Endpoint::Unreadable => return Err(profile_unreadable().into()),
        };
        // A browser started with a debugging port accepts connections as they
        // come. One whose person turned debugging on asks about each.
        let prompts = !process
            .args
            .iter()
            .any(|arg| arg.starts_with("--remote-debugging-port"))
            && self.shared(&url).is_none();
        if prompts && !request.foreground && self.platform.prompt_activates(pid) {
            return Err(prompt_needs_foreground(pid).into());
        }
        if let Some(mode) = ask {
            let consent = self.broker.request(
                mode,
                "browser_prepare.existing_profile",
                RiskClass::R2,
                request.caller.session.clone(),
                request.caller.transport.clone().unwrap_or(request.caller.session.clone()),
                json!({"pid":pid, "window_id":window_id, "browser_product":product}),
                format!("Attach Cua Driver to {product:?} window {window_id} using its logged-in profile"),
            );
            self.broker.approve(&consent).await.map_err(|error| {
                let message = format!("existing-profile authorization was not granted: {error}");
                BrowserRefusal::new(Code::BrowserConsentRequired, message)
            })?;
        }
        let limit = if prompts {
            PROMPT_TIMEOUT
        } else {
            DIAL_TIMEOUT
        };
        let conn = self.connect(&url, limit).await?;
        let access = EndpointAccessClass::ExistingProfileApproved;
        self.add_route(&request.caller, pid, access, url, conn, None);
        let target = self.try_bind_ready(&request.caller, pid, window_id).await;
        Ok(Prepared {
            action: PrepareAction::AttachedExistingProfile,
            pid,
            created_profile: false,
            target,
        })
    }

    fn existing_target(
        &self,
        session: &str,
        pid: i64,
        window_id: Option<u64>,
    ) -> Option<Arc<Target>> {
        let state = self.state.lock().unwrap();
        let mut matches = state.targets.values().filter(|target| {
            target.session == session
                && target.pid == pid
                && !target.conn.is_closed()
                && window_id.is_none_or(|id| target.window_id == id)
        });
        let first = matches.next()?;
        matches.next().is_none().then(|| first.clone())
    }

    fn private_observation_requires_host_consent(mode: PermissionMode) -> bool {
        crate::authorization::ENFORCEMENT_ADAPTERS
            .iter()
            .find(|adapter| adapter.id == "private_observation")
            .is_some_and(|adapter| {
                matches!(
                    adapter.profile_behavior.for_mode(mode),
                    crate::authorization::ModeBehavior::RequireGrant
                        | crate::authorization::ModeBehavior::Deny
                )
            })
    }

    fn has_non_manifest_consent_boundary(
        &self,
        caller: &Caller,
        pid: i64,
        context: Option<&crate::session_authorization::EffectiveAuthorizationContext>,
    ) -> bool {
        if self.owns_browser(&caller.session, pid) {
            return false;
        }
        if context.is_some_and(|c| Self::private_observation_requires_host_consent(c.mode())) {
            return true;
        }
        context.and_then(|c| c.capability_manifest()).is_none()
            && self.broker.provider_id().is_some()
    }

    async fn can_emit_additive_target(
        &self,
        caller: &Caller,
        pid: i64,
        window_id: u64,
        context: Option<&crate::session_authorization::EffectiveAuthorizationContext>,
    ) -> bool {
        let args = json!({"pid": pid, "window_id": window_id, "session": caller.session});
        let Some(context) = context else {
            return crate::policy::authorize_tool_call("get_browser_state", &args).is_ok();
        };
        if crate::authorization::authorize_tool_call_with_context(
            "get_browser_state",
            &args,
            context,
        )
        .is_err()
        {
            return false;
        }
        if let Some(manifest) = context.capability_manifest() {
            // Match ToolRegistry's private_observation enforcement whenever a
            // capability manifest is active, including for driver-owned targets.
            let mut resource = json!({"kind": "window", "pid": pid, "window_id": window_id});
            if manifest
                .authorize_protected_resource("private_observation", &resource)
                .is_err()
            {
                if let Ok(fingerprint) = self.platform.process_fingerprint(pid).await {
                    if fingerprint.pid == pid {
                        resource["fingerprint"] = json!(fingerprint);
                    }
                }
                if manifest
                    .authorize_protected_resource("private_observation", &resource)
                    .is_err()
                {
                    return false;
                }
            }
        }
        true
    }

    async fn try_bind_already_prepared(
        &self,
        caller: &Caller,
        pid: i64,
        window_id: Option<u64>,
    ) -> Option<Arc<Target>> {
        let context = current_dispatch_authorization_context();
        if self.has_non_manifest_consent_boundary(caller, pid, context.as_deref()) {
            // An embedding host gates private window observation on
            // `get_browser_state`; only echo an already-bound target here,
            // gated on the same `get_browser_state` policy and manifest checks.
            let target = self.existing_target(&caller.session, pid, window_id)?;
            return self
                .can_emit_additive_target(caller, pid, target.window_id, context.as_deref())
                .await
                .then_some(target);
        }
        self.try_bind_after_prepare(caller, pid, window_id, false)
            .await
    }

    async fn try_bind_after_prepare(
        &self,
        caller: &Caller,
        pid: i64,
        window_id: Option<u64>,
        wait_for_window: bool,
    ) -> Option<Arc<Target>> {
        let context = current_dispatch_authorization_context();
        if self.has_non_manifest_consent_boundary(caller, pid, context.as_deref()) {
            return None;
        }
        if context
            .as_ref()
            .and_then(|c| c.capability_manifest())
            .is_some_and(|m| {
                m.decision("get_browser_state") != crate::session_manifest::ManifestDecision::Allow
            })
        {
            return None;
        }
        let resolved = if let Some(id) = window_id {
            id
        } else {
            let delays: &[u64] = if wait_for_window {
                &[0, 50, 100, 200]
            } else {
                &[0]
            };
            let mut found = None;
            for &delay in delays {
                if delay > 0 {
                    tokio::time::sleep(Duration::from_millis(delay)).await;
                }
                if let Ok(windows) = self.platform.windows(pid).await {
                    if let [only] = windows.as_slice() {
                        found = Some(only.id);
                        break;
                    }
                    if !windows.is_empty() {
                        return None;
                    }
                }
            }
            found?
        };
        self.try_bind_ready(caller, pid, resolved).await
    }

    /// Best-effort exact bind emitted alongside `browser_prepare` once ready.
    /// Never probes tab visibility (avoiding unexpected extra CDP attaches for
    /// callers that follow up with `get_browser_state`) and never weakens
    /// `get_browser_state` manifest, policy, or host consent gates.
    async fn try_bind_ready(
        &self,
        caller: &Caller,
        pid: i64,
        window_id: u64,
    ) -> Option<Arc<Target>> {
        let context = current_dispatch_authorization_context();
        if self.has_non_manifest_consent_boundary(caller, pid, context.as_deref()) {
            return None;
        }
        if !self
            .can_emit_additive_target(caller, pid, window_id, context.as_deref())
            .await
        {
            return None;
        }
        self.bind_inner(caller, pid, window_id, None, false)
            .await
            .ok()
    }

    /// Whether the active capability manifest permits launching an isolated
    /// browser with `profile` (defense in depth alongside `ToolRegistry`).
    fn authorize_isolated(&self, profile: &IsolatedProfile) -> Result<(), BrowserRefusal> {
        let Some(context) = current_dispatch_authorization_context() else {
            return Ok(());
        };
        let refuse = |message| BrowserRefusal::new(Code::BrowserConsentRequired, message);
        let manifest = match context.capability_manifest() {
            Some(manifest) => manifest,
            None if context.mode() == PermissionMode::Bounded => {
                return Err(refuse(
                    "bounded mode needs an approved capability manifest".to_owned(),
                ));
            }
            None => return Ok(()),
        };
        let mode = match profile {
            IsolatedProfile::IsolatedNew => "isolated_new",
            IsolatedProfile::IsolatedNamed { .. } => "isolated_named",
        };
        manifest
            .authorize_call(
                "browser_prepare",
                &json!({"allow_launch": true, "profile": {"mode": mode}}),
            )
            .map_err(refuse)
    }

    /// Whether the runtime lets this session use a person's own profile.
    /// Returns the mode when the embedding host must be asked first.
    fn authorize_existing(
        &self,
        pid: i64,
        window_id: u64,
    ) -> Result<Option<PermissionMode>, BrowserRefusal> {
        let refuse = |message| BrowserRefusal::new(Code::BrowserConsentRequired, message);
        let context = current_dispatch_authorization_context();
        let mode = match &context {
            Some(context) => context.mode(),
            None => crate::authorization::configured_permission_mode()
                .map_err(|error| refuse(format!("permission mode is unavailable: {error}")))?,
        };
        match mode {
            PermissionMode::Unrestricted => Ok(None),
            PermissionMode::Bounded => {
                let manifest = context.as_ref().and_then(|c| c.capability_manifest());
                let call = json!({"pid":pid, "window_id":window_id,
                    "strategy":{"kind":"existing_profile"}});
                manifest
                    .ok_or_else(|| "bounded mode needs an approved capability manifest".to_owned())
                    .and_then(|manifest| manifest.authorize_call("browser_prepare", &call))
                    .map_err(refuse)?;
                Ok(None)
            }
            PermissionMode::Standard if launch_grant_enabled("existing_profile") => Ok(None),
            PermissionMode::Standard if self.broker.provider_id().is_some() => Ok(Some(mode)),
            PermissionMode::Standard => Err(refuse(
                "attaching to the user's own browser needs --grant existing-profile or an \
                 embedding authorization host, and the running driver has neither. The person who \
                 owns this computer can stop it (cua-driver stop) and add the grant to the \
                 cua-driver mcp command in the MCP client configuration"
                    .to_owned(),
            )
            .with_detail(json!({
                "reason": "launch_grant_required",
                "launch_grant": "existing-profile",
                "permission_mode": mode.as_str(),
            }))),
        }
    }

    fn shared(&self, url: &str) -> Option<Arc<CdpConnection>> {
        let state = self.state.lock().unwrap();
        let route = state
            .routes
            .iter()
            .find(|r| r.url == url && !r.conn.is_closed())?;
        Some(route.conn.clone())
    }

    async fn connect(
        &self,
        url: &str,
        limit: Duration,
    ) -> Result<Arc<CdpConnection>, BrowserRefusal> {
        let _dialing = self.dialing.lock().await;
        if let Some(conn) = self.shared(url) {
            return Ok(conn);
        }
        let error = match CdpConnection::connect_within(url, limit).await {
            Ok(conn) => return Ok(Arc::new(conn)),
            Err(error) => error,
        };
        Err(if declined(&error) {
            BrowserRefusal::new(
                Code::BrowserConsentRevoked,
                "the browser's remote-debugging prompt was declined",
            )
        } else if error.is::<tokio::time::error::Elapsed>() {
            BrowserRefusal::new(
                Code::BrowserConsentRequired,
                "nobody answered the browser's \"Allow remote debugging?\" prompt in time",
            )
            .with_detail(json!({"reason":"browser_consent_unanswered"}))
        } else {
            BrowserRefusal::new(
                Code::BrowserRequiresSetup,
                format!("the browser's DevTools endpoint did not accept a connection: {error}"),
            )
        })
    }

    /// Connect to an Electron app that already offers an endpoint.
    async fn attach_embedded(
        &self,
        caller: &Caller,
        pid: i64,
        process: &BrowserProcess,
    ) -> Result<Option<(Arc<CdpConnection>, EndpointAccessClass)>, BrowserRefusal> {
        let found = endpoint::discover(self.platform.as_ref(), pid, process).await;
        let Endpoint::Open(url) = found else {
            return Ok(None);
        };
        let conn = self.connect(&url, DIAL_TIMEOUT).await?;
        let access = EndpointAccessClass::EmbeddedApplication;
        self.add_route(caller, pid, access, url, conn.clone(), None);
        Ok(Some((conn, access)))
    }

    async fn cdp_process(&self, pid: i64) -> Result<BrowserProcess, BrowserRefusal> {
        let process = self.platform.process(pid).await?;
        let class = &process.classification;
        if class.process_role == BrowserProcessRole::Helper {
            return Err(BrowserRefusal::wrong_target(
                "that pid is a renderer or helper. Use the browser's main process",
            ));
        }
        if !class.supports_cdp() {
            return Err(BrowserRefusal::route_unavailable(match class.engine {
                BrowserEngineFamily::Gecko => "Firefox offers no DevTools endpoint to attach to",
                BrowserEngineFamily::Webkit => "Safari offers no DevTools endpoint to attach to",
                _ => "that process is not a Chromium browser or Electron app",
            })
            .with_detail(json!({"engine_family":class.engine, "product":class.product_kind})));
        }
        Ok(process)
    }

    // ── Binding a native window ─────────────────────────────────────────

    async fn window(&self, pid: i64, id: u64) -> Result<(NativeWindow, bool), BrowserRefusal> {
        let mut windows = self.platform.windows(pid).await?;
        let alone = windows.len() == 1;
        let position = windows
            .iter()
            .position(|window| window.id == id)
            .ok_or_else(|| {
                BrowserRefusal::wrong_target(format!("window {id} is not a window of pid {pid}"))
            })?;
        Ok((windows.swap_remove(position), alone))
    }

    /// Bind a window and list its tabs. Binding it again keeps the ids of the
    /// target and of the tabs still in it.
    pub(super) async fn bind(
        &self,
        caller: &Caller,
        pid: i64,
        window_id: u64,
        refresh: Option<&str>,
    ) -> Result<Arc<Target>, BrowserRefusal> {
        let allow_visibility_probe = current_dispatch_authorization_context()
            .as_ref()
            .and_then(|c| c.capability_manifest())
            .is_none();
        self.bind_inner(caller, pid, window_id, refresh, allow_visibility_probe)
            .await
    }

    async fn bind_inner(
        &self,
        caller: &Caller,
        pid: i64,
        window_id: u64,
        refresh: Option<&str>,
        allow_visibility_probe: bool,
    ) -> Result<Arc<Target>, BrowserRefusal> {
        if let Some(id) = refresh {
            let target = self.target(&caller.session, id)?;
            if (target.pid, target.window_id) != (pid, window_id) {
                let message = format!("target {id} is bound to another window");
                return Err(BrowserRefusal::wrong_target(message));
            }
        }
        let (native, alone) = self.window(pid, window_id).await?;
        let (conn, access) = match self.route(caller, pid) {
            Some(route) => route,
            None => {
                let process = self.cdp_process(pid).await?;
                let role = process.classification.process_role;
                if role != BrowserProcessRole::EmbeddedApplication {
                    return Err(self.not_attached(
                        &caller.session,
                        pid,
                        window_id,
                        &process.classification,
                    ));
                }
                let attached = self.attach_embedded(caller, pid, &process).await?;
                attached.ok_or_else(|| embedded_app_closed(&caller.session, pid))?
            }
        };
        let (pages, active) = resolve_pages(&conn, &native, alone, allow_visibility_probe).await?;
        let mut state = self.state.lock().unwrap();
        let previous = state.targets.values().find(|target| {
            target.session == caller.session
                && target.window_id == window_id
                && Arc::ptr_eq(&target.conn, &conn)
        });
        let tabs = pages.iter().enumerate().map(|(index, page)| Tab {
            tab_id: previous
                .and_then(|target| target.tabs.iter().find(|tab| tab.page == page.id))
                .map(|tab| tab.tab_id.clone())
                .unwrap_or_else(|| format!("tab-{}", uuid::Uuid::new_v4())),
            title: page.title.clone(),
            url: page.url.clone(),
            active: active.map(|active| active == index),
            page: page.id.clone(),
        });
        let target = Arc::new(Target {
            tabs: tabs.collect(),
            id: previous.map_or_else(|| format!("bt-{}", uuid::Uuid::new_v4()), |t| t.id.clone()),
            session: caller.session.clone(),
            pid,
            window_id,
            native_title: native.title,
            access,
            embedded: pages[0].window.is_none(),
            conn,
        });
        state.targets.insert(target.id.clone(), target.clone());
        Ok(target)
    }

    /// The URL of the document a tab shows now.
    pub(super) async fn live_url(
        &self,
        target: &Target,
        tab: &Tab,
    ) -> Result<String, BrowserRefusal> {
        // The renderer knows the committed document, but a dialog blocks it.
        // The document cannot change then, so the browser's record will do.
        let (conn, page) = (&target.conn, tab.page.as_str());
        let reply = async {
            let session = conn.page_session(page).await?;
            if conn.pages().dialog(page).is_some() {
                let info = json!({"targetId":page});
                let mut info = conn.call(None, "Target.getTargetInfo", info).await?;
                return anyhow::Ok(info["targetInfo"]["url"].take());
            }
            let epoch = conn.pages().epoch(page);
            let read = || conn.call(Some(&session), "Page.getFrameTree", json!({}));
            let mut tree = read().await?;
            // A tab that just opened has no address until its first document
            // commits.
            if tree["frameTree"]["frame"]["url"] == "" {
                conn.pages().settled(page, epoch).await;
                tree = read().await?;
            }
            Ok(tree["frameTree"]["frame"]["url"].take())
        };
        match reply.await {
            Ok(Value::String(url)) if !url.is_empty() => Ok(url),
            _ => Err(BrowserRefusal::new(
                Code::BrowserOriginOutsideScope,
                "the tab's current address could not be read",
            )),
        }
    }

    /// Refuse a tab that shows a page the session's manifest does not allow.
    pub(super) async fn authorize_origin(
        &self,
        target: &Target,
        tab: &Tab,
    ) -> Result<(), BrowserRefusal> {
        let context = current_dispatch_authorization_context();
        let Some(manifest) = context.as_ref().and_then(|c| c.capability_manifest()) else {
            return Ok(());
        };
        let url = self.live_url(target, tab).await?;
        manifest
            .authorize_browser_url(&url)
            .map_err(|error| BrowserRefusal::new(Code::BrowserOriginOutsideScope, error))
    }

    /// Gate-aware refusal when `get_browser_state` sees an unattached browser.
    /// Never probes the profile directory, connects to CDP, or requests consent.
    fn not_attached(
        &self,
        session: &str,
        pid: i64,
        window_id: u64,
        class: &BrowserClassification,
    ) -> BrowserRefusal {
        let page = remote_debugging_settings_page(class);
        let isolated_call = json!({
            "tool": "browser_prepare",
            "arguments": {
                "pid": pid,
                "session": session,
                "allow_launch": true,
                "profile": {"mode": "isolated_new"}
            }
        });
        let native_call = json!({
            "tool": "get_window_state",
            "arguments": {
                "pid": pid,
                "window_id": window_id,
                "session": session
            }
        });
        let alternatives = json!([isolated_call, native_call]);
        match self.authorize_existing(pid, window_id) {
            Ok(_) => BrowserRefusal::new(
                Code::BrowserConsentRequired,
                format!(
                    "Cua is not attached to this browser window yet. Make the browser_prepare call \
                     in detail.next_call to attach (requires remote debugging on at {page}). It \
                     attaches, or refuses with nothing changed and says why. Alternatively, call \
                     browser_prepare with allow_launch:true and profile {{\"mode\":\"isolated_new\"}} \
                     for a separate browser, or fall back to get_window_state (or computer in \
                     packed MCP). Do not switch to desktop pointer tools for this page: they move \
                     the user's pointer."
                ),
            )
            .with_detail(json!({
                "next_call": {
                    "tool": "browser_prepare",
                    "arguments": {
                        "pid": pid,
                        "window_id": window_id,
                        "session": session,
                        "strategy": {"kind": "existing_profile"}
                    }
                },
                "settings_page": page,
                "alternatives": alternatives,
            })),
            Err(auth_refusal)
                if auth_refusal
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["reason"].as_str())
                    == Some("launch_grant_required") =>
            {
                let mode = auth_refusal
                    .detail
                    .as_ref()
                    .and_then(|detail| detail["permission_mode"].as_str())
                    .unwrap_or("standard");
                BrowserRefusal::new(
                    Code::BrowserConsentRequired,
                    format!(
                        "Cua is not attached to this browser window, and attaching to the user's \
                         own browser needs --grant existing-profile or an embedding authorization \
                         host, and the running driver has neither. To attach to it, stop the \
                         driver (cua-driver stop), restart it with --grant existing-profile, and \
                         turn remote debugging on at {page}. Otherwise, call browser_prepare with \
                         allow_launch:true and profile {{\"mode\":\"isolated_new\"}} for a \
                         separate browser, or fall back to get_window_state (or computer in \
                         packed MCP). Do not switch to desktop pointer tools for this page: they \
                         move the user's pointer."
                    ),
                )
                .with_detail(json!({
                    "reason": "launch_grant_required",
                    "launch_grant": "existing-profile",
                    "permission_mode": mode,
                    "settings_page": page,
                    "alternatives": alternatives,
                }))
            }
            Err(auth_refusal) => BrowserRefusal::new(
                Code::BrowserConsentRequired,
                format!(
                    "Cua is not attached to this browser window, and existing-profile attachment \
                     is not authorized: {}. Launch a separate browser with allow_launch:true and \
                     profile {{\"mode\":\"isolated_new\"}}, or fall back to get_window_state (or \
                     computer in packed MCP). Attaching to an existing profile also requires \
                     remote debugging on at {page}. Do not switch to desktop pointer tools for \
                     this page: they move the user's pointer.",
                    auth_refusal.message
                ),
            )
            .with_detail(json!({
                "reason": "existing_profile_not_authorized",
                "settings_page": page,
                "alternatives": alternatives,
            })),
        }
    }
}

// ── Matching browser pages to a native window ───────────────────────────

#[derive(Debug, Clone)]
struct Page {
    id: String,
    title: String,
    url: String,
    window: Option<(i64, Rect)>,
    /// `Some(true)` when `document.visibilityState === 'visible'` was observed,
    /// `Some(false)` when observed hidden, `None` when not probed or unknown.
    visible: Option<bool>,
}

async fn list_pages(conn: &CdpConnection) -> Result<Vec<Page>, BrowserRefusal> {
    let failed = |error: anyhow::Error| BrowserRefusal::route_unavailable(error.to_string());
    let mut reply = conn
        .call(None, "Target.getTargets", json!({}))
        .await
        .map_err(failed)?;
    let targets: Vec<Value> = match reply["targetInfos"].take() {
        Value::Array(targets) => targets,
        _ => Vec::new(),
    };
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let pages = targets
        .iter()
        .filter(|info| info["type"] == "page" && !text(&info["url"]).starts_with("devtools://"))
        .map(|info| async move {
            let id = json!({"targetId":info["targetId"]});
            let window = match conn.call(None, "Browser.getWindowForTarget", id).await {
                Ok(reply) => {
                    let side = |name: &str| reply["bounds"][name].as_f64().unwrap_or_default();
                    let bounds = Rect {
                        x: side("left"),
                        y: side("top"),
                        width: side("width"),
                        height: side("height"),
                    };
                    Some((reply["windowId"].as_i64().unwrap_or_default(), bounds))
                }
                // Electron does not implement this command.
                Err(error) if error.to_string().contains("(-32601)") => None,
                // A side panel or a page that just closed is in no window.
                Err(error) if error.to_string().contains("(-32000)") => return Ok(None),
                Err(error) => return Err(error),
            };
            Ok(Some(Page {
                id: text(&info["targetId"]),
                title: text(&info["title"]),
                url: text(&info["url"]),
                window,
                visible: None,
            }))
        });
    let pages: Result<Vec<_>, _> = join_all(pages).await.into_iter().collect();
    Ok(pages.map_err(failed)?.into_iter().flatten().collect())
}

/// Whether a native window title shows this page's title. Some browsers add
/// text around it and some shorten its middle.
fn shows(native: &str, page: &str) -> bool {
    let plain = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let (native, page) = (plain(native), plain(page));
    if page.is_empty() {
        return false;
    }
    native.contains(&page)
        || native.split_once('…').is_some_and(|(head, tail)| {
            let head = head.rsplit(": ").next().unwrap_or(head);
            head.chars().count() >= 8
                && tail.chars().count() >= 8
                && page.starts_with(head)
                && page.ends_with(tail)
        })
}

/// Group pages into candidate CDP windows matching `native` by bounds, then
/// title, then active/visible tab signal (only ruling out windows whose
/// matching tabs are confirmed hidden).
fn candidate_windows(native: &NativeWindow, alone: bool, pages: Vec<Page>) -> Vec<Vec<Page>> {
    let mut windows: Vec<Vec<Page>> = Vec::new();
    for page in pages {
        let id = page.window.map(|(id, _)| id);
        let same = |window: &&mut Vec<Page>| id.is_some() && window[0].window.map(|w| w.0) == id;
        match windows.iter_mut().find(same) {
            Some(window) => window.push(page),
            None => windows.push(vec![page]),
        }
    }
    let near = |window: &Vec<Page>| {
        window[0]
            .window
            .is_some_and(|(_, at)| at.near(&native.bounds))
    };
    let located = windows.iter().any(near);
    if located {
        windows.retain(near);
    }
    let titled = |window: &Vec<Page>| window.iter().any(|page| shows(&native.title, &page.title));
    if windows.len() > 1 || !(located || alone) {
        windows.retain(titled);
    }
    if windows.len() > 1 {
        let any_visible_match = windows.iter().any(|window| {
            window
                .iter()
                .any(|page| page.visible == Some(true) && shows(&native.title, &page.title))
        });
        let narrowed: Vec<Vec<Page>> = windows
            .iter()
            .filter(|window| {
                let all_matches_hidden = window
                    .iter()
                    .filter(|page| shows(&native.title, &page.title))
                    .all(|page| page.visible == Some(false));
                if !all_matches_hidden {
                    return true;
                }
                let shows_other_visible = window
                    .iter()
                    .any(|page| page.visible == Some(true) && !shows(&native.title, &page.title));
                !(any_visible_match || shows_other_visible)
            })
            .cloned()
            .collect();
        if !narrowed.is_empty() {
            windows = narrowed;
        }
    }
    windows
}

fn pick_window(mut windows: Vec<Vec<Page>>) -> Result<Vec<Page>, BrowserRefusal> {
    match windows.len() {
        1 => Ok(windows.remove(0)),
        0 => Err(BrowserRefusal::wrong_target(
            "no page of this browser matches that window",
        )),
        count => Err(BrowserRefusal::new(
            Code::BrowserBindingAmbiguous,
            format!("{count} browser windows match that window's title"),
        )),
    }
}

/// The pages of the one browser window that is `native`.
#[cfg(test)]
fn pages_in(
    native: &NativeWindow,
    alone: bool,
    pages: Vec<Page>,
) -> Result<Vec<Page>, BrowserRefusal> {
    pick_window(candidate_windows(native, alone, pages))
}

/// Read `document.visibilityState === 'visible'` for one page without leaving
/// an extra flattened session attached or blocking behind a JS dialog.
async fn probe_visibility(conn: &CdpConnection, target: &str) -> Option<bool> {
    if conn.pages().dialog(target).is_some() {
        return None;
    }
    let (session, temporary, _turn) = match conn.pages().session(target) {
        Some(session) => {
            let commands = conn.pages().commands(target);
            let turn = tokio::time::timeout(VISIBILITY_TIMEOUT, commands.lock_owned())
                .await
                .ok()?;
            if conn.pages().dialog(target).is_some() {
                return None;
            }
            (session, false, Some(turn))
        }
        None => {
            let params = json!({"targetId": target, "flatten": true});
            let reply = conn
                .call_with_timeout(None, "Target.attachToTarget", params, VISIBILITY_TIMEOUT)
                .await
                .ok()?;
            let session = reply["sessionId"]
                .as_str()
                .filter(|id| !id.is_empty())?
                .to_owned();
            (session, true, None)
        }
    };
    let eval = conn
        .call_with_timeout(
            Some(&session),
            "Runtime.evaluate",
            json!({
                "expression": "document.visibilityState === 'visible'",
                "returnByValue": true,
                "includeCommandLineAPI": false,
                "awaitPromise": false,
                "userGesture": false,
                "silent": true,
                "timeout": VISIBILITY_TIMEOUT.as_millis() as u64,
            }),
            VISIBILITY_TIMEOUT,
        )
        .await;
    if temporary {
        let _ = conn
            .call_with_timeout(
                None,
                "Target.detachFromTarget",
                json!({"sessionId": session}),
                VISIBILITY_TIMEOUT,
            )
            .await;
    }
    let reply = eval.ok()?;
    if reply.get("exceptionDetails").is_some() {
        return None;
    }
    reply["result"]["value"].as_bool()
}

async fn apply_visibility(conn: &CdpConnection, pages: &mut [Page], ids: &[String]) {
    if ids.is_empty() || ids.len() > MAX_VISIBILITY_PROBE_TABS {
        return;
    }
    let mut results = HashMap::with_capacity(ids.len());
    for chunk in ids.chunks(VISIBILITY_PROBE_CONCURRENCY) {
        let batch = join_all(chunk.iter().map(|id| async move {
            probe_visibility(conn, id)
                .await
                .map(|visible| (id.clone(), visible))
        }))
        .await;
        results.extend(batch.into_iter().flatten());
    }
    for page in pages {
        if let Some(&visible) = results.get(&page.id) {
            page.visible = Some(visible);
        }
    }
}

/// Resolve the single CDP window and its active tab, probing tab visibility
/// only when allowed (no active capability manifest) and bounds and title alone
/// leave more than one window or active tab.
async fn resolve_pages(
    conn: &CdpConnection,
    native: &NativeWindow,
    alone: bool,
    allow_visibility_probe: bool,
) -> Result<(Vec<Page>, Option<usize>), BrowserRefusal> {
    let mut pages = list_pages(conn).await?;
    let mut candidates = candidate_windows(native, alone, pages.clone());
    if allow_visibility_probe && candidates.len() > 1 {
        let ids: Vec<String> = candidates
            .iter()
            .flatten()
            .filter(|page| page.visible.is_none() && shows(&native.title, &page.title))
            .map(|page| page.id.clone())
            .collect();
        apply_visibility(conn, &mut pages, &ids).await;
        candidates = candidate_windows(native, alone, pages.clone());
    }
    if allow_visibility_probe && candidates.len() > 1 {
        let any_visible_match = candidates
            .iter()
            .flatten()
            .any(|page| page.visible == Some(true) && shows(&native.title, &page.title));
        if !any_visible_match {
            // An occluded window can report every tab hidden while a visible
            // sibling displays a different tab; probe remaining tabs to check.
            let ids: Vec<String> = candidates
                .iter()
                .flatten()
                .filter(|page| page.visible.is_none())
                .map(|page| page.id.clone())
                .collect();
            apply_visibility(conn, &mut pages, &ids).await;
            candidates = candidate_windows(native, alone, pages);
        }
    }
    let mut window = pick_window(candidates)?;
    let mut active = active_page(&native.title, &window);
    if allow_visibility_probe && active.is_none() && window.len() > 1 {
        let mut ids: Vec<String> = window
            .iter()
            .filter(|page| page.visible.is_none() && shows(&native.title, &page.title))
            .map(|page| page.id.clone())
            .collect();
        if ids.is_empty() && !window.iter().any(|page| shows(&native.title, &page.title)) {
            ids = window
                .iter()
                .filter(|page| page.visible.is_none())
                .map(|page| page.id.clone())
                .collect();
        }
        apply_visibility(conn, &mut window, &ids).await;
        active = active_page(&native.title, &window);
    }
    Ok((window, active))
}

/// The position of the page the window shows: prefers the unique visible tab
/// when known, then falls back to the longest uniquely matched title.
fn active_page(native: &str, pages: &[Page]) -> Option<usize> {
    if pages.len() == 1 {
        return Some(0);
    }
    let visible: Vec<usize> = pages
        .iter()
        .enumerate()
        .filter(|(_, page)| page.visible == Some(true))
        .map(|(index, _)| index)
        .collect();
    if visible.len() == 1 {
        return Some(visible[0]);
    }
    let candidates: Vec<usize> = if visible.is_empty() {
        (0..pages.len()).collect()
    } else {
        visible
    };
    let shown = |index: usize| shows(native, &pages[index].title);
    let longest = candidates
        .iter()
        .copied()
        .filter(|&index| shown(index))
        .map(|index| pages[index].title.len())
        .max()?;
    let mut matches = candidates
        .iter()
        .copied()
        .filter(|&index| pages[index].title.len() == longest && shown(index));
    let index = matches.next()?;
    matches.next().is_none().then_some(index)
}

// ── Refusals that name the next step ────────────────────────────────────

fn remote_debugging_settings_page(class: &BrowserClassification) -> String {
    let scheme = match class.product_kind {
        BrowserProduct::MicrosoftEdge => "edge",
        BrowserProduct::Brave => "brave",
        BrowserProduct::Helium => "helium",
        BrowserProduct::Vivaldi => "vivaldi",
        BrowserProduct::Opera => "opera",
        BrowserProduct::Dia => "dia",
        _ => "chrome",
    };
    format!("{scheme}://inspect/#remote-debugging")
}

fn embedded_app_closed(session: &str, pid: i64) -> BrowserRefusal {
    BrowserRefusal::new(
        Code::BrowserRequiresSetup,
        format!(
            "pid {pid} is an Electron app with no DevTools endpoint. The browser_prepare call in \
             detail.next_call launches a separate copy on a fresh profile. To use the user's own \
             instance, it must be restarted with --remote-debugging-port=0; only the user can \
             decide that."
        ),
    )
    .with_detail(json!({
        "reason": "embedded_application_endpoint_closed",
        "next_call": {"tool":"browser_prepare", "arguments":{
            "pid":pid, "session":session, "allow_launch":true, "profile":{"mode":"isolated_new"}
        }},
    }))
}

fn remote_debugging_off(class: &BrowserClassification) -> BrowserRefusal {
    if class.process_role == BrowserProcessRole::EmbeddedApplication {
        return BrowserRefusal::new(
            Code::BrowserRequiresSetup,
            "this Electron app has no DevTools endpoint. Only restarting it with \
             --remote-debugging-port=0 opens one",
        )
        .with_detail(json!({"reason":"embedded_application_endpoint_closed"}));
    }
    let page = remote_debugging_settings_page(class);
    BrowserRefusal::new(
        Code::BrowserRequiresSetup,
        format!(
            "remote debugging is off in this browser. Ask the user to turn it on at \
             {page} and retry, or call browser_prepare with \
             allow_launch:true and profile {{\"mode\":\"isolated_new\"}} for a separate browser. \
             Nothing was changed."
        ),
    )
    .with_detail(json!({"reason":"remote_debugging_off", "settings_page":page}))
}

fn profile_unreadable() -> BrowserRefusal {
    BrowserRefusal::new(
        Code::BrowserRequiresSetup,
        "the system does not let the driver read this browser's profile folder, which names its \
         DevTools endpoint. On macOS, ask the user to give the driver Full Disk Access in System \
         Settings, or launch a separate browser with profile {\"mode\":\"isolated_new\"}",
    )
    .with_detail(json!({"reason":"browser_profile_unreadable"}))
}

fn prompt_needs_foreground(pid: i64) -> BrowserRefusal {
    BrowserRefusal::new(
        Code::BackgroundUnavailable,
        "the browser shows its remote-debugging prompt in front of other apps, so attaching now \
         would interrupt the user. Nothing was changed. Use get_window_state and the \
         accessibility tree instead, or retry with delivery_mode:\"foreground\" when the user \
         agreed or nobody is using this screen.",
    )
    .with_detail(json!({
        "reason": "prompt_needs_foreground",
        "browser_pid": pid,
        "alternative_delivery_mode": "foreground",
        "visible_effects": false,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(x: f64) -> Rect {
        Rect {
            x,
            y: 0.0,
            width: 800.0,
            height: 600.0,
        }
    }

    fn native(title: &str) -> NativeWindow {
        NativeWindow {
            id: 1,
            title: title.into(),
            bounds: at(0.0),
        }
    }

    fn page(title: &str, window: Option<(i64, Rect)>) -> Page {
        Page {
            id: title.into(),
            title: title.into(),
            url: String::new(),
            window,
            visible: None,
        }
    }

    fn page_vis(id: &str, title: &str, window: Option<(i64, Rect)>, visible: Option<bool>) -> Page {
        Page {
            id: id.into(),
            title: title.into(),
            url: String::new(),
            window,
            visible,
        }
    }

    fn matched(native: &NativeWindow, alone: bool, pages: &[Page]) -> Result<String, Code> {
        pages_in(native, alone, pages.to_vec())
            .map(|pages| {
                pages
                    .into_iter()
                    .map(|page| page.title)
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .map_err(|refusal| refusal.code)
    }

    #[test]
    fn a_window_is_matched_by_place_then_title() {
        let [near, far] = [Some((1, at(4.0))), Some((2, at(300.0)))];
        let pages = [page("Inbox", near), page("Docs", near), page("News", far)];
        assert_eq!(
            matched(&native("News"), false, &pages).unwrap(),
            "Inbox,Docs"
        );
        // Two windows in one place are told apart by title.
        let stacked = [page("Inbox", near), page("News", Some((2, at(0.0))))];
        assert_eq!(
            matched(&native("News - Chrome"), false, &stacked).unwrap(),
            "News"
        );
        let same = [page("News", near), page("News", Some((2, at(0.0))))];
        let twins = matched(&native("News"), false, &same);
        assert_eq!(twins, Err(Code::BrowserBindingAmbiguous));
        // A window server that reports other bounds leaves the title.
        let moved = [page("Inbox", far)];
        assert_eq!(matched(&native("Inbox"), false, &moved).unwrap(), "Inbox");
        assert_eq!(matched(&native(""), true, &moved).unwrap(), "Inbox");
        let unrelated = matched(&native("Mail"), false, &moved);
        assert_eq!(unrelated, Err(Code::BrowserWrongTargetRefused));
    }

    #[test]
    fn electron_pages_are_separate_windows() {
        let pages = [page("Editor", None), page("Settings", None)];
        assert_eq!(
            matched(&native("Settings"), false, &pages).unwrap(),
            "Settings"
        );
        let neither = matched(&native("Editor + Settings"), true, &pages);
        assert_eq!(neither, Err(Code::BrowserBindingAmbiguous));
    }

    #[test]
    fn a_title_is_recognised_inside_decoration_and_shortening() {
        assert!(shows("Inbox  (3) - Google Chrome", "Inbox (3)"));
        assert!(shows(
            "Work: A long quart…rterly report",
            "A long quarterly quarterly report"
        ));
        assert!(!shows("Work: A…t", "A long quarterly report"));
        assert!(!shows("Google Chrome", ""));
    }

    #[test]
    fn the_active_tab_is_the_longest_title_shown_once() {
        let pages = |titles: &[&str]| titles.iter().map(|t| page(t, None)).collect::<Vec<_>>();
        let active = |native, titles| active_page(native, &pages(titles));
        assert_eq!(
            active("Mail settings - Chrome", &["Mail", "Mail settings"]),
            Some(1)
        );
        assert_eq!(active("Mail - Chrome", &["Mail", "Mail"]), None);
        assert_eq!(active("Chrome", &["Mail", "Docs"]), None);
        assert_eq!(active("", &["Mail"]), Some(0));
    }

    #[test]
    fn same_bounds_windows_disambiguate_by_active_visible_tab() {
        let win_a = Some((1, at(0.0)));
        let win_b = Some((2, at(0.0)));
        // Window A displays Inbox; Window B has Inbox in an inactive background tab.
        let pages = [
            page_vis("a1", "Inbox", win_a, Some(true)),
            page_vis("a2", "Notes", win_a, Some(false)),
            page_vis("b1", "Inbox", win_b, Some(false)),
            page_vis("b2", "Docs", win_b, Some(true)),
        ];
        assert_eq!(
            matched(&native("Inbox - Google Chrome"), false, &pages).unwrap(),
            "Inbox,Notes"
        );
        // Only the title-matching tabs probed (non-matching tabs stay None).
        let partial = [
            page_vis("a1", "Inbox", win_a, Some(true)),
            page_vis("a2", "Notes", win_a, None),
            page_vis("b1", "Inbox", win_b, Some(false)),
            page_vis("b2", "Docs", win_b, None),
        ];
        assert_eq!(
            matched(&native("Inbox - Google Chrome"), false, &partial).unwrap(),
            "Inbox,Notes"
        );
        // Occluded Window A has all tabs hidden while Window B visibly shows Docs.
        let occluded = [
            page_vis("a1", "Inbox", win_a, Some(false)),
            page_vis("a2", "Notes", win_a, Some(false)),
            page_vis("b1", "Inbox", win_b, Some(false)),
            page_vis("b2", "Docs", win_b, Some(true)),
        ];
        assert_eq!(
            matched(&native("Inbox - Google Chrome"), false, &occluded).unwrap(),
            "Inbox,Notes"
        );
        // Both windows visibly showing Inbox remain ambiguous.
        let both_visible = [
            page_vis("a1", "Inbox", win_a, Some(true)),
            page_vis("b1", "Inbox", win_b, Some(true)),
        ];
        assert_eq!(
            matched(&native("Inbox"), false, &both_visible),
            Err(Code::BrowserBindingAmbiguous)
        );
        // Unknown visibility on Window B fails closed instead of guessing Window A.
        let unknown_sibling = [
            page_vis("a1", "Inbox", win_a, Some(true)),
            page_vis("b1", "Inbox", win_b, None),
        ];
        assert_eq!(
            matched(&native("Inbox"), false, &unknown_sibling),
            Err(Code::BrowserBindingAmbiguous)
        );
    }

    #[test]
    fn active_page_prefers_unique_visible_tab_before_title_fallback() {
        let dup_visible = [
            page_vis("t1", "Mail", None, Some(false)),
            page_vis("t2", "Mail", None, Some(true)),
        ];
        assert_eq!(active_page("Mail - Chrome", &dup_visible), Some(1));
        let occluded = [
            page_vis("t1", "Mail", None, Some(false)),
            page_vis("t2", "Docs", None, Some(false)),
        ];
        assert_eq!(active_page("Docs - Chrome", &occluded), Some(1));
        let visible_without_title = [
            page_vis("t1", "Mail", None, Some(true)),
            page_vis("t2", "Docs", None, Some(false)),
        ];
        assert_eq!(
            active_page("Google Chrome", &visible_without_title),
            Some(0)
        );
    }

    #[tokio::test]
    async fn apply_visibility_skips_above_cap_and_bounds_concurrency() {
        use super::super::mock_cdp::{MockCdpServer, MockReply};
        use std::sync::atomic::{AtomicUsize, Ordering};

        let attach_calls = Arc::new(AtomicUsize::new(0));
        let eval_calls = Arc::new(AtomicUsize::new(0));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let max_in_flight = Arc::new(AtomicUsize::new(0));
        let (a, e, cur, peak) = (
            attach_calls.clone(),
            eval_calls.clone(),
            in_flight.clone(),
            max_in_flight.clone(),
        );
        let server = MockCdpServer::start(Arc::new(move |call| match call.method.as_str() {
            "Target.attachToTarget" => {
                a.fetch_add(1, Ordering::SeqCst);
                let active = cur.fetch_add(1, Ordering::SeqCst) + 1;
                peak.fetch_max(active, Ordering::SeqCst);
                let target = call.params["targetId"].as_str().unwrap();
                MockReply::ok(json!({"sessionId": format!("s-{target}")}))
            }
            "Runtime.evaluate" => {
                e.fetch_add(1, Ordering::SeqCst);
                let is_first = call.session_id.as_deref() == Some("s-t0");
                MockReply::ok(json!({"result": {"value": is_first}}))
            }
            "Target.detachFromTarget" => {
                cur.fetch_sub(1, Ordering::SeqCst);
                MockReply::ok(json!({}))
            }
            other => MockReply::method_not_found(other),
        }))
        .await;
        let conn = CdpConnection::connect(&server.ws_url()).await.unwrap();

        let make_pages = |count: usize| -> (Vec<Page>, Vec<String>) {
            let pages: Vec<Page> = (0..count)
                .map(|i| page_vis(&format!("t{i}"), "Tab", Some((1, at(0.0))), None))
                .collect();
            let ids = pages.iter().map(|p| p.id.clone()).collect();
            (pages, ids)
        };

        // Above the 32-tab cap: skip probing completely and fail closed (visible stays None).
        let (mut over_pages, over_ids) = make_pages(MAX_VISIBILITY_PROBE_TABS + 1);
        apply_visibility(&conn, &mut over_pages, &over_ids).await;
        assert_eq!(attach_calls.load(Ordering::SeqCst), 0);
        assert_eq!(eval_calls.load(Ordering::SeqCst), 0);
        assert!(over_pages.iter().all(|p| p.visible.is_none()));

        // At the 32-tab cap: probe in bounded chunks of at most 8 concurrent probes.
        let (mut at_pages, at_ids) = make_pages(MAX_VISIBILITY_PROBE_TABS);
        apply_visibility(&conn, &mut at_pages, &at_ids).await;
        assert_eq!(
            attach_calls.load(Ordering::SeqCst),
            MAX_VISIBILITY_PROBE_TABS
        );
        assert_eq!(eval_calls.load(Ordering::SeqCst), MAX_VISIBILITY_PROBE_TABS);
        assert!(
            max_in_flight.load(Ordering::SeqCst) <= VISIBILITY_PROBE_CONCURRENCY,
            "peak in-flight probes {} exceeded chunk cap {}",
            max_in_flight.load(Ordering::SeqCst),
            VISIBILITY_PROBE_CONCURRENCY
        );
        assert_eq!(in_flight.load(Ordering::SeqCst), 0);
        assert_eq!(at_pages[0].visible, Some(true));
        assert!(at_pages[1..].iter().all(|p| p.visible == Some(false)));
    }
}
