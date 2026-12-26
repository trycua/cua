// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Session lifecycle: who holds a session id, and when its state is torn down.
//!
//! The public SDK runtime owns one shared platform registry; the cua-driver
//! daemon and every `cua-driver mcp` proxy consume that runtime downstream.
//! Every session id moves through one state machine, [`EpisodePhase`]: absent,
//! live, ending while admitted calls drain, then ended. Platforms keep their
//! own per-session state and register a callback here to drop it when the
//! session ends, so core needs no dependency on them.
//!
//! All of it lives in the [`SessionTable`], under the one lock
//! [`crate::authority`] owns.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, Instant};

use crate::authority::{sessions, settled_sessions, Revival};
use crate::session_authorization::{ConfiguredRegistry, EffectiveAuthorizationContext};

pub const DEFAULT_SESSION_IDLE_TTL: Duration = Duration::from_secs(5 * 60);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCleanupFailure {
    pub hook: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionCleanupReport {
    pub complete: bool,
    pub in_progress: bool,
    pub failures: Vec<SessionCleanupFailure>,
}

impl SessionCleanupReport {
    const COMPLETE: Self = Self {
        complete: true,
        in_progress: false,
        failures: Vec::new(),
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionDeclaration {
    StartSession,
    ImplicitFirstAction,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionEndReason {
    Explicit,
    IdleTimeout,
    ProcessExit,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureModality {
    Window,
    Desktop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionTransport {
    Cli,
    Daemon,
    McpStdio,
    McpHttp,
}

impl SessionTransport {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Daemon => "daemon",
            Self::McpStdio => "mcp_stdio",
            Self::McpHttp => "mcp_http",
        }
    }
}

/// Closed entry-surface category for one explicit session episode. This is
/// deliberately independent from transport: Python and TypeScript SDKs both
/// use the direct daemon transport, while MCP can use stdio or HTTP.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionClientKind {
    Cli,
    Direct,
    Mcp,
    PythonSdk,
    TypescriptSdk,
}

impl SessionClientKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Cli => "cli",
            Self::Direct => "direct",
            Self::Mcp => "mcp",
            Self::PythonSdk => "python_sdk",
            Self::TypescriptSdk => "typescript_sdk",
        }
    }
}

pub fn infer_transport_metadata(owner: &str) -> (SessionTransport, SessionClientKind) {
    if owner.contains(":http-") {
        (SessionTransport::McpHttp, SessionClientKind::Mcp)
    } else if owner.contains(":mcp-") {
        (SessionTransport::McpStdio, SessionClientKind::Mcp)
    } else if owner.contains(":cli-") {
        (SessionTransport::Cli, SessionClientKind::Cli)
    } else {
        (SessionTransport::Daemon, SessionClientKind::Direct)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionStartObservation {
    pub declaration: SessionDeclaration,
    pub revived: bool,
    pub transport: SessionTransport,
    pub client_kind: SessionClientKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionObservationState {
    pub ended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorThemeCategory {
    Default,
    Custom,
    Unknown,
}

/// Platform-neutral, content-free cursor state captured immediately before a
/// session's platform cleanup hooks remove the underlying cursor entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CursorOutcomeObservation {
    pub observed: bool,
    pub enabled: bool,
    /// True only when the platform render state currently reports visible
    /// pixels for this exact session cursor.
    pub visible: bool,
    pub theme: CursorThemeCategory,
    pub motion_customized: bool,
    pub active_cursor_count: usize,
}

/// Convert platform cursor fields to fixed categories without retaining any
/// raw theme identifier or motion value.
pub fn bounded_cursor_outcome(
    observed: bool,
    enabled: bool,
    visible: bool,
    theme_id: Option<&str>,
    motion_customized: bool,
    active_cursor_count: usize,
) -> CursorOutcomeObservation {
    let theme = if !observed {
        CursorThemeCategory::Unknown
    } else {
        match theme_id.map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("cua.default") => CursorThemeCategory::Default,
            Some(_) => CursorThemeCategory::Custom,
        }
    };
    CursorOutcomeObservation {
        observed,
        enabled: observed && enabled,
        visible: observed && enabled && visible,
        theme,
        motion_customized: observed && motion_customized,
        active_cursor_count,
    }
}

/// Process-local sink for bounded session telemetry.
///
/// `session_id` is supplied only so an observer can update private in-memory
/// state. Implementations must never serialize, hash, log, or otherwise export
/// it. The observation structs and completion outcome contain the complete
/// allowlisted telemetry boundary.
pub trait SessionObserver: Send + Sync + 'static {
    fn on_session_started(&self, session_id: &str, observation: SessionStartObservation);
    fn on_tool_completed(
        &self,
        session_id: &str,
        transport: SessionTransport,
        computer_action: bool,
        capture_modality: Option<CaptureModality>,
        outcome: &crate::server::ToolCompletionObservation,
    );
    fn on_session_ended(
        &self,
        session_id: &str,
        reason: SessionEndReason,
        cursor: Option<CursorOutcomeObservation>,
    );
}

type CursorOutcomeReader = Arc<dyn Fn(&str) -> CursorOutcomeObservation + Send + Sync>;
type RecordingStateReader = Arc<dyn Fn(&str) -> bool + Send + Sync>;
type ReviveHook = Arc<dyn Fn(&str) + Send + Sync>;
type EndCallback = Arc<dyn Fn(&str) -> Result<(), String> + Send + Sync>;
pub(crate) type GrantChangeHook = Arc<dyn Fn() + Send + Sync>;

/// One named cleanup callback, run when a session ends.
#[derive(Clone)]
struct EndHook {
    name: String,
    run: EndCallback,
}

/// A process-wide callback a platform or runtime registered.
enum SessionHook {
    CursorOutcome(CursorOutcomeReader),
    RecordingState(RecordingStateReader),
    End(EndHook),
    Revive(ReviveHook),
    GrantChange(GrantChangeHook),
}

/// Keeps one process-wide callback registered; dropping it removes the
/// callback, so create/shutdown cycles never accumulate stale ones.
#[must_use]
pub struct HookRegistration(u64);

impl HookRegistration {
    fn add(hook: SessionHook) -> Self {
        let mut table = sessions();
        let id = table.next_id();
        table.hooks.push((id, hook));
        Self(id)
    }
}

impl Drop for HookRegistration {
    fn drop(&mut self) {
        let mut table = sessions();
        let index = table.hooks.iter().position(|(id, _)| *id == self.0);
        let removed = index.map(|index| table.hooks.remove(index));
        // What the callback captured may itself use the session table.
        drop(table);
        drop(removed);
    }
}

/// Install the process's telemetry sink. The first one stays.
pub fn set_session_observer(observer: Arc<dyn SessionObserver>) -> bool {
    let mut table = sessions();
    let first = table.observer.is_none();
    if first {
        table.observer = Some(observer);
    }
    first
}

fn observer() -> Option<Arc<dyn SessionObserver>> {
    sessions().observer.clone()
}

/// Register the platform's bounded cursor-state reader. The raw session key is
/// used only for the synchronous process-local lookup; the callback returns a
/// struct that cannot contain raw cursor values.
pub fn register_scoped_cursor_outcome_reader(reader: CursorOutcomeReader) -> HookRegistration {
    HookRegistration::add(SessionHook::CursorOutcome(reader))
}

pub fn register_scoped_recording_state_reader(reader: RecordingStateReader) -> HookRegistration {
    HookRegistration::add(SessionHook::RecordingState(reader))
}

fn cursor_readers() -> Vec<CursorOutcomeReader> {
    sessions().hooks(|hook| match hook {
        SessionHook::CursorOutcome(reader) => Some(reader.clone()),
        _ => None,
    })
}

pub fn cursor_visible(session_id: &str) -> bool {
    cursor_readers().iter().any(|read| read(session_id).visible)
}

pub fn recording_active(session_id: &str) -> bool {
    let readers = sessions().hooks(|hook| match hook {
        SessionHook::RecordingState(reader) => Some(reader.clone()),
        _ => None,
    });
    readers.iter().any(|read| read(session_id))
}

/// Register a callback invoked with the runtime-private session id whenever a
/// session ends, for the life of the process. It may see an id it never knew
/// and must treat that as a no-op.
pub fn register_session_end_hook(hook: impl Fn(&str) + Send + Sync + 'static) {
    std::mem::forget(register_scoped_session_end_hook(hook));
}

/// Register a runtime-owned cleanup hook. Dropping the returned guard removes
/// the callback, preventing create/shutdown cycles from accumulating stale
/// platform and browser hooks.
pub fn register_scoped_session_end_hook(
    hook: impl Fn(&str) + Send + Sync + 'static,
) -> HookRegistration {
    register_scoped_fallible_session_end_hook("session_state", move |session_id| {
        hook(session_id);
        Ok(())
    })
}

/// Register a named cleanup hook whose failure is retained for bounded retry.
/// A successful hook is never run twice for the same lifecycle episode.
pub fn register_scoped_fallible_session_end_hook(
    name: impl Into<String>,
    hook: impl Fn(&str) -> Result<(), String> + Send + Sync + 'static,
) -> HookRegistration {
    HookRegistration::add(SessionHook::End(EndHook {
        name: name.into(),
        run: Arc::new(hook),
    }))
}

/// Register a runtime-owned callback for a successful revival, and for an
/// ended id whose tombstone is forgotten once its owner transport is gone.
/// Either way the id is no longer ended. Dropping the returned guard removes
/// the callback.
pub fn register_scoped_session_revive_hook(
    hook: impl Fn(&str) + Send + Sync + 'static,
) -> HookRegistration {
    HookRegistration::add(SessionHook::Revive(Arc::new(hook)))
}

/// Register a runtime-owned callback invoked whenever the process's grant
/// store changes. Dropping the returned guard removes the callback.
pub(crate) fn register_grant_change_hook(
    hook: impl Fn() + Send + Sync + 'static,
) -> HookRegistration {
    HookRegistration::add(SessionHook::GrantChange(Arc::new(hook)))
}

#[doc(hidden)]
pub fn session_end_hook_count() -> usize {
    sessions().end_hooks().len()
}

/// Run every revive hook for `ids`, and hold off every end until the returned
/// [`Revival`] drops: a racing end then cleans up after the hooks, never
/// before a late one. The table lock itself is released first, so a hook may
/// still read session state.
fn run_revive_hooks(table: MutexGuard<'static, SessionTable>, ids: &[impl AsRef<str>]) -> Revival {
    let hooks = table.hooks(|hook| match hook {
        SessionHook::Revive(hook) => Some(hook.clone()),
        _ => None,
    });
    let revival = Revival::begin(table);
    for id in ids {
        for hook in &hooks {
            hook(id.as_ref());
        }
    }
    revival
}

/// Private per-call context. The raw caller session id never crosses into a
/// serialized observation; it is retained only until the bounded completion
/// callback updates the process-local aggregate.
pub struct SessionToolContext {
    session_id: String,
    transport: SessionTransport,
    computer_action: bool,
    capture_modality: Option<CaptureModality>,
}

impl SessionToolContext {
    pub fn complete(self, outcome: &crate::server::ToolCompletionObservation) {
        if let Some(observer) = observer() {
            observer.on_tool_completed(
                &self.session_id,
                self.transport,
                self.computer_action,
                self.capture_modality,
                outcome,
            );
        }
    }
}

/// Identity of one lifecycle episode. Every new episode of a session id,
/// including a revival or a recreation by the owner's next call, gets a
/// larger one, so state approved in one episode can tell it is not the next.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EpisodeId(u64);

/// Where a session id's lifecycle stands, as [`episode_status`] reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EpisodeStatus {
    /// No episode has been recorded for the id.
    Absent,
    /// The episode admits calls.
    Live(EpisodeId),
    /// An end was requested and waits for in-flight calls.
    Ending(EpisodeId),
    /// The episode has ended.
    Ended(EpisodeId),
}

/// One session id's current episode.
struct Episode {
    id: EpisodeId,
    phase: EpisodePhase,
}

enum EpisodePhase {
    Live(LiveEpisode),
    /// An end arrived while calls were in flight. New calls are refused, and
    /// the last call to finish completes the end.
    Ending {
        live: LiveEpisode,
        reason: SessionEndReason,
        /// Whether an `end_session` asked for it. A transport close or the
        /// idle sweep never sets it, whatever its reason.
        explicit: bool,
    },
    /// The tombstone runs each cleanup hook once however often the session is
    /// ended, and guards against resurrection: later calls on the id are
    /// refused, so a stray late action cannot recreate session-owned state,
    /// except as [`SessionTable::claim`] allows. It is forgotten only when its
    /// absence admits exactly what it admits (see
    /// [`SessionTable::is_released_tombstone`]), so an ended id is never
    /// treated as never-ended by a transport that can still reach it.
    Ended {
        by: EndedBy,
        /// The transport that held the episode. `None` only for an end of an
        /// id no transport had claimed.
        owner: Option<String>,
        /// Hooks still to run; `None` once every one has succeeded.
        cleanup: Option<Cleanup>,
    },
}

#[derive(Debug, Clone)]
struct LiveEpisode {
    public_label: Option<String>,
    implicit: bool,
    owner_transport: String,
    transport: SessionTransport,
    client_kind: SessionClientKind,
    started_at: Instant,
    /// Last use. Admission, declaration and dispatch completion stamp it
    /// with `Instant::now()` while holding the table lock, so stamps only
    /// move forward and the idle sweep reads it with `in_flight` in one
    /// critical section.
    last_activity: Instant,
    /// Trusted host override. Ordinary sessions use the runtime sweep's
    /// default TTL so tests and process-level configuration can still supply
    /// that fallback.
    idle_ttl: Option<Duration>,
    in_flight: usize,
}

/// What ended an episode, as later claims on its id see it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndedBy {
    /// `end_session` (the tool or an operator revocation). Ordinary calls
    /// stay refused until a `start_session`, also after the owner transport
    /// closes.
    Explicit,
    /// The idle sweep. The episode is dormant: its owner's next call starts
    /// a new one, and a later terminal end runs cleanup again with its own
    /// reason.
    Idle,
    /// The owner transport closed, or any other end that was neither
    /// explicit nor idle. Once the owner has closed, the label is released
    /// to other transports.
    TransportClosed,
}

/// The unfinished cleanup of one ended episode.
struct Cleanup {
    reason: SessionEndReason,
    remaining: Vec<EndHook>,
    failures: Vec<SessionCleanupFailure>,
    /// One caller has taken `remaining` and is running it.
    running: bool,
}

impl Cleanup {
    fn report(&self) -> SessionCleanupReport {
        SessionCleanupReport {
            complete: !self.running && self.remaining.is_empty(),
            in_progress: self.running,
            failures: self.failures.clone(),
        }
    }
}

