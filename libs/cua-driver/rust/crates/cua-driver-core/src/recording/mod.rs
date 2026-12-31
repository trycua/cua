// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Trajectory recording session.
//!
//! When enabled, every non-read-only, non-recording tool call writes a
//! `turn-NNNNN/action.json` file to the configured output directory. Targeted
//! turns also persist explicit before/after state and image evidence. The
//! legacy `app_state.json` and `screenshot.png` names remain post-action aliases.
//!
//! Schema mirrors the Swift/Windows reference `action.json`:
//!   { tool, arguments, result_summary, result_error, timestamp,
//!     t_ms_from_session_start, t_start_ms_from_session_start }

pub mod fast_forward;
pub mod loader;
mod redact;
pub mod render;
mod state;
pub mod tools;
mod turn;
pub mod video;
pub mod zoom;

pub use redact::{Redactions, REDACTED};
pub use state::{
    StateCaptureBudget, STATE_CAPTURE_MAX_ATTEMPTS, STATE_SKIPPED_DISABLED,
    STATE_SKIPPED_PREDICTION_MISSED, STATE_SKIPPED_REFUSED, TURN_STATE_BACKSTOP_GRACE,
    TURN_STATE_TIMEOUT_MS_DEFAULT,
};
pub use turn::{DispatchClick, PendingTurn};

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::action_record::ActionExecutionRecord;
use crate::cursor_sampler::CursorSampler;
use crate::element_token::ResolvedElement;
use crate::image_utils::RgbaFrame;
pub use crate::observations::ElementAddress;
use crate::observations::{Observations, SnapshotPayload};
use state::StatePlan;
use turn::{
    capture_after, capture_turn, resolve_click_point, strip_internal_keys, write_phase_artifacts,
    write_turn, TurnCapture,
};
use video::{VideoBackend, VideoMetadata};

/// Classification for a capture that was attempted and returned nothing.
pub const CAPTURE_FAILED: &str = "capture_failed";
/// Classification for a turn whose pid has no window to photograph or walk.
pub const TARGET_UNAVAILABLE: &str = "target_unavailable";

/// What a platform shows the recorder about a turn's target. Each session's
/// [`Os`](crate::os::Os) resolves its own tokens and
/// captures. The recorder calls it only from a blocking context.
pub trait EvidenceSource: Send + Sync {
    /// Photograph the window, the pid's main window, or the whole display when
    /// neither is named. `Err` is a stable classification for the manifest.
    fn screenshot(
        &self,
        window_id: Option<u64>,
        pid: Option<i64>,
    ) -> Result<RgbaFrame, &'static str>;

    /// The application's accessibility state, as JSON. The walk must stop at
    /// `budget.timeout_ms` and should report the shared walk fields
    /// ([`app_state_json`]).
    fn app_state(
        &self,
        window_id: Option<u64>,
        pid: Option<i64>,
        budget: StateCaptureBudget,
    ) -> Option<Vec<u8>>;

    /// The window that holds the element the call names and, when
    /// `capture_point`, the element's center in the pixels of
    /// [`Self::screenshot`]. See [`recorded_element`].
    fn element(
        &self,
        _address: ElementAddress<'_>,
        _capture_point: bool,
    ) -> Option<(u64, Option<(f64, f64)>)> {
        None
    }

    /// Translate native action pixels into the pixels of [`Self::screenshot`].
    fn pixel_point(
        &self,
        _window_id: Option<u64>,
        _pid: Option<i64>,
        x: f64,
        y: f64,
    ) -> Option<(f64, f64)> {
        Some((x, y))
    }
}

/// Encode a native accessibility walk, so no platform repeats its wire format.
pub fn app_state_json(
    pid: i64,
    window_id: u64,
    element_count: usize,
    tree_markdown: &str,
    walk: &crate::walk_budget::WalkOutcome,
) -> Option<Vec<u8>> {
    let mut payload = serde_json::json!({
        "pid": pid,
        "window_id": window_id,
        "element_count": element_count,
        "tree_markdown": tree_markdown,
    });
    walk.apply(&mut payload);
    serde_json::to_vec_pretty(&payload).ok()
}

