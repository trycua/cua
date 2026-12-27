// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where a call's target is now, and whether it still is what the token saw.

use super::{backend::Native, refuse::input_refusal};
use crate::{
    atspi::{snapshot::CachedElement, TokenElement},
    input::Request,
    registry::ToolState,
};
use cua_driver_core::{
    call::Call,
    desktop_state::spawn_blocking,
    element_token::ResolvedElement,
    os_backend::{BadArgument, Disabled, FocusClick, InputFault, Refusal, Unreachable},
    screen_lock::LockScope,
};

/// Resolve a token element's center in window-local coordinates.
///
/// Returns `(xid, window_local_x, window_local_y)`.
/// Looks up the element's bounds (see [`crate::atspi::token_bounds`]), finds
/// the owning window (via `xid_hint` or the first window for `pid`), then
/// converts screen-absolute → window-local coords via compositor metadata on
/// Wayland or XTranslateCoordinates on X11.
pub(crate) fn resolve_element_local_coords(
    pid: u32,
    token: &TokenElement,
    xid_hint: Option<u64>,
) -> anyhow::Result<(u64, f64, f64)> {
    let (bx, by, bw, bh) = crate::atspi::token_bounds(pid, xid_hint, token)?;
    let screen_cx = bx as f64 + bw as f64 / 2.0;
    let screen_cy = by as f64 + bh as f64 / 2.0;

    let xid = if let Some(x) = xid_hint {
        x
    } else if crate::wayland::is_wayland() {
        crate::wayland::list_windows_dispatch(Some(pid))
            .into_iter()
            .next()
            .map(|window| window.xid)
            .ok_or_else(|| anyhow::anyhow!("No Wayland windows for pid {pid}"))?
    } else {
        crate::x11::list_windows(Some(pid))
            .into_iter()
            .next()
            .map(|w| w.xid)
            .ok_or_else(|| anyhow::anyhow!("No windows for pid {pid}"))?
    };

    if crate::wayland::is_wayland() {
        let (window_x, window_y, window_width, window_height) =
            crate::wayland::window_geometry(xid)
                .ok_or_else(|| anyhow::anyhow!("No Wayland geometry for window {xid}"))?;
        if window_width == 0 || window_height == 0 {
            anyhow::bail!("Wayland window {xid} has no usable geometry");
        }
        return Ok((
            xid,
            screen_cx - window_x as f64,
            screen_cy - window_y as f64,
        ));
    }

    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;
    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let reply = conn
        .translate_coordinates(xid as u32, root, 0, 0)?
        .reply()?;
    let local_x = screen_cx - reply.dst_x as f64;
    let local_y = screen_cy - reply.dst_y as f64;
    Ok((xid, local_x, local_y))
}

/// An element whose AT-SPI extents do not fall inside its own toplevel: GTK4
/// reports empty extents for some widgets (a text view centre resolves to
/// (0,0), the GNOME hot corner), and a real pointer click there would hit
/// whatever is under that screen point. Refused before any input is sent.
#[derive(Debug, thiserror::Error)]
#[error(
    "it resolves to window-local ({:.0}, {:.0}), outside its {}x{} window",
    .local.0, .local.1, .window.0, .window.1
)]
pub(crate) struct ElementBoundsUnusable {
    pub(crate) index: usize,
    local: (f64, f64),
    window: (u32, u32),
}

/// `resolve_element_local_coords` plus the sanity check that the centre lies
/// inside the window it belongs to. Blocking.
pub(crate) fn checked_element_local_coords(
    pid: u32,
    token: &TokenElement,
    xid_hint: Option<u64>,
) -> anyhow::Result<(u64, f64, f64)> {
    let (xid, lx, ly) = resolve_element_local_coords(pid, token, xid_hint)?;
    let (w, h) = if crate::wayland::is_wayland() {
        let (_, _, w, h) = crate::wayland::window_geometry(xid)
            .ok_or_else(|| anyhow::anyhow!("No Wayland geometry for window {xid}"))?;
        (w, h)
    } else {
        use x11rb::protocol::xproto::ConnectionExt as _;
        use x11rb::rust_connection::RustConnection;
        let (conn, _) = RustConnection::connect(None)?;
        let geom = conn.get_geometry(xid as u32)?.reply()?;
        (u32::from(geom.width), u32::from(geom.height))
    };
    if lx < 0.0 || ly < 0.0 || lx >= f64::from(w) || ly >= f64::from(h) {
        return Err(ElementBoundsUnusable {
            index: token.index,
            local: (lx, ly),
            window: (w, h),
        }
        .into());
    }
    Ok((xid, lx, ly))
}

