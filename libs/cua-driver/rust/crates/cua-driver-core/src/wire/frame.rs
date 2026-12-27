// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Why `set_window_frame` wrote nothing.

use super::window_fault;
use crate::os_backend::{FrameFault, FramePart};
use serde_json::{json, Value};

/// `pid` and `window` are what the call named.
pub(crate) fn frame_fault(target: (u32, Option<u64>), fault: &FrameFault) -> (String, Value) {
    let (pid, window) = target;
    let id = window.unwrap_or_default();
    let (code, why) = match fault {
        FrameFault::Window(fault) => {
            let (message, facts) = window_fault(target, fault);
            return (format!("set_window_frame: {message}"), facts);
        }
        FrameFault::Unsupported => (
            "window_frame_unsupported",
            "this Wayland compositor exposes no protocol that permits a client to set another \
             top-level window's geometry"
                .into(),
        ),
        FrameFault::OutOfRange(name) => (
            "window_frame_out_of_range",
            format!("{name} is out of range for a window coordinate"),
        ),
        FrameFault::OwnWindow => (
            "own_window",
            format!("window_id {id} is in the driver's own process and can't be moved by it"),
        ),
        FrameFault::Minimized => (
            "window_minimized",
            format!(
                "window_id {id} is minimized; restore it with bring_to_front before setting its \
                 frame"
            ),
        ),
        FrameFault::Maximized => (
            "window_maximized",
            format!("window_id {id} is maximized; restore it before setting its frame"),
        ),
        FrameFault::Fixed(part) => {
            let part = match part {
                FramePart::Position => "position",
                FramePart::Size => "size",
            };
            (
                "window_frame_fixed",
                format!("window_id {id} does not let its {part} be set"),
            )
        }
        FrameFault::Failed(why) => ("window_frame_failed", why.clone()),
    };
    let facts = json!({"code": code, "pid": pid, "window_id": window});
    (format!("set_window_frame: {why}"), facts)
}