/// Resolve the same retained target as input dispatch. Metadata-only evidence
/// never queries geometry, and a missing point still identifies the window.
pub fn recorded_element<S: SnapshotPayload>(
    store: &Observations<S>,
    address: ElementAddress<'_>,
    capture_point: bool,
    point: impl FnOnce(u64, usize, S::Element) -> Option<(f64, f64)>,
) -> Option<(u64, Option<(f64, f64)>)> {
    let ResolvedElement::Element {
        window_id,
        element_index,
        element,
        ..
    } = store.locate_token(address).ok()?
    else {
        return None;
    };
    Some((
        window_id,
        capture_point
            .then(|| point(window_id, element_index, element))
            .flatten(),
    ))
}

/// Trusted identity of the call that may reserve a turn.
///
/// `session` is the call's runtime session (its explicit `session` label, or
/// the transport lease when it has none) and `transport` is the connection
/// that carried it. A recording owned by a session keeps calls from that
/// session. A recording started without a label is owned by its transport's
/// lease, so it also keeps the same connection's named-session calls.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct RecordingCaller<'a> {
    pub session: Option<&'a str>,
    pub transport: Option<&'a str>,
}

impl RecordingCaller<'_> {
    fn within(self, owner: &str) -> bool {
        self.session == Some(owner) || self.transport == Some(owner)
    }
}

#[derive(Default)]
struct TurnOptions {
    source: Option<Arc<dyn EvidenceSource>>,
    native_point: Option<(f64, f64)>,
    predicted_refusal: Option<&'static str>,
    private: bool,
}

/// Which recording a stop applies to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopBy<'a> {
    /// Manual stop and runtime shutdown: whatever recording is live.
    Anyone,
    /// Session end: only a recording this session owns. An anonymous
    /// recording is owned by nobody, so only [`StopBy::Anyone`] reaches it.
    Owner(&'a str),
    /// Idle TTL: only the generation the caller read from
    /// [`RecordingState::generation`], never a recording started after it.
    Generation(u64),
}

/// Persistent recording session state owned by one tool registry.
pub struct RecordingSession {
    inner: Mutex<RecordingInner>,
    /// See [`Self::is_armed`]. Written only while `inner` is held.
    armed: AtomicBool,
    last_activity: Mutex<tokio::time::Instant>,
    source: OnceLock<Arc<dyn EvidenceSource>>,
}

struct RecordingInner {
    /// Bumped by every start; a turn or idle stop names the one it read.
    generation: u64,
    recorder: Recorder,
    /// Per-turn application-state budget, or `None` when the caller disabled
    /// state capture with `include_accessibility_tree: false`.
    state_budget: Option<StateCaptureBudget>,
    last_error: Option<String>,
}

enum Recorder {
    /// `last_video` is the finalized video of the previous recording, if any.
    Idle {
        last_video: Option<VideoMetadata>,
    },
    Live(Live),
}

struct Live {
    /// Session that owns the recording, from the daemon-injected
    /// `_session_id`; `None` for an anonymous (CLI one-shot) start. The
    /// recorder is shared, so the latest start owns it and an earlier owner's
    /// session end no-ops in [`RecordingSession::stop`].
    owner: Option<String>,
    dir: PathBuf,
    next_turn: u32,
    started_at_ms: u64,
    /// SCKit on macOS, an ffmpeg subprocess elsewhere.
    video: Option<Box<dyn VideoBackend>>,
    cursor: Option<CursorSampler>,
    /// Secret values scrubbed from every turn of this recording.
    redactions: Redactions,
}

impl RecordingInner {
    fn is_live(&self, generation: u64) -> bool {
        matches!(self.recorder, Recorder::Live(_)) && self.generation == generation
    }

