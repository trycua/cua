// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Immutable driver services and one revocable, independently drained session.
mod permissions;
pub(crate) use permissions::{Access, LivePolicy};

use crate::{
    action_record::RequestedDelivery,
    browser::ProcessFingerprint,
    capture_runtime::CaptureService,
    command::{Call, Target},
    observations::{Observations, SnapshotPayload},
    os::{CursorAnswer, DeliveryOutcome, Did, Launched, PermissionReport, Pid, Place, Terminated},
    protocol::ToolResult,
    recording::{DispatchClick, StopBy},
    restrictions::{Arguments, Decision, Evidence, PermissionMode, Restrictions},
    security_prompt::PromptInput,
    session::{self, SessionEndReason},
    wire::{self, protected_refusal, ConsentRequest, Operation, Services},
};
use crate::{
    engine::NativeCommand,
    os::{Button, Click, Hold, Input, Os, Sent},
};
use serde_json::Value;
use std::{
    sync::{atomic::AtomicU64, Arc, Mutex},
    time::{Duration, Instant},
};

pub struct Driver<O: Os> {
    pub(crate) os: O,
    pub(crate) services: Services,
    pub(crate) managed_floor: Restrictions,
    pub(crate) user_floor: Arc<crate::restrictions::UserFloor>,
    ui_tree_revision: Arc<AtomicU64>,
    buttons: [Arc<tokio::sync::Mutex<()>>; 3],
}
pub struct SnapshotRing<S: SnapshotPayload> {
    pub rows: Arc<Observations<S>>,
    pub captures: Arc<CaptureService>,
    pub(crate) frames: crate::coordinate_space::Frames,
}
impl<O: Os> Driver<O> {
    pub fn new(os: O, restrictions: Restrictions) -> Self {
        Self {
            os,
            managed_floor: restrictions,
            user_floor: Default::default(),
            services: Services::new(),
            ui_tree_revision: Arc::default(),
            buttons: Default::default(),
        }
    }
    pub fn session(self: &Arc<Self>, restrictions: Restrictions) -> Arc<Session<O>> {
        let id = format!(
            "__cua_runtime_{}:{}",
            self.services.instance,
            uuid::Uuid::new_v4()
        );
        let session = self.open(
            Life::new(id.clone(), id, None, None, None),
            Restrictions::default(),
            PermissionMode::Standard,
            Arc::new(LivePolicy::new(restrictions, None)),
        );
        session::track(&(session.clone() as Arc<dyn crate::wire::Bound>));
        session
    }
    pub(crate) fn open(
        self: &Arc<Self>,
        life: Life,
        restrictions: Restrictions,
        mode: PermissionMode,
        client: Arc<LivePolicy>,
    ) -> Arc<Session<O>> {
        let rows = Observations::scoped(&life.id, self.ui_tree_revision.clone());
        let captures = Arc::new(CaptureService::default());
        let os = self.os.bind(rows.clone(), captures.clone());
        let life = Arc::new(life);
        self.user_floor.policy.subscribe(&life);
        client.subscribe(&life);
        Arc::new(Session {
            driver: self.clone(),
            os,
            life,
            mode,
            bound: restrictions,
            client,
            snapshots: SnapshotRing {
                rows,
                captures,
                frames: Default::default(),
            },
        })
    }
}

use permissions::GrantSet;
pub struct Grant {
    pub(crate) session: String,
    pub(crate) key: String,
    pub(crate) generation: u64,
    pub(crate) cache: bool,
    pub(crate) expires: Instant,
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
    grants: GrantSet,
    generation: u64,
    access: Option<Arc<Access>>,
    held: Vec<(Button, tokio::sync::OwnedMutexGuard<()>)>,
    reason: SessionEndReason,
    failures: Vec<session::SessionCleanupFailure>,
}
impl SessionState {
    fn invalidate(&mut self) {
        self.grants = GrantSet::default();
        self.generation = self.generation.wrapping_add(1);
        self.access = None;
    }
}

