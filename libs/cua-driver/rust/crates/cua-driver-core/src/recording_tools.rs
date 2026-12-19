// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Platform-independent recording / replay tools.
//!
//! Registered on all platforms via `ToolRegistry::register_recording_tools()`.
//!
//! - `start_recording`     — enable trajectory recording to disk (+ optional video)
//! - `stop_recording`      — disable trajectory recording, finalize video
//! - `get_recording_state` — query current recording state
//! - `replay_trajectory`   — replay a previously recorded trajectory
//!
//! Renamed from the older `set_recording(enabled: bool)` toggle in
//! `02f1f033..` — see `JOURNAL_VIDEO.md` for rationale. The split makes
//! the verbs match the CLI subcommand names (`cua-driver recording start|
//! stop|status`) and removes the "is this a setting write?" ambiguity of
//! the old `set_*` name.

use std::sync::{Arc, Mutex, OnceLock, Weak};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::{
    protocol::ToolResult,
    recording::{RecordingSession, RecordingState, StopBy},
    tool::{Tool, ToolDef, ToolRegistry},
};

pub type ReplayRegistrySlot = Arc<Mutex<Weak<ToolRegistry>>>;

// ── start_recording ──────────────────────────────────────────────────────────

pub struct StartRecordingTool {
    session: Arc<RecordingSession>,
}

impl StartRecordingTool {
    pub fn new(session: Arc<RecordingSession>) -> Self {
        Self { session }
    }
}

static START_REC_DEF: OnceLock<ToolDef> = OnceLock::new();