    /// [`RecordingSession::start_with_redactions`], under the session's lock.
    fn start(
        &mut self,
        output_dir: &str,
        record_video: bool,
        owner: Option<&str>,
        state_budget: Option<StateCaptureBudget>,
        redactions: Redactions,
    ) -> anyhow::Result<()> {
        // Write-boundary resurrection guard — checked INSIDE the lock so the
        // is_session_ended test is atomic with the recorder write below.
        // An in-flight start_recording that lands after its owning session ended
        // (passed the dispatch gate, then the proxy died) must not create a
        // recording owned by a dead session — a leaked ffmpeg/SCStream. The
        // teardown sites call `fire_session_end` (which marks the session ended)
        // BEFORE `stop(StopBy::Owner)`, so either the mark is already set and we bail
        // here, or we win the lock first and the reaper's later stop
        // reaps what we started. Anonymous starts (owner = None: CLI one-shot) are never gated.
        if let Some(o) = owner {
            if crate::session::is_session_ended(o) {
                anyhow::bail!(
                    "session {o} has ended; refusing to start a recording owned by a dead session"
                );
            }
        }
        let dir = expand_tilde(output_dir);
        // Create the new directory while the live recording still runs, so a
        // failure leaves it untouched.
        std::fs::create_dir_all(&dir)?;
        // Finalize the recording this start replaces; its error stays in
        // `last_error` and does not fail the new start.
        let _ = self.finalize();

        // Single monotonic anchor shared by video, cursor sampler, and
        // per-turn `t_ms_from_session_start` math in `finish_turn()` — so all
        // three timelines line up at the millisecond. Read the wall clock here
        // because video backends may wait through a 1.5 s startup probe; if a
        // backend reports a later capture start (e.g. after output discovery),
        // advance both anchors together so turns and cursor samples match frame 0.
        let mut monotonic_start = Instant::now();
        let mut started_at_ms = now_ms();

        let mut video = None;
        let mut video_error: Option<String> = None;
        if record_video {
            let path = dir.join("recording.mp4");
            match video::start_video(&path) {
                Ok(rec) => {
                    (monotonic_start, started_at_ms) =
                        align_session_start(monotonic_start, started_at_ms, rec.started_at());
                    video = Some(rec);
                }
                Err(e) => {
                    video_error = Some(e.to_string());
                    tracing::warn!(target: "recording",
                        "Video capture failed to start; per-turn recording will \
                         continue without video: {e}");
                }
            }
        }

        // Cursor sampler always runs alongside video. Cheap (30 Hz
        // GetCursorPos / CGEventGetLocation poll) and the renderer
        // wants the data for smooth pan-between-clicks. When video is
        // off (record_video=false), the sampler is still useful for
        // post-hoc analysis, so we run it anyway — the cost is one
        // background thread + a small jsonl file.
        let cursor_path = dir.join("cursor.jsonl");
        let cursor = CursorSampler::start(cursor_path, monotonic_start)
            .inspect_err(
                |e| tracing::warn!(target: "recording", "Cursor sampler failed to start: {e}"),
            )
            .ok();

        // Write initial session.json — final video metadata is rewritten on
        // stop. We mark `present` based on whether ffmpeg actually started,
        // not just whether the caller asked for video.
        let session_payload = session_manifest(
            started_at_ms,
            video_session_payload(video.is_some(), video_error.as_deref(), None),
            cursor.is_some(),
            0,
        );
        let _ = write_json_atomic(&dir.join("session.json"), &session_payload);

        self.generation = self.generation.wrapping_add(1);
        self.state_budget = state_budget;
        self.last_error = video_error;
        self.recorder = Recorder::Live(Live {
            owner: owner.map(str::to_owned),
            dir,
            next_turn: 1,
            started_at_ms,
            video,
            cursor,
            redactions,
        });
        Ok(())
    }

    /// Stop the live recording's media and rewrite its `session.json` with
    /// what landed. Leaves the recorder idle; a no-op when already idle.
    fn finalize(&mut self) -> anyhow::Result<()> {
        let idle = Recorder::Idle { last_video: None };
        let Recorder::Live(live) = std::mem::replace(&mut self.recorder, idle) else {
            return Ok(());
        };
        let (video_meta, stop_error) = match live.video.map(|rec| rec.stop()) {
            Some(Ok(meta)) => match validate_video_metadata(meta) {
                Ok(meta) => (Some(meta), None),
                Err(error) => (None, Some(error.to_string())),
            },
            Some(Err(error)) => (None, Some(error.to_string())),
            None => (None, None),
        };
        let cursor_samples = live.cursor.map(|c| c.stop()).unwrap_or(0);
        if let Some(error) = &stop_error {
            self.last_error = Some(error.clone());
        } else if video_meta.is_some() {
            self.last_error = None;
        }
        let video_block = match &video_meta {
            Some(meta) => video_session_payload(true, None, Some(meta)),
            None => video_session_payload(false, self.last_error.as_deref(), None),
        };
        let session_payload = session_manifest(
            live.started_at_ms,
            video_block,
            cursor_samples > 0,
            cursor_samples,
        );
        let _ = write_json_atomic(&live.dir.join("session.json"), &session_payload);
        self.recorder = Recorder::Idle {
            last_video: video_meta,
        };
        match stop_error {
            Some(error) => anyhow::bail!("video finalization failed: {error}"),
            None => Ok(()),
        }
    }
}

