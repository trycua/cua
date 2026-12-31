// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The point where native Wayland's own pointer presses an element.

use crate::{
    atspi::TokenElement,
    input::delivery::{BackgroundUnavailable, DeliveryMode},
    os::element::{checked_local_center, element_local_center, element_screen_center},
    wayland::{
        compositor, element_pointer_gap, is_inject_mode, window_local_to_output, AimedPoint,
    },
};
use anyhow::{Error, Result};
use cua_driver_core::{
    desktop_state::spawn_blocking,
    os::{Refusal, RefusalCode},
};

/// The centre of an element in its window, and on the output unless the nested
/// compositor's control socket takes window-local points. An element without
/// a verified place, or a pointer that may click there, is refused before the
/// focus or the pointer moves.
pub(super) async fn place(
    pid: u32,
    xid: u64,
    token: TokenElement,
    delivery: DeliveryMode,
) -> Result<((f64, f64), Option<AimedPoint>), Refusal> {
    let index = token.index;
    let placed = spawn_blocking(move || find(pid, xid, &token)).await;
    placed.map_err(Refusal::task)?.map_err(|error| {
        if error.is::<Refusal>() {
            return error.into();
        }
        if let Some(stale) = crate::os::refuse::stale_element(index, &error) {
            return stale.target(pid, Some(xid));
        }
        if !delivery.is_foreground() {
            return BackgroundUnavailable::FocusedInputOnly.refusal();
        }
        no_pointer(&error)
    })
}

fn no_pointer(error: &Error) -> Refusal {
    let why = error.to_string();
    let why = why.strip_prefix("foreground_unavailable: ").unwrap_or(&why);
    let detail = format!("the pointer can't be placed on this element: {why}");
    Refusal::new(RefusalCode::ForegroundUnavailable, detail).reason("no_pointer_fallback")
}

fn find(pid: u32, xid: u64, token: &TokenElement) -> Result<((f64, f64), Option<AimedPoint>)> {
    // Refuses empty bounds, whose centre is a corner and not the element.
    element_screen_center(pid, token, Some(xid))?;
    if is_inject_mode() {
        // The control socket may report a content size smaller than the
        // surface it clicks, so the centre is not held to that size.
        return Ok((element_local_center(pid, token, xid)?, None));
    }
    if let Some(gap) = element_pointer_gap(xid) {
        anyhow::bail!("{gap}");
    }
    if let Some(unplaced) = compositor::unplaced_refusal(xid) {
        return Err(unplaced);
    }
    let (x, y) = checked_local_center(pid, token, xid)?;
    let output = window_local_to_output(xid, x.round() as i32, y.round() as i32)?;
    Ok(((x, y), Some(output)))
}

#[cfg(test)]
#[path = "wayland_tests.rs"]
mod tests;
