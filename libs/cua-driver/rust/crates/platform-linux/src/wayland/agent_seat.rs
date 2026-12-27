// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Input to one exact window through seats a compositor gives agents, apart
//! from the user's own: what an action is, how a request becomes actions, how
//! an invocation is cancelled, and what an uncertain outcome says. The tools
//! ask here. Hyprland's plugin socket ([`super::hyprland_input`]) is the one
//! transport today, and only it knows the plugin's packets.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use anyhow::{ensure, Result};
use serde_json::Value;

use super::{hyprland_input as transport, text_keys};

/// Why an agent-seat-served session cannot send input while its plugin is
/// absent. Shared between foreground refusals and background-refusal advice so
/// both report the same reason.
pub(crate) const UNAVAILABLE_DETAIL: &str = "production Hyprland input plugin is unavailable";

/// Whether this session's exact-target input is the compositor's to deliver,
/// also while its plugin is not loaded: there is no other route to fall back to.
pub(crate) fn serves_session() -> bool {
    super::is_wayland() && super::hyprland::is_session()
}

/// Whether the transport is there to take input now.
pub(crate) fn enabled() -> bool {
    transport::enabled()
}

/// Pure predicate behind [`foreground_input_available`]: when the compositor's
/// agent seat owns input for the session, foreground delivery needs the
/// transport to be enabled; other sessions keep their own foreground routes.
pub(crate) fn foreground_input_available_for(serves_session: bool, enabled: bool) -> bool {
    !serves_session || enabled
}

/// Whether foreground input delivery is available through this layer (or left
/// to another session's foreground route). Returns `false` when the compositor
/// owns input for this session and its input plugin is unavailable.
pub(crate) fn foreground_input_available() -> bool {
    let serves = serves_session();
    foreground_input_available_for(serves, serves && enabled())
}

pub(crate) fn end_session(owner: &str) {
    transport::cleanup_session(owner);
}

pub(crate) fn end_runtime(prefix: &str) {
    transport::cleanup_runtime(prefix);
}

/// Coordinates are window-local logical units. Hyprland's existing capture()
/// normalizes physical buffers to logical dimensions; tool routes undo only
/// the later preview resize (or zoom), so no additional scale division belongs
/// here. TARGET bounds and revision remain authoritative at dispatch.
pub enum Action {
    Activate,
    TextKey {
        keycode: u32,
        shift: bool,
    },
    Click {
        x: f64,
        y: f64,
        button: u32,
        count: usize,
    },
    Key {
        key: String,
        modifiers: Vec<String>,
    },
    Scroll {
        point: Option<(f64, f64)>,
        direction: String,
        amount: usize,
    },
    Drag {
        from: (f64, f64),
        to: (f64, f64),
        duration_ms: u64,
    },
    /// Pointer enter and motion on the lane's agent seat, no button. The lane
    /// keeps passive pointer focus there, so hover state persists. Background
    /// only, and only when the plugin's HELLO advertises `hover`.
    Hover {
        x: f64,
        y: f64,
    },
}

/// What one tool call sends to its target: a single action, or a paced run of
/// text keys or wheel packets that stops at the first one refused.
pub(crate) struct Input {
    pub(super) actions: Vec<Action>,
    pub(super) paced: bool,
}

impl From<Action> for Input {
    fn from(action: Action) -> Self {
        Self {
            actions: vec![action],
            paced: false,
        }
    }
}

impl Input {
    pub(crate) fn text(text: &str, route: DeliveryRoute) -> Result<Self> {
        let actions = text_actions(text)?;
        ensure!(
            !actions.is_empty(),
            "{} text must not be empty",
            route.mode()
        );
        Ok(Self {
            actions,
            paced: true,
        })
    }

    /// One packet keeps the single-action reply; several run as a paced sequence
    /// whose `delivered_count` counts acknowledged wheel packets, not detents.
    pub(crate) fn scroll(
        point: Option<(f64, f64)>,
        direction: &str,
        amount: usize,
        by: cua_driver_contract::ScrollBy,
    ) -> Result<Self> {
        let actions = scroll_actions(point, direction, amount, by)?;
        let paced = actions.len() > 1;
        Ok(Self { actions, paced })
    }
}

/// Send `input` to the window `target` names by exact (pid, window id). Only
/// same-lifecycle calls serialize. Independent authenticated sessions use
/// independent sockets and seats, and may overlap. Never retry unknown effects.
/// `started` hears when a drag's button is down.
pub(crate) fn execute(
    owner: Option<String>,
    target: (u32, u64),
    input: Input,
    route: DeliveryRoute,
    started: Option<tokio::sync::oneshot::Sender<()>>,
    cancellation: ActionCancellation,
) -> Result<Value> {
    transport::execute(owner, target, input, route, started, cancellation)
}

/// The refusal for a hover the connected plugin cannot perform. Plugins built
/// before `HOVER` existed omit `hover` from HELLO; nothing is sent.
pub(crate) const HOVER_UNSUPPORTED: &str = "hover_unsupported";

/// The seat an action goes out on: an agent seat of its own, which never
/// changes focus, or the primary seat after activating the exact target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DeliveryRoute {
    Background,
    Foreground,
}

