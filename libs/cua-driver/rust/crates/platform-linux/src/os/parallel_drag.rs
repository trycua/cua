// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Drags that run at the same time, each with a pointer of its own.

use super::{
    budget::foreground_budget,
    element::{parse_mouse_button, window_local_to_screen},
    refuse::worked,
};
use crate::{
    input::{
        action::spawn_blocking_bounded, focus_guard::guarded, sample_function,
        send_parallel_virtual_pointer_drags, Request, VirtualPointerDrag,
    },
    registry::ToolState,
    wayland::{
        inject_parallel_drags, inject_target_for_window, is_inject_mode, is_wayland, InjectDrag,
    },
};
use anyhow::{Context, Result};
use cua_driver_core::{
    action_record::ActionTransport,
    os_backend::{DragShape, ParallelDrag, PointerDrag, Refusal},
};
use cursor_overlay::{OverlayCommand, OVERLAY};
use std::{sync::Arc, time::Duration};

fn local_path(shape: DragShape) -> Result<Vec<(f64, f64)>> {
    match shape {
        DragShape::Points(points) => Ok(points),
        DragShape::Function {
            expression,
            from,
            to,
            samples,
        } => sample_function(&expression, from, to, samples),
    }
}

/// One move for every three pixels.
fn default_steps(path: &[(i32, i32)]) -> usize {
    let length = |pair: &[(i32, i32)]| {
        let across = f64::from(pair[1].0) - f64::from(pair[0].0);
        across.hypot(f64::from(pair[1].1) - f64::from(pair[0].1))
    };
    let length: f64 = path.windows(2).map(length).sum();
    ((length / 3.0).round() as usize).clamp(24, 300)
}

/// Through the nested compositor's socket.
fn injected(req: Request<'_>, drags: Vec<PointerDrag>) -> Result<()> {
    let windows = crate::atspi::list_windows(None);
    let drags = drags.into_iter().enumerate().map(|(idx, drag)| {
        Ok(InjectDrag {
            app_id: inject_target_for_window(drag.window, &windows)?,
            idx,
            x_button: parse_mouse_button(&drag.button),
            path: local_path(drag.path)?,
            duration_ms: drag.duration_ms,
            steps: drag.steps.unwrap_or(60),
        })
    });
    let drags = drags.collect::<Result<Vec<_>>>()?;
    inject_parallel_drags(req, &drags)
}

/// The session that makes the drag, and the drag on the screen.
fn on_screen(drag: PointerDrag) -> Result<(String, VirtualPointerDrag)> {
    let session = drag.session.context("each drag item requires session.")?;
    let (left, top) = window_local_to_screen(drag.window, 0.0, 0.0)?;
    let path: Vec<_> = local_path(drag.path)?
        .into_iter()
        .map(|(x, y)| ((left + x).round() as i32, (top + y).round() as i32))
        .collect();
    let gesture = VirtualPointerDrag {
        target_window: drag.window,
        button: parse_mouse_button(&drag.button),
        steps: drag.steps.unwrap_or_else(|| default_steps(&path)),
        path,
        duration_ms: drag.duration_ms,
    };
    Ok((session, gesture))
}

fn with_own_pointers(req: Request<'_>, state: &ToolState, drags: Vec<PointerDrag>) -> Result<()> {
    // Resolve the entire batch before showing or pressing any cursor.
    let drags = drags.into_iter().map(on_screen);
    let drags = drags.collect::<Result<Vec<_>>>()?;
    let float = |(x, y): (i32, i32)| (f64::from(x), f64::from(y));
    for (session, drag) in &drags {
        let (x, y) = float(drag.path[0]);
        OVERLAY.send(session, OverlayCommand::PinAbove(drag.target_window));
        state.cursor_registry.follow(session, x, y);
        OVERLAY.send(session, OverlayCommand::SetPressed(true));
    }
    let sent = guarded(req, None, || {
        send_parallel_virtual_pointer_drags(req, &drags)
    });
    for (session, drag) in &drags {
        OVERLAY.send(session, OverlayCommand::SetPressed(false));
        if let (Ok(_), Some(&end)) = (&sent, drag.path.last()) {
            let (x, y) = float(end);
            state.cursor_registry.follow(session, x, y);
            state.cursor_registry.click(session, x, y);
        }
    }
    sent.map(drop)
}

pub(super) async fn drag_all(
    state: Arc<ToolState>,
    ParallelDrag { drags }: ParallelDrag,
) -> Result<ActionTransport, Refusal> {
    let inject = is_inject_mode();
    if !inject && is_wayland() {
        return Err(Refusal::failed(
            "parallel_mouse_drag requires the cua-compositor inject socket on Wayland \
             (set CUA_INJECT_SOCKET to the cua-compositor control socket), \
             or run the target under X11.",
        ));
    }
    // X11 derives the default step count from translated screen positions.
    // Allow the largest valid path when it has not been translated yet.
    let budget = |drag: &PointerDrag| {
        foreground_budget(drag.steps.unwrap_or(300)) + Duration::from_millis(drag.duration_ms)
    };
    let budget = drags.iter().map(budget).max().unwrap_or_default();
    let sent = spawn_blocking_bounded("parallel_mouse_drag", budget, move |req| {
        if inject {
            injected(req, drags)
        } else {
            with_own_pointers(req, &state, drags)
        }
    });
    worked(sent.await)?;
    Ok(if inject {
        ActionTransport::LinuxCuaCompositorInject
    } else {
        ActionTransport::LinuxX11MpxUinput
    })
}

#[cfg(test)]
#[test]
fn a_function_is_a_path_and_a_short_path_still_moves_smoothly() {
    let line = DragShape::Function {
        expression: "x+1".into(),
        from: 0.0,
        to: 2.0,
        samples: 2,
    };
    assert_eq!(local_path(line).unwrap(), [(0.0, 1.0), (2.0, 3.0)]);
    assert_eq!(default_steps(&[(0, 0), (3, 4)]), 24);
    assert_eq!(default_steps(&[(0, 0), (150, 0), (150, 150)]), 100);
    assert_eq!(default_steps(&[(0, 0), (9_000, 0)]), 300);
}