/// Everything that changes while the process serves calls, under one lock.
#[derive(Default)]
pub(crate) struct SessionTable {
    episodes: HashMap<String, Episode>,
    /// Owner transports whose connection has closed
    /// ([`end_sessions_for_owner`]), with when. Their labels are released:
    /// another transport's next call starts a fresh episode instead of
    /// inheriting a refusal it cannot recover from, and its `start_session`
    /// claims a label ended with `end_session`. The closed owner itself stays
    /// refused on every label, so a late call from the dead connection
    /// neither resurrects nor binds one. An owner is forgotten once no
    /// labelled episode names it and [`CLOSED_OWNER_GRACE`] has passed since
    /// its close.
    closed_transports: HashMap<String, Instant>,
    /// Runtime generations that have received terminal revoke-all.
    ///
    /// This latch is intentionally independent of grants and public session
    /// labels. Once set, every later dispatch owned by the same runtime
    /// generation fails closed until that runtime is destroyed.
    suspended_runtime_scopes: HashSet<String>,
    /// Contexts trusted hosts delegated, until each is revoked or found
    /// expired.
    pub(crate) delegated: Vec<Arc<EffectiveAuthorizationContext>>,
    /// The process registry, once a call or status read has needed it.
    pub(crate) registry: Option<ConfiguredRegistry>,
    /// In-memory startup and live runtime grants (never persisted to disk).
    pub(crate) grants: crate::authorization::GrantStore,
    hooks: Vec<(u64, SessionHook)>,
    observer: Option<Arc<dyn SessionObserver>>,
    /// Revive hooks are running; see [`settled_sessions`].
    pub(crate) reviving: bool,
    /// The last id given to an episode or a hook.
    last_id: u64,
}

/// How long a closed transport that no label names stays refused. A call it
/// sent before closing is already being read or dispatched when the close
/// lands, so it arrives well within one idle TTL.
const CLOSED_OWNER_GRACE: Duration = DEFAULT_SESSION_IDLE_TTL;

/// What a claim on a session id would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Claimed {
    /// No episode exists; the claim starts one.
    Fresh,
    /// The claimant already holds the live episode.
    Held,
    /// The episode has ended and the claim starts a new one, once its
    /// cleanup has finished.
    Replaces,
}

/// How a session id is being claimed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Claim {
    /// An ordinary session-requiring call.
    Call,
    /// `start_session`.
    Start,
}

/// Who claims a session id, and what a new episode would record about them.
#[derive(Debug, Clone, Copy)]
pub(crate) struct SessionClaim<'a> {
    session: &'a str,
    public_label: Option<&'a str>,
    owner: &'a str,
    implicit: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
    idle_ttl: Option<Duration>,
}

impl<'a> SessionClaim<'a> {
    /// A claim whose transport is the one its owner id names, implicit when
    /// the caller gave no label.
    pub(crate) fn new(
        session: &'a str,
        public_label: Option<&'a str>,
        owner: &'a str,
        idle_ttl: Option<Duration>,
    ) -> Self {
        let (transport, client_kind) = infer_transport_metadata(owner);
        Self {
            session,
            public_label,
            owner,
            implicit: public_label.is_none(),
            transport,
            client_kind,
            idle_ttl,
        }
    }
}

impl Episode {
    fn live(&self) -> Option<&LiveEpisode> {
        match &self.phase {
            EpisodePhase::Live(live) | EpisodePhase::Ending { live, .. } => Some(live),
            EpisodePhase::Ended { .. } => None,
        }
    }

    fn live_mut(&mut self) -> Option<&mut LiveEpisode> {
        match &mut self.phase {
            EpisodePhase::Live(live) | EpisodePhase::Ending { live, .. } => Some(live),
            EpisodePhase::Ended { .. } => None,
        }
    }

    fn status(&self) -> EpisodeStatus {
        match self.phase {
            EpisodePhase::Live(_) => EpisodeStatus::Live(self.id),
            EpisodePhase::Ending { .. } => EpisodeStatus::Ending(self.id),
            EpisodePhase::Ended { .. } => EpisodeStatus::Ended(self.id),
        }
    }

    fn is_dormant(&self) -> bool {
        matches!(
            self.phase,
            EpisodePhase::Ended {
                by: EndedBy::Idle,
                ..
            }
        )
    }

    /// The transport that holds or last held the episode.
    fn owner(&self) -> Option<&str> {
        match &self.phase {
            EpisodePhase::Live(live) | EpisodePhase::Ending { live, .. } => {
                Some(&live.owner_transport)
            }
            EpisodePhase::Ended { owner, .. } => owner.as_deref(),
        }
    }

    /// Defer an end until the in-flight calls finish. A terminal end
    /// overrides a pending idle end, which would keep the session's launch
    /// records.
    fn defer_end(&mut self, end: &End<'_>) {
        match &mut self.phase {
            EpisodePhase::Live(live) => {
                self.phase = EpisodePhase::Ending {
                    live: live.clone(),
                    reason: end.reason,
                    explicit: end.explicit,
                };
            }
            EpisodePhase::Ending {
                reason, explicit, ..
            } => {
                if *reason == SessionEndReason::IdleTimeout {
                    *reason = end.reason;
                }
                *explicit |= end.explicit;
            }
            EpisodePhase::Ended { .. } => {}
        }
    }
}

impl SessionTable {
    fn next_id(&mut self) -> u64 {
        self.last_id += 1;
        self.last_id
    }

    /// The registered callbacks `pick` selects, oldest first. Callers run them
    /// after releasing the table.
    fn hooks<T>(&self, pick: impl Fn(&SessionHook) -> Option<T>) -> Vec<T> {
        self.hooks
            .iter()
            .filter_map(|(_, hook)| pick(hook))
            .collect()
    }

    fn end_hooks(&self) -> Vec<EndHook> {
        self.hooks(|hook| match hook {
            SessionHook::End(hook) => Some(hook.clone()),
            _ => None,
        })
    }

    pub(crate) fn grant_change_hooks(&self) -> Vec<GrantChangeHook> {
        self.hooks(|hook| match hook {
            SessionHook::GrantChange(hook) => Some(hook.clone()),
            _ => None,
        })
    }

    pub(crate) fn is_suspended(&self, runtime_scope: &str) -> bool {
        self.suspended_runtime_scopes.contains(runtime_scope)
    }

    fn is_closed(&self, owner_transport: &str) -> bool {
        self.closed_transports.contains_key(owner_transport)
    }

    fn live(&self, session_id: &str) -> Option<&LiveEpisode> {
        self.episodes.get(session_id)?.live()
    }

    fn status(&self, session_id: &str) -> EpisodeStatus {
        self.episodes
            .get(session_id)
            .map_or(EpisodeStatus::Absent, Episode::status)
    }

    fn is_ended(&self, session_id: &str) -> bool {
        matches!(self.status(session_id), EpisodeStatus::Ended(_))
    }

    /// The unfinished cleanup of an ended session; `None` when there is none
    /// to run.
    fn cleanup(&self, session_id: &str) -> Option<&Cleanup> {
        match &self.episodes.get(session_id)?.phase {
            EpisodePhase::Ended { cleanup, .. } => cleanup.as_ref(),
            _ => None,
        }
    }

    fn cleanup_mut(&mut self, session_id: &str) -> Option<&mut Option<Cleanup>> {
        match &mut self.episodes.get_mut(session_id)?.phase {
            EpisodePhase::Ended { cleanup, .. } if cleanup.is_some() => Some(cleanup),
            _ => None,
        }
    }

    /// The one check admission and revival share: whether `owner_transport`
    /// may use `session_id` for `claim`, and what that would do.
    ///
    /// A suspended runtime claims nothing. A closed transport binds no label
    /// again, even with a call it sent before the close; its own unnamed id is
    /// judged like any other. A live episode belongs to its owner. An ended
    /// one is claimed:
    /// - by its owner's next call, when the idle sweep ended it;
    /// - by another transport's next call, when its owner has closed and it
    ///   was not ended with `end_session`;
    /// - by its owner's `start_session`, or another transport's once the
    ///   owner has closed. An end that recorded no owner is claimed only
    ///   where the owner key and id coincide.
    fn claim(
        &self,
        session_id: &str,
        owner_transport: &str,
        claim: Claim,
    ) -> Result<Claimed, DispatchRefusal> {
        if !is_trackable(session_id) {
            return Err(DispatchRefusal::Ended);
        }
        if split_runtime_id(session_id).is_some_and(|(scope, _)| self.is_suspended(scope)) {
            return Err(DispatchRefusal::Suspended);
        }
        if session_id != owner_transport && self.is_closed(owner_transport) {
            return Err(DispatchRefusal::TransportClosed);
        }
        let Some(episode) = self.episodes.get(session_id) else {
            return Ok(Claimed::Fresh);
        };
        let (by, owner) = match &episode.phase {
            EpisodePhase::Live(live) | EpisodePhase::Ending { live, .. }
                if live.owner_transport != owner_transport =>
            {
                return Err(DispatchRefusal::OwnedByOtherTransport(live.transport));
            }
            EpisodePhase::Ending { .. } => return Err(DispatchRefusal::Ending),
            EpisodePhase::Live(_) => return Ok(Claimed::Held),
            EpisodePhase::Ended { by, owner, .. } => (*by, owner.as_deref()),
        };
        let released = owner.is_some_and(|owner| {
            owner != session_id && owner != owner_transport && self.is_closed(owner)
        });
        let claimable = match claim {
            Claim::Call => {
                (by == EndedBy::Idle && owner == Some(owner_transport))
                    || (released && by != EndedBy::Explicit)
            }
            // A closed owner reaching here is on its own unnamed id.
            Claim::Start => match owner {
                Some(owner) if owner == owner_transport => true,
                Some(_) => released,
                None => owner_transport == session_id,
            },
        };
        if claimable {
            Ok(Claimed::Replaces)
        } else {
            Err(DispatchRefusal::Ended)
        }
    }

    /// Complete a claim [`SessionTable::claim`] allowed: refresh the held
    /// episode, or start a new one bound to the claimant.
    fn bind(&mut self, claimed: Claimed, claim: &SessionClaim<'_>) -> &mut LiveEpisode {
        let now = Instant::now();
        if claimed != Claimed::Held {
            let id = EpisodeId(self.next_id());
            let phase = EpisodePhase::Live(LiveEpisode {
                public_label: claim.public_label.map(str::to_owned),
                implicit: claim.implicit,
                owner_transport: claim.owner.to_owned(),
                transport: claim.transport,
                client_kind: claim.client_kind,
                started_at: now,
                last_activity: now,
                idle_ttl: None,
                in_flight: 0,
            });
            self.episodes
                .insert(claim.session.to_owned(), Episode { id, phase });
        }
        let live = self
            .episodes
            .get_mut(claim.session)
            .and_then(Episode::live_mut)
            .expect("a bound episode is live");
        live.idle_ttl = claim.idle_ttl.or(live.idle_ttl);
        live.last_activity = now;
        live
    }

    /// Whether `episode`, the one recorded for `id`, is ended and its absence
    /// would admit exactly the claims its presence does, for every transport
    /// that can still reach the daemon. That holds once the episode's owner
    /// transport has closed, [`CLOSED_OWNER_GRACE`] has passed since (the same
    /// boundary after which [`forget_closed_owners`] stops refusing that
    /// owner), and the episode's cleanup has finished, for a label not ended
    /// with `end_session`: [`SessionTable::claim`] already releases it to
    /// every other transport, as absence would.
    ///
    /// A label ended with `end_session` stays: other transports' ordinary
    /// calls on it are refused until a `start_session`, and absence would
    /// admit them. So does the closed owner's own unnamed id, which another
    /// transport can still name as a public `session` label and which is
    /// never released, and every episode a live or recently closed owner
    /// holds or held.
    fn is_released_tombstone(&self, id: &str, episode: &Episode, now: Instant) -> bool {
        match &episode.phase {
            EpisodePhase::Ended {
                by,
                owner: Some(owner),
                cleanup: None,
            } => {
                owner != id
                    && *by != EndedBy::Explicit
                    && self
                        .closed_transports
                        .get(owner)
                        .is_some_and(|closed_at| past_grace(*closed_at, now))
            }
            _ => false,
        }
    }

    /// Ids of the episodes that pass `keep`.
    fn ids(&self, keep: impl Fn(&str, &Episode) -> bool) -> Vec<String> {
        self.episodes
            .iter()
            .filter(|(id, episode)| keep(id, episode))
            .map(|(id, _)| id.clone())
            .collect()
    }
}

fn past_grace(closed_at: Instant, now: Instant) -> bool {
    now.saturating_duration_since(closed_at) >= CLOSED_OWNER_GRACE
}

/// Forget closed owners in `closed` past [`CLOSED_OWNER_GRACE`] that no
/// labelled episode in `episodes`, live or ended, names. It takes the two maps
/// so a test can prune its own copy instead of the process-global set that
/// parallel tests share.
fn forget_closed_owners(
    episodes: &HashMap<String, Episode>,
    closed: &mut HashMap<String, Instant>,
    now: Instant,
) {
    if !closed.values().any(|closed_at| past_grace(*closed_at, now)) {
        return;
    }
    let named = episodes
        .iter()
        .filter_map(|(id, episode)| episode.owner().filter(|owner| *owner != id.as_str()))
        .collect::<HashSet<_>>();
    closed
        .retain(|owner, closed_at| !past_grace(*closed_at, now) || named.contains(owner.as_str()));
}

#[derive(Debug, Clone)]
pub struct LifecycleSessionSnapshot {
    pub runtime_id: String,
    pub public_label: Option<String>,
    pub implicit: bool,
    pub transport: SessionTransport,
    pub client_kind: SessionClientKind,
    pub owner_transport: String,
    pub ending: bool,
    pub started_for: Duration,
    pub idle: Duration,
    pub idle_ttl: Duration,
    pub expires_in: Duration,
}

/// Why the lifecycle did not admit a call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DispatchRefusal {
    /// The lifecycle episode has ended and this call may not start a new one.
    Ended,
    /// The ended episode's cleanup has not finished yet.
    CleanupIncomplete,
    /// The episode is live and held by another transport, of this kind.
    OwnedByOtherTransport(SessionTransport),
    /// The episode is waiting for in-flight calls before it ends.
    Ending,
    /// The calling transport has closed, and binds no label again.
    TransportClosed,
    /// The session's runtime received a revoke-all.
    Suspended,
}

impl DispatchRefusal {
    pub fn message(self) -> &'static str {
        match self {
            Self::Ended => {
                "session has ended; call start_session to start it again, or use a new session label"
            }
            Self::CleanupIncomplete => "session cleanup is incomplete; retry the call",
            Self::OwnedByOtherTransport(_) | Self::TransportClosed => {
                "session is not available to this transport"
            }
            Self::Ending => "session is ending; use a new session label",
            Self::Suspended => {
                "authorization for this Cua runtime has been suspended by revoke-all; do not work around it, ask the user before continuing"
            }
        }
    }
}

/// One admitted call's hold on its session. No end, idle or explicit,
/// completes while it is alive. Dropping it refreshes the idle clock and, when
/// it was the last one, completes any end that arrived meanwhile.
#[must_use]
pub struct CallLease {
    session_id: String,
}