pub(crate) struct Life {
    pub generation: String,
    pub id: String,
    pub owner: String,
    pub label: Option<String>,
    created: Instant,
    expires: Option<Instant>,
    idle: Option<Duration>,
    state: Mutex<SessionState>,
    drained: tokio::sync::Notify,
}
impl Life {
    pub fn new(
        id: String,
        owner: String,
        label: Option<String>,
        ttl: Option<Duration>,
        idle: Option<Duration>,
    ) -> Self {
        let now = Instant::now();
        Self {
            generation: uuid::Uuid::new_v4().to_string(),
            id,
            owner,
            label,
            created: now,
            expires: ttl.map(|d| now + d),
            idle,
            drained: Default::default(),
            state: Mutex::new(SessionState {
                phase: Phase::Open,
                in_flight: 0,
                last: now,
                grants: Default::default(),
                generation: 1,
                access: None,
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
        self.expires.is_some()
    }
    pub fn expired(&self) -> bool {
        let state = self.state.lock().unwrap();
        self.expires.is_some_and(|t| Instant::now() >= t)
            || self.idle.is_some_and(|ttl| state.last.elapsed() >= ttl)
    }
    pub fn snapshot(&self, ttl: Duration) -> Option<session::LifecycleSessionSnapshot> {
        let state = self.state.lock().unwrap();
        if state.phase == Phase::Ended {
            return None;
        }
        let (transport, client_kind) = session::infer_transport_metadata(&self.owner);
        let idle = state.last.elapsed();
        let ttl = self.idle.unwrap_or(ttl);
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
    pub(crate) life: Arc<Life>,
    pub(crate) mode: PermissionMode,
    bound: Restrictions,
    pub(crate) client: Arc<LivePolicy>,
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
    NeedsConsent(Box<ConsentRequest>),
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
            state.invalidate();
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
    pub fn grant(&self, g: Grant) -> Result<(), Refusal> {
        self.client.check_time(false);
        let mut state = self.life.state.lock().unwrap();
        if state.phase != Phase::Open {
            return Err(Refusal::SessionEnded);
        }
        if self.life.expires.is_some_and(|end| end <= Instant::now())
            || self
                .life
                .idle
                .is_some_and(|ttl| state.last.elapsed() >= ttl)
            || state
                .access
                .as_ref()
                .is_some_and(|a| a.effective.is_expired())
        {
            state.invalidate();
            return Err(Refusal::Denied("session authorization expired".into()));
        }
        if g.session != self.life.generation
            || g.generation != state.generation
            || g.expires <= Instant::now()
            || !g.cache
        {
            return Err(Refusal::Denied("invalid or expired approval".into()));
        }
        state
            .grants
            .approvals
            .retain(|_, expiration| *expiration > Instant::now());
        state.grants.approvals.insert(g.key, g.expires);
        Ok(())
    }
    pub(crate) fn retain_call(&self) -> bool {
        let mut state = self.life.state.lock().unwrap();
        if state.phase != Phase::Open || state.in_flight == 0 {
            return false;
        }
        state.in_flight += 1;
        true
    }
    fn admit(&self) -> Result<CallGuard<'_, O>, Refusal> {
        let mut state = self.life.state.lock().unwrap();
        if state.phase != Phase::Open {
            return Err(Refusal::SessionEnded);
        }
        if self.life.expires.is_some_and(|end| end <= Instant::now())
            || self
                .life
                .idle
                .is_some_and(|ttl| state.last.elapsed() >= ttl)
            || state
                .access
                .as_ref()
                .is_some_and(|a| a.effective.is_expired())
        {
            state.invalidate();
            return Err(
                protected_refusal("permission_denied", "session authorization expired").into(),
            );
        }
        state.in_flight += 1;
        Ok(CallGuard(self))
    }
    fn verify_access(&self, access: &Access, approval: Option<Instant>) -> Result<(), Refusal> {
        self.client.check_time(false);
        let mut state = self.life.state.lock().unwrap();
        if state.phase != Phase::Open {
            return Err(Refusal::SessionEnded);
        }
        if state.generation != access.generation {
            return Err(Refusal::Denied(
                "session policy changed during the call".into(),
            ));
        }
        if self.life.expires.is_some_and(|e| Instant::now() >= e)
            || self
                .life
                .idle
                .is_some_and(|idle| state.last.elapsed() >= idle)
            || access.effective.is_expired()
        {
            state.invalidate();
            return Err(Refusal::Denied("session authorization expired".into()));
        }
        if approval.is_some_and(|until| Instant::now() >= until) {
            return Err(Refusal::Denied("approval expired before dispatch".into()));
        }
        Ok(())
    }

    async fn authorize(
        &self,
        cmd: &mut Command<O>,
        access: &Access,
        reply: Option<&Grant>,
    ) -> Result<(Option<ProcessFingerprint>, Option<Instant>), Refusal> {
        let name = cmd.name.as_str();
        let pid = cmd.target.pid;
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
        let kill = name == "kill_app";
        let process = match pid {
            Some(pid) if kill || access.effective.bounded() || attach => {
                self.os.processes(pid).await
            }
            _ => None,
        };
        let launched = process.as_ref().is_some_and(|p| {
            p.start_time.is_some()
                && self
                    .life
                    .state
                    .lock()
                    .unwrap()
                    .grants
                    .launched_apps
                    .get(&Pid(p.pid as u32))
                    .is_some_and(|old| old.matches(p))
        });
        let mut facts = Evidence {
            launched,
            existing_profile: attach,
            process: process.as_ref(),
            internal_view: cmd.internal_view,
            pid: cmd.resolved_pid(),
            window_id: cmd.window(),
            ..Evidence::default()
        };
        let mode = self.mode.policy().verdict(name, cmd.arguments(), &facts);
        if mode == Decision::Deny {
            return Err(match self.mode {
                PermissionMode::Standard => protected_refusal(
                    "foreign_process_termination_denied",
                    "only a process launched by this session can be terminated in standard mode",
                )
                .into(),
                _ => Refusal::Denied("cannot identify process instance".into()),
            });
        }
        let identity = if access.effective.needs_app() {
            cmd.resolved_pid()
                .map(|pid| self.os.app_bundle(pid))
                .unwrap_or_default()
        } else {
            Default::default()
        };
        let mut origin = None;
        if access.effective.needs_origin() {
            if let Some(tab) = cmd.browser_tab() {
                let engine = services
                    .browser
                    .as_ref()
                    .ok_or_else(|| ToolResult::error("browser unavailable"))?;
                let (live, _) = tab
                    .origins(self.id(), engine)
                    .await
                    .map_err(ToolResult::error)?;
                if access.effective.authorize_browser_url(&live).is_err() {
                    return Err(protected_refusal(
                        "bounded_resource_outside_manifest",
                        "browser origin outside the capability manifest",
                    )
                    .into());
                }
                origin = Some(live);
            }
        }
        facts.bundle = identity.bundle_id.as_deref();
        facts.names = &identity.names;
        facts.origin = origin.as_deref();
        // A socket may resolve its own Ask. An Ask from a floor or a
        // protected browser attachment can only go to a trusted host.
        let mut trusted_only = attach;
        let mut evaluate = |args: Arguments<'_>| -> Result<bool, Refusal> {
            let floor = access
                .floor
                .check_under(&access.base, name, args, &facts)
                .map_err(Refusal::Denied)?;
            let client = access
                .client
                .check_under(&access.base, name, args, &facts)
                .map_err(Refusal::Denied)?;
            trusted_only |= floor == Decision::Ask;
            Ok(floor.max(client) == Decision::Ask)
        };
        let mut ask = evaluate(cmd.arguments())?;
        // The original request must pass all rules (including the manifest's
        // URL restriction). The resolved app can add a denial or a prompt,
        // never replace a denial or a prompt on the original URLs.
        if let Body::Native(NativeCommand::Launch(launch, browser)) = &mut cmd.body {
            *browser = crate::default_apps::browser_for_launch(
                &self.os,
                launch,
                access.exclusions.as_ref(),
            )
            .await
            .map_err(ToolResult::from)?;
            if let Some(app) = browser.clone() {
                let mut resolved = cmd.arguments().json().into_owned();
                resolved["bundle_id"] = Value::String(app.identifier);
                resolved["name"] = Value::String(app.name);
                ask |= evaluate(Arguments::Wire(&resolved, cmd.target.delivery))?;
            }
        }
        if mode == Decision::Ask && services.provider.is_some() {
            if let (Some(engine), Some(pid), Some(window)) =
                (&services.browser, pid, cmd.target.window_id)
            {
                ask |= engine
                    .needs_approval(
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
                    })?;
            }
        }
        if ask || attach && services.provider.is_some() {
            let prompt = ConsentRequest::new(
                self,
                cmd,
                process.as_ref(),
                access.generation,
                trusted_only,
                origin.as_deref(),
            );
            let approved = match reply {
                Some(grant)
                    if grant.key == prompt.key
                        && grant.generation == access.generation
                        && grant.session == self.life.generation
                        && grant.expires > Instant::now() =>
                {
                    Some(grant.expires)
                }
                Some(_) => {
                    return Err(Refusal::Denied(
                        "authorization target changed during the prompt".into(),
                    ))
                }
                None => self
                    .life
                    .state
                    .lock()
                    .unwrap()
                    .grants
                    .approvals
                    .get(&prompt.key)
                    .copied()
                    .filter(|until| *until > Instant::now()),
            };
            if ask && approved.is_none() {
                return Err(Refusal::NeedsConsent(Box::new(prompt)));
            }
            if let (true, Some(expires), Body::Browser(browser)) = (attach, approved, &mut cmd.body)
            {
                let state = self.life.state.lock().unwrap();
                if state.generation != access.generation || state.phase != Phase::Open {
                    return Err(Refusal::Denied("browser approval revoked".into()));
                }
                browser.approved(crate::browser::grants::HostApproval::new(
                    state.grants.revocation(),
                    expires,
                ));
            }
            return Ok((process, approved));
        }
        if reply.is_some() {
            return Err(Refusal::Denied(
                "authorization changed during the prompt".into(),
            ));
        }
        Ok((process, None))
    }

    /// The policy is pinned before resolving the target. No lock remains
    /// held across a host callback, input lane or native operation.
    pub async fn run<R: Request<O>>(&self, req: R) -> Result<R::Output, Refusal> {
        let access = self.refresh_access().await;
        self.run_scoped(req, access).await
    }

    pub(crate) async fn run_scoped<R: Request<O>>(
        &self,
        req: R,
        access: Arc<Access>,
    ) -> Result<R::Output, Refusal> {
        self.client.check_time(true);
        let _call = self.admit()?;
        self.verify_access(&access, None)?;
        let mut command = req.command();
        let policy = access
            .exclusions
            .as_ref()
            .filter(|_| !matches!(command.name.as_str(), "stop_recording" | "screen_lock"));
        if let Some(policy) = policy {
            policy
                .admit(&self.os, &command, &self.driver.user_floor)
                .await
                .map_err(ToolResult::from)?;
            policy.bind(&mut command);
        }
        let mut granted = None;
        let (process, approval) = match self.authorize(&mut command, &access, None).await {
            Err(Refusal::NeedsConsent(prompt)) => {
                let host = self.driver.services.provider.as_ref();
                let provider = if prompt.trusted_only {
                    host
                } else {
                    self.client.provider.as_ref().or(host)
                };
                let Some(provider) = provider else {
                    return Err(Refusal::NeedsConsent(prompt));
                };
                let mut revoked = {
                    let state = self.life.state.lock().unwrap();
                    if state.generation != access.generation || state.phase != Phase::Open {
                        return Err(Refusal::Denied(
                            "authorization revoked before prompt".into(),
                        ));
                    }
                    state.grants.revocation()
                };
                let answer = tokio::select! {
                    biased;
                    _ = revoked.changed() => return Err(Refusal::Denied("authorization revoked during prompt".into())),
                    result = prompt.ask(provider.as_ref()) => result,
                };
                let grant = answer.map_err(|e| {
                    if command.existing_profile() {
                        protected_refusal(
                            "browser_consent_required",
                            "existing-profile authorization was not granted",
                        )
                    } else {
                        e
                    }
                })?;
                // No grant is visible yet. Recheck the floor, phase, policy
                // generation and exact native target before committing it.
                self.driver.user_floor.refresh().await;
                self.verify_access(&access, Some(grant.expires))?;
                if let Some(policy) = policy {
                    policy
                        .admit(&self.os, &command, &self.driver.user_floor)
                        .await
                        .map_err(ToolResult::from)?;
                }
                let result = self.authorize(&mut command, &access, Some(&grant)).await?;
                granted = grant.cache.then_some(grant);
                result
            }
            result => result?,
        };
        let physical = crate::lanes::is_physical_desktop_action(&command.name);
        let lanes = self.lanes(&command).await?;
        // A queued action can outlive the policy file or a native window.
        if physical {
            self.driver.user_floor.refresh().await;
        }
        if let Some(policy) = policy.filter(|_| physical) {
            policy
                .admit(&self.os, &command, &self.driver.user_floor)
                .await
                .map_err(ToolResult::from)?;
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
        if physical && self.mode != PermissionMode::Unrestricted {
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
        // Final admission and revocation linearize on the session lock.
        self.verify_access(&access, approval)?;
        if let Some(grant) = granted {
            self.grant(grant)?;
        }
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
        let action =
            Box::pin(self.dispatch(command, click, process, lanes.window_lease(), &access));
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
        access: &Access,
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
                                let mut state = self.life.state.lock().unwrap();
                                if state.phase == Phase::Open
                                    && state.generation == access.generation
                                {
                                    state.grants.launched_apps.insert(Pid(pid), p);
                                }
                            }
                        }
                    }
                    return Ok(result);
                }
                Body::BrowserTabs(input) => input.run(self).await.map_err(ToolResult::from)?,
                Body::ActiveContext => {
                    let context =
                        crate::active_context::context(self.os.clone(), access.exclusions.clone())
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
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::atomic::Ordering;
    type Fake = crate::engine::observe::window::tests::Fake<'l'>;
    #[tokio::test]
    async fn session_cleanup_drains_every_held_button_once_after_the_last_call() {
        use crate::engine::act::tests::{button, steps, with_tools};
        let desk = Fake::default();
        let session = with_tools(&desk, &[Operation::Click]).session(Default::default());
        for name in ["left", "middle", "right"] {
            assert!(button(&session, 2, name, "down").await)
        }
        let (entered, ready) = tokio::sync::oneshot::channel();
        let pending = session.clone();
        let call = tokio::spawn(async move {
            let _guard = pending.admit().unwrap();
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
        let session = Arc::new(Driver::new(Native::default(), Restrictions::parse(
            "ask: [{tool: check_permissions, constraints: {probe_direct_capture: {allowed: [false]}}}]",
        ).unwrap())).session(Default::default());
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
        let Err(Refusal::NeedsConsent(prompt)) = session.run(permissions).await else {
            panic!("expected matching probe constraint");
        };
        assert_eq!(
            prompt.resource,
            json!({"prompt":true,"probe_direct_capture":false})
        );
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
    async fn direct_launch_matches_manifest_and_grant_without_a_wire_payload() {
        let file = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(
            file.path(),
            r#"
version: 3
ask: [launch_app]
resources:
  apps: [{bundle_id: example.editor, launch: true}]
"#,
        )
        .unwrap();
        let policy = Restrictions::from_manifest_file(file.path()).unwrap();
        let session = Arc::new(Driver::new(Native::default(), policy)).session(Default::default());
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
        let Err(Refusal::NeedsConsent(prompt)) = session.run(launch(false)).await else {
            panic!("expected an editor approval");
        };
        session.grant(prompt.approve()).unwrap();
        let mut identical = Request::<Native>::command(launch(false));
        assert!(matches!(identical.arguments(), Arguments::Launch(_)));
        session
            .authorize(&mut identical, &session.access(), None)
            .await
            .unwrap();
        assert!(matches!(
            session.run(launch(true)).await,
            Err(Refusal::NeedsConsent(_))
        ));
        let mut different = launch(false);
        different.additional_arguments.push("--example".into());
        assert!(matches!(
            session.run(different).await,
            Err(Refusal::Denied(_))
        ));
    }

    #[tokio::test]
    async fn approval_matches_only_the_request_and_generation() {
        let driver = Arc::new(Driver::new(
            Fake::default(),
            Restrictions::parse("default_decision: ask").unwrap(),
        ));
        let a = driver.session(Default::default());
        let b = driver.session(Default::default());
        let request = || command("launch_app", json!({"name":"editor"}));
        let Err(Refusal::NeedsConsent(prompt)) = a.run(request()).await else {
            panic!("expected a consent request")
        };
        assert!(b.grant(prompt.approve()).is_err());
        a.grant(prompt.approve()).unwrap();
        assert!(a.run(request()).await.is_ok());
        assert!(matches!(
            a.run(command("launch_app", json!({"name":"other"}))).await,
            Err(Refusal::NeedsConsent(_))
        ));
        a.end();
        assert!(matches!(a.run(request()).await, Err(Refusal::SessionEnded)));
        assert!(matches!(
            a.grant(prompt.approve()),
            Err(Refusal::SessionEnded)
        ));
    }
    #[tokio::test]
    async fn process_reuse_revokes_launch_authority() {
        let mut driver = Driver::new(Fake::default(), Default::default());
        driver.services.running_pids = Some(Arc::new(|| Some(vec![])));
        let driver = Arc::new(driver);
        let session = driver.session(Default::default());
        session
            .run(command("launch_app", json!({"name":"editor"})))
            .await
            .unwrap();
        let kill = || command("kill_app", json!({"pid":42}));
        assert!(session
            .authorize(&mut kill(), &session.access(), None)
            .await
            .is_ok());
        assert!(driver
            .session(Default::default())
            .authorize(&mut kill(), &session.access(), None)
            .await
            .is_err());
        driver.os.0.generation.fetch_add(1, Ordering::Release);
        assert!(session
            .authorize(&mut kill(), &session.access(), None)
            .await
            .is_err());
    }
    /// The fake desktop panics on an inventory read, so this also covers that
    /// an installed resolver replaces it.
    #[tokio::test]
    async fn launch_ownership_follows_the_running_pids_resolver() {
        let running = Arc::new(Mutex::new(Some(vec![42])));
        let mut driver = Driver::new(Fake::default(), Default::default());
        let resolved = running.clone();
        driver.services.running_pids = Some(Arc::new(move || resolved.lock().unwrap().clone()));
        let session = Arc::new(driver).session(Default::default());
        let launch = || command("launch_app", json!({"name":"editor"}));
        let kill = || command("kill_app", json!({"pid":42}));

        // An app that already ran, as when it is reused, is not the driver's.
        session.run(launch()).await.unwrap();
        assert!(session
            .authorize(&mut kill(), &session.access(), None)
            .await
            .is_err());
        // Nor is one when the resolver has no answer.
        *running.lock().unwrap() = None;
        session.run(launch()).await.unwrap();
        assert!(session
            .authorize(&mut kill(), &session.access(), None)
            .await
            .is_err());
        // A new process is, and stays so when it is launched again.
        *running.lock().unwrap() = Some(vec![7]);
        session.run(launch()).await.unwrap();
        assert!(session
            .authorize(&mut kill(), &session.access(), None)
            .await
            .is_ok());
        *running.lock().unwrap() = Some(vec![7, 42]);
        session.run(launch()).await.unwrap();
        assert!(session
            .authorize(&mut kill(), &session.access(), None)
            .await
            .is_ok());
    }
    #[test]
    fn input_stays_cancelled_after_the_last_worker_drains() {
        let driver = Arc::new(Driver::new(Fake::default(), Default::default()));
        let session = driver.session(Default::default());
        let id = session.id();
        let call = session.admit().unwrap();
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
        let driver = Arc::new(Driver::new(Fake::default(), Default::default()));
        let first = driver.session(Default::default());
        let second = driver.session(Default::default());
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
        let guard = first.admit().unwrap();
        first.end();
        assert!(first.life.closed() && !first.life.finished());
        assert!(first.admit().is_err());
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
            let mut driver = Driver::new(os, Default::default());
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
        let session = driver_with_lock(Mac::default(), locked.clone()).session(Default::default());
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
        let unknown_session = driver_with_lock(Mac::default(), unknown).session(Default::default());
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
        let linux = driver_with_lock(Linux::default(), locked.clone()).session(Default::default());
        let refused = linux
            .run(decoded(
                &linux.os,
                Operation::TypeText,
                json!({"pid": PID, "window_id": WINDOW, "text": "hello", "locked_input": true}),
            ))
            .await;
        assert_eq!(refusal_code(&refused), Some("screen_locked"));

        type Windows = crate::engine::observe::window::tests::Fake<'w'>;
        let windows = driver_with_lock(Windows::default(), locked).session(Default::default());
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
        let driver = Arc::new(Driver::new(Linux::default(), Default::default()));
        let session = driver.session(Default::default());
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
        let driver = Arc::new(Driver::new(Windows::default(), Default::default()));
        let session = driver.session(Default::default());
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
