// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Connects callers to browsers, and native windows to their tabs.
//!
//! A caller is detached from a browser until it has a [`BrowserSession`] for
//! it. That session is the whole state of the connection: its socket, its
//! windows and tabs, and the browser process when the driver started one. It
//! ends with the caller's session or when the socket closes. An open socket
//! proves its browser still runs, so commands re-check nothing about the
//! process.

use super::cdp::{self, CdpConnection, CdpError, DIAL_TIMEOUT};
use super::platform::*;
use crate::protocol::ToolResult;
use futures_util::future::join_all;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{ErrorKind, Read as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use BrowserRefusalCode as Code;

/// How long a person has to answer the browser's own debugging prompt.
const PROMPT_TIMEOUT: Duration = Duration::from_secs(120);
const READY_TIMEOUT: Duration = Duration::from_secs(20);
/// Chromium writes its port and WebSocket path to this file in its profile.
pub const ACTIVE_PORT: &str = "DevToolsActivePort";
const MAX_ACTIVE_PORT_BYTES: u64 = 4096;
/// Asking a tab whether it is visible must not hold up binding a window: each
/// answer has this long, few are asked at once, and many tabs are not asked.
const VISIBILITY_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_VISIBILITY_PROBE_TABS: usize = 32;
const VISIBILITY_PROBE_CONCURRENCY: usize = 8;

// ── Refusals ────────────────────────────────────────────────────────────

/// The closed, stable set of refusal codes the calling agent branches on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BrowserRefusalCode {
    /// Not a browser, or one without CDP.
    BrowserRouteUnavailable,
    /// The browser supports CDP but has no endpoint open.
    BrowserRequiresSetup,
    /// Several browser windows match the native window.
    BrowserBindingAmbiguous,
    /// The browser closed, or the target id is not one of this session's.
    BrowserBindingStale,
    /// The window or process is not the requested browser.
    BrowserWrongTargetRefused,
    /// The tab is unknown or closed.
    BrowserTabNotFound,
    /// The host does not allow attaching, or nobody answered the browser's own
    /// prompt.
    BrowserConsentRequired,
    /// A person declined the browser's own prompt.
    BrowserConsentRevoked,
    /// A dialog blocks the page.
    BrowserActionUnavailable,
    /// The request would bring the browser in front of the user's work.
    BackgroundUnavailable,
}

impl BrowserRefusalCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::BrowserRouteUnavailable => "browser_route_unavailable",
            Self::BrowserRequiresSetup => "browser_requires_setup",
            Self::BrowserBindingAmbiguous => "browser_binding_ambiguous",
            Self::BrowserBindingStale => "browser_binding_stale",
            Self::BrowserWrongTargetRefused => "browser_wrong_target_refused",
            Self::BrowserTabNotFound => "browser_tab_not_found",
            Self::BrowserConsentRequired => "browser_consent_required",
            Self::BrowserConsentRevoked => "browser_consent_revoked",
            Self::BrowserActionUnavailable => "browser_action_unavailable",
            Self::BackgroundUnavailable => "background_unavailable",
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct BrowserRefusal {
    pub code: BrowserRefusalCode,
    pub message: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<Value>,
}

type Refused<T> = Result<T, BrowserRefusal>;

fn profile_not_allowed() -> BrowserRefusal {
    refuse(
        Code::BrowserConsentRequired,
        "the host policy does not allow attaching to a user's own browser; launch a separate one \
         with allow_launch:true and profile {\"mode\":\"isolated_new\"}",
    )
    .with_detail(json!({"reason":"existing_profile_not_allowed"}))
}

pub(super) fn refuse(code: Code, message: impl Into<String>) -> BrowserRefusal {
    BrowserRefusal {
        code,
        message: message.into(),
        detail: None,
    }
}

impl BrowserRefusal {
    pub(super) fn with_detail(mut self, detail: Value) -> Self {
        self.detail = Some(detail);
        self
    }
}

/// Not a protocol error: the call ran and its outcome is the refusal.
impl From<BrowserRefusal> for ToolResult {
    fn from(refusal: BrowserRefusal) -> Self {
        let code = refusal.code.as_str();
        ToolResult::text(format!("refused ({code}): {}", refusal.message))
            .with_structured(json!({"status":"refused", "refusal":refusal}))
    }
}

fn gone(pid: i64) -> BrowserRefusal {
    let message = format!(
        "process {pid} is no longer available; call list_windows for the browser's current pid \
         and window_id"
    );
    refuse(Code::BrowserBindingStale, message)
}

// ── The state ───────────────────────────────────────────────────────────

/// The caller's session and the transport it arrived on.
#[derive(Debug, Clone)]
pub(super) struct Caller {
    pub session: String,
    pub transport: Option<String>,
    /// The host allows attaching to the user's own profile.
    pub existing_profiles: bool,
}

/// How a session may use a browser it is connected to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum EndpointAccessClass {
    DriverOwned,
    ExistingProfileApproved,
    EmbeddedApplication,
}

/// One caller's connection to one browser. Dropping it closes the socket
/// once no other session shares it, and ends a browser the driver started.
struct BrowserSession {
    /// The public session, then the transport that owns it.
    owners: Vec<String>,
    pid: i64,
    url: String,
    access: EndpointAccessClass,
    cdp: Arc<CdpConnection>,
    windows: Vec<Arc<Window>>,
    // Holds the browser open and closes it on eviction.
    _child: Option<(Launched, ProcessFingerprint)>,
}

/// A native window and the browser tabs in it.
pub(super) struct Window {
    pub id: String,
    /// The public session that bound it, the only one that may use it.
    session: String,
    pub pid: i64,
    pub window_id: u64,
    pub title: String,
    pub access: EndpointAccessClass,
    /// Electron pages belong to no CDP window.
    pub embedded: bool,
    pub cdp: Arc<CdpConnection>,
    pub tabs: Vec<Tab>,
}

#[derive(Debug, Clone, Serialize)]
pub(super) struct Tab {
    pub tab_id: String,
    pub title: String,
    pub url: String,
    pub active: Option<bool>,
    /// CDP target id, never shown to callers.
    #[serde(skip)]
    pub target: String,
}

impl BrowserSession {
    fn serves(&self, caller: &Caller, pid: i64) -> bool {
        let owns =
            |owner: &String| *owner == caller.session || Some(owner) == caller.transport.as_ref();
        self.pid == pid && !self.cdp.is_closed() && self.owners.iter().any(owns)
    }

    /// A transport may outlive or precede the public session it carried.
    fn ends_with(&self, ended: &str) -> bool {
        self.owners[0] == ended
    }
}

pub struct BrowserEngine {
    pub(super) platform: Arc<dyn BrowserPlatform>,
    sessions: Mutex<Vec<BrowserSession>>,
    /// Sessions that want the same browser share one connection, and so one
    /// prompt.
    dialing: tokio::sync::Mutex<()>,
}

/// What `browser_prepare` was asked for.
pub(super) struct Preparation {
    pub pid: Option<i64>,
    pub window_id: Option<u64>,
    /// The window of the running browser to attach to, instead of a launch.
    pub existing: Option<(i64, u64)>,
    pub profile: Option<IsolatedProfile>,
    pub allow_launch: bool,
    pub foreground: bool,
}

/// What `browser_prepare` did.
#[derive(Debug)]
pub(super) enum Prepared {
    Already,
    Attached,
    Launched { pid: i64, created_profile: bool },
}

/// What `browser_prepare` did, and the browser's window when it could be bound
/// at once.
type Ready = (Prepared, Option<Arc<Window>>);

impl BrowserEngine {
    pub fn new(platform: Arc<dyn BrowserPlatform>) -> Arc<Self> {
        Arc::new(Self {
            platform,
            sessions: Default::default(),
            dialing: Default::default(),
        })
    }

    pub(crate) fn end_session(&self, ended: &str) {
        let mut sessions = self.sessions.lock().unwrap();
        let over = |session: &mut BrowserSession| session.ends_with(ended);
        let over: Vec<_> = sessions.extract_if(.., over).collect();
        for session in sessions.iter_mut() {
            session.windows.retain(|window| window.session != ended);
        }
        // Ending a browser takes a moment, so others need not wait for it.
        drop(sessions);
        drop(over);
    }

    /// The caller's connection to `pid`, or `None` while it is detached.
    fn connected(
        &self,
        caller: &Caller,
        pid: i64,
    ) -> Option<(Arc<CdpConnection>, EndpointAccessClass)> {
        let (found, evicted) = {
            let mut sessions = self.sessions.lock().unwrap();
            let evicted: Vec<_> = sessions
                .extract_if(.., |session| session.cdp.is_closed())
                .collect();
            let found = sessions
                .iter()
                .find(|s| s.serves(caller, pid))
                .map(|s| (s.cdp.clone(), s.access));
            (found, evicted)
        };
        drop(evicted);
        found
    }