impl CallLease {
    /// Whether an end arrived after the call was admitted.
    pub(crate) fn is_ending(&self) -> bool {
        is_session_ending(&self.session_id)
    }
}

impl Drop for CallLease {
    fn drop(&mut self) {
        let (reason, explicit, owner) = {
            let mut table = sessions();
            let Some(episode) = table.episodes.get_mut(&self.session_id) else {
                return;
            };
            let Some(live) = episode.live_mut() else {
                return;
            };
            live.in_flight = live.in_flight.saturating_sub(1);
            live.last_activity = Instant::now();
            match &episode.phase {
                EpisodePhase::Ending {
                    live,
                    reason,
                    explicit,
                } if live.in_flight == 0 => (*reason, *explicit, live.owner_transport.clone()),
                _ => return,
            }
        };
        // Bound to this episode's owner: if another end and a new owner's
        // claim land before this finish, the new episode is left alone.
        finish_session_end(
            &self.session_id,
            End {
                explicit,
                bound_to: Some(&owner),
                ..End::because(reason)
            },
        );
    }
}

/// Admit one call: decide and bind in one critical section, so an end cannot
/// land between the check and the binding and leave an ended id silently
/// recreated. Returns the lease, and whether the call replaced an ended
/// episode.
///
/// A session reclaimed by the idle sweep, named or unnamed, starts a new
/// episode on its owner's next call instead of refusing every later call, and
/// so does a label whose owner transport has closed, for any other transport,
/// unless the label was ended with `end_session`. Its cleanup finishes first,
/// so snapshots, element tokens, grants, and recordings from the ended episode
/// stay retired.
fn claim_episode(
    claim: &SessionClaim<'_>,
    kind: Claim,
) -> Result<(Option<CallLease>, bool), DispatchRefusal> {
    let claimed = sessions().claim(claim.session, claim.owner, kind)?;
    if claimed == Claimed::Replaces && !retry_session_cleanup(claim.session).complete {
        return Err(DispatchRefusal::CleanupIncomplete);
    }
    let mut table = sessions();
    let claimed = table.claim(claim.session, claim.owner, kind)?;
    let replaced = claimed == Claimed::Replaces;
    // A terminal end that has started its cleanup cannot be overtaken by a
    // revival whose new launches that cleanup would then erase.
    if replaced && table.cleanup(claim.session).is_some() {
        return Err(DispatchRefusal::CleanupIncomplete);
    }
    let live = table.bind(claimed, claim);
    let lease = (kind == Claim::Call).then(|| {
        live.in_flight += 1;
        CallLease {
            session_id: claim.session.to_owned(),
        }
    });
    drop(table);
    if replaced {
        // Platform overlays keep their own late-command tombstones; clear
        // them, unless an end already reached the new episode.
        let table = settled_sessions();
        if matches!(
            table.episodes.get(claim.session).map(|episode| &episode.phase),
            Some(EpisodePhase::Live(live)) if live.owner_transport == claim.owner
        ) {
            drop(run_revive_hooks(table, &[claim.session]));
        }
    }
    Ok((lease, replaced))
}

/// Admit one session-requiring call; see [`crate::authority::enter_call`].
pub(crate) fn begin_call(claim: &SessionClaim<'_>) -> Result<CallLease, DispatchRefusal> {
    let (lease, _) = claim_episode(claim, Claim::Call)?;
    Ok(lease.expect("a call claim takes a lease"))
}

/// Hold a session for work that outlives or runs outside the registry's own
/// dispatch, with the caller's transport given explicitly.
pub fn begin_session_dispatch(
    session_id: &str,
    public_label: Option<&str>,
    owner_transport: &str,
    implicit: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
) -> Result<CallLease, DispatchRefusal> {
    begin_call(&SessionClaim {
        session: session_id,
        public_label,
        owner: owner_transport,
        implicit,
        transport,
        client_kind,
        idle_ttl: None,
    })
}

/// Declare a session without running a call in it.
pub fn activate_session(
    session_id: &str,
    public_label: Option<&str>,
    owner_transport: &str,
    implicit: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
) -> Result<(), DispatchRefusal> {
    begin_session_dispatch(
        session_id,
        public_label,
        owner_transport,
        implicit,
        transport,
        client_kind,
    )
    .map(drop)
}

/// `start_session`: atomically declare or revive an episode for one
/// authenticated transport. Returns whether it revived an ended one. A public
/// label is never proof that a new transport owns a prior episode, so nobody
/// can claim a recycled label between its revival and its binding.
pub(crate) fn start_session(claim: &SessionClaim<'_>) -> Result<bool, DispatchRefusal> {
    claim_episode(claim, Claim::Start).map(|(_, revived)| revived)
}

pub fn session_snapshot(
    session_id: &str,
    owner_transport: &str,
    ttl: Duration,
) -> Option<LifecycleSessionSnapshot> {
    let table = sessions();
    let episode = table.episodes.get(session_id)?;
    episode
        .live()
        .filter(|live| live.owner_transport == owner_transport)
        .map(|live| snapshot_of(session_id, episode, live, ttl))
}

fn snapshot_of(
    session_id: &str,
    episode: &Episode,
    live: &LiveEpisode,
    ttl: Duration,
) -> LifecycleSessionSnapshot {
    let idle = live.last_activity.elapsed();
    let idle_ttl = live.idle_ttl.unwrap_or(ttl);
    LifecycleSessionSnapshot {
        runtime_id: session_id.to_owned(),
        public_label: live.public_label.clone(),
        implicit: live.implicit,
        transport: live.transport,
        client_kind: live.client_kind,
        owner_transport: live.owner_transport.clone(),
        ending: matches!(episode.phase, EpisodePhase::Ending { .. }),
        started_for: live.started_at.elapsed(),
        idle,
        idle_ttl,
        expires_in: idle_ttl.saturating_sub(idle),
    }
}

pub fn list_session_snapshots(
    owner_transport: &str,
    ttl: Duration,
) -> Vec<LifecycleSessionSnapshot> {
    snapshots_matching(ttl, |_, live| live.owner_transport == owner_transport)
}

/// Trusted local-host view scoped to one runtime generation. This is not used
/// by agent tools; the operator adapter applies redaction before serialization.
pub fn list_session_snapshots_with_prefix(
    runtime_prefix: &str,
    ttl: Duration,
) -> Vec<LifecycleSessionSnapshot> {
    snapshots_matching(ttl, |id, _| id.starts_with(runtime_prefix))
}

fn snapshots_matching(
    ttl: Duration,
    keep: impl Fn(&str, &LiveEpisode) -> bool,
) -> Vec<LifecycleSessionSnapshot> {
    let table = sessions();
    let mut live = table
        .episodes
        .iter()
        .filter_map(|(id, episode)| Some((id, episode, episode.live()?)))
        .filter(|(id, _, live)| keep(id, live))
        .collect::<Vec<_>>();
    live.sort_by_key(|(id, _, live)| (live.started_at, *id));
    live.into_iter()
        .map(|(id, episode, live)| snapshot_of(id, episode, live, ttl))
        .collect()
}

/// Where `session_id`'s lifecycle stands. Protected-resource grants use it to
/// stay inside the episode they were approved in.
pub fn episode_status(session_id: &str) -> EpisodeStatus {
    sessions().status(session_id)
}

/// Whether `session_id`'s episode has ended. The platform overlays keep their
/// own render-side tombstone keyed on the same id.
pub fn is_session_ended(session_id: &str) -> bool {
    sessions().is_ended(session_id)
}

/// Whether termination has been requested for a runtime-private lifecycle.
///
/// Long-running adapters may use this to relinquish held input before their
/// lease drops. Cleanup hooks still run only after admitted work has
/// unwound. This read-only cancellation signal neither grants authority nor
/// revives a session; callers must use the registry's private id, not a label.
pub fn is_session_ending(session_id: &str) -> bool {
    matches!(
        episode_status(session_id),
        EpisodeStatus::Ending(_) | EpisodeStatus::Ended(_)
    )
}

/// Whether `owner_transport`'s next session-requiring call recreates the
/// ended lifecycle id instead of being refused: a session of that transport,
/// named or unnamed, reclaimed only by the idle sweep, or, for any other
/// transport, a label whose owner transport has since closed and that was
/// not ended with `end_session`, including one whose tombstone has since
/// been forgotten. Every other ended id returns `false`, including a label
/// ended with `end_session` (only `start_session` claims it) and every call
/// from a closed transport on a label.
pub fn recreates_on_next_call(session_id: &str, owner_transport: &str) -> bool {
    matches!(
        sessions().claim(session_id, owner_transport, Claim::Call),
        Ok(Claimed::Replaces | Claimed::Fresh)
    )
}

/// Why `owner_transport`'s call on an ended session is refused, or `None` when
/// the session has not ended or the call would recreate it. The same check
/// admission applies, for callers that refuse before reaching it.
pub(crate) fn ended_call_refusal(
    session_id: &str,
    owner_transport: &str,
) -> Option<DispatchRefusal> {
    let table = sessions();
    if !table.is_ended(session_id) {
        return None;
    }
    table.claim(session_id, owner_transport, Claim::Call).err()
}

#[doc(hidden)]
pub fn has_session_activity(session_id: &str) -> bool {
    sessions().live(session_id).is_some()
}

#[doc(hidden)]
pub fn session_idle_duration(session_id: &str) -> Option<Duration> {
    let table = sessions();
    Some(table.live(session_id)?.last_activity.elapsed())
}

/// Number of live lifecycle sessions. Diagnostics only.
pub fn active_session_count() -> usize {
    sessions().ids(|_, episode| episode.live().is_some()).len()
}

/// Whether `id` is a real, trackable session id (not the anonymous fallback).
fn is_trackable(id: &str) -> bool {
    !id.is_empty() && id != "default"
}

/// The runtime generation and public label inside a runtime-private id.
fn split_runtime_id(session_id: &str) -> Option<(&str, &str)> {
    let (scope, label) = session_id.strip_prefix("__cua_runtime_")?.split_once(':')?;
    (scope.len() == 32 && scope.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then_some((scope, label))
}

pub(crate) fn public_session_label(session_id: &str) -> &str {
    split_runtime_id(session_id).map_or(session_id, |(_, label)| label)
}

/// Begin bounded observation for a known tool call carrying a public,
/// caller-declared `session`. Reserved `_session_id` fallbacks and anonymous
/// identities are deliberately ignored.
pub fn begin_tool_call(
    tool_name: &str,
    args: &serde_json::Value,
    known_tool: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
) -> Option<SessionToolContext> {
    begin_tool_call_with_state(tool_name, args, known_tool, transport, client_kind, None)
}

/// Begin observation with a runtime-owner-provided view of session
/// state. Runtime owners use this seam because their mutable scope and
/// tombstone state is keyed by a private runtime generation, while telemetry
/// must continue to report the caller's stable public session label.
pub fn begin_tool_call_with_state(
    tool_name: &str,
    args: &serde_json::Value,
    known_tool: bool,
    transport: SessionTransport,
    client_kind: SessionClientKind,
    observed_state: Option<SessionObservationState>,
) -> Option<SessionToolContext> {
    if !known_tool {
        return None;
    }
    let session_id = ["session", "_session_id"].into_iter().find_map(|key| {
        args.get(key)
            .and_then(serde_json::Value::as_str)
            .filter(|id| is_trackable(id))
    })?;
    let is_start = tool_name == "start_session";
    let is_end = tool_name == "end_session";
    let ended = observed_state
        .map(|state| state.ended)
        .unwrap_or_else(|| is_session_ended(session_id));
    let revived = is_start && ended;
    if ended && !is_start {
        return None;
    }

    let capture_modality = capture_modality_for(tool_name, args);
    let observer = observer();
    if !is_end {
        if let Some(observer) = &observer {
            observer.on_session_started(
                session_id,
                SessionStartObservation {
                    declaration: if is_start {
                        SessionDeclaration::StartSession
                    } else {
                        SessionDeclaration::ImplicitFirstAction
                    },
                    revived,
                    transport,
                    client_kind,
                },
            );
        }
    }

    observer.map(|_| SessionToolContext {
        session_id: session_id.to_owned(),
        transport,
        computer_action: crate::server::is_computer_action(tool_name),
        capture_modality,
    })
}

fn capture_modality_for(tool_name: &str, args: &serde_json::Value) -> Option<CaptureModality> {
    if let Some(kind) = args
        .get("target")
        .and_then(serde_json::Value::as_object)
        .and_then(|target| target.get("kind"))
        .and_then(serde_json::Value::as_str)
    {
        return match kind {
            "window" => Some(CaptureModality::Window),
            "desktop" => Some(CaptureModality::Desktop),
            _ => None,
        };
    }
    if let Some(scope) = args.get("scope").and_then(serde_json::Value::as_str) {
        return match scope {
            "window" => Some(CaptureModality::Window),
            "desktop" => Some(CaptureModality::Desktop),
            _ => None,
        };
    }
    if args.get("pid").is_some_and(serde_json::Value::is_number)
        || args
            .get("window_id")
            .is_some_and(serde_json::Value::is_number)
    {
        return Some(CaptureModality::Window);
    }
    match tool_name {
        "get_window_state" => Some(CaptureModality::Window),
        "get_desktop_state" => Some(CaptureModality::Desktop),
        _ => None,
    }
}

/// One request to end a session.
#[derive(Clone, Copy)]
struct End<'a> {
    reason: SessionEndReason,
    /// Whether an `end_session` asked for it.
    explicit: bool,
    /// End only an episode this transport still holds, live or dormant.
    bound_to: Option<&'a str>,
    /// The idle sweep's test, repeated where the episode ends.
    idle: Option<IdleCheck>,
}

impl End<'_> {
    const EXPLICIT: Self = Self {
        explicit: true,
        ..Self::because(SessionEndReason::Explicit)
    };

    const fn because(reason: SessionEndReason) -> Self {
        Self {
            reason,
            explicit: false,
            bound_to: None,
            idle: None,
        }
    }

    /// A session reclaimed for inactivity is recreated on its owner's next
    /// call. Any other end keeps the resurrection guard until an explicit
    /// `start_session`, except that a label not ended with `end_session` is
    /// released to other transports once its owner transport closes.
    fn ended_by(&self) -> EndedBy {
        if self.reason == SessionEndReason::IdleTimeout {
            EndedBy::Idle
        } else if self.explicit {
            EndedBy::Explicit
        } else {
            EndedBy::TransportClosed
        }
    }
}

/// The idle sweep's test for one live episode. Admitted work keeps a session
/// alive however old its last use is.
#[derive(Debug, Clone, Copy)]
struct IdleCheck {
    now: Instant,
    default_ttl: Duration,
}

