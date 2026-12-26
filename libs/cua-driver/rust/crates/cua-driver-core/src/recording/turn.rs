// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One recorded turn: what is captured around the action, and the files it
//! leaves in `turn-NNNNN/`.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde_json::Value;

use super::state::{
    capture_state_with_retry, StateCapture, StateCaptureBudget, StatePlan,
    STATE_CAPTURE_RETRY_BACKOFF, STATE_SKIPPED_DISABLED, STATE_SKIPPED_PREDICTION_MISSED,
    STATE_SKIPPED_REFUSED,
};
use super::{
    iso8601_utc_from_unix_ms, now_ms, write_json_atomic, EvidenceSource, Redactions,
    CAPTURE_FAILED, TARGET_UNAVAILABLE,
};
use crate::action_record::{ActionEffect, ActionExecutionRecord};
use crate::image_utils::{self, CapturedImage, RgbaFrame};

#[derive(Default)]
pub(super) struct TurnCapture {
    pub state: StateCapture,
    /// PNG bytes.
    pub screenshot: Option<Vec<u8>>,
    pub screenshot_classification: Option<&'static str>,
    /// The pixels of `screenshot`, kept from before a click so its marker is
    /// painted on them instead of on a decoded copy of the PNG.
    pub frame: Option<RgbaFrame>,
}

/// The one dispatch-click capture a turn may attempt. `Pending` means no
/// eligible dispatch tried it, so the turn keeps its pre-action evidence;
/// `Failed` never falls back to that evidence.
#[derive(Default)]
pub(super) enum DispatchClickCapture {
    #[default]
    Pending,
    Captured {
        png: Vec<u8>,
        x: f64,
        y: f64,
    },
    Failed(&'static str),
}

/// The click a recorded turn is about to dispatch. The registry hands it to
/// the tool ([`Tool::invoke_recorded`](crate::tool::Tool::invoke_recorded)),
/// so a backend that moves the aim while it prepares the target can record
/// where the input really lands. Unrecorded and private calls have none.
pub struct DispatchClick {
    pub(super) window_id: u64,
    pub(super) pid: i64,
    pub(super) capture: Mutex<DispatchClickCapture>,
}

impl DispatchClick {
    pub(crate) fn new(window_id: u64, pid: i64) -> Self {
        Self {
            window_id,
            pid,
            capture: Mutex::default(),
        }
    }

