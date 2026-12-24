// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Visibility lifecycle of the on-screen agent cursor overlay.
//!
//! Every platform overlay (macOS, Windows, X11, Wayland layer-shell and the
//! GNOME Shell helper) follows the same contract, kept here so the adapters
//! stay thin:
//!
//! - **Session end.** When the driver session that owns a cursor ends
//!   (`end_session`, `DELETE /mcp`, a closed transport, idle eviction), that
//!   cursor is hidden at once. Nothing fades for longer than
//!   [`AGENT_CURSOR_FADE`], which is well under the 300 ms bound.
//! - **Idle.** A cursor with no activity for [`AGENT_CURSOR_IDLE_TIMEOUT`]
//!   fades out over [`AGENT_CURSOR_FADE`] and reappears on its next action.
//!   The timeout is the one presence uses to drop an idle agent participant
//!   (`libs/cua/proto/PRESENCE.md` section 5), so the in-guest overlay and every
//!   remote client stop drawing an idle agent at the same moment.
//! - **Independence.** Each session owns its own cursor. Ending or idling
//!   one session never hides another's.
//! - **Origin.** Only agent input draws an agent cursor. Input a trusted host
//!   relays for a human (a Cua Spaces viewer clicking through a media
//!   stream) is marked [`InputOrigin::Human`] with the private
//!   [`INPUT_ORIGIN_ARG`]; its session never draws the overlay, because the
//!   viewer already sees its own cursor and a second, agent-styled one on
//!   the guest desktop would misattribute the human's action. Every platform
//!   overlay checks [`overlay_suppressed`] at its single command entry point,
//!   and an embedder publishing presence from the cursor hook checks
//!   [`input_origin`] so a human's input never appears as an agent.

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

/// Private (underscore-prefixed, so never caller-forgeable) tool argument a
/// trusted adapter sets to say who originated the input: `"human"` or
/// `"agent"`. Public callers' reserved arguments are stripped at every
/// ingress, so an agent cannot hide its cursor by claiming to be a human.
pub const INPUT_ORIGIN_ARG: &str = "_input_origin";

/// Who originated a driver session's input.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputOrigin {
    /// An agent (MCP, SDK, CLI). The default; draws the agent cursor.
    #[default]
    Agent,
    /// A human whose client draws its own cursor. Draws no agent cursor.
    Human,
}

impl InputOrigin {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::Human => "human",
        }
    }

    /// Parse the [`INPUT_ORIGIN_ARG`] value; anything else is `None`.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "agent" => Some(Self::Agent),
            "human" => Some(Self::Human),
            _ => None,
        }
    }

    /// Whether input of this origin draws the in-guest agent cursor.
    pub fn draws_agent_cursor(self) -> bool {
        self == Self::Agent
    }
}

#[derive(Default)]
struct CursorPolicy {
    origin: InputOrigin,
    explicit: bool,
}

fn origins() -> &'static Mutex<HashMap<String, CursorPolicy>> {
    static ORIGINS: OnceLock<Mutex<HashMap<String, CursorPolicy>>> = OnceLock::new();
    ORIGINS.get_or_init(Default::default)
}

/// Record the origin of the input a cursor key (a driver session) carries.
/// The registry calls this for each call with trusted origin evidence; an
/// `Agent` origin clears a previous human mark without enabling a cursor.
pub fn set_input_origin(cursor_key: &str, origin: InputOrigin) {
    if cursor_key.is_empty() || cursor_key == "default" {
        return;
    }
    let mut origins = origins().lock().unwrap_or_else(|e| e.into_inner());
    if origin == InputOrigin::Agent && !origins.get(cursor_key).is_some_and(|p| p.explicit) {
        origins.remove(cursor_key);
    } else {
        origins.entry(cursor_key.to_owned()).or_default().origin = origin;
    }
}

/// The origin of a cursor key's input: [`InputOrigin::Agent`] unless a
/// trusted adapter marked it human.
pub fn input_origin(cursor_key: &str) -> InputOrigin {
    origins()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(cursor_key)
        .map(|p| p.origin)
        .unwrap_or_default()
}

/// Only a successful live cursor command opts a session into foreground
/// visualization. A saved style or an identity alone does not.
pub fn set_explicit_cursor(session: &str, enabled: bool) {
    let mut policies = origins().lock().unwrap_or_else(|e| e.into_inner());
    if enabled {
        policies.entry(session.to_owned()).or_default().explicit = true;
    } else if let Some(policy) = policies.get_mut(session) {
        policy.explicit = false;
        if policy.origin == InputOrigin::Agent {
            policies.remove(session);
        }
    }
}

