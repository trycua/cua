// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Input that must still reach what it was aimed at when it is sent.
//!
//! Wayland input follows focus or the pointer, so a window can move, close or
//! lose focus between the check and the event. An adapter that can close that
//! gap hands out an [`InputGate`]; the shared input routes hold it across an
//! action and know nothing of how the compositor enforces it.

use super::compositor::{run_scoped, WaylandCompositor};
pub(crate) use super::geometry::Rect;
use crate::input::Request;
pub(crate) use crate::kwin_input_ready::{
    format_focus_lost_after_send, GateDrain, CLIENT_PROBE_STEP_TIMEOUT, FOCUS_SNAPSHOT_BUDGET,
    FRAME_RESOLVE_BUDGET, KEY_READBACK_BUDGET, POST_SEND_SYNC_TIMEOUT,
};
use crate::routes::INPUT_GATES;
use anyhow::Result;
use std::time::Duration;

/// A layout point for pointer input and, when it was translated from window
/// coordinates against a rectangle the compositor can report again, that
/// rectangle. A pointer gate refuses the point once the window left it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AimedPoint {
    pub point: (i32, i32),
    pub rect: Option<Rect>,
}

impl From<(i32, i32)> for AimedPoint {
    fn from(point: (i32, i32)) -> Self {
        Self { point, rect: None }
    }
}

/// What a pointer action addresses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PointerTarget {
    /// A window by id, focused once the action is admitted.
    Window(u64),
    /// Pixels of the desktop frame, as `get_desktop_state` shows it.
    Desktop,
    /// Nothing to check beyond the session and the pointer space.
    Unaddressed,
}

/// One admitted input action. Only [`Self::holds`] applies to every gate; the
/// keyboard steps are for a gate that follows events to the client.
pub(crate) trait InputGate {
    /// The window this gate binds input to, `None` at desktop scope.
    fn window(&self) -> Option<u64>;

    /// Refuse unless input sent now still reaches what was admitted. Asked
    /// right before every event that acts on the target.
    fn holds(&self, req: Request<'_>) -> Result<()>;

    /// Focus the bound window, inside the gate, for input that follows.
    fn activate(&self, _req: Request<'_>, _pid: Option<u32>) -> Result<()> {
        Ok(())
    }

    /// Wait until the client has acknowledged a focus this gate just gave it.
    /// `frame` is its accessible frame, when one was found.
    fn confirm_keyboard_ready(
        &self,
        _req: Request<'_>,
        _frame: Option<&crate::atspi::native::ObjectRef>,
    ) -> Result<()> {
        Ok(())
    }

    /// Whether the window still holds the keyboard, answered in `timeout`.
    fn keeps_keyboard(&self, req: Request<'_>, _timeout: Duration) -> bool {
        self.holds(req).is_ok()
    }

    /// Events the gate has let through so far, read before keys are sent.
    /// Only libei sends keys through a gate.
    #[cfg_attr(not(feature = "portal-input"), allow(dead_code))]
    fn passed(&self, _req: Request<'_>) -> Option<u64> {
        None
    }

    /// Note `presses` keys sent after `baseline` events had passed, so the
    /// gate can prove that all of them went through.
    #[cfg_attr(not(feature = "portal-input"), allow(dead_code))]
    fn expect_presses(&self, _baseline: Option<u64>, _presses: u64) {}

    /// Wait until every expected press went through or was held back.
    fn drain(&self, _req: Request<'_>) -> GateDrain {
        GateDrain::Ready
    }
}

/// Events the armed gate has passed so far: earlier pointer events on the same
/// gate cannot count as key presses.
#[cfg(feature = "portal-input")]
pub(super) fn passed(req: Request<'_>) -> Option<u64> {
    req.gate?.passed(req)
}

/// See [`InputGate::expect_presses`].
#[cfg(feature = "portal-input")]
pub(super) fn expect_presses(req: Request<'_>, baseline: Option<u64>, presses: u64) {
    if let Some(gate) = req.gate {
        gate.expect_presses(baseline, presses);
    }
}

/// Hold an optional gate: no gate has nothing to refuse.
pub(super) fn holds(gate: Option<&dyn InputGate>, req: Request<'_>) -> Result<()> {
    gate.map_or(Ok(()), |gate| gate.holds(req))
}

fn gating(window: u64) -> Option<&'static dyn WaylandCompositor> {
    INPUT_GATES
        .into_iter()
        .filter_map(crate::routes::Backend::compositor)
        .find(|compositor| compositor.gates_input(window))
}

/// Whether `window` takes input only in the foreground and inside its
/// compositor's input gate.
pub(crate) fn required(window: u64) -> bool {
    gating(window).is_some()
}

/// Whether this session's compositor could gate any window, without a probe.
pub(crate) fn possible() -> bool {
    INPUT_GATES
        .into_iter()
        .filter_map(crate::routes::Backend::compositor)
        .any(WaylandCompositor::detect)
}

/// Run `body`, the input for `window`, inside the window's gate when it needs
/// one: then the input reaches that window or nothing.
pub(super) fn bound<T>(
    req: Request<'_>,
    window: Option<u64>,
    body: impl FnOnce(Request<'_>) -> Result<T>,
) -> Result<T> {
    match window.and_then(|window| Some((window, gating(window)?))) {
        Some((window, compositor)) => run_scoped(body, |body| compositor.gated(req, window, body)),
        None => body(req),
    }
}

/// The gate `req` holds for `window`.
pub(crate) fn armed(req: Request<'_>, window: u64) -> Result<&dyn InputGate> {
    req.gate
        .filter(|gate| gate.window() == Some(window))
        .ok_or_else(|| match gating(window) {
            Some(compositor) => compositor.gate_unavailable(window),
            None => unbound(window),
        })
}

pub(super) fn unbound(window: u64) -> anyhow::Error {
    anyhow::anyhow!("foreground_unavailable: input to window {window} is not bound to it")
}