/// Snapshot of the current recording state (cheap to clone).
#[derive(Debug, Clone)]
pub struct RecordingState {
    pub enabled: bool,
    pub output_dir: Option<String>,
    pub next_turn: u32,
    pub last_error: Option<String>,
    /// Whether a video subprocess is currently running.
    pub video_active: bool,
    /// Path to the most recently finalized video file, if any. Populated
    /// after a stop; cleared on next start.
    pub last_video_path: Option<String>,
    /// Session id that owns the live recording, stamped on `start()` from the
    /// daemon-injected `_session_id`. `None` for an anonymous recording (CLI
    /// one-shot) or when idle.
    pub owner: Option<String>,
    /// Generation of the live recording, for [`StopBy::Generation`].
    pub generation: Option<u64>,
}

impl RecordingSession {
    pub fn new() -> Self {
        Self {
            armed: AtomicBool::new(false),
            last_activity: Mutex::new(tokio::time::Instant::now()),
            source: OnceLock::new(),
            inner: Mutex::new(RecordingInner {
                generation: 0,
                recorder: Recorder::Idle { last_video: None },
                state_budget: Some(StateCaptureBudget::default()),
                last_error: None,
            }),
        }
    }

    /// Fallback for standalone recordings and hosts without a native backend.
    pub fn observe_with(&self, source: Arc<dyn EvidenceSource>) {
        let _ = self.source.set(source);
    }

    /// Whether a recording is live or a start or stop is in progress. While
    /// it is false no call can be recorded, so dispatch skips the recorder
    /// after this one load. It stays true through a start, so a call that
    /// races one still waits for it in [`Self::begin_turn`].
    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    /// Enable recording at `output_dir`, optionally with video capture.
    /// Counterpart to [`Self::stop`]. Returns the resulting state.
    ///
    /// `record_video=true` spawns ffmpeg writing `<output_dir>/recording.mp4`
    /// for the lifetime of the session. NOTE: the MCP `start_recording` tool
    /// now defaults `record_video` to *false* (opt-in) — see
    /// `tools.rs` — so video only records when explicitly requested.
    /// If ffmpeg isn't on PATH the start still succeeds —
    /// the per-turn capture (action.json + pre/post evidence) is independent
    /// of video — but the structured state carries the ffmpeg error so
    /// the caller can surface it.
    ///
    /// `owner` stamps the session that owns this recording (the daemon-injected
    /// `_session_id`). `None` marks an anonymous start (CLI one-shot) owned by nobody. See [`StopBy`] for how this
    /// gates teardown. A start over a live recording finalizes that recording
    /// first, as [`Self::stop`] does.
    pub fn start(
        &self,
        output_dir: &str,
        record_video: bool,
        owner: Option<&str>,
    ) -> anyhow::Result<()> {
        self.start_with_state_budget(
            output_dir,
            record_video,
            owner,
            Some(StateCaptureBudget::default()),
        )
    }

    /// [`Self::start`] with an explicit per-turn application-state budget.
    /// `None` disables the before/after accessibility walks entirely; the
    /// turn evidence then classifies state as `state_capture_disabled`.
    pub fn start_with_state_budget(
        &self,
        output_dir: &str,
        record_video: bool,
        owner: Option<&str>,
        state_budget: Option<StateCaptureBudget>,
    ) -> anyhow::Result<()> {
        self.start_with_redactions(
            output_dir,
            record_video,
            owner,
            state_budget,
            Redactions::default(),
        )
    }

