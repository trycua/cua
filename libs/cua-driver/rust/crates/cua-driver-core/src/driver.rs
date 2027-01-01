// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Immutable driver services and one revocable, independently drained session.
use crate::{
    action_record::RequestedDelivery,
    browser::{BrowserEngine, BrowserProduct, ProcessFingerprint},
    capture_runtime::CaptureService,
    command::{Call, Target},
    observations::{Observations, SnapshotPayload},
    os::{CursorAnswer, DeliveryOutcome, Did, Launched, PermissionReport, Pid, Place, Terminated},
    policy::{
        self, Arguments, Decision, Delivery, GrantScope, GrantSource, GrantStatus, Policies, Policy,
    },
    protocol::ToolResult,
    recording::{DispatchClick, StopBy},
    security_prompt::PromptInput,
    session::{self, SessionEndReason},
    wire::{self, protected_refusal, Operation, Services},
};
use crate::{
    engine::NativeCommand,
    os::{Button, Click, Hold, Input, Os, Sent},
};
use serde_json::Value;
use std::{
    collections::{BTreeSet, HashMap},
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, RwLock, Weak,
    },
    time::{Duration, Instant},
};

pub struct Driver<O: Os> {
    pub(crate) os: O,
    pub(crate) services: Services,
    ui_tree_revision: Arc<AtomicU64>,
    buttons: [Arc<tokio::sync::Mutex<()>>; 3],
}
pub struct SnapshotRing<S: SnapshotPayload> {
    pub rows: Arc<Observations<S>>,
    pub captures: Arc<CaptureService>,
    pub(crate) frames: crate::coordinate_space::Frames,
}
impl<O: Os> Driver<O> {
    pub fn new(os: O, managed_floor: Policy) -> Self {
        Self {
            os,
            services: Services::new(managed_floor),
            ui_tree_revision: Arc::default(),
            buttons: Default::default(),
        }
    }
    pub fn session(self: &Arc<Self>, policy: Policy) -> Arc<Session<O>> {
        let id = format!(
            "__cua_runtime_{}:{}",
            self.services.instance,
            uuid::Uuid::new_v4()
        );
        let session = self.open(Life::new(
            id.clone(),
            id,
            None,
            Client::new(policy, self.services.browser.as_ref()),
            false,
        ));
        session::track(&(session.clone() as Arc<dyn crate::wire::Bound>));
        session
    }
    pub(crate) fn open(self: &Arc<Self>, life: Life) -> Arc<Session<O>> {
        let rows = Observations::scoped(&life.id, self.ui_tree_revision.clone());
        let captures = Arc::new(CaptureService::default());
        let os = self.os.bind(rows.clone(), captures.clone());
        Arc::new(Session {
            driver: self.clone(),
            os,
            life,
            snapshots: SnapshotRing {
                rows,
                captures,
                frames: Default::default(),
            },
        })
    }
}

/// Host-only prompt. The session retains the exact arguments, native identity
/// and policy revision. None of those are tokens a caller can replay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AskRequest {
    pub tool: String,
    pub summary: String,
    pub target: String,
    pub delivery: Option<String>,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AskReply {
    AllowOnce,
    AllowFor { ttl_ms: u64 },
    Deny,
}

#[async_trait::async_trait]
pub trait PermissionUI: Send + Sync + 'static {
    async fn show_prompt(&self, request: AskRequest) -> AskReply;
}

#[derive(Debug, Hash, PartialEq, Eq)]
enum Key {
    Profile(GrantScope),
    Call(String, [u8; 32]),
}
#[derive(Debug)]
struct Grant {
    // A timed prompt approval belongs to the exact floor it was issued under.
    floor: Option<Weak<Policy>>,
    until: Option<Instant>,
    issued: u64,
    source: GrantSource,
}
impl Grant {
    fn active(&self) -> bool {
        self.until.is_none_or(|t| t > Instant::now())
            && self
                .floor
                .as_ref()
                .is_none_or(|f| f.upgrade().is_some_and(|p| !p.expired()))
    }
    fn status(&self, scope: &GrantScope) -> GrantStatus {
        let (scope, products) = match scope {
            GrantScope::All => ("all", vec![]),
            GrantScope::Products(p) => (
                "products",
                p.iter()
                    .filter_map(BrowserProduct::cli_name)
                    .map(str::to_owned)
                    .collect(),
            ),
        };
        let remaining = self
            .until
            .map(|end| end.saturating_duration_since(Instant::now()));
        GrantStatus {
            grant: "existing_profile".into(),
            scope: scope.into(),
            products,
            source: self.source,
            granted_at_unix_ms: self.issued,
            expires_at_unix_ms: remaining.map(|d| (policy::now_unix_ms() + d.as_millis()) as u64),
            expires_in_seconds: remaining.map(|d| d.as_secs().max(1)),
        }
    }
}

#[derive(Debug)]
struct ClientState {
    policy: Arc<Policy>,
    grants: HashMap<Key, Grant>,
    revocations: u64,
}

/// One transport owns one policy and one grant table. Replacing the policy
/// invalidates outstanding prompts in the same critical section as the wipe.
#[derive(Debug)]
pub struct Client {
    state: Mutex<ClientState>,
    browser: Weak<BrowserEngine>,
}
impl Client {
    pub fn new(policy: Policy, browser: Option<&Arc<BrowserEngine>>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(ClientState {
                policy: Arc::new(policy),
                grants: HashMap::new(),
                revocations: 0,
            }),
            browser: browser.map(Arc::downgrade).unwrap_or_default(),
        })
    }
    pub fn policy(&self) -> Arc<Policy> {
        self.state.lock().unwrap().policy.clone()
    }
    pub fn set_policy(&self, policy: Policy) {
        let mut s = self.state.lock().unwrap();
        s.policy = Arc::new(policy);
        s.grants.clear();
        drop(s);
        self.evict();
    }
    fn evict(&self) {
        if let Some(b) = self.browser.upgrade() {
            b.evict_ungranted_existing_profiles();
        }
    }
    fn clear_grants(&self) {
        let mut state = self.state.lock().unwrap();
        // Rotate even when the rules stay the same, invalidating pending prompts too.
        state.policy = Arc::new((*state.policy).clone());
        state.grants.clear();
    }
    pub fn covers(&self, product: Option<BrowserProduct>) -> bool {
        self.covers_at(product, None)
    }
    pub(crate) fn covers_at(
        &self,
        product: Option<BrowserProduct>,
        revision: Option<&Arc<Policy>>,
    ) -> bool {
        let s = self.state.lock().unwrap();
        revision.is_none_or(|p| Arc::ptr_eq(p, &s.policy))
            && !s.policy.expired()
            && s.grants.iter().any(|(k, g)| {
                g.active()
                    && match k {
                        Key::Profile(GrantScope::All) => true,
                        Key::Profile(GrantScope::Products(p)) => {
                            product.is_none_or(|x| p.contains(&x))
                        }
                        _ => false,
                    }
            })
    }
    pub fn grant(
        &self,
        scope: GrantScope,
        ttl: Option<Duration>,
        source: GrantSource,
    ) -> Result<GrantStatus, String> {
        self.grant_if_current(None, scope, ttl, source)
    }
    pub fn grant_if_current(
        &self,
        confirmed: Option<&Policies>,
        scope: GrantScope,
        ttl: Option<Duration>,
        source: GrantSource,
    ) -> Result<GrantStatus, String> {
        if matches!(&scope,GrantScope::Products(p) if p.is_empty() || p.iter().any(|b|b.cli_name().is_none()))
        {
            return Err("invalid browser grant scope".into());
        }
        if ttl.is_some_and(|t| !(policy::MIN_GRANT_TTL..=policy::MAX_GRANT_TTL).contains(&t)) {
            return Err("grant TTL must be between 1s and 24h".into());
        }
        let mut s = self.state.lock().unwrap();
        if s.policy.expired()
            || confirmed.is_some_and(|p| {
                p.expired() || !Arc::ptr_eq(&s.policy, p.client()) || s.revocations != p.revocations
            })
        {
            return Err("policy changed or expired during confirmation".into());
        }
        let g = Grant {
            floor: None,
            until: ttl.map(|t| Instant::now() + t),
            issued: policy::now_unix_ms() as u64,
            source,
        };
        let status = g.status(&scope);
        if scope == GrantScope::All && ttl.is_none() {
            s.grants.retain(|k, _| !matches!(k, Key::Profile(_)));
        }
        s.grants.insert(Key::Profile(scope), g);
        Ok(status)
    }
    pub fn revoke(&self, products: Option<&BTreeSet<BrowserProduct>>) -> Result<usize, String> {
        let mut s = self.state.lock().unwrap();
        s.grants.retain(|_, g| g.active());
        if products.is_some() && s.grants.contains_key(&Key::Profile(GrantScope::All)) {
            return Err("cannot revoke specific browsers while an 'all' grant is active; revoke the 'all' grant first".into());
        }
        // A revoke also cancels a confirmation still waiting for the operator.
        s.revocations += 1;
        let mut removed = 0;
        s.grants = std::mem::take(&mut s.grants)
            .into_iter()
            .filter_map(|(mut k, g)| {
                match (&mut k, products) {
                    (Key::Profile(_), None) => {
                        removed += 1;
                        return None;
                    }
                    (Key::Profile(GrantScope::Products(p)), Some(targets)) => {
                        let n = p.len();
                        p.retain(|b| !targets.contains(b));
                        removed += n - p.len();
                        if p.is_empty() {
                            return None;
                        }
                    }
                    _ => {}
                }
                Some((k, g))
            })
            .collect();
        drop(s);
        self.evict();
        Ok(removed)
    }
    fn active(&self) -> std::sync::MutexGuard<'_, ClientState> {
        let mut state = self.state.lock().unwrap();
        if state.policy.expired() {
            state.grants.clear();
        }
        state.grants.retain(|_, grant| grant.active());
        state
    }
    pub fn active_grants(&self) -> Vec<GrantStatus> {
        let s = self.active();
        let mut out: Vec<_> = s
            .grants
            .iter()
            .filter_map(|(k, g)| match k {
                Key::Profile(scope) => Some(g.status(scope)),
                Key::Call(..) => None,
            })
            .collect();
        out.sort_by(|a, b| (&a.scope, &a.products).cmp(&(&b.scope, &b.products)));
        out
    }
    pub fn grant_count(&self) -> usize {
        self.active().grants.len()
    }
}

pub type Floor = Arc<dyn Fn() -> Arc<Policy> + Send + Sync>;

/// Owned by one driver. A transport key is minted by the host, never taken
/// from a tool argument, including a public session label.
pub struct Permissions {
    pub managed_floor: Arc<Policy>,
    pub(crate) launch_policy: Arc<Policy>,
    floor: RwLock<Floor>,
    pub local: Arc<Client>,
    clients: Mutex<HashMap<String, Arc<Client>>>,
    launch: AtomicBool,
    browser: Weak<BrowserEngine>,
}
impl Default for Permissions {
    fn default() -> Self {
        Self::new(Policy::allow_all(), Policy::allow_all(), None)
    }
}
impl Permissions {
    pub fn configured(browser: Option<&Arc<BrowserEngine>>) -> Result<Self, String> {
        let load = |p: Option<Arc<Policy>>| {
            p.map(Arc::unwrap_or_clone)
                .unwrap_or_else(Policy::allow_all)
        };
        Ok(Self::new(
            load(policy::configured_managed_policy()?),
            load(policy::configured_policy()?),
            browser,
        ))
    }

