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

#[derive(Debug)]
pub(super) struct Prepared {
    pub action: PrepareAction,
    pub pid: i64,
    pub created_profile: bool,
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

    pub(super) async fn prepare(
        &self,
        request: PrepareRequest,
    ) -> Result<Prepared, BrowserRefusal> {
        if request.existing_profile {
            return self.attach_existing(request).await;
        }
        let mut executable = None;
        if let Some(pid) = request.pid {
            let ready = Prepared {
                action: PrepareAction::AlreadyPrepared,
                pid,
                created_profile: false,
            };
            if self.route(&request.caller, pid).is_some() {
                return Ok(ready);
            }
            let process = self.cdp_process(pid).await?;
            if process.classification.process_role == BrowserProcessRole::EmbeddedApplication
                && self
                    .attach_embedded(&request.caller, pid, &process)
                    .await?
                    .is_some()
            {
                return Ok(ready);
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
        Ok(Prepared {
            action: PrepareAction::LaunchedIsolatedBrowser,
            pid,
            created_profile,
        })
    }

    /// Attach to a browser that holds a person's own profile.
    async fn attach_existing(&self, request: PrepareRequest) -> Result<Prepared, BrowserRefusal> {
        let (pid, window_id) = match (request.pid, request.window_id, &request.profile) {
            (Some(pid), Some(window_id), None) if !request.allow_launch => (pid, window_id),
            _ => return Err(BrowserRefusal::new(
                Code::BrowserConsentRequired,
                "strategy existing_profile needs the pid and window_id of the running browser, \
                     and no profile or allow_launch",
            )),
        };
        let ask = self.authorize_existing(pid, window_id)?;
        let process = self.cdp_process(pid).await?;
        self.window(pid, window_id).await?;
        let attached = Prepared {
            action: PrepareAction::AttachedExistingProfile,
            pid,
            created_profile: false,
        };
        if self.route(&request.caller, pid).is_some() {
            return Ok(attached);
        }
        let product = process.classification.product_kind;
        let url = match endpoint::discover(self.platform.as_ref(), pid, &process).await {
            Endpoint::Open(url) => url,
            Endpoint::Closed => return Err(remote_debugging_off(&process.classification)),
            Endpoint::Unreadable => return Err(profile_unreadable()),
        };
        // A browser started with a debugging port accepts connections as they
        // come. One whose person turned debugging on asks about each.
        let prompts = !process
            .args
            .iter()
            .any(|arg| arg.starts_with("--remote-debugging-port"))
            && self.shared(&url).is_none();
        if prompts && !request.foreground && self.platform.prompt_activates(pid) {
            return Err(prompt_needs_foreground(pid));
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
        Ok(attached)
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
                    return Err(not_attached(&caller.session, pid, window_id));
                }
                let attached = self.attach_embedded(caller, pid, &process).await?;
                attached.ok_or_else(|| embedded_app_closed(&caller.session, pid))?
            }
        };
        let pages = pages_in(&native, alone, list_pages(&conn).await?)?;
        let mut state = self.state.lock().unwrap();
        let previous = state.targets.values().find(|target| {
            target.session == caller.session
                && target.window_id == window_id
                && Arc::ptr_eq(&target.conn, &conn)
        });
        let active = active_page(&native.title, &pages);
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
}

// ── Matching browser pages to a native window ───────────────────────────

#[derive(Debug, Clone)]
struct Page {
    id: String,
    title: String,
    url: String,
    window: Option<(i64, Rect)>,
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

/// The pages of the one browser window that is `native`.
fn pages_in(
    native: &NativeWindow,
    alone: bool,
    pages: Vec<Page>,
) -> Result<Vec<Page>, BrowserRefusal> {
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

/// The position of the page the window shows, when its title tells.
fn active_page(native: &str, pages: &[Page]) -> Option<usize> {
    if pages.len() == 1 {
        return Some(0);
    }
    let shown = |page: &&Page| shows(native, &page.title);
    let longest = pages.iter().filter(shown).map(|p| p.title.len()).max()?;
    let mut matches = pages
        .iter()
        .enumerate()
        .filter(|(_, page)| page.title.len() == longest && shown(page));
    let (index, _) = matches.next()?;
    matches.next().is_none().then_some(index)
}

// ── Refusals that name the next step ────────────────────────────────────

fn not_attached(session: &str, pid: i64, window_id: u64) -> BrowserRefusal {
    BrowserRefusal::new(
        Code::BrowserConsentRequired,
        "Cua is not attached to this browser window yet. Make the browser_prepare call in \
         detail.next_call. It attaches, or refuses with nothing changed and says why. Do not \
         switch to desktop pointer tools for this page: they move the user's pointer.",
    )
    .with_detail(json!({"next_call":{"tool":"browser_prepare", "arguments":{
        "pid":pid, "window_id":window_id, "session":session,
        "strategy":{"kind":"existing_profile"}
    }}}))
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
    let scheme = match class.product_kind {
        BrowserProduct::MicrosoftEdge => "edge",
        BrowserProduct::Brave => "brave",
        BrowserProduct::Helium => "helium",
        BrowserProduct::Vivaldi => "vivaldi",
        BrowserProduct::Opera => "opera",
        BrowserProduct::Dia => "dia",
        _ => "chrome",
    };
    let page = format!("{scheme}://inspect/#remote-debugging");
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
}