impl DeliveryRoute {
    pub(super) fn mode(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Foreground => "foreground",
        }
    }

    pub(super) fn acknowledgement(self) -> &'static str {
        match self {
            Self::Background => "synthetic_events",
            Self::Foreground => "primary_foreground",
        }
    }
}

/// Validate the whole string before dispatching any keys. Physical key delivery
/// uses the compositor's keyboard layout; these codes describe US ASCII keys.
pub(super) fn text_actions(text: &str) -> Result<Vec<Action>> {
    let text = text_keys::typable_text(text)?;
    if text.len() > 4096 || !text.is_ascii() {
        return Err(text_keys::refused(
            "Hyprland text takes at most 4096 ASCII bytes",
        ));
    }
    text.bytes()
        .map(|byte| {
            let (keycode, shift) = text_keys::us_key(byte).ok_or_else(|| {
                text_keys::refused(format!(
                    "Hyprland text has no key for {:?}",
                    char::from(byte)
                ))
            })?;
            Ok(Action::TextKey { keycode, shift })
        })
        .collect()
}

/// Wheel detents per `by: "page"` unit. This is the same documented
/// approximation the Windows foreground fallback uses (page = 3 detents); it is
/// not a toolkit-measured viewport fraction, and callers must not treat a page
/// as an exact viewport.
pub(crate) const PAGE_WHEEL_DETENTS: usize = 3;
/// Public scroll `amount` bound (before the page multiplier).
const MAX_SCROLL_AMOUNT: usize = 50;
/// One protocol packet carries at most 100 detents (|value| <= 1000 at 10 per
/// detent). Larger requests are decomposed, never clamped.
const MAX_DETENTS_PER_PACKET: usize = 100;

/// Validate the whole request before dispatching anything, then expand it to
/// wheel packets. `amount` is the public 1..=50 count of lines or pages. A page
/// request that exceeds one packet becomes several consecutive same-direction
/// packets whose detents sum exactly to `amount * PAGE_WHEEL_DETENTS`.
pub(super) fn scroll_actions(
    point: Option<(f64, f64)>,
    direction: &str,
    amount: usize,
    by: cua_driver_contract::ScrollBy,
) -> Result<Vec<Action>> {
    ensure!(
        (1..=MAX_SCROLL_AMOUNT).contains(&amount),
        "unsupported scroll amount"
    );
    ensure!(
        matches!(direction, "up" | "down" | "left" | "right"),
        "unsupported scroll direction"
    );
    let mut remaining = match by {
        cua_driver_contract::ScrollBy::Line => amount,
        cua_driver_contract::ScrollBy::Page => amount * PAGE_WHEEL_DETENTS,
    };
    let mut actions = Vec::new();
    while remaining > 0 {
        let chunk = remaining.min(MAX_DETENTS_PER_PACKET);
        actions.push(Action::Scroll {
            point,
            direction: direction.to_owned(),
            amount: chunk,
        });
        remaining -= chunk;
    }
    Ok(actions)
}

/// Cancellation belongs to one invocation, never to its session's next call.
#[derive(Clone, Default)]
pub(crate) struct ActionCancellation(Arc<AtomicBool>);

pub(crate) struct CancelOnDrop(ActionCancellation);

impl ActionCancellation {
    pub(crate) fn invocation() -> (CancelOnDrop, Self) {
        let cancellation = Self::default();
        (CancelOnDrop(cancellation.clone()), cancellation)
    }

    pub(super) fn check(&self) -> Result<()> {
        if self.0.load(Ordering::Acquire) {
            return Err(ActionCancelled.into());
        }
        Ok(())
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0 .0.store(true, Ordering::Release);
    }
}

#[derive(Debug)]
pub(crate) struct ActionCancelled;

impl std::fmt::Display for ActionCancelled {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Hyprland input invocation cancelled")
    }
}

impl std::error::Error for ActionCancelled {}

/// Both reservations are explicitly occupied; no target or action was sent.
#[derive(Debug)]
pub(crate) struct LaneBusy;

impl std::fmt::Display for LaneBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("both isolated input lanes are in use; end an owning session first")
    }
}

impl std::error::Error for LaneBusy {}

/// A sent action has no trustworthy final reply. The count describes only
/// acknowledged gesture phases (drag start, completed text keys, or completed
/// wheel packets of a multi-packet scroll), never a
/// total event count or proof that no later events landed.
#[derive(Debug)]
pub struct DispatchUnknown {
    pub acknowledged_phases: u32,
    pub(super) detail: String,
}

impl std::fmt::Display for DispatchUnknown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}; final input delivery is unknown", self.detail)
    }
}

impl std::error::Error for DispatchUnknown {}

pub(crate) fn unknown_dispatch(error: anyhow::Error, acknowledged_phases: u32) -> anyhow::Error {
    DispatchUnknown {
        acknowledged_phases,
        detail: error.to_string(),
    }
    .into()
}

#[cfg(test)]
mod tests {
    use super::foreground_input_available_for;

    #[test]
    fn foreground_input_requires_enabled_plugin_only_when_seat_serves_session() {
        assert!(foreground_input_available_for(false, false));
        assert!(foreground_input_available_for(false, true));
        assert!(!foreground_input_available_for(true, false));
        assert!(foreground_input_available_for(true, true));
    }
}