    /// Capture the exact target after scrolling and focus preparation and
    /// before input: its PNG and the point in it. A call for another window
    /// captures nothing. Only the first attempt counts, even when it fails.
    pub fn capture(
        &self,
        window_id: u64,
        pid: i64,
        capture: impl FnOnce() -> Option<(Vec<u8>, f64, f64)>,
    ) {
        if (self.window_id, self.pid) != (window_id, pid) {
            return;
        }
        let mut retained = self.capture.lock().unwrap();
        if !matches!(*retained, DispatchClickCapture::Pending) {
            return;
        }
        // Callers are async tool handlers; the capture is a synchronous
        // screenshot, so it must not hold the runtime worker.
        *retained = match crate::blocking::run_blocking_section(capture) {
            Some((png, x, y)) if point_in_image(&png, x, y) => {
                DispatchClickCapture::Captured { png, x, y }
            }
            Some(_) => DispatchClickCapture::Failed("invalid_capture"),
            None => DispatchClickCapture::Failed(CAPTURE_FAILED),
        };
    }
}

/// Whether the point is inside the PNG. Reads only its header.
pub(super) fn point_in_image(png: &[u8], x: f64, y: f64) -> bool {
    image_utils::png_dimensions(png).is_ok_and(|(width, height)| {
        (0.0..f64::from(width)).contains(&x) && (0.0..f64::from(height)).contains(&y)
    })
}

/// A reserved recording turn captured immediately before tool dispatch.
/// `ToolRegistry` passes this token back after dispatch so both phases share
/// one stable `turn-NNNNN` directory even when calls complete out of order.
pub struct PendingTurn {
    pub(super) generation: u64,
    pub(super) turn_dir: PathBuf,
    pub(super) tool_name: String,
    pub(super) args: Value,
    pub(super) start_ms: u64,
    pub(super) session_start_ms: u64,
    pub(super) window_id: Option<u64>,
    pub(super) pid: Option<i64>,
    pub(super) click_point: Option<(f64, f64)>,
    pub(super) capture_visual_state: bool,
    /// Per-turn application-state budget; `None` when state capture is
    /// disabled for this recording.
    pub(super) state_budget: Option<StateCaptureBudget>,
    /// Refusal code predicted before dispatch (for example an unknown or
    /// expired `capture_id`). The before-state walk was skipped for it.
    pub(super) predicted_refusal: Option<&'static str>,
    pub(super) before: TurnCapture,
    pub(super) dispatch_click: Option<Arc<DispatchClick>>,
    /// Caller-supplied secret values scrubbed from this turn's text files.
    pub(super) redactions: Redactions,
}

impl PendingTurn {
    /// The recorded click, for the tool that dispatches it.
    pub(crate) fn dispatch_click(&self) -> Option<Arc<DispatchClick>> {
        self.dispatch_click.clone()
    }
}

impl TurnCapture {
    pub fn privacy_suppressed() -> Self {
        Self {
            screenshot_classification: Some("privacy_suppressed"),
            ..Self::default()
        }
    }
}

/// Photograph and walk a turn's target. `keep_frame` retains the pixels for a
/// click marker.
pub(super) fn capture_turn(
    source: Option<&Arc<dyn EvidenceSource>>,
    window_id: Option<u64>,
    pid: Option<i64>,
    plan: StatePlan,
    keep_frame: bool,
) -> TurnCapture {
    let image = source.map_or(Err("capture_hook_unavailable"), |source| {
        source.screenshot(window_id, pid)
    });
    let (screenshot, screenshot_classification, frame) = match image {
        Ok(CapturedImage::Png(png)) => (Some(png), None, None),
        Ok(CapturedImage::Rgba(frame)) => {
            match image_utils::encode_rgba_to_png(&frame.rgba, frame.width, frame.height) {
                Ok(png) => (Some(png), None, keep_frame.then_some(frame)),
                Err(_) => (None, Some(CAPTURE_FAILED), None),
            }
        }
        Err(classification) => (None, Some(classification), None),
    };
    // The platform found no window for the pid, so there is no tree to walk
    // either. Say so instead of letting the walk fail as `capture_failed`.
    let no_target_window =
        window_id.is_none() && screenshot_classification == Some(TARGET_UNAVAILABLE);
    let state = match (plan, source) {
        // No target application: there is no state to walk.
        _ if pid.is_none() => StateCapture::default(),
        _ if no_target_window => StateCapture::skipped(TARGET_UNAVAILABLE),
        (StatePlan::Skip(classification), _) => StateCapture::skipped(classification),
        (StatePlan::Capture(budget), Some(source)) => {
            capture_state_with_retry(source, window_id, pid, budget, STATE_CAPTURE_RETRY_BACKOFF)
        }
        (StatePlan::Capture(_), None) => StateCapture::default(),
    };
    TurnCapture {
        state,
        screenshot,
        screenshot_classification,
        frame,
    }
}

/// Whether the tool refused the call before any input reached the target, so
/// the application cannot have changed. A click-family call rejected with no
/// action record is only treated as refused when the dispatcher predicted it.
fn refused_before_any_dispatch(
    pending: &PendingTurn,
    action_record: Option<&ActionExecutionRecord>,
    result_is_error: bool,
) -> bool {
    result_is_error
        && match action_record {
            Some(record) => record.effect == ActionEffect::Refused,
            None => pending.predicted_refusal.is_some(),
        }
}

/// Plan and run the post-action capture. The after screenshot is always taken
/// (it is cheap and keeps the visual trajectory continuous); the state walk is
/// skipped when the call was refused before dispatch.
pub(super) fn capture_after(
    source: Option<&Arc<dyn EvidenceSource>>,
    pending: &PendingTurn,
    action_record: Option<&ActionExecutionRecord>,
    result_is_error: bool,
) -> TurnCapture {
    if !pending.capture_visual_state {
        return TurnCapture::privacy_suppressed();
    }
    let plan = match pending.state_budget {
        None => StatePlan::Skip(STATE_SKIPPED_DISABLED),
        Some(_) if refused_before_any_dispatch(pending, action_record, result_is_error) => {
            StatePlan::Skip(STATE_SKIPPED_REFUSED)
        }
        Some(budget) => StatePlan::Capture(budget),
    };
    capture_turn(source, pending.window_id, pending.pid, plan, false)
}

pub(super) fn presses_button(tool_name: &str, args: &Value) -> bool {
    tool_name == "click" && args["button"] != "none"
}

/// Where a click is aimed, in the pixels of the recorded image.
pub(super) fn resolve_click_point(
    source: Option<&Arc<dyn EvidenceSource>>,
    args: &Value,
    element_point: Option<(f64, f64)>,
    window_id: Option<u64>,
    pid: Option<i64>,
) -> Option<(f64, f64)> {
    use crate::tool_args::ArgsExt;
    match (args.opt_f64("x"), args.opt_f64("y"), source) {
        (Some(x), Some(y), Some(source)) => source.pixel_point(args, window_id, pid, x, y),
        (Some(x), Some(y), None) => Some((x, y)),
        _ => element_point,
    }
}

pub(super) fn write_phase_artifacts(
    turn_dir: &Path,
    phase: &str,
    capture: &TurnCapture,
) -> anyhow::Result<()> {
    std::fs::create_dir_all(turn_dir)?;
    if let Some(state) = &capture.state.bytes {
        std::fs::write(turn_dir.join(format!("{phase}_state.json")), state)?;
    }
    if let Some(screenshot) = &capture.screenshot {
        std::fs::write(turn_dir.join(format!("{phase}.png")), screenshot)?;
    }
    Ok(())
}

fn capture_status(captured: bool, expected: bool, classification: Option<&'static str>) -> Value {
    if captured {
        serde_json::json!({ "status": "captured" })
    } else if expected {
        serde_json::json!({
            "status": "unavailable",
            "classification": classification.unwrap_or(CAPTURE_FAILED)
        })
    } else {
        serde_json::json!({
            "status": "not_applicable",
            "classification": "no_target_pid"
        })
    }
}

pub(super) fn state_status(state: &StateCapture, expected: bool) -> Value {
    if state.not_applicable && expected {
        return serde_json::json!({
            "status": "not_applicable",
            "classification": state.classification.unwrap_or("not_applicable"),
        });
    }
    let mut status = capture_status(state.bytes.is_some(), expected, state.classification);
    if let (Some(walk), Some(object)) = (&state.walk, status.as_object_mut()) {
        // A partial tree is still captured evidence; say where it stopped.
        object.extend(walk.clone());
    }
    if !state.retried_after.is_empty() {
        if let Some(object) = status.as_object_mut() {
            // Honest evidence: this state needed more than one walk.
            object.insert(
                "attempts".into(),
                serde_json::json!(state.retried_after.len() + 1),
            );
            object.insert(
                "retried_after".into(),
                serde_json::json!(state.retried_after),
            );
        }
    }
    status
}

/// How a turn's click marker is expected and whether it was captured.
struct ClickEvidence {
    expected: bool,
    captured: bool,
    /// Recorded when no click marker applies to the turn.
    not_applicable_classification: &'static str,
}

fn write_evidence_manifest(
    turn_dir: &Path,
    before: &TurnCapture,
    after: &TurnCapture,
    state_expected: bool,
    click: ClickEvidence,
    supplemental: &DispatchClickCapture,
) -> anyhow::Result<()> {
    let mut manifest = serde_json::json!({
        "schema": "cua-turn-evidence/v1",
        "before": {
            "state": state_status(&before.state, state_expected),
            "screenshot": capture_status(
                before.screenshot.is_some(),
                true,
                before.screenshot_classification,
            ),
        },
        "after": {
            "state": state_status(&after.state, state_expected),
            "screenshot": capture_status(
                after.screenshot.is_some(),
                true,
                after.screenshot_classification,
            ),
        },
        "click": if click.expected {
            capture_status(click.captured, true, None)
        } else {
            serde_json::json!({
                "status": "not_applicable",
                "classification": click.not_applicable_classification,
            })
        },
    });
    match supplemental {
        DispatchClickCapture::Pending => {
            manifest["click"]["source_image"] = serde_json::json!("before.png");
        }
        DispatchClickCapture::Captured { .. } => {
            manifest["click"]["source_image"] = serde_json::json!("click_source.png");
            manifest["click_source"] =
                serde_json::json!({"status": "captured", "source_image": "click_source.png"});
        }
        DispatchClickCapture::Failed(reason) => {
            manifest["click"]["source_image"] = serde_json::json!("click_source.png");
            manifest["click_source"] = capture_status(false, true, Some(*reason));
        }
    }
    write_json_atomic(&turn_dir.join("evidence.json"), &manifest)
}

/// Drop reserved internal keys (any `_`-prefixed key, e.g. the daemon-injected
/// `_session_id`) from a tool-call args object so they never persist into a
/// recorded `action.json`. Returns the value unchanged when it isn't an object
/// or carries no internal keys (cheap clone-free fast path).
pub(super) fn strip_internal_keys(args: &Value) -> std::borrow::Cow<'_, Value> {
    match args.as_object() {
        Some(map) if map.keys().any(|k| k.starts_with('_')) => {
            let cleaned: serde_json::Map<String, Value> = map
                .iter()
                .filter(|(k, _)| !k.starts_with('_'))
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect();
            std::borrow::Cow::Owned(Value::Object(cleaned))
        }
        _ => std::borrow::Cow::Borrowed(args),
    }
}

