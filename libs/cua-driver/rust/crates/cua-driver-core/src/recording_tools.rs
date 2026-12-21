// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Platform-independent recording tools.
//!
//! Registered on all platforms via `ToolRegistry::register_recording_tools()`.
//!
//! - `start_recording`     — enable trajectory recording to disk (+ optional video)
//! - `stop_recording`      — disable trajectory recording, finalize video
//! - `get_recording_state` — query current recording state

use std::sync::{Arc, OnceLock};

use async_trait::async_trait;
use serde_json::{json, Value};

use crate::{
    protocol::ToolResult,
    recording::{RecordingSession, RecordingState, StopBy},
    tool::{Tool, ToolDef},
};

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
            description: "Record actions in this session to output_dir. Omitting session covers all sessions on this \
                connection. Other connections and session lifecycle calls are excluded. CLI recording is \
                daemon-wide. Supply redact_values for secrets in text files. Screenshots and video can \
                still show secrets.\n\
                \n\
                Each turn-00001/ etc. stores action.json (arguments, result, pid, point and timestamp), \
                before/after screenshots and accessibility state, evidence.json for missing or partial \
                captures, and click.png for dispatched clicks. app_state.json and screenshot.png provide \
                compatibility copies. A stalled provider gives state_capture_timeout. A pre-dispatch \
                refusal skips capture (action_refused_before_dispatch). Numbering restarts at 1. \
                session.json includes schema_version, video, cursor and started_at_unix_ms (also the \
                legacy started_at_monotonic_ms).\n\
                \n\
                Optional recording.mp4 captures the main display (H.264, 30 fps). macOS 15+ uses \
                ScreenCaptureKit under the daemon's Screen Recording grant without system audio. macOS 26 \
                may show a one-time direct capture prompt. See `cua-driver permissions grant`. Windows and \
                X11 require ffmpeg. Wayland uses the trusted GNOME helper, wf-recorder on wlroots or a \
                user-granted portal monitor (portal-capture build and ffmpeg). Video failure leaves turn \
                capture running. Check last_error.\n\
                \n\
                Call stop_recording to finalize video. Disconnect stops capture and daemon restart \
                disables recording."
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
                        "description": "Also capture the main display to recording.mp4. Default false."
                    },
                    "state_timeout_ms": {
                        "type": "integer",
                        "minimum": crate::tool_schema::TIMEOUT_MS_MIN,
                        "maximum": crate::tool_schema::TIMEOUT_MS_MAX,
                        "default": crate::recording::TURN_STATE_TIMEOUT_MS_DEFAULT,
                        "description": "Budget in ms for each before/after tree walk. Timeouts record a partial tree and flag truncation in evidence.json."
                    },
                    "include_accessibility_tree": {
                        "type": "boolean",
                        "default": true,
                        "description": "Default true. False skips both walks (state_capture_disabled) and keeps screenshots, click markers and action.json."
                    },
                    "redact_values": {
                        "type": "array",
                        "items": { "type": "string", "minLength": 1 },
                        "minItems": 1,
                        "maxItems": REDACT_VALUES_MAX,
                        "description": "Secret values, such as passwords or tokens, that must \
                            never be written to the recording. Every occurrence in a turn's \
                            action.json and state files is replaced with `[redacted]`, and the \
                            turn is marked `redacted: true`. \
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
