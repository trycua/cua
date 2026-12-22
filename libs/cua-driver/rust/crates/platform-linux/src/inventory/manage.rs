// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A single target-specific mutation, followed by live observation. No
//! command accepts an implicit focused window. Never retry a timed-out write.

use super::{Placement, Provider, WindowRecord};
use crate::interaction::{confirm, operation_deadline};
use crate::wayland::{hyprland, niri, shell_helper, sway_ipc};
use anyhow::{ensure, Result};
use cua_driver_core::action_record::ActionTransport;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WindowManageRoute {
    X11,
    WinRects,
    Sway,
    Hyprland,
    Niri,
}

#[derive(Debug)]
pub(crate) struct Unsupported(pub &'static str);
impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "unsupported_operation: {}", self.0)
    }
}
impl std::error::Error for Unsupported {}

pub(crate) struct Mutation {
    pub transport: ActionTransport,
    pub observed: Option<Placement>,
    pub changed: bool,
    pub confirmed: bool,
    pub error: Option<String>,
}

impl WindowManageRoute {
    pub(crate) fn for_provider(provider: Provider) -> Result<Self, Unsupported> {
        match provider {
            Provider::X11 => Ok(Self::X11),
            Provider::Mutter => Ok(Self::WinRects),
            Provider::Sway => Ok(Self::Sway),
            Provider::Hyprland => Ok(Self::Hyprland),
            Provider::Niri => Ok(Self::Niri),
            _ => Err(Unsupported(
                "this compositor cannot set an exact window frame",
            )),
        }
    }

    fn check(self, before: Placement, requested: Placement, floating: bool) -> Result<()> {
        use WindowManageRoute::*;
        if self == X11 {
            return Ok(());
        }
        ensure!(
            crate::layout::valid_dimensions(requested.width, requested.height),
            "requested dimensions are out of range"
        );
        match self {
            WinRects if (before.width, before.height) != (requested.width, requested.height) => {
                Err(
                    Unsupported("WinRects can move a window only when its size is unchanged")
                        .into(),
                )
            }
            Sway | Hyprland | Niri if !floating => {
                Err(Unsupported("only confirmed floating windows can be moved or resized").into())
            }
            _ => Ok(()),
        }
    }

    fn transport(self) -> ActionTransport {
        match self {
            Self::X11 => ActionTransport::LinuxX11ConfigureWindow,
            Self::WinRects => ActionTransport::LinuxGnomeShell,
            Self::Sway => ActionTransport::LinuxSwayIpc,
            Self::Hyprland => ActionTransport::LinuxHyprlandIpc,
            Self::Niri => ActionTransport::LinuxNiriIpc,
        }
    }
}

pub(crate) fn set_frame(pid: u32, id: u64, requested: Placement) -> Result<Mutation> {
    let target = super::resolve(super::WindowKey::current(id), Some(pid))?;
    let route = WindowManageRoute::for_provider(target.provider)?;
    target.require_exact()?;
    let before = target
        .placement
        .ok_or(Unsupported("an exact starting frame is unavailable"))?;
    route.check(before, requested, target.floating)?;
    let transport = route.transport();
    if route == WindowManageRoute::X11 {
        let (x, y, w, h) = requested.tuple();
        let (observed, confirmed, error) = crate::x11::set_window_frame(id, pid, x, y, w, h)?;
        let observed = observed.map(|w| Placement {
            x: w.x,
            y: w.y,
            width: w.width,
            height: w.height,
        });
        return Ok(Mutation {
            transport,
            observed,
            changed: observed.is_some_and(|r| before != r),
            confirmed,
            error,
        });
    }
    crate::runtime::current().admit_input()?;
    let deadline = operation_deadline(Duration::from_millis(1600));
    if route == WindowManageRoute::Niri {
        niri::validate_move(&target, requested)?;
    }
    if route == WindowManageRoute::WinRects {
        ensure!(
            shell_helper::can_move(deadline),
            Unsupported("WinRects API 13 or newer is required to move this window")
        );
    }
    let applied = if before == requested {
        Ok(())
    } else {
        send(route, &target, before, requested, deadline)
    };
    let mut error = applied.err().map(|e| e.to_string());
    let mut observed = None;
    let readback = confirm(deadline, |_| -> Result<bool> {
        observed = target.refresh()?.placement;
        Ok(observed == Some(requested) || error.is_some())
    });
    let confirmed = matches!(readback, Ok(true)) && observed == Some(requested);
    if let Err(readback) = readback {
        error.get_or_insert_with(|| readback.to_string());
    }
    Ok(Mutation {
        transport,
        observed,
        changed: observed.is_some_and(|r| before != r),
        confirmed,
        error,
    })
}

fn send(
    route: WindowManageRoute,
    target: &WindowRecord,
    before: Placement,
    frame: Placement,
    deadline: Instant,
) -> Result<()> {
    let id = target.key.id;
    ensure!(
        Instant::now() < deadline,
        "set_window_frame timed out before dispatch"
    );
    match route {
        WindowManageRoute::X11 => unreachable!(),
        WindowManageRoute::WinRects => shell_helper::move_window(id, frame.x, frame.y, deadline),
        WindowManageRoute::Sway => sway_ipc::set_frame(id, before, frame, deadline),
        WindowManageRoute::Hyprland => hyprland::set_frame(target, before, frame, deadline),
        WindowManageRoute::Niri => niri::set_frame(target, before, frame, deadline),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn unsupported_or_tiled_requests_are_rejected_in_full_before_dispatch() {
        let old = Placement {
            x: -104,
            y: 83,
            width: 501,
            height: 409,
        };
        let moved = Placement { x: -7, ..old };
        let resized = Placement {
            height: 402,
            ..moved
        };
        for route in [
            WindowManageRoute::Sway,
            WindowManageRoute::Niri,
            WindowManageRoute::Hyprland,
        ] {
            assert!(route
                .check(old, moved, false)
                .unwrap_err()
                .is::<Unsupported>());
            assert!(route.check(old, resized, true).is_ok());
        }
        assert!(WindowManageRoute::WinRects.check(old, moved, false).is_ok());
        assert!(WindowManageRoute::WinRects
            .check(old, resized, true)
            .unwrap_err()
            .is::<Unsupported>());
        for provider in [
            Provider::KWin,
            Provider::KWinHelper,
            Provider::Injected,
            Provider::Umbriel,
            Provider::Wlr,
            Provider::Ext,
            Provider::Accessibility,
        ] {
            assert!(WindowManageRoute::for_provider(provider).is_err());
        }
    }
}