    /// An open connection to the endpoint, whichever session made it.
    fn shared(&self, url: &str) -> Option<Arc<CdpConnection>> {
        let sessions = self.sessions.lock().unwrap();
        let mut open = sessions.iter().filter(|s| !s.cdp.is_closed());
        open.find(|s| s.url == url).map(|s| s.cdp.clone())
    }

    fn add(
        &self,
        caller: &Caller,
        pid: i64,
        access: EndpointAccessClass,
        url: String,
        cdp: Arc<CdpConnection>,
        child: Option<(Launched, ProcessFingerprint)>,
    ) {
        let mut owners = vec![caller.session.clone()];
        owners.extend(caller.transport.clone().filter(|t| *t != caller.session));
        self.sessions.lock().unwrap().push(BrowserSession {
            owners,
            pid,
            url,
            access,
            cdp,
            windows: Vec::new(),
            _child: child,
        });
    }

    /// Single-lock isolation check for `get_browser_state` (`Action::State`).
    ///
    /// Verifies on the **same** `BrowserSession` entry that the session owns
    /// the DriverOwned browser at `pid` **and** that `window_id` is bound to
    /// it — preventing a TOCTOU gap between two separate lock acquisitions.
    pub(super) fn is_isolated_state(&self, session: &str, pid: i64, window_id: u64) -> bool {
        let sessions = self.sessions.lock().unwrap();
        sessions.iter().any(|s| {
            s.owners.first().map(String::as_str) == Some(session)
                && s.pid == pid
                && s.access == EndpointAccessClass::DriverOwned
                && !s.cdp.is_closed()
                && s.windows.iter().any(|w| {
                    w.window_id == window_id
                        && w.session == session
                        && w.access == EndpointAccessClass::DriverOwned
                        && !w.cdp.is_closed()
                })
        })
    }

    /// Single-lock isolation check for `browser_cdp` (`Action::Cdp`).
    ///
    /// Verifies on the **same** `BrowserSession` entry that the session owns
    /// the DriverOwned browser and that the window identified by `target` is
    /// bound to it — preventing a TOCTOU gap.
    pub(super) fn is_isolated_cdp(&self, session: &str, target: &str) -> bool {
        let sessions = self.sessions.lock().unwrap();
        sessions.iter().any(|s| {
            s.owners.first().map(String::as_str) == Some(session)
                && s.access == EndpointAccessClass::DriverOwned
                && !s.cdp.is_closed()
                && s.windows.iter().any(|w| {
                    w.id == target
                        && w.session == session
                        && w.access == EndpointAccessClass::DriverOwned
                        && !w.cdp.is_closed()
                })
        })
    }

    pub(super) fn window(&self, session: &str, id: &str) -> Refused<Arc<Window>> {
        let found = {
            let sessions = self.sessions.lock().unwrap();
            sessions
                .iter()
                .flat_map(|session| &session.windows)
                .find(|w| w.id == id && w.session == session && !w.cdp.is_closed())
                .cloned()
        };
        found.ok_or_else(|| {
            let message = format!(
                "target {id} is not bound in this session, or its browser closed; bind the window \
                 again with get_browser_state (pid and window_id) and use the new ids"
            );
            refuse(Code::BrowserBindingStale, message)
        })
    }

    pub(super) fn tab(&self, session: &str, id: &str, tab: &str) -> Refused<(Arc<Window>, Tab)> {
        let window = self.window(session, id)?;
        let found = window.tabs.iter().find(|known| known.tab_id == tab);
        match found.cloned() {
            Some(tab) => Ok((window, tab)),
            None => {
                let message = format!(
                    "tab {tab} is not known for target {id}; call get_browser_state for the \
                     window's current tab_ids"
                );
                Err(refuse(Code::BrowserTabNotFound, message))
            }
        }
    }

    // ── Detached to connected ───────────────────────────────────────────

    pub(super) async fn prepare(
        &self,
        caller: &Caller,
        ask: Preparation,
        exclusions: Option<&crate::CaptureFilter>,
    ) -> Refused<Ready> {
        if let Some((pid, window_id)) = ask.existing {
            let attached = self.attach_existing(caller, pid, window_id, ask.foreground);
            return attached.await;
        }
        let mut executable = None;
        if let Some(pid) = ask.pid {
            let mut ready = self.connected(caller, pid).is_some();
            if !ready {
                let process = self.cdp_process(pid).await?;
                ready = self.attach_embedded(caller, pid, &process).await?.is_some();
            }
            if ready {
                let window = self.known_window(caller, pid, ask.window_id).await;
                return Ok((Prepared::Already, window));
            }
            let process = self.platform.process_fingerprint(pid).await;
            executable = process.ok_or_else(|| gone(pid))?.executable;
        }
        let profile = ask.profile.filter(|_| ask.allow_launch).ok_or_else(|| {
            refuse(
                Code::BrowserRequiresSetup,
                "nothing is attached. Pass allow_launch:true and profile {\"mode\":\"isolated_new\"} \
                 to launch a separate browser, or strategy {\"kind\":\"existing_profile\"} to attach \
                 to a running one",
            )
        })?;
        let excluded = |p: &PathBuf| exclusions.is_some_and(|f| f.excludes_browser_executable(p));
        if executable
            .as_ref()
            .is_some_and(|e| excluded(&PathBuf::from(e)))
        {
            return Err(refuse(
                Code::BrowserWrongTargetRefused,
                "the browser at this pid is excluded by the host policy",
            )
            .with_detail(json!({"reason":"app_excluded"})));
        }
        // Track whether at least one browser is installed on disk so that a
        // zero-browsers-installed situation is not misreported as "excluded".
        // Only scan when no pid-derived executable is available — the scan is
        // unnecessary and would eagerly enumerate all paths otherwise.
        let (found_executable, found_any_installed) = if executable.is_none() {
            let mut found_any = false;
            let found = self.platform.executables().into_iter().find(|p| {
                if p.is_file() {
                    found_any = true;
                    !excluded(p)
                } else {
                    false
                }
            });
            (found, found_any)
        } else {
            (None, false)
        };
        let executable = executable.map(PathBuf::from).or(found_executable);
        let executable = executable.ok_or_else(|| {
            if exclusions.is_some() && found_any_installed {
                refuse(
                    Code::BrowserWrongTargetRefused,
                    "every installed browser is excluded by the host policy",
                )
                .with_detail(json!({"reason":"app_excluded"}))
            } else {
                let message = "no installed Chrome, Edge, Brave or Chromium was found";
                refuse(Code::BrowserRouteUnavailable, message)
            }
        })?;
        let path = profile.path().map_err(not_started)?;
        let created_profile = !path.exists();
        let temporary = profile == IsolatedProfile::IsolatedNew;
        let platform = self.platform.as_ref();
        let (browser, pid, cdp, url) = launch(platform, &executable, path, temporary).await?;
        let process = platform.process_fingerprint(pid).await;
        let child = (browser, process.ok_or_else(|| gone(pid))?);
        let access = EndpointAccessClass::DriverOwned;
        self.add(caller, pid, access, url, Arc::new(cdp), Some(child));
        let window = match self.only_window(pid, true).await {
            Some(id) => self.ready_window(caller, pid, id).await,
            None => None,
        };
        let launched = Prepared::Launched {
            pid,
            created_profile,
        };
        Ok((launched, window))
    }

    /// Attach to a browser that holds a person's own profile.
    async fn attach_existing(
        &self,
        caller: &Caller,
        pid: i64,
        window_id: u64,
        foreground: bool,
    ) -> Refused<Ready> {
        if !caller.existing_profiles {
            return Err(profile_not_allowed());
        }
        let process = self.cdp_process(pid).await?;
        self.native_window(pid, window_id).await?;
        if self.connected(caller, pid).is_some() {
            let window = self.ready_window(caller, pid, window_id).await;
            return Ok((Prepared::Attached, window));
        }
        self.verify_vendor(pid, &process).await?;
        let (url, prompts) = self.existing_endpoint(pid, &process, foreground).await?;
        let limit = if prompts {
            PROMPT_TIMEOUT
        } else {
            DIAL_TIMEOUT
        };
        let cdp = self.connect(&url, limit).await?;
        let access = EndpointAccessClass::ExistingProfileApproved;
        self.add(caller, pid, access, url, cdp, None);
        let window = self.ready_window(caller, pid, window_id).await;
        Ok((Prepared::Attached, window))
    }

    /// Bind a window now, so the caller need not call `get_browser_state`,
    /// when that call could neither refuse it nor ask anyone about it.
    async fn ready_window(&self, caller: &Caller, pid: i64, id: u64) -> Option<Arc<Window>> {
        let bound = self.bind(caller, pid, id, None);
        bound.await.ok()
    }

