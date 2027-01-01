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

pub(super) fn place_seat(
    pid: u32,
    xid: u64,
    token: &TokenElement,
) -> Result<(Point, Point, Option<Point>)> {
    let (cx, cy) = element_screen_center(pid, token, Some(xid))?;
    let (window, frame) =
        owner_window_with_origin(xid)?.context("no compositor window geometry")?;
    let relative = |(x, y)| (cx - f64::from(x), cy - f64::from(y));
    Ok((relative(window), (cx, cy), frame.map(relative)))
}

type PlacedPoint = ((f64, f64), Option<AimedPoint>, Option<(i32, i32)>);

/// The centre of an element in its window, and on the output (plus desktop
/// frame) unless the nested compositor's control socket takes window-local
/// points. An element without a verified place, or a pointer that may click
/// there, is refused before the focus or the pointer moves.
pub(super) async fn place(
    pid: u32,
    xid: u64,
    token: TokenElement,
    delivery: DeliveryMode,
) -> Result<PlacedPoint, Refusal> {
    let placed = spawn_blocking(move || find(pid, xid, &token)).await;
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

fn find(pid: u32, xid: u64, token: &TokenElement) -> Result<PlacedPoint> {
    // Refuses empty bounds, whose centre is a corner and not the element.
    element_screen_center(pid, token, Some(xid))?;
    if is_inject_mode() {
        // The control socket may report a content size smaller than the
        // surface it clicks, so the centre is not held to that size.
        return Ok((element_local_center(pid, token, xid)?, None, None));
    }
    if let Some(gap) = element_pointer_gap(xid) {
        anyhow::bail!("{gap}");
    }
    if let Some(unplaced) = compositor::unplaced_refusal(xid) {
        return Err(unplaced);
    }
    let (x, y) = checked_local_center(pid, token, xid)?;
    let (output, frame_point) =
        window_local_to_output_with_frame(xid, x.round() as i32, y.round() as i32)?;
    Ok(((x, y), Some(output), frame_point))
}

#[cfg(test)]
#[path = "wayland_tests.rs"]
mod tests;