    pub fn new(managed_floor: Policy, floor: Policy, browser: Option<&Arc<BrowserEngine>>) -> Self {
        let floor = Arc::new(floor);
        Self {
            managed_floor: Arc::new(managed_floor),
            launch_policy: Arc::new(Policy::allow_all()),
            floor: RwLock::new(Arc::new(move || floor.clone())),
            local: Client::new(Policy::allow_all(), browser),
            clients: Default::default(),
            launch: AtomicBool::new(false),
            browser: browser.map(Arc::downgrade).unwrap_or_default(),
        }
    }
    pub fn set_floor(&self, floor: Floor) {
        *self.floor.write().unwrap() = floor;
    }
    pub fn floor(&self) -> Arc<Policy> {
        (self.floor.read().unwrap())()
    }
    pub fn policies(&self, client: &Client) -> Policies {
        let floor = self.floor();
        let mut s = client.state.lock().unwrap();
        let policies = Policies {
            documents: [
                self.managed_floor.clone(),
                floor,
                self.launch_policy.clone(),
                s.policy.clone(),
            ],
            revocations: s.revocations,
        };
        if policies.expired() {
            s.grants.clear();
        }
        policies
    }
    pub fn client(&self, owner: Option<&str>) -> Arc<Client> {
        let Some(owner) = owner else {
            return self.local.clone();
        };
        let mut clients = self.clients.lock().unwrap();
        clients
            .entry(owner.to_owned())
            .or_insert_with(|| {
                let client = Client::new(Policy::allow_all(), self.browser.upgrade().as_ref());
                if self.launch.load(Ordering::Acquire) {
                    client
                        .grant(GrantScope::All, None, GrantSource::Startup)
                        .unwrap();
                }
                client
            })
            .clone()
    }
    pub fn disconnect(&self, owner: &str) {
        let client = self.clients.lock().unwrap().remove(owner);
        if let Some(client) = client {
            client.set_policy(Policy::default());
        }
    }
    pub fn launch_grant(&self) {
        self.local
            .grant(GrantScope::All, None, GrantSource::Startup)
            .unwrap();
        self.launch.store(true, Ordering::Release);
    }
    /// Only a connection whose identity we minted may receive a live grant.
    pub fn operator_client(&self) -> Result<Arc<Client>, String> {
        let clients = self.clients.lock().unwrap();
        let mut live = clients.iter().filter(|(key, _)| Self::issued(key));
        let first = live.next();
        if live.next().is_some() {
            return Err("live grants require exactly one connected client".into());
        }
        Ok(first.map_or_else(|| self.local.clone(), |(_, client)| client.clone()))
    }
    pub fn issued(id: &str) -> bool {
        id.starts_with("control-") || id.contains("-control-")
    }
    pub fn revoke(&self, products: Option<&BTreeSet<BrowserProduct>>) -> Result<usize, String> {
        if products.is_none() {
            self.launch.store(false, Ordering::Release);
        }
        let mut count = self.local.revoke(products)?;
        for c in self.clients.lock().unwrap().values() {
            count += c.revoke(products)?;
        }
        Ok(count)
    }
}

#[derive(PartialEq, Eq, Clone, Copy)]
enum Phase {
    Open,
    Ending,
    Cleaning,
    Ended,
}
struct SessionState {
    phase: Phase,
    in_flight: usize,
    last: Instant,
    launched_apps: HashMap<Pid, ProcessFingerprint>,
    held: Vec<(Button, tokio::sync::OwnedMutexGuard<()>)>,
    reason: SessionEndReason,
    failures: Vec<session::SessionCleanupFailure>,
}
pub(crate) struct Life {
    pub generation: String,
    pub id: String,
    pub owner: String,
    pub label: Option<String>,
    created: Instant,
    pub client: Arc<Client>,
    delegated: bool,
    state: Mutex<SessionState>,
    drained: tokio::sync::Notify,
}
impl Life {
    pub fn new(
        id: String,
        owner: String,
        label: Option<String>,
        client: Arc<Client>,
        delegated: bool,
    ) -> Self {
        let now = Instant::now();
        Self {
            generation: uuid::Uuid::new_v4().to_string(),
            id,
            owner,
            label,
            created: now,
            client,
            delegated,
            drained: Default::default(),
            state: Mutex::new(SessionState {
                phase: Phase::Open,
                in_flight: 0,
                last: now,
                launched_apps: Default::default(),
                held: Vec::new(),
                reason: SessionEndReason::Unknown,
                failures: vec![],
            }),
        }
    }
    pub async fn wait(&self) {
        loop {
            let notified = self.drained.notified();
            if self.finished() {
                return;
            }
            notified.await
        }
    }
    pub fn closed(&self) -> bool {
        self.state.lock().unwrap().phase != Phase::Open
    }
    pub fn finished(&self) -> bool {
        self.state.lock().unwrap().phase == Phase::Ended
    }
    pub fn reason(&self) -> SessionEndReason {
        self.state.lock().unwrap().reason
    }
    pub fn failures(&self) -> Vec<session::SessionCleanupFailure> {
        self.state.lock().unwrap().failures.clone()
    }
    pub fn delegated(&self) -> bool {
        self.delegated
    }
    pub fn snapshot(&self, ttl: Duration) -> Option<session::LifecycleSessionSnapshot> {
        let state = self.state.lock().unwrap();
        if state.phase == Phase::Ended {
            return None;
        }
        let (transport, client_kind) = session::infer_transport_metadata(&self.owner);
        let idle = state.last.elapsed();
        let ttl = self
            .client
            .policy()
            .idle_timeout
            .map(Duration::from_secs)
            .map_or(ttl, |d| d.min(ttl));
        Some(session::LifecycleSessionSnapshot {
            runtime_id: self.id.clone(),
            public_label: self.label.clone(),
            implicit: self.label.is_none(),
            transport,
            client_kind,
            owner_transport: self.owner.clone(),
            ending: state.phase != Phase::Open,
            started_for: self.created.elapsed(),
            idle,
            idle_ttl: ttl,
            expires_in: ttl.saturating_sub(idle),
        })
    }
}
pub struct Session<O: Os> {
    pub(crate) driver: Arc<Driver<O>>,
    pub(crate) os: O,
    pub(crate) life: Life,
    pub(crate) snapshots: SnapshotRing<O::Snapshot>,
}
struct CallGuard<'a, O: Os>(&'a Session<O>);
impl<O: Os> Drop for CallGuard<'_, O> {
    fn drop(&mut self) {
        self.0.transition(None, None)
    }
}
impl<O: Os> Drop for Session<O> {
    fn drop(&mut self) {
        self.end()
    }
}
#[derive(Debug)]
pub enum Refusal {
    SessionEnded,
    Denied(String),
    Failed(Box<ToolResult>),
}
impl From<ToolResult> for Refusal {
    fn from(result: ToolResult) -> Self {
        Self::Failed(Box::new(result))
    }
}
pub enum Outcome {
    Batch(crate::batch_tools::Batch),
    Desktop(Box<crate::engine::observe::DesktopObservation>),
    Display(crate::os::Display),
    Pointer(Option<crate::os::Pointer>),
    Window(Box<crate::engine::observe::window::WindowObservation>),
    Windows(crate::os::WindowInventory),
    Activated(crate::os::Activation),
    Frame(
        &'static str,
        Box<crate::action_record::ActionExecutionRecord>,
    ),
    Extra(usize, crate::os::ExtraAnswer),
    Health(Box<crate::health_report::Report>),
    Apps(crate::os::AppList),
    Delivered(Did, Place, Box<DeliveryOutcome>, RequestedDelivery),
    Launched(Launched),
    Terminated(u32, Terminated),
    Cursor(CursorAnswer),
    Permissions(PermissionReport),
    Reply(ToolResult),
}
/// Convert a native request to its operation and project the matching result.
pub trait Request<O: Os>: Send {
    type Output;
    fn command(self) -> Command<O>;
    fn output(outcome: Outcome, session: &Session<O>) -> Result<Self::Output, Refusal>;
}
pub struct Command<O: Os> {
    pub(crate) name: String,
    pub(crate) body: Body<O>,
    pub(crate) target: Target,
    pub(crate) prompts_os_permission: bool,
    // Decode at the boundary, but report a malformed revision only after
    // authorization, the protection probes and input lane admission.
    pub(crate) expected_ui_tree_revision: Option<Result<u64, Box<ToolResult>>>,
    pub(crate) source: Source<NativeCommand<O>>,
    pub(crate) cursor: crate::cursor_events::Activity,
    pub(crate) read_only: bool,
    pub(crate) internal_view: bool,
}
/// The wire keeps its normalized arguments for arbitrary policy keys and
/// host callbacks. For a direct request, borrow fields from the owned action.
pub(crate) enum Source<A> {
    Wire(Value),
    Native(fn(&A) -> Arguments<'_>),
}
pub(crate) enum Body<O: Os> {
    Native(NativeCommand<O>),
    ActiveContext,
    BrowserTabs(crate::browser::tabs::Command),
    ScreenLock(cua_driver_contract::ScreenLockInput),
    Read(cua_driver_contract::ClipboardReadInput),
    Write(cua_driver_contract::ClipboardWriteInput),
    Perceive(
        cua_driver_contract::ParseVisualRegionsInput,
        crate::capture_runtime::CaptureBinding,
    ),
    Browser(crate::browser::BrowserCommand),
    Config(bool),
    Health(crate::health_report::HealthQuery),
    Start(crate::recording::tools::Start),
    Stop,
    Recording,
    Steps(crate::batch_tools::Plan),
    Host(Call, wire::HostBrowser),
}
impl<O: Os> Body<O> {
    /// Whether its input may reach a security prompt.
    pub(crate) fn prompt(&self) -> PromptInput {
        match self {
            Self::Native(NativeCommand::Click(input)) => input.call.prompt,
            Self::Native(NativeCommand::Key(input)) => input.call.prompt,
            _ => PromptInput::Refuse,
        }
    }
}
impl<O: Os> Request<O> for Command<O> {
    type Output = Outcome;
    fn command(self) -> Self {
        self
    }
    fn output(o: Outcome, _: &Session<O>) -> Result<Outcome, Refusal> {
        Ok(o)
    }
}
impl<O: Os> Session<O> {
    pub fn id(&self) -> &str {
        &self.life.id
    }
    pub fn end(&self) {
        self.transition(Some(SessionEndReason::Explicit), None)
    }
    pub(crate) fn transition(&self, reason: Option<SessionEndReason>, idle: Option<Duration>) {
        let mut state = self.life.state.lock().unwrap();
        if let Some(reason) = reason {
            if state.phase != Phase::Open
                || idle.is_some_and(|ttl| state.in_flight != 0 || state.last.elapsed() < ttl)
            {
                return;
            }
            state.phase = Phase::Ending;
            self.life.client.clear_grants();
            state.launched_apps.clear();
            state.reason = reason;
        } else {
            state.in_flight -= 1;
            state.last = Instant::now();
        }
        if state.in_flight != 0 || state.phase != Phase::Ending {
            return;
        }
        state.phase = Phase::Cleaning;
        let held = std::mem::take(&mut state.held);
        drop(state);
        let mut failures = Vec::new();
        for (button, _lease) in held {
            let release = || self.os.pointer_up(&button);
            // A transient failure can occur during cleanup itself. Keep the
            // lease through one retry, only if the platform knows it failed.
            let released = crate::blocking::run_blocking_section(|| match release() {
                Err(e)
                    if e.fault()
                        .is_some_and(|f| f.effect == crate::os::Effect::Failed) =>
                {
                    release()
                }
                result => result,
            });
            if let Err(err) = released {
                failures.push(session::SessionCleanupFailure {
                    hook: "pointer_up".into(),
                    error: err.to_string(),
                });
            }
        }
        let id = self.id();
        self.snapshots.rows.clear();
        self.snapshots.captures.retire_runtime();
        self.snapshots.frames.clear();
        crate::agent_cursor::forget_input_origin(id);
        if self.driver.services.recording.is_armed() {
            if let Err(e) = self.driver.services.recording.stop(StopBy::Owner(id)) {
                failures.push(session::SessionCleanupFailure {
                    hook: "recording".into(),
                    error: e.to_string(),
                })
            }
        }
        if let Some(browser) = &self.driver.services.browser {
            browser.end_session(id)
        }
        for release in &self.driver.services.owned_resources {
            release(id)
        }
        failures.extend(session::cleanup(id));
        session::untrack(self);

        let mut state = self.life.state.lock().unwrap();
        state.failures = failures;
        state.phase = Phase::Ended;
        self.life.drained.notify_waiters();
        drop(state);
        crate::server::observe_agent_session_ended(session::public_session_label(id));
    }
    /// Native focus and hardware-pointer loans last for one call only.
    /// A persistent hold must address a specific receiver without such a loan.
    pub(crate) async fn button(&self, input: Input<O, Click>, hold: Hold) -> Sent {
        use crate::os::{Refusal, RefusalCode};
        let invalid = |message| Refusal::new(RefusalCode::InvalidArguments, message);
        if input.desktop || input.call.delivery.is_foreground() {
            return Err(Refusal::new(
                RefusalCode::ForegroundUnavailable,
                "A pointer hold requires a background window. Foreground input is restored after each call.",
            ));
        }
        let key = match input.action.button.as_str() {
            "right" => 1,
            "middle" => 2,
            _ => 0,
        };
        let lease = if hold == Hold::Down {
            Some(
                self.driver.buttons[key]
                    .clone()
                    .try_lock_owned()
                    .map_err(|_| invalid("This pointer button is already held."))?,
            )
        } else {
            None
        };
        let mut button = self.os.aim_button(input).await?;
        // No cancellation point between sending and registering a press. A
        // concurrent end waits for our CallGuard before draining held buttons.
        crate::blocking::run_blocking_section(|| {
            if let Some(lease) = lease {
                let sent = self.os.pointer_down(&button);
                // Losing the acknowledgement after dispatch is not proof
                // that the target saw no press. Undo it or retain the lease.
                let retain = match &sent {
                    Ok(_) => true,
                    Err(e)
                        if e.fault()
                            .is_some_and(|f| f.effect == crate::os::Effect::Uncertain) =>
                    {
                        self.os.pointer_up(&button).is_err()
                    }
                    Err(_) => false,
                };
                if retain {
                    self.life.state.lock().unwrap().held.push((button, lease));
                }
                sent
            } else {
                let mut state = self.life.state.lock().unwrap();
                let index = state
                    .held
                    .iter()
                    .position(|(b, _)| {
                        b.name == button.name
                            && b.target == button.target
                            && b.receiver == button.receiver
                    })
                    .ok_or_else(|| {
                        invalid("No matching button is held on this target in this session.")
                    })?;
                let held = state.held.swap_remove(index);
                button.gesture = held.0.gesture;
                drop(state);
                let result = self.os.pointer_up(&button);
                if result.is_err() {
                    self.life.state.lock().unwrap().held.push(held)
                }
                result
            }
        })
    }
    pub fn set_policy(&self, policy: Policy) {
        self.life.client.set_policy(policy);
    }
    pub(crate) fn policies(&self) -> Policies {
        self.driver.services.permissions.policies(&self.life.client)
    }
    pub(crate) fn expired(&self) -> bool {
        let policies = self.policies();
        let s = self.life.state.lock().unwrap();
        policies.expired()
            || s.in_flight == 0 && policies.idle().is_some_and(|d| s.last.elapsed() >= d)
    }
    pub(crate) fn retain_call(&self) -> bool {
        let mut state = self.life.state.lock().unwrap();
        if state.phase != Phase::Open || state.in_flight == 0 {
            return false;
        }
        state.in_flight += 1;
        true
    }
    fn admit(&self, policies: &Policies) -> Result<CallGuard<'_, O>, Refusal> {
        let mut state = self.life.state.lock().unwrap();
        if state.phase != Phase::Open {
            return Err(Refusal::SessionEnded);
        }
        if policies.expired()
            || policies
                .idle()
                .is_some_and(|ttl| state.in_flight == 0 && state.last.elapsed() >= ttl)
        {
            drop(state);
            self.transition(
                Some(SessionEndReason::IdleTimeout),
                if policies.expired() {
                    None
                } else {
                    policies.idle()
                },
            );
            return Err(Refusal::Denied("session authorization expired".into()));
        }
        state.in_flight += 1;
        Ok(CallGuard(self))
    }

