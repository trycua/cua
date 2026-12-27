// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The person at the machine comes first: yield to their input, and stop on a
//! double Escape.
//!
//! Browser commands, app launches and app exits do not compete with the person
//! for the pointer or keyboard, so only the kill switch refuses those.
//!
//! A platform adapter that can tell the person's input from the driver's own
//! feeds each physical event to a [`PreemptionController`] (macOS: a
//! listen-only event tap). The controller keeps three things:
//!
//! - **Quiet periods.** After physical pointer, keyboard or click input, an
//!   action that drives the desktop is refused until that input has been quiet
//!   for its period. Nothing is sent, and the refusal is retryable.
//! - **`interruption_revision`.** Every physical event advances it. A batch
//!   that sees it advance stops before its next step, and an action addressed
//!   by pixel is refused until its session has read the window again, because
//!   the pixels it was planned on may no longer be there.
//! - **The kill switch.** Two physical Escape presses inside the double-Escape
//!   window stop every native send that is in flight, release what the driver
//!   was holding down, and refuse further actions. A session is let through
//!   again once it has been told and has then read the window again. A request
//!   that was running stays stopped, whatever other sessions do meanwhile.
//!
//! Nothing here is on unless an adapter calls [`arm`]. A process that never
//! arms it (no permission to listen, a headless host, any platform without an
//! adapter) dispatches exactly as before.
//!
//! Events the driver posts itself carry [`AGENT_EVENT_SOURCE_USER_DATA`] and
//! are ignored, so an action never preempts itself.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, RwLock};
use std::time::Instant;

use serde_json::{json, Value};

use crate::protocol::ToolResult;

/// The tag on every input event the driver posts (macOS stores it in
/// `kCGEventSourceUserData`). A listener ignores an event that carries it.
pub const AGENT_EVENT_SOURCE_USER_DATA: i64 = i64::from_be_bytes(*b"CUA_AGNT");

/// The macOS virtual keycode of Escape (`kVK_Escape`).
pub const MACOS_KEYCODE_ESCAPE: u16 = 53;

/// Quiet period after physical pointer motion.
pub const DEFAULT_POINTER_QUIET_PERIOD_MS: u64 = 350;
/// Quiet period after physical keyboard input.
pub const DEFAULT_KEYBOARD_QUIET_PERIOD_MS: u64 = 500;
/// Quiet period after a physical click or scroll.
pub const DEFAULT_CLICK_QUIET_PERIOD_MS: u64 = 500;
/// Two Escape presses this close together are the kill switch.
pub const DEFAULT_DOUBLE_ESCAPE_WINDOW_MS: u64 = 400;

/// Sessions whose last read is remembered. Past this the oldest knowledge is
/// dropped, which only makes those sessions read again.
const MAX_TRACKED_SESSIONS: usize = 256;

const SESSIONLESS: &str = "";

/// Between the session and the connection in the name of a caller that has both.
pub(crate) const CALLER_SEPARATOR: char = '\n';

/// Milliseconds on the clock every preemption timestamp uses. Starts at 1.
pub fn monotonic_now_ms() -> u64 {
    static EPOCH: OnceLock<Instant> = OnceLock::new();
    let elapsed = EPOCH.get_or_init(Instant::now).elapsed().as_millis();
    u64::try_from(elapsed).unwrap_or(u64::MAX - 1) + 1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreemptionConfig {
    pub pointer_quiet_period_ms: u64,
    pub keyboard_quiet_period_ms: u64,
    pub click_quiet_period_ms: u64,
    pub double_escape_window_ms: u64,
}

impl Default for PreemptionConfig {
    fn default() -> Self {
        Self {
            pointer_quiet_period_ms: DEFAULT_POINTER_QUIET_PERIOD_MS,
            keyboard_quiet_period_ms: DEFAULT_KEYBOARD_QUIET_PERIOD_MS,
            click_quiet_period_ms: DEFAULT_CLICK_QUIET_PERIOD_MS,
            double_escape_window_ms: DEFAULT_DOUBLE_ESCAPE_WINDOW_MS,
        }
    }
}

/// What the person did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptionKind {
    Pointer,
    Keyboard,
    Click,
    DoubleEscape,
}

impl InterruptionKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pointer => "pointer",
            Self::Keyboard => "keyboard",
            Self::Click => "click",
            Self::DoubleEscape => "double_escape",
        }
    }
}

/// Why an action was refused. The string is the result's `code`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PreemptionReason {
    /// The person is using the machine right now. Retry after the quiet period.
    HumanPreempted,
    /// The person used the machine since this session last read the window.
    ReobserveRequired,
    /// The person pressed Escape twice.
    DoubleEscapeAbort,
}

impl PreemptionReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::HumanPreempted => "human_preempted",
            Self::ReobserveRequired => "reobserve_required_after_interruption",
            Self::DoubleEscapeAbort => "double_escape_abort",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PhysicalEventKind {
    PointerMove,
    ClickOrScroll,
    KeyDown {
        keycode: u16,
        is_autorepeat: bool,
    },
    /// A key release or a modifier change.
    KeyOther,
}