pub fn cursor_session(args: &serde_json::Value) -> Option<&str> {
    ["session", "_session_id"]
        .into_iter()
        .find_map(|k| args.get(k)?.as_str().filter(|s| !s.is_empty()))
}

/// An empty key suppresses native placement, animation and render commands
/// before any work is scheduled. Cursor identity on the isolated route
/// keeps each platform's anonymous and legacy-session behavior.
pub fn input_cursor_key(
    args: &serde_json::Value,
    platform: cua_driver_contract::Platform,
) -> String {
    use cua_driver_contract::Platform;
    if !crate::desktop_state::Dispatch::draw_cursor() {
        return String::new();
    }
    match platform {
        Platform::Linux => crate::tool_args::resolve_session_key(args),
        Platform::Windows => crate::tool_args::session_key(args).unwrap_or_default(),
        Platform::Macos => cursor_session(args).map(str::to_owned).unwrap_or_else(|| {
            static ID: OnceLock<String> = OnceLock::new();
            ID.get_or_init(|| format!("auto-{:x}", std::process::id()))
                .clone()
        }),
    }
}

pub(crate) fn explicit_cursor(args: &serde_json::Value) -> bool {
    let Some(key) = cursor_session(args) else {
        return false;
    };
    origins()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .get(key)
        .is_some_and(|p| p.explicit && p.origin.draws_agent_cursor())
}

/// Whether the overlay must drop every command for this cursor key. Each
/// platform overlay's command entry point calls this; see the module docs.
pub fn overlay_suppressed(cursor_key: &str) -> bool {
    !crate::desktop_state::Dispatch::draw_cursor() || !input_origin(cursor_key).draws_agent_cursor()
}

/// Forget a session's origin (its session ended).
pub fn forget_input_origin(cursor_key: &str) {
    origins()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(cursor_key);
}

/// How long an agent cursor may sit without activity before it fades out.
///
/// This is also cua-spacesd's presence `AGENT_IDLE`, the timeout after which an
/// agent participant without a stream leaves with `LEAVE_REASON_TIMEOUT`.
pub const AGENT_CURSOR_IDLE_TIMEOUT: Duration = Duration::from_secs(15);

/// Length of the idle fade. Session end hides at once, so no overlay spends
/// more than this fading a cursor out.
pub const AGENT_CURSOR_FADE: Duration = Duration::from_millis(180);

/// Alpha below which a fading cursor counts as gone.
pub const AGENT_CURSOR_HIDDEN_ALPHA: f64 = 0.004;

/// [`AGENT_CURSOR_IDLE_TIMEOUT`] in milliseconds, the unit of the public
/// `idle_hide_ms` motion setting.
pub fn default_idle_hide_ms() -> f64 {
    AGENT_CURSOR_IDLE_TIMEOUT.as_secs_f64() * 1000.0
}

/// Whether `idle_hide_ms` enables idle hiding (positive and finite).
fn idle_hiding(idle_hide_ms: f64) -> bool {
    idle_hide_ms.is_finite() && idle_hide_ms > 0.0
}

/// Opacity of a cursor that has been idle for `idle_secs`, with the fade
/// starting after `idle_hide_ms` (0 disables idle hiding).
pub fn idle_alpha(idle_secs: f64, idle_hide_ms: f64) -> f64 {
    if !idle_hiding(idle_hide_ms) {
        return 1.0;
    }
    let fade_start = idle_hide_ms / 1000.0;
    let fade = AGENT_CURSOR_FADE.as_secs_f64();
    if idle_secs <= fade_start {
        1.0
    } else if idle_secs >= fade_start + fade {
        0.0
    } else {
        1.0 - (idle_secs - fade_start) / fade
    }
}

/// Idle and session-end state of one agent cursor, advanced by the render
/// loop's frame delta.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AgentCursorVisibility {
    idle_secs: f64,
    ended: bool,
}

impl Default for AgentCursorVisibility {
    fn default() -> Self {
        Self::new()
    }
}

impl AgentCursorVisibility {
    pub const fn new() -> Self {
        Self {
            idle_secs: 0.0,
            ended: false,
        }
    }

    /// The session acted through this cursor: show it and restart the idle
    /// clock. An ended cursor stays hidden; the owning session must be
    /// revived first (see [`Self::revive`]).
    pub fn activity(&mut self) {
        self.idle_secs = 0.0;
    }

