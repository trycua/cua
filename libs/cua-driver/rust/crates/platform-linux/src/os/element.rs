// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where a call's target is now, and whether it still is what the token saw.

use super::{
    budget::foreground_budget,
    refuse::{element_refusal, input_refusal, worked},
};
use crate::{
    atspi::{snapshot::CachedElement, TokenElement},
    input::{action::spawn_blocking_bounded, Request},
    registry::State,
    wayland,
};
use anyhow::Result;
use cua_driver_core::{
    command::Call,
    desktop_state::{spawn_blocking, Window},
    element_token::ResolvedElement,
    os::{Refusal, RefusalCode},
    screen_lock::LockScope,
};

/// Top-left corner on the screen, and size.
type Frame = ((f64, f64), (u32, u32));

const X11_BAD_WINDOW: u8 = 3;
const X11_BAD_DRAWABLE: u8 = 9;

/// True only when an X11 reply error specifically reports that the target
/// window or drawable does not exist (`BadWindow` = 3, `BadDrawable` = 9).
/// Connection failures and other X11 errors stay distinct.
pub(crate) fn is_x11_missing_window_error(error: &x11rb::errors::ReplyError) -> bool {
    matches!(
        error,
        x11rb::errors::ReplyError::X11Error(err)
            if matches!(err.error_code, X11_BAD_WINDOW | X11_BAD_DRAWABLE)
    )
}

fn map_x11_reply_error(xid: u64, error: x11rb::errors::ReplyError) -> anyhow::Error {
    if is_x11_missing_window_error(&error) {
        return Refusal::new(
            RefusalCode::WindowNotFound,
            format!("window_id {xid} no longer exists"),
        )
        .target(None, xid)
        .into();
    }
    error.into()
}

fn x11_frame(xid: u64) -> Result<Frame> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    let window = u32::try_from(xid).map_err(|_| {
        Refusal::new(
            RefusalCode::WindowNotFound,
            format!("window_id {xid} no longer exists"),
        )
        .target(None, xid)
    })?;
    let (conn, screen_num) = x11rb::rust_connection::RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let size = conn.get_geometry(window)?;
    let at = conn
        .translate_coordinates(window, root, 0, 0)?
        .reply()
        .map_err(|err| map_x11_reply_error(xid, err))?;
    let size = size.reply().map_err(|err| map_x11_reply_error(xid, err))?;
    Ok((
        (f64::from(at.dst_x), f64::from(at.dst_y)),
        (u32::from(size.width), u32::from(size.height)),
    ))
}

fn frame(xid: u64) -> Result<Frame> {
    if !wayland::is_wayland() {
        return x11_frame(xid);
    }
    let (x, y, width, height) = wayland::window_geometry(xid).ok_or_else(|| {
        Refusal::new(
            RefusalCode::WindowNotFound,
            format!("window_id {xid} no longer exists (no Wayland geometry)"),
        )
        .target(None, xid)
    })?;
    anyhow::ensure!(
        width > 0 && height > 0,
        "Wayland window {xid} has no usable geometry"
    );
    Ok(((f64::from(x), f64::from(y)), (width, height)))
}

/// The element's centre in the pixels of its window.
pub(crate) fn element_local_center(pid: u32, token: &TokenElement, xid: u64) -> Result<(f64, f64)> {
    local_center_and_size(pid, token, xid).map(|(center, _)| center)
}

type Center = ((f64, f64), (u32, u32));

fn local_center_and_size(pid: u32, token: &TokenElement, xid: u64) -> Result<Center> {
    let (x, y, width, height) = crate::atspi::token_bounds(pid, Some(xid), token)?;
    let ((left, top), size) = frame(xid)?;
    let x = f64::from(x) + f64::from(width) / 2.0 - left;
    let y = f64::from(y) + f64::from(height) / 2.0 - top;
    Ok(((x, y), size))
}

