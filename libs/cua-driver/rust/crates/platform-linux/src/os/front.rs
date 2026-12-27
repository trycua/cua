// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use crate::{
    tools::seat_input,
    wayland::agent_seat::{self, Action, DeliveryRoute::Foreground},
};
use cua_driver_core::{
    desktop_state::spawn_blocking,
    os_backend::{ActivateFault, ActivateWindow, Activation, Refusal},
};

pub(crate) async fn acquire(target: &ActivateWindow) -> Result<Activation, Refusal> {
    let pid = target.pid;
    let wayland = crate::wayland::is_wayland();
    if wayland && agent_seat::serves_session() {
        let window = target
            .window_id
            .ok_or_else(|| seat_input::refusal(Foreground, "an exact window_id is required"))?;
        let sent = seat_input::send_action(&target.call, pid, window, Foreground, Action::Activate)
            .await?;
        return Ok(Activation::Seat {
            // Only an app the user admitted has more to say.
            by_user: sent.record.detail.is_some(),
        });
    }
    let named = target.window_id;
    let activated = spawn_blocking(move || -> anyhow::Result<Option<Activation>> {
        let first = || match wayland {
            true => crate::wayland::list_windows_dispatch(Some(pid)),
            false => crate::x11::list_windows(Some(pid)),
        };
        let Some(window) = named.or_else(|| first().first().map(|window| window.xid)) else {
            return Ok(None);
        };
        if wayland {
            crate::wayland::activate_window(window, Some(pid))?;
            return Ok(Some(Activation::Wayland { window }));
        }
        let was_focused = crate::input::foreground::is_active_and_focused(window);
        let prior = crate::input::x11_activate_window_persistent(window)?;
        crate::input::foreground::confirm_persistent_activation(window, prior, was_focused)?;
        Ok(Some(Activation::X11 { window, prior }))
    })
    .await
    .map_err(Refusal::task)?;
    match activated {
        Ok(Some(activation)) => Ok(activation),
        Ok(None) => Err(target.refused(ActivateFault::NoWindow)),
        Err(error) if wayland => Err(error.into()),
        Err(error) => Err(Refusal::failed(format!("bring_to_front failed: {error}"))),
    }
}