    /// The same for a browser that was connected before. A window the caller
    /// already bound needs no further approval.
    async fn known_window(
        &self,
        caller: &Caller,
        pid: i64,
        id: Option<u64>,
    ) -> Option<Arc<Window>> {
        if let Some(window) = self.bound_window(caller, pid, id) {
            return Some(window);
        }
        let id = match id {
            Some(id) => id,
            None => self.only_window(pid, false).await?,
        };
        self.ready_window(caller, pid, id).await
    }

    fn bound_window(&self, caller: &Caller, pid: i64, id: Option<u64>) -> Option<Arc<Window>> {
        let sessions = self.sessions.lock().unwrap();
        let mut bound = sessions
            .iter()
            .flat_map(|session| &session.windows)
            .filter(|w| w.session == caller.session && w.pid == pid && !w.cdp.is_closed())
            .filter(|w| id.is_none_or(|id| w.window_id == id));
        let window = bound.next()?.clone();
        bound.next().is_none().then_some(window)
    }

    async fn only_window(&self, pid: i64, launched: bool) -> Option<u64> {
        // A browser that just started may take a moment to open its window.
        let mut waits = [50, 100, 200].iter().take(if launched { 3 } else { 0 });
        loop {
            match self.platform.windows(pid).await.as_deref() {
                Some([only]) => return Some(only.id),
                Some([_, ..]) => return None,
                Some([]) | None => {}
            }
            tokio::time::sleep(Duration::from_millis(*waits.next()?)).await;
        }
    }

    /// Refuse a process that only carries a browser's name. Its endpoint would
    /// receive whatever the caller types into "the user's browser".
    async fn verify_vendor(&self, pid: i64, process: &BrowserProcess) -> Refused<()> {
        let product = process.classification.product_kind;
        if self.platform.vendor_signed(pid, product).await {
            return Ok(());
        }
        let message = "that process is not signed by the browser's vendor, so its DevTools \
             endpoint is not trusted. Use the browser the vendor ships, or launch a separate one";
        Err(refuse(Code::BrowserWrongTargetRefused, message)
            .with_detail(json!({"reason":"vendor_signature_mismatch", "product":product})))
    }

    async fn existing_endpoint(
        &self,
        pid: i64,
        process: &BrowserProcess,
        foreground: bool,
    ) -> Refused<(String, bool)> {
        let url = self
            .endpoint(pid, process)
            .await?
            .ok_or_else(|| remote_debugging_off(&process.classification))?;
        let prompts = !process
            .args
            .iter()
            .any(|arg| arg.starts_with("--remote-debugging-port"))
            && self.shared(&url).is_none();
        if prompts && !foreground && self.platform.prompt_activates(pid) {
            return Err(prompt_needs_foreground(pid));
        }
        Ok((url, prompts))
    }
    async fn connect(&self, url: &str, limit: Duration) -> Refused<Arc<CdpConnection>> {
        let _dialing = self.dialing.lock().await;
        if let Some(cdp) = self.shared(url) {
            return Ok(cdp);
        }
        let error = match CdpConnection::connect_within(url, limit).await {
            Ok(cdp) => return Ok(Arc::new(cdp)),
            Err(error) => error,
        };
        Err(if cdp::declined(&error) {
            let message = "the browser's remote-debugging prompt was declined; do not work around \
                 it, tell the user and continue without the browser tools";
            refuse(Code::BrowserConsentRevoked, message)
        } else if error.is::<tokio::time::error::Elapsed>() {
            let message =
                "nobody answered the browser's \"Allow remote debugging?\" prompt in time; ask \
                 the user to click Allow, then retry once. Meanwhile read the page with \
                 get_window_state";
            refuse(Code::BrowserConsentRequired, message)
                .with_detail(json!({"reason":"browser_consent_unanswered"}))
        } else {
            let message =
                format!("the browser's DevTools endpoint did not accept a connection: {error}. Read the page with get_window_state, or ask the user to check remote debugging");
            refuse(Code::BrowserRequiresSetup, message)
        })
    }

    /// Connect to an Electron app that already offers an endpoint.
    async fn attach_embedded(
        &self,
        caller: &Caller,
        pid: i64,
        process: &BrowserProcess,
    ) -> Refused<Option<(Arc<CdpConnection>, EndpointAccessClass)>> {
        if !process.classification.embedded() {
            return Ok(None);
        }
        let Ok(Some(url)) = self.endpoint(pid, process).await else {
            return Ok(None);
        };
        let cdp = self.connect(&url, DIAL_TIMEOUT).await?;
        let access = EndpointAccessClass::EmbeddedApplication;
        self.add(caller, pid, access, url, cdp.clone(), None);
        Ok(Some((cdp, access)))
    }

    async fn cdp_process(&self, pid: i64) -> Refused<BrowserProcess> {
        let process = self.platform.process(pid).await.ok_or_else(|| gone(pid))?;
        let class = &process.classification;
        if class.process_role == BrowserProcessRole::Helper {
            let message = "that pid is a renderer or helper. Use the browser's main process";
            return Err(refuse(Code::BrowserWrongTargetRefused, message));
        }
        if class.supports_cdp() {
            return Ok(process);
        }
        let message = match class.engine {
            BrowserEngineFamily::Gecko => "Firefox offers no DevTools endpoint to attach to",
            BrowserEngineFamily::Webkit => "Safari offers no DevTools endpoint to attach to",
            _ => "that process is not a Chromium browser or Electron app",
        };
        let message = format!("{message}; act on it with get_window_state and element_token");
        let detail = json!({"engine_family":class.engine, "product":class.product_kind});
        Err(refuse(Code::BrowserRouteUnavailable, message).with_detail(detail))
    }

    /// The browser endpoint `pid` offers, among the ports it listens on
    /// itself. Refuses when the system hides the profile that would name one.
    async fn endpoint(&self, pid: i64, process: &BrowserProcess) -> Refused<Option<String>> {
        let ports = self.platform.listening_ports(pid).await;
        let profile = profile_directory(self.platform.as_ref(), process);
        // A browser whose endpoint a person turned on in its settings answers
        // no HTTP discovery, so only its profile names the URL.
        if let Some((port, url)) = profile.as_deref().and_then(active_port) {
            if ports.contains(&port) {
                return Ok(Some(url));
            }
        }
        for port in ports {
            if let Some(url) = cdp::browser_ws_url(port).await {
                return Ok(Some(url));
            }
        }
        let file = profile.map(|profile| std::fs::File::open(profile.join(ACTIVE_PORT)));
        match file {
            Some(Err(error)) if error.kind() == ErrorKind::PermissionDenied => {
                Err(profile_unreadable())
            }
            _ => Ok(None),
        }
    }

    /// Why a browser nobody attached to cannot be used yet, and the calls that
    /// this runtime allows instead. Asks nobody and connects to nothing.
    fn not_attached(
        &self,
        caller: &Caller,
        pid: i64,
        window_id: u64,
        class: &BrowserClassification,
    ) -> BrowserRefusal {
        let (session, page) = (&caller.session, settings_page(class));
        let alternatives = json!([
            {"tool":"browser_prepare", "arguments":{"pid":pid, "session":session,
                "allow_launch":true, "profile":{"mode":"isolated_new"}}},
            {"tool":"get_window_state", "arguments":{"pid":pid, "window_id":window_id,
                "session":session}},
        ]);
        let (message, detail) = if caller.existing_profiles {
            (
                format!(
                    "Cua is not attached to this browser window yet. Make the browser_prepare call \
                     in detail.next_call to attach (requires remote debugging on at {page}). It \
                     attaches, or refuses with nothing changed and says why. Alternatively, call \
                     browser_prepare with allow_launch:true and profile {{\"mode\":\"isolated_new\"}} \
                     for a separate browser, or fall back to get_window_state (or computer in \
                     packed MCP). Do not switch to desktop pointer tools for this page: they move \
                     the user's pointer."
                ),
                json!({
                    "next_call": {"tool":"browser_prepare", "arguments":{
                        "pid":pid, "window_id":window_id, "session":session,
                        "strategy":{"kind":"existing_profile"}
                    }},
                    "settings_page": page,
                    "alternatives": alternatives,
                }),
            )
        } else {
            (
                "Cua is not attached to this browser window, and the host policy does not allow \
                 attaching to a user's own browser. Launch a separate browser with \
                 allow_launch:true and profile {\"mode\":\"isolated_new\"}, or fall back to \
                 get_window_state (or computer in packed MCP). Do not switch to desktop pointer \
                 tools for this page: they move the user's pointer."
                    .to_owned(),
                json!({
                    "reason": "existing_profile_not_allowed",
                    "settings_page": page,
                    "alternatives": alternatives,
                }),
            )
        };
        refuse(Code::BrowserConsentRequired, message).with_detail(detail)
    }

    // ── Binding a native window ─────────────────────────────────────────

