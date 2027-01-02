// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The drawn cursor of a session, moved to where its input goes.

use super::element::{element_screen_center, window_center, window_local_to_screen};
use crate::{atspi::TokenElement, registry::State};
use cua_driver_contract::Platform;
use cua_driver_core::{
    command::Call,
    desktop_state::{spawn_blocking, Dispatch},
};
use cursor_overlay::{tools::SessionCursors, CursorRegistry, OverlayCommand, OVERLAY};
use std::sync::atomic::Ordering;

pub(crate) fn sessions(state: &State) -> SessionCursors {
    use cua_driver_core::agent_cursor::OverlayUnavailableReason::NotEnabledByHost;
    SessionCursors {
        disabled: (!state.cursor_overlay_enabled).then_some(NotEnabledByHost),
        platform: Platform::Linux,
        registry: state.cursor_registry.clone(),
    }
}

pub(crate) fn key(call: &Call) -> String {
    call.cursor_key(Platform::Linux)
}

/// A session owns its X11 devices even when the host suppresses its cursor.
pub(crate) fn mpx_key(state: &State, call: &Call) -> String {
    state.mpx_used.store(true, Ordering::Release);
    match call.session() {
        Some(id) if !id.is_empty() => id.to_owned(),
        _ if Dispatch::draw_cursor() => key(call),
        _ => "default".into(),
    }
}

/// Show the session's cursor going to the point of a pointer action, and its
/// click. The action itself never waits for the overlay.
pub(crate) fn reveal(state: &State, cursor_id: &str, sx: f64, sy: f64, click_pulse: bool) {
    state.cursor_registry.show(cursor_id);
    state.cursor_registry.aim(cursor_id, sx, sy);
    if click_pulse {
        state.cursor_registry.click(cursor_id, sx, sy);
    }
}

pub(crate) fn keyboard_window_center(xid: u64) -> Option<(f64, f64)> {
    (xid != 0).then(|| window_center(xid).ok()).flatten()
}

/// Where the user's pointer is.
fn pointer() -> Option<(f64, f64)> {
    let pointer = crate::desktop::desktop().cursor_position().ok()??;
    Some((pointer.x as f64, pointer.y as f64))
}

pub(crate) fn keyboard_target(
    pid: u32,
    xid: u64,
    element: Option<&TokenElement>,
    pixel_target: Option<(f64, f64)>,
) -> Option<(f64, f64)> {
    if let Some(element) = element {
        let (sx, sy) = element_screen_center(pid, element, (xid != 0).then_some(xid)).ok()?;
        return Some((sx, sy));
    }

    let (x, y) = pixel_target?;
    if crate::wayland::is_wayland() {
        return crate::wayland::window_geometry(xid)
            .map(|(wx, wy, _, _)| (f64::from(wx) + x.round(), f64::from(wy) + y.round()));
    }
    window_local_to_screen(xid, x, y).ok()
}

/// Show a session's cursor going to where a keyboard or value action types:
/// the element or pixel target, else where it was, the window's centre or the
/// pointer. Geometry and overlay failures never affect the input itself.
///
/// An anonymous call draws only on an element, and only with `element_visual`.
/// Otherwise just the cursor hook hears of the target or the centre: an
/// embedder publishes it as presence, so a viewer sees the agent's cursor go
/// to the field it is about to type into.
pub(crate) async fn reveal_keyboard(
    state: &State,
    call: &Call,
    pid: u32,
    xid: u64,
    element: Option<TokenElement>,
    pixel_target: Option<(f64, f64)>,
    element_visual: bool,
) {
    let named = call.named_cursor().is_some();
    let drawn = named || (element_visual && element.is_some());
    let heard = drawn || cua_driver_core::cursor_hook::cursor_hook_enabled();
    if !Dispatch::draw_cursor() || !heard {
        return;
    }
    let id = key(call);
    let known = state.cursor_registry.position(&id).filter(|_| named);
    let place = spawn_blocking(move || {
        let target = keyboard_target(pid, xid, element.as_ref(), pixel_target);
        cursor_overlay::keyboard_cursor_target(target, known, None, None)
            .or_else(|| keyboard_window_center(xid).filter(|_| named || !drawn))
            .or_else(|| named.then(pointer).flatten())
    });
    let Ok(Some((x, y))) = place.await else {
        return;
    };
    if !drawn {
        return CursorRegistry::emit_cursor_event(&id, x, y, false);
    }
    if xid != 0 {
        OVERLAY.send(&id, OverlayCommand::PinAbove(xid));
    }
    reveal(state, &id, x, y, false);
}

#[cfg(test)]
#[tokio::test]
async fn mpx_ownership_survives_cursor_suppression() {
    use cua_driver_core::desktop_state::DesktopMode;
    use serde_json::json;

    let state = State::new();
    assert!(!state.mpx_used.load(std::sync::atomic::Ordering::Acquire));
    let session = "__cua_runtime_test:default";
    let call = Call::parse(&json!({"session": session}));
    let legacy = Call::parse(&json!({"cursor_id": "legacy"}));
    let empty = Call::parse(&json!({"session": "", "cursor_id": "legacy"}));
    assert_eq!(mpx_key(&state, &call), session);
    assert!(state.mpx_used.load(std::sync::atomic::Ordering::Acquire));
    assert_eq!(mpx_key(&state, &legacy), "legacy");
    assert_eq!(mpx_key(&state, &empty), "legacy");
    assert_eq!(mpx_key(&state, &Call::default()), "default");
    DesktopMode::Foreground
        .scope(async {
            assert!(!Dispatch::draw_cursor());
            assert!(key(&call).is_empty());
            assert_eq!(mpx_key(&state, &call), session);
            assert_eq!(mpx_key(&state, &legacy), "default");
            assert_eq!(mpx_key(&state, &empty), "default");
            assert_eq!(mpx_key(&state, &Call::default()), "default");
        })
        .await;
}

#[cfg(test)]
mod cursor_hook_emission_tests {
    use cua_driver_core::cursor_hook::{set_cursor_hook_fn, CursorHookEvent};
    use cursor_overlay::CursorRegistry;
    use std::sync::{Arc, Mutex};

    /// Linux pointer actions report the agent cursor to an embedder's hook
    /// (cua-spacesd turns them into presence), moves and presses alike, and
    /// an anonymous cursor id never reaches it.
    #[test]
    fn pointer_actions_reach_the_cursor_hook() {
        let seen: Arc<Mutex<Vec<CursorHookEvent>>> = Arc::default();
        let sink = seen.clone();
        if !set_cursor_hook_fn(move |e| sink.lock().unwrap().push(e)) {
            // Another test in this binary owns the process-wide hook.
            return;
        }
        CursorRegistry::emit_cursor_event("agent-7", 10.0, 20.0, false);
        CursorRegistry::emit_cursor_event("agent-7", 10.0, 20.0, true);
        CursorRegistry::emit_cursor_event("", 1.0, 1.0, false);
        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            (
                seen[0].cursor_id.as_str(),
                seen[0].x,
                seen[0].y,
                seen[0].pressed
            ),
            ("agent-7", 10.0, 20.0, false)
        );
        assert!(seen[1].pressed);
    }
}
