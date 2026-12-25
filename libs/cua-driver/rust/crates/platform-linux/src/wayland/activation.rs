// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Raising a window and proving that it took the keyboard before input is sent.

use super::connection::State;
use super::cua_compositor::{inject_send, is_inject_mode};
use super::foreign_toplevel::matching_handle;
use super::{
    hyprland, is_wayland, kwin_access, kwin_capture, kwin_gate, niri, shell_helper, umbriel_ipc,
};
use crate::input::Request;
use wayland_client::{Connection, Proxy as _};

/// KWin's portal/libei input goes to whatever holds focus when it lands, so a
/// KWin handle takes input only through the KWin helper's input gate
/// ([`kwin_gate`]). Refused up front when the gate is missing, before a libei
/// fallback could ask for portal consent on a doomed call.
pub(crate) fn refuse_kwin_input(window_id: u64) -> anyhow::Result<()> {
    if kwin_capture::knows_window(window_id) && !kwin_gate::ready(window_id) {
        return Err(kwin_gate::unavailable(window_id));
    }
    Ok(())
}

/// Whether `window_id` is a KWin handle, which takes input only in the
/// foreground and only through the input gate.
pub(crate) fn is_kwin_window(window_id: u64) -> bool {
    kwin_capture::knows_window(window_id)
}

/// Run `body`, the input for `window`, with KWin's input gate armed for it
/// when it is a KWin handle: then the input reaches that window or nothing.
pub(super) fn kwin_bound<T>(
    req: Request<'_>,
    window: Option<u64>,
    body: impl FnOnce(Request<'_>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    match window {
        Some(window_id) if kwin_capture::knows_window(window_id) => {
            kwin_gate::gated(req, window_id, body)
        }
        _ => body(req),
    }
}

fn no_input_activation(window_id: u64) -> anyhow::Error {
    let base = format!(
        "foreground_unavailable: this Wayland compositor does not expose a verified, \
         target-addressable activation adapter for window {window_id}; refusing global \
         input because it could affect the wrong application"
    );
    let hint = kwin_capture::is_confirmed_session()
        .then(kwin_access::input_refusal_hint)
        .flatten();
    anyhow::anyhow!(
        "{}",
        crate::kwin_registration::append_hint(&base, hint.as_deref())
    )
}

/// Bring one exact window forward for its own sake: `bring_to_front`, and a menu
/// path fired through AT-SPI. No global input follows, so KWin's activation
/// needs no input gate here, unlike [`activate_window_for_input_target`].
pub fn activate_window(window_id: u64, target_pid: Option<u32>) -> anyhow::Result<()> {
    if kwin_capture::knows_window(window_id) {
        return kwin_capture::activate(window_id, target_pid);
    }
    activate_window_for_input_target(crate::input::Request::default(), window_id, target_pid)
}

/// Focus and raise a specific native Wayland toplevel before focus-bound
/// keyboard or portal/libei input. wlroots exposes an activation request on its
/// foreign-toplevel protocol; GNOME uses the bundled compositor helper. Other
/// compositors must refuse until they provide an equally target-addressable
/// adapter, because global injection without this gate can affect the wrong app.
pub fn activate_window_for_input(req: Request<'_>, window_id: u64) -> anyhow::Result<()> {
    let pid = crate::atspi::list_windows(None)
        .into_iter()
        .find(|window| window.xid == window_id)
        .and_then(|window| window.pid);
    activate_window_for_input_target(req, window_id, pid)
}

/// Activate a Wayland target with an explicit process identity when available.
/// The bundled compositor does not depend on connection-local Wayland object
/// ids: its control protocol resolves the one mapped toplevel owned by `pid`.
pub fn activate_window_for_input_target(
    req: Request<'_>,
    window_id: u64,
    target_pid: Option<u32>,
) -> anyhow::Result<()> {
    if kwin_capture::knows_window(window_id) {
        // Only under the window's own input gate, which holds back whatever
        // would reach another window if focus moves again.
        return kwin_gate::activate_for_input(req, window_id, target_pid);
    }
    if is_wayland() && hyprland::is_session() {
        // A full compositor address must never enter the generic protocol-id
        // or title-matching route. This observation-only adapter can attest an
        // already-active target, but cannot switch focus to a different one.
        if hyprland::target_is_active(window_id, target_pid)? {
            return Ok(());
        }
        anyhow::bail!("foreground_unavailable: exact-address Hyprland activation is not implemented; refusing title-based activation");
    }
    if niri::is_session() {
        // A niri id never enters the foreign-toplevel title route: focus the
        // exact window and read the focus back.
        return niri::activate(req, window_id, target_pid);
    }
    if umbriel_ipc::is_session() {
        return umbriel_ipc::activate(window_id, target_pid);
    }
    if is_inject_mode() {
        let pid = target_pid.ok_or_else(|| {
            anyhow::anyhow!(
                "foreground_unavailable: cua-compositor activation requires a verified target pid"
            )
        })?;
        inject_send(req, &[format!("f {pid}")])?;
        req.pause(std::time::Duration::from_millis(60));
        return Ok(());
    }

    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    for _ in 0..4 {
        queue.roundtrip(&mut state)?;
    }

    if let (Some(_), Some(seat), Some(handle)) = (
        state.manager.as_ref(),
        state.seats.selected(),
        matching_handle(&state, window_id),
    ) {
        let protocol_id = handle.id().protocol_id();
        handle.activate(&seat);
        let deadline = req.deadline(std::time::Duration::from_millis(500));
        let activated = cua_driver_core::desktop_state::foreground::confirm(deadline, |_| {
            queue.roundtrip(&mut state)?;
            anyhow::Ok(
                state
                    .toplevels
                    .get(&protocol_id)
                    .is_some_and(|toplevel| toplevel.activated),
            )
        })?;
        if activated {
            return Ok(());
        }
    }

    if shell_helper::activate_window(window_id) {
        req.pause(std::time::Duration::from_millis(60));
        return Ok(());
    }

    Err(no_input_activation(window_id))
}