    /// The window, and whether the process has no other.
    async fn native_window(&self, pid: i64, id: u64) -> Refused<(NativeWindow, bool)> {
        let windows = self.platform.windows(pid).await.ok_or_else(|| gone(pid))?;
        let alone = windows.len() == 1;
        let found = windows.into_iter().find(|window| window.id == id);
        found.map(|window| (window, alone)).ok_or_else(|| {
            let message = format!(
                "window {id} is not a window of pid {pid}; use the browser's main window and pid \
                 from list_windows"
            );
            refuse(Code::BrowserWrongTargetRefused, message)
        })
    }

    /// Bind a window and list its tabs. Binding it again keeps the ids of the
    /// window and of the tabs still in it.
    pub(super) async fn bind(
        &self,
        caller: &Caller,
        pid: i64,
        window_id: u64,
        refresh: Option<&str>,
    ) -> Refused<Arc<Window>> {
        if let Some(id) = refresh {
            let window = self.window(&caller.session, id)?;
            if (window.pid, window.window_id) != (pid, window_id) {
                let message = format!(
                    "target {id} is bound to another window; call get_browser_state for this \
                     window without a target_id"
                );
                return Err(refuse(Code::BrowserWrongTargetRefused, message));
            }
        }
        let (native, alone) = self.native_window(pid, window_id).await?;
        let (cdp, access) = match self.connected(caller, pid) {
            Some(connected) => connected,
            None => {
                let process = self.cdp_process(pid).await?;
                let attached = self.attach_embedded(caller, pid, &process).await?;
                attached.ok_or_else(|| match process.classification.embedded() {
                    true => embedded_app_closed(&caller.session, pid),
                    false => self.not_attached(caller, pid, window_id, &process.classification),
                })?
            }
        };
        let (pages, active) = resolve_pages(&cdp, &native, alone).await?;
        let mut sessions = self.sessions.lock().unwrap();
        let Some(session) = sessions
            .iter_mut()
            .find(|s| s.serves(caller, pid) && Arc::ptr_eq(&s.cdp, &cdp))
        else {
            return Err(refuse(
                Code::BrowserBindingStale,
                "browser route closed while binding; call get_browser_state again",
            ));
        };
        let same = |w: &mut Arc<Window>| w.session == caller.session && w.window_id == window_id;
        let previous = session.windows.extract_if(.., same).next();
        let known = previous.as_ref().map_or(&[][..], |window| &window.tabs);
        let tab_id = |page: &Listed| match known.iter().find(|tab| tab.target == page.target) {
            Some(tab) => tab.tab_id.clone(),
            None => format!("tab-{}", uuid::Uuid::new_v4()),
        };
        let embedded = pages[0].window.is_none();
        let tabs = pages.into_iter().enumerate().map(|(index, page)| Tab {
            tab_id: tab_id(&page),
            title: page.title,
            url: page.url,
            active: active.map(|active| active == index),
            target: page.target,
        });
        let window = Arc::new(Window {
            tabs: tabs.collect(),
            id: match &previous {
                Some(window) => window.id.clone(),
                None => format!("bt-{}", uuid::Uuid::new_v4()),
            },
            session: caller.session.clone(),
            pid,
            window_id,
            title: native.title,
            access,
            embedded,
            cdp,
        });
        session.windows.push(window.clone());
        Ok(window)
    }
}

// ── Matching browser pages to a native window ───────────────────────────

/// A page as the browser lists it, with the id and bounds of its window.
#[derive(Debug, Clone)]
struct Listed {
    target: String,
    title: String,
    url: String,
    window: Option<(i64, Rect)>,
    /// Whether the page says it is visible, once asked. Every tab of a
    /// covered window may say it is not.
    visible: Option<bool>,
}

