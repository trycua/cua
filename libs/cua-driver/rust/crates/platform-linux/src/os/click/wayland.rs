// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The point where native Wayland's own pointer presses an element.

use crate::{
    atspi::TokenElement,
    input::delivery::{BackgroundUnavailable, DeliveryMode},
    os::element::{checked_local_center, element_local_center, element_screen_center},
    wayland::{
        compositor, element_pointer_gap, is_inject_mode, owner_window_with_origin,
        window_local_to_output_with_frame, AimedPoint,
    },
};
use anyhow::{Context as _, Error, Result};
use cua_driver_core::{
    desktop_state::spawn_blocking,
    os::{Refusal, RefusalCode},
};

type Point = (f64, f64);
type Placement = (Option<Point>, Option<Point>, Option<AimedPoint>);

pub(super) fn aim(xid: u64, local: Point) -> Result<Placement> {
    let (x, y) = super::rounded(local);
    let (aim, frame) = window_local_to_output_with_frame(xid, x, y)?;
    let point = |(x, y)| (f64::from(x), f64::from(y));
    Ok((Some(point(aim.point)), frame.map(point), Some(aim)))
}

/// The centre of an element in its window, and on the output unless the nested
/// compositor's control socket takes window-local points. An element without
/// a verified place, or a pointer that may click there, is refused before the
/// focus or the pointer moves.
pub(super) async fn place(
    pid: u32,
    xid: u64,
    token: TokenElement,
    delivery: DeliveryMode,
    seat: bool,
) -> Result<(Point, Placement), Refusal> {
    let placed = spawn_blocking(move || find(pid, xid, &token, seat)).await;
    if seat {
        return super::worked(placed);
    }
    placed.map_err(Refusal::task)?.map_err(|error| {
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

fn find(pid: u32, xid: u64, token: &TokenElement, seat: bool) -> Result<(Point, Placement)> {
    // Refuses empty bounds, whose centre is a corner and not the element.
    let (cx, cy) = element_screen_center(pid, token, Some(xid))?;
    let screen = Some((cx, cy));
    if seat {
        let (window, frame) =
            owner_window_with_origin(xid)?.context("no compositor window geometry")?;
        let relative = |(x, y)| (cx - f64::from(x), cy - f64::from(y));
        return Ok((relative(window), (screen, frame.map(relative), None)));
    }
    if is_inject_mode() {
        // The control socket may report a content size smaller than the
        // surface it clicks, so the centre is not held to that size.
        let local = element_local_center(pid, token, xid)?;
        return Ok((local, (screen, screen, None)));
    }
    if let Some(gap) = element_pointer_gap(xid) {
        anyhow::bail!("{gap}");
    }
    if let Some(unplaced) = compositor::unplaced_refusal(xid) {
        return Err(unplaced);
    }
    let local = checked_local_center(pid, token, xid)?;
    Ok((local, aim(xid, local)?))
}

#[cfg(test)]
#[path = "wayland_tests.rs"]
mod tests;