pub(crate) fn element_screen_center(
    pid: u32,
    token: &TokenElement,
    xid: Option<u64>,
) -> anyhow::Result<(f64, f64)> {
    element_screen_center_and_rect(pid, token, xid).map(|(center, _)| center)
}

/// The element's screen centre plus its AT-SPI extents as the overlay's
/// `[x, y, width, height]`, both from one bounds lookup (same screen space).
pub(crate) fn element_screen_center_and_rect(
    pid: u32,
    token: &TokenElement,
    xid: Option<u64>,
) -> anyhow::Result<((f64, f64), [f64; 4])> {
    let bounds = crate::atspi::token_bounds(pid, xid, token)?;
    crate::atspi_bounds::bounds_center_and_rect(bounds)
        .ok_or_else(|| anyhow::anyhow!("element [{}] reports empty screen bounds", token.index))
}

pub(crate) fn window_local_to_screen(xid: u64, x: f64, y: f64) -> anyhow::Result<(f64, f64)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let reply = conn
        .translate_coordinates(xid as u32, root, 0, 0)?
        .reply()?;
    Ok((reply.dst_x as f64 + x, reply.dst_y as f64 + y))
}

/// Convert desktop (screen) coordinates to `xid`'s window-local frame so the
/// rest of the pointer pipeline (which is window-local by contract) is reused.
pub(crate) fn desktop_to_window_local(xid: u64, x: f64, y: f64) -> anyhow::Result<(f64, f64)> {
    // A compositor's own window id is no X11 window: never ask XWayland.
    if let Some(refusal) = crate::wayland::compositor::desktop_frame_refusal(xid) {
        return Err(refusal);
    }
    let (ox, oy) = window_local_to_screen(xid, 0.0, 0.0)?;
    Ok((x - ox, y - oy))
}

/// Screen-absolute center of a window (top-left from translate_coordinates plus
/// half its geometry). Used to position the no-focus-steal scroll over the
/// window's content. Blocking — call inside spawn_blocking.
pub(crate) fn window_screen_center(xid: u64) -> anyhow::Result<(i32, i32)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::ConnectionExt as _;
    use x11rb::rust_connection::RustConnection;

    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let geom = conn.get_geometry(xid as u32)?.reply()?;
    let trans = conn
        .translate_coordinates(xid as u32, root, 0, 0)?
        .reply()?;
    Ok((
        trans.dst_x as i32 + geom.width as i32 / 2,
        trans.dst_y as i32 + geom.height as i32 / 2,
    ))
}

/// The window-local place of a desktop-frame point.
pub(crate) async fn local_point(xid: u64, (x, y): (f64, f64)) -> Result<(f64, f64), Refusal> {
    spawn_blocking(move || desktop_to_window_local(xid, x, y))
        .await
        .map_err(Refusal::task)?
        .map_err(|error| desktop_frame_unmapped(xid, error))
}

/// Screen-absolute place of a window-local point, for the drawn cursor.
pub(crate) async fn screen_point(xid: u64, (x, y): (f64, f64)) -> Option<(f64, f64)> {
    let place = spawn_blocking(move || window_local_to_screen(xid, x, y)).await;
    place.ok()?.ok()
}

pub(crate) fn screenshot_scale(
    state: &ToolState,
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
        let unplaced = window_id.and_then(crate::wayland::compositor::unplaced_refusal);
        unplaced.map_or(missing.into(), input_refusal)
    })
}

pub(crate) fn scope_unproven(tool: &'static str, window: u64, reason: &anyhow::Error) -> Refusal {
    let reason = reason.to_string();
    let why = Unreachable::ScopeUnproven { window, reason };
    InputFault::Element { tool, why }.into()
}