    /// The owning session ended: hide at once.
    pub fn end(&mut self) {
        self.ended = true;
    }

    /// An explicit `start_session` revived the owning session.
    pub fn revive(&mut self) {
        self.ended = false;
        self.idle_secs = 0.0;
    }

    /// Advance by `dt` seconds. `busy` (a glide, spring or click in progress)
    /// counts as activity.
    pub fn tick(&mut self, dt: f64, busy: bool) {
        if busy {
            self.idle_secs = 0.0;
        } else if dt.is_finite() && dt > 0.0 {
            self.idle_secs += dt;
        }
    }

    pub fn idle_secs(&self) -> f64 {
        self.idle_secs
    }

    /// Set the idle clock directly (render loops that credit wall-clock time
    /// while parked).
    pub fn set_idle_secs(&mut self, idle_secs: f64) {
        if idle_secs.is_finite() {
            self.idle_secs = idle_secs.max(0.0);
        }
    }

    /// Current opacity multiplier, 0 to 1.
    pub fn alpha(&self, idle_hide_ms: f64) -> f64 {
        if self.ended {
            0.0
        } else {
            idle_alpha(self.idle_secs, idle_hide_ms)
        }
    }

    pub fn is_hidden(&self, idle_hide_ms: f64) -> bool {
        self.alpha(idle_hide_ms) < AGENT_CURSOR_HIDDEN_ALPHA
    }

    /// Time until the idle fade starts, or `None` when it already started,
    /// the cursor ended, or idle hiding is off. Render loops that park while
    /// nothing moves sleep at most this long.
    pub fn until_idle_fade(&self, idle_hide_ms: f64) -> Option<Duration> {
        if self.ended || !idle_hiding(idle_hide_ms) {
            return None;
        }
        let remaining = idle_hide_ms / 1000.0 - self.idle_secs;
        (remaining > 0.0).then(|| Duration::from_secs_f64(remaining))
    }
}

/// What a single-cursor surface should do after an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SharedSurfaceAction {
    /// Draw the command; `switched` is true when a different session now owns
    /// the surface (restyle it for that session).
    Draw { switched: bool },
    /// Hide the surface.
    Hide,
    /// Leave the surface as it is.
    Keep,
}

/// Arbitration for a backend that can draw only one agent cursor, such as the
/// GNOME Shell helper. The surface belongs to the session that drew last; only
/// that session's end, or its idle timeout, hides it. Another session ending
/// leaves it alone.
#[derive(Debug, Clone, Default)]
pub struct SharedCursorSurface {
    owner: Option<String>,
    last_activity: Option<Instant>,
    ended: std::collections::HashSet<String>,
}

impl SharedCursorSurface {
    pub fn new() -> Self {
        Self::default()
    }

    /// A render command for `key` at `now`.
    pub fn on_command(&mut self, key: &str, now: Instant) -> SharedSurfaceAction {
        if self.ended.contains(key) {
            return SharedSurfaceAction::Keep;
        }
        let switched = self.owner.as_deref() != Some(key);
        self.owner = Some(key.to_owned());
        self.last_activity = Some(now);
        SharedSurfaceAction::Draw { switched }
    }

    /// The session behind `key` ended.
    pub fn on_session_end(&mut self, key: &str) -> SharedSurfaceAction {
        if key.is_empty() || key == "default" {
            return SharedSurfaceAction::Keep;
        }
        self.ended.insert(key.to_owned());
        if self.owner.as_deref() == Some(key) {
            self.owner = None;
            self.last_activity = None;
            SharedSurfaceAction::Hide
        } else {
            SharedSurfaceAction::Keep
        }
    }

    /// The session behind `key` was explicitly revived.
    pub fn on_session_revive(&mut self, key: &str) {
        self.ended.remove(key);
    }

    /// Check the idle timeout at `now`.
    pub fn poll_idle(&mut self, now: Instant, idle_timeout: Duration) -> SharedSurfaceAction {
        match self.last_activity {
            Some(at) if now.saturating_duration_since(at) >= idle_timeout => {
                self.last_activity = None;
                SharedSurfaceAction::Hide
            }
            _ => SharedSurfaceAction::Keep,
        }
    }

    /// When the idle timeout hides the surface, if it is showing.
    pub fn idle_deadline(&self, idle_timeout: Duration) -> Option<Instant> {
        self.last_activity.map(|at| at + idle_timeout)
    }

    pub fn owner(&self) -> Option<&str> {
        self.owner.as_deref()
    }
}