// Semantic activation has no spatial marker only when the retained execution
// record proves a single accessibility dispatch without escalation or replay.
pub(super) fn semantic_action_without_point(action: &Value) -> bool {
    let args = &action["arguments"];
    let truth = &action["action_truth"];
    action["tool"] == "click"
        && action["result_error"] == false
        && action.get("click_point").is_none()
        && action.get("click_point_image").is_none()
        && args["element_token"]
            .as_str()
            .is_some_and(|token| !token.is_empty())
        && args.get("x").is_none()
        && args.get("y").is_none()
        && args.get("raw").is_none_or(|value| value == false)
        && args.get("button").is_none_or(|value| value == "left")
        && args
            .get("count")
            .is_none_or(|value| value.as_u64() == Some(1))
        && args
            .get("click_count")
            .is_none_or(|value| value.as_u64() == Some(1))
        && ["modifier", "modifiers"].iter().all(|key| {
            args.get(*key)
                .is_none_or(|value| value.as_array().is_some_and(Vec::is_empty))
        })
        && matches!(
            truth["transport"].as_str(),
            Some(
                "macos_ax_action"
                    | "linux_at_spi_action"
                    | "windows_uia_invoke"
                    | "windows_uia_toggle"
                    | "windows_uia_selection"
                    | "windows_uia_expand_collapse"
            )
        )
        && truth["route"] == "accessibility"
        && matches!(truth["effect"].as_str(), Some("confirmed" | "unverifiable"))
        && matches!(
            truth["actual_delivery"].as_str(),
            Some("background" | "foreground")
        )
        && truth["requested_delivery"] == truth["actual_delivery"]
        && truth.get("escalation").is_some_and(Value::is_null)
        && truth["fallbacks"].as_array().is_some_and(Vec::is_empty)
        && truth
            .get("delivered_count")
            .is_some_and(|value| value.is_null() || value.as_u64() == Some(1))
        && truth["attempts"].as_array().is_some_and(|attempts| {
            // Legacy single-dispatch results carry transport/delivery above
            // without a per-attempt journal. Any supplied attempt must match.
            attempts.len() <= 1
                && attempts.iter().all(|attempt| {
                    attempt["transport"] == truth["transport"]
                        && attempt["delivery"] == truth["actual_delivery"]
                })
        })
}