/// Prove from a fresh walk that the token's observed element is still in the
/// token's window, then carry that element to dispatch. `Ok(None)` without a
/// token. Refuses before any dispatch.
pub(crate) async fn prove_token_element(
    pid: u32,
    resolved: &ResolvedElement<CachedElement>,
    tool: &'static str,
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
    let (xid, identity) = (*xid, element.identity.clone());
    spawn_blocking(move || {
        let element = crate::atspi::WindowElement::Identity(identity);
        crate::atspi::require_window_element(pid, xid, element)
    })
    .await
    .unwrap_or_else(|error| Err(anyhow::anyhow!("task error: {error}")))
    .map_err(|error| scope_unproven(tool, xid, &error))?;
    Ok(Some(TokenElement::new(*element_index, element.clone())))
}

/// Re-read the element's AT-SPI state and refuse a disabled one before any
/// cursor or input work. The snapshot's `enabled` can be stale. An object that
/// cannot be read is left to the tool's own stale-token handling.
pub(crate) async fn refuse_if_disabled(
    pid: u32,
    window: Option<u64>,
    token: Option<&TokenElement>,
    tool: &'static str,
) -> Result<(), Refusal> {
    let Some(token) = token else {
        return Ok(());
    };
    let observed = token.observed.clone();
    let enabled = spawn_blocking(move || crate::atspi::element_enabled_observed(&observed)).await;
    if !matches!(enabled, Ok(Ok(Some(false)))) {
        return Ok(());
    }
    let why = Disabled::Element;
    Err(InputFault::Disabled {
        tool,
        pid,
        window,
        why,
    }
    .into())
}

/// A failed desktop-to-window mapping; a coded refusal keeps its structure.
fn desktop_frame_unmapped(xid: u64, error: anyhow::Error) -> Refusal {
    if crate::input::foreground::error_code(&error).is_some() {
        return input_refusal(error);
    }
    Refusal::failed(format!(
        "desktop-frame coordinates could not be mapped into window {xid}: {error}"
    ))
}

#[cfg(test)]
#[test]
fn a_niri_desktop_frame_window_refusal_says_to_drop_the_window() {
    let error = crate::wayland::niri::desktop_frame_window_refusal(31);
    let refused = desktop_frame_unmapped(31, error);
    let Some(InputFault::NoForegroundRoute { way, .. }) = refused.fault() else {
        panic!("{refused:?}");
    };
    assert!(way.starts_with("Drop pid and window_id"));
}

/// The compositor snapshot a desktop-scope action is addressed in. One
/// snapshot converts the action's points, places the overlay and sizes the
/// virtual pointer, so they cannot disagree about the monitor layout.
pub(crate) async fn desktop_input_space() -> anyhow::Result<crate::wayland::DesktopInputSpace> {
    spawn_blocking(|| {
        crate::interaction::admit_lock(LockScope::DesktopInput, None)?;
        if !crate::wayland::is_wayland() {
            return Ok(crate::wayland::DesktopInputSpace::default());
        }
        crate::wayland::DesktopInputSpace::current()
    })
    .await
    .map_err(|error| anyhow::anyhow!("task error: {error}"))?
}

pub(crate) async fn keyboard_window(pid: u32, window: Option<u64>) -> Result<(u32, u64), Refusal> {
    let (pid, xid) = input_window(pid, window).await?;
    super::reach::admit_keys(pid, xid).await?;
    Ok((pid, xid))
}

pub(crate) async fn input_window(
    mut pid: u32,
    xid_opt: Option<u64>,
) -> Result<(u32, u64), Refusal> {
    let xid = match xid_opt {
        Some(x) => x,
        None => {
            let windows = spawn_blocking(move || {
                crate::x11::list_windows(if pid == 0 { None } else { Some(pid) })
            })
            .await
            .unwrap_or_default();
            // pid omitted: the keys go to the active window, like a
            // physical keyboard would, and the action adopts its pid.
            let chosen = if pid == 0 {
                let active = crate::x11::active_window();
                windows
                    .iter()
                    .find(|w| Some(w.xid) == active && w.pid.is_some())
                    .or_else(|| windows.iter().find(|w| w.is_on_screen && w.pid.is_some()))
            } else {
                // The pid's active window, else its largest on-screen
                // toplevel: LibreOffice and GIMP own hidden/utility
                // toplevels that a plain `first()` could pick, and an
                // unmapped window cannot take the virtual keyboard focus.
                let active = crate::x11::active_window();
                windows
                    .iter()
                    .find(|w| Some(w.xid) == active)
                    .or_else(|| {
                        windows
                            .iter()
                            .filter(|w| w.is_on_screen)
                            .max_by_key(|w| u64::from(w.width) * u64::from(w.height))
                    })
                    .or_else(|| windows.first())
            };
            match chosen {
                Some(w) => {
                    if pid == 0 {
                        pid = w.pid.unwrap_or(0);
                    }
                    w.xid
                }
                None => {
                    return Err(BadArgument::NoWindow { pid }.into());
                }
            }
        }
    };
    Ok((pid, xid))
}

