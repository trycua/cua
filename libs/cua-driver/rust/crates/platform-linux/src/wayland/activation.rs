// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Raising a window and proving that it took the keyboard before input is sent.

use super::compositor::{ask, registration_hint, with_registration_hint};
use crate::input::Request;
use crate::routes::{Outcome, ACTIVATION_ROUTES};

/// Bring one exact window forward for its own sake: `bring_to_front`, and a menu
/// path fired through AT-SPI. No global input follows, so an activation that
/// needs an input gate for input runs without one here, unlike
/// [`activate_window_for_input_target`].
pub fn activate_window(window_id: u64, target_pid: Option<u32>) -> anyhow::Result<()> {
    match ask(&ACTIVATION_ROUTES, |compositor| {
        compositor.raise(window_id, target_pid)
    }) {
        Outcome::NotApplicable => {
            activate_window_for_input_target(Request::default(), window_id, target_pid)
        }
        Outcome::Done(()) => Ok(()),
        Outcome::Refused(error) => Err(error),
    }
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
    ask(&ACTIVATION_ROUTES, |compositor| {
        compositor.activate(req, window_id, target_pid)
    })
    .unwrap_or_refuse(|| {
        with_registration_hint(
            format!(
                "foreground_unavailable: this Wayland compositor does not expose a verified, \
                 target-addressable activation adapter for window {window_id}; refusing global \
                 input because it could affect the wrong application"
            ),
            registration_hint(),
        )
    })
}