    /// Validate and (optionally) cache a reply in the same critical section.
    /// Even replacing a policy by identical text invalidates the pending ask.
    fn confirm(&self, policies: &Policies, grant: Option<(Key, Instant)>) -> Result<(), Refusal> {
        let current = self.policies();
        let state = self.life.state.lock().unwrap();
        if state.phase != Phase::Open {
            return Err(Refusal::SessionEnded);
        }
        let mut client = self.life.client.state.lock().unwrap();
        if !Arc::ptr_eq(&client.policy, policies.client())
            || client.revocations != policies.revocations
            || !policies.is_current(&current)
            || policies.idle().is_some_and(|t| state.last.elapsed() >= t)
        {
            return Err(Refusal::Denied(
                "policy changed or expired during the call".into(),
            ));
        }
        if let Some((key, until)) = grant {
            client.grants.retain(|_, g| g.active());
            client.grants.insert(
                key,
                Grant {
                    floor: Some(Arc::downgrade(&policies.documents[1])),
                    until: Some(until),
                    issued: policy::now_unix_ms() as u64,
                    source: GrantSource::Live,
                },
            );
        }
        Ok(())
    }

    // Bind an approval to the resolved process instance, even when only a
    // window or an element token was supplied. Failure to identify it is final.
    async fn recipient(&self, cmd: &Command<O>) -> Result<Option<ProcessFingerprint>, Refusal> {
        let invalid = || Refusal::Denied("cannot verify approval target".into());
        let mut pid = cmd.resolved_pid();
        let browser = matches!(cmd.body, Body::Browser(_));
        if let Some(id) = cmd.window().filter(|_| !browser) {
            let owner = self.os.window_owner(id).ok_or_else(invalid)?;
            if pid.is_some_and(|p| p != owner) {
                return Err(invalid());
            }
            pid = Some(owner);
        }
        let Some(pid) = pid else { return Ok(None) };
        if pid == 0 || pid == std::process::id() {
            return Err(invalid());
        }
        let pid = i64::from(pid);
        let process = if browser {
            self.driver
                .services
                .browser
                .as_ref()
                .ok_or_else(invalid)?
                .recipient(pid, cmd.window())
                .await
        } else {
            self.os.processes(pid).await
        };
        process
            .filter(|p| p.pid == pid && p.start_time.is_some())
            .map(Some)
            .ok_or_else(invalid)
    }

    fn identities(&self, cmd: &Command<O>, process: Option<&ProcessFingerprint>) -> Value {
        if cmd.target.scope == crate::screen_lock::LockScope::DesktopInput {
            return serde_json::json!(["display"]);
        }
        policy::identities(
            process.map(|p| p.pid as u64),
            cmd.window(),
            process
                .and_then(|p| self.os.app_bundle(p.pid as u32).bundle_id)
                .as_deref(),
            process.and_then(|p| p.executable.as_deref()),
        )
    }

    // The policy can be unchanged while the filesystem or app identity
    // changes. Reapply the same rules before caching an approval and again
    // after queuing. Bound CDP calls recheck their live origin separately.
    fn recheck(
        &self,
        cmd: &Command<O>,
        policies: &Policies,
        process: Option<&ProcessFingerprint>,
        approved: Decision,
    ) -> Result<(), Refusal> {
        let name = cmd.name.as_str();
        if cmd.browser_tab().is_none() && policies.dynamic(name, cmd.arguments()) {
            let target = self.identities(cmd, process);
            if policies.evaluate(name, cmd.arguments(), Some(&target)) > approved {
                return Err(Refusal::Denied(policy::denial_message(name)));
            }
        }
        Ok(())
    }