pub(super) fn write_turn(
    pending: PendingTurn,
    mut after: TurnCapture,
    result_text: &str,
    action_record: Option<&ActionExecutionRecord>,
    result_is_error: bool,
) -> anyhow::Result<()> {
    let PendingTurn {
        generation: _,
        turn_dir,
        tool_name,
        args,
        start_ms,
        session_start_ms,
        window_id: _,
        pid,
        click_point,
        capture_visual_state,
        state_budget: _,
        predicted_refusal,
        mut before,
        dispatch_click,
        redactions,
    } = pending;
    if let Some(state) = after.state.bytes.as_mut() {
        redactions.scrub_bytes(state);
    }
    let supplemental = dispatch_click
        .map(|scope| std::mem::take(&mut *scope.capture.lock().unwrap()))
        .unwrap_or_default();
    let (click_source, click_point) = match &supplemental {
        DispatchClickCapture::Pending => (None, click_point),
        DispatchClickCapture::Captured { png, x, y } => (Some(png.as_slice()), Some((*x, *y))),
        DispatchClickCapture::Failed(_) => (None, None),
    };
    let capture_attempted = !matches!(supplemental, DispatchClickCapture::Pending);
    let marker_source = click_source.or(before.screenshot.as_deref());
    // Offscreen accessibility bounds can be sentinel coordinates. Only a
    // point inside a readable pre-action image can ground a spatial marker.
    let click_point = click_point.filter(|&(x, y)| {
        marker_source.is_none_or(|png| {
            image_utils::png_dimensions(png).is_err() || point_in_image(png, x, y)
        })
    });
    std::fs::create_dir_all(&turn_dir)?;
    let now = now_ms();
    let click_family = presses_button(&tool_name, &args);
    let action_refused = action_record.is_some_and(|record| record.effect == ActionEffect::Refused);
    let refused_before_target_resolution = click_family
        && result_is_error
        && click_point.is_none()
        && (action_record.is_none() || action_refused);
    // A target may resolve successfully and still be refused before input
    // dispatch (for example, a minimized Windows element). Retaining the
    // resolved point in action.json is useful diagnostic context, but a
    // crosshair would falsely imply that a click was delivered.
    let refused_before_dispatch = click_family && result_is_error && action_refused;
    // The before-state walk was skipped on a predicted refusal. If the tool
    // did not in fact refuse, say so instead of claiming a refusal.
    if predicted_refusal.is_some()
        && before.state.classification == Some(STATE_SKIPPED_REFUSED)
        && !(result_is_error && (action_refused || action_record.is_none()))
    {
        before.state = StateCapture::unavailable(STATE_SKIPPED_PREDICTION_MISSED);
    }
    let mut payload = serde_json::json!({
        "tool": tool_name,
        "arguments": args,
        "result_summary": result_text,
        "result_error": result_is_error,
        "timestamp": iso8601_utc_from_unix_ms(now),
        "t_ms_from_session_start": now.saturating_sub(session_start_ms),
        "t_start_ms_from_session_start": start_ms.saturating_sub(session_start_ms),
    });
    if let Some((cx, cy)) = click_point {
        payload["click_point"] = serde_json::json!({"x": cx, "y": cy});
    }
    if capture_attempted {
        payload["click_point_image"] = serde_json::json!("click_source.png");
    }
    if let Some(action_record) = action_record {
        payload["action_truth"] = action_record.debug_json();
    }
    // The result summary and action truth can echo typed text back, so the
    // whole file is scrubbed. `redacted` marks a turn whose arguments lost a value.
    let arguments_redacted = redactions.scrub_json(&mut payload["arguments"]);
    redactions.scrub_json(&mut payload);
    if arguments_redacted {
        payload["redacted"] = Value::Bool(true);
    }
    let semantic_without_point = !matches!(supplemental, DispatchClickCapture::Failed(_))
        && semantic_action_without_point(&payload);
    let click_expected = click_family
        && !refused_before_target_resolution
        && !refused_before_dispatch
        && !semantic_without_point;
    write_json_atomic(&turn_dir.join("action.json"), &payload)?;
    write_phase_artifacts(&turn_dir, "after", &after)?;
    if let Some(source) = click_source {
        std::fs::write(turn_dir.join("click_source.png"), source)?;
    }

    // Preserve the original post-action names for existing trajectory readers.
    if let Some(state) = &after.state.bytes {
        std::fs::write(turn_dir.join("app_state.json"), state)?;
    }
    if let Some(screenshot) = &after.screenshot {
        std::fs::write(turn_dir.join("screenshot.png"), screenshot)?;
    }

    // A click marker describes where the action was aimed, so ground it on
    // the pre-action image. This also keeps modal-dismiss evidence available
    // after the modal HWND has closed.
    let mut click_captured = false;
    if click_expected {
        if let (Some((cx, cy)), Some(screenshot)) = (click_point, marker_source) {
            let marked = match before.frame.take().filter(|_| click_source.is_none()) {
                Some(frame) => image_utils::crosshair_png(frame, cx, cy),
                None => image_utils::crosshair_png_bytes(screenshot, cx, cy),
            };
            if let Ok(click_png) = marked {
                std::fs::write(turn_dir.join("click.png"), click_png)?;
                click_captured = true;
            }
        }
    }
    write_evidence_manifest(
        &turn_dir,
        &before,
        &after,
        pid.is_some() && capture_visual_state,
        ClickEvidence {
            expected: click_expected,
            captured: click_captured,
            not_applicable_classification: if refused_before_target_resolution {
                "action_refused_before_target_resolution"
            } else if refused_before_dispatch {
                "action_refused_before_dispatch"
            } else if semantic_without_point {
                "semantic_action_without_point"
            } else {
                "not_a_click_action"
            },
        },
        &supplemental,
    )?;

    Ok(())
}
