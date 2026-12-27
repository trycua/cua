// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Element clicks through native Wayland's own pointer.

use super::{input_refusal, Press};
use crate::{
    atspi::TokenElement,
    input::{
        delivery::{BackgroundUnavailable, DeliveryMode},
        foreground, Request,
    },
    os::element::{
        checked_element_local_coords, element_screen_center, resolve_element_local_coords,
    },
    wayland::{
        click_window, compositor, element_pointer_gap, is_inject_mode, window_local_to_output,
    },
};
use anyhow::{Error, Result};
use cua_driver_core::{
    action_record::ActionTransport,
    os_backend::{InputFault, Refusal},
};

/// The pointer route carries no keyboard modifier state.
pub(super) fn unmodified_only(what: &str) -> Refusal {
    Refusal::failed(format!(
        "modified {what} clicks are unavailable on native Wayland: \
         the pointer route cannot carry keyboard modifier state"
    ))
}

const WAY_ON: &str = "Use invoke_menu for a menu command or click a verified pixel with x and y.";

/// The element has no point that this session's pointer may press. Raising
/// its window doesn't help it.
#[derive(Debug, thiserror::Error)]
#[error("foreground_unavailable: this Wayland element has no pointer fallback ({0}). {WAY_ON}")]
struct NoPointer(String);

fn no_pointer(reason: impl std::fmt::Display) -> Error {
    let reason = reason.to_string();
    let reason = reason
        .strip_prefix("foreground_unavailable: ")
        .unwrap_or(&reason);
    NoPointer(reason.to_owned()).into()
}

/// Click the centre of an element and name the route. An element without a
/// verified place in its window, or a pointer that may click there, is
/// refused before the focus or the pointer moves.
pub(super) fn click_element(
    req: Request<'_>,
    pid: u32,
    xid: u64,
    token: &TokenElement,
    press: &Press,
) -> Result<ActionTransport> {
    // Refuses empty bounds, whose centre is a corner and not the element.
    element_screen_center(pid, token, Some(xid)).map_err(no_pointer)?;
    let local = if is_inject_mode() {
        // The control socket may report a content size smaller than the
        // surface it clicks, so the centre is not held to that size.
        resolve_element_local_coords(pid, token, Some(xid))
    } else if let Some(gap) = element_pointer_gap(xid) {
        return Err(no_pointer(gap));
    } else if let Some(unplaced) = compositor::unplaced_refusal(xid) {
        return Err(no_pointer(unplaced));
    } else {
        checked_element_local_coords(pid, token, Some(xid))
    };
    let (_, x, y) = local.map_err(no_pointer)?;
    let aim =
        || window_local_to_output(xid, x.round() as i32, y.round() as i32).map_err(no_pointer);
    let (count, button) = (press.count as u32, press.button);
    click_window(req, pid, xid, (x, y), aim, count, button)
}

pub(super) fn refusal(error: Error, delivery: DeliveryMode) -> Refusal {
    if !delivery.is_foreground() && foreground::error_code(&error).is_some() {
        return BackgroundUnavailable::FocusedInputOnly.refusal();
    }
    let Some(NoPointer(reason)) = error.downcast_ref() else {
        return input_refusal(error);
    };
    InputFault::NoForegroundRoute {
        detail: format!("this Wayland element has no pointer fallback ({reason})"),
        way: compositor::refusal_suggestion(reason)
            .unwrap_or(WAY_ON)
            .into(),
    }
    .into()
}

#[cfg(test)]
#[path = "wayland_tests.rs"]
mod tests;