/// An element whose AT-SPI extents do not fall inside its own toplevel: GTK4
/// reports empty extents for some widgets (a text view centre resolves to
/// (0,0), the GNOME hot corner), and a real pointer click there would hit
/// whatever is under that screen point. Refused before any input is sent.
#[derive(Debug, thiserror::Error)]
#[error(
    "element [{index}] resolves to window-local ({:.0}, {:.0}), outside its {}x{} window",
    .local.0, .local.1, .window.0, .window.1
)]
pub(crate) struct ElementBoundsUnusable {
    index: usize,
    local: (f64, f64),
    window: (u32, u32),
}

/// [`element_local_center`], proven to lie inside the window it belongs to.
pub(crate) fn checked_local_center(pid: u32, token: &TokenElement, xid: u64) -> Result<(f64, f64)> {
    let (local, window) = local_center_and_size(pid, token, xid)?;
    let inside = |at: f64, size: u32| (0.0..f64::from(size)).contains(&at);
    if inside(local.0, window.0) && inside(local.1, window.1) {
        return Ok(local);
    }
    let index = token.index;
    Err(ElementBoundsUnusable {
        index,
        local,
        window,
    }
    .into())
}

pub(crate) fn element_screen_center(
    pid: u32,
    token: &TokenElement,
    xid: Option<u64>,
) -> Result<(f64, f64)> {
    let bounds = crate::atspi::token_bounds(pid, xid, token)?;
    let placed = crate::atspi_bounds::bounds_center_and_rect(bounds);
    placed
        .map(|(center, _)| center)
        .ok_or_else(|| anyhow::anyhow!("element [{}] reports empty screen bounds", token.index))
}

pub(crate) fn window_local_to_screen(xid: u64, x: f64, y: f64) -> Result<(f64, f64)> {
    let ((left, top), _) = x11_frame(xid)?;
    Ok((left + x, top + y))
}

pub(crate) fn window_center(xid: u64) -> Result<(f64, f64)> {
    let ((left, top), (width, height)) = frame(xid)?;
    let middle = |size: u32| f64::from(size) / 2.0;
    Ok((left + middle(width), top + middle(height)))
}

/// Convert desktop (screen) coordinates to `xid`'s window-local frame so the
/// rest of the pointer pipeline (which is window-local by contract) is reused.
pub(crate) fn desktop_to_window_local(xid: u64, x: f64, y: f64) -> Result<(f64, f64)> {
    // A compositor's own window id is no X11 window: never ask XWayland.
    if let Some(refusal) = wayland::compositor::desktop_frame_refusal(xid) {
        return Err(refusal);
    }
    let (ox, oy) = window_local_to_screen(xid, 0.0, 0.0)?;
    Ok((x - ox, y - oy))
}

/// The window-local place of a desktop-frame point.
pub(crate) async fn local_point(xid: u64, (x, y): (f64, f64)) -> Result<(f64, f64), Refusal> {
    worked(spawn_blocking(move || desktop_to_window_local(xid, x, y)).await)
}

/// Screen-absolute place of a window-local point, for the drawn cursor.
pub(crate) async fn screen_point(xid: u64, (x, y): (f64, f64)) -> Option<(f64, f64)> {
    let place = spawn_blocking(move || window_local_to_screen(xid, x, y)).await;
    place.ok()?.ok()
}

fn checked_frame_screen_point(
    xid: u64,
    ((left, top), (width, height)): Frame,
    (x, y): (f64, f64),
) -> Result<(f64, f64)> {
    let (ix, iy) = rounded((x, y));
    let (bx, by) = (left.round() as i32, top.round() as i32);
    if !x.is_finite()
        || !y.is_finite()
        || x < 0.0
        || y < 0.0
        || ix < 0
        || iy < 0
        || i64::from(ix) >= i64::from(width)
        || i64::from(iy) >= i64::from(height)
    {
        return Err(crate::input::PointOutsideWindow {
            target_window: xid,
            screen_x: bx.saturating_add(ix),
            screen_y: by.saturating_add(iy),
            window_x: ix,
            window_y: iy,
            bounds: (bx, by, width, height),
        }
        .into());
    }
    Ok((left + x, top + y))
}