#[async_trait]
impl Tool for StartRecordingTool {
    fn def(&self) -> &ToolDef {
        START_REC_DEF.get_or_init(|| ToolDef {
            name: "start_recording".into(),
            description: "Start trajectory recording for the calling session. Each action-tool \
                invocation (click, right_click, scroll, type_text, press_key, hotkey, \
                set_value) from that session writes a turn folder under `output_dir`. \
                Without `session`, every call on the same connection is recorded, \
                including named-session calls. Other connections and session lifecycle \
                calls (`start_session` / `end_session`) are not recorded. CLI recordings started with \
                `cua-driver recording start` are daemon-wide.\n\n\
                Each turn folder holds:\n\n\
                - `before_state.json` / `after_state.json` — application AX/UIA/AT-SPI \
                  state immediately before and after the action.\n\
                - `before.png` / `after.png` — target-window screenshots immediately \
                  before and after the action.\n\
                - `evidence.json` — capture status and a stable classification when an \
                  expected artifact could not be captured.\n\
                - `app_state.json` — post-action AX/UIA snapshot for the target pid.\n\
                - `screenshot.png` — compatibility alias of `after.png`.\n\
                - `action.json` — tool name, full input arguments, result summary, \
                  result-error flag, pid, click point (when applicable), ISO-8601 \
                  timestamp.\n\
                - `click.png` — for dispatched click-family actions only, `before.png` \
                  with a red marker at the click point. A call refused before target \
                  resolution is explicitly not applicable instead.\n\n\
                The per-turn accessibility walk is bounded like `get_window_state`: \
                `state_timeout_ms` (default 1000) caps each before/after walk, a walk \
                that runs out of budget records the PARTIAL tree, and `evidence.json` \
                carries `truncated`, `truncation_reason`, `nodes_visited`, \
                `nodes_pending` and `timeout_ms` for that phase. A provider that stops \
                answering is abandoned after the budget plus a short grace and the \
                phase is classified `state_capture_timeout`. Actions refused before \
                dispatch (for example an unknown or expired `capture_id`) skip the \
                state walk; their state is classified `not_applicable` / \
                `action_refused_before_dispatch`. Pass `include_accessibility_tree: \
                false` to record screenshots and actions without state.\n\n\
                Pass `redact_values` with any secret the session will type (for \
                example a password): each occurrence in a turn's text files is \
                replaced with `[redacted]`, and such turns are not replayed.\n\n\
                Turn folders are named `turn-00001/`, `turn-00002/`, etc.  Turn \
                numbering restarts at 1 each time recording is (re-)started.\n\n\
                `<output_dir>/session.json` describes the whole recording: \
                `schema_version`, `started_at_unix_ms` (the wall-clock start in \
                Unix epoch milliseconds, unchanged when recording stops), `video` \
                and `cursor`. `started_at_monotonic_ms` holds the same value for \
                older readers; it is not a monotonic clock reading.\n\n\
                **Video is off by default.** Pass `record_video: true` to also \
                capture the main display to `<output_dir>/recording.mp4` (H.264 / \
                30 fps) for the lifetime of the session. The recording is torn \
                down automatically when the MCP client disconnects.\n\n\
                **macOS uses native ScreenCaptureKit** (daemon-owned SCStream + \
                SCRecordingOutput) under the daemon's Screen Recording grant, \
                with no ffmpeg subprocess. Requires macOS 15.0+. On macOS 26 \
                (Tahoe), the first direct capture can also show a one-time \
                consent asking to let Cua Driver bypass the system private \
                window picker and directly access your screen and audio; \
                choose Allow, or run `cua-driver permissions grant` beforehand \
                to answer it up front. The recorder captures screen video only \
                and does not enable system-audio capture.\n\n\
                **Windows + Linux X11 use an ffmpeg subprocess** (`gdigrab` / \
                `x11grab` + libx264). Requires ffmpeg on PATH (winget install \
                Gyan.FFmpeg / apt install ffmpeg); when ffmpeg is missing or \
                fails on startup the per-turn capture (screenshots + \
                action.json) still runs and the session's `last_error` field \
                carries the diagnostic.\n\n\
                **Linux Wayland routes by compositor**: GNOME uses the trusted \
                Shell helper's frames, wlroots compositors use `wf-recorder`, \
                and compositors without wlr-screencopy (KDE/KWin) record the \
                monitor the user grants through the xdg-desktop-portal \
                ScreenCast (one consent dialog per install; requires a build \
                with the `portal-capture` feature and ffmpeg on PATH). \
                Unsupported combinations report the exact limitation in \
                `last_error`.\n\n\
                State persists for the life of the daemon; a restart \
                resets to disabled with no on-disk state. Call `stop_recording` to \
                disable + finalize the mp4."
                .into(),
            input_schema: json!({
                "type": "object",
                "required": ["output_dir"],
                "properties": {
                    "output_dir": {
                        "type": "string",
                        "description": "Absolute or ~-rooted directory where turn folders \
                            and (when enabled) the video file are written."
                    },
                    "record_video": {
                        "type": "boolean",
                        "description": "Capture the main display to <output_dir>/recording.mp4. \
                            Default: false. Set to true to also capture the main \
                            display to recording.mp4 (otherwise only the per-turn \
                            screenshots + JSON are recorded). On macOS this uses native \
                            ScreenCaptureKit (macOS 15.0+); macOS 26 can show a one-time \
                            direct screen-capture consent on first use (see \
                            `cua-driver permissions grant`). On Windows + Linux it \
                            requires ffmpeg on PATH."
                    },
                    "state_timeout_ms": {
                        "type": "integer",
                        "minimum": crate::tool_schema::TIMEOUT_MS_MIN,
                        "maximum": crate::tool_schema::TIMEOUT_MS_MAX,
                        "default": crate::recording::TURN_STATE_TIMEOUT_MS_DEFAULT,
                        "description": "Wall-clock budget in milliseconds for EACH per-turn \
                            before/after accessibility walk (same default and bounds as \
                            get_window_state's timeout_ms). A walk that runs out records \
                            the partial tree and marks it truncated in evidence.json."
                    },
                    "include_accessibility_tree": {
                        "type": "boolean",
                        "default": true,
                        "description": "Default true. Set false to skip the per-turn \
                            before/after accessibility walks entirely; screenshots, \
                            click markers and action.json are still recorded and state \
                            is classified `state_capture_disabled`."
                    },
                    "redact_values": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "minItems": 1,
                        "maxItems": REDACT_VALUES_MAX,
                        "description": "Secret values, such as passwords or tokens, that must \
                            never be written to the recording. Every occurrence in a turn's \
                            action.json and state files is replaced with `[redacted]`, and the \
                            turn is marked `redacted: true` so replay_trajectory skips it. \
                            The values are held in memory only, never written, and cleared \
                            when recording stops. Screenshots and video are not altered."
                    },
                    "session": crate::tool_schema::session_schema()
                },
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use crate::tool_args::ArgsExt;
        let output_dir = args.opt_str("output_dir");
        if output_dir.as_deref().map(str::is_empty).unwrap_or(true) {
            return ToolResult::error("`output_dir` is required.");
        }
        let record_video = args.bool_or("record_video", false);
        // Daemon-injected ownership key (absent for one-shot CLI / anonymous
        // sessions). Stamps the recording so a session-scoped teardown
        // (session_end) only stops the recording its own session started.
        let owner = args.opt_str("_session_id");

        let state_budget = args.bool_or("include_accessibility_tree", true).then(|| {
            crate::recording::StateCaptureBudget {
                timeout_ms: crate::tool_schema::resolve_timeout_ms(args.get("state_timeout_ms")),
            }
        });

        let redactions = match parse_redact_values(args.get("redact_values")) {
            Ok(redactions) => redactions,
            Err(message) => return ToolResult::error(message),
        };

        match self.session.start_with_redactions(
            output_dir.as_deref().unwrap(),
            record_video,
            owner.as_deref(),
            state_budget,
            redactions,
        ) {
            Ok(()) => {
                let state = self.session.current_state();
                // When the caller asked for video and it failed (e.g. macOS
                // ffmpeg TCC prompt deadlock), surface the actual error
                // prominently — the per-turn capture still runs, but the
                // caller deserves to know the mp4 won't materialize.
                let video_failed = record_video && !state.video_active;
                let video_note = if record_video && state.video_active {
                    " (video → recording.mp4)".to_string()
                } else if video_failed {
                    let err = state.last_error.clone().unwrap_or_else(|| "unknown".into());
                    let hint = if crate::video_ffmpeg::find_ffmpeg().is_none() {
                        "\n\nffmpeg was not found. Install it with your package manager \
                         (brew install ffmpeg, winget install Gyan.FFmpeg, or \
                         apt/dnf/pacman install ffmpeg), then restart recording."
                    } else {
                        ""
                    };
                    format!("\n\n⚠️ Video capture failed (per-turn JSON+screenshot still running):\n{err}{hint}")
                } else {
                    String::new()
                };
                let msg = format!(
                    "✅ Recording started -> {}{}",
                    state.output_dir.as_deref().unwrap_or("?"),
                    video_note
                );
                ToolResult::text(msg).with_structured(recording_state_json(&state))
            }
            Err(e) => ToolResult::error(format!("Failed to start recording: {e}")),
        }
    }
}

// ── stop_recording ───────────────────────────────────────────────────────────

pub struct StopRecordingTool {
    session: Arc<RecordingSession>,
}

impl StopRecordingTool {
    pub fn new(session: Arc<RecordingSession>) -> Self {
        Self { session }
    }
}

static STOP_REC_DEF: OnceLock<ToolDef> = OnceLock::new();

#[async_trait]
impl Tool for StopRecordingTool {
    fn def(&self) -> &ToolDef {
        STOP_REC_DEF.get_or_init(|| ToolDef {
            name: "stop_recording".into(),
            description: "Stop trajectory recording. Disables further per-turn capture \
                and, when video was enabled, gracefully terminates the ffmpeg subprocess \
                so the mp4's moov atom is finalized (the file is playable). Calling \
                stop on an already-stopped session is a no-op. The response carries \
                `last_video_path` pointing at the finalized mp4 (when video was on).\n\n\
                A manual `stop_recording` is **unconditional** — it stops whatever \
                recording is active regardless of which session started it. \
                Ownership-scoped teardown (so one client disconnecting can't stop a \
                recording a later client started) is handled by the registry's \
                `session_end` lifecycle hook, not by this tool."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }),
            read_only: false,
            destructive: false,
            idempotent: true,
            open_world: false,
        })
    }

    async fn invoke(&self, _args: Value) -> ToolResult {
        // Manual stop tears down whatever recording is live. Session-scoped
        // teardown is the registry-owned session-end hook's `StopBy::Owner`.
        match self.session.stop(StopBy::Anyone) {
            Ok(()) => {
                let state = self.session.current_state();
                let video_note = state
                    .last_video_path
                    .as_deref()
                    .map(|p| format!(" (video → {p})"))
                    .unwrap_or_default();
                ToolResult::text(format!("✅ Recording stopped.{video_note}"))
                    .with_structured(recording_state_json(&state))
            }
            Err(e) => ToolResult::error(format!("Failed to stop recording: {e}")),
        }
    }
}

// ── get_recording_state ───────────────────────────────────────────────────────

pub struct GetRecordingStateTool {
    session: Arc<RecordingSession>,
}

impl GetRecordingStateTool {
    pub fn new(session: Arc<RecordingSession>) -> Self {
        Self { session }
    }
}

static GET_REC_DEF: OnceLock<ToolDef> = OnceLock::new();

#[async_trait]
impl Tool for GetRecordingStateTool {
    fn def(&self) -> &ToolDef {
        GET_REC_DEF.get_or_init(|| ToolDef {
            name: "get_recording_state".into(),
            // Description ported from Swift `GetRecordingStateTool.swift`.
            description: "Report the current trajectory recorder state: whether recording \
                is enabled, the output directory (when enabled), and the 1-based counter \
                for the next turn folder that will be written. Counter increments on every \
                recorded action tool call and resets to 1 each time recording is \
                (re-)enabled.\n\n\
                Pure read-only.".into(),
            input_schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
            read_only: true,
            destructive: false,
            idempotent: true,
            open_world: false,
        })
    }