/// Click the widget that takes the keys, then make sure the app can take them.
pub(crate) async fn focus_by_pixel(
    os: &Native,
    pid: u32,
    xid: u64,
    point: (f64, f64),
    call: &Call,
) -> Result<(), Refusal> {
    let click = FocusClick {
        pid,
        window_id: Some(xid),
        point,
        parent: call,
        native: false,
    };
    click.send(os, call.delivery.is_foreground()).await?;
    super::reach::admit_keys(pid, xid).await
}

/// `Component.GrabFocus` on the token's element, in a blocking worker.
pub(crate) fn grab_focus(req: Request<'_>, element: &TokenElement) -> anyhow::Result<()> {
    anyhow::ensure!(
        crate::atspi::focus_token(req, element)?,
        "AT-SPI Component.GrabFocus returned false for element {}",
        element.index
    );
    Ok(())
}

/// Map a keyboard tool's PX focus point into the window-local frame the
/// nested compositor clicks in, as the pointer tools map theirs. Screenshot
/// pixels need this session's screenshot of the window, so a point read off
/// no screenshot is refused instead of clicking an arbitrary spot.
pub(crate) fn nested_inject_focus_point(
    state: &ToolState,
    call: &Call,
    pid: u32,
    window_id: u64,
    (x, y): (f64, f64),
) -> Result<(f64, f64), Refusal> {
    if call.desktop_frame {
        return desktop_to_window_local(window_id, x, y)
            .map_err(|error| desktop_frame_unmapped(window_id, error));
    }
    screenshot_scale(state, call, pid, Some(window_id)).map(|scale| (x * scale, y * scale))
}

#[cfg(test)]
#[test]
fn nested_inject_focus_point_maps_screenshot_pixels_or_refuses() {
    let state = ToolState::new();
    let call = Call::default();
    let refusal = nested_inject_focus_point(&state, &call, 41, 9, (387.0, 133.5))
        .expect_err("a point read off no screenshot must not be clicked");
    assert_eq!(stale_code(refusal), "screenshot_context_missing");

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

/// Establish widget-local focus inside a nested-compositor target without
/// changing the compositor's focused toplevel. AX uses Component.GrabFocus;
/// PX sends a private per-surface left click at the requested point, mapped
/// by [`nested_inject_focus_point`].
pub(crate) async fn focus_nested_inject_target(
    state: &ToolState,
    call: &Call,
    pid: u32,
    window_id: u64,
    element: Option<TokenElement>,
    pixel: Option<(f64, f64)>,
) -> Result<(), Refusal> {
    let req = Request::default;
    if let Some(element) = element {
        let index = element.index;
        spawn_blocking(move || grab_focus(req(), &element))
            .await
            .map_err(Refusal::task)?
            .map_err(|error| {
                super::refuse::stale_element("focus", index, &error)
                    .unwrap_or(Refusal::Failed(error))
            })?;
    } else if let Some(pixel) = pixel {
        let (x, y) = nested_inject_focus_point(state, call, pid, window_id, pixel)?;
        spawn_blocking(move || crate::wayland::inject_click(req(), pid, x, y, 1, 1))
            .await
            .map_err(Refusal::task)??;
    }
    Ok(())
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
fn stale_code(refusal: Refusal) -> String {
    let fields = cua_driver_core::protocol::ToolResult::from(refusal).structured_content;
    let code = &fields.unwrap()["code"];
    code.as_str().unwrap().to_owned()
}