/// Canonical refusal code returned when an explicit agent-cursor overlay tool
/// cannot be serviced because no live overlay renderer is attached.
pub const OVERLAY_FACILITY_UNAVAILABLE_CODE: &str = "facility_unavailable";

/// Maximum time an explicit cursor-overlay tool waits for an in-flight overlay
/// thread or main-thread event loop startup to finish before reporting
/// [`OverlayUnavailableReason::RendererNotStarted`].
pub const DEFAULT_OVERLAY_STARTUP_TIMEOUT: Duration = Duration::from_secs(5);

/// Machine-readable reason why the host cannot render agent-cursor overlay
/// frames right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayUnavailableReason {
    /// The runtime was created without an overlay renderer (for example an
    /// embedded/direct SDK runtime, `--no-overlay`, or `register_tools()`).
    NotEnabledByHost,
    /// The host lacks graphical-session access (for example headless/SSH or no
    /// Window Server session).
    NoGraphicAccess,
    /// No active display or overlay surface could be opened.
    NoDisplay,
    /// The active display server or compositor has no supported overlay
    /// backend (for example XWayland without native opt-in, or a Wayland
    /// compositor without `zwlr_layer_shell_v1` or a shell helper).
    UnsupportedCompositor,
    /// The dedicated overlay thread could not be spawned.
    SpawnFailed,
    /// The overlay host failed to initialize its window, connection, or timer.
    InitializationFailed,
    /// The overlay host did not start its render loop within the startup window
    /// (for example the embedding host never entered the main-thread event loop).
    RendererNotStarted,
    /// The overlay render loop or event loop exited or disconnected.
    RendererStopped,
    /// The overlay command queue is full, so the renderer is not draining
    /// commands.
    CommandQueueFull,
    /// This session's overlay is suppressed because its input origin is human.
    SuppressedForSession,
}

impl OverlayUnavailableReason {
    pub fn refusal(self, platform: cua_driver_contract::Platform) -> crate::protocol::ToolResult {
        use cua_driver_contract::Platform::{Linux, Macos, Windows};
        use OverlayUnavailableReason::*;
        let (facility, system) = match platform {
            Linux => ("linux_cursor_overlay", "Linux"),
            Windows => ("windows_cursor_overlay", "Windows"),
            Macos => ("macos_cursor_overlay", "macOS"),
        };
        let detail=match (self,platform) {
            (NotEnabledByHost,Macos) => "this runtime owner has no certified AppKit main-thread host adapter (or overlay was \
                disabled with `--no-overlay`); use a GUI private worker or standalone service for \
                cursor-overlay controls",
            (NotEnabledByHost,_) => "this runtime was started without a cursor overlay renderer (for example an embedded \
                SDK runtime or `--no-overlay`); use a private worker or daemon-backed host when a \
                visible agent cursor is required",
            (SuppressedForSession,_)=>"the agent cursor overlay is suppressed for this human-origin session",
            (CommandQueueFull,_)=>&format!("the {system} overlay command queue is full and not draining"),
            (NoDisplay,Linux)=>"no usable X11 display or active Wayland output could be opened for the cursor overlay",
            (NoDisplay,Macos)=>"no active macOS display layout is available to host the cursor overlay",
            (NoDisplay,Windows)=>"the Windows virtual screen reported non-positive bounds (no active display)",
            (NoGraphicAccess,Linux)=>"no graphical session is available to render the cursor overlay",
            (NoGraphicAccess,Macos)=>"this process has no Window Server graphic-session access; use a GUI private worker \
                or standalone service for cursor-overlay controls",
            (NoGraphicAccess | UnsupportedCompositor,Windows)=>"no interactive desktop is available to render the cursor overlay",
            (UnsupportedCompositor,Linux)=>"the active desktop/compositor has no supported overlay backend (for example XWayland \
                without native Wayland opt-in, or a Wayland compositor without zwlr_layer_shell_v1 \
                or a supported shell helper)",
            (SpawnFailed,Macos)=>"failed to spawn the macOS overlay render loop thread",
            (SpawnFailed,_)=>&format!("failed to spawn the {system} overlay thread"),
            (RendererNotStarted,Macos)=>"the macOS AppKit overlay render loop did not start in time (ensure the host calls \
                run_on_main_thread)",
            (RendererNotStarted,_)=>&format!("the {system} overlay thread did not finish starting in time"),
            (RendererStopped,Linux)=>"the Linux overlay renderer has stopped",
            (RendererStopped,Windows)=>"the Windows overlay thread or layered window has stopped",
            (RendererStopped,Macos)=>"the macOS overlay render loop or AppKit event loop has stopped",
            (InitializationFailed,Linux)=>"the Linux overlay backend failed to initialize its display surface or connection",
            (InitializationFailed,Windows)=>"the Windows overlay thread could not initialize its layered window or render timer",
            (InitializationFailed | UnsupportedCompositor,Macos)=>"the macOS overlay renderer failed to initialize",
        };
        cursor_overlay_unavailable(
            facility,
            self,
            format!("{system} agent cursor overlay is unavailable: {detail}"),
        )
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NotEnabledByHost => "not_enabled_by_host",
            Self::NoGraphicAccess => "no_graphic_access",
            Self::NoDisplay => "no_display",
            Self::UnsupportedCompositor => "unsupported_compositor",
            Self::SpawnFailed => "spawn_failed",
            Self::InitializationFailed => "initialization_failed",
            Self::RendererNotStarted => "renderer_not_started",
            Self::RendererStopped => "renderer_stopped",
            Self::CommandQueueFull => "command_queue_full",
            Self::SuppressedForSession => "suppressed_for_session",
        }
    }
}