impl IdleCheck {
    fn expired(self, live: &LiveEpisode) -> bool {
        // A use after the sweep's `now` is fresh even under a zero TTL.
        live.in_flight == 0
            && self
                .now
                .checked_duration_since(live.last_activity)
                .is_some_and(|idle| idle >= live.idle_ttl.unwrap_or(self.default_ttl))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EndTransition {
    /// The idle sweep's candidate was used, or ended, after it was picked, or
    /// an owner-bound end found the episode held by another transport, or a
    /// call is in flight; the last such call finishes the end.
    StillLive,
    /// The episode's first end.
    First,
    /// The episode had already ended.
    Again,
}

/// Atomically end a live episode, record why, and register the cleanup the
/// transition needs, or defer the end behind the calls in flight.
///
/// Hooks run after this short critical section. Keeping this transition under
/// the lock that admission takes prevents a racing first action from
/// recreating an episode immediately before or after termination, and a
/// revival from slipping in before the cleanup it would have to wait for.
fn mark_session_ended(session_id: &str, end: End<'_>) -> EndTransition {
    if !is_trackable(session_id) {
        return EndTransition::StillLive;
    }
    // Declared before the lock, so replaced callbacks drop after it.
    let _replaced: Option<Cleanup>;
    let mut table = settled_sessions();
    let table = &mut *table;
    let mut cleanup = Cleanup {
        reason: end.reason,
        remaining: table.end_hooks(),
        failures: Vec::new(),
        running: false,
    };
    let episode = table.episodes.get_mut(session_id);
    let owner = episode.as_ref().and_then(|episode| episode.owner());
    if end.bound_to.is_some() && owner != end.bound_to {
        return EndTransition::StillLive;
    }
    // The sweep's idle decision and the end share this critical section, so
    // a call that started and finished after the sweep picked the session
    // keeps it alive.
    let live = episode.as_ref().and_then(|episode| episode.live());
    if end
        .idle
        .is_some_and(|idle| !live.is_some_and(|live| idle.expired(live)))
    {
        return EndTransition::StillLive;
    }
    if live.is_some_and(|live| live.in_flight > 0) {
        episode.expect("a live episode exists").defer_end(&end);
        return EndTransition::StillLive;
    }
    if let Some(Episode {
        phase:
            EpisodePhase::Ended {
                by,
                cleanup: pending,
                ..
            },
        ..
    }) = episode
    {
        let dormant = *by == EndedBy::Idle && end.reason != SessionEndReason::IdleTimeout;
        // A later end_session also keeps the label from being released.
        if dormant || end.explicit {
            *by = end.ended_by();
        }
        // A terminal end after an idle end reruns every hook with its own
        // reason. An idle run still in flight keeps `running` and picks up
        // the rerun.
        if dormant {
            cleanup.running = pending.as_ref().is_some_and(|pending| pending.running);
            _replaced = pending.replace(cleanup);
        }
        return EndTransition::Again;
    }
    let owner = owner.map(str::to_owned);
    let id = match episode {
        Some(episode) => episode.id,
        None => EpisodeId(table.next_id()),
    };
    let phase = EpisodePhase::Ended {
        by: end.ended_by(),
        owner,
        cleanup: Some(cleanup),
    };
    table
        .episodes
        .insert(session_id.to_owned(), Episode { id, phase });
    EndTransition::First
}

/// Retry only the cleanup hooks that have not yet succeeded for this ended
/// lifecycle episode. Panics are converted to structured failures so another
/// explicit end can retry them instead of losing cleanup state.
pub fn retry_session_cleanup(session_id: &str) -> SessionCleanupReport {
    let (mut reason, mut work) = {
        let mut table = sessions();
        let Some(Some(cleanup)) = table.cleanup_mut(session_id) else {
            return SessionCleanupReport::COMPLETE;
        };
        if cleanup.running {
            return cleanup.report();
        }
        cleanup.running = true;
        (cleanup.reason, std::mem::take(&mut cleanup.remaining))
    };
    loop {
        let mut failed = Vec::new();
        for hook in work {
            // Hooks are synchronous and may take seconds (a browser hook walks
            // the browser's UI to turn remote debugging back off). Callers run
            // on async workers, so keep the runtime's sockets and timers going
            // meanwhile.
            let result = crate::blocking::run_blocking_section(|| {
                std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| (hook.run)(session_id)))
            });
            if let Err(error) = result.unwrap_or_else(|_| Err("cleanup hook panicked".into())) {
                failed.push((hook, error));
            }
        }
        let mut table = sessions();
        let Some(slot) = table.cleanup_mut(session_id) else {
            return SessionCleanupReport::COMPLETE;
        };
        let cleanup = slot.as_mut().expect("the cleanup slot is filled");
        if cleanup.reason != reason {
            // A terminal end arrived while these idle hooks ran: run its
            // hooks before anyone may revive the session.
            reason = cleanup.reason;
            work = std::mem::take(&mut cleanup.remaining);
            continue;
        }
        (cleanup.remaining, cleanup.failures) = failed
            .into_iter()
            .map(|(hook, error)| {
                let name = hook.name.clone();
                (hook, SessionCleanupFailure { hook: name, error })
            })
            .unzip();
        cleanup.running = false;
        let report = cleanup.report();
        if report.complete {
            *slot = None;
        }
        return report;
    }
}

/// Why the session ended, while its cleanup hooks run or have unfinished
/// work. A hook reads this to keep state that outlives an idle end; a later
/// terminal end runs the hooks again with its own reason.
pub fn session_end_reason(session_id: &str) -> Option<SessionEndReason> {
    sessions().cleanup(session_id).map(|cleanup| cleanup.reason)
}

/// Inspect cleanup progress without starting another attempt.
///
/// Lifecycle tools use this after requesting an end so one public call runs
/// each unfinished hook at most once. A later explicit `end_session` call is
/// the bounded retry boundary for hooks that failed.
pub fn session_cleanup_status(session_id: &str) -> SessionCleanupReport {
    sessions()
        .cleanup(session_id)
        .map_or(SessionCleanupReport::COMPLETE, Cleanup::report)
}

/// End a session if [`mark_session_ended`] lets it end now, then run its
/// cleanup and report it. The first end reads the cursor before the hooks
/// remove it; a later one only retries hooks that have not succeeded.
fn finish_session_end(session_id: &str, end: End<'_>) -> EndTransition {
    let transition = mark_session_ended(session_id, end);
    if transition == EndTransition::StillLive {
        return transition;
    }
    let observer = observer()
        .filter(|_| transition == EndTransition::First && end.reason != SessionEndReason::Unknown);
    let cursors = observer.as_ref().map_or_else(Vec::new, |_| {
        let readers = cursor_readers();
        readers.iter().map(|read| read(session_id)).collect()
    });
    let _ = retry_session_cleanup(session_id);
    if let Some(observer) = observer {
        let cursor = cursors.iter().find(|seen| seen.observed);
        observer.on_session_ended(
            public_session_label(session_id),
            end.reason,
            cursor.or(cursors.first()).copied(),
        );
    }
    transition
}

/// End a session for a reason nobody gave, so no telemetry reports it. Returns
/// `true` only for the first end of the episode.
pub fn fire_session_end(session_id: &str) -> bool {
    finish_session_end(session_id, End::because(SessionEndReason::Unknown)) == EndTransition::First
}

/// End a session explicitly (the `end_session` tool / `session end` CLI verb):
/// run every cleanup hook (overlay remove, recording stop, config-override
/// clear) once its in-flight calls have finished. Idempotent, and a no-op for
/// the anonymous fallback. A label ended this way stays refused for ordinary
/// calls until a `start_session`, also after its owner transport closes.
pub fn end_session(session_id: &str) {
    finish_session_end(session_id, End::EXPLICIT);
}

/// End a lifecycle episode only when it belongs to the authenticated
/// transport. Returns `false` for unknown and foreign ids alike so callers can
/// provide one non-enumerating response.
pub fn end_session_for_owner(session_id: &str, owner_transport: &str) -> bool {
    let held = sessions()
        .episodes
        .get(session_id)
        .is_some_and(|episode| episode.owner() == Some(owner_transport));
    if held {
        // Bound to the checked owner, so a release and another transport's
        // claim landing in between leave the new episode alone.
        finish_session_end(
            session_id,
            End {
                bound_to: Some(owner_transport),
                ..End::EXPLICIT
            },
        );
    }
    held
}

/// End every driver session a trusted transport adapter's session owns,
/// keyed the way [`crate::tool::ToolRegistry::invoke_from_trusted_adapter`]
/// keys them.
///
/// An in-process host (cua-spacesd's `/mcp`) names its transport sessions
/// with public ids such as `agent-<run>` or an `Mcp-Session-Id`, but registry
/// dispatch keys every session it owns, and so every agent cursor, by the
/// runtime-private `__cua_runtime_<generation>:<id>`. Ending the bare id would
/// fire the cleanup hooks for a key no cursor uses, leaving the overlay drawn
/// until it idled out. Returns how many sessions ended; a transport that never
/// dispatched a session-owning call ends nothing and leaves no tombstone.
pub fn end_trusted_adapter_transport(transport_session: &str) -> usize {
    if !is_trackable(transport_session) {
        return 0;
    }
    let Ok(registry) = crate::session_authorization::configured_registry() else {
        return 0;
    };
    end_sessions_for_owner(
        &registry.runtime_session_key(transport_session),
        SessionEndReason::Explicit,
    )
}

/// End every session an owner transport holds because that transport has
/// closed. The labels it owned are released once their episodes end: another
/// transport's next call starts a fresh episode, except on a label it ended
/// with `end_session` earlier, which any other transport may claim only with
/// `start_session`. The closed transport itself stays refused, including a
/// call it sent before the close that lands after it. These ends are never
/// explicit, whatever `reason` the transport reports.
pub fn end_sessions_for_owner(owner_transport: &str, reason: SessionEndReason) -> usize {
    forget_released_tombstones();
    let ids = {
        let mut table = sessions();
        // Refuse the owner before ending what it holds, so a call it sent
        // before closing cannot bind a new episode while the ends below run.
        if is_trackable(owner_transport) {
            table
                .closed_transports
                .insert(owner_transport.to_owned(), Instant::now());
        }
        table.ids(|_, episode| {
            episode.owner() == Some(owner_transport)
                && (episode.live().is_some() || episode.is_dormant())
        })
    };
    // Each end is bound to this owner, so a label another transport claims
    // in between is not ended by the loop.
    for id in &ids {
        finish_session_end(
            id,
            End {
                bound_to: Some(owner_transport),
                ..End::because(reason)
            },
        );
    }
    ids.len()
}

/// Forget every tombstone [`SessionTable::is_released_tombstone`] proves
/// redundant, and the closed owners nothing names any more. Released labels
/// then no longer accumulate; tombstones of labels ended with `end_session`
/// and of closed transports' unnamed ids are kept.
///
/// Each id's revive hooks run first, while its tombstone still refuses or
/// replaces every claim, as a claim that replaced the tombstone would run
/// them. Platform render-side tombstones keyed on the id are dropped before
/// any call can find the id absent and start a fresh episode without a
/// revival, so that episode's first cursor command reaches the renderer
/// after the revival. No end can change an ended episode in between; a claim
/// that replaces one in the meantime leaves it live, and it is not forgotten.
pub(crate) fn forget_released_tombstones() -> usize {
    let table = settled_sessions();
    let now = Instant::now();
    let candidates = table.ids(|id, episode| table.is_released_tombstone(id, episode, now));
    let _revival = run_revive_hooks(table, &candidates);
    let mut table = sessions();
    let table = &mut *table;
    let now = Instant::now();
    let mut forgotten = 0;
    for id in &candidates {
        if table
            .episodes
            .get(id)
            .is_some_and(|episode| table.is_released_tombstone(id, episode, now))
        {
            table.episodes.remove(id);
            forgotten += 1;
        }
    }
    forget_closed_owners(&table.episodes, &mut table.closed_transports, now);
    forgotten
}

/// Move `owner_transport`'s close back past [`CLOSED_OWNER_GRACE`], so a
/// test can reach the point where its tombstones may be forgotten.
#[cfg(test)]
pub(crate) fn age_closed_transport_past_grace(owner_transport: &str) {
    let mut table = sessions();
    let closed_at = table
        .closed_transports
        .get_mut(owner_transport)
        .expect("the transport has closed");
    *closed_at = Instant::now().checked_sub(CLOSED_OWNER_GRACE).unwrap();
}

/// Revoke only sessions owned by one runtime-private namespace. A local
/// operator may call it without an authorization grant: revocation can only
/// remove authority, never create it.
pub fn revoke_sessions_with_prefix(prefix: &str) -> usize {
    let ids = sessions().ids(|id, episode| {
        id.starts_with(prefix) && (episode.live().is_some() || episode.is_dormant())
    });
    for id in &ids {
        end_session(id);
    }
    ids.len()
}

/// Forget ended episodes owned by a runtime generation that is itself being
/// destroyed. Live runtimes must retain them until a revival or a released
/// label's next episode replaces them (see [`EpisodePhase::Ended`]);
/// otherwise an operator revocation could be bypassed by reusing the same
/// public session label on another transport.
pub fn forget_ended_sessions_with_prefix(prefix: &str) -> usize {
    let mut table = sessions();
    let forgotten = table
        .episodes
        .extract_if(|id, episode| id.starts_with(prefix) && episode.live().is_none())
        .collect::<Vec<_>>();
    table
        .closed_transports
        .retain(|owner, _| !owner.starts_with(prefix));
    // A forgotten episode may hold the last reference to a cleanup hook.
    drop(table);
    forgotten.len()
}

/// Terminally suspend authorization for one private runtime generation.
///
/// The opaque scope is generated inside Cua and is never accepted from a
/// public tool argument.
pub fn suspend_runtime_scope(runtime_scope: &str) -> bool {
    sessions()
        .suspended_runtime_scopes
        .insert(runtime_scope.to_owned())
}

/// Forget a suspend latch only when its owning runtime is being destroyed.
pub fn forget_suspended_runtime_scope(runtime_scope: &str) -> bool {
    sessions().suspended_runtime_scopes.remove(runtime_scope)
}

/// Forget an ended session, once its cleanup has finished, so its id starts
/// afresh. Returns whether it had ended. Tools revive through
/// [`start_session`], which also checks who asks.
#[doc(hidden)]
pub fn revive_session(session_id: &str) -> bool {
    if !is_session_ended(session_id) || !retry_session_cleanup(session_id).complete {
        return false;
    }
    let mut table = sessions();
    if !table.is_ended(session_id) || table.cleanup(session_id).is_some() {
        return false;
    }
    table.episodes.remove(session_id).is_some()
}

