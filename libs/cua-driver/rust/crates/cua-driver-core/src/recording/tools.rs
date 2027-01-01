// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Platform-independent recording tools.
//!
//! Registered on all platforms via `Wire::register_recording_tools()`.
//!
//! - `start_recording`     — enable trajectory recording to disk (+ optional video)
//! - `stop_recording`      — disable trajectory recording, finalize video
//! - `get_recording_state` — query current recording state

use std::path::Path;
#[cfg(test)]
use std::sync::Arc;

use serde_json::{json, Value};

use crate::{
    protocol::ToolResult,
    recording::{RecordingSession, RecordingState, StopBy},
    wire::ToolDef,
};

// ── start_recording ──────────────────────────────────────────────────────────

fn start_recording_def() -> ToolDef {
    ToolDef {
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
    }
}

pub fn start_recording(session: &RecordingSession, args: &Value) -> ToolResult {
    match parse_start(args) {
        Ok(request) => start_owned(session, request, None),
        Err(refusal) => refusal,
    }
}
pub(crate) struct Start {
    directory: String,
    video: bool,
    budget: Option<super::StateCaptureBudget>,
    redactions: super::Redactions,
}
pub(crate) fn parse_start(args: &Value) -> Result<Start, ToolResult> {
    use crate::tool_args::ArgsExt;
    let directory = args
        .opt_str("output_dir")
        .filter(|dir| !dir.is_empty())
        .ok_or_else(|| ToolResult::error("`output_dir` is required."))?;
    let record_video = args.bool_or("record_video", false);
    let state_budget = args.bool_or("include_accessibility_tree", true).then(|| {
        crate::recording::StateCaptureBudget {
            timeout_ms: crate::tool_schema::resolve_timeout_ms(args.get("state_timeout_ms")),
        }
    });

    let redactions = parse_redact_values(args.get("redact_values")).map_err(ToolResult::error)?;
    Ok(Start {
        directory,
        video: record_video,
        budget: state_budget,
        redactions,
    })
}
pub(crate) fn start_owned(
    session: &RecordingSession,
    request: Start,
    owner: Option<&str>,
) -> ToolResult {
    let record_video = request.video;
    let directory = super::expand_tilde(&request.directory);
    if holds_recording(&directory) {
        return ToolResult::error(format!(
            "Failed to start recording: {} already holds a recording, which a new one would \
             overwrite. Choose an unused output_dir.",
            directory.display()
        ));
    }
    match session.start_with_redactions(
        &request.directory,
        record_video,
        owner,
        request.budget,
        request.redactions,
    ) {
        Ok(()) => {
            let state = session.current_state();
            // When the caller asked for video and it failed (e.g. macOS
            // ffmpeg TCC prompt deadlock), surface the actual error
            // prominently — the per-turn capture still runs, but the
            // caller deserves to know the mp4 won't materialize.
            let video_failed = record_video && !state.video_active;
            let video_note = if record_video && state.video_active {
                " (video → recording.mp4)".to_string()
            } else if video_failed {
                let err = state.last_error.clone().unwrap_or_else(|| "unknown".into());
                let hint = if super::video::ffmpeg::find_ffmpeg().is_none() {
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

/// Whether an earlier recording left turns or a video in `directory`. Turn
/// numbers restart at 1, so a new recording would replace those files and leave
/// the rest of the old turns among its own. A start that recorded nothing
/// leaves neither, and its directory can be used again.
fn holds_recording(directory: &Path) -> bool {
    let video = directory.join("recording.mp4");
    if video.metadata().is_ok_and(|video| video.len() > 0) {
        return true;
    }
    let entries = std::fs::read_dir(directory).into_iter().flatten().flatten();
    entries
        .filter(|entry| {
            let name = entry.file_name();
            let number = name.to_str().and_then(|name| name.strip_prefix("turn-"));
            number.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        })
        .any(|entry| entry.path().is_dir())
}

// ── stop_recording ───────────────────────────────────────────────────────────

fn stop_recording_def() -> ToolDef {
    ToolDef {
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
    }
}

pub fn stop_recording(session: &RecordingSession) -> ToolResult {
    // Manual stop tears down whatever recording is live. Session-scoped
    // teardown is the registry-owned session-end hook's `StopBy::Owner`.
    match session.stop(StopBy::Anyone) {
        Ok(()) => {
            let state = session.current_state();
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

// ── get_recording_state ───────────────────────────────────────────────────────

fn get_recording_state_def() -> ToolDef {
    ToolDef {
        name: "get_recording_state".into(),
        // Description ported from Swift `GetRecordingStateTool.swift`.
        description: "Report the current trajectory recorder state: whether recording \
            is enabled, the output directory (when enabled), and the 1-based counter \
            for the next turn folder that will be written. Counter increments on every \
            recorded action tool call and resets to 1 each time recording is \
            (re-)enabled.\n\n\
            Pure read-only."
            .into(),
        input_schema: json!({ "type": "object", "properties": {}, "additionalProperties": false }),
        read_only: true,
        destructive: false,
        idempotent: true,
        open_world: false,
    }
}

pub fn get_recording_state(session: &RecordingSession) -> ToolResult {
    let state = session.current_state();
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

pub(crate) fn definitions() -> [ToolDef; 3] {
    [
        start_recording_def(),
        stop_recording_def(),
        get_recording_state_def(),
    ]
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

    #[test]
    fn start_recording_resolves_the_per_turn_state_budget() {
        let session = Arc::new(RecordingSession::new());
        let properties = &start_recording_def().input_schema["properties"];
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
            let result = start_recording(&session, &args);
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
    fn start_recording_validates_redact_values_without_echoing_them() {
        let session = Arc::new(RecordingSession::new());
        let schema = &start_recording_def().input_schema["properties"]["redact_values"];
        assert_eq!(schema["type"], "array");
        let directory = tempfile::tempdir().unwrap();
        let dir = directory.path().to_str().unwrap();

        for bad in [
            json!("hunter2-Secret"),
            json!(["hunter2-Secret", ""]),
            json!([7]),
        ] {
            let result =
                start_recording(&session, &json!({"output_dir": dir, "redact_values": bad}));
            assert_eq!(result.is_error, Some(true), "{bad}");
            let text = serde_json::to_string(&result.content).unwrap();
            assert!(!text.contains("hunter2-Secret"), "{text}");
            assert!(!session.current_state().enabled);
        }

        let result = start_recording(
            &session,
            &json!({"output_dir": dir, "redact_values": ["hunter2-Secret"]}),
        );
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

    #[test]
    fn start_recording_keeps_the_recording_a_directory_already_holds() {
        fn files(dir: &Path) -> std::collections::BTreeMap<std::path::PathBuf, Vec<u8>> {
            let mut found = std::collections::BTreeMap::new();
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    found.extend(files(&path));
                } else {
                    found.insert(path.clone(), std::fs::read(&path).unwrap());
                }
            }
            found
        }
        fn press(session: &RecordingSession, key: &str) {
            let args = json!({ "key": key });
            let turn = session.begin_turn("press_key", &args, 0, Default::default());
            session.finish_turn(turn.expect("the recording is live"), "pressed");
        }
        let refused = |session: &RecordingSession, args: Value| {
            let result = start_recording(session, &args);
            assert_eq!(result.is_error, Some(true), "{result:?}");
            let text = serde_json::to_string(&result.content).unwrap();
            assert!(text.contains("already holds a recording"), "{text}");
        };
        let root = tempfile::tempdir().unwrap();
        let first = root.path().join("first");
        let session = RecordingSession::new();
        let start = json!({ "output_dir": first });
        assert_ne!(start_recording(&session, &start).is_error, Some(true));
        press(&session, "a");
        press(&session, "b");

        // A start over the live recording leaves it running.
        refused(&session, start.clone());
        press(&session, "c");
        assert_eq!(session.current_state().next_turn, 4);
        session.stop(StopBy::Anyone).unwrap();

        let recorded = files(&first);
        assert!(recorded.contains_key(&first.join("turn-00003").join("action.json")));
        refused(&session, start);
        assert!(!session.current_state().enabled);
        assert_eq!(files(&first), recorded);

        // A video counts without any turns. Other files do not.
        let second = root.path().join("second");
        std::fs::create_dir(&second).unwrap();
        std::fs::write(second.join("turn-notes.txt"), "mine").unwrap();
        std::fs::write(second.join("recording.mp4"), "video").unwrap();
        refused(&session, json!({ "output_dir": second }));
        std::fs::remove_file(second.join("recording.mp4")).unwrap();
        let result = start_recording(&session, &json!({ "output_dir": second }));
        assert_ne!(result.is_error, Some(true), "{result:?}");
        session.stop(StopBy::Anyone).unwrap();
    }
}