/// Lifecycle state of a process-global platform overlay host.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverlayHostState {
    /// No overlay host has been started yet.
    NotStarted,
    /// Overlay startup is in flight on its dedicated thread or main thread.
    Starting,
    /// A live overlay renderer is attached and accepting commands.
    Running,
    /// The overlay host cannot render frames (failed to start, unsupported, or
    /// exited). Once unavailable, the first root-cause reason is preserved.
    Unavailable(OverlayUnavailableReason),
}

/// Synchronized lifecycle gate for a platform overlay host.
///
/// Platforms transition `NotStarted -> Starting -> Running` (or directly to
/// `Unavailable(reason)` on startup failure) and `Running -> Unavailable(reason)`
/// when the renderer exits. Once `Unavailable`, subsequent transitions preserve
/// the first recorded root-cause reason and cannot resurrect the dead host.
pub struct OverlayHostTracker {
    state: Mutex<OverlayHostState>,
    changed: std::sync::Condvar,
}

impl Default for OverlayHostTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl OverlayHostTracker {
    pub const fn new() -> Self {
        Self {
            state: Mutex::new(OverlayHostState::NotStarted),
            changed: std::sync::Condvar::new(),
        }
    }

    pub fn state(&self) -> OverlayHostState {
        *self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Record that overlay startup has been kicked off. Only advances from
    /// [`OverlayHostState::NotStarted`] so duplicate startup calls cannot
    /// overwrite `Running` or an already-recorded failure.
    pub fn mark_starting(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == OverlayHostState::NotStarted {
            *guard = OverlayHostState::Starting;
            self.changed.notify_all();
        }
    }

    /// Record that the overlay renderer is live and draining commands.
    pub fn mark_running(&self) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*guard, OverlayHostState::Unavailable(_)) {
            *guard = OverlayHostState::Running;
            self.changed.notify_all();
        }
    }

    /// Record that the overlay host cannot render frames. Preserves the first
    /// reason if the host was already marked unavailable (for example a cleanup
    /// drop guard running after a `NoDisplay` early return).
    pub fn mark_unavailable(&self, reason: OverlayUnavailableReason) {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !matches!(*guard, OverlayHostState::Unavailable(_)) {
            *guard = OverlayHostState::Unavailable(reason);
            self.changed.notify_all();
        }
    }

    /// Wait up to `timeout` for [`OverlayHostState::Starting`] to settle.
    /// Returns immediately in all other states.
    pub fn wait_ready(&self, timeout: Duration) -> Result<(), OverlayUnavailableReason> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *guard == OverlayHostState::Starting {
            let deadline = Instant::now() + timeout;
            while *guard == OverlayHostState::Starting {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    return Err(OverlayUnavailableReason::RendererNotStarted);
                }
                let (next, _) = self
                    .changed
                    .wait_timeout(guard, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                guard = next;
            }
        }
        match *guard {
            OverlayHostState::Running => Ok(()),
            OverlayHostState::NotStarted => Err(OverlayUnavailableReason::NotEnabledByHost),
            OverlayHostState::Unavailable(reason) => Err(reason),
            OverlayHostState::Starting => Err(OverlayUnavailableReason::RendererNotStarted),
        }
    }

    /// Async wrapper over [`Self::wait_ready`] that returns without spawning a
    /// blocking task once startup has already settled.
    pub async fn wait_ready_async(
        &'static self,
        timeout: Duration,
    ) -> Result<(), OverlayUnavailableReason> {
        match self.state() {
            OverlayHostState::Running => Ok(()),
            OverlayHostState::NotStarted => Err(OverlayUnavailableReason::NotEnabledByHost),
            OverlayHostState::Unavailable(reason) => Err(reason),
            OverlayHostState::Starting => {
                tokio::task::spawn_blocking(move || self.wait_ready(timeout))
                    .await
                    .unwrap_or(Err(OverlayUnavailableReason::RendererStopped))
            }
        }
    }
}

