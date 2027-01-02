// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a call is told when the read behind its element token, bare row number
//! or window pixels is not one it can act on.

use crate::element_token::{
    current_snapshots_json, current_snapshots_phrase, format_snapshot_id, token_for,
    CurrentSnapshot, SESSION_SCOPED_SNAPSHOTS, STALE_TOKEN_ERROR,
};
use crate::protocol::ToolResult;
use serde_json::{json, Value};

/// A call named a read, or pixels of one, that it can't act on. Only the store
/// makes one, so what it says is always what the store saw.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
#[error("{message}")]
pub struct ObservationRefusal {
    message: String,
    structured: Value,
}

impl ObservationRefusal {
    /// The published code.
    pub fn code(&self) -> &str {
        let code = self.structured["code"].as_str();
        code.or_else(|| self.structured["refusal"]["code"].as_str())
            .unwrap_or_default()
    }

    /// A capture that can't admit the action that names it.
    pub(crate) fn capture(code: &str, message: String, hint: Option<&str>) -> Self {
        let mut refusal = Self::token(code, message);
        refusal.structured["code"] = json!(code);
        refusal.structured["effect"] = json!("refused");
        if let Some(hint) = hint {
            refusal.structured["hint"] = json!(hint);
        }
        refusal
    }

    pub(crate) fn because(mut self, reason: &str) -> Self {
        self.structured["reason"] = json!(reason);
        self
    }

    fn token(code: &str, message: String) -> Self {
        let structured =
            json!({"status": "refused", "refusal": {"code": code, "message": message}});
        Self {
            message,
            structured,
        }
    }
}

impl From<ObservationRefusal> for ToolResult {
    fn from(refusal: ObservationRefusal) -> Self {
        ToolResult::error(refusal.message).with_structured(refusal.structured)
    }
}

/// A read whose rows are current, as a refusal names it.
#[derive(Clone, Copy, Debug)]
pub(super) struct Current {
    pub id: u32,
    pub window_id: u64,
}

/// Why a pixel action found no screenshot frame for its window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum MissingFrame {
    /// This pid has no snapshot of the window at all in this runtime.
    WindowNeverRead,
    /// The window's current snapshot carries no screenshot frame: no
    /// screenshot was captured for it, or its size could not be matched to a
    /// prior frame on an omitted-screenshot read.
    NoScreenshot,
    /// The window's latest read omitted a screenshot and the window changed
    /// size, or moved to a display of another scale, since the last image.
    WindowResized,
    /// The latest requested screenshot failed or could not be validated.
    CaptureFailed { code: String, timed_out: bool },
    /// The current screenshot frame belongs to another session.
    OtherSession,
    /// No window was named and the process's snapshots disagree.
    Ambiguous,
}

impl MissingFrame {
    fn as_str(&self) -> &'static str {
        match self {
            Self::WindowNeverRead => "window_never_read",
            Self::NoScreenshot => "no_screenshot",
            Self::WindowResized => "window_resized",
            Self::CaptureFailed { .. } => "capture_failed",
            Self::OtherSession => "other_session",
            Self::Ambiguous => "ambiguous_window",
        }
    }
}