    async fn authorize(
        &self,
        cmd: &mut Command<O>,
        policies: &Policies,
    ) -> Result<(Option<ProcessFingerprint>, Option<Instant>, Decision), Refusal> {
        let name = cmd.name.as_str();
        let pid = cmd.resolved_pid().map(i64::from);
        let attach = cmd.existing_profile();
        let services = &self.driver.services;
        if pid == Some(i64::from(std::process::id())) {
            return Err(Refusal::Denied(
                "cannot target the authorization process".into(),
            ));
        }
        if cmd.prompts_os_permission && self.os.capabilities().prompts_for_permissions {
            return Err(protected_refusal(
                "os_permission_prompt_requires_trusted_host",
                "operating-system permission prompts must be initiated by a trusted host",
            )
            .into());
        }
        let denied = || Refusal::Denied(policy::denial_message(name));
        let scoped = policies.uses(name, "@target");
        let mut process = if scoped {
            self.recipient(cmd).await?
        } else {
            None
        };
        let target = scoped.then(|| self.identities(cmd, process.as_ref()));
        let mut decision = policies.evaluate(name, cmd.arguments(), target.as_ref());
        let mut origins = None;
        if let Some(tab) = cmd.browser_tab().filter(|_| policies.uses_origin()) {
            // Origin-scoped sessions can run the pinned browser view but never
            // arbitrary script or history navigation on a page they cannot name.
            let args = cmd.arguments().json();
            match args["method"].as_str() {
                Some("Runtime.evaluate")
                    if !cmd.internal_view
                        || !crate::browser::is_internal_view_params(&args["params"]) =>
                {
                    return Err(denied())
                }
                Some("Runtime.callFunctionOn" | "Page.navigateToHistoryEntry") => {
                    return Err(denied())
                }
                _ => {}
            }
            let (live, destination) = tab
                .origins(self.id(), services.browser.as_ref().ok_or_else(denied)?)
                .await
                .map_err(Refusal::Denied)?;
            let mut args = cmd.arguments().json().into_owned();
            args["origin"] = Value::String(live.clone());
            decision = policies.decision(name, &args);
            if let Some(destination) = &destination {
                args["origin"] = Value::String(destination.clone());
                decision = decision.max(policies.decision(name, &args));
            }
            if let Body::Browser(browser) = &mut cmd.body {
                browser.approved(None, Some(live.clone()));
            }
            origins = Some((live, destination));
        }
        if decision == Decision::Deny {
            return Err(denied());
        }
        // An operator may enable a brief foreground retry for a background
        // drag. That retry needs its own Allow, never a background approval.
        if let Body::Native(NativeCommand::Drag(input)) = &mut cmd.body {
            if input.call.delivery.allows_escalation() {
                let mut retry = cmd.source.wire().clone();
                retry["delivery_mode"] = Value::String("foreground".into());
                if policies.evaluate(
                    name,
                    Arguments::Wire(&retry, Some(RequestedDelivery::Foreground)),
                    target.as_ref(),
                ) != Decision::Allow
                {
                    input.call.delivery = crate::command::DeliveryMode::BackgroundStrict;
                }
            }
        }
        let mut resolved_app = None;
        if let Body::Native(NativeCommand::Launch(launch, browser)) = &mut cmd.body {
            *browser = crate::default_apps::browser_for_launch(
                &self.os,
                launch,
                policies.exclusions().as_ref(),
            )
            .await
            .map_err(ToolResult::from)?;
            if let Some(app) = browser.clone() {
                let mut resolved = cmd.arguments().json().into_owned();
                resolved["bundle_id"] = Value::String(app.identifier.clone());
                resolved["name"] = Value::String(app.name.clone());
                decision = decision.max(policies.evaluate(
                    name,
                    Arguments::Wire(&resolved, cmd.target.delivery),
                    target.as_ref(),
                ));
                if decision == Decision::Deny {
                    return Err(denied());
                }
                resolved_app = Some(app);
            }
        }
        if attach && services.ui.is_some() {
            if let (Some(engine), Some(pid), Some(window)) =
                (&services.browser, pid, cmd.target.window_id)
            {
                if engine
                    .needs_approval(
                        &self.life.client,
                        pid,
                        window,
                        cmd.target.delivery == Some(RequestedDelivery::Foreground),
                    )
                    .await
                    .map_err(|e| {
                        if e.code.as_str() == "background_unavailable" {
                            wire::browser_not_prepared(&e)
                        } else {
                            ToolResult::from(e)
                        }
                    })?
                {
                    decision = Decision::Ask;
                }
            } else {
                decision = Decision::Ask;
            }
        }
        if !scoped && (name == "kill_app" || decision == Decision::Ask && services.ui.is_some()) {
            process = self.recipient(cmd).await?;
        }
        if name == "kill_app"
            && !process.as_ref().is_some_and(|p| {
                p.start_time.is_some()
                    && self
                        .life
                        .state
                        .lock()
                        .unwrap()
                        .launched_apps
                        .get(&Pid(p.pid as u32))
                        .is_some_and(|old| old.matches(p))
            })
        {
            return Err(protected_refusal(
                "foreign_process_termination_denied",
                "only a process launched by this session can be terminated",
            )
            .into());
        }
        if decision == Decision::Allow {
            return Ok((process, None, decision));
        }

        let refused = || {
            protected_refusal(
                if attach {
                    "browser_consent_required"
                } else {
                    "authorization_required"
                },
                "the host did not approve this operation",
            )
        };
        let ui = services.ui.as_ref().ok_or_else(refused)?;
        if let (Some(tab), None) = (cmd.browser_tab(), &origins) {
            origins = Some(
                tab.origins(self.id(), services.browser.as_ref().ok_or_else(denied)?)
                    .await
                    .map_err(Refusal::Denied)?,
            );
        }
        use sha2::{Digest, Sha256};
        let arguments = cmd.arguments().json();
        let key = Key::Call(
            self.life.generation.clone(),
            Sha256::digest(
                serde_json::to_vec(&(name, &*arguments, &process, &resolved_app, &origins))
                    .expect("serializable call"),
            )
            .into(),
        );
        let cached = self
            .life
            .client
            .state
            .lock()
            .unwrap()
            .grants
            .get(&key)
            .filter(|g| {
                g.active()
                    && g.floor
                        .as_ref()
                        .is_some_and(|f| f.as_ptr() == Arc::as_ptr(&policies.documents[1]))
            })
            .and_then(|g| g.until);
        let until = if let Some(end) = cached {
            Some(end)
        } else {
            let target = if let Some(app) = resolved_app.as_ref() {
                app.identifier.clone()
            } else if let Some((origin, destination)) = &origins {
                destination
                    .as_ref()
                    .map_or_else(|| origin.clone(), |to| format!("{origin} → {to}"))
            } else if let Some(pid) = process.as_ref().map(|p| p.pid) {
                cmd.window().map_or_else(
                    || format!("pid {pid}"),
                    |window| format!("pid {pid}, window {window}"),
                )
            } else {
                ["bundle_id", "name", "path", "launch_path"]
                    .iter()
                    .find_map(|k| arguments[*k].as_str())
                    .unwrap_or("desktop")
                    .to_owned()
            };
            let tool = if attach {
                "browser_prepare.existing_profile"
            } else {
                name
            };
            let prompt = AskRequest {
                tool: tool.to_owned(),
                summary: format!("Allow {tool} on {target}?"),
                target,
                delivery: cmd.arguments().delivery(name).map(|d| {
                    match d {
                        Delivery::Foreground => "foreground",
                        Delivery::Background => "background",
                    }
                    .into()
                }),
            };
            use futures_util::FutureExt;
            let reply = std::panic::AssertUnwindSafe(ui.show_prompt(prompt)).catch_unwind();
            let reply = tokio::time::timeout(Duration::from_secs(120), reply)
                .await
                .ok()
                .and_then(Result::ok)
                .unwrap_or(AskReply::Deny);
            let end = match reply {
                AskReply::AllowOnce => None,
                AskReply::AllowFor { ttl_ms } if (1..=86_400_000).contains(&ttl_ms) => {
                    Some(Instant::now() + Duration::from_millis(ttl_ms))
                }
                _ => return Err(refused().into()),
            };
            if self.recipient(cmd).await? != process {
                return Err(denied());
            }
            if let (Some(tab), Some(origins)) = (cmd.browser_tab(), &origins) {
                if &tab
                    .origins(self.id(), services.browser.as_ref().ok_or_else(denied)?)
                    .await
                    .map_err(Refusal::Denied)?
                    != origins
                {
                    return Err(denied());
                }
            }
            self.recheck(cmd, policies, process.as_ref(), decision)?;
            self.confirm(policies, end.map(|until| (key, until)))?;
            end
        };
        if let Body::Browser(browser) = &mut cmd.body {
            browser.approved(until, origins.map(|o| o.0));
        }
        Ok((process, until, decision))
    }

    /// Admission and end linearize on the same lock. No lock is held while
    /// awaiting an OS call, the input lane, or the host's decision.
    pub async fn run<R: Request<O>>(&self, req: R) -> Result<R::Output, Refusal> {
        self.run_with(req, self.policies()).await
    }
    pub(crate) async fn run_with<R: Request<O>>(
        &self,
        req: R,
        policies: Policies,
    ) -> Result<R::Output, Refusal> {
        let _call = self.admit(&policies)?;
        let mut command = req.command();
        let exclusions = policies.exclusions();
        let policy = exclusions
            .as_ref()
            .filter(|_| !matches!(command.name.as_str(), "stop_recording" | "screen_lock"));
        if let Some(policy) = policy {
            policy.admit(&self.os, &command).map_err(ToolResult::from)?;
            policy.bind(&mut command);
        }
        let (process, until, decision) = self.authorize(&mut command, &policies).await?;
        let physical = crate::lanes::is_physical_desktop_action(&command.name);
        let lanes = self.lanes(&command).await?;
        // A queued action can outlive the policy file or a native window.
        if let Some(policy) = policy.filter(|_| physical) {
            policy.admit(&self.os, &command).map_err(ToolResult::from)?;
        }
        if physical
            || matches!(
                command.name.as_str(),
                "get_window_state"
                    | "get_desktop_state"
                    | "debug_window_info"
                    | "start_recording"
                    | "browser_cdp"
                    | "get_browser_state"
                    | "browser_window_tabs"
                    | "parse_visual_regions"
            )
        {
            let scope = if physical {
                command.target.scope
            } else {
                crate::screen_lock::LockScope::Capture
            };
            let lock_check = if let Some(check) = &self.driver.services.lock_probe {
                check(&scope)
            } else {
                crate::screen_lock::admit(scope, &self.os.lock_state(), None)
                    .map_err(crate::os::Refusal::from)
            };
            if let Err(refusal) = lock_check {
                let locked_window_input = O::PLATFORM == cua_driver_contract::Platform::Macos
                    && refusal.is(crate::os::RefusalCode::ScreenLocked)
                    && command.admits_locked_window_input();
                if !locked_window_input {
                    return Err(ToolResult::from(refusal).into());
                }
            }
        }
        if physical {
            if let Some(check) = &self.driver.services.prompt_probe {
                check(&command.target).map_err(ToolResult::from)?
            }
            if let Body::Native(NativeCommand::Click(press)) = &command.body {
                if press.call.prompt == PromptInput::Decline {
                    let admitted = self.os.admit_press(press).await;
                    admitted.map_err(ToolResult::from)?
                }
            }
        }
        if let Some(expected) = command.expected_ui_tree_revision.take() {
            crate::ui_tree_revision::check(
                self.observations(),
                &command.name,
                expected.map_err(Refusal::Failed)?,
                &command.target,
            )?;
        }
        if process.is_some() && self.recipient(&command).await? != process {
            return Err(Refusal::Denied(
                "approval target changed while queued".into(),
            ));
        }
        if until.is_some_and(|t| t <= Instant::now()) {
            return Err(Refusal::Denied("grant expired while queued".into()));
        }
        self.recheck(&command, &policies, process.as_ref(), decision)?;
        self.confirm(&policies, None)?;
        let name = &command.name;
        if name != "end_session" && (name != "check_permissions" || command.prompts_os_permission) {
            crate::tool_activity::note_tool_activity()
        }
        let recording = &self.driver.services.recording;
        let turn = recording.begin_turn_if_armed(self, &command);
        let click = turn
            .as_ref()
            .and_then(crate::recording::PendingTurn::dispatch_click);
        let event = command
            .cursor
            .for_session(self.id(), self.life.label.as_deref());
        let command_read_only = command.read_only;
        let action = Box::pin(self.dispatch(command, click, process, lanes.window_lease()));
        let result = match &lanes.desktop {
            Some(call) => call.scope(action).await,
            None => action.await,
        };
        crate::cursor_events::end_tool(event);
        drop(lanes);
        if let Some(turn) = turn {
            crate::blocking::run_blocking_section(|| recording.finish_call(turn, &result))
        }
        let mut outcome = result?;
        if let Some(policy) = policy {
            policy
                .filter_inventory(&self.os, &mut outcome)
                .map_err(ToolResult::from)?;
        }
        // Shutdown drains work already dispatched. An ordinary policy change
        // must still withhold a read that completed under the old rules.
        if command_read_only {
            match self.confirm(&policies, None) {
                Err(Refusal::SessionEnded)
                    if self.life.reason() == SessionEndReason::ProcessExit => {}
                other => other?,
            }
        }
        R::output(outcome, self)
    }
    async fn lanes(&self, command: &Command<O>) -> Result<crate::lanes::InputAdmission, Refusal> {
        use crate::lanes::*;
        let name = command.name.as_str();
        let target = &command.target;
        let window = command.window();
        let turn = window.and_then(|w| self.os.window_turn(w));
        let mut lanes = InputAdmission::default();
        if let Some(lane) = Lane::for_text_input(name, target.pid, turn) {
            lanes.admit(lane).await?
        }
        if is_physical_desktop_action(name) {
            let dispatch = crate::desktop_state::Dispatch::current().for_session_tool(
                name,
                target.delivery,
                self.id(),
            );
            let lease = dispatch
                .prepare(
                    target.window(),
                    target.delivery == Some(RequestedDelivery::Foreground),
                )
                .await
                .map_err(|e| protected_refusal("input_interrupted", &e.to_string()))?;
            lanes.desktop = lease.map(|l| DesktopCall(Some(l)));
            let independent = self.os.capabilities().independent_input(name)
                || command
                    .window_input()
                    .is_some_and(|input| self.os.independent_window_input(input));
            if lanes.desktop.is_none() {
                let off_desktop = !requires_desktop_coordination(name, target, independent)
                    && match turn {
                        Some(turn) => lanes.admit_off_desktop(turn).await?,
                        None => true,
                    };
                if off_desktop {
                    return Ok(lanes);
                }
                lanes.admit(Lane::Desktop).await?
            }
            match turn {
                Some(turn) => lanes.admit(Lane::Window(turn)).await?,
                None if window.is_none() => lanes.admit_every_window().await?,
                None => {}
            }
        }
        Ok(lanes)
    }
    async fn dispatch(
        &self,
        cmd: Command<O>,
        click: Option<Arc<DispatchClick>>,
        process: Option<ProcessFingerprint>,
        window: Option<crate::lanes::WindowLease>,
    ) -> Result<Outcome, Refusal> {
        let d = &self.driver.services;
        let target = cmd.target.window();
        let name = cmd.name.as_str();
        let dispatch = crate::desktop_state::Dispatch::current().for_session_tool(
            name,
            cmd.target.delivery,
            self.id(),
        );
        if crate::lanes::is_physical_desktop_action(name) {
            dispatch.start_action(target)
        } else if name == "get_window_state" {
            dispatch.start_view(target)
        }
        let work = async {
            let result = match cmd.body {
                Body::Native(action) => {
                    let before = if name == "launch_app" {
                        let os = self.os.clone();
                        let resolver = d.running_pids.clone();
                        tokio::task::spawn_blocking(move || match resolver {
                            Some(f) => f(),
                            None => {
                                let pids: Vec<_> = os
                                    .applications()
                                    .into_iter()
                                    .map(|(a, _)| a)
                                    .filter(|a| a.running && a.pid > 0)
                                    .map(|a| i64::from(a.pid))
                                    .collect();
                                (!pids.is_empty()).then_some(pids)
                            }
                        })
                        .await
                        .ok()
                        .flatten()
                    } else {
                        None
                    };
                    let result =
                        crate::engine::execute(&self.os, Some(self), action, click, process)
                            .await?;
                    let launched = match &result {
                        Outcome::Launched(app) => app.pid,
                        _ => None,
                    };
                    if let (Some(before), Some(pid)) = (before, launched) {
                        if !before.contains(&i64::from(pid)) {
                            if let Some(p) = self
                                .os
                                .processes(pid.into())
                                .await
                                .filter(|p| p.start_time.is_some())
                            {
                                self.life
                                    .state
                                    .lock()
                                    .unwrap()
                                    .launched_apps
                                    .insert(Pid(pid), p);
                            }
                        }
                    }
                    return Ok(result);
                }
                Body::BrowserTabs(input) => input.run(self).await.map_err(ToolResult::from)?,
                Body::ActiveContext => {
                    let context = crate::active_context::context(
                        self.os.clone(),
                        self.policies().exclusions(),
                    )
                    .await
                    .map_err(ToolResult::from)?;
                    wire::ambient(context)
                }
                Body::ScreenLock(input) => {
                    let status = crate::active_context::watch(self, input)
                        .await
                        .map_err(ToolResult::from)?;
                    wire::ambient(status)
                }
                Body::Read(input) => {
                    crate::clipboard::read(d.clipboard.clone().unwrap(), input).await
                }
                Body::Write(input) => {
                    crate::clipboard::write(d.clipboard.clone().unwrap(), input).await
                }
                Body::Perceive(input, binding) => {
                    d.perception
                        .as_ref()
                        .unwrap()
                        .invoke(&self.snapshots.captures, binding, input)
                        .await
                }
                Body::Health(query) => {
                    let health = d
                        .health
                        .as_ref()
                        .ok_or_else(|| Refusal::Denied("health provider unavailable".into()))?;
                    return Ok(Outcome::Health(Box::new(health.report(query).await)));
                }
                Body::Config(read) => d.settings.as_ref().unwrap().invoke(
                    cmd.source.wire(),
                    read,
                    self.life.label.as_ref().map(|_| self.id()),
                ),
                Body::Start(request) => {
                    crate::recording::tools::start_owned(&d.recording, request, Some(self.id()))
                }
                Body::Stop => crate::recording::tools::stop_recording(&d.recording),
                Body::Recording => crate::recording::tools::get_recording_state(&d.recording),
                Body::Browser(c) => {
                    Box::pin(d.browser.as_ref().unwrap().run(c, &self.snapshots.captures)).await
                }
                Body::Steps(plan) => return Ok(Outcome::Batch(Box::pin(plan.run(self)).await)),
                Body::Host(call, _) => {
                    let result = d.host_call(name, call, cmd.source.wire(), click).await;
                    if matches!(name, "get_window_state" | "get_desktop_state")
                        && result.is_error != Some(true)
                    {
                        self.snapshots.frames.remember(
                            name,
                            cmd.source.wire(),
                            result.structured_content.as_ref(),
                        );
                    }
                    result
                }
            };
            Ok(Outcome::Reply(result))
        };
        let dispatch = dispatch.for_target(target).holding(window);
        dispatch.scope(work).await
    }
}
impl<A> Source<A> {
    fn wire(&self) -> &Value {
        match self {
            Self::Wire(args) => args,
            Self::Native(_) => {
                unreachable!("only wire commands dispatch config and host callbacks")
            }
        }
    }
}
fn locked_window_keyboard<O: Os, T>(input: &Input<O, T>) -> bool {
    !input.desktop
        && !input.call.desktop_scope
        && !input.call.desktop_frame
        && input.call.explicit_window_id
        && input.pid > 0
        && input.window_id.is_some_and(|window| window > 0)
        && input.point.is_none()
        && matches!(input.element, crate::element_token::ResolvedElement::None)
        && input.call.delivery.is_background()
}