    /// [`Self::start_with_state_budget`] plus secret values that are scrubbed
    /// from every turn's text files. The values are held in memory only and
    /// cleared when the recording stops or restarts.
    pub fn start_with_redactions(
        &self,
        output_dir: &str,
        record_video: bool,
        owner: Option<&str>,
        state_budget: Option<StateCaptureBudget>,
        redactions: Redactions,
    ) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        self.armed.store(true, Ordering::Release);
        let started = inner.start(output_dir, record_video, owner, state_budget, redactions);
        self.note_activity();
        self.disarm_if_idle(&inner);
        started
    }

    fn note_activity(&self) {
        *self.last_activity.lock().unwrap() = tokio::time::Instant::now();
    }

    pub(crate) fn idle_for(&self) -> std::time::Duration {
        self.last_activity.lock().unwrap().elapsed()
    }

    fn disarm_if_idle(&self, inner: &RecordingInner) {
        let live = matches!(inner.recorder, Recorder::Live(_));
        self.armed.store(live, Ordering::Release);
    }

    /// Finalize the recording `by` selects: stop its video and cursor sampler
    /// and rewrite `session.json` with what landed. A no-op when idle or when
    /// `by` selects a recording other than the live one, so a stale session
    /// end or idle check never stops a newer recording. The check runs under
    /// the lock, so it is race-free against a concurrent `start()`.
    pub fn stop(&self, by: StopBy<'_>) -> anyhow::Result<()> {
        let mut inner = self.inner.lock().unwrap();
        let Recorder::Live(live) = &inner.recorder else {
            return Ok(());
        };
        let selected = match by {
            StopBy::Anyone => true,
            StopBy::Owner(session) => live.owner.as_deref() == Some(session),
            StopBy::Generation(generation) => inner.generation == generation,
        };
        if !selected {
            return Ok(());
        }
        let stopped = inner.finalize();
        self.disarm_if_idle(&inner);
        stopped
    }

    /// Return a snapshot of the current state (non-blocking).
    pub fn current_state(&self) -> RecordingState {
        let inner = self.inner.lock().unwrap();
        let (live, last_video) = match &inner.recorder {
            Recorder::Live(live) => (Some(live), None),
            Recorder::Idle { last_video } => (None, last_video.as_ref()),
        };
        RecordingState {
            enabled: live.is_some(),
            output_dir: live.map(|l| l.dir.to_string_lossy().into_owned()),
            next_turn: live.map_or(1, |l| l.next_turn),
            last_error: inner.last_error.clone(),
            video_active: live.is_some_and(|l| l.video.is_some()),
            last_video_path: last_video.map(|m| m.path.to_string_lossy().into_owned()),
            owner: live.and_then(|l| l.owner.clone()),
            generation: live.map(|_| inner.generation),
        }
    }

    /// Per-turn application-state budget of the current (or next) recording;
    /// `None` when state capture is disabled.
    pub fn state_budget(&self) -> Option<StateCaptureBudget> {
        self.inner.lock().unwrap().state_budget
    }

    /// Reserve a turn and capture its target immediately before tool dispatch.
    /// No-op when disabled or when `caller` is outside the recording's scope.
    pub fn begin_turn(
        &self,
        tool_name: &str,
        args: &Value,
        start_ms: u64,
        caller: RecordingCaller<'_>,
    ) -> Option<PendingTurn> {
        self.begin_turn_with_refusal_hint(tool_name, args, start_ms, caller, None)
    }

    /// [`Self::begin_turn`] for a call the dispatcher already knows the tool
    /// will refuse before dispatching input (`predicted_refusal` carries the
    /// refusal code, e.g. `capture_expired`). The before screenshot is still
    /// captured, but the application-state walk is skipped because the action
    /// cannot change the application. If the tool does not in fact refuse, the
    /// after phase is captured normally and the manifest records the miss.
    pub fn begin_turn_with_refusal_hint(
        &self,
        tool_name: &str,
        args: &Value,
        start_ms: u64,
        caller: RecordingCaller<'_>,
        predicted_refusal: Option<&'static str>,
    ) -> Option<PendingTurn> {
        let options = TurnOptions {
            predicted_refusal,
            ..Default::default()
        };
        self.begin_turn_with_capture(tool_name, args, start_ms, caller, options)
    }

    /// Reserve a turn while deliberately suppressing visual and accessibility
    /// capture. Used for consent-bearing operations where the target may be an
    /// authenticated browser profile: action metadata and the structured result
    /// remain auditable without persisting page or dialog contents.
    pub fn begin_private_turn(
        &self,
        tool_name: &str,
        args: &Value,
        start_ms: u64,
        caller: RecordingCaller<'_>,
    ) -> Option<PendingTurn> {
        let options = TurnOptions {
            private: true,
            ..Default::default()
        };
        self.begin_turn_with_capture(tool_name, args, start_ms, caller, options)
    }

    /// Scope-check and reserve under one lock; ownerless recordings accept all callers.
    fn begin_turn_with_capture(
        &self,
        tool_name: &str,
        args: &Value,
        start_ms: u64,
        caller: RecordingCaller<'_>,
        options: TurnOptions,
    ) -> Option<PendingTurn> {
        let (turn_dir, session_start_ms, generation, state_budget, redactions) = {
            let mut inner = self.inner.lock().unwrap();
            let (generation, state_budget) = (inner.generation, inner.state_budget);
            let Recorder::Live(live) = &mut inner.recorder else {
                return None;
            };
            if let Some(owner) = live.owner.as_deref() {
                if !caller.within(owner) {
                    return None;
                }
            }
            let idx = live.next_turn;
            live.next_turn += 1;
            (
                live.dir.join(format!("turn-{idx:05}")),
                live.started_at_ms,
                generation,
                state_budget,
                live.redactions.clone(),
            )
        };

        // Strip the daemon-injected `_session_id` (and any other reserved
        // `_`-prefixed internal keys) before recording so the UUID never lands
        // in action.json's `arguments`. The injection point is the daemon
        // `call` branch (serve.rs); recording is the single chokepoint where
        // those internal keys must not leak into the persisted trajectory.
        let args = strip_internal_keys(args).into_owned();
        use crate::tool_args::ArgsExt;
        let pid = args.opt_i64("pid");
        let click = tool_name == "click";
        let capture_visual_state = !options.private;
        let predicted_refusal = options.predicted_refusal;
        let source = options.source.or_else(|| self.source.get().cloned());
        let element = pid.and_then(|pid| {
            let address = ElementAddress::decode(i32::try_from(pid).ok()?, &args)?;
            source.as_ref()?.element(address, click)
        });
        let window_id = element
            .map(|(window, _)| window)
            .or_else(|| args.opt_u64("window_id"));
        let click_point = click
            .then(|| {
                let point = element.and_then(|(_, point)| point);
                resolve_click_point(
                    source.as_deref(),
                    &args,
                    options.native_point,
                    point,
                    window_id,
                    pid,
                )
            })
            .flatten();
        let mut before = if capture_visual_state {
            capture_turn(
                source.as_ref(),
                window_id,
                pid,
                match (state_budget, predicted_refusal) {
                    (None, _) => StatePlan::Skip(STATE_SKIPPED_DISABLED),
                    (Some(_), Some(_)) => StatePlan::Skip(STATE_SKIPPED_REFUSED),
                    (Some(budget), None) => StatePlan::Capture(budget),
                },
                click,
            )
        } else {
            TurnCapture::privacy_suppressed()
        };

        let mut inner = self.inner.lock().unwrap();
        if !inner.is_live(generation) {
            return None;
        }
        if let Some(state) = before.state.bytes.as_mut() {
            redactions.scrub_bytes(state);
        }
        if let Err(error) = write_phase_artifacts(&turn_dir, "before", &before) {
            inner.last_error = Some(error.to_string());
        }
        drop(inner);

        Some(PendingTurn {
            source,
            generation,
            turn_dir,
            tool_name: tool_name.to_owned(),
            args,
            start_ms,
            session_start_ms,
            window_id,
            pid,
            click_point,
            capture_visual_state,
            state_budget,
            predicted_refusal,
            before,
            dispatch_click: window_id
                .zip(pid)
                .filter(|_| capture_visual_state && click)
                .map(|(window_id, pid)| Arc::new(DispatchClick::new(window_id, pid))),
            redactions,
        })
    }

    /// Finalize a previously reserved turn after tool dispatch.
    pub fn finish_turn(&self, pending: PendingTurn, result_text: &str) {
        self.finish_turn_with_outcome(pending, result_text, None, false);
    }

    /// Finalize a turn with the daemon's rich, non-wire action truth (existing
    /// trajectory readers can ignore the additive `action_truth` key) and
    /// whether dispatch returned an error. A click-family call rejected before
    /// its target can be resolved has no click point to annotate; retaining
    /// this bit lets the evidence manifest distinguish that honest non-action
    /// from a missing marker on a dispatched click.
    pub fn finish_turn_with_outcome(
        &self,
        pending: PendingTurn,
        result_text: &str,
        action_record: Option<&ActionExecutionRecord>,
        result_is_error: bool,
    ) {
        let is_live = |inner: &RecordingInner| {
            let live = inner.is_live(pending.generation);
            if !live {
                tracing::warn!(
                    target: "recording",
                    "discarding a turn from an inactive recording generation"
                );
            }
            live
        };
        if !is_live(&self.inner.lock().unwrap()) {
            return;
        }
        // Capture outside the session lock: the after phase is bounded, but
        // recording-state queries and unrelated turns must not wait on it.
        let after = capture_after(&pending, action_record, result_is_error);
        let mut inner = self.inner.lock().unwrap();
        if !is_live(&inner) {
            return;
        }
        if let Err(error) = write_turn(pending, after, result_text, action_record, result_is_error)
        {
            inner.last_error = Some(error.to_string());
        }
    }
}