/// End every session in `prefix`'s namespace (`""` is the whole process) whose
/// last activity is older than `ttl`, returning the ids ended. This is the
/// idle-TTL sweep a [`DriverSurface`](crate::driver_surface::DriverSurface)
/// runs periodically: a caller-declared session is no longer tied to a
/// connection's lifetime, so a run that finishes (or crashes) without calling
/// `end_session` is reclaimed here instead of leaking its cursor / recording.
/// Sessions touched within the TTL are left untouched. The prefix is minted by
/// the trusted runtime and never accepted from a tool argument.
pub fn evict_idle_with_prefix(ttl: Duration, prefix: &str) -> Vec<String> {
    // The sweep also forgets released tombstones, so the last transports to
    // close do not wait for another close to be forgotten.
    forget_released_tombstones();
    let idle = IdleCheck {
        now: Instant::now(),
        default_ttl: ttl,
    };
    let mut ids = sessions().ids(|id, episode| {
        id.starts_with(prefix) && episode.live().is_some_and(|live| idle.expired(live))
    });
    let end = End {
        idle: Some(idle),
        ..End::because(SessionEndReason::IdleTimeout)
    };
    ids.retain(|id| finish_session_end(id, end) != EndTransition::StillLive);
    ids
}

/// Release the process's session and authorization state after the standalone
/// daemon has stopped all connection tasks and destroyed its only SDK runtime.
#[doc(hidden)]
pub fn release_process_state_for_shutdown() {
    let mut table = sessions();
    // Ids stay monotonic for the life of the process, and so does its observer.
    let kept = SessionTable {
        observer: table.observer.clone(),
        last_id: table.last_id,
        grants: crate::authorization::GrantStore {
            startup_configured: table.grants.startup_configured,
            entries: Vec::new(),
        },
        ..SessionTable::default()
    };
    let released = std::mem::replace(&mut *table, kept);
    // Callbacks may use the table while they drop.
    drop(table);
    drop(released);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Mutex, OnceLock};

    /// One stdio call by `owner`, unnamed when it uses its own id.
    fn begin(sid: &str, owner: &str) -> Result<CallLease, DispatchRefusal> {
        begin_session_dispatch(
            sid,
            (sid != owner).then_some("label"),
            owner,
            sid == owner,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
    }

    /// `start_session` by `owner`.
    fn start(sid: &str, owner: &str) -> Result<bool, DispatchRefusal> {
        start_session(&SessionClaim::new(sid, Some("label"), owner, None))
    }

    #[test]
    fn session_metadata_spellings_match_the_contract_serialization() {
        use cua_driver_contract::{SessionClientKindOutput, SessionTransportOutput};
        let transports = [
            (SessionTransport::Cli, SessionTransportOutput::Cli, "cli"),
            (
                SessionTransport::Daemon,
                SessionTransportOutput::Daemon,
                "daemon",
            ),
            (
                SessionTransport::McpStdio,
                SessionTransportOutput::McpStdio,
                "mcp_stdio",
            ),
            (
                SessionTransport::McpHttp,
                SessionTransportOutput::McpHttp,
                "mcp_http",
            ),
        ];
        for (transport, output, spelling) in transports {
            assert_eq!(transport.as_str(), spelling);
            assert_eq!(serde_json::to_value(output).unwrap(), spelling);
        }
        let client_kinds = [
            (SessionClientKind::Cli, SessionClientKindOutput::Cli, "cli"),
            (
                SessionClientKind::Direct,
                SessionClientKindOutput::Direct,
                "direct",
            ),
            (SessionClientKind::Mcp, SessionClientKindOutput::Mcp, "mcp"),
            (
                SessionClientKind::PythonSdk,
                SessionClientKindOutput::PythonSdk,
                "python_sdk",
            ),
            (
                SessionClientKind::TypescriptSdk,
                SessionClientKindOutput::TypescriptSdk,
                "typescript_sdk",
            ),
        ];
        for (kind, output, spelling) in client_kinds {
            assert_eq!(kind.as_str(), spelling);
            assert_eq!(serde_json::to_value(output).unwrap(), spelling);
        }
    }

    /// A slow session-end hook (the browser hook turning remote debugging back
    /// off) must not stall the daemon's runtime: on a multi-thread runtime
    /// whose only worker runs `end_session`, a timer task spawned meanwhile
    /// still finishes promptly. Before hooks ran in a blocking section, the
    /// timer waited for the hook, and a standalone daemon stopped accepting
    /// connections for as long as the browser cleanup took.
    #[test]
    fn slow_session_end_hook_keeps_the_runtime_running() {
        const SESSION: &str = "test-slow-end-hook-keeps-runtime-running";
        const HOOK_DURATION: std::time::Duration = std::time::Duration::from_millis(1500);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel::<()>();
        let entered_tx = Mutex::new(Some(entered_tx));
        let _hook = register_scoped_fallible_session_end_hook("test_slow_hook", move |id| {
            if id == SESSION {
                if let Some(tx) = entered_tx.lock().unwrap().take() {
                    let _ = tx.send(());
                }
                std::thread::sleep(HOOK_DURATION);
            }
            Ok(())
        });

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let latency = runtime.block_on(async {
            let ending = tokio::spawn(async { fire_session_end(SESSION) });
            entered_rx.await.unwrap();
            let started = std::time::Instant::now();
            tokio::spawn(tokio::time::sleep(std::time::Duration::from_millis(10)))
                .await
                .unwrap();
            let latency = started.elapsed();
            assert!(ending.await.unwrap(), "first end runs the hooks");
            latency
        });
        assert!(
            latency < std::time::Duration::from_millis(1000),
            "a timer waited {latency:?} behind a session-end hook"
        );
    }

    #[derive(Default)]
    struct ProbeObserver {
        starts: Mutex<Vec<(String, SessionStartObservation)>>,
        ends: Mutex<Vec<(String, SessionEndReason, Option<CursorOutcomeObservation>)>>,
    }

    impl SessionObserver for ProbeObserver {
        fn on_session_started(&self, id: &str, observation: SessionStartObservation) {
            self.starts
                .lock()
                .unwrap()
                .push((id.to_owned(), observation));
        }
        fn on_tool_completed(
            &self,
            _: &str,
            _: SessionTransport,
            _: bool,
            _: Option<CaptureModality>,
            _: &crate::server::ToolCompletionObservation,
        ) {
        }
        fn on_session_ended(
            &self,
            id: &str,
            reason: SessionEndReason,
            cursor: Option<CursorOutcomeObservation>,
        ) {
            self.ends
                .lock()
                .unwrap()
                .push((id.to_owned(), reason, cursor));
        }
    }

    /// One completed session-requiring call by the session's own transport.
    fn use_session(session_id: &str) -> Result<(), DispatchRefusal> {
        begin_session_dispatch(
            session_id,
            None,
            session_id,
            false,
            SessionTransport::Daemon,
            SessionClientKind::Direct,
        )
        .map(drop)
    }

    fn probe_observer() -> Arc<ProbeObserver> {
        static PROBE: OnceLock<Arc<ProbeObserver>> = OnceLock::new();
        PROBE
            .get_or_init(|| {
                let probe = Arc::new(ProbeObserver::default());
                let _ = set_session_observer(probe.clone());
                probe
            })
            .clone()
    }

    #[test]
    fn cdp_counts_as_a_computer_action_but_binding_and_preparing_do_not() {
        assert!(crate::server::is_computer_action("browser_cdp"));
        assert!(!crate::server::is_computer_action("get_browser_state"));
        assert!(!crate::server::is_computer_action("browser_prepare"));
    }

    #[test]
    fn fire_session_end_is_idempotent_per_id() {
        // Distinct, test-local ids so we don't collide with other tests that
        // share the process-wide session table.
        let sid = "test-dedupe-session-AABBCC";
        let calls = Arc::new(AtomicUsize::new(0));
        let calls2 = calls.clone();
        let want = sid.to_owned();
        register_session_end_hook(move |got| {
            if got == want {
                calls2.fetch_add(1, Ordering::Relaxed);
            }
        });

        assert!(!is_session_ended(sid));
        fire_session_end(sid);
        assert!(is_session_ended(sid));
        // Second + third fire for the same id must be no-ops.
        fire_session_end(sid);
        fire_session_end(sid);
        assert_eq!(
            calls.load(Ordering::Relaxed),
            1,
            "hook must run exactly once for a given session id"
        );
    }

    #[test]
    fn used_session_is_evicted_by_ttl() {
        let sid = "test-ttl-session-DDEEFF";
        use_session(sid).unwrap();
        // A huge TTL leaves it alone (just touched).
        assert!(evict_idle_with_prefix(Duration::from_secs(3600), sid)
            .iter()
            .all(|s| s != sid));
        // A zero TTL treats any prior activity as idle → evicts it.
        let evicted = evict_idle_with_prefix(Duration::ZERO, sid);
        assert!(
            evicted.iter().any(|s| s == sid),
            "zero-TTL must evict a touched session"
        );
        assert!(is_session_ended(sid), "evicted session is ended");
    }

    #[test]
    fn idle_sweep_keeps_a_session_used_after_it_was_picked() {
        let sid = "test-ttl-used-after-pick-5E2";
        use_session(sid).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        let idle = IdleCheck {
            now: Instant::now(),
            default_ttl: Duration::from_millis(10),
        };
        assert!(idle.expired(sessions().live(sid).unwrap()));
        // A whole call lands between the sweep's pick and its end.
        use_session(sid).unwrap();
        assert_eq!(
            finish_session_end(
                sid,
                End {
                    idle: Some(idle),
                    ..End::because(SessionEndReason::IdleTimeout)
                }
            ),
            EndTransition::StillLive
        );
        assert!(!is_session_ended(sid), "a just-used session stays live");
        end_session(sid);
    }

    #[test]
    fn zero_ttl_sweep_keeps_a_session_used_after_it_was_picked() {
        let sid = "test-ttl-zero-used-after-pick-5E2";
        use_session(sid).unwrap();
        let idle = IdleCheck {
            now: Instant::now(),
            default_ttl: Duration::ZERO,
        };
        assert!(idle.expired(sessions().live(sid).unwrap()));
        std::thread::sleep(Duration::from_millis(2));
        use_session(sid).unwrap();
        assert_eq!(
            finish_session_end(
                sid,
                End {
                    idle: Some(idle),
                    ..End::because(SessionEndReason::IdleTimeout)
                }
            ),
            EndTransition::StillLive
        );
        assert!(!is_session_ended(sid));
        end_session(sid);
    }

    /// Revoke walks the lifecycle records, the same map admission writes.
    /// The old gap (a record not yet in the activity map) cannot be reached
    /// from outside one call, so this pins the walk, not the race.
    #[test]
    fn revoke_ends_a_session_declared_without_a_call() {
        let prefix = "__cua_runtime_5e2d0000000000000000000000000000:";
        let sid = format!("{prefix}declared");
        activate_session(
            &sid,
            None,
            &sid,
            false,
            SessionTransport::Daemon,
            SessionClientKind::Direct,
        )
        .unwrap();
        assert_eq!(revoke_sessions_with_prefix(prefix), 1);
        assert!(is_session_ended(&sid));
        forget_ended_sessions_with_prefix(prefix);
    }

    #[test]
    fn anonymous_ids_are_never_tracked() {
        assert!(use_session("default").is_err());
        assert!(use_session("").is_err());
        // Neither shows up under a zero-TTL sweep (they were never inserted).
        let evicted = evict_idle_with_prefix(Duration::ZERO, "test-anonymous-never-matches");
        assert!(!evicted.iter().any(|s| s == "default" || s.is_empty()));
    }

    #[test]
    fn cursor_outcomes_are_fixed_categories_without_raw_values() {
        let custom =
            bounded_cursor_outcome(true, true, true, Some("private.customer.theme"), true, 7);
        assert_eq!(custom.theme, CursorThemeCategory::Custom);
        assert!(custom.motion_customized);
        assert_eq!(custom.active_cursor_count, 7);
        let debug = format!("{custom:?}");
        let forbidden = "private.customer.theme";
        assert!(
            !debug.contains(forbidden),
            "cursor outcome leaked {forbidden}: {debug}"
        );

        let unknown = bounded_cursor_outcome(false, true, true, Some("cua.default"), true, 0);
        assert_eq!(unknown.theme, CursorThemeCategory::Unknown);
        assert!(!unknown.enabled);
        assert!(!unknown.visible);
        assert!(!unknown.motion_customized);
    }

    #[test]
    fn end_session_is_explicit_teardown() {
        let sid = "test-end-session-112233";
        use_session(sid).unwrap();
        end_session(sid);
        assert!(is_session_ended(sid));
        // Its TTL entry is gone, so a later sweep doesn't re-fire for it.
        assert!(!evict_idle_with_prefix(Duration::ZERO, sid)
            .iter()
            .any(|s| s == sid));
    }

    #[test]
    fn lifecycle_identity_is_scoped_to_its_transport_owner() {
        let sid = "test-owner-scope-session-A1B2C3";
        let owner_a = "test-owner-transport-a";
        let owner_b = "test-owner-transport-b";
        assert!(activate_session(
            sid,
            Some("shared-public-label"),
            owner_a,
            false,
            SessionTransport::McpHttp,
            SessionClientKind::Mcp,
        )
        .is_ok());

        assert!(session_snapshot(sid, owner_a, DEFAULT_SESSION_IDLE_TTL).is_some());
        assert!(session_snapshot(sid, owner_b, DEFAULT_SESSION_IDLE_TTL).is_none());
        assert!(activate_session(
            sid,
            Some("shared-public-label"),
            owner_b,
            false,
            SessionTransport::McpHttp,
            SessionClientKind::Mcp,
        )
        .is_err());
        assert!(begin_session_dispatch(
            sid,
            Some("shared-public-label"),
            owner_b,
            false,
            SessionTransport::McpHttp,
            SessionClientKind::Mcp,
        )
        .is_err());
        assert!(!end_session_for_owner(sid, owner_b));
        assert!(!is_session_ended(sid));

        assert!(end_session_for_owner(sid, owner_a));
        assert!(is_session_ended(sid));
        assert!(start(sid, owner_b).is_err());
        assert!(is_session_ended(sid));
        assert_eq!(start(sid, owner_a), Ok(true));
    }

    #[test]
    fn atomic_start_reports_the_live_holder_without_mutating_its_session() {
        for holder in [
            SessionTransport::McpStdio,
            SessionTransport::McpHttp,
            SessionTransport::Cli,
        ] {
            let sid = format!("test-atomic-live-owner-7813-{}", holder.as_str());
            let start = |owner, ttl| {
                start_session(&SessionClaim {
                    transport: holder,
                    ..SessionClaim::new(&sid, Some("shared-label"), owner, ttl)
                })
            };
            let live = || sessions().live(&sid).unwrap().clone();
            assert_eq!(start("owner", Some(Duration::from_secs(120))), Ok(false));
            let before = live();
            assert_eq!(
                start("foreign", Some(Duration::from_secs(1))),
                Err(DispatchRefusal::OwnedByOtherTransport(holder))
            );
            let after = live();
            assert_eq!(after.owner_transport, before.owner_transport);
            assert_eq!(after.last_activity, before.last_activity);
            assert_eq!(after.idle_ttl, before.idle_ttl);
            assert_eq!(start("owner", None), Ok(false));
            assert!(end_session_for_owner(&sid, "owner"));
            assert_eq!(start("foreign", None), Err(DispatchRefusal::Ended));
            assert_eq!(start("owner", None), Ok(true));
            assert!(end_session_for_owner(&sid, "owner"));
        }
    }

    #[test]
    fn atomic_start_cannot_transfer_an_ended_label_to_another_transport() {
        let sid = "test-atomic-owner-revival-B1C2D3";
        let owner_a = "test-atomic-owner-a";
        let owner_b = "test-atomic-owner-b";
        activate_session(
            sid,
            Some("recycled-label"),
            owner_a,
            false,
            SessionTransport::McpHttp,
            SessionClientKind::Mcp,
        )
        .unwrap();
        assert!(end_session_for_owner(sid, owner_a));

        assert!(start(sid, owner_b).is_err());
        assert!(is_session_ended(sid));

        assert_eq!(start(sid, owner_a), Ok(true));
        assert!(session_snapshot(sid, owner_a, DEFAULT_SESSION_IDLE_TTL).is_some());
        assert!(session_snapshot(sid, owner_b, DEFAULT_SESSION_IDLE_TTL).is_none());
        assert!(end_session_for_owner(sid, owner_a));
    }

    #[test]
    fn foreign_revival_does_not_run_an_owners_pending_cleanup() {
        let sid = "test-owner-cleanup-scope-B2C3D4";
        let owner_a = "test-owner-cleanup-transport-a";
        let owner_b = "test-owner-cleanup-transport-b";
        let cleanup_calls = Arc::new(AtomicUsize::new(0));
        let calls_for_hook = cleanup_calls.clone();
        let _registration =
            register_scoped_fallible_session_end_hook("owner-cleanup-test", move |ended| {
                if ended != sid {
                    return Ok(());
                }
                let call = calls_for_hook.fetch_add(1, Ordering::SeqCst);
                if call == 0 {
                    Err("retry me".into())
                } else {
                    Ok(())
                }
            });

        activate_session(
            sid,
            Some("owner-cleanup"),
            owner_a,
            false,
            SessionTransport::McpHttp,
            SessionClientKind::Mcp,
        )
        .unwrap();
        assert!(end_session_for_owner(sid, owner_a));
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);

        assert!(start(sid, owner_b).is_err());
        assert_eq!(
            cleanup_calls.load(Ordering::SeqCst),
            1,
            "a foreign caller must not trigger cleanup callbacks"
        );

        assert_eq!(start(sid, owner_a), Ok(true));
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn a_closed_transport_releases_its_labels_to_other_transports() {
        let label = "test-closed-owner-label-C1D2E3";
        let ended_label = "test-closed-owner-ended-C1D2E3";
        let pending_label = "test-closed-owner-pending-C1D2E3";
        let owner_a = "test-closed-owner-transport-a";
        let owner_b = "test-closed-owner-transport-b";
        let owner_c = "test-closed-owner-transport-c";
        drop(begin(owner_a, owner_a).unwrap());
        drop(begin(label, owner_a).unwrap());
        drop(begin(ended_label, owner_a).unwrap());
        assert!(end_session_for_owner(ended_label, owner_a));
        // An end_session that waits for an in-flight call is just as explicit
        // when the transport closes before that call returns.
        let in_flight = begin(pending_label, owner_a).unwrap();
        assert!(end_session_for_owner(pending_label, owner_a));

        // While A is live its labels stay its own, including the one it ended.
        assert_eq!(
            begin(label, owner_b).err(),
            Some(DispatchRefusal::OwnedByOtherTransport(
                SessionTransport::McpStdio
            ))
        );
        assert_eq!(
            begin(ended_label, owner_b).err(),
            Some(DispatchRefusal::Ended)
        );
        assert_eq!(
            begin(ended_label, owner_a).err(),
            Some(DispatchRefusal::Ended)
        );
        assert_eq!(start(ended_label, owner_b), Err(DispatchRefusal::Ended));

        assert_eq!(
            end_sessions_for_owner(owner_a, SessionEndReason::ProcessExit),
            3
        );
        drop(in_flight);
        assert!(is_session_ended(pending_label));
        // A late call from the closed transport resurrects nothing, and its
        // own unnamed id is never released.
        assert!(!recreates_on_next_call(label, owner_a));
        assert_eq!(
            begin(label, owner_a).err(),
            Some(DispatchRefusal::TransportClosed)
        );
        assert_eq!(begin(owner_a, owner_b).err(), Some(DispatchRefusal::Ended));
        assert_eq!(
            start(ended_label, owner_a),
            Err(DispatchRefusal::TransportClosed),
            "the closed transport cannot start_session its old label either"
        );

        // Another transport starts a fresh episode on a label A did not end.
        assert!(recreates_on_next_call(label, owner_b));
        drop(begin(label, owner_b).expect("a released label starts fresh"));
        assert!(!is_session_ended(label));
        assert!(session_snapshot(label, owner_b, DEFAULT_SESSION_IDLE_TTL).is_some());

        // A label A ended with end_session stays refused for ordinary calls,
        // but any other transport may now restart it with start_session.
        for ended in [ended_label, pending_label] {
            assert!(!recreates_on_next_call(ended, owner_b));
            assert_eq!(begin(ended, owner_b).err(), Some(DispatchRefusal::Ended));
            assert!(is_session_ended(ended));
        }
        assert_eq!(start(ended_label, owner_b), Ok(true));
        assert_eq!(start(pending_label, owner_b), Ok(true));
        drop(begin(ended_label, owner_b).expect("a restarted label runs"));

        // The new owner holds them like any live transport.
        assert_eq!(
            begin(label, owner_c).err(),
            Some(DispatchRefusal::OwnedByOtherTransport(
                SessionTransport::McpStdio
            ))
        );
        assert!(end_session_for_owner(label, owner_b));
        assert_eq!(begin(label, owner_c).err(), Some(DispatchRefusal::Ended));
        assert_eq!(
            end_sessions_for_owner(owner_b, SessionEndReason::ProcessExit),
            2
        );
    }

    #[test]
    fn closed_transport_tombstones_are_forgotten_only_where_absence_admits_the_same() {
        let owner_a = "test-tombstone-bound-transport-a";
        let owner_b = "test-tombstone-bound-transport-b";
        let released = "test-tombstone-bound-released";
        let held_by_b = "test-tombstone-bound-held-by-b";
        let explicit = (0..8)
            .map(|n| format!("test-tombstone-bound-explicit-{n}"))
            .collect::<Vec<_>>();
        // Each revival records whether the id was still ended when it ran.
        let revived = Arc::new(Mutex::new(Vec::<(String, bool)>::new()));
        let seen = revived.clone();
        let _revive = register_scoped_session_revive_hook(move |id| {
            if id.starts_with("test-tombstone-bound-") {
                seen.lock()
                    .unwrap()
                    .push((id.to_owned(), is_session_ended(id)));
            }
        });

        drop(begin(owner_a, owner_a).unwrap());
        drop(begin(released, owner_a).unwrap());
        for label in &explicit {
            drop(begin(label, owner_a).unwrap());
            assert!(end_session_for_owner(label, owner_a));
        }
        drop(begin(owner_b, owner_b).unwrap());
        drop(begin(held_by_b, owner_b).unwrap());
        assert!(end_session_for_owner(held_by_b, owner_b));
        assert_eq!(
            end_sessions_for_owner(owner_a, SessionEndReason::ProcessExit),
            2
        );

        // Within the grace nothing A held is forgotten.
        forget_released_tombstones();
        assert!(is_session_ended(owner_a) && is_session_ended(released));

        // Past the grace, the label A did not end with end_session is
        // forgotten: it is already released to every other transport.
        age_closed_transport_past_grace(owner_a);
        forget_released_tombstones();
        assert_eq!(episode_status(released), EpisodeStatus::Absent);
        assert_eq!(
            *revived.lock().unwrap(),
            [(released.to_owned(), true)],
            "a forgotten id clears platform tombstones as a replacing claim \
             would, before any call can find the id absent"
        );

        // A's unnamed id stays ended: another transport can name it as a
        // public label, and the closed owner's id is never released to it.
        assert!(is_session_ended(owner_a));
        assert!(!recreates_on_next_call(owner_a, owner_b));
        assert_eq!(begin(owner_a, owner_b).err(), Some(DispatchRefusal::Ended));

        // Every label A ended with end_session stays ended, oldest first: an
        // ordinary call from a live transport is refused and recreates no
        // session state.
        for label in &explicit {
            assert!(is_session_ended(label), "{label}");
            assert!(!recreates_on_next_call(label, owner_b));
            assert_eq!(begin(label, owner_b).err(), Some(DispatchRefusal::Ended));
        }
        // A's late call is still refused, since its ended labels name it.
        assert_eq!(
            begin(released, owner_a).err(),
            Some(DispatchRefusal::TransportClosed)
        );
        // A live transport's tombstone is never forgotten.
        assert!(is_session_ended(held_by_b));
        assert_eq!(
            begin(held_by_b, owner_b).err(),
            Some(DispatchRefusal::Ended)
        );

        // The released label starts fresh for another transport, as it did
        // before its tombstone was forgotten.
        assert!(recreates_on_next_call(released, owner_b));
        drop(begin(released, owner_b).expect("a released label starts fresh"));
        assert!(!is_session_ended(released));

        assert_eq!(
            end_sessions_for_owner(owner_b, SessionEndReason::ProcessExit),
            2
        );
        forget_ended_sessions_with_prefix("test-tombstone-bound-");
    }

    #[test]
    fn a_close_does_not_end_a_label_claimed_while_it_runs() {
        let live = "test-close-race-live-G1H2I3";
        let dormant = "test-close-race-dormant-G1H2I3";
        let owner_a = "test-close-race-transport-a";
        let owner_b = "test-close-race-transport-b";
        let begin = |sid: &str, owner: &str| begin(sid, owner);
        drop(begin(live, owner_a).unwrap());
        drop(begin(dormant, owner_a).unwrap());
        assert_eq!(
            evict_idle_with_prefix(Duration::ZERO, dormant),
            vec![dormant.to_owned()]
        );

        // B tries to claim the idle label while A's close is still ending its
        // sessions. Either the claim waits for the close, or the close must
        // leave B's new episode alive.
        let claimed = Arc::new(std::sync::Mutex::new(None));
        let claimed_in_hook = claimed.clone();
        let _registration =
            register_scoped_fallible_session_end_hook("close-race-test", move |ended| {
                if ended == live {
                    let guard = begin(dormant, owner_b);
                    claimed_in_hook.lock().unwrap().replace(guard.is_ok());
                }
                Ok(())
            });
        end_sessions_for_owner(owner_a, SessionEndReason::ProcessExit);

        if *claimed.lock().unwrap() == Some(true) {
            assert!(
                session_snapshot(dormant, owner_b, DEFAULT_SESSION_IDLE_TTL).is_some(),
                "A's close ended the episode B claimed during it"
            );
        }
        drop(begin(dormant, owner_b).expect("B claims the label after A's close"));
        assert!(session_snapshot(dormant, owner_b, DEFAULT_SESSION_IDLE_TTL).is_some());
        assert_eq!(
            end_sessions_for_owner(owner_b, SessionEndReason::ProcessExit),
            1
        );
    }

    #[test]
    fn an_overlapping_close_does_not_end_a_label_claimed_between_them() {
        let live = "test-double-close-live-J4K5L6";
        let dormant = "test-double-close-dormant-J4K5L6";
        let owner_a = "test-double-close-transport-a";
        let owner_b = "test-double-close-transport-b";
        let begin = |sid: &str, owner: &str| begin(sid, owner);
        drop(begin(live, owner_a).unwrap());
        drop(begin(dormant, owner_a).unwrap());
        assert_eq!(
            evict_idle_with_prefix(Duration::ZERO, dormant),
            vec![dormant.to_owned()]
        );

        // A second close of A (the legacy session_end racing the EOF reaper)
        // finishes while the first is still ending A's live label, and B
        // claims the released dormant label before the first close reaches it.
        let claimed = Arc::new(std::sync::Mutex::new(None));
        let claimed_in_hook = claimed.clone();
        let _registration =
            register_scoped_fallible_session_end_hook("double-close-test", move |ended| {
                if ended == live && claimed_in_hook.lock().unwrap().is_none() {
                    end_sessions_for_owner(owner_a, SessionEndReason::ProcessExit);
                    let guard = begin(dormant, owner_b);
                    claimed_in_hook.lock().unwrap().replace(guard.is_ok());
                }
                Ok(())
            });
        end_sessions_for_owner(owner_a, SessionEndReason::ProcessExit);

        assert_eq!(*claimed.lock().unwrap(), Some(true));
        assert!(
            session_snapshot(dormant, owner_b, DEFAULT_SESSION_IDLE_TTL).is_some(),
            "the first close ended the episode B claimed after the second close"
        );
        assert_eq!(
            end_sessions_for_owner(owner_b, SessionEndReason::ProcessExit),
            1
        );
    }

    #[test]
    fn an_owner_bound_end_leaves_another_transports_episode_alone() {
        let label = "test-owner-bound-end-M7N8O9";
        let owner_a = "test-owner-bound-end-transport-a";
        let owner_b = "test-owner-bound-end-transport-b";
        let begin = |owner| begin(label, owner);
        // A deferred end captured while A held the label finishes only after
        // A closed and B claimed it. Bound to A, it must not end B's episode.
        drop(begin(owner_a).unwrap());
        end_sessions_for_owner(owner_a, SessionEndReason::ProcessExit);
        drop(begin(owner_b).expect("B claims the released label"));
        let bound = End {
            bound_to: Some(owner_a),
            ..End::EXPLICIT
        };
        assert_eq!(finish_session_end(label, bound), EndTransition::StillLive);
        assert!(session_snapshot(label, owner_b, DEFAULT_SESSION_IDLE_TTL).is_some());
        assert_eq!(
            end_sessions_for_owner(owner_b, SessionEndReason::ProcessExit),
            1
        );
    }

    #[test]
    fn an_explicit_end_checked_for_one_owner_spares_the_next_owner() {
        let label = "test-explicit-bound-end-P1Q2R3";
        let owner_a = "test-explicit-bound-end-transport-a";
        let owner_b = "test-explicit-bound-end-transport-b";
        let begin = |owner| begin(label, owner);
        drop(begin(owner_a).unwrap());
        assert!(session_snapshot(label, owner_a, DEFAULT_SESSION_IDLE_TTL).is_some());
        // A closes and B claims the label after A's end_session passed its
        // owner check but before it ended anything.
        end_sessions_for_owner(owner_a, SessionEndReason::ProcessExit);
        drop(begin(owner_b).expect("B claims the released label"));
        let bound = End {
            bound_to: Some(owner_a),
            ..End::EXPLICIT
        };
        finish_session_end(label, bound);
        assert!(session_snapshot(label, owner_b, DEFAULT_SESSION_IDLE_TTL).is_some());
        assert!(!end_session_for_owner(label, owner_a));
        assert!(end_session_for_owner(label, owner_b));
        assert!(is_session_ended(label));
        assert_eq!(
            end_sessions_for_owner(owner_b, SessionEndReason::ProcessExit),
            0
        );
    }

    #[test]
    fn a_closed_transport_cannot_claim_a_label_with_a_late_call() {
        let label = "test-late-closed-owner-label-K3L4M5";
        let owner_a = "test-late-closed-owner-transport-a";
        let owner_b = "test-late-closed-owner-transport-b";
        let begin = |owner| begin(label, owner);
        let start = |owner| start(label, owner);

        // A closes while it holds no label; a call it sent earlier lands after.
        assert_eq!(
            end_sessions_for_owner(owner_a, SessionEndReason::ProcessExit),
            0
        );
        assert_eq!(begin(owner_a).err(), Some(DispatchRefusal::TransportClosed));
        assert_eq!(start(owner_a), Err(DispatchRefusal::TransportClosed));
        assert!(!recreates_on_next_call(label, owner_a));

        // The label stays free for every other transport.
        drop(begin(owner_b).unwrap());
        assert_eq!(start(owner_b), Ok(false));
        assert_eq!(
            end_sessions_for_owner(owner_b, SessionEndReason::ProcessExit),
            1
        );
        forget_ended_sessions_with_prefix("test-late-closed-owner-");
    }

    #[test]
    fn a_closed_transport_stays_refused_until_its_runtime_forgets_it() {
        let label = "test-forgotten-owner-label-F7A8B9";
        let ended_label = "test-forgotten-owner-ended-F7A8B9";
        let owner_a = "test-forgotten-owner-transport-a";
        let owner_b = "test-forgotten-owner-transport-b";
        let closed = |owner: &str| sessions().is_closed(owner);

        drop(begin(owner_a, owner_a).unwrap());
        drop(begin(label, owner_a).unwrap());
        drop(begin(ended_label, owner_a).unwrap());
        assert!(end_session_for_owner(ended_label, owner_a));
        assert_eq!(
            end_sessions_for_owner(owner_a, SessionEndReason::ProcessExit),
            2
        );

        // Another transport claims both of A's labels.
        drop(begin(label, owner_b).unwrap());
        assert_eq!(start(ended_label, owner_b), Ok(true));

        // With no ended episode left naming A, its late calls stay refused.
        assert!(is_session_ended(owner_a));
        assert_eq!(begin(owner_a, owner_b).err(), Some(DispatchRefusal::Ended));
        assert_eq!(begin(owner_a, owner_a).err(), Some(DispatchRefusal::Ended));
        assert_eq!(
            begin(label, owner_a).err(),
            Some(DispatchRefusal::TransportClosed)
        );
        assert_eq!(
            begin("test-forgotten-owner-fresh-F7A8B9", owner_a).err(),
            Some(DispatchRefusal::TransportClosed)
        );
        assert_eq!(
            end_sessions_for_owner(owner_b, SessionEndReason::ProcessExit),
            2
        );

        // Destroying the runtime drops the record with its ended episodes.
        assert!(closed(owner_a));
        forget_ended_sessions_with_prefix("test-forgotten-owner-");
        assert!(!closed(owner_a) && !closed(owner_b));
    }

    #[test]
    fn a_closed_transport_no_label_names_is_forgotten_after_its_grace() {
        let label = "test-grace-closed-owner-label-G1H2";
        let idle = "test-grace-closed-owner-transport-idle";
        let labelled = "test-grace-closed-owner-transport-labelled";
        drop(begin(label, labelled).unwrap());
        assert_eq!(
            end_sessions_for_owner(idle, SessionEndReason::ProcessExit),
            0
        );
        assert_eq!(
            end_sessions_for_owner(labelled, SessionEndReason::ProcessExit),
            1
        );

        {
            let table = sessions();
            // Prune a copy: pruning the shared set past the grace would
            // forget owners that tests running in parallel just closed.
            let mut closed = table
                .closed_transports
                .iter()
                .filter(|(owner, _)| [idle, labelled].contains(&owner.as_str()))
                .map(|(owner, closed_at)| (owner.clone(), *closed_at))
                .collect::<HashMap<_, _>>();
            let now = Instant::now();
            forget_closed_owners(&table.episodes, &mut closed, now);
            assert!(closed.contains_key(idle) && closed.contains_key(labelled));
            forget_closed_owners(&table.episodes, &mut closed, now + CLOSED_OWNER_GRACE);
            assert!(!closed.contains_key(idle), "nothing names it");
            assert!(
                closed.contains_key(labelled),
                "its ended episode still names it"
            );
        }
        forget_ended_sessions_with_prefix("test-grace-closed-owner-");
    }

    #[test]
    fn every_new_episode_of_an_id_gets_a_larger_episode_id() {
        let sid = "test-episode-id-revival-P4Q5";
        let owner = "test-episode-id-revival-owner";
        let start = || start(sid, owner);
        let live = || match episode_status(sid) {
            EpisodeStatus::Live(id) => id,
            other => panic!("expected a live episode, got {other:?}"),
        };
        assert_eq!(episode_status(sid), EpisodeStatus::Absent);
        assert_eq!(start(), Ok(false));
        let first = live();
        assert_eq!(start(), Ok(false));
        assert_eq!(live(), first, "a repeated start keeps its episode");

        // An end while a call is in flight leaves the episode ending.
        let guard = begin(sid, owner).unwrap();
        assert!(end_session_for_owner(sid, owner));
        assert_eq!(episode_status(sid), EpisodeStatus::Ending(first));
        drop(guard);
        assert_eq!(episode_status(sid), EpisodeStatus::Ended(first));

        assert_eq!(start(), Ok(true));
        let second = live();
        assert!(second > first);

        // The idle sweep's recreation by the next call is a new episode too.
        assert_eq!(evict_idle_with_prefix(Duration::ZERO, sid).len(), 1);
        drop(begin(sid, owner).unwrap());
        assert!(live() > second);
        assert!(end_session_for_owner(sid, owner));
        forget_ended_sessions_with_prefix(sid);
    }

    #[test]
    fn concurrent_first_dispatches_share_one_lifecycle_record() {
        let sid = "test-concurrent-first-session-D4E5F6";
        let owner = "test-concurrent-first-owner";
        let barrier = Arc::new(Barrier::new(9));
        let mut workers = Vec::new();
        for _ in 0..8 {
            let barrier = barrier.clone();
            workers.push(std::thread::spawn(move || {
                barrier.wait();
                let guard = begin_session_dispatch(
                    sid,
                    None,
                    owner,
                    true,
                    SessionTransport::McpStdio,
                    SessionClientKind::Mcp,
                )
                .expect("same owner may join its implicit lifecycle");
                barrier.wait();
                drop(guard);
            }));
        }
        barrier.wait();
        barrier.wait();
        assert_eq!(
            list_session_snapshots(owner, DEFAULT_SESSION_IDLE_TTL)
                .into_iter()
                .filter(|snapshot| snapshot.runtime_id == sid)
                .count(),
            1
        );
        for worker in workers {
            worker.join().unwrap();
        }
        assert!(end_session_for_owner(sid, owner));
    }

    #[test]
    fn end_waits_for_in_flight_dispatch_and_cleanup_runs_once() {
        let sid = "test-in-flight-end-session-F7A8B9";
        let owner = "test-in-flight-end-owner";
        let cleanup_calls = Arc::new(AtomicUsize::new(0));
        let cleanup_calls_for_hook = cleanup_calls.clone();
        let _registration = register_scoped_session_end_hook(move |ended| {
            if ended == sid {
                cleanup_calls_for_hook.fetch_add(1, Ordering::SeqCst);
            }
        });
        let guard = begin_session_dispatch(
            sid,
            None,
            owner,
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .unwrap();

        activate_session(
            sid,
            None,
            owner,
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .expect("idempotent start must preserve the live dispatch record");

        assert!(!is_session_ending(sid));
        assert!(!end_session_for_owner(sid, "unrelated-owner"));
        assert!(!is_session_ending(sid));
        assert!(end_session_for_owner(sid, owner));
        assert!(is_session_ending(sid));
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 0);
        let snapshot = session_snapshot(sid, owner, DEFAULT_SESSION_IDLE_TTL).unwrap();
        assert!(snapshot.ending);
        assert!(!is_session_ended(sid));
        assert!(!evict_idle_with_prefix(Duration::ZERO, sid)
            .iter()
            .any(|id| id == sid));

        drop(guard);
        assert!(is_session_ended(sid));
        assert!(is_session_ending(sid));
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);
        assert!(end_session_for_owner(sid, owner));
        assert_eq!(cleanup_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn trusted_idle_ttl_override_controls_snapshot_and_eviction() {
        let sid = "test-trusted-lifecycle-ttl-A9B0C1";
        let owner = "test-trusted-lifecycle-ttl-owner";
        let ttl = Duration::from_millis(1);
        start_session(&SessionClaim::new(
            sid,
            Some("trusted-ttl"),
            owner,
            Some(ttl),
        ))
        .unwrap();
        let snapshot = session_snapshot(sid, owner, Duration::from_secs(3600)).unwrap();
        assert!(snapshot.expires_in <= Duration::from_millis(1));
        let operator_snapshot = list_session_snapshots_with_prefix(
            "test-trusted-lifecycle-ttl-",
            Duration::from_secs(3600),
        )
        .into_iter()
        .find(|snapshot| snapshot.runtime_id == sid)
        .unwrap();
        assert!(operator_snapshot.expires_in <= Duration::from_millis(1));

        std::thread::sleep(Duration::from_millis(5));
        assert_eq!(
            evict_idle_with_prefix(Duration::from_secs(3600), sid),
            vec![sid.to_owned()],
            "the trusted per-session TTL must override the runtime fallback"
        );
    }

    #[test]
    fn partial_cleanup_retries_only_failed_hooks_then_allows_revival() {
        let sid = "test-partial-cleanup-retry-C8D9E0";
        let retryable_calls = Arc::new(AtomicUsize::new(0));
        let retryable_for_hook = retryable_calls.clone();
        let _retryable =
            register_scoped_fallible_session_end_hook("retryable-test-hook", move |ended| {
                if ended != sid {
                    return Ok(());
                }
                let attempt = retryable_for_hook.fetch_add(1, Ordering::SeqCst);
                if attempt == 0 {
                    Err("synthetic first-attempt failure".into())
                } else {
                    Ok(())
                }
            });
        let successful_calls = Arc::new(AtomicUsize::new(0));
        let successful_for_hook = successful_calls.clone();
        let _successful = register_scoped_session_end_hook(move |ended| {
            if ended == sid {
                successful_for_hook.fetch_add(1, Ordering::SeqCst);
            }
        });

        use_session(sid).unwrap();
        end_session(sid);
        assert!(is_session_ended(sid));
        assert_eq!(retryable_calls.load(Ordering::SeqCst), 1);
        assert_eq!(successful_calls.load(Ordering::SeqCst), 1);

        let report = retry_session_cleanup(sid);
        assert!(report.complete);
        assert!(report.failures.is_empty());
        assert_eq!(retryable_calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            successful_calls.load(Ordering::SeqCst),
            1,
            "successful cleanup hooks must not run twice"
        );
        assert!(revive_session(sid));
    }

    #[test]
    fn only_the_owner_recreates_an_idle_ended_session_on_its_next_call() {
        let pid = std::process::id();
        let implicit = format!("idle-recreate-implicit-{pid}");
        let named = format!("idle-recreate-named-{pid}");
        let named_owner = format!("idle-recreate-named-owner-{pid}");
        let begin = |id: &str, label: Option<&str>, owner: &str| {
            begin_session_dispatch(
                id,
                label,
                owner,
                label.is_none(),
                SessionTransport::McpStdio,
                SessionClientKind::Mcp,
            )
        };
        // Fail at the idle end and at the first recreation attempt.
        let failures = Arc::new(AtomicUsize::new(2));
        let failures_for_hook = failures.clone();
        let observed = implicit.clone();
        let _hook = register_scoped_fallible_session_end_hook("idle-recreate-test", move |id| {
            if id == observed
                && failures_for_hook
                    .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |left| {
                        left.checked_sub(1)
                    })
                    .is_ok()
            {
                return Err("synthetic cleanup failure".into());
            }
            Ok(())
        });

        drop(begin(&implicit, None, &implicit).unwrap());
        drop(begin(&named, Some("named"), &named_owner).unwrap());
        assert_eq!(
            evict_idle_with_prefix(Duration::ZERO, &implicit),
            std::slice::from_ref(&implicit)
        );
        assert_eq!(
            evict_idle_with_prefix(Duration::ZERO, &named),
            std::slice::from_ref(&named)
        );

        // Another transport cannot claim the named label or the unnamed id.
        assert!(!recreates_on_next_call(&named, "another-transport"));
        assert_eq!(
            begin(&named, Some("named"), "another-transport").err(),
            Some(DispatchRefusal::Ended)
        );
        // The label's owner gets it back on its next ordinary call.
        assert!(recreates_on_next_call(&named, &named_owner));
        let guard = begin(&named, Some("named"), &named_owner).expect("named recreated");
        assert!(!is_session_ended(&named));
        assert!(
            session_snapshot(&named, &named_owner, DEFAULT_SESSION_IDLE_TTL)
                .is_some_and(|snapshot| snapshot.public_label.as_deref() == Some("named"))
        );
        drop(guard);
        // An explicit end of the label stays terminal until start_session.
        end_session(&named);
        assert!(!recreates_on_next_call(&named, &named_owner));
        assert_eq!(
            begin(&named, Some("named"), &named_owner).err(),
            Some(DispatchRefusal::Ended)
        );
        // Another transport cannot claim the unnamed id.
        assert_eq!(
            begin(&implicit, None, "another-transport").err(),
            Some(DispatchRefusal::Ended)
        );
        // Unfinished cleanup is retried by the call and blocks recreation.
        assert!(recreates_on_next_call(&implicit, &implicit));
        assert_eq!(
            begin(&implicit, None, &implicit).err(),
            Some(DispatchRefusal::CleanupIncomplete)
        );
        let guard = begin(&implicit, None, &implicit).expect("recreated after cleanup");
        assert!(!is_session_ended(&implicit));
        assert!(
            session_snapshot(&implicit, &implicit, DEFAULT_SESSION_IDLE_TTL)
                .is_some_and(|snapshot| snapshot.implicit)
        );
        drop(guard);

        // An explicit end stays terminal until start_session.
        end_session(&implicit);
        assert!(!recreates_on_next_call(&implicit, &implicit));
        assert_eq!(
            begin(&implicit, None, &implicit).err(),
            Some(DispatchRefusal::Ended)
        );
        assert!(revive_session(&implicit));
        assert!(revive_session(&named));
    }

    #[test]
    fn revive_clears_the_tombstone_for_an_ended_id() {
        let sid = "test-revive-session-445566";
        use_session(sid).unwrap();
        end_session(sid);
        assert!(is_session_ended(sid), "ended id is tombstoned");

        // Explicit re-declare revives it: tombstone cleared, returns true.
        assert!(revive_session(sid), "revive reports the id was ended");
        assert!(!is_session_ended(sid), "revived id is live again");

        // Reviving a live (or never-ended) id is a no-op returning false.
        assert!(!revive_session(sid), "reviving a live id is a no-op");
        assert!(!revive_session("test-never-ended-778899"));
    }

    #[test]
    fn runtime_revoke_retains_tombstones_until_revival_or_runtime_teardown() {
        let prefix = "__cua_runtime_00112233445566778899aabbccddeeff:";
        let sid = format!("{prefix}revoked-session");
        use_session(&sid).unwrap();

        assert_eq!(revoke_sessions_with_prefix(prefix), 1);
        assert!(is_session_ended(&sid));
        assert!(use_session(&sid).is_err());
        assert!(
            !has_session_activity(&sid),
            "ordinary traffic must not resurrect a revoked runtime session"
        );

        assert!(revive_session(&sid));
        use_session(&sid).unwrap();
        assert!(has_session_activity(&sid));
        end_session(&sid);
        assert_eq!(forget_ended_sessions_with_prefix(prefix), 1);
        assert!(!is_session_ended(&sid));
    }

    #[test]
    fn a_terminal_end_during_idle_cleanup_blocks_revival_until_its_hooks_ran() {
        let sid = "__cua_runtime_idle-then-terminal:named";
        let owner = "idle-then-terminal-owner";
        activate_session(
            sid,
            Some("named"),
            owner,
            false,
            SessionTransport::Daemon,
            SessionClientKind::Cli,
        )
        .unwrap();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let seen = reasons.clone();
        let _hook = register_scoped_session_end_hook(move |id| {
            if id != sid {
                return;
            }
            let reason = session_end_reason(id);
            seen.lock().unwrap().push(reason);
            if reason == Some(SessionEndReason::IdleTimeout) {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
        });

        let idle = std::thread::spawn(|| evict_idle_with_prefix(Duration::ZERO, sid));
        entered_rx.recv().unwrap();
        end_session(sid);
        assert!(
            start(sid, owner).is_err(),
            "revival must wait for the terminal end's hooks"
        );

        release_tx.send(()).unwrap();
        assert_eq!(idle.join().unwrap(), vec![sid.to_owned()]);
        assert_eq!(
            *reasons.lock().unwrap(),
            [
                Some(SessionEndReason::IdleTimeout),
                Some(SessionEndReason::Explicit)
            ]
        );
        assert_eq!(start(sid, owner), Ok(true));
        end_session(sid);
    }

    #[test]
    fn a_revival_during_a_slow_end_stays_active() {
        let sid = "__cua_runtime_slow-end:named";
        let owner = "slow-end-owner";
        let start = || start(sid, owner);
        start().unwrap();
        // An end reads the cursor only for an observer.
        let _ = probe_observer();
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = Mutex::new(release_rx);
        let reader = register_scoped_cursor_outcome_reader(Arc::new(move |id| {
            if id == sid {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
            }
            bounded_cursor_outcome(false, false, false, None, false, 0)
        }));

        let end = std::thread::spawn(|| end_session(sid));
        entered_rx.recv().unwrap();
        // The end is waiting on a cursor reader; a revival in that window
        // runs the cleanup itself before activating the new episode.
        assert_eq!(start(), Ok(true));
        release_tx.send(()).unwrap();
        end.join().unwrap();

        assert!(has_session_activity(sid));
        drop(reader);
        end_session(sid);
    }

    /// An end that finds a call in flight waits for it instead of running
    /// cleanup under it.
    #[test]
    fn an_end_waits_for_the_call_in_flight() {
        let sid = "test-end-after-admit-SE5";
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let seen = reasons.clone();
        let _hook = register_scoped_session_end_hook(move |id| {
            if id == sid {
                seen.lock().unwrap().push(session_end_reason(id));
            }
        });
        use_session(sid).unwrap();
        let call = begin_session_dispatch(
            sid,
            None,
            sid,
            false,
            SessionTransport::Daemon,
            SessionClientKind::Direct,
        )
        .unwrap();
        end_session(sid);
        assert!(
            !is_session_ended(sid),
            "the admitted call keeps its session"
        );
        assert!(
            reasons.lock().unwrap().is_empty(),
            "no cleanup under a live call"
        );
        drop(call);
        assert!(
            is_session_ended(sid),
            "the end completes when the call ends"
        );
        assert_eq!(*reasons.lock().unwrap(), [Some(SessionEndReason::Explicit)]);
    }

    #[test]
    fn an_end_session_deferred_behind_a_late_call_keeps_its_label_refused() {
        let label = "test-late-explicit-end-L4T3";
        let owner_a = "test-late-explicit-end-transport-a";
        let owner_b = "test-late-explicit-end-transport-b";
        let call = begin(label, owner_a).unwrap();
        end_session(label);
        drop(call);
        assert!(is_session_ended(label));
        end_sessions_for_owner(owner_a, SessionEndReason::ProcessExit);
        assert!(
            !recreates_on_next_call(label, owner_b),
            "a label ended with end_session waits for a start_session"
        );
    }

    #[test]
    fn a_terminal_end_overrides_an_idle_end_deferred_behind_a_dispatch() {
        let sid = "__cua_runtime_deferred-idle:named";
        let owner = "deferred-idle-owner";
        let guard = begin_session_dispatch(
            sid,
            Some("named"),
            owner,
            false,
            SessionTransport::Daemon,
            SessionClientKind::Cli,
        )
        .unwrap();
        let reasons = Arc::new(Mutex::new(Vec::new()));
        let seen = reasons.clone();
        let _hook = register_scoped_session_end_hook(move |id| {
            if id == sid {
                seen.lock().unwrap().push(session_end_reason(id));
            }
        });

        finish_session_end(sid, End::because(SessionEndReason::IdleTimeout));
        end_session(sid);
        drop(guard);

        assert_eq!(*reasons.lock().unwrap(), [Some(SessionEndReason::Explicit)]);
        assert!(is_session_ended(sid));
        assert_eq!(start(sid, owner), Ok(true));
    }

    /// Revoke-all latches the runtime before it ends the sessions it can see.
    /// A call that passed its context check just before must not start an
    /// episode, under an old label or a fresh one, that nothing would end.
    #[test]
    fn a_suspended_runtime_admits_no_call_and_starts_no_session() {
        let scope = "5afe0000000000000000000000000001";
        let owner = format!("__cua_runtime_{scope}:transport");
        let old = format!("__cua_runtime_{scope}:old");
        let fresh = format!("__cua_runtime_{scope}:fresh");
        let running = begin(&old, &owner).unwrap();
        assert!(suspend_runtime_scope(scope));
        for sid in [&old, &fresh, &owner] {
            assert_eq!(begin(sid, &owner).err(), Some(DispatchRefusal::Suspended));
            assert_eq!(start(sid, &owner), Err(DispatchRefusal::Suspended));
        }
        // The suspension stops new calls, not the end of running ones.
        assert_eq!(revoke_sessions_with_prefix(&owner[..owner.len() - 9]), 1);
        drop(running);
        assert!(is_session_ended(&old));
        assert_eq!(episode_status(&fresh), EpisodeStatus::Absent);
        assert!(forget_suspended_runtime_scope(scope));
        drop(begin(&fresh, &owner).unwrap());
        end_session(&fresh);
        forget_ended_sessions_with_prefix(&owner[..owner.len() - 9]);
    }

    /// Dropping a registration releases what its callback captured, which may
    /// itself use the session table.
    #[test]
    fn a_callback_may_use_the_session_table_while_it_drops() {
        struct UsesTable;
        impl Drop for UsesTable {
            fn drop(&mut self) {
                let _ = session_end_hook_count();
            }
        }
        let captured = UsesTable;
        let hook = register_scoped_session_end_hook(move |_| {
            let _ = &captured;
        });
        drop(hook);
    }

    #[test]
    fn revive_is_noop_for_anonymous_ids() {
        // The anonymous fallback is never tracked, so there is nothing to revive.
        assert!(!revive_session("default"));
        assert!(!revive_session(""));
    }

    #[test]
    fn tool_context_accepts_trusted_implicit_session_and_uses_fixed_action_classes() {
        let _ = probe_observer();
        assert!(begin_tool_call(
            "click",
            &serde_json::json!({"_session_id": "private-fallback"}),
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .is_some());
        assert!(begin_tool_call(
            "click",
            &serde_json::json!({"session": "default"}),
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .is_none());

        let pointer = begin_tool_call(
            "click",
            &serde_json::json!({"session": "test-action-pointer-AB12"}),
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .unwrap();
        assert!(pointer.computer_action);

        let page_write = begin_tool_call(
            "browser_cdp",
            &serde_json::json!({
                "session": "test-action-page-write-CD34",
                "method": "Input.insertText",
                "params": {"text": "not retained"}
            }),
            true,
            SessionTransport::McpHttp,
            SessionClientKind::Mcp,
        )
        .unwrap();
        assert!(page_write.computer_action);
        assert!(!format!("{}", page_write.computer_action).contains("not retained"));

        let state_read = begin_tool_call(
            "get_window_state",
            &serde_json::json!({"session": "test-action-read-GH78"}),
            true,
            SessionTransport::Daemon,
            SessionClientKind::Direct,
        )
        .unwrap();
        assert!(!state_read.computer_action);

        assert_eq!(
            capture_modality_for(
                "click",
                &serde_json::json!({
                    "target": {"kind": "window", "pid": 7, "window_id": 9}
                }),
            ),
            Some(CaptureModality::Window)
        );
        assert_eq!(
            capture_modality_for(
                "click",
                &serde_json::json!({
                    "target": {"kind": "desktop", "display_id": "primary"}
                }),
            ),
            Some(CaptureModality::Desktop)
        );
    }

    #[test]
    fn observer_distinguishes_explicit_idle_revival_and_control_cleanup() {
        let probe = probe_observer();
        let _reader = register_scoped_cursor_outcome_reader(Arc::new(|_| {
            bounded_cursor_outcome(true, true, true, Some("cua.default"), false, 2)
        }));
        let explicit = "test-observer-explicit-IJ90";
        begin_tool_call(
            "start_session",
            &serde_json::json!({"session": explicit}),
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .unwrap();
        end_session(explicit);

        let idle = "test-observer-idle-KL12";
        begin_tool_call(
            "click",
            &serde_json::json!({"session": idle}),
            true,
            SessionTransport::McpHttp,
            SessionClientKind::Mcp,
        )
        .unwrap();
        finish_session_end(idle, End::because(SessionEndReason::IdleTimeout));

        let revived = "test-observer-revived-MN34";
        use_session(revived).unwrap();
        end_session(revived);
        begin_tool_call(
            "start_session",
            &serde_json::json!({"session": revived}),
            true,
            SessionTransport::Daemon,
            SessionClientKind::PythonSdk,
        )
        .unwrap();

        let control = "test-observer-control-OP56";
        begin_tool_call(
            "click",
            &serde_json::json!({"session": control}),
            true,
            SessionTransport::McpStdio,
            SessionClientKind::Mcp,
        )
        .unwrap();
        fire_session_end(control);

        let runtime_owned = "test-observer-runtime-owned-QR78";
        begin_tool_call_with_state(
            "click",
            &serde_json::json!({"session": runtime_owned}),
            true,
            SessionTransport::Daemon,
            SessionClientKind::Direct,
            Some(SessionObservationState { ended: false }),
        )
        .unwrap();

        let starts = probe.starts.lock().unwrap();
        assert!(starts.iter().any(|(id, observation)| {
            id == explicit
                && observation.declaration == SessionDeclaration::StartSession
                && !observation.revived
                && observation.client_kind == SessionClientKind::Mcp
        }));
        assert!(starts.iter().any(|(id, observation)| {
            id == idle
                && observation.declaration == SessionDeclaration::ImplicitFirstAction
                && observation.transport == SessionTransport::McpHttp
        }));
        assert!(starts
            .iter()
            .any(|(id, observation)| id == revived && observation.revived));
        assert!(starts.iter().any(|(id, observation)| {
            id == runtime_owned
                && observation.declaration == SessionDeclaration::ImplicitFirstAction
        }));
        drop(starts);

        let ends = probe.ends.lock().unwrap();
        assert!(ends.iter().any(|(id, reason, cursor)| {
            id == explicit
                && *reason == SessionEndReason::Explicit
                && cursor.is_some_and(|value| {
                    value.theme == CursorThemeCategory::Default && value.active_cursor_count == 2
                })
        }));
        assert!(ends
            .iter()
            .any(|(id, reason, _)| { id == idle && *reason == SessionEndReason::IdleTimeout }));
        assert!(!ends.iter().any(|(id, _, _)| id == control));
    }

    /// cua-spacesd's `/mcp` ends a run by its public transport id, while the
    /// registry keyed the run's sessions (and cursors) by the runtime-private
    /// id. The end must reach those keys, including labelled sessions the
    /// run owns, and must not touch another run.
    #[test]
    fn trusted_adapter_transport_end_reaches_runtime_scoped_sessions() {
        let registry = crate::session_authorization::configured_registry().unwrap();
        let transport = "agent-test-trusted-end-7f3a";
        let other = "agent-test-trusted-end-other-7f3a";
        let scoped = registry.runtime_session_key(transport);
        let labelled = registry.runtime_session_key("test-trusted-end-label-7f3a");
        let other_scoped = registry.runtime_session_key(other);
        let ended = Arc::new(Mutex::new(Vec::<String>::new()));
        let seen = ended.clone();
        let _hook = register_scoped_session_end_hook(move |id| {
            seen.lock().unwrap().push(id.to_owned());
        });
        for (id, label, owner) in [
            (&scoped, None, &scoped),
            (&labelled, Some("test-trusted-end-label-7f3a"), &scoped),
            (&other_scoped, None, &other_scoped),
        ] {
            drop(
                begin_session_dispatch(
                    id,
                    label,
                    owner,
                    label.is_none(),
                    SessionTransport::McpHttp,
                    SessionClientKind::Mcp,
                )
                .unwrap(),
            );
        }

        assert_eq!(end_trusted_adapter_transport(transport), 2);
        let ended = ended.lock().unwrap().clone();
        assert!(ended.contains(&scoped), "{ended:?}");
        assert!(ended.contains(&labelled), "{ended:?}");
        assert!(!ended.contains(&other_scoped), "{ended:?}");
        assert!(is_session_ended(&scoped) && is_session_ended(&labelled));
        assert!(!is_session_ended(&other_scoped));
        assert!(!is_session_ended(transport), "the bare id is not a session");

        // A transport that never owned a session ends nothing.
        assert_eq!(
            end_trusted_adapter_transport("agent-test-never-seen-7f3a"),
            0
        );
        assert_eq!(end_trusted_adapter_transport("default"), 0);
        end_session(&other_scoped);
    }
}