    async fn invoke(&self, _args: Value) -> ToolResult {
        let state = self.session.current_state();
        // Match Swift text format 1:1:
        //   "✅ recording: enabled output_dir=<path> next_turn=<N>"
        //   "✅ recording: disabled"
        let summary = if state.enabled {
            format!(
                "recording: enabled output_dir={} next_turn={}",
                state.output_dir.as_deref().unwrap_or("?"),
                state.next_turn
            )
        } else {
            "recording: disabled".to_owned()
        };
        ToolResult::text(format!("✅ {summary}")).with_structured(recording_state_json(&state))
    }
}

// ── replay_trajectory ─────────────────────────────────────────────────────────

pub struct ReplayTrajectoryTool {
    registry: ReplayRegistrySlot,
}

impl ReplayTrajectoryTool {
    pub fn new(registry: ReplayRegistrySlot) -> Self {
        Self { registry }
    }
}

pub const REPLAY_TRAJECTORY_TOOL: &str = "replay_trajectory";

static REPLAY_DEF: OnceLock<ToolDef> = OnceLock::new();

#[async_trait]
impl Tool for ReplayTrajectoryTool {
    fn def(&self) -> &ToolDef {
        REPLAY_DEF.get_or_init(|| ToolDef {
            name: REPLAY_TRAJECTORY_TOOL.into(),
            // Description ported from Swift `ReplayTrajectoryTool.swift`
            // with its caveats about element-indexed actions and recording-
            // during-replay semantics.
            description: "Replay a recorded trajectory by re-invoking every turn's tool call \
                in lexical order. `dir` must point at a directory previously written by \
                `start_recording`. Each `turn-NNNNN/` is parsed for `action.json`, and the \
                recorded tool is called with its recorded `arguments` via the same dispatch \
                path an MCP / CLI call uses.\n\n\
                Caveats:\n\
                - Element-token actions (`click({pid, element_token})` etc.) will fail \
                  because element tokens are per-snapshot and don't survive across \
                  sessions. Pixel clicks (`click({pid, x, y})`) and all keyboard tools \
                  replay cleanly. Failures are reported but don't stop replay unless \
                  `stop_on_error` is true.\n\
                - `get_window_state` and other read-only tools are NOT currently recorded, \
                  so replays do not re-populate the per-(pid, window_id) element cache.\n\
                - If recording is ENABLED while replay runs, the replay itself is recorded \
                  into the currently configured output directory.  That's deliberate: \
                  recording a replay against a new build and diffing the two trajectories \
                  is the regression-test workflow.".into(),
            input_schema: json!({
                "type": "object",
                "required": ["dir"],
                "properties": {
                    "dir":           { "type": "string",  "description": "Trajectory directory previously written by `start_recording`. Absolute or ~-rooted." },
                    "delay_ms":      { "type": "integer", "minimum": 0, "maximum": 10000, "description": "Milliseconds to sleep between turns, for human-observable pacing. Default 500." },
                    "stop_on_error": { "type": "boolean", "description": "Stop replay on the first tool-call error. Default true — set false to best-effort through the full trajectory." }
                },
                "additionalProperties": false
            }),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: false,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        // Swift error wording 1:1.
        let dir_str = match args.get("dir").and_then(|v| v.as_str()) {
            Some(v) if !v.is_empty() => v.to_owned(),
            _ => return ToolResult::error("Missing required string field `dir`."),
        };
        use crate::tool_args::ArgsExt;
        let delay_ms = args.u64_or("delay_ms", 500).min(10_000);
        let stop_on_error = args.bool_or("stop_on_error", true);

        // Expand ~/
        let dir = {
            let p = std::path::PathBuf::from(&dir_str);
            if let Some(relative) = dir_str.strip_prefix("~/") {
                if let Ok(home) = std::env::var("HOME") {
                    std::path::PathBuf::from(home).join(relative)
                } else {
                    p
                }
            } else {
                p
            }
        };

        if !dir.exists() {
            return ToolResult::error(format!(
                "Trajectory directory does not exist: {}",
                dir.display()
            ));
        }

        // Collect and sort turn-NNNNN directories.
        let mut turn_dirs: Vec<_> = std::fs::read_dir(&dir)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_dir()
                            && p.file_name()
                                .and_then(|n| n.to_str())
                                .map(|n| n.starts_with("turn-"))
                                .unwrap_or(false)
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        turn_dirs.sort();

        if turn_dirs.is_empty() {
            return ToolResult::error(format!(
                "No turn-NNNNN folders found under {}",
                dir.display()
            ));
        }

        // Actions are read only from inside the trajectory directory, the
        // scope a capability manifest approved; a turn or action.json linked
        // elsewhere is reported as a failed turn instead of being followed.
        let canonical_dir = match std::fs::canonicalize(&dir) {
            Ok(path) => path,
            Err(error) => {
                return ToolResult::error(format!(
                    "Trajectory directory could not be resolved: {error}"
                ))
            }
        };

        let registry = match self.registry.lock().unwrap().upgrade() {
            Some(r) => r,
            None => {
                return ToolResult::error("Replay not available: registry not initialised yet.")
            }
        };

        let mut attempted = 0u32;
        let mut succeeded = 0u32;
        let mut failed = 0u32;
        let mut turns_json = Vec::new();
        let mut first_failure: Option<(String, String, String)> = None;

        for turn_dir in &turn_dirs {
            let turn_name = turn_dir
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("?")
                .to_owned();

            let action_path = turn_dir.join("action.json");
            let (tool_name, tool_args) = match read_contained_action(&action_path, &canonical_dir)
                .and_then(|text| parse_action_text(&text))
            {
                Ok(v) => v,
                Err(e) => {
                    failed += 1;
                    if first_failure.is_none() {
                        first_failure =
                            Some((turn_name.clone(), "action.json".into(), e.to_string()));
                    }
                    turns_json.push(json!({
                        "turn": turn_name,
                        "ok": false,
                        "parse_error": e.to_string()
                    }));
                    if stop_on_error {
                        break;
                    }
                    continue;
                }
            };

            attempted += 1;
            let result = registry.invoke(&tool_name, tool_args).await;
            let is_err = result.is_error.unwrap_or(false);
            let summary = result
                .content
                .iter()
                .find_map(|c| {
                    if let crate::protocol::Content::Text { text, .. } = c {
                        Some(text.as_str())
                    } else {
                        None
                    }
                })
                .unwrap_or("")
                .to_owned();

            turns_json.push(json!({
                "turn": turn_name,
                "tool": &tool_name,
                "ok": !is_err,
                "result_summary": &summary,
            }));

            if is_err {
                failed += 1;
                if first_failure.is_none() {
                    first_failure = Some((turn_name.clone(), tool_name.clone(), summary));
                }
                if stop_on_error {
                    break;
                }
            } else {
                succeeded += 1;
            }

            if delay_ms > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            }
        }

        let dir_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or("?");
        let mut summary_text = format!(
            "replay {dir_name}: attempted={attempted} succeeded={succeeded} failed={failed}"
        );
        if let Some((ref turn, ref tool, _)) = first_failure {
            summary_text.push_str(&format!(" first_failure={turn}:{tool}"));
        }

        let mut structured = json!({
            "directory": dir.to_string_lossy(),
            "attempted": attempted,
            "succeeded": succeeded,
            "failed": failed,
            "stop_on_error": stop_on_error,
            "turns": turns_json,
        });
        if let Some((turn, tool, error)) = first_failure {
            structured["first_failure"] = json!({ "turn": turn, "tool": tool, "error": error });
        }

        ToolResult::text(summary_text).with_structured(structured)
    }
}

// ── helpers ───────────────────────────────────────────────────────────────────

fn recording_state_json(state: &RecordingState) -> Value {
    json!({
        // "recording" mirrors the Swift field name for parity.
        "recording": state.enabled,
        "enabled": state.enabled,
        "output_dir": state.output_dir,
        "next_turn": state.next_turn,
        "last_error": state.last_error,
        "video_active": state.video_active,
        "last_video_path": state.last_video_path,
        // Session that owns the live recording (the daemon-injected
        // `_session_id`), or null when started anonymously. Informational; the
        // proxy-exit teardown drives ownership via the daemon `session_end`
        // signal rather than reading this back.
        "owner": state.owner,
    })
}

/// Upper bound on `start_recording`'s `redact_values` list.
const REDACT_VALUES_MAX: usize = 64;

/// Never echoes a value back: error messages name only the position.
fn parse_redact_values(value: Option<&Value>) -> Result<crate::recording::Redactions, String> {
    let Some(value) = value.filter(|value| !value.is_null()) else {
        return Ok(crate::recording::Redactions::default());
    };
    let items = value
        .as_array()
        .ok_or_else(|| "`redact_values` must be an array of strings.".to_owned())?;
    if items.len() > REDACT_VALUES_MAX {
        return Err(format!(
            "`redact_values` accepts at most {REDACT_VALUES_MAX} values."
        ));
    }
    let mut values = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        match item.as_str() {
            Some(text) if !text.is_empty() => values.push(text.to_owned()),
            _ => {
                return Err(format!(
                    "`redact_values[{index}]` must be a non-empty string."
                ))
            }
        }
    }
    Ok(crate::recording::Redactions::new(values))
}

/// Read a turn's action.json only from inside the trajectory directory.
/// A missing file fails closed. The path is resolved, required to stay in
/// the directory, and then opened without following a final link, so the
/// bytes parsed come from a file inside the approved scope.
fn read_contained_action(
    path: &std::path::Path,
    canonical_dir: &std::path::Path,
) -> anyhow::Result<String> {
    use std::io::Read;
    match std::fs::symlink_metadata(path) {
        Ok(_) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            anyhow::bail!("Missing action.json")
        }
        Err(error) => return Err(error.into()),
    }
    let canonical = std::fs::canonicalize(path)?;
    if !canonical.starts_with(canonical_dir) {
        anyhow::bail!("action.json resolves outside the trajectory directory");
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW);
    }
    let mut file = options.open(&canonical)?;
    if !file.metadata()?.is_file() {
        anyhow::bail!("action.json is not a regular file");
    }
    let mut text = String::new();
    file.read_to_string(&mut text)?;
    Ok(text)
}