pub(super) fn screenshot_context(
    pid: i32,
    window_id: Option<u64>,
    why: &MissingFrame,
) -> ObservationRefusal {
    let read = window_id.map_or_else(
        || "get_window_state(pid, window_id)".to_owned(),
        |window_id| format!("get_window_state(pid:{pid}, window_id:{window_id})"),
    );
    let window = window_id.map_or_else(|| "this window".to_owned(), |id| format!("window {id}"));
    let message = match why {
        MissingFrame::WindowNeverRead => format!(
            "No screenshot of {window} in this session: it has not been read yet. Call {read} \
             and take x,y from that window's own screenshot; pixels read off another window's \
             screenshot do not apply to it. {SESSION_SCOPED_SNAPSHOTS}"
        ),
        MissingFrame::NoScreenshot => format!(
            "No screenshot frame for {window}: its latest read did not include a screenshot \
             and no verified prior screenshot frame is available. Call {read} with the default \
             screenshot and take x,y from that image."
        ),
        MissingFrame::WindowResized => format!(
            "No screenshot frame for {window}: its latest read omitted a screenshot and the \
             window changed size or display scale since the last capture. Call {read} with the default screenshot \
             and take x,y from that image."
        ),
        MissingFrame::CaptureFailed { code, timed_out } => {
            if *timed_out {
                format!(
                    "No screenshot frame for {window}: the latest screenshot capture timed out \
                     ({code}). Call {read} with the default screenshot (or a larger \
                     capture_timeout_ms) until screenshot_frame_valid is true, then take x,y \
                     from that image."
                )
            } else {
                format!(
                    "No screenshot frame for {window}: the latest screenshot capture failed \
                     ({code}). Call {read} with the default screenshot until \
                     screenshot_frame_valid is true, then take x,y from that image."
                )
            }
        }
        MissingFrame::OtherSession => format!(
            "The current screenshot of {window} belongs to another session. Call {read} on \
             this connection before using pixels. {SESSION_SCOPED_SNAPSHOTS}"
        ),
        MissingFrame::Ambiguous => format!(
            "Pass window_id: this process has several windows without one shared screenshot \
             frame. Then call {read} if that window has no screenshot yet."
        ),
    };
    let mut structured = json!({
        "code": "screenshot_context_missing",
        "effect": "refused",
        "reason": why.as_str(),
        "pid": pid,
        "window_id": window_id,
    });
    if let MissingFrame::CaptureFailed { code, timed_out } = why {
        structured["capture_error_code"] = json!(code);
        structured["capture_timed_out"] = json!(timed_out);
    }
    if matches!(
        why,
        MissingFrame::WindowNeverRead | MissingFrame::OtherSession
    ) {
        structured["hint"] = json!(SESSION_SCOPED_SNAPSHOTS);
    }
    ObservationRefusal {
        message,
        structured,
    }
}

pub(super) fn stale_token(pid: i32, current: &[CurrentSnapshot]) -> ObservationRefusal {
    let message = if current.is_empty() {
        format!(
            "{STALE_TOKEN_ERROR}; pid {pid} has no current snapshot in this session. \
             {SESSION_SCOPED_SNAPSHOTS}"
        )
    } else {
        format!(
            "{STALE_TOKEN_ERROR}; {}",
            current_snapshots_phrase(pid, current)
        )
    };
    let mut refusal = ObservationRefusal::token("stale_element_token", message);
    refusal.structured["current_snapshots"] = current_snapshots_json(current);
    refusal
}

/// Why a bare row number did not resolve to exactly one read.
#[derive(Clone, Copy)]
pub(super) enum RowMiss {
    /// No snapshot of the window (and no single snapshot of the process).
    NoSnapshot,
    /// This caller has read the window again since, so the row no longer names
    /// the read it was printed in.
    Reread(Current),
    /// This caller has not read the window in this session, so no read of
    /// theirs is behind the row.
    NotRead(Current),
    /// Several windows, none named.
    Ambiguous,
}

