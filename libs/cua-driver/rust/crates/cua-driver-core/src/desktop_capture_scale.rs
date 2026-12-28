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
    let has_scalar = X_KEYS
        .iter()
        .chain(Y_KEYS.iter())
        .any(|key| args.get(*key).is_some_and(Value::is_number));
    let has_path = args
        .get("path")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            items.iter().any(|item| {
                item.as_array()
                    .filter(|pair| pair.len() == 2)
                    .is_some_and(|pair| pair[0].is_number() && pair[1].is_number())
            })
        });
    has_scalar || has_path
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
        if let Some(path) = args.get_mut("path").and_then(Value::as_array_mut) {
            for point in path.iter_mut() {
                let Some(pair) = point.as_array().filter(|pair| pair.len() == 2) else {
                    continue;
                };
                if let (Some(x), Some(y)) = (pair[0].as_f64(), pair[1].as_f64()) {
                    *point = json!([x * fx, y * fy]);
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn desktop_drag_maps_each_waypoint_once_and_skips_capture_bound_pixels() {
        let mut drag = json!({"scope":"desktop", "path":[[10,20],[15,25],[30,40]]});
        let mut bound = drag.clone();
        bound["capture_id"] = json!("capture");
        let scale = Some((2.0, 2.0));
        assert_eq!(map_desktop_args(&mut bound, scale), None);
        assert_eq!(bound["path"], drag["path"]);
        assert_eq!(
            map_desktop_args(&mut drag, None),
            Some(DesktopRead::NeverRead)
        );
        assert_eq!(
            map_desktop_args(&mut drag, scale),
            Some(DesktopRead::Mapped)
        );
        assert_eq!(
            drag["path"],
            json!([[20.0, 40.0], [30.0, 50.0], [60.0, 80.0]])
        );
    }
}