#[cfg(test)]
fn parse_action_json(path: &std::path::Path) -> anyhow::Result<(String, Value)> {
    parse_action_text(&std::fs::read_to_string(path)?)
}

fn parse_action_text(text: &str) -> anyhow::Result<(String, Value)> {
    let obj: Value = serde_json::from_str(text)?;
    let tool = obj
        .get("tool")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("action.json missing 'tool' string field"))?
        .to_owned();
    // A turn whose arguments lost a secret value would replay the placeholder
    // (for example typing "[redacted]"), so it is refused instead.
    if obj.get("redacted").and_then(Value::as_bool) == Some(true) {
        anyhow::bail!(
            "turn arguments were redacted when recorded (start_recording redact_values); \
             it cannot be replayed as recorded"
        );
    }
    let tool_args = obj
        .get("arguments")
        .cloned()
        .unwrap_or(Value::Object(Default::default()));
    Ok((tool, tool_args))
}

// ── install_ffmpeg ────────────────────────────────────────────────────────────
//
// Confirmation-gated installer for the ffmpeg binary that the Linux/Windows
// video backend shells out to. Called without `confirm` it only REPORTS the
// command it would run (read-only preview); `confirm: true` runs it. Marked
// destructive + open_world so conforming MCP clients also gate it behind a
// human approval. ffmpeg is invoked as a separate process, never linked.

