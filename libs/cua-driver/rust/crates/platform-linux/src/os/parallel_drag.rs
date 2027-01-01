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
        action::spawn_blocking_bounded, focus_guard::guarded, sample_function, send_parallel_drags,
        Request, VirtualPointerDrag,
    },
    registry::State,
    wayland::{
        inject_parallel_drags, inject_target_for_window, is_inject_mode, is_wayland, InjectDrag,
    },
};
use anyhow::{Context, Result};
use cua_driver_core::{
    action_record::ActionTransport,
    os::{DragShape, ParallelDrag, PointerDrag, Refusal},
    session::is_session_ended,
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
type ScreenDrag = (String, VirtualPointerDrag);

fn on_screen(drag: PointerDrag) -> Result<ScreenDrag> {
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

// A fresh item has no session of its own. Its label is visible only while the caller lives.
fn cursor_key<'a>(caller: Option<&str>, id: &'a str) -> Option<&'a str> {
    match caller {
        None => Some(id),
        Some(caller) if is_session_ended(caller) => None,
        Some(_) if !is_session_ended(id) => Some(id),
        Some(caller) if caller.starts_with("__cua_runtime_") => {
            let label = id.strip_prefix(&caller[..=caller.find(':')?])?;
            (!label.is_empty() && !label.starts_with("__cua_runtime_")).then_some(label)
        }
        _ => None,
    }
}

fn x11(req: Request<'_>, state: &State, caller: Option<&str>, drags: &[ScreenDrag]) -> Result<()> {
    let cursors: Vec<_> = drags
        .iter()
        .filter_map(|(id, drag)| Some((id.as_str(), cursor_key(caller, id)?, drag)))
        .collect();
    let float = |(x, y): (i32, i32)| (f64::from(x), f64::from(y));
    for &(_, session, drag) in &cursors {
        let (x, y) = float(drag.path[0]);
        OVERLAY.send(session, OverlayCommand::PinAbove(drag.target_window));
        state.cursor_registry.follow(session, x, y);
        OVERLAY.send(session, OverlayCommand::SetPressed(true));
    }
    let key = |id: &str| cursors.iter().find_map(|&(d, k, _)| (d == id).then_some(k));
    let sent = guarded(req, None, || send_parallel_drags(req, drags, key));
    for &(_, session, drag) in &cursors {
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
    state: Arc<State>,
    batch: ParallelDrag,
) -> Result<ActionTransport, Refusal> {
    let drags = batch.drags;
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
            // Resolve the entire batch before showing or pressing any cursor.
            let drags = drags.into_iter().map(on_screen);
            let drags = drags.collect::<Result<Vec<_>>>()?;
            x11(req, &state, batch.caller_session.as_deref(), &drags)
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

#[cfg(test)]
#[tokio::test]
async fn parallel_drag_cursor_events_follow_the_live_caller() {
    use cua_driver_core::{cursor_hook::set_cursor_hook_fn, wire::Wire};
    use serde_json::json;

    // The process-wide hook is installed once. Isolate it and refuse delivery without X11.
    const CHILD: &str = "CUA_TEST_PARALLEL_DRAG_CURSORS";
    if std::env::var_os(CHILD).is_none() {
        let home = tempfile::tempdir().unwrap();
        let test = "os::parallel_drag::parallel_drag_cursor_events_follow_the_live_caller";
        let mut child = crate::test_env::child(test, home.path());
        return crate::test_env::assert_passes(child.env(CHILD, "1"));
    }
    let (events, seen) = std::sync::mpsc::channel();
    assert!(set_cursor_hook_fn(move |event| events.send(event).unwrap()));
    let mut wire = Wire::new();
    wire.register_session_tools();
    let caller = wire.runtime_session_key("caller:tab");
    let drag = |label: &str| {
        (
            wire.runtime_session_key(label),
            VirtualPointerDrag {
                target_window: 1,
                button: 1,
                path: vec![(10, 20), (30, 40)],
                duration_ms: 0,
                steps: 1,
            },
        )
    };
    let drags = [drag("left"), drag("right")];
    let run = |items: &[ScreenDrag]| {
        let state = State::new();
        let error = x11(Request::default(), &state, Some(&caller), items).unwrap_err();
        assert_eq!(error.to_string(), "XOpenDisplay returned null");
        let ids: Vec<_> = seen
            .try_iter()
            .map(|event| {
                assert_eq!((event.x, event.y, event.pressed), (10.0, 20.0, false));
                assert_eq!(
                    state.cursor_registry.position(&event.cursor_id),
                    Some((10.0, 20.0))
                );
                event.cursor_id
            })
            .collect();
        assert_eq!(state.cursor_registry.sessions().len(), ids.len());
        ids
    };
    for (prestarted, label) in ["caller:tab", "left", "right"].into_iter().enumerate() {
        let result = wire
            .invoke("start_session", json!({"session": label}))
            .await;
        assert_ne!(result.is_error, Some(true), "{result:?}");
        let expected = [
            if prestarted > 0 { &drags[0].0 } else { "left" },
            if prestarted > 1 { &drags[1].0 } else { "right" },
        ];
        assert_eq!(run(&drags), expected, "{prestarted} prestarted items");
    }
    let forged = drag("__cua_runtime_other:right");
    assert!(forged.0.starts_with(&wire.runtime_session_key("")));
    assert_eq!(cursor_key(Some(&caller), &forged.0), None);
    assert!(run(&[forged]).is_empty());
    assert_eq!(
        cursor_key(Some(&caller), &wire.runtime_session_key("")),
        None
    );
    assert_eq!(wire.revoke_session("caller:tab"), Ok(1));
    assert!(run(&drags).is_empty());
    assert!(run(&[drag("fresh")]).is_empty());
    assert_eq!(cursor_key(None, "legacy"), Some("legacy"));
}