impl Default for RecordingSession {
    fn default() -> Self {
        Self::new()
    }
}

fn write_json_atomic(path: &Path, value: &Value) -> anyhow::Result<()> {
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, serde_json::to_string_pretty(value)?)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

/// Current wall-clock time as milliseconds since Unix epoch.
pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Format milliseconds since Unix epoch as an ISO-8601 UTC date-time with
/// millisecond precision, e.g. `2026-01-01T00:00:00.000Z`.
fn iso8601_utc_from_unix_ms(ms: u64) -> String {
    let t = time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(ms) * 1_000_000)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        t.year(),
        u8::from(t.month()),
        t.day(),
        t.hour(),
        t.minute(),
        t.second(),
        t.millisecond()
    )
}

/// Build `session.json`. `started_at_ms` is the wall-clock start in Unix
/// epoch milliseconds, captured once in `start` and written unchanged on
/// stop. `started_at_unix_ms` names it correctly; `started_at_monotonic_ms`
/// carries the same value for readers of the original schema.
fn session_manifest(
    started_at_ms: u64,
    video: Value,
    cursor_present: bool,
    cursor_samples: usize,
) -> Value {
    serde_json::json!({
        "schema_version": 1,
        "started_at_unix_ms": started_at_ms,
        "started_at_monotonic_ms": started_at_ms,
        "video": video,
        "cursor": { "present": cursor_present, "sample_count": cursor_samples }
    })
}