impl<O: Os> Command<O> {
    /// The window this command acts on. A token names its element's window
    /// even when the call leaves `window_id` out.
    pub(crate) fn window(&self) -> Option<u64> {
        use NativeCommand as N;
        let decoded = match &self.body {
            Body::Native(N::Click(input)) => input.window_id,
            Body::Native(N::Hover(input)) => input.window_id,
            Body::Native(N::Drag(input)) => input.window_id,
            Body::Native(N::Scroll(input)) => input.window_id,
            Body::Native(N::Key(input)) => input.window_id,
            Body::Native(N::Text(input)) => input.window_id,
            Body::Native(N::Value(input)) => input.window_id,
            Body::Native(N::Menu(menu)) => Some(menu.window_id),
            _ => None,
        };
        decoded.or(self.target.window_id).filter(|&w| w > 0)
    }

    pub(crate) fn resolved_pid(&self) -> Option<u32> {
        use NativeCommand as N;
        let pid = match &self.body {
            Body::Native(N::Click(input)) => input.pid,
            Body::Native(N::Hover(input)) => input.pid,
            Body::Native(N::Drag(input)) => input.pid,
            Body::Native(N::Scroll(input)) => input.pid,
            Body::Native(N::Key(input)) => input.pid,
            Body::Native(N::Text(input)) => input.pid,
            Body::Native(N::Value(input)) => input.pid,
            _ => u32::try_from(self.target.pid?).ok()?,
        };
        (pid > 0).then_some(pid)
    }

    fn admits_locked_window_input(&self) -> bool {
        use crate::engine::NativeCommand as N;
        let keyboard = match &self.body {
            Body::Native(N::Key(input)) => input.action.locked && locked_window_keyboard(input),
            Body::Native(N::Text(input)) => input.action.locked && locked_window_keyboard(input),
            _ => false,
        };
        keyboard && self.target.scope == crate::screen_lock::LockScope::TargetBoundInput
    }

    fn window_input(&self) -> Option<crate::os::WindowInput> {
        use crate::{element_token::ResolvedElement, os::WindowInput};
        fn plain<O: Os, T>(input: &Input<O, T>) -> bool {
            !input.desktop
                && input.call.delivery.is_background()
                && input.point.is_none()
                && matches!(input.element, ResolvedElement::None)
        }
        let window_id = self.window()?;
        match &self.body {
            Body::Native(NativeCommand::Key(input))
                if plain(input) && input.action.modifiers.is_empty() =>
            {
                Some(WindowInput::Key { window_id })
            }
            Body::Native(NativeCommand::Text(input)) if plain(input) => {
                Some(WindowInput::Text { window_id })
            }
            _ => None,
        }
    }

    pub(crate) fn arguments(&self) -> Arguments<'_> {
        match (&self.source, &self.body) {
            (Source::Wire(args), _) => Arguments::Wire(args, self.target.delivery),
            (Source::Native(borrow), Body::Native(action)) => borrow(action),
            _ => unreachable!("direct requests always carry a native action"),
        }
    }
    pub(crate) fn existing_profile(&self) -> bool {
        match &self.body {
            Body::Browser(c) => c.existing_profile(),
            Body::Host(_, wire::HostBrowser::ExistingProfile) => true,
            _ => false,
        }
    }
    fn browser_tab(&self) -> Option<&crate::browser::TabTarget> {
        match &self.body {
            Body::Browser(c) => c.tab(),
            Body::Host(_, wire::HostBrowser::Tab(tab)) => Some(tab),
            _ => None,
        }
    }
}

/// A typed inventory query. The caller receives native application records.
pub struct ListApps;