/// One input event as the adapter saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PhysicalInputEvent {
    pub kind: PhysicalEventKind,
    /// The event's source tag; [`AGENT_EVENT_SOURCE_USER_DATA`] on the
    /// driver's own events.
    pub source_user_data: i64,
    pub timestamp_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputOutcome {
    /// The driver's own event. Nothing changed.
    IgnoredAgentEvent,
    HumanInterrupted {
        interruption_revision: u64,
        kind: InterruptionKind,
        kill_switch: bool,
    },
}

/// A refused action: nothing was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreemptionNack {
    pub reason: PreemptionReason,
    pub interruption_revision: u64,
    pub interruption_kind: InterruptionKind,
    pub quiet_period_remaining_ms: u64,
}

impl PreemptionNack {
    pub fn message(&self) -> String {
        let kind = self.interruption_kind.as_str();
        match self.reason {
            PreemptionReason::HumanPreempted => format!(
                "Not done: the person at this machine is using it ({kind} input), so nothing was \
                 sent. Retry in {} ms, after reading the window again.",
                self.quiet_period_remaining_ms
            ),
            PreemptionReason::ReobserveRequired => format!(
                "Not done: the person at this machine used it ({kind} input) since the window was \
                 last read, so nothing was sent. Read the window again, then act on what it shows."
            ),
            PreemptionReason::DoubleEscapeAbort => "Not done: the person at this machine pressed \
                 Escape twice to stop the agent. Everything in flight was stopped and nothing was \
                 sent. Do not continue the task on your own: read the window again and check with \
                 the person before acting."
                .to_owned(),
        }
    }

    pub fn structured(&self) -> Value {
        json!({
            "code": self.reason.as_str(),
            "status": "refused",
            "effect": "refused",
            "retryable": self.reason != PreemptionReason::DoubleEscapeAbort,
            "interruption_revision": self.interruption_revision,
            "interruption_kind": self.interruption_kind.as_str(),
            "quiet_period_remaining_ms": self.quiet_period_remaining_ms,
        })
    }

    pub fn to_tool_result(&self) -> ToolResult {
        ToolResult::error(self.message()).with_structured(self.structured())
    }
}

/// The state machine as one reading.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreemptionSnapshot {
    pub interruption_revision: u64,
    pub last_interruption_kind: Option<InterruptionKind>,
    pub pointer_quiet_remaining_ms: u64,
    pub keyboard_quiet_remaining_ms: u64,
    pub click_quiet_remaining_ms: u64,
    pub kill_switch_engaged: bool,
    pub config: PreemptionConfig,
}

/// Whether the arguments address the screen by pixel. Such an action was
/// planned on a picture the person may since have changed.
pub fn is_coordinate_addressed(args: &Value) -> bool {
    let number = |key: &str| args.get(key).is_some_and(Value::is_number);
    [("x", "y"), ("from_x", "from_y"), ("to_x", "to_y")]
        .iter()
        .any(|(x, y)| number(x) && number(y))
}

/// What a successful read shows its caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sight {
    /// The window or desktop, which pixel actions are planned on.
    Window,
    /// A browser page, but not where its window is.
    Page,
}

impl Sight {
    /// Display geometry or the pointer position alone shows nothing, whatever
    /// else is asked for: `metadata_only` returns before any capture.
    pub(crate) fn of(tool: &str, args: &Value) -> Option<Self> {
        match tool {
            "get_window_state" | "get_desktop_state" => args
                .get("metadata_only")
                .is_none_or(Value::is_null)
                .then_some(Self::Window),
            "browser_cdp" => crate::browser::shows_page(args).then_some(Self::Page),
            _ => None,
        }
    }
}