/// Build the `session.json` `video` field. Three shapes:
///   - not requested or ffmpeg missing: `{ present: false, error?: "..." }`
///   - in-flight session before stop: `{ present: true, path: "recording.mp4" }`
///   - finalized session after stop: full metadata
fn video_session_payload(
    present: bool,
    error: Option<&str>,
    meta: Option<&VideoMetadata>,
) -> Value {
    if !present {
        let mut o = serde_json::json!({ "present": false });
        if let Some(err) = error {
            o["error"] = serde_json::Value::String(err.to_owned());
        }
        return o;
    }
    if let Some(meta) = meta {
        return serde_json::json!({
            "present": true,
            "path": "recording.mp4",
            "absolute_path": meta.path.to_string_lossy(),
            "duration_ms": meta.duration_ms,
            "finalized": meta.finalized,
        });
    }
    serde_json::json!({
        "present": true,
        "path": "recording.mp4",
    })
}

fn expand_tilde(path: &str) -> PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return PathBuf::from(home).join(rest);
        }
    }
    PathBuf::from(path)
}

fn validate_video_metadata(meta: VideoMetadata) -> anyhow::Result<VideoMetadata> {
    if !meta.finalized {
        anyhow::bail!("video backend did not finalize {}", meta.path.display());
    }
    let output = std::fs::metadata(&meta.path).map_err(|error| {
        anyhow::anyhow!(
            "finalized video is missing at {}: {error}",
            meta.path.display()
        )
    })?;
    if output.len() == 0 {
        anyhow::bail!("finalized video is empty at {}", meta.path.display());
    }
    Ok(meta)
}

#[cfg(test)]
mod tests;