/// Screen-absolute place of an X11 window-local point, refusing missing
/// windows with `WindowNotFound` and out-of-bounds coordinates with
/// `PointOutsideWindow`.
pub(crate) async fn checked_x11_screen_point(
    xid: u64,
    point: (f64, f64),
) -> Result<(f64, f64), Refusal> {
    let checked = spawn_blocking(move || -> Result<(f64, f64)> {
        let frame = x11_frame(xid)?;
        checked_frame_screen_point(xid, frame, point)
    })
    .await;
    worked(checked)
}

/// Screen-absolute places of X11 window-local drag waypoints, validating every
/// waypoint against one fresh `x11_frame` read.
pub(crate) async fn checked_x11_screen_points(
    xid: u64,
    points: Vec<(f64, f64)>,
) -> Result<Vec<(f64, f64)>, Refusal> {
    let checked = spawn_blocking(move || -> Result<Vec<(f64, f64)>> {
        let frame = x11_frame(xid)?;
        points
            .into_iter()
            .map(|point| checked_frame_screen_point(xid, frame, point))
            .collect()
    })
    .await;
    worked(checked)
}

pub(crate) fn screenshot_scale(
    state: &State,
    call: &Call,
    pid: u32,
    window_id: Option<u64>,
) -> Result<f64, Refusal> {
    let known = state
        .snapshots
        .screenshot_scale(pid as i32, window_id, call);
    known.map_err(|missing| {
        // A window without a place never has a screenshot: say why instead
        // of asking for the get_window_state read that cannot give one.
        let unplaced = window_id.and_then(wayland::compositor::unplaced_refusal);
        unplaced.map_or(missing.into(), input_refusal)
    })
}

pub(crate) fn scope_unproven(window: u64, why: &anyhow::Error) -> Refusal {
    let detail = format!("nothing proves that the element is in window {window} ({why})");
    Refusal::new(RefusalCode::StaleElementToken, detail)
        .reason("window_scope_unproven")
        .target(None, window)
}

fn token_scope_unproven(index: usize, window: u64, why: &anyhow::Error) -> Refusal {
    if let Some(stale) = super::refuse::stale_element(index, why) {
        return stale.target(None, window);
    }
    scope_unproven(window, why)
}

/// Prove from a fresh walk that the token's observed element is still in the
/// token's window, then carry that element to dispatch. `Ok(None)` without a
/// token. Refuses before any dispatch.
pub(crate) async fn prove_token_element(
    pid: u32,
    resolved: &ResolvedElement<CachedElement>,
) -> Result<Option<TokenElement>, Refusal> {
    let ResolvedElement::Element {
        window_id: xid,
        element_index,
        element,
        ..
    } = resolved
    else {
        return Ok(None);
    };
    let (xid, index, identity) = (*xid, *element_index, element.identity.clone());
    spawn_blocking(move || {
        let element = crate::atspi::WindowElement::Identity(identity);
        crate::atspi::require_window_element(pid, xid, element)
    })
    .await
    .unwrap_or_else(|error| Err(anyhow::anyhow!("task error: {error}")))
    .map_err(|error| token_scope_unproven(index, xid, &error))?;
    Ok(Some(TokenElement::new(*element_index, element.clone())))
}

/// Re-read the element's AT-SPI state and refuse a disabled one before any
/// cursor or input work. The snapshot's `enabled` can be stale. An object that
/// cannot be read is left to the tool's own stale-token handling.
pub(crate) async fn refuse_if_disabled(
    pid: u32,
    window: Option<u64>,
    token: Option<&TokenElement>,
) -> Result<(), Refusal> {
    let Some(token) = token else {
        return Ok(());
    };
    let observed = token.observed.clone();
    let enabled = spawn_blocking(move || crate::atspi::element_enabled_observed(&observed)).await;
    if !matches!(enabled, Ok(Ok(Some(false)))) {
        return Ok(());
    }
    let detail = "the app reports the element as disabled";
    Err(Refusal::new(RefusalCode::ElementDisabled, detail).target(pid, window))
}

