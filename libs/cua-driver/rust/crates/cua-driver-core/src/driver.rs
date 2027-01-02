// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Immutable driver services and one revocable, independently drained session.
use crate::{
    action_record::RequestedDelivery,
    browser::ProcessFingerprint,
    capture_runtime::CaptureService,
    command::{Call, Target},
    observations::{Observations, SnapshotPayload},
    os::{CursorAnswer, DeliveryOutcome, Did, Launched, PermissionReport, Place, Terminated},
    policy::{self, HostAction, HostDecision, HostPolicy, HostPolicyHook},
    protocol::ToolResult,
    recording::{DispatchClick, StopBy},
    security_prompt::PromptInput,
    session::{self, SessionEndReason},
    wire::{self, protected_refusal, Operation, Services},
};
use crate::{
    engine::NativeCommand,
    host_process,
    os::{Button, Click, Hold, Input, Os, Sent},
};
use serde_json::{json, Value};
use std::{
    sync::{atomic::AtomicU64, Arc, Mutex},
    time::{Duration, Instant},
};

pub struct Driver<O: Os> {
    pub(crate) os: O,
    pub(crate) services: Services,
    pub(crate) policy: HostPolicy,
    pub(crate) hook: policy::HookSlot,
    ui_tree_revision: Arc<AtomicU64>,
    buttons: [Arc<tokio::sync::Mutex<()>>; 3],
}
pub struct SnapshotRing<S: SnapshotPayload> {
    pub rows: Arc<Observations<S>>,
    pub captures: Arc<CaptureService>,
    pub(crate) frames: crate::coordinate_space::Frames,
}
impl<O: Os> Driver<O> {
    pub fn new(os: O, policy: HostPolicy) -> Self {
        Self {
            os,
            policy,
            hook: Default::default(),
            services: Services::new(),
            ui_tree_revision: Arc::default(),
            buttons: Default::default(),
        }
    }
    pub fn session(self: &Arc<Self>, policy: HostPolicy) -> Arc<Session<O>> {
        let id = format!(
            "__cua_runtime_{}:{}",
            self.services.instance,
            uuid::Uuid::new_v4()
        );
        let session = self.open(Life::new(id.clone(), id, None, None, None), policy);
        session::track(&(session.clone() as Arc<dyn crate::wire::Bound>));
        session
    }
    pub(crate) fn open(self: &Arc<Self>, life: Life, policy: HostPolicy) -> Arc<Session<O>> {
        let rows = Observations::scoped(&life.id, self.ui_tree_revision.clone());
        let captures = Arc::new(CaptureService::default());
        let os = self.os.bind(rows.clone(), captures.clone());
        let policy = self.policy.intersect(&policy);
        Arc::new(Session {
            driver: self.clone(),
            os,
            life,
            exclusions: policy.exclusions(),
            policy,
            snapshots: SnapshotRing {
                rows,
                captures,
                frames: Default::default(),
            },
        })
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
    pub(crate) life: Life,
    pub(crate) policy: HostPolicy,
    pub(crate) exclusions: Option<Arc<policy::Exclusions>>,
    pub(crate) snapshots: SnapshotRing<O::Snapshot>,
}
/// What [`Session::authorize`] learned.
struct Authorized {
    /// The process a `kill_app` may end.
    process: Option<ProcessFingerprint>,
    confirmed: bool,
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
    /// The driver's own page snapshot, not a command the caller wrote.
    pub(crate) internal_view: bool,
}
/// The normalized arguments of a wire call, or how to write them for a direct
/// request, which only a host's hook or an armed recorder needs.
pub(crate) enum Source<A> {
    Wire(Value),
    Native(fn(&A) -> Value),
}
pub(crate) enum Body<O: Os> {
    Native(NativeCommand<O>),
    ActiveContext,
    BrowserTabs(crate::browser::tabs::Command),
    ScreenLock(cua_driver_contract::ScreenLockInput),
    Read(cua_driver_contract::ClipboardReadInput),
    Write(cua_driver_contract::ClipboardWriteInput),
    Browser(crate::browser::BrowserCommand),
    Config(bool),
    Health(crate::health_report::HealthQuery),
    Start(crate::recording::tools::Start),
    Stop,
    Recording,
    Steps(crate::batch_tools::Plan),
    Host(Call),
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
                button.gesture_time = held.0.gesture_time;
                drop(state);
                let result = self.os.pointer_up(&button);
                if result.is_err() {
                    self.life.state.lock().unwrap().held.push(held)
                }
                result
            }
        })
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
        {
            return Err(protected_refusal("permission_denied", "session expired").into());
        }
        state.in_flight += 1;
        Ok(CallGuard(self))
    }
    /// What the driver never does, then the host's hook. [`Session::run`] has
    /// already applied the fixed policy.
    async fn authorize(&self, cmd: &mut Command<O>) -> Result<Authorized, Refusal> {
        let name = cmd.name.as_str();
        let pid = cmd.target.pid;
        if pid == Some(i64::from(std::process::id())) {
            return Err(Refusal::Denied("cannot target Cua Driver itself".into()));
        }
        let ends = name == "kill_app";
        if ends {
            let pid = pid.and_then(|pid| u32::try_from(pid).ok()).unwrap_or(0);
            host_process::signal_pid(pid).map_err(ToolResult::from)?;
            if host_process::hosts_this_runtime(pid) {
                return Err(Refusal::Denied(
                    "cannot end the app that embeds Cua Driver".into(),
                ));
            }
        }
        if cmd.prompts_os_permission && self.os.capabilities().prompts_for_permissions {
            return Err(protected_refusal(
                "os_permission_prompt_requires_trusted_host",
                "operating-system permission prompts must be initiated by a trusted host",
            )
            .into());
        }
        if cmd.existing_profile() && !self.policy.existing_browser_profiles {
            let message =
                "The host policy does not allow attaching to an existing browser profile.";
            return Err(ToolResult::from(policy::denied(message.to_owned())).into());
        }
        if let Body::Native(NativeCommand::Launch(launch, browser)) = &mut cmd.body {
            *browser =
                crate::default_apps::browser_for_launch(&self.os, launch, self.exclusions.as_ref())
                    .await
                    .map_err(ToolResult::from)?;
        }
        // The process the host is asked about is the one that may end, however
        // long the answer takes.
        let process = match pid {
            Some(pid) if ends => self.os.processes(pid).await,
            _ => None,
        };
        let confirmed = match self.driver.hook.get() {
            Some(hook) => self.ask_host(hook.as_ref(), cmd, process.as_ref()).await?,
            None if self.policy.require_hook => {
                return Err(Refusal::Denied(
                    "the host policy requires a hook and none is attached".into(),
                ))
            }
            None => false,
        };
        Ok(Authorized { process, confirmed })
    }

    /// Returns whether a person had to confirm the action.
    async fn ask_host(
        &self,
        hook: &dyn HostPolicyHook,
        cmd: &Command<O>,
        process: Option<&ProcessFingerprint>,
    ) -> Result<bool, Refusal> {
        let action = self.describe(cmd);
        let held = |code, reason: String| Refusal::from(protected_refusal(code, &reason));
        let confirmed = match hook.decide(&action).await {
            HostDecision::Allow => false,
            HostDecision::Deny { reason } => return Err(held("denied_by_host", reason)),
            HostDecision::RequireConfirmation { reason } => {
                // Nobody can agree to end a process that cannot be told from
                // a later one with its pid.
                if cmd.name == "kill_app" && process.is_none_or(|p| p.start_time.is_none()) {
                    return Err(crate::engine::apps::unproven_process().into());
                }
                if !hook.confirm(&action, &reason).await {
                    return Err(held("confirmation_required", reason));
                }
                true
            }
        };
        // A person can take a while, and the session may be gone by now.
        if self.life.closed() {
            return Err(Refusal::SessionEnded);
        }
        Ok(confirmed)
    }

    fn describe(&self, cmd: &Command<O>) -> HostAction {
        use NativeCommand as N;
        // A tab command names a bound target. Say whose window that is.
        let (bound, isolated_browser) = match (&cmd.body, &self.driver.services.browser) {
            (Body::Browser(command), Some(engine)) => {
                (engine.bound_to(command), engine.is_driver_isolated(command))
            }
            _ => (None, false),
        };
        let mut action = HostAction {
            verb: if cmd.page_view() {
                "browser_view".into()
            } else {
                cmd.name.clone()
            },
            session: self.life.label.clone(),
            pid: cmd.resolved_pid().or(bound.map(|(pid, _)| pid)),
            window_id: cmd.window().or(bound.map(|(_, window)| window)),
            // A point that cannot be mapped is refused before delivery.
            points: cmd.points(&self.os).unwrap_or_default(),
            desktop: cmd.desktop_input(),
            foreground: cmd.foreground(),
            read_only: cmd.read_only || cmd.page_view(),
            arguments: cmd.arguments().into_owned(),
            isolated_browser,
            ..Default::default()
        };
        if let Body::Native(N::Launch(_, Some(app))) = &cmd.body {
            // The URLs name no app. Say which one the system picked.
            action.arguments["resolved_browser"] = json!(app);
        }
        let element = match &cmd.body {
            Body::Native(N::Click(i)) => {
                action.modifiers.clone_from(&i.action.modifiers);
                i.row()
            }
            Body::Native(N::Hover(i)) => i.row(),
            Body::Native(N::Drag(i)) => {
                action.modifiers.clone_from(&i.action.modifiers);
                i.row()
            }
            Body::Native(N::Scroll(i)) => i.row(),
            Body::Native(N::Key(i)) => {
                action.key = Some(i.action.key.clone());
                action.modifiers.clone_from(&i.action.modifiers);
                i.row()
            }
            Body::Native(N::Text(i)) => {
                action.text = Some(i.action.text.clone());
                i.row()
            }
            Body::Native(N::Value(i)) => {
                action.text = Some(i.action.clone());
                i.row()
            }
            _ => None,
        };
        action.element =
            element.and_then(|(snapshot, index)| self.snapshots.rows.describe(snapshot, index));
        action
    }

    /// Admission and end linearize on the same lock. No lock is held while
    /// awaiting an OS call, the input lane, or the host's decision.
    pub async fn run<R: Request<O>>(&self, req: R) -> Result<R::Output, Refusal> {
        let _call = self.admit()?;
        let mut command = req.command();
        // The fixed policy needs no OS call, so it answers before anything
        // reads the windows, also on a locked screen.
        self.policy
            .admit(
                command.name.as_str(),
                command.desktop_input(),
                command.foreground(),
            )
            .map_err(ToolResult::from)?;
        let policy = self
            .exclusions
            .as_ref()
            .filter(|_| !matches!(command.name.as_str(), "stop_recording" | "screen_lock"));
        // For browser_cdp, resolve the bound browser target (pid, window_id) so
        // admission can check both against excluded_apps.
        let browser_bound_target = match (&command.body, &self.driver.services.browser) {
            (Body::Browser(cmd), Some(engine)) => engine.bound_to(cmd),
            _ => None,
        };
        if let Some(policy) = policy {
            policy
                .admit(&self.os, &command, browser_bound_target)
                .await
                .map_err(ToolResult::from)?;
            policy.bind(&mut command);
        }
        let Authorized { process, confirmed } = self.authorize(&mut command).await?;
        let physical = crate::lanes::is_physical_desktop_action(&command.name);
        let lanes = self.lanes(&command).await?;
        // A queued or held action can outlive the policy file, its process or
        // a native window.
        if let Some(policy) = policy.filter(|_| physical || confirmed) {
            // Re-resolve the browser target after confirmation: the bound
            // window may have changed during up to 120 s of confirmation wait.
            let browser_bound_target = match (&command.body, &self.driver.services.browser) {
                (Body::Browser(cmd), Some(engine)) => engine.bound_to(cmd),
                _ => None,
            };
            policy
                .admit(&self.os, &command, browser_bound_target)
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
        if physical && !self.policy.security_prompts {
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
                    return Ok(crate::engine::execute(
                        &self.os,
                        Some(self),
                        action,
                        click,
                        process,
                    )
                    .await?);
                }
                Body::BrowserTabs(input) => input.run(self).await.map_err(ToolResult::from)?,
                Body::ActiveContext => {
                    let context =
                        crate::active_context::context(self.os.clone(), self.exclusions.clone())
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
                    let filter = self.exclusions.as_ref().map(|e| &e.filter);
                    Box::pin(
                        d.browser
                            .as_ref()
                            .unwrap()
                            .run(c, &self.snapshots.captures, filter),
                    )
                    .await
                }
                Body::Steps(plan) => return Ok(Outcome::Batch(Box::pin(plan.run(self)).await)),
                Body::Host(call) => {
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

    /// Written out only for a host's hook or an armed recorder.
    pub(crate) fn arguments(&self) -> std::borrow::Cow<'_, Value> {
        use std::borrow::Cow::{Borrowed, Owned};
        match (&self.source, &self.body) {
            (Source::Wire(args), _) => Borrowed(args),
            (Source::Native(write), Body::Native(action)) => Owned(write(action)),
            _ => unreachable!("direct requests always carry a native action"),
        }
    }

    /// The pinned read-only page script, run by the driver's own `browser`
    /// tool. Any other script stays the caller's.
    fn page_view(&self) -> bool {
        self.internal_view
            && self.arguments()["method"] == "Runtime.evaluate"
            && crate::browser::is_internal_view_params(&self.arguments()["params"])
    }

    /// Input addressed to a display or to whatever has focus there.
    pub(crate) fn desktop_input(&self) -> bool {
        crate::lanes::is_physical_desktop_action(&self.name)
            && self.target.scope == crate::screen_lock::LockScope::DesktopInput
    }

    pub(crate) fn foreground(&self) -> bool {
        matches!(self.name.as_str(), "bring_to_front" | "select_browser_tab")
            || self.target.delivery == Some(RequestedDelivery::Foreground)
    }

    /// Every native point this input lands on. Fails for a point whose
    /// screenshot is no longer known.
    pub(crate) fn points(&self, os: &O) -> Result<Vec<(f64, f64)>, crate::os::Refusal> {
        use NativeCommand as N;
        match &self.body {
            Body::Native(N::Click(i)) => i.native_points(os, &[]),
            Body::Native(N::Hover(i)) => i.native_points(os, &[]),
            Body::Native(N::Drag(i)) => i.native_points(os, i.action.path.waypoints()),
            Body::Native(N::Scroll(i)) => i.native_points(os, &[]),
            Body::Native(N::Key(i)) => i.native_points(os, &[]),
            Body::Native(N::Text(i)) => i.native_points(os, &[]),
            Body::Native(N::Value(i)) => i.native_points(os, &[]),
            _ => Ok(Vec::new()),
        }
    }

    pub(crate) fn existing_profile(&self) -> bool {
        match &self.body {
            Body::Browser(c) => c.existing_profile(),
            Body::Host(_) if self.name == "browser_prepare" => {
                self.arguments().pointer("/strategy/kind") == Some(&"existing_profile".into())
            }
            _ => false,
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
            N::Apps => Value::Null,
            N::Permissions(p) => {
                json!({"prompt":p.prompt, "probe_direct_capture":p.probe_capture})
            }
            N::Launch(l, _) => json!({
                "launch_path":l.launch_path, "path":l.path, "bundle_id":l.bundle_id,
                "name":l.name, "aumid":l.aumid, "urls":l.urls,
                "additional_arguments":l.additional_arguments,
                "start_minimized":l.start_minimized,
                "creates_new_application_instance":l.creates_new_instance,
                "webkit_inspector_port":l.webkit_inspector_port,
            }),
            N::Kill(pid) => json!({"pid":pid}),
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

    /// A host that records what it was asked and answers from a script.
    #[derive(Default)]
    struct Host {
        answers: std::collections::HashMap<&'static str, HostDecision>,
        agrees: bool,
        /// What happens while the person thinks.
        meanwhile: Option<Box<dyn Fn() + Send + Sync>>,
        seen: Mutex<Vec<HostAction>>,
    }
    #[async_trait::async_trait]
    impl HostPolicyHook for Host {
        async fn decide(&self, action: &HostAction) -> HostDecision {
            self.seen.lock().unwrap().push(action.clone());
            let answer = self.answers.get(action.verb.as_str());
            answer.cloned().unwrap_or(HostDecision::Allow)
        }
        async fn confirm(&self, _: &HostAction, _: &str) -> bool {
            if let Some(meanwhile) = &self.meanwhile {
                meanwhile();
            }
            self.agrees
        }
    }
    fn code(refusal: Refusal) -> Value {
        let Refusal::Failed(reply) = refusal else {
            panic!("{refusal:?}")
        };
        reply.structured_content.unwrap()["refusal"]["code"].take()
    }

    #[tokio::test]
    async fn direct_requests_reach_the_host_with_their_typed_fields() {
        let driver = Arc::new(Driver::new(Native::default(), HostPolicy::default()));
        let host = Arc::new(Host::default());
        driver.hook.set(host.clone()).ok().unwrap();
        let session = driver.session(Default::default());
        let kill = KillApp(std::num::NonZeroU32::new(std::process::id()).unwrap());
        assert!(
            matches!(session.run(kill).await, Err(Refusal::Denied(reason))
            if reason.contains("itself"))
        );
        assert!(
            host.seen.lock().unwrap().is_empty(),
            "never the host's call"
        );
        session.run(crate::ListApps).await.ok();
        let seen = host.seen.lock().unwrap();
        assert_eq!(seen[0].verb, "list_apps");
        assert!(seen[0].read_only && !seen[0].desktop && !seen[0].foreground);
    }

    #[tokio::test]
    async fn a_host_can_deny_or_hold_an_action_and_only_a_yes_lets_it_run() {
        let held = || HostDecision::RequireConfirmation {
            reason: "ask".into(),
        };
        let deny = HostDecision::Deny {
            reason: "no".into(),
        };
        for (answer, agrees, expected) in [
            (HostDecision::Allow, false, None),
            (deny, true, Some("denied_by_host")),
            (held(), false, Some("confirmation_required")),
            (held(), true, None),
        ] {
            let driver = Arc::new(Driver::new(Fake::default(), HostPolicy::default()));
            let host = Host {
                answers: [("launch_app", answer.clone())].into(),
                agrees,
                ..Default::default()
            };
            driver.hook.set(Arc::new(host)).ok().unwrap();
            let session = driver.session(Default::default());
            let launch = command("launch_app", json!({"name":"editor"}));
            let refused = session.run(launch).await.err().map(code);
            assert_eq!(refused, expected.map(Value::from), "{answer:?}");
        }
    }

    fn kill(pid: u32) -> KillApp {
        KillApp(std::num::NonZeroU32::new(pid).unwrap())
    }

    /// As `kill(2)` arguments these name every process of the user, a process
    /// group, or the system.
    #[tokio::test]
    async fn a_pid_that_names_no_single_process_is_never_ended() {
        for hooked in [false, true] {
            let desk = Native::default();
            let driver = Arc::new(Driver::new(desk.clone(), HostPolicy::default()));
            let host = Arc::new(Host::default());
            if hooked {
                driver.hook.set(host.clone()).ok().unwrap();
            }
            let session = driver.session(Default::default());
            for pid in [1, u32::MAX, u32::MAX - 41, i32::MAX as u32 + 1] {
                let refused = session.run(kill(pid)).await.err().unwrap();
                assert_eq!(code(refused), "invalid_arguments", "{pid}");
            }
            assert!(desk.0.ended.lock().unwrap().is_empty());
            assert!(host.seen.lock().unwrap().is_empty());
            session.run(kill(42)).await.unwrap();
            assert_eq!(*desk.0.ended.lock().unwrap(), [42]);
        }
    }

    /// The pid can go to another process while the person reads the prompt.
    #[tokio::test]
    async fn a_confirmed_kill_ends_only_the_process_the_host_was_asked_about() {
        for (recycled, expected) in [
            (false, None),
            (true, Some("protected_resource_scope_stale")),
        ] {
            let desk = Native::default();
            let driver = Arc::new(Driver::new(desk.clone(), HostPolicy::default()));
            let held = HostDecision::RequireConfirmation {
                reason: "ask".into(),
            };
            let other = desk.clone();
            let host = Host {
                answers: [("kill_app", held)].into(),
                agrees: true,
                meanwhile: recycled.then(|| {
                    Box::new(move || {
                        other.0.generation.fetch_add(1, Ordering::AcqRel);
                    }) as _
                }),
                ..Default::default()
            };
            driver.hook.set(Arc::new(host)).ok().unwrap();
            let session = driver.session(Default::default());
            let refused = session.run(kill(42)).await.err().map(code);
            assert_eq!(refused, expected.map(Value::from));
            let ended = desk.0.ended.lock().unwrap().clone();
            assert_eq!(ended, if recycled { vec![] } else { vec![42] });
        }
    }

    /// Nobody can agree to end something nobody can identify.
    #[tokio::test]
    async fn a_held_kill_needs_a_process_that_can_be_told_apart() {
        let desk = Native::default();
        desk.0.anonymous.store(true, Ordering::Release);
        let driver = Arc::new(Driver::new(desk.clone(), HostPolicy::default()));
        let held = HostDecision::RequireConfirmation {
            reason: "ask".into(),
        };
        let host = Host {
            answers: [("kill_app", held)].into(),
            agrees: true,
            meanwhile: Some(Box::new(|| panic!("asked about an unknown process"))),
            ..Default::default()
        };
        driver.hook.set(Arc::new(host)).ok().unwrap();
        let session = driver.session(Default::default());
        let refused = session.run(kill(42)).await.err().map(code);
        assert_eq!(refused, Some("protected_resource_scope_stale".into()));
        assert!(desk.0.ended.lock().unwrap().is_empty());
    }

    /// An exclusion can start to apply while the person reads the prompt, to
    /// an action that is not input as well.
    #[tokio::test]
    async fn exclusions_are_checked_again_after_a_person_agreed() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("policy.yaml");
        std::fs::write(&file, "excluded_apps: {exclude_pids: [91]}").unwrap();
        let policy = HostPolicy::from_file(&file).unwrap();
        let desk = Native::default();
        let driver = Arc::new(Driver::new(desk.clone(), policy));
        let held = HostDecision::RequireConfirmation {
            reason: "ask".into(),
        };
        let host = Host {
            answers: [("kill_app", held)].into(),
            agrees: true,
            meanwhile: Some(Box::new(move || {
                std::fs::write(&file, "excluded_apps: {exclude_pids: [42]}").unwrap();
            })),
            ..Default::default()
        };
        driver.hook.set(Arc::new(host)).ok().unwrap();
        let session = driver.session(Default::default());
        let refused = session.run(kill(42)).await.err().map(code);
        assert_eq!(refused, Some("permission_denied".into()));
        assert!(desk.0.ended.lock().unwrap().is_empty());
    }

    /// Embedded mode is a property of the process, so it gets one of its own.
    #[test]
    fn an_embedded_driver_never_ends_its_host() {
        const CHILD: &str = "CUA_TEST_EMBEDDED_KILL";
        if std::env::var_os(CHILD).is_none() {
            let test = "driver::tests::an_embedded_driver_never_ends_its_host";
            let ran = std::process::Command::new(std::env::current_exe().unwrap())
                .args([test, "--exact", "--nocapture"])
                .envs([(CHILD, "1"), (crate::EMBEDDED_ENV, "1")])
                .env(host_process::EMBEDDED_HOST_PID_ENV, "4242")
                .output()
                .unwrap();
            let said = String::from_utf8_lossy(&ran.stdout);
            assert!(ran.status.success() && said.contains("1 passed"), "{said}");
            return;
        }
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let desk = Native::default();
            let driver = Arc::new(Driver::new(desk.clone(), HostPolicy::default()));
            let session = driver.session(Default::default());
            #[cfg(unix)]
            let parent = Some(std::os::unix::process::parent_id());
            #[cfg(not(unix))]
            let parent = None;
            for host in parent.into_iter().chain([4242]) {
                let refused = session.run(kill(host)).await;
                let Err(Refusal::Denied(reason)) = refused else {
                    panic!("ended the host {host}")
                };
                assert!(reason.contains("embeds"), "{reason}");
            }
            assert!(desk.0.ended.lock().unwrap().is_empty());
            session.run(kill(42)).await.unwrap();
        });
    }

    /// A host that must attach its rules first is never skipped.
    #[tokio::test]
    async fn a_required_hook_that_is_missing_refuses_every_action() {
        let policy = HostPolicy::parse("require_hook: true").unwrap();
        let driver = Arc::new(Driver::new(Fake::default(), policy));
        let session = driver.session(Default::default());
        let launch = || command("launch_app", json!({"name":"editor"}));
        assert!(matches!(
            session.run(launch()).await,
            Err(Refusal::Denied(_))
        ));
        driver.hook.set(Arc::new(Host::default())).ok().unwrap();
        session.run(launch()).await.unwrap();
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