pub struct InstallFfmpegTool;
static INSTALL_FFMPEG_DEF: OnceLock<ToolDef> = OnceLock::new();

#[async_trait]
impl Tool for InstallFfmpegTool {
    fn def(&self) -> &ToolDef {
        INSTALL_FFMPEG_DEF.get_or_init(|| ToolDef {
            name: "install_ffmpeg".into(),
            description: "Install the ffmpeg binary used by start_recording's video \
                capture (Linux/Windows; macOS records natively and needs no ffmpeg). \
                Two-step and confirmed: called without `confirm` it only REPORTS the \
                exact install command for this platform's package manager; pass \
                `confirm: true` to actually run it. No-op if ffmpeg is already on PATH. \
                ffmpeg is run as a separate process, never linked into the driver."
                .into(),
            input_schema: json!({"type":"object","properties":{
                "confirm":{"type":"boolean","description":"Run the install command. Without it, only the planned command is reported."}
            },"additionalProperties":false}),
            read_only: false,
            destructive: true,
            idempotent: false,
            open_world: true,
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use crate::tool_args::ArgsExt;

        if let Some(path) = crate::video_ffmpeg::find_ffmpeg() {
            return ToolResult::text(format!(
                "✅ ffmpeg already available ({}). Nothing to install.",
                path.display()
            ))
            .with_structured(json!({
                "installed": true, "ran": false, "path": path.display().to_string()
            }));
        }

        let Some(plan) = crate::ffmpeg_install::install_plan() else {
            return ToolResult::error(
                "ffmpeg is not installed and no supported package manager was found to \
                 install it automatically. Install ffmpeg manually and put it on PATH \
                 (Linux: apt/dnf/pacman/zypper/apk/snap; macOS: `brew install ffmpeg`; \
                 Windows: `winget install Gyan.FFmpeg`).",
            );
        };

        if !args.bool_or("confirm", false) {
            return ToolResult::text(format!(
                "ffmpeg is not installed. To install it via {}, re-call install_ffmpeg \
                 with confirm=true.\n\nCommand that will run:\n  {}",
                plan.manager,
                plan.display()
            ))
            .with_structured(json!({
                "installed": false, "ran": false,
                "manager": plan.manager, "command": plan.display()
            }));
        }

        let display = plan.display();
        let result =
            tokio::task::spawn_blocking(move || crate::ffmpeg_install::run_install(&plan)).await;
        match result {
            Ok(Ok((cmd_ok, output))) => match crate::video_ffmpeg::find_ffmpeg() {
                Some(path) => ToolResult::text(format!("✅ ffmpeg installed via `{display}`."))
                    .with_structured(json!({
                        "installed": true, "ran": true,
                        "command": display, "path": path.display().to_string()
                    })),
                None => ToolResult::error(format!(
                    "Ran the install command but ffmpeg is still not found.\n\
                     Command: {display}\ncommand_succeeded={cmd_ok}\nOutput tail:\n{output}"
                )),
            },
            Ok(Err(e)) => {
                ToolResult::error(format!("ffmpeg install failed: {e}\nCommand: {display}"))
            }
            Err(e) => ToolResult::error(format!("install task error: {e}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn start_recording_resolves_the_per_turn_state_budget() {
        let session = Arc::new(RecordingSession::new());
        let tool = StartRecordingTool::new(session.clone());
        let properties = &tool.def().input_schema["properties"];
        assert_eq!(properties["state_timeout_ms"]["default"], 1000);
        assert_eq!(properties["include_accessibility_tree"]["default"], true);

        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path().to_str().unwrap();
        for (args, expected) in [
            (json!({"output_dir": dir}), Some(1000)),
            (
                json!({"output_dir": dir, "state_timeout_ms": 250}),
                Some(250),
            ),
            // Clamped to the shared timeout_ms bounds.
            (json!({"output_dir": dir, "state_timeout_ms": 1}), Some(100)),
            (
                json!({"output_dir": dir, "include_accessibility_tree": false}),
                None,
            ),
        ] {
            let result = tool.invoke(args.clone()).await;
            assert_ne!(result.is_error, Some(true), "{args}");
            assert_eq!(
                session.state_budget().map(|budget| budget.timeout_ms),
                expected,
                "{args}"
            );
            session.stop(StopBy::Anyone).unwrap();
        }
    }

    #[test]
    fn replay_refuses_redacted_turns() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("action.json");
        std::fs::write(
            &path,
            r#"{"tool":"type_text","arguments":{"text":"[redacted]"},"redacted":true}"#,
        )
        .unwrap();
        let error = parse_action_json(&path).unwrap_err().to_string();
        assert!(error.contains("redacted"), "{error}");
    }

    #[tokio::test]
    async fn start_recording_validates_redact_values_without_echoing_them() {
        let session = Arc::new(RecordingSession::new());
        let tool = StartRecordingTool::new(session.clone());
        let schema = &tool.def().input_schema["properties"]["redact_values"];
        assert_eq!(schema["type"], "array");
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path().to_str().unwrap();

        for bad in [
            json!("hunter2-Secret"),
            json!(["hunter2-Secret", ""]),
            json!([7]),
        ] {
            let result = tool
                .invoke(json!({"output_dir": dir, "redact_values": bad}))
                .await;
            assert_eq!(result.is_error, Some(true), "{bad}");
            let text = serde_json::to_string(&result.content).unwrap();
            assert!(!text.contains("hunter2-Secret"), "{text}");
            assert!(!session.current_state().enabled);
        }

        let result = tool
            .invoke(json!({"output_dir": dir, "redact_values": ["hunter2-Secret"]}))
            .await;
        assert_ne!(result.is_error, Some(true));
        let text = serde_json::to_string(&result.content).unwrap()
            + &serde_json::to_string(&result.structured_content).unwrap_or_default();
        assert!(!text.contains("hunter2-Secret"), "{text}");
        session.stop(StopBy::Anyone).unwrap();
        for entry in std::fs::read_dir(directory.path()).unwrap() {
            let path = entry.unwrap().path();
            if path.is_file() {
                let bytes = std::fs::read_to_string(&path).unwrap_or_default();
                assert!(!bytes.contains("hunter2-Secret"), "{}", path.display());
            }
        }
    }
}