/// The refusal for a bare row number that cannot name exactly one read.
pub(super) fn bare_row(
    pid: i32,
    row: usize,
    current: &[Current],
    miss: RowMiss,
) -> ObservationRefusal {
    let (reason, read, message) = match miss {
        RowMiss::Reread(read) => {
            let token = token_for(read.id, row);
            let window = read.window_id;
            (
                "stale_bare_row",
                Some(read),
                format!(
                    "element_token \"{row}\" is a bare row number, and it no longer names the \
                     read it was printed in: window {window} has been read again since, and \
                     rows belong to the read that printed them. Acting on it would mean acting \
                     on whatever element now sits at row [{row}], which may not be the element \
                     you selected. Pass the full token from the read you mean (\"{token}\" is \
                     row [{row}] of the current snapshot), or re-read and use a row the new \
                     tree prints."
                ),
            )
        }
        RowMiss::NotRead(read) => (
            "unattributed_bare_row",
            Some(read),
            format!(
                "element_token \"{row}\" is a bare row number, and this session has not read \
                 window {}: a row number names a row of a read you made, and there is none \
                 behind it. Pass the full token from the read you mean (\"{}\" is row [{row}] of \
                 the current snapshot), or call get_window_state and use a row it prints.",
                read.window_id,
                token_for(read.id, row)
            ),
        ),
        RowMiss::Ambiguous => (
            "ambiguous_window",
            None,
            format!(
                "element_token \"{row}\" is a row number, not a token. Pass the full token, \
                 <snapshot_id>:{row}: {}; or add window_id.",
                current
                    .iter()
                    .map(|read| format!(
                        "\"{}\" (window {})",
                        token_for(read.id, row),
                        read.window_id
                    ))
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        ),
        RowMiss::NoSnapshot => (
            "no_current_snapshot",
            None,
            format!(
                "element_token \"{row}\" is a row number, and pid {pid} has no current \
                 snapshot in this session. Call get_window_state, then pass \
                 \"<snapshot_id>:{row}\". {SESSION_SCOPED_SNAPSHOTS}"
            ),
        ),
    };
    let mut structured = json!({
        "status": "refused",
        "refusal": { "code": "invalid_element_token", "message": message },
        "code": "invalid_element_token",
        "reason": reason,
        "pid": pid,
        "window_id": read.map(|read| read.window_id),
    });
    if let Some(read) = read {
        structured["current_snapshot"] = format_snapshot_id(read.id).into();
    }
    ObservationRefusal {
        message,
        structured,
    }
}

/// An `element_token` that is neither `<snapshot_id>:<row>` nor a row number.
pub(super) fn malformed_token(value: &Value, current: &[Current]) -> ObservationRefusal {
    let example = current
        .last()
        .map_or_else(|| "s0000002a:11".to_owned(), |read| token_for(read.id, 11));
    let snapshot_id = example.split(':').next().unwrap_or_default();
    let kind = match value {
        Value::String(token) => {
            return ObservationRefusal::token(
                "invalid_element_token",
                format!(
                    "element_token \"{token}\" has invalid format: use <snapshot_id>:<row>, e.g. \
                     \"{example}\" for row [11] of the read whose snapshot_id is {snapshot_id}."
                ),
            );
        }
        Value::Bool(_) => "a boolean",
        Value::Number(_) => "a number",
        Value::Array(_) => "an array",
        _ => "an object",
    };
    ObservationRefusal::token(
        "invalid_element_token",
        format!(
            "element_token must be a string, not {kind} ({value}): pass it exactly as \
             get_window_state returned it, e.g. \"{example}\" for row [11] of the read whose \
             snapshot_id is {snapshot_id}."
        ),
    )
}

pub(super) fn row_out_of_range(id: u32, row: usize, len: usize) -> ObservationRefusal {
    let snapshot_id = format_snapshot_id(id);
    let rows = match len {
        0 => "no rows".to_owned(),
        n => format!("rows [0] to [{}] only", n - 1),
    };
    ObservationRefusal::token(
        "invalid_element_token",
        format!(
            "element_token {snapshot_id}:{row} is out of range: snapshot {snapshot_id} has \
             {rows} ({len} element(s)). Row numbers belong to one read: a read with a smaller \
             max_elements, max_depth or another query can stop before row [{row}]. Use a row \
             printed in {snapshot_id}, or re-read with a larger max_elements (or a query that \
             matches the target) and use that read's rows."
        ),
    )
}

pub(super) fn other_window(token: &str, owner: u64, window_id: u64) -> ObservationRefusal {
    ObservationRefusal::token(
        "conflicting_element_target",
        format!(
            "element_token {token} was read from window_id {owner} but this call names \
             window_id {window_id}, which is not that window or a dialog it owns. Retry \
             with window_id {owner} (or omit window_id), or call get_window_state with \
             window_id {window_id} and use the element_token it returns."
        ),
    )
}