/// Validate global points and size the virtual pointer from one layout.
pub(crate) async fn desktop_input_space(
    call: &cua_driver_core::command::Call,
) -> Result<wayland::DesktopInputSpace, Refusal> {
    let named = call.display_id() != "primary";
    let read = spawn_blocking(move || {
        crate::interaction::admit_lock(LockScope::DesktopInput, None)?;
        if !wayland::is_wayland() {
            return Ok(wayland::DesktopInputSpace::default());
        }
        wayland::DesktopInputSpace::for_display(named)
    });
    worked(read.await)
}

/// The window that keys go to, once it may take them.
pub(crate) async fn keyboard_window(pid: u32, window: Option<u64>) -> Result<Window, Refusal> {
    let window = match window {
        Some(id) => Window { pid, id },
        None => active_window().await?,
    };
    super::reach::admit_keys(window.pid, window.id).await?;
    Ok(window)
}

/// Without a pid the keys go to the active window, as a physical keyboard's
/// would, and the action adopts its pid.
async fn active_window() -> Result<Window, Refusal> {
    let find = || {
        let active = crate::x11::active_window();
        let mut windows = crate::x11::list_windows(None);
        windows.retain(|window| window.pid.is_some());
        let mut chosen = windows.iter().find(|window| Some(window.xid) == active);
        chosen = chosen.or_else(|| windows.iter().find(|window| window.is_on_screen));
        let (id, pid) = (chosen?.xid, chosen?.pid?);
        Some(Window { pid, id })
    };
    let found = spawn_blocking(find).await.ok().flatten();
    found.ok_or_else(|| Refusal::new(RefusalCode::WindowNotFound, "no window is active"))
}

/// `Component.GrabFocus` on the token's element, in a blocking worker.
pub(crate) fn grab_focus(req: Request<'_>, element: &TokenElement) -> Result<()> {
    anyhow::ensure!(
        crate::atspi::focus_token(req, element)?,
        "AT-SPI Component.GrabFocus returned false for element {}",
        element.index
    );
    Ok(())
}

/// [`grab_focus`] ahead of the keys.
pub(crate) async fn focus_element(element: TokenElement) -> Result<(), Refusal> {
    let index = Some(element.index);
    let focus = move |req: Request<'_>| grab_focus(req, &element);
    let focused = spawn_blocking_bounded("focus", foreground_budget(1), focus).await;
    focused
        .map_err(Refusal::task)?
        .map_err(|error| element_refusal(index, error))
}

/// Map a keyboard tool's PX focus point into the window-local frame the
/// nested compositor clicks in, as the pointer tools map theirs. Screenshot
/// pixels need this session's screenshot of the window, so a point read off
/// no screenshot is refused instead of clicking an arbitrary spot.
pub(crate) fn nested_inject_focus_point(
    state: &State,
    call: &Call,
    pid: u32,
    window_id: u64,
    (x, y): (f64, f64),
) -> Result<(f64, f64), Refusal> {
    if call.desktop_frame {
        return desktop_to_window_local(window_id, x, y).map_err(input_refusal);
    }
    screenshot_scale(state, call, pid, Some(window_id)).map(|scale| (x * scale, y * scale))
}

#[cfg(test)]
#[test]
fn nested_inject_focus_point_maps_screenshot_pixels_or_refuses() {
    let state = State::new();
    let call = Call::default();
    let refusal = nested_inject_focus_point(&state, &call, 41, 9, (387.0, 133.5))
        .expect_err("a point read off no screenshot must not be clicked");
    assert_eq!(refusal.code(), "screenshot_context_missing");

    // A screenshot downscaled to half the window's size: its pixels are
    // doubled into the window-local frame the compositor clicks in.
    state.snapshots.publish_for_session(
        41,
        9,
        crate::atspi::snapshot::AtspiSnapshot::from_nodes(&[]),
        None,
        Some(2.0),
    );
    assert_eq!(
        nested_inject_focus_point(&state, &call, 41, 9, (387.0, 133.5)).unwrap(),
        (774.0, 267.0)
    );
}