impl RecordingSession {
    pub(crate) fn finish_call(
        &self,
        turn: PendingTurn,
        result: &Result<crate::driver::Outcome, crate::driver::Refusal>,
    ) {
        use crate::driver::{Outcome, Refusal};
        match result {
            Ok(Outcome::Delivered(_, _, sent, requested)) => {
                // Custom backends can construct Delivered without going through Said.
                let mut record = std::borrow::Cow::Borrowed(&sent.record);
                let effect = record.supported_effect();
                if record.requested_delivery != *requested || record.effect != effect {
                    let corrected = record.to_mut();
                    corrected.requested_delivery = *requested;
                    corrected.effect = effect;
                }
                self.finish_turn_with_outcome(turn, "", Some(&record), false)
            }
            Ok(Outcome::Activated(a)) => self.finish_turn_with_outcome(turn, "", None, !a.landed),
            Ok(Outcome::Frame(message, record)) => {
                self.finish_turn_with_outcome(turn, message, Some(record), false)
            }
            Ok(Outcome::Extra(_, crate::os::ExtraAnswer::ParallelDrag(route))) => {
                let record = crate::os::DeliveryOutcome::sent(
                    *route,
                    crate::action_record::ActualDelivery::Unknown,
                )
                .record;
                self.finish_turn_with_outcome(turn, "", Some(&record), false)
            }
            Ok(Outcome::Reply(reply)) => {
                self.finish_reply(turn, reply, reply.is_error == Some(true))
            }
            Err(Refusal::Failed(reply)) => self.finish_reply(turn, reply, true),
            Err(Refusal::Denied(message)) => {
                self.finish_turn_with_outcome(turn, message, None, true)
            }
            Err(Refusal::SessionEnded) => self.finish_turn_with_outcome(
                turn,
                "session_ended: the session has ended",
                None,
                true,
            ),
            Err(Refusal::NeedsConsent(_)) => self.finish_turn_with_outcome(
                turn,
                "this operation requires host approval",
                None,
                true,
            ),
            Ok(_) => self.finish_turn(turn, ""),
        }
    }

    fn finish_reply(&self, turn: PendingTurn, reply: &crate::protocol::ToolResult, failed: bool) {
        let message = reply
            .content
            .iter()
            .find_map(|part| match part {
                crate::protocol::Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .unwrap_or_default();
        // A native target check can refuse before an actuator has a record.
        // Only an explicit refusal establishes that no input went out.
        let refusal = reply
            .structured_content
            .as_ref()
            .filter(|fields| {
                failed
                    && reply.action_record.is_none()
                    && (fields["status"] == "refused" || fields["effect"] == "refused")
            })
            .and_then(|fields| {
                ActionExecutionRecord::from_legacy(&turn.tool_name, &turn.args, fields)
            });
        self.finish_turn_with_outcome(
            turn,
            message,
            reply.action_record.as_ref().or(refusal.as_ref()),
            failed,
        );
    }

    pub(crate) fn begin_turn_if_armed<B: crate::os::Os>(
        &self,
        session: &crate::driver::Session<B>,
        cmd: &crate::driver::Command<B>,
    ) -> Option<PendingTurn> {
        if !self.is_armed() {
            return None;
        }
        self.note_activity();
        if cmd.read_only
            || matches!(
                cmd.name.as_str(),
                "start_recording" | "stop_recording" | "run_steps"
            )
        {
            return None;
        }
        let name = &cmd.name;
        let args = crate::wire::recording_args_for(name, &cmd.arguments().json());
        let caller = RecordingCaller {
            session: Some(session.id()),
            transport: Some(&session.life.owner),
        };
        crate::blocking::run_blocking_section(|| {
            let mut options = TurnOptions {
                source: (!session.driver.services.operations.is_empty())
                    .then(|| Arc::new(session.os.clone()) as Arc<dyn EvidenceSource>),
                private: name == "browser_cdp" || cmd.existing_profile(),
                ..Default::default()
            };
            if name == "click" {
                options.predicted_refusal = session
                    .snapshots
                    .captures
                    .predict_for_session(&args, caller.session);
                if let crate::driver::Body::Native(crate::engine::NativeCommand::Click(input)) =
                    &cmd.body
                {
                    options.native_point = input.recording_point(&session.os);
                }
            }
            self.begin_turn_with_capture(name, &args, now_ms(), caller, options)
        })
    }
}

fn align_session_start(
    monotonic_start: Instant,
    started_at_ms: u64,
    video_start: Option<Instant>,
) -> (Instant, u64) {
    match video_start {
        Some(actual) if actual > monotonic_start => {
            let shift = actual.duration_since(monotonic_start);
            (
                actual,
                started_at_ms.saturating_add(shift.as_millis() as u64),
            )
        }
        _ => (monotonic_start, started_at_ms),
    }
}

#[cfg(test)]
mod start_anchor_tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn align_session_start_shifts_both_anchors_to_actual_video_start() {
        let base = Instant::now();
        let actual = base + Duration::from_millis(800);
        let (mono, wall) = align_session_start(base, 1_000_000, Some(actual));
        assert_eq!(mono, actual);
        assert_eq!(wall, 1_000_800);

        assert_eq!(
            align_session_start(base, 1_000_000, None),
            (base, 1_000_000)
        );
        assert_eq!(
            align_session_start(actual, 1_000_000, Some(base)),
            (actual, 1_000_000)
        );
    }
}