/// Map a non-blocking channel send result onto the corresponding overlay
/// unavailability reason.
pub fn overlay_unavailable_from_try_send<T>(
    result: Result<(), std::sync::mpsc::TrySendError<T>>,
) -> Result<(), OverlayUnavailableReason> {
    match result {
        Ok(()) => Ok(()),
        Err(std::sync::mpsc::TrySendError::Disconnected(_)) => {
            Err(OverlayUnavailableReason::RendererStopped)
        }
        Err(std::sync::mpsc::TrySendError::Full(_)) => {
            Err(OverlayUnavailableReason::CommandQueueFull)
        }
    }
}

/// Build the canonical structured `facility_unavailable` refusal for an
/// agent-cursor overlay tool when no live overlay renderer can service it.
pub fn cursor_overlay_unavailable(
    facility: &str,
    reason: OverlayUnavailableReason,
    message: impl Into<String>,
) -> crate::protocol::ToolResult {
    let message = message.into();
    crate::protocol::ToolResult::error(message.clone()).with_structured(serde_json::json!({
        "status": "refused",
        "refusal": {
            "code": OVERLAY_FACILITY_UNAVAILABLE_CODE,
            "facility": facility,
            "reason": reason.as_str(),
            "message": message,
        }
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_human_origin_suppresses_the_overlay() {
        let key = "test-origin-human-session";
        assert_eq!(input_origin(key), InputOrigin::Agent);
        assert!(!overlay_suppressed(key));
        set_input_origin(key, InputOrigin::Human);
        assert_eq!(input_origin(key), InputOrigin::Human);
        assert!(overlay_suppressed(key));
        // Another session is unaffected.
        assert!(!overlay_suppressed("test-origin-agent-session"));
        set_input_origin(key, InputOrigin::Agent);
        assert!(!overlay_suppressed(key));
        set_input_origin(key, InputOrigin::Human);
        forget_input_origin(key);
        assert!(!overlay_suppressed(key));
    }

    #[test]
    fn the_shared_default_cursor_is_never_marked_human() {
        for key in ["", "default"] {
            set_input_origin(key, InputOrigin::Human);
            assert!(!overlay_suppressed(key));
        }
    }

    const IDLE_MS: f64 = 15_000.0;

    #[test]
    fn cursor_stays_visible_until_idle_timeout_then_fades() {
        let mut cursor = AgentCursorVisibility::new();
        cursor.tick(14.9, false);
        assert_eq!(cursor.alpha(IDLE_MS), 1.0);
        assert!(cursor.until_idle_fade(IDLE_MS).is_some());
        cursor.tick(0.1 + AGENT_CURSOR_FADE.as_secs_f64() / 2.0, false);
        let mid = cursor.alpha(IDLE_MS);
        assert!(mid > 0.0 && mid < 1.0, "mid-fade alpha {mid}");
        assert_eq!(cursor.until_idle_fade(IDLE_MS), None);
        cursor.tick(AGENT_CURSOR_FADE.as_secs_f64(), false);
        assert!(cursor.is_hidden(IDLE_MS));
    }

    #[test]
    fn activity_and_motion_reset_the_idle_clock() {
        let mut cursor = AgentCursorVisibility::new();
        cursor.tick(20.0, false);
        assert!(cursor.is_hidden(IDLE_MS));
        cursor.activity();
        assert_eq!(cursor.alpha(IDLE_MS), 1.0);
        cursor.tick(10.0, false);
        cursor.tick(10.0, true);
        assert_eq!(cursor.idle_secs(), 0.0, "a glide in progress is activity");
        assert_eq!(cursor.alpha(IDLE_MS), 1.0);
    }

    #[test]
    fn zero_idle_hide_never_fades() {
        let mut cursor = AgentCursorVisibility::new();
        cursor.tick(3600.0, false);
        assert_eq!(cursor.alpha(0.0), 1.0);
        assert_eq!(cursor.until_idle_fade(0.0), None);
    }

    #[test]
    fn session_end_hides_at_once_and_only_revive_restores() {
        let mut cursor = AgentCursorVisibility::new();
        cursor.end();
        assert_eq!(cursor.alpha(IDLE_MS), 0.0, "no fade after session end");
        assert_eq!(cursor.until_idle_fade(IDLE_MS), None);
        cursor.activity();
        assert!(
            cursor.is_hidden(IDLE_MS),
            "a late action cannot resurrect it"
        );
        cursor.revive();
        assert_eq!(cursor.alpha(IDLE_MS), 1.0);
    }

    #[test]
    fn ending_one_cursor_leaves_another_visible() {
        let mut a = AgentCursorVisibility::new();
        let mut b = AgentCursorVisibility::new();
        a.end();
        b.tick(1.0, false);
        assert!(a.is_hidden(IDLE_MS));
        assert_eq!(b.alpha(IDLE_MS), 1.0);
    }

    #[test]
    fn shared_surface_hides_only_for_its_owner() {
        let now = Instant::now();
        let mut surface = SharedCursorSurface::new();
        assert_eq!(
            surface.on_command("run-a", now),
            SharedSurfaceAction::Draw { switched: true }
        );
        assert_eq!(
            surface.on_command("run-a", now),
            SharedSurfaceAction::Draw { switched: false }
        );
        // Another session (that never drew, or drew earlier) ending keeps it.
        assert_eq!(surface.on_session_end("run-b"), SharedSurfaceAction::Keep);
        assert_eq!(surface.owner(), Some("run-a"));
        // A late command from the ended session cannot take the surface.
        assert_eq!(surface.on_command("run-b", now), SharedSurfaceAction::Keep);
        assert_eq!(surface.on_session_end("run-a"), SharedSurfaceAction::Hide);
        assert_eq!(surface.owner(), None);
        assert_eq!(surface.on_session_end("default"), SharedSurfaceAction::Keep);
        surface.on_session_revive("run-b");
        assert_eq!(
            surface.on_command("run-b", now),
            SharedSurfaceAction::Draw { switched: true }
        );
    }

    #[test]
    fn shared_surface_hides_after_idle_timeout() {
        let start = Instant::now();
        let mut surface = SharedCursorSurface::new();
        surface.on_command("run-a", start);
        assert_eq!(
            surface.idle_deadline(AGENT_CURSOR_IDLE_TIMEOUT),
            Some(start + AGENT_CURSOR_IDLE_TIMEOUT)
        );
        let before = start + AGENT_CURSOR_IDLE_TIMEOUT - Duration::from_millis(1);
        assert_eq!(
            surface.poll_idle(before, AGENT_CURSOR_IDLE_TIMEOUT),
            SharedSurfaceAction::Keep
        );
        let after = start + AGENT_CURSOR_IDLE_TIMEOUT;
        assert_eq!(
            surface.poll_idle(after, AGENT_CURSOR_IDLE_TIMEOUT),
            SharedSurfaceAction::Hide
        );
        // Hidden once: no repeated hides, no deadline until the next command.
        assert_eq!(
            surface.poll_idle(after, AGENT_CURSOR_IDLE_TIMEOUT),
            SharedSurfaceAction::Keep
        );
        assert_eq!(surface.idle_deadline(AGENT_CURSOR_IDLE_TIMEOUT), None);
        // The idle owner still owns it; its next action redraws in place.
        assert_eq!(
            surface.on_command("run-a", after),
            SharedSurfaceAction::Draw { switched: false }
        );
    }

    #[test]
    fn overlay_host_tracker_transitions_and_preserves_first_failure() {
        let tracker = OverlayHostTracker::new();
        assert_eq!(tracker.state(), OverlayHostState::NotStarted);
        assert_eq!(
            tracker.wait_ready(Duration::from_secs(10)),
            Err(OverlayUnavailableReason::NotEnabledByHost)
        );

        tracker.mark_starting();
        assert_eq!(tracker.state(), OverlayHostState::Starting);
        assert_eq!(
            tracker.wait_ready(Duration::from_millis(15)),
            Err(OverlayUnavailableReason::RendererNotStarted)
        );

        tracker.mark_running();
        assert_eq!(tracker.state(), OverlayHostState::Running);
        assert_eq!(tracker.wait_ready(Duration::ZERO), Ok(()));
        // Duplicate startup call must not regress Running back to Starting.
        tracker.mark_starting();
        assert_eq!(tracker.state(), OverlayHostState::Running);

        tracker.mark_unavailable(OverlayUnavailableReason::NoDisplay);
        tracker.mark_unavailable(OverlayUnavailableReason::RendererStopped);
        tracker.mark_running();
        tracker.mark_starting();
        assert_eq!(
            tracker.state(),
            OverlayHostState::Unavailable(OverlayUnavailableReason::NoDisplay)
        );
        assert_eq!(
            tracker.wait_ready(Duration::ZERO),
            Err(OverlayUnavailableReason::NoDisplay)
        );
    }

    #[test]
    fn overlay_host_tracker_wakes_waiters_when_startup_settles() {
        use std::sync::Arc;

        let running = Arc::new(OverlayHostTracker::new());
        running.mark_starting();
        let bg = Arc::clone(&running);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            bg.mark_running();
        });
        assert_eq!(running.wait_ready(Duration::from_secs(2)), Ok(()));
        handle.join().unwrap();

        let failed = Arc::new(OverlayHostTracker::new());
        failed.mark_starting();
        let bg = Arc::clone(&failed);
        let handle = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(15));
            bg.mark_unavailable(OverlayUnavailableReason::InitializationFailed);
        });
        assert_eq!(
            failed.wait_ready(Duration::from_secs(2)),
            Err(OverlayUnavailableReason::InitializationFailed)
        );
        handle.join().unwrap();
    }

    #[tokio::test]
    async fn overlay_host_tracker_wait_ready_async_settles() {
        static NOT_STARTED: OverlayHostTracker = OverlayHostTracker::new();
        assert_eq!(
            NOT_STARTED.wait_ready_async(Duration::from_secs(1)).await,
            Err(OverlayUnavailableReason::NotEnabledByHost)
        );

        static STARTING: OverlayHostTracker = OverlayHostTracker::new();
        STARTING.mark_starting();
        let bg = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(15));
            STARTING.mark_running();
        });
        assert_eq!(
            STARTING.wait_ready_async(Duration::from_secs(2)).await,
            Ok(())
        );
        bg.join().unwrap();
    }

    #[test]
    fn overlay_try_send_and_refusal_envelope_match_contract() {
        use std::sync::mpsc::sync_channel;

        let (tx, rx) = sync_channel::<u8>(1);
        assert_eq!(overlay_unavailable_from_try_send(tx.try_send(1)), Ok(()));
        assert_eq!(
            overlay_unavailable_from_try_send(tx.try_send(2)),
            Err(OverlayUnavailableReason::CommandQueueFull)
        );
        drop(rx);
        assert_eq!(
            overlay_unavailable_from_try_send(tx.try_send(3)),
            Err(OverlayUnavailableReason::RendererStopped)
        );

        let reasons = [
            OverlayUnavailableReason::NotEnabledByHost,
            OverlayUnavailableReason::NoGraphicAccess,
            OverlayUnavailableReason::NoDisplay,
            OverlayUnavailableReason::UnsupportedCompositor,
            OverlayUnavailableReason::SpawnFailed,
            OverlayUnavailableReason::InitializationFailed,
            OverlayUnavailableReason::RendererNotStarted,
            OverlayUnavailableReason::RendererStopped,
            OverlayUnavailableReason::CommandQueueFull,
            OverlayUnavailableReason::SuppressedForSession,
        ];
        let unique: std::collections::HashSet<&str> = reasons.iter().map(|r| r.as_str()).collect();
        assert_eq!(unique.len(), reasons.len());

        let result = cursor_overlay_unavailable(
            "windows_cursor_overlay",
            OverlayUnavailableReason::NoDisplay,
            "no active display",
        );
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["status"], "refused");
        assert_eq!(
            structured["refusal"]["code"],
            OVERLAY_FACILITY_UNAVAILABLE_CODE
        );
        assert_eq!(structured["refusal"]["facility"], "windows_cursor_overlay");
        assert_eq!(structured["refusal"]["reason"], "no_display");
        assert_eq!(structured["refusal"]["message"], "no active display");
        assert!(cua_driver_contract::is_refusal_envelope(structured));
        for tool in ["set_agent_cursor", "get_agent_cursor_state"] {
            let wire = serde_json::to_value(&result).unwrap();
            let checked = crate::mcp_result::conforming_tool_result(tool, wire);
            assert_eq!(checked["isError"], true);
            assert_eq!(
                checked["structuredContent"]["refusal"]["code"],
                OVERLAY_FACILITY_UNAVAILABLE_CODE
            );
            assert_eq!(
                checked["structuredContent"]["refusal"]["reason"],
                "no_display"
            );
        }
    }
}
