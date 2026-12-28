// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Desktop image to native coordinates, stored in the owning snapshot ring.
use crate::{
    command::{Call, Pixels},
    element_token::SESSION_SCOPED_SNAPSHOTS,
    observations::ObservationRefusal,
    os_backend::Refusal,
};
use serde_json::{json, Value};
fn positive_f64(value: Option<&Value>) -> Option<f64> {
    value
        .and_then(Value::as_f64)
        .filter(|&v| v.is_finite() && v > 0.0)
}

fn is_desktop_args(args: &Value) -> bool {
    args.get("scope").and_then(Value::as_str) == Some("desktop")
        || args.get("coordinate_frame").and_then(Value::as_str) == Some("desktop")
}

fn has_capture_id(args: &Value) -> bool {
    args.get("capture_id").is_some_and(|v| !v.is_null())
}

fn has_desktop_coords(args: &Value) -> bool {
    X_KEYS
        .iter()
        .chain(Y_KEYS.iter())
        .any(|key| args.get(*key).is_some_and(Value::is_number))
}

pub(crate) fn factor(structured: Option<&Value>) -> Option<(f64, f64)> {
    structured.and_then(|s| {
        let delivered_w = positive_f64(s.get("screenshot_width"))?;
        let delivered_h = positive_f64(s.get("screenshot_height"))?;
        let original_w = s.get("screenshot_original_width").filter(|v| !v.is_null());
        let original_h = s.get("screenshot_original_height").filter(|v| !v.is_null());
        match (original_w, original_h) {
            (None, None) => Some((1.0, 1.0)),
            (Some(original_w), Some(original_h)) => {
                let fx = positive_f64(Some(original_w))? / delivered_w;
                let fy = positive_f64(Some(original_h))? / delivered_h;
                (fx.is_finite() && fy.is_finite()).then_some((fx, fy))
            }
            // Only one original axis present: do not silently treat as uncapped.
            _ => None,
        }
    })
}

const X_KEYS: [&str; 3] = ["x", "from_x", "to_x"];
const Y_KEYS: [&str; 3] = ["y", "from_y", "to_y"];
/// Which desktop screenshot a desktop-scoped call's coordinates were read
/// from, as seen when dispatch scaled them.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum DesktopRead {
    Mapped,
    SessionMissing,
    NeverRead,
}

impl DesktopRead {
    fn as_str(self) -> &'static str {
        match self {
            Self::Mapped => "mapped",
            Self::SessionMissing => "session_missing",
            Self::NeverRead => "desktop_never_read",
        }
    }
}
pub(crate) fn map_desktop_args(args: &mut Value, scale: Option<(f64, f64)>) -> Option<DesktopRead> {
    if !is_desktop_args(args) || has_capture_id(args) || !has_desktop_coords(args) {
        return None;
    }
    let Some((fx, fy)) = scale else {
        return Some(DesktopRead::NeverRead);
    };
    if (fx, fy) != (1.0, 1.0) {
        for (keys, factor) in [(X_KEYS, fx), (Y_KEYS, fy)] {
            for coord_key in keys {
                if let Some(value) = args.get(coord_key).and_then(Value::as_f64) {
                    args[coord_key] = json!(value * factor);
                }
            }
        }
    }
    Some(DesktopRead::Mapped)
}
pub fn require_desktop_state(tool: &'static str, call: &Call) -> Result<(), Refusal> {
    if !call.desktop_frame || call.capture_id.is_some() || call.pixels == Pixels::Native {
        return Ok(());
    }
    let read = call.desktop_read.unwrap_or(if call.session().is_some() {
        DesktopRead::NeverRead
    } else {
        DesktopRead::SessionMissing
    });
    match read {
        DesktopRead::Mapped => Ok(()),
        missing => {
            let why = match missing {
                DesktopRead::SessionMissing => "the call names no session",
                _ => "this session has read no desktop screenshot",
            };
            let message = format!(
                "{tool}: desktop coordinates are pixels of a desktop screenshot, and {why}. Call \
                 get_desktop_state and take x,y from its image. {SESSION_SCOPED_SNAPSHOTS}"
            );
            let hint = Some(SESSION_SCOPED_SNAPSHOTS);
            let code = "screenshot_context_missing";
            let refusal = ObservationRefusal::capture(code, message, hint);
            Err(refusal.because(missing.as_str()).into())
        }
    }
}