fn native<B: crate::os::Os>(action: crate::engine::NativeCommand<B>) -> Command<B> {
    use crate::engine::NativeCommand as N;
    let (op, read_only, pid, prompts_os_permission) = match &action {
        N::Apps => (Operation::ListApps, true, None, false),
        N::Permissions(p) => (Operation::Permissions, true, None, p.prompt),
        N::Launch(..) => (Operation::Launch, false, None, false),
        N::Kill(pid) => (Operation::Kill, false, Some(i64::from(*pid)), false),
        _ => unreachable!("unsupported direct request"),
    };
    Command {
        name: op.name().into(),
        body: Body::Native(action),
        cursor: crate::cursor_events::Activity::ACTION,
        source: Source::Native(|action| match action {
            N::Apps => Arguments::Apps,
            N::Permissions(p) => Arguments::Permissions(*p),
            N::Launch(l, _) => Arguments::Launch(l),
            N::Kill(pid) => Arguments::Kill(*pid),
            _ => unreachable!("unsupported direct request"),
        }),
        target: Target {
            pid,
            ..Default::default()
        },
        prompts_os_permission,
        expected_ui_tree_revision: None,
        read_only,
        internal_view: false,
    }
}
impl<B: crate::os::Os> Request<B> for ListApps {
    type Output = crate::os::AppList;
    fn command(self) -> Command<B> {
        native(crate::engine::NativeCommand::Apps)
    }
    fn output(outcome: Outcome, _: &Session<B>) -> Result<Self::Output, Refusal> {
        let Outcome::Apps(apps) = outcome else {
            unreachable!("list_apps returned a different operation")
        };
        Ok(apps)
    }
}
impl<B: crate::os::Os> Request<B> for crate::os::PermissionRequest {
    type Output = PermissionReport;
    fn command(self) -> Command<B> {
        native(crate::engine::NativeCommand::Permissions(self))
    }
    fn output(outcome: Outcome, _: &Session<B>) -> Result<Self::Output, Refusal> {
        let Outcome::Permissions(report) = outcome else {
            unreachable!("check_permissions returned a different operation")
        };
        Ok(report)
    }
}
impl<B: crate::os::Os> Request<B> for crate::os::Launch {
    type Output = Launched;
    fn command(self) -> Command<B> {
        native(crate::engine::NativeCommand::Launch(self, None))
    }
    fn output(outcome: Outcome, _: &Session<B>) -> Result<Self::Output, Refusal> {
        let Outcome::Launched(app) = outcome else {
            unreachable!("launch_app returned a different operation")
        };
        Ok(app)
    }
}
pub struct KillApp(pub std::num::NonZeroU32);
impl<B: crate::os::Os> Request<B> for KillApp {
    type Output = Terminated;
    fn command(self) -> Command<B> {
        native(crate::engine::NativeCommand::Kill(self.0.get()))
    }
    fn output(outcome: Outcome, _: &Session<B>) -> Result<Self::Output, Refusal> {
        let Outcome::Terminated(_, status) = outcome else {
            unreachable!("kill_app returned a different operation")
        };
        Ok(status)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    #[derive(Default)]
    pub(crate) struct ApproveFirst(pub Mutex<Vec<AskRequest>>);
    #[async_trait::async_trait]
    impl PermissionUI for ApproveFirst {
        async fn show_prompt(&self, prompt: AskRequest) -> AskReply {
            let mut prompts = self.0.lock().unwrap();
            prompts.push(prompt);
            if prompts.len() == 1 {
                AskReply::AllowFor { ttl_ms: 60_000 }
            } else {
                AskReply::Deny
            }
        }
    }

    use super::*;
    use serde_json::json;
    use std::sync::atomic::Ordering;
    type Fake = crate::engine::observe::window::tests::Fake<'l'>;
    #[tokio::test]
    async fn session_cleanup_drains_every_held_button_once_after_the_last_call() {
        use crate::engine::act::tests::{button, steps, with_tools};
        let desk = Fake::default();
        let session = with_tools(&desk, &[Operation::Click]).session(crate::Policy::allow_all());
        for name in ["left", "middle", "right"] {
            assert!(button(&session, 2, name, "down").await)
        }
        let (entered, ready) = tokio::sync::oneshot::channel();
        let pending = session.clone();
        let call = tokio::spawn(async move {
            let _guard = pending.admit(&pending.policies()).unwrap();
            entered.send(()).unwrap();
            std::future::pending::<()>().await;
        });
        ready.await.unwrap();
        session.end();
        assert_eq!(steps(&desk), ["down left", "down middle", "down right"]);
        assert!(!session.life.finished());
        call.abort();
        assert!(call.await.unwrap_err().is_cancelled());
        assert!(session.life.finished());
        session.end();
        drop(session);
        assert_eq!(steps(&desk), ["up left", "up middle", "up right"]);
    }
    fn command(name: &str, args: Value) -> Command<Fake> {
        let op = if name == "launch_app" {
            Operation::Launch
        } else {
            Operation::Kill
        };
        decoded(&Fake::default(), op, args)
    }
    fn decoded<O: Os>(os: &O, op: Operation, mut args: Value) -> Command<O> {
        let name = op.name();
        wire::normalize_argument_aliases(name, &mut args).unwrap();
        let mut call = Call::parse(&args);
        if matches!(op, Operation::TypeText | Operation::PressKey)
            && args.get("locked_input") == Some(&Value::Bool(true))
        {
            call.explicit_window_id = args
                .get("window_id")
                .and_then(Value::as_u64)
                .is_some_and(|window| window > 0);
        }
        let action = wire::decode(os, op, args.clone(), call, &Default::default())
            .unwrap_or_else(|error| panic!("{name} {args}: {error:?}"));
        Command {
            name: name.into(),
            target: Target::from_args(&args),
            cursor: crate::cursor_events::Activity::decode(name, &args),
            source: Source::Wire(args),
            prompts_os_permission: false,
            expected_ui_tree_revision: None,
            body: Body::Native(action),
            read_only: false,
            internal_view: false,
        }
    }
    type Native = crate::engine::observe::window::tests::Fake<'m'>;

    #[test]
    fn only_input_that_can_dismiss_a_prompt_passes_its_guard() {
        use crate::security_prompt::PromptInput::{Allow, Decline, Refuse};
        for (op, more, expected) in [
            (
                Operation::PressKey,
                serde_json::json!({"key": "escape"}),
                Allow,
            ),
            (
                Operation::PressKey,
                serde_json::json!({"key": "return"}),
                Refuse,
            ),
            (
                Operation::PressKey,
                serde_json::json!({"key": "escape", "modifiers": ["cmd"]}),
                Refuse,
            ),
            // The key would follow a click at the point.
            (
                Operation::PressKey,
                serde_json::json!({"key": "escape", "x": 5, "y": 5}),
                Refuse,
            ),
            (
                Operation::Click,
                serde_json::json!({"x": 5, "y": 5}),
                Decline,
            ),
            (
                Operation::Click,
                serde_json::json!({"x": 5, "y": 5, "button": "right"}),
                Refuse,
            ),
            (
                Operation::Click,
                serde_json::json!({"x": 5, "y": 5, "count": 2}),
                Refuse,
            ),
            (
                Operation::TypeText,
                serde_json::json!({"text": "\u{1b}"}),
                Refuse,
            ),
        ] {
            let mut args = serde_json::json!({"pid": 42, "window_id": 7});
            args.as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            let decided = decoded(&Fake::default(), op, args).body.prompt();
            assert_eq!(decided, expected, "{} {more}", op.name());
        }
    }

    #[tokio::test]
    async fn direct_requests_use_their_typed_target_and_permission_fields() {
        let ui = Arc::new(ApproveFirst::default());
        let mut driver = Driver::new(Native::default(), Policy::allow_all());
        driver.services.ui = Some(ui.clone());
        let session = Arc::new(driver).session(Policy::parse(r#"{"rules":[{"tool":"check_permissions","decision":"ask","constraints":{"probe_direct_capture":{"allowed":[false]}}}]}"#).unwrap());
        let kill = KillApp(std::num::NonZeroU32::new(std::process::id()).unwrap());
        assert!(
            matches!(session.run(kill).await, Err(Refusal::Denied(reason))
            if reason.contains("authorization process"))
        );
        let permissions = crate::os::PermissionRequest {
            prompt: true,
            probe_capture: false,
        };
        let cmd = Request::<Native>::command(permissions);
        assert!(cmd.prompts_os_permission);
        assert!(matches!(cmd.arguments(), Arguments::Permissions(p) if p == permissions));
        session
            .authorize(
                &mut Request::<Native>::command(permissions),
                &session.policies(),
            )
            .await
            .unwrap();
        assert_eq!(ui.0.lock().unwrap()[0].tool, "check_permissions");
        assert!(matches!(
            session
                .run(crate::os::PermissionRequest {
                    probe_capture: true,
                    ..permissions
                })
                .await,
            Err(Refusal::Denied(_))
        ));
    }

    #[tokio::test]
    async fn direct_launch_matches_typed_arguments_without_a_wire_payload() {
        let ui = Arc::new(ApproveFirst::default());
        let mut driver = Driver::new(Native::default(), Policy::allow_all());
        driver.services.ui = Some(ui.clone());
        let policy = Policy::parse(r#"{"rules":[{"tool":"launch_app","decision":"ask","constraints":{"bundle_id":{"allowed":["example.editor"]},"additional_arguments":{"allowed":[[]]}}}]}"#).unwrap();
        let session = Arc::new(driver).session(policy);
        let launch = |minimized| crate::os::Launch {
            bundle_id: Some("example.editor".into()),
            launch_path: None,
            path: None,
            name: None,
            aumid: None,
            urls: vec![],
            additional_arguments: vec![],
            start_minimized: minimized,
            creates_new_instance: false,
            webkit_inspector_port: None,
        };
        for _ in 0..2 {
            let mut identical = Request::<Native>::command(launch(false));
            assert!(matches!(identical.arguments(), Arguments::Launch(_)));
            session
                .authorize(&mut identical, &session.policies())
                .await
                .unwrap();
        }
        assert_eq!(ui.0.lock().unwrap().len(), 1);
        assert!(session.run(launch(true)).await.is_err());
        assert_eq!(ui.0.lock().unwrap().len(), 2);
        let mut different = launch(false);
        different.additional_arguments.push("--example".into());
        assert!(matches!(
            session.run(different).await,
            Err(Refusal::Denied(_))
        ));
    }

    #[tokio::test]
    async fn approval_matches_only_the_request_and_generation() {
        let mut driver = Driver::new(Fake::default(), Policy::allow_all());
        let ui = Arc::new(ApproveFirst::default());
        driver.services.ui = Some(ui.clone());
        let driver = Arc::new(driver);
        let ask = Policy::new(vec![policy::Rule::new("launch_app", Decision::Ask)]);
        let a = driver.session(ask.clone());
        let b = driver.session(ask.clone());
        let request = || command("launch_app", json!({"name":"editor"}));
        a.run(request()).await.unwrap();
        a.run(request()).await.unwrap();
        assert_eq!(ui.0.lock().unwrap().len(), 1);
        assert!(b.run(request()).await.is_err());
        assert!(a
            .run(command("launch_app", json!({"name":"other"})))
            .await
            .is_err());
        a.set_policy(ask);
        assert_eq!(a.life.client.grant_count(), 0);
        assert!(a.run(request()).await.is_err());
        assert_eq!(ui.0.lock().unwrap().len(), 4);
        a.end();
        assert!(matches!(a.run(request()).await, Err(Refusal::SessionEnded)));
    }
    #[tokio::test]
    async fn a_background_drag_can_retry_in_front_only_with_foreground_allow() {
        let driver = Arc::new(Driver::new(Fake::default(), Policy::allow_all()));
        for decision in ["ask", "deny", "allow"] {
            let session = driver.session(
                Policy::parse(
                    &json!({"rules":[
                        {"tool":"drag","decision":decision,"delivery":"foreground"},
                        {"tool":"drag","decision":"allow"}
                    ]})
                    .to_string(),
                )
                .unwrap(),
            );
            let mut call = decoded(
                &session.os,
                Operation::Drag,
                json!({"pid":4,"window_id":9,"path":[[0,0],[4,5]]}),
            );
            session
                .authorize(&mut call, &session.policies())
                .await
                .unwrap();
            let Body::Native(NativeCommand::Drag(input)) = call.body else {
                unreachable!()
            };
            assert_eq!(input.call.delivery.allows_escalation(), decision == "allow");
        }
    }
    #[tokio::test]
    async fn a_reused_pid_cannot_accept_or_retain_an_answer_for_its_predecessor() {
        struct Restart {
            os: Fake,
        }
        #[async_trait::async_trait]
        impl PermissionUI for Restart {
            async fn show_prompt(&self, prompt: AskRequest) -> AskReply {
                assert_eq!(prompt.target, "pid 4, window 9");
                self.os.0.generation.fetch_add(1, Ordering::Release);
                AskReply::AllowFor { ttl_ms: 60_000 }
            }
        }
        let mut driver = Driver::new(Fake::default(), Policy::allow_all());
        driver.services.ui = Some(Arc::new(Restart {
            os: driver.os.clone(),
        }));
        let session = Arc::new(driver).session(Policy::new(vec![policy::Rule::new(
            "get_window_state",
            Decision::Ask,
        )]));
        let mut call = decoded(
            &session.os,
            Operation::Window,
            json!({"pid":4,"window_id":9}),
        );
        let refusal = session
            .authorize(&mut call, &session.policies())
            .await
            .unwrap_err();
        assert!(matches!(refusal,Refusal::Denied(s) if s.contains("get_window_state")));
        assert_eq!(session.life.client.grant_count(), 0);
    }
    #[tokio::test]
    async fn process_reuse_revokes_launch_authority() {
        let mut driver = Driver::new(Fake::default(), crate::Policy::allow_all());
        driver.services.running_pids = Some(Arc::new(|| Some(vec![])));
        let driver = Arc::new(driver);
        let session = driver.session(crate::Policy::allow_all());
        session
            .run(command("launch_app", json!({"name":"editor"})))
            .await
            .unwrap();
        let kill = || command("kill_app", json!({"pid":42}));
        assert!(session
            .authorize(&mut kill(), &session.policies())
            .await
            .is_ok());
        let other = driver.session(Policy::allow_all());
        assert!(other
            .authorize(&mut kill(), &other.policies())
            .await
            .is_err());
        driver.os.0.generation.fetch_add(1, Ordering::Release);
        assert!(session
            .authorize(&mut kill(), &session.policies())
            .await
            .is_err());
    }
    /// The fake desktop panics on an inventory read, so this also covers that
    /// an installed resolver replaces it.
    #[tokio::test]
    async fn launch_ownership_follows_the_running_pids_resolver() {
        let running = Arc::new(Mutex::new(Some(vec![42])));
        let mut driver = Driver::new(Fake::default(), crate::Policy::allow_all());
        let resolved = running.clone();
        driver.services.running_pids = Some(Arc::new(move || resolved.lock().unwrap().clone()));
        let session = Arc::new(driver).session(crate::Policy::allow_all());
        let launch = || command("launch_app", json!({"name":"editor"}));
        let kill = || command("kill_app", json!({"pid":42}));

        // An app that already ran, as when it is reused, is not the driver's.
        session.run(launch()).await.unwrap();
        assert!(session
            .authorize(&mut kill(), &session.policies())
            .await
            .is_err());
        // Nor is one when the resolver has no answer.
        *running.lock().unwrap() = None;
        session.run(launch()).await.unwrap();
        assert!(session
            .authorize(&mut kill(), &session.policies())
            .await
            .is_err());
        // A new process is, and stays so when it is launched again.
        *running.lock().unwrap() = Some(vec![7]);
        session.run(launch()).await.unwrap();
        assert!(session
            .authorize(&mut kill(), &session.policies())
            .await
            .is_ok());
        *running.lock().unwrap() = Some(vec![7, 42]);
        session.run(launch()).await.unwrap();
        assert!(session
            .authorize(&mut kill(), &session.policies())
            .await
            .is_ok());
    }
    #[test]
    fn input_stays_cancelled_after_the_last_worker_drains() {
        let driver = Arc::new(Driver::new(Fake::default(), crate::Policy::allow_all()));
        let session = driver.session(crate::Policy::allow_all());
        let id = session.id();
        let call = session.admit(&session.policies()).unwrap();
        let worker = session::retain_worker(id, id).unwrap();
        drop(call);
        assert!(!session::is_session_ending(id));
        session.end();
        assert!(session::is_session_ending(id));
        assert!(!session::is_session_ended(id));
        drop(worker);
        assert!(session::is_session_ending(id));
        assert!(session::is_session_ended(id));
    }
    #[tokio::test]
    async fn end_waits_for_last_call_then_retires_only_its_snapshots() {
        let driver = Arc::new(Driver::new(Fake::default(), crate::Policy::allow_all()));
        let first = driver.session(crate::Policy::allow_all());
        let second = driver.session(crate::Policy::allow_all());
        let token =
            first
                .snapshots
                .rows
                .publish(1, 2, crate::snapshot_test_support::Payload(vec![]));
        let other =
            second
                .snapshots
                .rows
                .publish(1, 2, crate::snapshot_test_support::Payload(vec![]));
        assert_ne!(token, other);
        use crate::{observations::ReadLog, window_state_view::ViewKey};
        let view = ViewKey {
            query: None,
            max_elements: 16,
            max_depth: None,
        };
        let a = first.snapshots.rows.revise((1, 2), &view, "first");
        let b = second.snapshots.rows.revise((1, 2), &view, "second");
        assert!(b > a);
        assert_eq!(first.snapshots.rows.revision((1, 2)), Some(a));
        assert!(second
            .snapshots
            .rows
            .window_for_snapshot(1, token)
            .is_none());
        let guard = first.admit(&first.policies()).unwrap();
        first.end();
        assert!(first.life.closed() && !first.life.finished());
        assert!(first.admit(&first.policies()).is_err());
        assert_eq!(first.snapshots.rows.window_for_snapshot(1, token), Some(2));
        drop(guard);
        assert!(first.life.finished());
        assert!(first.snapshots.rows.window_for_snapshot(1, token).is_none());
        assert_eq!(second.snapshots.rows.window_for_snapshot(1, other), Some(2));
    }

    #[test]
    fn window_input_selects_only_plain_background_window_actions() {
        use crate::os::WindowInput;
        let os = Fake::default();
        let token = os
            .snapshots()
            .publish(7, 9, crate::snapshot_test_support::Payload(vec![1]));
        let element_token = crate::element_token::token_for(token, 0);
        let input = |op, args| decoded(&os, op, args).window_input();

        assert_eq!(
            input(
                Operation::Click,
                json!({"pid": 7, "window_id": 9, "x": 10, "y": 20})
            ),
            None
        );
        assert_eq!(
            input(
                Operation::Click,
                json!({"pid": 7, "window_id": 9, "x": 10, "y": 20, "modifier": ["ctrl"]})
            ),
            None
        );
        assert_eq!(
            input(
                Operation::Click,
                json!({"pid": 7, "window_id": 9, "x": 10, "y": 20, "hold": "down"})
            ),
            None
        );
        assert_eq!(
            input(
                Operation::Click,
                json!({"pid": 7, "window_id": 9, "element_token": element_token})
            ),
            None
        );
        assert_eq!(
            input(
                Operation::Click,
                json!({"pid": 7, "window_id": 9, "x": 10, "y": 20, "delivery_mode": "foreground"})
            ),
            None
        );
        assert_eq!(
            input(
                Operation::PressKey,
                json!({"pid": 7, "window_id": 9, "key": "return"})
            ),
            Some(WindowInput::Key { window_id: 9 })
        );
        assert_eq!(
            input(
                Operation::PressKey,
                json!({"pid": 7, "window_id": 9, "key": "ctrl+s"})
            ),
            None
        );
        assert_eq!(
            input(
                Operation::PressKey,
                json!({"pid": 7, "window_id": 9, "key": "s", "modifiers": ["ctrl"]})
            ),
            None
        );
        assert_eq!(
            input(
                Operation::PressKey,
                json!({"pid": 7, "window_id": 9, "key": "return", "x": 10, "y": 20})
            ),
            None
        );
        assert_eq!(
            input(
                Operation::TypeText,
                json!({"pid": 7, "window_id": 9, "text": "hello"})
            ),
            Some(WindowInput::Text { window_id: 9 })
        );
        assert_eq!(
            input(
                Operation::TypeText,
                json!({"pid": 7, "window_id": 9, "text": "hello", "x": 10, "y": 20})
            ),
            None
        );
    }

    #[tokio::test]
    async fn locked_window_input_reaches_the_macos_adapter_gate() {
        const PID: u32 = 8_675_433;
        const WINDOW: u64 = 8_675_433;

        fn driver_with_lock<O: Os>(os: O, state: crate::screen_lock::LockState) -> Arc<Driver<O>> {
            let mut driver = Driver::new(os, crate::Policy::allow_all());
            driver.services.lock_probe =
                Some(Arc::new(move |scope: &crate::screen_lock::LockScope| {
                    crate::screen_lock::admit(*scope, &state, None)
                        .map_err(crate::os::Refusal::from)
                }));
            Arc::new(driver)
        }
        fn refusal_code(result: &Result<Outcome, Refusal>) -> Option<&str> {
            match result {
                Err(Refusal::Failed(result)) => result
                    .structured_content
                    .as_ref()
                    .and_then(|fields| fields["code"].as_str()),
                _ => None,
            }
        }

        let locked = crate::screen_lock::LockState::Locked("fixture locked".into());
        type Mac = crate::engine::observe::window::tests::Fake<'m'>;
        let session =
            driver_with_lock(Mac::default(), locked.clone()).session(crate::Policy::allow_all());
        let text = session
            .run(decoded(
                &session.os,
                Operation::TypeText,
                json!({"pid": PID, "window_id": WINDOW, "text": "hello", "locked_input": true}),
            ))
            .await;
        assert!(text.is_ok(), "expected text dispatch, got {:?}", text.err());
        let key = session
            .run(decoded(
                &session.os,
                Operation::PressKey,
                json!({"pid": PID, "window_id": WINDOW, "key": "return", "locked_input": true}),
            ))
            .await;
        assert!(key.is_ok(), "expected key dispatch, got {:?}", key.err());

        let token = crate::element_token::token_for(
            session.snapshots.rows.publish(
                PID as i32,
                WINDOW,
                crate::snapshot_test_support::Payload(vec![1]),
            ),
            0,
        );
        assert!(!decoded(
            &session.os,
            Operation::TypeText,
            json!({"pid": PID, "text": "hello", "locked_input": true}),
        )
        .admits_locked_window_input());
        for (op, args) in [
            (
                Operation::TypeText,
                json!({"pid": PID, "window_id": WINDOW, "text": "hello"}),
            ),
            (
                Operation::TypeText,
                json!({"pid": PID, "window_id": WINDOW, "text": "hello", "locked_input": true, "x": 10, "y": 20}),
            ),
            (
                Operation::TypeText,
                json!({"pid": PID, "window_id": WINDOW, "text": "hello", "locked_input": true, "delivery_mode": "foreground"}),
            ),
            (
                Operation::TypeText,
                json!({"pid": PID, "window_id": WINDOW, "scope": "desktop", "text": "hello", "locked_input": true}),
            ),
            (
                Operation::TypeText,
                json!({"pid": PID, "window_id": WINDOW, "coordinate_frame": "desktop", "text": "hello", "locked_input": true}),
            ),
            (
                Operation::TypeText,
                json!({"pid": PID, "element_token": token, "text": "hello", "locked_input": true}),
            ),
            (
                Operation::PressKey,
                json!({"pid": PID, "window_id": WINDOW, "key": "return", "locked_input": true, "x": 10, "y": 20}),
            ),
        ] {
            let result = session.run(decoded(&session.os, op, args.clone())).await;
            assert_eq!(
                refusal_code(&result),
                Some("screen_locked"),
                "{} {args}",
                op.name()
            );
        }

        let unknown = crate::screen_lock::LockState::Unknown("probe stalled".into());
        let unknown_session =
            driver_with_lock(Mac::default(), unknown).session(crate::Policy::allow_all());
        for (op, args) in [
            (
                Operation::TypeText,
                json!({"pid": PID, "window_id": WINDOW, "text": "hello", "locked_input": true}),
            ),
            (
                Operation::PressKey,
                json!({"pid": PID, "window_id": WINDOW, "key": "return", "locked_input": true}),
            ),
        ] {
            let result = unknown_session
                .run(decoded(&unknown_session.os, op, args.clone()))
                .await;
            assert_eq!(
                refusal_code(&result),
                Some("foreground_unavailable"),
                "{} {args}",
                op.name()
            );
        }

        type Linux = crate::engine::observe::window::tests::Fake<'l'>;
        let linux =
            driver_with_lock(Linux::default(), locked.clone()).session(crate::Policy::allow_all());
        let refused = linux
            .run(decoded(
                &linux.os,
                Operation::TypeText,
                json!({"pid": PID, "window_id": WINDOW, "text": "hello", "locked_input": true}),
            ))
            .await;
        assert_eq!(refusal_code(&refused), Some("screen_locked"));

        type Windows = crate::engine::observe::window::tests::Fake<'w'>;
        let windows =
            driver_with_lock(Windows::default(), locked).session(crate::Policy::allow_all());
        let refused = windows
            .run(decoded(
                &windows.os,
                Operation::TypeText,
                json!({"pid": PID, "window_id": WINDOW, "text": "hello", "locked_input": true}),
            ))
            .await;
        assert_eq!(refusal_code(&refused), Some("screen_locked"));
    }

    #[tokio::test]
    async fn wire_locked_window_input_requires_explicit_window_and_preserves_unknown_lock() {
        const PID: u32 = 8_675_434;
        const WINDOW: u64 = 8_675_434;

        type MacWithTargets = crate::engine::observe::window::tests::Fake<'M'>;

        fn wire_with_lock(state: crate::screen_lock::LockState) -> crate::wire::Wire {
            let mut wire = crate::wire::Wire::build(MacWithTargets::default());
            wire.register_session_tools();
            for op in [Operation::TypeText, Operation::PressKey] {
                wire.operations.insert(op.name().into(), op);
                wire.describe(op.definition(cua_driver_contract::Platform::Macos));
            }
            wire.lock_probe = Some(Arc::new(move |scope: &crate::screen_lock::LockScope| {
                crate::screen_lock::admit(*scope, &state, None).map_err(crate::os::Refusal::from)
            }));
            wire
        }

        let wire = wire_with_lock(crate::screen_lock::LockState::Locked(
            "fixture locked".into(),
        ));
        for (tool, args) in [
            (
                "type_text",
                json!({"pid": PID, "window_id": WINDOW, "text": "hello", "locked_input": true}),
            ),
            (
                "press_key",
                json!({"pid": PID, "window_id": WINDOW, "key": "return", "locked_input": true}),
            ),
            (
                "type_text",
                json!({
                    "target": {"kind": "window", "pid": PID, "window_id": WINDOW},
                    "text": "hello",
                    "locked_input": true,
                }),
            ),
            (
                "run_steps",
                json!({
                    "pid": PID,
                    "window_id": WINDOW,
                    "steps": [
                        {"tool": "type_text", "args": {"text": "hello", "locked_input": true}},
                        {"tool": "press_key", "args": {"key": "return", "locked_input": true}},
                    ],
                }),
            ),
        ] {
            let reply = wire.invoke(tool, args.clone()).await;
            assert_ne!(reply.is_error, Some(true), "{tool} {args}: {reply:?}");
        }

        // PID-only calls must stay refused even when TARGETS resolves the sole window.
        for (tool, args) in [
            (
                "type_text",
                json!({"pid": PID, "text": "hello", "locked_input": true}),
            ),
            (
                "press_key",
                json!({"pid": PID, "key": "return", "locked_input": true}),
            ),
        ] {
            let reply = wire.invoke(tool, args.clone()).await;
            assert_eq!(reply.is_error, Some(true), "{tool} {args}: {reply:?}");
            assert_eq!(
                reply
                    .structured_content
                    .as_ref()
                    .and_then(|v| v["code"].as_str()),
                Some("screen_locked"),
                "{tool} {args}: {reply:?}"
            );
        }
        for step in [
            json!({"tool": "type_text", "args": {"text": "hello", "locked_input": true}}),
            json!({"tool": "press_key", "args": {"key": "return", "locked_input": true}}),
        ] {
            let reply = wire
                .invoke("run_steps", json!({"pid": PID, "steps": [step.clone()]}))
                .await;
            assert_eq!(reply.is_error, Some(true), "run_steps {step}: {reply:?}");
            let structured = reply.structured_content.as_ref().unwrap();
            assert_eq!(
                structured["steps"][0]["code"].as_str(),
                Some("screen_locked"),
                "run_steps {step}: {reply:?}"
            );
        }

        let unknown_wire = wire_with_lock(crate::screen_lock::LockState::Unknown(
            "probe stalled".into(),
        ));
        for (tool, args) in [
            (
                "type_text",
                json!({"pid": PID, "window_id": WINDOW, "text": "hello", "locked_input": true}),
            ),
            (
                "press_key",
                json!({"pid": PID, "window_id": WINDOW, "key": "return", "locked_input": true}),
            ),
        ] {
            let reply = unknown_wire.invoke(tool, args.clone()).await;
            assert_eq!(reply.is_error, Some(true), "{tool} {args}: {reply:?}");
            assert_eq!(
                reply
                    .structured_content
                    .as_ref()
                    .and_then(|v| v["code"].as_str()),
                Some("foreground_unavailable"),
                "{tool} {args}: {reply:?}"
            );
        }
    }

    #[tokio::test]
    async fn run_steps_token_inherited_window_stays_refused_after_lock_transition() {
        use std::sync::atomic::AtomicBool;
        const PID: u32 = 8_675_435;
        const WINDOW: u64 = 8_675_434;

        type MacWithTargets = crate::engine::observe::window::tests::Fake<'M'>;

        let make_wire = || {
            let locked = Arc::new(AtomicBool::new(false));
            let lock_flag = Arc::clone(&locked);
            let mut wire = crate::wire::Wire::build(MacWithTargets::default());
            wire.register_session_tools();
            for op in [
                Operation::Window,
                Operation::Click,
                Operation::TypeText,
                Operation::PressKey,
            ] {
                wire.operations.insert(op.name().into(), op);
                wire.describe(op.definition(cua_driver_contract::Platform::Macos));
            }
            wire.lock_probe = Some(Arc::new(move |scope: &crate::screen_lock::LockScope| {
                let state = if lock_flag.load(Ordering::Acquire) {
                    crate::screen_lock::LockState::Locked("locked mid-batch".into())
                } else {
                    crate::screen_lock::LockState::Unlocked
                };
                // First target-bound action (step 1 click) runs unlocked; the
                // screen locks immediately before step 2's admission probe.
                if *scope == crate::screen_lock::LockScope::TargetBoundInput
                    && !lock_flag.load(Ordering::Acquire)
                {
                    lock_flag.store(true, Ordering::Release);
                }
                crate::screen_lock::admit(*scope, &state, None).map_err(crate::os::Refusal::from)
            }));
            (wire, locked)
        };

        for step in [
            json!({"tool": "type_text", "args": {"text": "hello", "locked_input": true}}),
            json!({"tool": "press_key", "args": {"key": "return", "locked_input": true}}),
        ] {
            // PID-only batch: step 1 resolves window via element_token while
            // unlocked, then lock engages before step 2. Step 2 must not treat
            // the token-inherited window_id as explicit.
            let (wire, locked) = make_wire();
            let read = wire
                .invoke("get_window_state", json!({"pid": PID, "window_id": WINDOW}))
                .await;
            assert_ne!(read.is_error, Some(true), "{read:?}");
            let sid = read.structured_content.as_ref().unwrap()["snapshot_id"]
                .as_str()
                .unwrap();
            let token = format!("{sid}:0");
            locked.store(false, Ordering::Release);
            let reply = wire
                .invoke(
                    "run_steps",
                    json!({
                        "pid": PID,
                        "steps": [
                            {"tool": "click", "args": {"element_token": token}},
                            step.clone(),
                        ],
                    }),
                )
                .await;
            assert_eq!(reply.is_error, Some(true), "pid-only {step}: {reply:?}");
            let structured = reply.structured_content.as_ref().unwrap();
            assert_eq!(structured["steps"][0]["ok"], json!(true));
            assert_eq!(
                structured["steps"][1]["code"].as_str(),
                Some("screen_locked"),
                "pid-only {step}: {reply:?}"
            );

            // Explicit batch window_id still qualifies after the same transition.
            let (wire, locked) = make_wire();
            let read = wire
                .invoke("get_window_state", json!({"pid": PID, "window_id": WINDOW}))
                .await;
            assert_ne!(read.is_error, Some(true), "{read:?}");
            let sid = read.structured_content.as_ref().unwrap()["snapshot_id"]
                .as_str()
                .unwrap();
            let token = format!("{sid}:0");
            locked.store(false, Ordering::Release);
            let reply = wire
                .invoke(
                    "run_steps",
                    json!({
                        "pid": PID,
                        "window_id": WINDOW,
                        "steps": [
                            {"tool": "click", "args": {"element_token": token}},
                            step.clone(),
                        ],
                    }),
                )
                .await;
            assert_ne!(reply.is_error, Some(true), "explicit {step}: {reply:?}");
        }
    }

    #[tokio::test]
    async fn text_claims_the_whole_process_without_window_turns() {
        type Linux = crate::engine::observe::window::tests::Fake<'l'>;
        let driver = Arc::new(Driver::new(Linux::default(), crate::Policy::allow_all()));
        let session = driver.session(crate::Policy::allow_all());
        let typing = |window: u64| {
            let args = json!({"pid": 8_675_432, "window_id": window, "text": "hello"});
            decoded(&session.os, Operation::TypeText, args)
        };
        let _first = session.lanes(&typing(1)).await.unwrap();
        let mut second = std::pin::pin!(async { session.lanes(&typing(2)).await.map(drop) });
        assert!(matches!(
            futures_util::poll!(second.as_mut()),
            std::task::Poll::Ready(Err(_))
        ));
    }

    #[tokio::test]
    async fn only_plain_background_keyboard_input_leaves_the_desktop_lane() {
        use crate::lanes::{InputAdmission, Lane};
        // Lanes are process-wide, so this test has windows of its own.
        const WINDOW: u64 = 8_675_431;
        type Windows = crate::engine::observe::window::tests::Fake<'w'>;
        let driver = Arc::new(Driver::new(Windows::default(), crate::Policy::allow_all()));
        let session = driver.session(crate::Policy::allow_all());
        let snapshot = session.snapshots.rows.publish(
            7,
            WINDOW,
            crate::snapshot_test_support::Payload(vec![1]),
        );
        let token = json!({"element_token": crate::element_token::token_for(snapshot, 0)});
        let background = [
            (Operation::TypeText, json!({"text": "hello"})),
            (Operation::PressKey, json!({"key": "return"})),
        ];
        let desktop = [
            (Operation::Click, json!({"x": 10, "y": 20})),
            (Operation::PressKey, json!({"key": "ctrl+s"})),
            (
                Operation::PressKey,
                json!({"key": "s", "modifiers": ["ctrl"]}),
            ),
            (
                Operation::PressKey,
                json!({"key": "return", "x": 10, "y": 20}),
            ),
            (
                Operation::PressKey,
                json!({"key": "return", "delivery_mode": "foreground"}),
            ),
            (Operation::TypeText, json!({"text": "a", "x": 10, "y": 20})),
            (
                Operation::TypeText,
                json!({"text": "a", "delivery_mode": "foreground"}),
            ),
            (Operation::Menu, json!({"path": ["File", "Save"]})),
            (Operation::Activate, json!({})),
            (
                Operation::SetFrame,
                json!({"x": 0, "y": 0, "width": 9, "height": 9}),
            ),
        ];
        let with = |mut args: Value, more: &Value| {
            let more = more.as_object().unwrap().clone();
            args.as_object_mut().unwrap().extend(more);
            args
        };
        let in_window = json!({"pid": 7, "window_id": WINDOW});
        let on_element = with(json!({"pid": 7}), &token);
        let mut cases = Vec::new();
        for (op, args) in background {
            cases.push((op, with(args.clone(), &in_window), false));
            // The call names no window: the token does.
            cases.push((op, with(args, &on_element), true));
        }
        for (op, args) in desktop {
            cases.push((op, with(args, &in_window), true));
        }
        for (op, args) in [
            (Operation::Click, json!({})),
            (Operation::SetValue, json!({"value": "a"})),
        ] {
            cases.push((op, with(args, &on_element), true));
        }
        for (op, args, takes_desktop) in cases {
            let shown = format!("{} {args}", op.name());
            let command = decoded(&session.os, op, args);
            let lanes = session.lanes(&command).await.unwrap();
            assert_eq!(lanes.desktop.is_some(), takes_desktop, "{shown}");
            let mut next = InputAdmission::default();
            let mut turn = std::pin::pin!(next.admit(Lane::Window(WINDOW)));
            assert!(futures_util::poll!(turn.as_mut()).is_pending(), "{shown}");
            drop(lanes);
            turn.await.unwrap();
        }

        let typing = decoded(
            &session.os,
            Operation::TypeText,
            with(json!({"text": "hello"}), &in_window),
        );
        let typist = session.lanes(&typing).await.unwrap();
        let enter = json!({"key": "return", "scope": "desktop"});
        let enter = decoded(&session.os, Operation::PressKey, enter);
        let mut waiting = std::pin::pin!(session.lanes(&enter));
        assert!(futures_util::poll!(waiting.as_mut()).is_pending());
        drop(typist);
        let _enter = waiting.await.unwrap();
        let mut next = std::pin::pin!(session.lanes(&typing));
        assert!(futures_util::poll!(next.as_mut()).is_pending());
    }
}