/// Give the focus to the widget at a point of a nested-compositor target,
/// without changing the compositor's focused toplevel: a private per-surface
/// left click, mapped by [`nested_inject_focus_point`].
pub(crate) async fn focus_nested_point(
    state: &State,
    call: &Call,
    pid: u32,
    window_id: u64,
    point: (f64, f64),
) -> Result<(), Refusal> {
    let (x, y) = nested_inject_focus_point(state, call, pid, window_id, point)?;
    let click = move || wayland::inject_click(Request::default(), pid, x, y, 1, 1);
    worked(spawn_blocking(click).await)
}

pub(crate) fn rounded((x, y): (f64, f64)) -> (i32, i32) {
    (x.round() as i32, y.round() as i32)
}

/// The X11 number of a pointer button.
pub(crate) fn parse_mouse_button(name: &str) -> u8 {
    match name {
        "right" => 3,
        "middle" => 2,
        _ => 1,
    }
}

#[cfg(test)]
mod x11_bounds_and_reply_tests {
    use super::*;

    fn x11_reply_err(
        error_kind: x11rb::protocol::ErrorKind,
        error_code: u8,
    ) -> x11rb::errors::ReplyError {
        x11rb::errors::ReplyError::X11Error(x11rb::x11_utils::X11Error {
            error_kind,
            error_code,
            sequence: 1,
            bad_value: 42,
            minor_opcode: 0,
            major_opcode: 14,
            extension_name: None,
            request_name: Some("GetGeometry"),
        })
    }

    #[test]
    fn x11_reply_error_maps_only_bad_window_and_bad_drawable_to_window_not_found() {
        use x11rb::errors::{ConnectionError, ReplyError};
        use x11rb::protocol::ErrorKind;

        for (kind, code) in [
            (ErrorKind::Window, X11_BAD_WINDOW),
            (ErrorKind::Drawable, X11_BAD_DRAWABLE),
        ] {
            let mapped = map_x11_reply_error(42, x11_reply_err(kind, code));
            let refusal = mapped
                .downcast_ref::<Refusal>()
                .expect("BadWindow/BadDrawable must map to Refusal");
            assert_eq!(refusal.code(), "window_not_found");
        }

        // Other X11 errors (e.g. BadMatch) must NOT become WindowNotFound.
        let other = map_x11_reply_error(42, x11_reply_err(ErrorKind::Match, 8));
        assert!(other.downcast_ref::<Refusal>().is_none());
        assert!(other.downcast_ref::<ReplyError>().is_some());

        // Connection errors must NOT collapse into WindowNotFound.
        let conn_err = map_x11_reply_error(
            42,
            ReplyError::ConnectionError(ConnectionError::UnknownError),
        );
        assert!(conn_err.downcast_ref::<Refusal>().is_none());
        assert!(conn_err.downcast_ref::<ReplyError>().is_some());
    }

    #[test]
    fn checked_frame_screen_point_enforces_bounds_without_i32_narrowing() {
        let frame = ((100.0, 200.0), (800, 600));
        assert_eq!(
            checked_frame_screen_point(7, frame, (0.0, 0.0)).unwrap(),
            (100.0, 200.0)
        );
        assert_eq!(
            checked_frame_screen_point(7, frame, (799.0, 599.0)).unwrap(),
            (899.0, 799.0)
        );
        for bad in [(-1.0, 10.0), (10.0, -0.1), (800.0, 10.0), (10.0, 600.0)] {
            let err = checked_frame_screen_point(7, frame, bad).unwrap_err();
            assert!(
                err.is::<crate::input::PointOutsideWindow>(),
                "expected PointOutsideWindow for {bad:?}, got {err:?}"
            );
        }

        // Width/height exceeding i32::MAX must not wrap negative via `as i32`.
        let huge = ((0.0, 0.0), (i32::MAX as u32 + 10, i32::MAX as u32 + 10));
        assert_eq!(
            checked_frame_screen_point(7, huge, (50.0, 60.0)).unwrap(),
            (50.0, 60.0)
        );
    }
}
