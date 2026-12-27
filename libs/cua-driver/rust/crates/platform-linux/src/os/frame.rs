// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Move and size a window through the X11 window manager.

use super::observe::Window;
use crate::{wayland, x11};
use cua_driver_core::{
    desktop_state::{desktop, foreground::operation_deadline},
    os_backend::{whole_pixels, FrameFault, FrameReadback, Rect, Verified},
};
use std::time::Duration;

/// How long the window manager may take to apply the frame, and the gap
/// between two reads while no event reports a move.
const SETTLE: Duration = Duration::from_millis(320);
const READ_GAP: Duration = Duration::from_millis(40);

pub(crate) fn set(window: &Window, to: Rect) -> Result<FrameReadback, FrameFault> {
    if wayland::is_wayland() {
        return Err(FrameFault::Unsupported);
    }
    let to = whole_pixels(to)?;
    let target = window.target();
    let (pid, id) = (target.pid.0, target.window.0);
    let read = || {
        let mut windows = x11::list_windows(Some(pid)).into_iter();
        let seen = windows.find(|window| window.xid == id)?;
        Some([
            f64::from(seen.x),
            f64::from(seen.y),
            f64::from(seen.width),
            f64::from(seen.height),
        ])
    };
    let before = read();
    let lost = x11::request_window_frame(id, pid, to)
        .map_err(|error| FrameFault::Failed(error.to_string()))?;
    let requested = to.map(f64::from);
    let mut after = None;
    desktop().await_fact(operation_deadline(SETTLE), READ_GAP, READ_GAP, || {
        after = read().or(after);
        (after == Some(requested)).then_some(())
    });
    Ok(FrameReadback {
        requested,
        before,
        after,
        tolerance: 0.0,
        errors: lost.into_iter().collect(),
    })
}