async fn list_pages(cdp: &CdpConnection) -> Refused<Vec<Listed>> {
    let failed = |error: CdpError| refuse(Code::BrowserRouteUnavailable, error.to_string());
    let reply = cdp.call(None, "Target.getTargets", json!({})).await;
    let reply = reply.map_err(failed)?;
    let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
    let targets = reply["targetInfos"].as_array().into_iter().flatten();
    let pages = targets
        .filter(|info| info["type"] == "page" && !text(&info["url"]).starts_with("devtools://"))
        .map(|info| async move {
            let id = json!({"targetId":info["targetId"]});
            let window = match cdp.call(None, "Browser.getWindowForTarget", id).await {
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
                Err(CdpError::Refused(_, -32601, _)) => None,
                // A side panel or a page that just closed is in no window.
                Err(CdpError::Refused(_, -32000, _)) => return Ok(None),
                Err(error) => return Err(error),
            };
            Ok(Some(Listed {
                target: text(&info["targetId"]),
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
    let shortened = || {
        let (head, tail) = native.split_once('…')?;
        let head = head.rsplit(": ").next()?;
        let long = head.chars().count() >= 8 && tail.chars().count() >= 8;
        Some(long && page.starts_with(head) && page.ends_with(tail))
    };
    !page.is_empty() && (native.contains(&page) || shortened() == Some(true))
}

/// The browser windows that may be `native`, by place, then title, then by the
/// tab they show. A window is ruled out only when its matching tabs all say
/// they are hidden and a non-matching tab says it is visible, so a covered
/// window showing the matching title stays a candidate.
fn candidates(native: &NativeWindow, alone: bool, pages: &[Listed]) -> Vec<Vec<Listed>> {
    let mut windows: Vec<Vec<Listed>> = Vec::new();
    for page in pages.iter().cloned() {
        let id = page.window.map(|(id, _)| id);
        let same = |window: &&mut Vec<Listed>| id.is_some() && window[0].window.map(|w| w.0) == id;
        match windows.iter_mut().find(same) {
            Some(window) => window.push(page),
            None => windows.push(vec![page]),
        }
    }
    let titled = |page: &&Listed| shows(&native.title, &page.title);
    let near = |window: &Vec<Listed>| {
        let place = window[0].window;
        place.is_some_and(|(_, at)| at.near(&native.bounds))
    };
    let located = windows.iter().any(near);
    if located {
        windows.retain(near);
    }
    if windows.len() > 1 || !(located || alone) {
        windows.retain(|window| window.iter().any(|page| titled(&page)));
    }
    if windows.len() > 1 {
        let possible = |window: &Vec<Listed>| {
            let hidden = |page: &Listed| page.visible == Some(false);
            let other = |page: &Listed| page.visible == Some(true) && !titled(&page);
            !window.iter().filter(titled).all(hidden) || !window.iter().any(other)
        };
        if windows.iter().any(possible) {
            windows.retain(possible);
        }
    }
    windows
}

fn only(mut windows: Vec<Vec<Listed>>) -> Refused<Vec<Listed>> {
    match windows.len() {
        1 => Ok(windows.remove(0)),
        0 => {
            let message = "no page of this browser matches that window; use the browser's main \
                 window from list_windows, or act on it with get_window_state";
            Err(refuse(Code::BrowserWrongTargetRefused, message))
        }
        count => {
            let message = format!(
                "{count} browser windows match that window's title; retry get_browser_state once \
                 the page you mean is the only match, or ask the user"
            );
            Err(refuse(Code::BrowserBindingAmbiguous, message))
        }
    }
}

/// Whether a page says it is visible. Leaves no extra session attached to it
/// and does not wait behind a dialog.
async fn probe_visibility(cdp: &CdpConnection, target: &str) -> Option<bool> {
    let limit = VISIBILITY_TIMEOUT;
    let expression = json!({
        "expression": "document.visibilityState === 'visible'",
        "returnByValue": true,
        "includeCommandLineAPI": false,
        "awaitPromise": false,
        "userGesture": false,
        "silent": true,
        "timeout": limit.as_millis() as u64,
    });
    let ask = |session: String| async move {
        let ask = cdp.call_with_timeout(Some(&session), "Runtime.evaluate", expression, limit);
        ask.await.ok()
    };
    let reply = if let Some(page) = cdp.attached(target) {
        if page.dialog().is_some() {
            return None;
        }
        let _turn = tokio::time::timeout(limit, page.turn.lock()).await.ok()?;
        if page.dialog().is_some() {
            return None;
        }
        ask(page.session.clone()).await?
    } else {
        let attach = json!({"targetId":target, "flatten":true});
        let attach = cdp.call_with_timeout(None, "Target.attachToTarget", attach, limit);
        let session = attach.await.ok()?["sessionId"].take();
        let id = session.as_str().filter(|id| !id.is_empty())?;
        let reply = ask(id.to_owned()).await;
        let detach = json!({"sessionId":id});
        let detach = cdp.call_with_timeout(None, "Target.detachFromTarget", detach, limit);
        let _ = detach.await;
        reply?
    };
    let threw = reply.get("exceptionDetails").is_some();
    reply["result"]["value"].as_bool().filter(|_| !threw)
}

/// Ask the pages that `wanted` picks and nobody asked yet.
async fn ask_visibility(
    cdp: &CdpConnection,
    pages: &mut [Listed],
    wanted: impl Fn(&Listed) -> bool,
) {
    let open = |page: &&mut Listed| page.visible.is_none() && wanted(page);
    let mut asked: Vec<_> = pages.iter_mut().filter(open).collect();
    if asked.len() > MAX_VISIBILITY_PROBE_TABS {
        return;
    }
    for some in asked.chunks_mut(VISIBILITY_PROBE_CONCURRENCY) {
        join_all(some.iter_mut().map(|page| async move {
            page.visible = probe_visibility(cdp, &page.target).await;
        }))
        .await;
    }
}

/// The pages of the one browser window that is `native`, and which of them it
/// shows. Asks tabs whether they are visible only where place and title leave
/// more than one answer.
async fn resolve_pages(
    cdp: &CdpConnection,
    native: &NativeWindow,
    alone: bool,
) -> Refused<(Vec<Listed>, Option<usize>)> {
    let mut pages = list_pages(cdp).await?;
    let titled = |page: &Listed| shows(&native.title, &page.title);
    let mut windows = candidates(native, alone, &pages);
    if windows.len() >= 2 {
        // Probe title-matching tabs first. Then probe non-matching tabs only
        // in candidate windows whose matching tabs all report hidden, because
        // only those windows can be ruled out by a visible non-matching tab.
        let matching: Vec<_> = windows
            .iter()
            .flatten()
            .filter(|page| titled(page))
            .map(|page| page.target.clone())
            .collect();
        ask_visibility(cdp, &mut pages, |page| matching.contains(&page.target)).await;
        windows = candidates(native, alone, &pages);
        if windows.len() >= 2 {
            let hidden = |page: &Listed| page.visible == Some(false);
            let others: Vec<_> = windows
                .iter()
                .filter(|window| window.iter().filter(|page| titled(page)).all(hidden))
                .flatten()
                .filter(|page| !titled(page))
                .map(|page| page.target.clone())
                .collect();
            if !others.is_empty() {
                ask_visibility(cdp, &mut pages, |page| others.contains(&page.target)).await;
                windows = candidates(native, alone, &pages);
            }
        }
    }
    let mut window = only(windows)?;
    let mut active = active_page(&native.title, &window);
    if active.is_none() {
        let any = window.iter().any(titled);
        ask_visibility(cdp, &mut window, |page| !any || titled(page)).await;
        active = active_page(&native.title, &window);
    }
    Ok((window, active))
}

/// The position of the page the window shows: the only visible one, else the
/// one whose title tells.
fn active_page(native: &str, pages: &[Listed]) -> Option<usize> {
    if pages.len() == 1 {
        return Some(0);
    }
    let visible = |index: &usize| pages[*index].visible == Some(true);
    let mut among: Vec<_> = (0..pages.len()).filter(visible).collect();
    match among[..] {
        [only] => return Some(only),
        [] => among.extend(0..pages.len()),
        _ => {}
    }
    let shown = |index: &usize| {
        let title = &pages[*index].title;
        shows(native, title).then_some(title.len())
    };
    let longest = among.iter().filter_map(shown).max()?;
    let mut matches = among.iter().filter(|index| shown(index) == Some(longest));
    let index = *matches.next()?;
    matches.next().is_none().then_some(index)
}

// ── Profiles and their endpoints ────────────────────────────────────────

/// The port and WebSocket URL Chromium wrote to `profile` when it opened its
/// endpoint. The file outlives a browser that crashed.
fn active_port(profile: &Path) -> Option<(u16, String)> {
    parse_active_port(&std::fs::read_to_string(profile.join(ACTIVE_PORT)).ok()?)
}

fn parse_active_port(text: &str) -> Option<(u16, String)> {
    let mut lines = text.lines().map(str::trim).filter(|line| !line.is_empty());
    let port = lines.next()?.parse().ok().filter(|port| *port != 0)?;
    let path = cdp::browser_path(lines.next()?)?;
    let url = format!("ws://127.0.0.1:{port}{path}");
    lines.next().is_none().then_some((port, url))
}

/// What `cua-driver doctor` may tell about a profile's endpoint file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ActivePortStatus {
    /// It names a browser endpoint on this port. The rest of its address
    /// grants access, so it is left out.
    Readable(u16),
    /// It names no browser endpoint.
    Invalid,
    /// The file or its profile does not exist.
    NotFound,
    /// The system denied reading the file or its profile.
    PermissionDenied,
    Error(String),
}

/// Read the endpoint file of `profile` without connecting to the endpoint.
/// Opens it without a check first, which would hide a denied folder.
pub fn probe_active_port(profile: &Path) -> ActivePortStatus {
    let read = || {
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
        let file = options.open(profile.join(ACTIVE_PORT))?;
        let mut text = String::new();
        if file.metadata().is_ok_and(|file| file.is_file()) {
            file.take(MAX_ACTIVE_PORT_BYTES).read_to_string(&mut text)?;
        }
        Ok::<_, std::io::Error>(text)
    };
    match read().map_err(|error| (error.kind(), error)) {
        Ok(text) => match parse_active_port(&text) {
            Some((port, _)) => ActivePortStatus::Readable(port),
            None => ActivePortStatus::Invalid,
        },
        Err((ErrorKind::NotFound, _)) => ActivePortStatus::NotFound,
        Err((ErrorKind::PermissionDenied, _)) => ActivePortStatus::PermissionDenied,
        Err((_, error)) => ActivePortStatus::Error(error.to_string()),
    }
}

/// The profile `process` uses, from its arguments or its product's default.
/// Reads no file.
pub fn profile_directory(
    platform: &dyn BrowserPlatform,
    process: &BrowserProcess,
) -> Option<PathBuf> {
    let class = &process.classification;
    profile_argument(&process.args).or_else(|| {
        let standalone = class.process_role == BrowserProcessRole::StandaloneConsumer;
        standalone.then(|| platform.default_profile(class.product_kind))?
    })
}

fn profile_argument(args: &[String]) -> Option<PathBuf> {
    let mut args = args.iter().map(String::as_str);
    let given = args.find_map(|arg| match arg.strip_prefix("--user-data-dir")? {
        "" => Some(None),
        value => value.strip_prefix('=').map(Some),
    })?;
    given.or_else(|| args.next()).map(PathBuf::from)
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum IsolatedProfile {
    /// Deleted when its browser ends.
    IsolatedNew,
    /// Kept, so a later launch can use it again.
    IsolatedNamed { name: String },
}

/// Whether `name` is safe as the name of a profile's directory.
pub fn is_valid_isolated_profile_name(name: &str) -> bool {
    let safe = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    (1..=64).contains(&name.len()) && name.bytes().all(safe)
}

impl IsolatedProfile {
    /// The profile's directory, which may not exist yet.
    fn path(&self) -> Result<PathBuf, &'static str> {
        let name = match self {
            Self::IsolatedNew => format!("isolated-{}", uuid::Uuid::new_v4()),
            Self::IsolatedNamed { name } => name.clone(),
        };
        if !is_valid_isolated_profile_name(&name) {
            return Err("profile.name must be 1-64 ASCII letters, digits, '-' or '_'");
        }
        let root = profile_root().ok_or("no home directory for its profile")?;
        Ok(root.join(name))
    }
}

fn profile_root() -> Option<PathBuf> {
    let dir =
        |name| Some(PathBuf::from(std::env::var_os(name)?)).filter(|dir| *dir != Path::new(""));
    dir("CUA_DRIVER_BROWSER_PROFILE_ROOT").or_else(|| {
        if cfg!(windows) {
            Some(dir("LOCALAPPDATA")?.join("CuaDriver/BrowserProfiles"))
        } else if cfg!(target_os = "macos") {
            Some(dir("HOME")?.join("Library/Application Support/CuaDriver/BrowserProfiles"))
        } else {
            let state = dir("XDG_STATE_HOME").or_else(|| Some(dir("HOME")?.join(".local/state")));
            Some(state?.join("cua-driver/browser-profiles"))
        }
    })
}

// ── Starting an isolated browser ────────────────────────────────────────

/// A running browser and the profile it uses.
struct Launched {
    child: Option<Box<dyn BrowserChild>>,
    profile: PathBuf,
    temporary: bool,
}

impl Drop for Launched {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            child.close();
        }
        // Its last helpers may still be writing.
        for _ in 0..if self.temporary { 20 } else { 0 } {
            if std::fs::remove_dir_all(&self.profile).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

fn not_started(why: impl std::fmt::Display) -> BrowserRefusal {
    let message = format!("could not start an isolated browser: {why}");
    refuse(Code::BrowserRouteUnavailable, message)
}

// Parent launcher env vars (e.g. CHROME_DESKTOP) override Chromium's own
// Wayland app_id and X11 desktop association if inherited.
#[cfg(target_os = "linux")]
const INHERITED_LAUNCHER_ENV_VARS: [&str; 8] = [
    "CHROME_DESKTOP",
    "CHROME_WRAPPER",
    "DESKTOP_STARTUP_ID",
    "XDG_ACTIVATION_TOKEN",
    "GIO_LAUNCHED_DESKTOP_FILE",
    "GIO_LAUNCHED_DESKTOP_FILE_PID",
    "BAMF_DESKTOP_FILE_HINT",
    "ELECTRON_RUN_AS_NODE",
];

fn command(executable: &Path, profile: &Path) -> Command {
    let set = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    let on = |name| std::env::var_os(name).is_some_and(|value| value == "1");
    let mut command = Command::new(executable);
    command.arg("--remote-debugging-port=0");
    command.arg(format!("--user-data-dir={}", profile.display()));
    command.args([
        "--no-first-run",
        "--no-default-browser-check",
        "--disable-default-apps",
        "--disable-component-update",
    ]);
    if cfg!(target_os = "macos") {
        // The profile holds no user data, so it never needs the user's
        // keychain, which would ask for a password.
        command.arg("--use-mock-keychain");
    } else if cfg!(windows) {
        command.args(["--window-position=40,40", "--window-size=900,640"]);
    } else {
        #[cfg(target_os = "linux")]
        for var in INHERITED_LAUNCHER_ENV_VARS {
            command.env_remove(var);
        }
        command.arg("--password-store=basic");
        if set("WAYLAND_DISPLAY") && !set("DISPLAY") {
            command.arg("--ozone-platform=wayland");
        }
        // Container images whose own boundary replaces Chromium's sandbox
        // set these.
        if on("CUA_DRIVER_BROWSER_NO_SANDBOX") || on("CUA_E2E_BROWSER_NO_SANDBOX") {
            command.arg("--no-sandbox");
        } else if on("CUA_DRIVER_BROWSER_NO_SECCOMP_SANDBOX") {
            command.arg("--disable-seccomp-filter-sandbox");
        }
    }
    let stderr = match std::env::var_os("CUA_E2E_BROWSER_STDERR") {
        Some(_) => Stdio::inherit(),
        None => Stdio::null(),
    };
    command.arg("about:blank").stdin(Stdio::null());
    command.stdout(Stdio::null()).stderr(stderr);
    command
}

/// Start `executable` on `profile` and connect to it.
async fn launch(
    platform: &dyn BrowserPlatform,
    executable: &Path,
    profile: PathBuf,
    temporary: bool,
) -> Refused<(Launched, i64, CdpConnection, String)> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    let created = builder.recursive(true).create(&profile);
    created.map_err(not_started)?;
    // Left by an earlier run, it would name an endpoint that is gone.
    match std::fs::remove_file(profile.join(ACTIVE_PORT)) {
        Err(error) if error.kind() != ErrorKind::NotFound => return Err(not_started(error)),
        _ => {}
    }
    let command = command(executable, &profile);
    let mut browser = Launched {
        child: None,
        profile,
        temporary,
    };
    let child = platform.launch(command).map_err(not_started)?;
    let child = browser.child.insert(child);
    let deadline = Instant::now() + READY_TIMEOUT;
    let url = loop {
        if let Some((_, url)) = active_port(&browser.profile) {
            break url;
        }
        if let Some(failure) = child.failure() {
            return Err(not_started(format!(
                "it exited early ({failure}). A named profile that is already open in another \
                 browser does this"
            )));
        }
        if Instant::now() >= deadline {
            let message = format!(
                "the isolated browser opened no DevTools endpoint within {READY_TIMEOUT:?}"
            );
            return Err(refuse(Code::BrowserRequiresSetup, message)
                .with_detail(json!({"reason":"isolated_browser_not_ready"})));
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    };
    let cdp = CdpConnection::connect(&url).await.map_err(not_started)?;
    let info = cdp.call(None, "SystemInfo.getProcessInfo", json!({})).await;
    let info = info.map_err(not_started)?;
    let mut processes = info["processInfo"].as_array().into_iter().flatten();
    let pid = processes
        .find(|process| process["type"] == "browser")
        .and_then(|process| process["id"].as_i64())
        .ok_or_else(|| not_started("it reported no pid"))?;
    child.ran_as(pid);
    Ok((browser, pid, cdp, url))
}

// ── Refusals that name the next step ────────────────────────────────────

fn embedded_app_closed(session: &str, pid: i64) -> BrowserRefusal {
    refuse(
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

/// Where a person turns remote debugging on.
fn settings_page(class: &BrowserClassification) -> String {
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

fn remote_debugging_off(class: &BrowserClassification) -> BrowserRefusal {
    if class.process_role == BrowserProcessRole::EmbeddedApplication {
        return refuse(
            Code::BrowserRequiresSetup,
            "this Electron app has no DevTools endpoint. Only restarting it with \
             --remote-debugging-port=0 opens one",
        )
        .with_detail(json!({"reason":"embedded_application_endpoint_closed"}));
    }
    let page = settings_page(class);
    refuse(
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
    refuse(
        Code::BrowserRequiresSetup,
        "the system does not let the driver read this browser's profile folder, which names its \
         DevTools endpoint. On macOS, ask the user to give the driver Full Disk Access in System \
         Settings, or launch a separate browser with profile {\"mode\":\"isolated_new\"}",
    )
    .with_detail(json!({"reason":"browser_profile_unreadable"}))
}

fn prompt_needs_foreground(pid: i64) -> BrowserRefusal {
    refuse(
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

    fn page(title: &str, window: Option<(i64, Rect)>) -> Listed {
        seen(title, window, None)
    }

    fn seen(title: &str, window: Option<(i64, Rect)>, visible: Option<bool>) -> Listed {
        Listed {
            target: title.into(),
            title: title.into(),
            url: String::new(),
            window,
            visible,
        }
    }

    fn matched(native: &NativeWindow, alone: bool, pages: &[Listed]) -> Result<String, Code> {
        only(candidates(native, alone, pages))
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
    fn windows_in_one_place_are_told_apart_by_the_tab_they_show() {
        let [a, b] = [Some((1, at(0.0))), Some((2, at(0.0)))];
        let (yes, no) = (Some(true), Some(false));
        let native = native("Inbox - Google Chrome");
        for (what, [inbox_a, notes_a, inbox_b, docs_b], bound) in [
            ("B has Inbox behind", [yes, no, no, yes], true),
            (
                "A's other tab was not asked while B shows Docs",
                [yes, None, no, yes],
                true,
            ),
            (
                "only the matching tabs were asked",
                [yes, None, no, None],
                false,
            ),
            ("A shows Inbox and B is covered", [yes, no, no, no], false),
            ("A is covered and B shows Docs", [no, no, no, yes], true),
            ("both show Inbox", [yes, no, yes, no], false),
            ("B did not answer", [yes, no, None, None], false),
        ] {
            let pages = [
                seen("Inbox", a, inbox_a),
                seen("Notes", a, notes_a),
                seen("Inbox", b, inbox_b),
                seen("Docs", b, docs_b),
            ];
            let expected = match bound {
                true => Ok("Inbox,Notes".to_owned()),
                false => Err(Code::BrowserBindingAmbiguous),
            };
            assert_eq!(matched(&native, false, &pages), expected, "{what}");
        }
    }

    #[test]
    fn the_only_visible_tab_is_active_whatever_the_title_says() {
        let active = |native, [first, second]: [(&str, bool); 2]| {
            let tab = |(title, visible)| seen(title, None, Some(visible));
            active_page(native, &[tab(first), tab(second)])
        };
        let twins = [("Mail", false), ("Mail", true)];
        assert_eq!(active("Mail - Chrome", twins), Some(1));
        let covered = [("Mail", false), ("Docs", false)];
        assert_eq!(active("Docs - Chrome", covered), Some(1));
        let untitled = [("Mail", true), ("Docs", false)];
        assert_eq!(active("Google Chrome", untitled), Some(0));
    }

    #[tokio::test]
    async fn few_tabs_are_asked_at_once_and_many_are_not_asked() {
        use crate::browser::mock_cdp::{MockCdpServer, MockReply};
        #[derive(Default)]
        struct Calls {
            attached: usize,
            asked: usize,
            now: usize,
            most: usize,
        }
        let calls = Arc::new(Mutex::new(Calls::default()));
        let seen_calls = calls.clone();
        let server = MockCdpServer::start(Arc::new(move |call| {
            let mut calls = seen_calls.lock().unwrap();
            match call.method.as_str() {
                "Target.attachToTarget" => {
                    calls.attached += 1;
                    calls.now += 1;
                    calls.most = calls.most.max(calls.now);
                    let target = call.params["targetId"].as_str().unwrap();
                    MockReply::ok(json!({"sessionId":format!("s-{target}")}))
                }
                "Runtime.evaluate" => {
                    calls.asked += 1;
                    let first = call.session_id.as_deref() == Some("s-t0");
                    MockReply::ok(json!({"result":{"value":first}}))
                }
                "Target.detachFromTarget" => {
                    calls.now -= 1;
                    MockReply::ok(json!({}))
                }
                other => MockReply::method_not_found(other),
            }
        }))
        .await;
        let cdp = CdpConnection::connect(&server.ws_url()).await.unwrap();
        let tabs = |count: usize| -> Vec<_> {
            let titles = (0..count).map(|index| format!("t{index}"));
            titles.map(|title| page(&title, None)).collect()
        };

        let mut many = tabs(MAX_VISIBILITY_PROBE_TABS + 1);
        ask_visibility(&cdp, &mut many, |_| true).await;
        assert_eq!(calls.lock().unwrap().attached, 0);
        assert!(many.iter().all(|page| page.visible.is_none()));

        let mut few = tabs(MAX_VISIBILITY_PROBE_TABS);
        ask_visibility(&cdp, &mut few, |_| true).await;
        let calls = calls.lock().unwrap();
        assert_eq!(calls.attached, MAX_VISIBILITY_PROBE_TABS);
        assert_eq!(calls.asked, MAX_VISIBILITY_PROBE_TABS);
        assert!(calls.most <= VISIBILITY_PROBE_CONCURRENCY, "{}", calls.most);
        assert_eq!(calls.now, 0);
        assert_eq!(few[0].visible, Some(true));
        assert!(few[1..].iter().all(|page| page.visible == Some(false)));
    }

    /// A browser whose pages are `(target, window)` pairs with one title and
    /// one place. The pages in `shown` say they are visible. Counts the
    /// commands that attach to a page or run script in it.
    async fn browser_with_same_looking_pages(
        pages: &[(&'static str, i64)],
        shown: &'static [&'static str],
    ) -> (crate::browser::mock_cdp::MockCdpServer, Arc<Mutex<usize>>) {
        use crate::browser::mock_cdp::{MockCdpServer, MockReply};
        let reads = Arc::new(Mutex::new(0));
        let counted = reads.clone();
        let pages = pages.to_vec();
        let server = MockCdpServer::start(Arc::new(move |call| match call.method.as_str() {
            "Target.getTargets" => {
                let info = |(target, _): &(&str, i64)| {
                    json!({"targetId":target, "type":"page", "title":"News", "url":"https://a.test/"})
                };
                let infos: Vec<_> = pages.iter().map(info).collect();
                MockReply::ok(json!({"targetInfos":infos}))
            }
            "Browser.getWindowForTarget" => {
                let target = call.params["targetId"].as_str().unwrap();
                let window = pages.iter().find(|(id, _)| *id == target).unwrap().1;
                let bounds = json!({"left":0, "top":0, "width":800, "height":600});
                MockReply::ok(json!({"windowId":window, "bounds":bounds}))
            }
            "Target.attachToTarget" => {
                *counted.lock().unwrap() += 1;
                let target = call.params["targetId"].as_str().unwrap();
                MockReply::ok(json!({"sessionId":format!("s-{target}")}))
            }
            "Runtime.evaluate" => {
                *counted.lock().unwrap() += 1;
                let session = call.session_id.as_deref().unwrap();
                let visible = shown.iter().any(|target| session == format!("s-{target}"));
                MockReply::ok(json!({"result":{"value":visible}}))
            }
            "Target.detachFromTarget" => MockReply::ok(json!({})),
            other => MockReply::method_not_found(other),
        }))
        .await;
        (server, reads)
    }

    #[tokio::test]
    async fn tabs_with_one_title_are_told_apart_by_the_one_that_says_it_is_visible() {
        let pages = [("front", 1), ("back", 1)];
        let (server, _) = browser_with_same_looking_pages(&pages, &["back"]).await;
        let cdp = CdpConnection::connect(&server.ws_url()).await.unwrap();
        let native = native("News - Chrome");

        let (window, active) = resolve_pages(&cdp, &native, true).await.unwrap();
        let targets: Vec<_> = window.iter().map(|page| page.target.as_str()).collect();
        assert_eq!(targets, ["front", "back"]);
        assert_eq!(active, Some(1));
    }

    #[tokio::test]
    async fn tabs_with_one_title_stay_unknown_when_none_or_several_say_they_are_visible() {
        let pages = [("front", 1), ("back", 1)];
        for shown in [&[][..], &["front", "back"][..]] {
            let (server, reads) = browser_with_same_looking_pages(&pages, shown).await;
            let cdp = CdpConnection::connect(&server.ws_url()).await.unwrap();
            let (window, active) = resolve_pages(&cdp, &native("News"), true).await.unwrap();
            assert_eq!(window.len(), 2, "{shown:?}");
            assert_eq!(active, None, "{shown:?}");
            assert!(*reads.lock().unwrap() > 0, "{shown:?}");
        }
    }

    #[tokio::test]
    async fn windows_in_one_place_with_one_title_stay_ambiguous_when_one_is_covered() {
        let pages = [("covered", 1), ("shown", 2)];
        let (server, reads) = browser_with_same_looking_pages(&pages, &["shown"]).await;
        let cdp = CdpConnection::connect(&server.ws_url()).await.unwrap();
        let native = native("News - Chrome");

        // A hidden matching tab with no visible non-matching tab only shows
        // the window may be covered, not that another tab is active. Without
        // window z-order, targeting either window must refuse instead of
        // binding the covered window to the visible one.
        let refused = resolve_pages(&cdp, &native, false).await;
        assert_eq!(
            refused.err().map(|r| r.code),
            Some(Code::BrowserBindingAmbiguous)
        );
        assert!(*reads.lock().unwrap() > 0);
    }

    #[tokio::test]
    async fn windows_in_one_place_with_one_title_are_refused_when_pages_do_not_tell_them_apart() {
        let pages = [("left", 1), ("right", 2)];
        for shown in [&[][..], &["left", "right"][..]] {
            let (server, reads) = browser_with_same_looking_pages(&pages, shown).await;
            let cdp = CdpConnection::connect(&server.ws_url()).await.unwrap();
            let refused = resolve_pages(&cdp, &native("News"), false).await;
            let code = refused.err().map(|refusal| refusal.code);
            assert_eq!(code, Some(Code::BrowserBindingAmbiguous), "{shown:?}");
            assert!(*reads.lock().unwrap() > 0, "{shown:?}");
        }
    }

    #[test]
    fn probing_the_active_port_tells_why_it_is_not_readable() {
        let profile = tempfile::tempdir().unwrap();
        let probe = || probe_active_port(profile.path());
        assert_eq!(probe(), ActivePortStatus::NotFound);
        let file = profile.path().join(ACTIVE_PORT);
        std::fs::write(&file, "9222\n/devtools/browser/secret-token-123\n").unwrap();
        assert_eq!(probe(), ActivePortStatus::Readable(9222));
        std::fs::write(&file, "not-a-port\n/devtools/browser/x\n").unwrap();
        assert_eq!(probe(), ActivePortStatus::Invalid);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let denied = std::fs::Permissions::from_mode(0o000);
            std::fs::set_permissions(&file, denied).unwrap();
            // Root reads it anyway.
            if std::fs::read(&file).is_err() {
                assert_eq!(probe(), ActivePortStatus::PermissionDenied);
            }
        }
        std::fs::remove_file(&file).unwrap();
        std::fs::create_dir(&file).unwrap();
        assert_ne!(probe(), ActivePortStatus::NotFound);
    }

    #[test]
    fn the_active_port_file_must_name_one_browser_endpoint() {
        assert_eq!(
            parse_active_port("9222\n/devtools/browser/abc-1_2\n"),
            Some((9222, "ws://127.0.0.1:9222/devtools/browser/abc-1_2".into()))
        );
        for refused in [
            "9222\n",
            "0\n/devtools/browser/id\n",
            "port\n/devtools/browser/id\n",
            "9222\n/devtools/browser/\n",
            "9222\n/devtools/page/id\n",
            "9222\n/devtools/browser/../page\n",
            "9222\n/devtools/browser/id\nextra\n",
        ] {
            assert_eq!(parse_active_port(refused), None, "{refused:?}");
        }
    }

    #[test]
    fn a_profile_is_only_named_by_its_own_switch() {
        let profile = |args: &[&str]| {
            profile_argument(&args.iter().map(|arg| arg.to_string()).collect::<Vec<_>>())
        };
        assert_eq!(
            profile(&["chrome", "--user-data-dir=/p q"]),
            Some("/p q".into())
        );
        assert_eq!(
            profile(&["chrome", "--user-data-dir", "/p"]),
            Some("/p".into())
        );
        assert_eq!(
            profile(&["chrome", "https://example.test/?--user-data-dir=/p"]),
            None
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn isolated_launch_scrubs_inherited_desktop_identity_env_vars() {
        let cmd = command(
            Path::new("/usr/lib/chromium/chromium"),
            Path::new("profile-under-test"),
        );
        let envs = cmd
            .get_envs()
            .map(|(key, value)| (key.to_string_lossy().into_owned(), value.is_some()))
            .collect::<std::collections::HashMap<_, _>>();
        for var in INHERITED_LAUNCHER_ENV_VARS {
            assert_eq!(
                envs.get(var),
                Some(&false),
                "{var} must be removed so isolated Chromium does not inherit parent app_id"
            );
        }
    }

    struct NoPlatform;
    #[async_trait::async_trait]
    impl BrowserPlatform for NoPlatform {
        fn executables(&self) -> Vec<std::path::PathBuf> {
            vec![]
        }
        fn default_profile(&self, _: BrowserProduct) -> Option<std::path::PathBuf> {
            None
        }
        async fn process(&self, _: i64) -> Option<BrowserProcess> {
            None
        }
        async fn process_fingerprint(&self, _: i64) -> Option<ProcessFingerprint> {
            None
        }
        async fn windows(&self, _: i64) -> Option<Vec<NativeWindow>> {
            None
        }
        async fn listening_ports(&self, _: i64) -> Vec<u16> {
            vec![]
        }
    }

    /// Push a Window directly into a session's window list so tests can verify
    /// is_isolated_state / is_isolated_cdp without going through bind().
    impl BrowserEngine {
        fn push_test_window(
            &self,
            owner: &str,
            pid: i64,
            window_id: u64,
            access: EndpointAccessClass,
            cdp: Arc<CdpConnection>,
        ) -> String {
            let id = format!("bt-test-{}", uuid::Uuid::new_v4());
            let window = Arc::new(Window {
                id: id.clone(),
                session: owner.to_owned(),
                pid,
                window_id,
                title: "test".into(),
                access,
                embedded: false,
                cdp,
                tabs: vec![],
            });
            let mut sessions = self.sessions.lock().unwrap();
            if let Some(s) = sessions.iter_mut().find(|s| s.pid == pid) {
                s.windows.push(window);
            }
            id
        }
    }

    /// is_isolated_state and is_isolated_cdp are session-scoped: a different
    /// session on the same transport must not inherit DriverOwned status.
    #[tokio::test]
    async fn isolation_checks_are_session_scoped_and_require_bound_window() {
        use crate::browser::mock_cdp::{MockCdpServer, MockReply};

        let server = MockCdpServer::start(std::sync::Arc::new(|_| {
            MockReply::ok(serde_json::json!({}))
        }))
        .await;
        let cdp = std::sync::Arc::new(
            CdpConnection::connect_within(&server.ws_url(), DIAL_TIMEOUT)
                .await
                .expect("connect to mock"),
        );
        let engine = BrowserEngine::new(std::sync::Arc::new(NoPlatform));

        let caller_a = Caller {
            session: "session-A".into(),
            transport: Some("t1".into()),
            existing_profiles: false,
        };
        engine.add(
            &caller_a,
            1234,
            EndpointAccessClass::DriverOwned,
            server.ws_url(),
            cdp.clone(),
            None,
        );

        // Without a bound window, both checks are false.
        assert!(
            !engine.is_isolated_state("session-A", 1234, 42),
            "no window bound yet — is_isolated_state must be false"
        );

        // Bind a DriverOwned window for session-A.
        let target = engine.push_test_window(
            "session-A",
            1234,
            42,
            EndpointAccessClass::DriverOwned,
            cdp.clone(),
        );

        // is_isolated_state: only session-A's exact pid+window_id returns true.
        assert!(
            engine.is_isolated_state("session-A", 1234, 42),
            "session-A: true"
        );
        assert!(
            !engine.is_isolated_state("session-B", 1234, 42),
            "session-B: false"
        );
        assert!(
            !engine.is_isolated_state("t1", 1234, 42),
            "transport id: false"
        );
        assert!(
            !engine.is_isolated_state("session-A", -1, 42),
            "wrong pid: false"
        );
        assert!(
            !engine.is_isolated_state("session-A", (u32::MAX as i64) + 1, 42),
            "pid beyond u32 range: false"
        );
        assert!(
            !engine.is_isolated_state("session-A", 1234, 99),
            "wrong window_id: false"
        );

        // is_isolated_cdp: only session-A's exact target returns true.
        assert!(
            engine.is_isolated_cdp("session-A", &target),
            "session-A: true"
        );
        assert!(
            !engine.is_isolated_cdp("session-B", &target),
            "session-B: false"
        );
        assert!(
            !engine.is_isolated_cdp("t1", &target),
            "transport id: false"
        );
        assert!(
            !engine.is_isolated_cdp("session-A", "non-existent"),
            "unbound target: false"
        );

        // An ExistingProfileApproved window must not satisfy isolation checks.
        let ep_target = engine.push_test_window(
            "session-A",
            1234,
            99,
            EndpointAccessClass::ExistingProfileApproved,
            cdp.clone(),
        );
        assert!(
            !engine.is_isolated_state("session-A", 1234, 99),
            "ExistingProfile window must not satisfy is_isolated_state"
        );
        assert!(
            !engine.is_isolated_cdp("session-A", &ep_target),
            "ExistingProfile window must not satisfy is_isolated_cdp"
        );

        // After the server drops, the CDP connection closes — both checks return false.
        drop(server);
        // Give the WebSocket close a moment to propagate.
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(
            !engine.is_isolated_state("session-A", 1234, 42),
            "closed CDP: false"
        );
        assert!(
            !engine.is_isolated_cdp("session-A", &target),
            "closed CDP: false"
        );
    }

    #[tokio::test]
    async fn prepare_refuses_when_no_browser_is_installed() {
        let engine = BrowserEngine::new(std::sync::Arc::new(NoPlatform));
        let caller = Caller {
            session: "s".into(),
            transport: None,
            existing_profiles: false,
        };
        let ask = Preparation {
            pid: None,
            window_id: None,
            existing: None,
            profile: Some(IsolatedProfile::IsolatedNew),
            allow_launch: true,
            foreground: false,
        };
        let err = match engine.prepare(&caller, ask, None).await {
            Err(e) => e,
            Ok(_) => panic!("expected Err but prepare succeeded"),
        };
        assert_eq!(
            err.code,
            Code::BrowserRouteUnavailable,
            "zero installed browsers must refuse with BrowserRouteUnavailable"
        );
    }

    #[tokio::test]
    async fn prepare_refuses_when_all_browsers_are_excluded() {
        let dir = tempfile::tempdir().unwrap();
        let chrome_dir = dir.path().join("google").join("chrome");
        std::fs::create_dir_all(&chrome_dir).unwrap();
        let chrome = chrome_dir.join("chrome");
        std::fs::write(&chrome, "").unwrap();

        struct OneBrowserPlatform(std::path::PathBuf);
        #[async_trait::async_trait]
        impl BrowserPlatform for OneBrowserPlatform {
            fn executables(&self) -> Vec<std::path::PathBuf> {
                vec![self.0.clone()]
            }
            fn default_profile(&self, _: BrowserProduct) -> Option<std::path::PathBuf> {
                None
            }
            async fn process(&self, _: i64) -> Option<BrowserProcess> {
                None
            }
            async fn process_fingerprint(&self, _: i64) -> Option<ProcessFingerprint> {
                None
            }
            async fn windows(&self, _: i64) -> Option<Vec<NativeWindow>> {
                None
            }
            async fn listening_ports(&self, _: i64) -> Vec<u16> {
                vec![]
            }
        }

        let engine = BrowserEngine::new(std::sync::Arc::new(OneBrowserPlatform(chrome)));
        let caller = Caller {
            session: "s".into(),
            transport: None,
            existing_profiles: false,
        };
        let filter = crate::CaptureFilter {
            exclude_bundle_ids: vec!["google_chrome".into()],
            ..Default::default()
        };
        let ask = Preparation {
            pid: None,
            window_id: None,
            existing: None,
            profile: Some(IsolatedProfile::IsolatedNew),
            allow_launch: true,
            foreground: false,
        };
        let err = match engine.prepare(&caller, ask, Some(&filter)).await {
            Err(e) => e,
            Ok(_) => panic!("expected Err but prepare succeeded"),
        };
        assert_eq!(
            err.code,
            Code::BrowserWrongTargetRefused,
            "all-excluded must refuse with BrowserWrongTargetRefused"
        );
        let reason = err.detail.as_ref().and_then(|d| d["reason"].as_str());
        assert_eq!(
            reason,
            Some("app_excluded"),
            "detail must name app_excluded"
        );
    }
}