/// Whether only the kill switch holds this call back. It may run while the
/// person uses the machine.
pub(crate) fn is_stop_only(tool: &str, args: &Value) -> bool {
    match tool {
        "browser_prepare" | "launch_app" | "kill_app" => true,
        "browser_cdp" => {
            let method = args["method"].as_str().unwrap_or_default();
            crate::browser::acts_on_page(method, &args["params"])
        }
        _ => false,
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct SessionMark {
    /// The interruption revision this session's last read was taken at.
    observed: u64,
    /// The kill-switch revision this session has been refused for.
    abort_told: u64,
    /// The kill-switch revision this session read the window again after.
    abort_cleared: u64,
}

/// What a session knew when a read of the window or a page began. Input that arrives,
/// and a stop it is told about, while the read runs are not seen by it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Observation {
    sight: Sight,
    revision: u64,
    abort_told: u64,
}

#[derive(Debug, Default)]
struct State {
    interruption_revision: u64,
    last_kind: Option<InterruptionKind>,
    pointer_quiet_until_ms: u64,
    keyboard_quiet_until_ms: u64,
    click_quiet_until_ms: u64,
    last_escape_down_ms: Option<u64>,
    /// The revision of the latest double Escape; 0 when there was none.
    abort_revision: u64,
    sessions: HashMap<String, SessionMark>,
}

impl State {
    /// The quiet period with the most time left.
    fn quiet(&self, now_ms: u64) -> Option<(InterruptionKind, u64)> {
        [
            (InterruptionKind::Pointer, self.pointer_quiet_until_ms),
            (InterruptionKind::Keyboard, self.keyboard_quiet_until_ms),
            (InterruptionKind::Click, self.click_quiet_until_ms),
        ]
        .into_iter()
        .map(|(kind, until)| (kind, until.saturating_sub(now_ms)))
        .filter(|(_, remaining)| *remaining > 0)
        .max_by_key(|(_, remaining)| *remaining)
    }

    fn mark(&self, session: Option<&str>) -> SessionMark {
        self.sessions
            .get(session.unwrap_or(SESSIONLESS))
            .copied()
            .unwrap_or_default()
    }

    fn mark_mut(&mut self, session: Option<&str>) -> &mut SessionMark {
        let key = session.unwrap_or(SESSIONLESS);
        if !self.sessions.contains_key(key) && self.sessions.len() >= MAX_TRACKED_SESSIONS {
            self.sessions.clear();
        }
        self.sessions.entry(key.to_owned()).or_default()
    }

    fn nack(
        &self,
        reason: PreemptionReason,
        kind: InterruptionKind,
        remaining: u64,
    ) -> PreemptionNack {
        PreemptionNack {
            reason,
            interruption_revision: self.interruption_revision,
            interruption_kind: kind,
            quiet_period_remaining_ms: remaining,
        }
    }

    /// Refuse a session the kill switch still holds. The refusal is
    /// remembered: it is what later lets a fresh read clear it for this
    /// session.
    fn check_stop(&mut self, session: Option<&str>) -> Result<(), PreemptionNack> {
        if self.mark(session).abort_cleared < self.abort_revision {
            let abort_revision = self.abort_revision;
            self.mark_mut(session).abort_told = abort_revision;
            return Err(self.nack(
                PreemptionReason::DoubleEscapeAbort,
                InterruptionKind::DoubleEscape,
                0,
            ));
        }
        Ok(())
    }

    /// The checks every guarded desktop action and every batch step share.
    fn admit(&mut self, session: Option<&str>, now_ms: u64) -> Result<(), PreemptionNack> {
        self.check_stop(session)?;
        if let Some((kind, remaining)) = self.quiet(now_ms) {
            return Err(self.nack(PreemptionReason::HumanPreempted, kind, remaining));
        }
        Ok(())
    }

    fn reobserve(&self) -> PreemptionNack {
        self.nack(
            PreemptionReason::ReobserveRequired,
            self.last_kind.unwrap_or(InterruptionKind::Pointer),
            0,
        )
    }
}

/// Runs when the kill switch engages, on the listener's thread: release what
/// the driver holds down.
pub type KillSwitchHook = Arc<dyn Fn() + Send + Sync>;

pub struct PreemptionController {
    config: PreemptionConfig,
    state: Mutex<State>,
    revision: AtomicU64,
    /// Set by a double Escape; cleared when a session that was told reads the
    /// window again. While set, no native send is admitted.
    kill_switch: AtomicBool,
    /// Mirrors [`State::abort_revision`] for the check before each send.
    abort_revision: AtomicU64,
    on_kill_switch: Option<KillSwitchHook>,
}

impl Default for PreemptionController {
    fn default() -> Self {
        Self::new(PreemptionConfig::default(), None)
    }
}

impl PreemptionController {
    pub fn new(config: PreemptionConfig, on_kill_switch: Option<KillSwitchHook>) -> Self {
        Self {
            config,
            state: Mutex::default(),
            revision: AtomicU64::new(0),
            kill_switch: AtomicBool::new(false),
            abort_revision: AtomicU64::new(0),
            on_kill_switch,
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn config(&self) -> PreemptionConfig {
        self.config
    }

    pub fn interruption_revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    pub fn kill_switch_engaged(&self) -> bool {
        self.kill_switch.load(Ordering::Acquire)
    }

    /// Whether there was a double Escape after `aborts_seen`, the latest one
    /// when some work began.
    fn stopped_since(&self, aborts_seen: u64) -> bool {
        self.abort_revision.load(Ordering::Acquire) > aborts_seen
    }

    /// The refusal for work that began when `aborts_seen` was the latest
    /// double Escape, once there has been a newer one.
    pub(crate) fn check_not_stopped_since(&self, aborts_seen: u64) -> Result<(), PreemptionNack> {
        if !self.stopped_since(aborts_seen) {
            return Ok(());
        }
        Err(self.lock().nack(
            PreemptionReason::DoubleEscapeAbort,
            InterruptionKind::DoubleEscape,
            0,
        ))
    }

    /// Feed one input event. The driver's own events change nothing.
    pub fn record_physical_event(&self, event: PhysicalInputEvent) -> InputOutcome {
        if event.source_user_data == AGENT_EVENT_SOURCE_USER_DATA {
            return InputOutcome::IgnoredAgentEvent;
        }
        let now = event.timestamp_ms;
        let config = self.config;
        let mut kill_switch = false;
        let outcome = {
            let mut state = self.lock();
            let kind = match event.kind {
                PhysicalEventKind::PointerMove => {
                    state.pointer_quiet_until_ms =
                        now.saturating_add(config.pointer_quiet_period_ms);
                    InterruptionKind::Pointer
                }
                PhysicalEventKind::ClickOrScroll => {
                    state.click_quiet_until_ms = now.saturating_add(config.click_quiet_period_ms);
                    InterruptionKind::Click
                }
                PhysicalEventKind::KeyDown {
                    keycode,
                    is_autorepeat,
                } => {
                    state.keyboard_quiet_until_ms =
                        now.saturating_add(config.keyboard_quiet_period_ms);
                    if keycode != MACOS_KEYCODE_ESCAPE {
                        // Escape, another key, Escape is not a double Escape.
                        state.last_escape_down_ms = None;
                    } else if !is_autorepeat {
                        // A held Escape repeats; only a second press counts.
                        let previous = state.last_escape_down_ms.replace(now);
                        kill_switch = previous.is_some_and(|previous| {
                            now >= previous && now - previous <= config.double_escape_window_ms
                        });
                        if kill_switch {
                            state.last_escape_down_ms = None;
                        }
                    }
                    if kill_switch {
                        InterruptionKind::DoubleEscape
                    } else {
                        InterruptionKind::Keyboard
                    }
                }
                PhysicalEventKind::KeyOther => {
                    state.keyboard_quiet_until_ms =
                        now.saturating_add(config.keyboard_quiet_period_ms);
                    InterruptionKind::Keyboard
                }
            };
            state.interruption_revision += 1;
            state.last_kind = Some(kind);
            let interruption_revision = state.interruption_revision;
            self.revision
                .store(interruption_revision, Ordering::Release);
            if kill_switch {
                state.abort_revision = interruption_revision;
                self.abort_revision
                    .store(interruption_revision, Ordering::Release);
                self.kill_switch.store(true, Ordering::Release);
            }
            InputOutcome::HumanInterrupted {
                interruption_revision,
                kind,
                kill_switch,
            }
        };
        // Outside the lock: the hook posts input and may take its own locks.
        if kill_switch {
            if let Some(hook) = &self.on_kill_switch {
                hook();
            }
        }
        outcome
    }

    /// Whether an action that drives the desktop may be sent now.
    pub fn check_action_at(
        &self,
        args: &Value,
        session: Option<&str>,
        now_ms: u64,
    ) -> Result<(), PreemptionNack> {
        let mut state = self.lock();
        state.admit(session, now_ms)?;
        if is_coordinate_addressed(args)
            && state.mark(session).observed < state.interruption_revision
        {
            return Err(state.reobserve());
        }
        Ok(())
    }

    pub fn check_action(&self, args: &Value, session: Option<&str>) -> Result<(), PreemptionNack> {
        self.check_action_at(args, session, monotonic_now_ms())
    }

    /// Whether an action may be sent now that only the kill switch holds back.
    pub fn check_stop(&self, session: Option<&str>) -> Result<(), PreemptionNack> {
        self.lock().check_stop(session)
    }

    /// Whether a batch that began at `batch_start_revision` may run its next
    /// step. Any interruption since then stops it, whatever the step is: the
    /// rest of the plan was made for a desktop the person has since touched.
    pub fn check_batch_step_at(
        &self,
        session: Option<&str>,
        batch_start_revision: u64,
        now_ms: u64,
    ) -> Result<(), PreemptionNack> {
        let mut state = self.lock();
        state.admit(session, now_ms)?;
        if state.interruption_revision > batch_start_revision {
            return Err(state.reobserve());
        }
        Ok(())
    }

    pub fn check_batch_step(
        &self,
        session: Option<&str>,
        batch_start_revision: u64,
    ) -> Result<(), PreemptionNack> {
        self.check_batch_step_at(session, batch_start_revision, monotonic_now_ms())
    }

    /// A read of `sight` begins for `session`.
    pub fn begin_observation(&self, session: Option<&str>, sight: Sight) -> Observation {
        let state = self.lock();
        Observation {
            sight,
            revision: state.interruption_revision,
            abort_told: state.mark(session).abort_told,
        }
    }

    /// The read that began as `observation` succeeded for `session`.
    pub fn record_observation(&self, session: Option<&str>, observation: Observation) {
        let mut state = self.lock();
        let abort_revision = state.abort_revision;
        let mark = state.mark_mut(session);
        if observation.sight == Sight::Window {
            mark.observed = mark.observed.max(observation.revision);
        }
        if abort_revision > 0
            && observation.abort_told >= abort_revision
            && observation.revision >= abort_revision
            && mark.abort_cleared < abort_revision
        {
            mark.abort_cleared = abort_revision;
            // Sends are admitted again; other sessions are still refused at
            // dispatch until they have been told and have read too.
            self.kill_switch.store(false, Ordering::Release);
        }
    }

    /// `caller` ended. One that starts later under the same name was told
    /// nothing and saw nothing.
    fn forget(&self, caller: &str) {
        self.lock().sessions.retain(|known, _| {
            known
                .strip_prefix(caller)
                .is_none_or(|rest| !rest.is_empty() && !rest.starts_with(CALLER_SEPARATOR))
        });
    }

    pub fn snapshot_at(&self, now_ms: u64) -> PreemptionSnapshot {
        let state = self.lock();
        PreemptionSnapshot {
            interruption_revision: state.interruption_revision,
            last_interruption_kind: state.last_kind,
            pointer_quiet_remaining_ms: state.pointer_quiet_until_ms.saturating_sub(now_ms),
            keyboard_quiet_remaining_ms: state.keyboard_quiet_until_ms.saturating_sub(now_ms),
            click_quiet_remaining_ms: state.click_quiet_until_ms.saturating_sub(now_ms),
            kill_switch_engaged: self.kill_switch_engaged(),
            config: self.config,
        }
    }
}

static ARMED: RwLock<Option<Arc<PreemptionController>>> = RwLock::new(None);
static EVER_ARMED: AtomicBool = AtomicBool::new(false);

/// Turn preemption on for this process. Physical input is a fact about the one
/// desktop every registry in the process shares, so there is one controller.
pub fn arm(controller: Arc<PreemptionController>) {
    *ARMED
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(controller);
    EVER_ARMED.store(true, Ordering::Release);
}

pub fn disarm() {
    *ARMED
        .write()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
}

/// Whether an adapter ever armed a controller: all that a send pays for where
/// none did.
pub(crate) fn ever_armed() -> bool {
    EVER_ARMED.load(Ordering::Acquire)
}

/// The controller, when an adapter armed one.
pub fn armed() -> Option<Arc<PreemptionController>> {
    if !ever_armed() {
        return None;
    }
    ARMED
        .read()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

/// Drop what `caller` was told and has seen, because it ended. Naming a session
/// drops it for every connection that used it.
pub fn forget_caller(caller: &str) {
    if let Some(controller) = armed() {
        controller.forget(caller);
    }
}

/// The latest double Escape, for work that starts now to be checked against;
/// 0 when there was none.
pub(crate) fn aborts_seen() -> u64 {
    armed().map_or(0, |controller| {
        controller.abort_revision.load(Ordering::Acquire)
    })
}

/// Checked immediately before each native send. A gesture in flight when the
/// kill switch engages stops at its next event; the release of a key or button
/// already down is not a send and is never vetoed here.
///
/// Work that knows the latest double Escape from when it began is stopped for
/// good by a newer one, also once the kill switch is cleared.
pub(crate) fn admit_send_since(aborts_seen: Option<u64>) -> anyhow::Result<()> {
    match armed() {
        Some(controller)
            if (controller.kill_switch_engaged()
                || aborts_seen.is_some_and(|seen| controller.stopped_since(seen)))
                && !crate::desktop_state::is_outside_stop() =>
        {
            anyhow::bail!("input interrupted: the person pressed Escape twice to stop the agent")
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    const HUMAN: i64 = 0;

    fn event(kind: PhysicalEventKind, timestamp_ms: u64) -> PhysicalInputEvent {
        PhysicalInputEvent {
            kind,
            source_user_data: HUMAN,
            timestamp_ms,
        }
    }

    fn escape(timestamp_ms: u64, is_autorepeat: bool) -> PhysicalInputEvent {
        event(
            PhysicalEventKind::KeyDown {
                keycode: MACOS_KEYCODE_ESCAPE,
                is_autorepeat,
            },
            timestamp_ms,
        )
    }

    fn key(keycode: u16, timestamp_ms: u64) -> PhysicalInputEvent {
        event(
            PhysicalEventKind::KeyDown {
                keycode,
                is_autorepeat: false,
            },
            timestamp_ms,
        )
    }

    fn pixel() -> Value {
        json!({"x": 10, "y": 20})
    }

    fn element() -> Value {
        json!({"element_token": "s1:7"})
    }

    fn read(revision: u64, abort_told: u64) -> Observation {
        Observation {
            sight: Sight::Window,
            revision,
            abort_told,
        }
    }

    #[test]
    fn the_drivers_own_tagged_events_never_preempt() {
        let controller = PreemptionController::default();
        for kind in [
            PhysicalEventKind::PointerMove,
            PhysicalEventKind::ClickOrScroll,
            PhysicalEventKind::KeyOther,
            PhysicalEventKind::KeyDown {
                keycode: MACOS_KEYCODE_ESCAPE,
                is_autorepeat: false,
            },
            PhysicalEventKind::KeyDown {
                keycode: MACOS_KEYCODE_ESCAPE,
                is_autorepeat: false,
            },
        ] {
            let outcome = controller.record_physical_event(PhysicalInputEvent {
                kind,
                source_user_data: AGENT_EVENT_SOURCE_USER_DATA,
                timestamp_ms: 1_000,
            });
            assert_eq!(outcome, InputOutcome::IgnoredAgentEvent);
        }
        assert_eq!(controller.interruption_revision(), 0);
        assert!(!controller.kill_switch_engaged());
        assert_eq!(
            controller.check_action_at(&pixel(), Some("s"), 1_000),
            Ok(())
        );
    }

    #[test]
    fn each_physical_event_advances_the_revision_and_names_its_kind() {
        let controller = PreemptionController::default();
        let kinds = [
            (PhysicalEventKind::PointerMove, InterruptionKind::Pointer),
            (PhysicalEventKind::ClickOrScroll, InterruptionKind::Click),
            (PhysicalEventKind::KeyOther, InterruptionKind::Keyboard),
        ];
        for (index, (kind, expected)) in kinds.into_iter().enumerate() {
            assert_eq!(
                controller.record_physical_event(event(kind, 1_000)),
                InputOutcome::HumanInterrupted {
                    interruption_revision: index as u64 + 1,
                    kind: expected,
                    kill_switch: false,
                }
            );
        }
        assert_eq!(controller.interruption_revision(), 3);
        assert_eq!(
            controller.snapshot_at(1_000).last_interruption_kind,
            Some(InterruptionKind::Keyboard)
        );
    }

    #[test]
    fn pointer_keyboard_and_click_quiet_periods_expire_on_their_own() {
        let controller = PreemptionController::new(
            PreemptionConfig {
                pointer_quiet_period_ms: 350,
                keyboard_quiet_period_ms: 500,
                click_quiet_period_ms: 800,
                double_escape_window_ms: 400,
            },
            None,
        );
        controller.record_physical_event(event(PhysicalEventKind::PointerMove, 1_000));
        controller.record_physical_event(key(12, 1_000));

        let at_1300 = controller.snapshot_at(1_300);
        assert_eq!(at_1300.pointer_quiet_remaining_ms, 50);
        assert_eq!(at_1300.keyboard_quiet_remaining_ms, 200);
        assert_eq!(at_1300.click_quiet_remaining_ms, 0);
        // The refusal names the input that keeps the action out longest.
        let nack = controller
            .check_action_at(&element(), Some("s"), 1_300)
            .unwrap_err();
        assert_eq!(nack.reason, PreemptionReason::HumanPreempted);
        assert_eq!(nack.interruption_kind, InterruptionKind::Keyboard);
        assert_eq!(nack.quiet_period_remaining_ms, 200);

        let at_1400 = controller.snapshot_at(1_400);
        assert_eq!(at_1400.pointer_quiet_remaining_ms, 0);
        assert_eq!(at_1400.keyboard_quiet_remaining_ms, 100);

        controller.record_physical_event(event(PhysicalEventKind::ClickOrScroll, 1_450));
        let nack = controller
            .check_action_at(&element(), Some("s"), 1_600)
            .unwrap_err();
        assert_eq!(nack.interruption_kind, InterruptionKind::Click);
        assert_eq!(nack.quiet_period_remaining_ms, 650);

        // The last period ends exactly at its deadline.
        assert!(controller
            .check_action_at(&element(), Some("s"), 2_249)
            .is_err());
        assert_eq!(
            controller.check_action_at(&element(), Some("s"), 2_250),
            Ok(())
        );
    }

    #[test]
    fn a_pixel_action_waits_for_a_fresh_read_by_its_own_session() {
        let controller = PreemptionController::default();
        controller.record_physical_event(event(PhysicalEventKind::PointerMove, 1_000));
        let revision = controller.interruption_revision();

        for args in [
            pixel(),
            json!({"from_x": 1, "from_y": 2, "to_x": 3, "to_y": 4}),
        ] {
            let nack = controller
                .check_action_at(&args, Some("a"), 5_000)
                .unwrap_err();
            assert_eq!(nack.reason, PreemptionReason::ReobserveRequired);
            assert_eq!(nack.interruption_revision, 1);
            assert_eq!(nack.quiet_period_remaining_ms, 0);
        }
        // An action bound to an element is checked against the tree elsewhere.
        assert_eq!(
            controller.check_action_at(&element(), Some("a"), 5_000),
            Ok(())
        );

        // A read taken before the interruption shows the old picture.
        controller.record_observation(Some("a"), read(revision - 1, 0));
        assert!(controller
            .check_action_at(&pixel(), Some("a"), 5_000)
            .is_err());

        controller.record_observation(
            Some("a"),
            controller.begin_observation(Some("a"), Sight::Window),
        );
        assert_eq!(
            controller.check_action_at(&pixel(), Some("a"), 5_000),
            Ok(())
        );
        // Another session, and a call with no session, saw nothing.
        assert!(controller
            .check_action_at(&pixel(), Some("b"), 5_000)
            .is_err());
        assert!(controller.check_action_at(&pixel(), None, 5_000).is_err());
    }

    #[test]
    fn a_batch_stops_at_the_first_step_after_an_interruption() {
        let controller = PreemptionController::default();
        let start = controller.interruption_revision();
        assert_eq!(
            controller.check_batch_step_at(Some("s"), start, 1_000),
            Ok(())
        );

        controller.record_physical_event(event(PhysicalEventKind::PointerMove, 1_000));
        let nack = controller
            .check_batch_step_at(Some("s"), start, 1_100)
            .unwrap_err();
        assert_eq!(nack.reason, PreemptionReason::HumanPreempted);

        // The quiet period ending does not bring the rest of the plan back.
        let nack = controller
            .check_batch_step_at(Some("s"), start, 9_000)
            .unwrap_err();
        assert_eq!(nack.reason, PreemptionReason::ReobserveRequired);

        // A batch started afterwards runs.
        let restarted = controller.interruption_revision();
        assert_eq!(
            controller.check_batch_step_at(Some("s"), restarted, 9_000),
            Ok(())
        );
    }

    #[test]
    fn a_double_escape_engages_the_kill_switch_and_runs_the_release_hook_once() {
        let released = Arc::new(AtomicUsize::new(0));
        let counter = released.clone();
        let controller = PreemptionController::new(
            PreemptionConfig::default(),
            Some(Arc::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            })),
        );

        controller.record_physical_event(escape(1_000, false));
        // Holding Escape repeats it; that is one press.
        controller.record_physical_event(escape(1_080, true));
        assert!(!controller.kill_switch_engaged());
        assert_eq!(released.load(Ordering::SeqCst), 0);

        assert_eq!(
            controller.record_physical_event(escape(1_350, false)),
            InputOutcome::HumanInterrupted {
                interruption_revision: 3,
                kind: InterruptionKind::DoubleEscape,
                kill_switch: true,
            }
        );
        assert!(controller.kill_switch_engaged());
        assert_eq!(released.load(Ordering::SeqCst), 1);

        // Long after every quiet period, and whatever the action addresses.
        for args in [pixel(), element()] {
            let nack = controller
                .check_action_at(&args, Some("s"), 60_000)
                .unwrap_err();
            assert_eq!(nack.reason, PreemptionReason::DoubleEscapeAbort);
            assert_eq!(nack.interruption_kind, InterruptionKind::DoubleEscape);
            assert!(!nack.structured()["retryable"].as_bool().unwrap());
        }
        let nack = controller
            .check_batch_step_at(Some("s"), 3, 60_000)
            .unwrap_err();
        assert_eq!(nack.reason, PreemptionReason::DoubleEscapeAbort);
    }

    #[test]
    fn the_kill_switch_holds_until_a_session_was_told_and_then_read_again() {
        let controller = PreemptionController::default();
        controller.record_physical_event(escape(1_000, false));
        controller.record_physical_event(escape(1_200, false));
        let revision = controller.interruption_revision();

        // A read by a session that was never refused does not clear it: the
        // stop has to reach the agent first.
        let untold = controller.begin_observation(Some("a"), Sight::Window);
        controller.record_observation(Some("a"), untold);
        assert!(controller.kill_switch_engaged());
        let nack = controller
            .check_action_at(&element(), Some("a"), 9_000)
            .unwrap_err();
        assert_eq!(nack.reason, PreemptionReason::DoubleEscapeAbort);

        // Told, but neither a read of the desktop before the stop nor one that
        // began before the session was told is a fresh one.
        for stale in [read(revision - 1, revision), untold] {
            controller.record_observation(Some("a"), stale);
            assert!(controller
                .check_action_at(&element(), Some("a"), 9_000)
                .is_err());
        }

        controller.record_observation(
            Some("a"),
            controller.begin_observation(Some("a"), Sight::Window),
        );
        assert!(!controller.kill_switch_engaged());
        assert_eq!(
            controller.check_action_at(&pixel(), Some("a"), 9_000),
            Ok(())
        );

        // Another session still has to be told and to read for itself.
        let nack = controller
            .check_action_at(&element(), Some("b"), 9_000)
            .unwrap_err();
        assert_eq!(nack.reason, PreemptionReason::DoubleEscapeAbort);

        // A second double Escape stops the cleared session again.
        controller.record_physical_event(escape(20_000, false));
        controller.record_physical_event(escape(20_100, false));
        assert!(controller.kill_switch_engaged());
        let nack = controller
            .check_action_at(&element(), Some("a"), 30_000)
            .unwrap_err();
        assert_eq!(nack.reason, PreemptionReason::DoubleEscapeAbort);
    }

    #[test]
    fn slow_or_broken_escape_pairs_are_not_the_kill_switch() {
        let controller = PreemptionController::default();
        // 450 ms apart with a 400 ms window.
        controller.record_physical_event(escape(1_000, false));
        controller.record_physical_event(escape(1_450, false));
        assert!(!controller.kill_switch_engaged());

        // Another key between the two presses.
        controller.record_physical_event(key(0, 1_500));
        controller.record_physical_event(escape(1_550, false));
        assert!(!controller.kill_switch_engaged());

        // The window is inclusive, and the pair is consumed: a third press
        // right after starts a new pair.
        controller.record_physical_event(escape(1_950, false));
        assert!(controller.kill_switch_engaged());
        let _ = controller.check_action_at(&element(), None, 9_000);
        controller.record_observation(None, controller.begin_observation(None, Sight::Window));
        controller.record_physical_event(escape(2_000, false));
        assert!(!controller.kill_switch_engaged());
    }

    #[test]
    fn a_refusal_says_nothing_was_sent_and_carries_its_code() {
        let controller = PreemptionController::default();
        controller.record_physical_event(event(PhysicalEventKind::ClickOrScroll, 1_000));
        let result = controller
            .check_action_at(&pixel(), Some("s"), 1_100)
            .unwrap_err()
            .to_tool_result();
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.unwrap();
        assert_eq!(structured["code"], "human_preempted");
        assert_eq!(structured["status"], "refused");
        assert_eq!(structured["retryable"], true);
        assert_eq!(structured["interruption_kind"], "click");
        assert_eq!(structured["interruption_revision"], 1);
        assert_eq!(structured["quiet_period_remaining_ms"], 400);
    }

    #[test]
    fn ending_a_session_forgets_it_for_every_connection_and_no_other_session() {
        let controller = PreemptionController::default();
        let callers = ["s", "s\nhttp-1", "s\nhttp-2", "s2", "s2\nhttp-1"];
        for caller in callers {
            controller.lock().mark_mut(Some(caller)).observed = 1;
        }
        controller.forget("s");
        let left = |caller: &str| controller.lock().sessions.contains_key(caller);
        assert_eq!(callers.map(left), [false, false, false, true, true]);
    }

    #[test]
    fn remembered_sessions_are_bounded_and_forgetting_one_only_asks_for_a_read() {
        let controller = PreemptionController::default();
        controller.record_physical_event(event(PhysicalEventKind::PointerMove, 1_000));
        controller.record_observation(Some("first"), read(1, 0));
        for index in 0..MAX_TRACKED_SESSIONS {
            controller.record_observation(Some(&format!("s{index}")), read(1, 0));
        }
        assert!(controller.lock().sessions.len() <= MAX_TRACKED_SESSIONS);
        let nack = controller
            .check_action_at(&pixel(), Some("first"), 9_000)
            .unwrap_err();
        assert_eq!(nack.reason, PreemptionReason::ReobserveRequired);
    }

    #[test]
    fn pixel_addressing_is_read_from_the_arguments() {
        assert!(is_coordinate_addressed(&json!({"x": 1, "y": 2.5})));
        assert!(is_coordinate_addressed(&json!({"from_x": 1, "from_y": 2})));
        assert!(!is_coordinate_addressed(&json!({"x": 1})));
        assert!(!is_coordinate_addressed(&json!({"x": "1", "y": "2"})));
        assert!(!is_coordinate_addressed(&json!({"element_token": "s:1"})));
    }

    #[test]
    fn a_browser_read_shows_a_page_and_only_page_reads_are_never_held_back() {
        assert_eq!(
            Sight::of("get_window_state", &json!({})),
            Some(Sight::Window)
        );
        assert_eq!(
            Sight::of("get_desktop_state", &json!({})),
            Some(Sight::Window)
        );
        assert_eq!(Sight::of("click", &json!({})), None);

        let cdp = |method: &str, params: Value| json!({"method": method, "params": params});
        for (args, sight, held_back) in [
            (
                cdp("Page.captureScreenshot", json!({})),
                Some(Sight::Page),
                false,
            ),
            (
                cdp("Accessibility.getFullAXTree", json!({})),
                Some(Sight::Page),
                false,
            ),
            (
                cdp("Runtime.evaluate", crate::browser::view_params(None)),
                Some(Sight::Page),
                false,
            ),
            (
                cdp("Runtime.evaluate", json!({"expression": "1"})),
                None,
                true,
            ),
            (cdp("DOM.getDocument", json!({})), None, false),
            (cdp("DOM.focus", json!({"nodeId": 1})), None, true),
            (cdp("Page.navigate", json!({})), None, true),
            (cdp("Page.handleJavaScriptDialog", json!({})), None, true),
            (cdp("Emulation.setPageScaleFactor", json!({})), None, true),
            (cdp("Input.insertText", json!({"text": "a"})), None, true),
            (
                cdp("Input.dispatchKeyEvent", json!({"type": "rawKeyDown"})),
                None,
                true,
            ),
            (
                cdp("Input.dispatchKeyEvent", json!({"type": "keyUp"})),
                None,
                false,
            ),
            (
                cdp("Input.dispatchMouseEvent", json!({"type": "mouseReleased"})),
                None,
                false,
            ),
            (cdp("Something.new", json!({})), None, true),
        ] {
            assert_eq!(Sight::of("browser_cdp", &args), sight, "{args}");
            assert_eq!(is_stop_only("browser_cdp", &args), held_back, "{args}");
        }
        for tool in ["browser_prepare", "launch_app", "kill_app"] {
            assert!(is_stop_only(tool, &json!({})), "{tool}");
        }
        assert!(!is_stop_only("get_browser_state", &json!({})));
    }
}
