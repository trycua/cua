// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The drawn cursor of a session, moved to where its input goes.

use super::element::{element_screen_center, window_local_to_screen, window_screen_center};
use crate::{atspi::TokenElement, registry::ToolState};
use cua_driver_contract::Platform;
use cua_driver_core::{
    call::Call,
    desktop_state::{spawn_blocking, Dispatch},
};
use cursor_overlay::{tools::SessionCursors, CursorRegistry, OverlayCommand, OVERLAY};

pub(crate) fn sessions(state: &ToolState) -> SessionCursors {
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

/// Show the session's cursor going to the point of a pointer action, and its
/// click. The action itself never waits for the overlay.
pub(crate) fn reveal(state: &ToolState, cursor_id: &str, sx: f64, sy: f64, click_pulse: bool) {
    state.cursor_registry.show(cursor_id);
    state.cursor_registry.aim(cursor_id, sx, sy);
    if click_pulse {
        state.cursor_registry.click(cursor_id, sx, sy);
    }
}

pub(crate) fn keyboard_window_center(xid: u64) -> Option<(f64, f64)> {
    if xid == 0 {
        return None;
    }
    if crate::wayland::is_wayland() {
        return crate::wayland::window_geometry(xid).and_then(|(x, y, width, height)| {
            (width > 0 && height > 0).then_some((
                f64::from(x) + f64::from(width) / 2.0,
                f64::from(y) + f64::from(height) / 2.0,
            ))
        });
    }
    window_screen_center(xid)
        .ok()
        .map(|(x, y)| (f64::from(x), f64::from(y)))
}

fn current_pointer_position() -> Option<(f64, f64)> {
    if crate::wayland::is_wayland() {
        return crate::wayland::last_synth_cursor_pos().map(|(x, y)| (f64::from(x), f64::from(y)));
    }

    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    let (connection, screen_num) = RustConnection::connect(None).ok()?;
    let root = connection.setup().roots[screen_num].root;
    let reply = connection.query_pointer(root).ok()?.reply().ok()?;
    Some((f64::from(reply.root_x), f64::from(reply.root_y)))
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

/// Tell the cursor hook where an anonymous keyboard action types, before the
/// keystrokes: the element or pixel target, else the window's center. The
/// overlay is left alone (anonymous calls keep their legacy visuals); only an
/// embedder publishing presence learns the position, so a viewer sees the
/// agent's cursor go to the field it is about to type into.
pub(crate) async fn announce_keyboard(
    call: &Call,
    pid: u32,
    xid: u64,
    element: Option<TokenElement>,
    pixel_target: Option<(f64, f64)>,
) {
    if !Dispatch::draw_cursor() || !cua_driver_core::cursor_hook::cursor_hook_enabled() {
        return;
    }
    let cursor_id = key(call);
    let target = spawn_blocking(move || {
        keyboard_target(pid, xid, element.as_ref(), pixel_target)
            .or_else(|| (xid != 0).then(|| keyboard_window_center(xid)).flatten())
    })
    .await
    .ok()
    .flatten();
    if let Some((x, y)) = target {
        CursorRegistry::emit_cursor_event(&cursor_id, x, y, false);
    }
}

/// Position and reveal a named session's cursor before keyboard/value input.
/// `preserve_legacy_element_visual` retains the existing element-only feedback
/// for type_text/set_value anonymous calls without adding session-style fallback
/// placement to them. Geometry and overlay failures are observational and never
/// affect the tool's actual input result.
pub(crate) async fn reveal_keyboard(
    state: &ToolState,
    call: &Call,
    pid: u32,
    xid: u64,
    element: Option<TokenElement>,
    pixel_target: Option<(f64, f64)>,
    preserve_legacy_element_visual: bool,
) {
    if !Dispatch::draw_cursor() {
        return;
    }
    let named_cursor_id = call.named_cursor().map(str::to_owned);
    let cursor_id = match named_cursor_id {
        Some(ref cursor_id) => cursor_id.clone(),
        None if preserve_legacy_element_visual && element.is_some() => key(call),
        None => {
            announce_keyboard(call, pid, xid, element, pixel_target).await;
            return;
        }
    };

    let remembered = named_cursor_id
        .as_ref()
        .and_then(|_| state.cursor_registry.position(&cursor_id));
    let explicit =
        spawn_blocking(move || keyboard_target(pid, xid, element.as_ref(), pixel_target))
            .await
            .ok()
            .flatten();

    let fallback = if named_cursor_id.is_some()
        && explicit.is_none()
        && cursor_overlay::keyboard_cursor_target(None, remembered, None, None).is_none()
    {
        spawn_blocking(move || {
            let center = keyboard_window_center(xid);
            let pointer = center.is_none().then(current_pointer_position).flatten();
            (center, pointer)
        })
        .await
        .unwrap_or((None, None))
    } else {
        (None, None)
    };

    let Some((sx, sy)) =
        cursor_overlay::keyboard_cursor_target(explicit, remembered, fallback.0, fallback.1)
    else {
        return;
    };
    if xid != 0 {
        OVERLAY.send(&cursor_id, OverlayCommand::PinAbove(xid));
    }
    reveal(state, &cursor_id, sx, sy, false);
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
