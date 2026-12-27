// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where elements are on the screen.

use super::*;

/// Screen bounds of a snapshot-cached element identity: one `GetExtents`
/// round-trip, no tree re-walk. `Err` when the object is gone or does not
/// answer within [`REF_ACTION_BUDGET`]; the caller decides whether to re-walk.
/// The X11 origin lookup runs on the caller's (blocking) thread before the
/// runtime is entered, so no synchronous X11 I/O happens under `block_on`.
pub(crate) fn element_bounds_ref(
    object_ref: &ObjectRef,
    pid: u32,
    xid: u64,
    in_web_content: bool,
) -> Result<(i32, i32, u32, u32)> {
    if in_web_content {
        return Err(anyhow!(
            "web-content bounds need the document origin; re-walk"
        ));
    }
    if crate::wayland::is_wayland() && crate::wayland::niri::is_session() {
        return Err(anyhow!(
            "niri element bounds need the window's frame size check; re-walk"
        ));
    }
    let offset = window_to_screen_offset(pid, xid, None);
    let on_gnome = exact_wayland_origin_required(xid);
    require_exact_origin(offset, xid, on_gnome)?;
    let coord = if offset.is_some() {
        CoordType::Window
    } else {
        CoordType::Screen
    };
    let display = (!crate::wayland::is_wayland())
        .then(x11_display_size)
        .flatten();
    let origin_attested = native_wayland_origin_attested(pid, xid);
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, _) = live_accessible(conn, object_ref).await?;
            let proxies = match call(acc.proxies()).await {
                Some(Ok(proxies)) => proxies,
                Some(Err(e)) => return Err(anyhow!("interface proxies unavailable: {e}")),
                None => return Err(anyhow!("cached element did not answer in time")),
            };
            let component = match call(proxies.component()).await {
                Some(Ok(component)) => component,
                Some(Err(e)) => return Err(anyhow!("Component unavailable: {e}")),
                None => return Err(anyhow!("cached element did not answer in time")),
            };
            let mutter_surface = if on_gnome {
                let toplevel = toplevel_of(conn, &acc).await;
                mutter_origin(pid, xid, toplevel.as_ref()).await
            } else {
                None
            };
            let offset = mutter_surface.or(offset);
            let origin_attested = origin_attested || mutter_surface.is_some();
            if coord == CoordType::Window {
                if let Some(Ok(raw)) = call(component.get_extents(CoordType::Screen)).await {
                    if screen_answer_overrides_window(raw, display, origin_attested) {
                        return project_screen_extents(raw, (0, 0), None)
                            .ok_or_else(|| anyhow!("cached element reports no on-screen extents"));
                    }
                }
            }
            let extents = match call(component.get_extents(coord)).await {
                Some(Ok(extents)) => extents,
                Some(Err(e)) => return Err(anyhow!("getExtents failed: {e}")),
                None => return Err(anyhow!("getExtents did not answer in time")),
            };
            if coord == CoordType::Screen {
                if let Some(bounds) =
                    recover_collapsed_x11_screen_extents_for_window(&component, pid, xid, extents)
                        .await
                {
                    return Ok(bounds);
                }
            }
            project_screen_extents(extents, offset.unwrap_or((0, 0)), None)
                .ok_or_else(|| anyhow!("cached element reports no on-screen extents"))
        },
        || Err(anyhow!("element_bounds (cached element) timed out")),
    )
}

pub(crate) fn get_element_bounds(pid: u32, idx: usize) -> Result<(i32, i32, u32, u32)> {
    if crate::wayland::is_wayland() && crate::wayland::hyprland::is_session() {
        let window = crate::wayland::hyprland::window_for_pid(pid)
            .context("Hyprland bounds require an exact window for multi-window apps")?;
        return get_element_bounds_for_window(pid, window.address, idx);
    }
    element_bounds_by_walk(pid, 0, idx)
}

/// Resolve element `idx` against a fresh walk and read its screen bounds.
/// `xid != 0` walks the caller's window FIRST — the same visiting order (and
/// therefore the same index space) `get_window_state` used for the snapshot
/// the index came from; an application-wide pre-order would number a
/// multi-window app (GIMP's docks, LibreOffice dialogs) differently.
/// Screen bounds a walk resolved are usable for a pointer action only when
/// they have a real size and intersect the display. `display` is `None` when
/// the display size is unknown (Wayland); the size check still applies.
pub(crate) fn walk_bounds_usable(
    bounds: Option<(i32, i32, u32, u32)>,
    display: Option<(u32, u32)>,
) -> Option<(i32, i32, u32, u32)> {
    let (x, y, w, h) = bounds?;
    if w == 0 || h == 0 {
        return None;
    }
    if let Some((dw, dh)) = display {
        let right = i64::from(x) + i64::from(w);
        let bottom = i64::from(y) + i64::from(h);
        if x >= dw as i32 || y >= dh as i32 || right <= 0 || bottom <= 0 {
            return None;
        }
    }
    Some((x, y, w, h))
}

pub(super) fn require_exact_origin(
    offset: Option<(i32, i32)>,
    xid: u64,
    required: bool,
) -> Result<()> {
    if offset.is_none() && required {
        return Err(anyhow!(
            "window {xid} has no exact frame from the GNOME Shell helper"
        ));
    }
    Ok(())
}

pub(super) fn element_bounds_by_walk(
    pid: u32,
    xid: u64,
    idx: usize,
) -> Result<(i32, i32, u32, u32)> {
    // Synchronous X11 lookups stay on the caller's blocking thread, outside
    // the AT-SPI runtime.
    let offset = window_to_screen_offset(pid, xid, None);
    require_exact_origin(offset, xid, exact_wayland_origin_required(xid))?;
    let display = (!crate::wayland::is_wayland())
        .then(x11_display_size)
        .flatten();
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Collected {
                visited,
                scoped_frame,
                ..
            } = collect_visited_bounded(conn, pid, xid, None, None)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let toplevel = scoped_toplevel(&visited, scoped_frame).map(|node| &node.acc);
            let offset = mutter_origin(pid, xid, toplevel).await.or(offset);
            let web_document_origin = web_document_origin_for_visited(&visited, pid, xid, None)
                .await
                .unwrap_or((0, 0));
            let action_nodes: Vec<&Visited> = visited.iter().filter(|v| is_indexable(v)).collect();
            let target = action_nodes
                .get(idx)
                .ok_or_else(|| anyhow!("element {idx} not found"))?;
            gnome_window_bound_element_async(pid, xid, target.frame_ordinal, scoped_frame).await?;
            if !target.has_component {
                return Err(anyhow!("element {idx} exposes no Component interface"));
            }
            let comp = target
                .acc
                .proxies()
                .await
                .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?
                .component()
                .await
                .map_err(|e| anyhow!("Component unavailable: {e}"))?;
            // Prefer WINDOW coords + a deterministic screen offset — fixes GTK4,
            // whose CoordType::Screen collapses every element to (0,0). Fall back to
            // Screen on Wayland / when no X11 window resolves (offset is None).
            match offset {
                Some((ox, oy)) => {
                    let raw = comp
                        .get_extents(CoordType::Window)
                        .await
                        .map_err(|e| anyhow!("getExtents failed: {e}"))?;
                    let document_origin = target.in_web_doc.then_some(web_document_origin);
                    // An unrealized widget (a menu item whose menu is closed)
                    // answers (0,0,0,0) in Window coordinates; projected onto
                    // the window origin that would be a "valid" centre at the
                    // window's top-left corner. Refuse it like the cached
                    // path does.
                    walk_bounds_usable(
                        project_screen_extents(raw, (ox, oy), document_origin),
                        display,
                    )
                    .ok_or_else(|| {
                        anyhow!(
                            "element {idx} ({}) reports no usable on-screen extents                              (raw window extents {raw:?}); it may be inside a closed menu                              or an unmapped page",
                            target.role
                        )
                    })
                }
                None => {
                    let raw = comp
                        .get_extents(CoordType::Screen)
                        .await
                        .map_err(|e| anyhow!("getExtents failed: {e}"))?;
                    let projected = if !target.in_web_doc {
                        recover_collapsed_x11_screen_extents_for_window(&comp, pid, xid, raw).await
                    } else {
                        None
                    }
                    .or_else(|| project_screen_extents(raw, (0, 0), None));
                    walk_bounds_usable(projected, display).ok_or_else(|| {
                        anyhow!(
                            "element {idx} ({}) reports no usable on-screen extents                                  (raw screen extents {raw:?})",
                            target.role
                        )
                    })
                }
            }
        },
        || {
            Err(anyhow!(
                "get_element_bounds timed out for pid {pid} (app unresponsive to AT-SPI)"
            ))
        },
    )
}

pub(crate) fn get_element_bounds_for_window(
    pid: u32,
    xid: u64,
    idx: usize,
) -> Result<(i32, i32, u32, u32)> {
    if !crate::wayland::is_wayland() || !crate::wayland::hyprland::is_session() {
        return element_bounds_by_walk(pid, xid, idx);
    }
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Collected {
                visited,
                scoped_frame,
                ..
            } = collect_visited_bounded(conn, pid, xid, None, None)
                .await?
                .context("no AT-SPI application")?;
            let scope =
                scoped_frame.context("Hyprland accessibility window identity is unproven")?;
            let target = visited
                .iter()
                .filter(|v| is_indexable(v))
                .nth(idx)
                .context("element no longer exists")?;
            if target.frame_ordinal != scope {
                return Err(anyhow!("element does not belong to the requested window"));
            }
            element_bounds_for_visited(&visited, pid, xid, Some(scope))
                .await
                .0
                .into_iter()
                .find(|(index, ..)| *index == idx)
                .map(|(_, x, y, w, h)| (x, y, w, h))
                .context("element has no compositor-attested screen bounds")
        },
        || Err(anyhow!("Hyprland element bounds timed out")),
    )
}

/// Real on-screen origin (root-relative top-left) of an X11 window, or `None`
/// if it can't be resolved. Mirrors `list_windows`' geometry path.
/// Size of the X11 display, for sanity-checking screen extents.
pub(super) fn x11_display_size() -> Option<(u32, u32)> {
    use x11rb::connection::Connection as _;
    use x11rb::rust_connection::RustConnection;
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let screen = &conn.setup().roots[screen_num];
    Some((
        u32::from(screen.width_in_pixels),
        u32::from(screen.height_in_pixels),
    ))
}

/// Whether a `CoordType::Screen` answer can be used as is. GTK 4.6 (Ubuntu
/// 22.04) reports correct Screen extents while its `CoordType::Window`
/// extents are relative to the *outer* X11 window (shadow included), so the
/// `_GTK_FRAME_EXTENTS` reconstruction lands (left, top) px too far; newer
/// GTK4 instead collapses Screen extents to (0,0). Trust a Screen answer when
/// it is neither that sentinel nor off the display.
pub(crate) fn screen_extents_trusted(
    raw: (i32, i32, i32, i32),
    display: Option<(u32, u32)>,
) -> bool {
    let (x, y, w, h) = raw;
    if !crate::snapshot_queries::plausible_raw_extents(raw) || (x == 0 && y == 0) {
        return false;
    }
    match display {
        Some((dw, dh)) => x < dw as i32 && y < dh as i32 && x + w > 0 && y + h > 0,
        None => true,
    }
}

/// Whether a `CoordType::Screen` answer may override the Window-relative
/// reconstruction. GTK3 on native Wayland reports window-local values as
/// `Screen` (no display bounds exist to reject them), so a compositor-attested
/// native client's origin plus `Window` extents must win. XWayland clients
/// report true screen extents and are never attested.
pub(super) fn screen_answer_overrides_window(
    raw: (i32, i32, i32, i32),
    display: Option<(u32, u32)>,
    native_origin_attested: bool,
) -> bool {
    !native_origin_attested && screen_extents_trusted(raw, display)
}

/// True only when the compositor identifies this exact client (nonzero
/// window id `xid` AND `pid`) as native Wayland, not XWayland, with an origin.
/// Hyprland reports XWayland per client; under niri an X11 client belongs to
/// xwayland-satellite's pid, so a matching pid on a placed niri window is a
/// native client. The nested cua-compositor runs no XWayland, so a window
/// listed for this process whose origin the compositor reports is native.
/// Missing, mismatched, or unreported clients fail closed, so
/// `Screen` extents keep winning, which is correct for XWayland GTK and
/// LibreOffice. Performs blocking compositor IPC: async callers must use
/// `bounded_blocking`.
pub(super) fn native_wayland_origin_attested(pid: u32, xid: u64) -> bool {
    xid != 0
        && crate::wayland::is_wayland()
        && if crate::wayland::is_inject_mode() {
            crate::wayland::window_was_listed_for_pid(pid, xid)
                && crate::wayland::inject_accessibility_offset(pid).is_some()
        } else if crate::wayland::hyprland::is_session() {
            crate::wayland::hyprland::native_client_attested(xid, pid)
        } else {
            crate::wayland::niri::is_session()
                && crate::wayland::niri::window_for_id(xid)
                    .is_ok_and(|window| window.pid == Some(pid) && window.placement.is_ok())
        }
}

pub(crate) fn x11_window_origin(xid: u64) -> Option<(i32, i32)> {
    x11_window_geometry(xid).map(|(x, y, _, _)| (x, y))
}

pub(crate) fn x11_window_geometry(xid: u64) -> Option<(i32, i32, i32, i32)> {
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;

    let window = u32::try_from(xid).ok()?;
    let (conn, _) = RustConnection::connect(None).ok()?;
    let geom = conn.get_geometry(window).ok()?.reply().ok()?;
    let trans = conn
        .translate_coordinates(window, geom.root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    Some((
        trans.dst_x as i32,
        trans.dst_y as i32,
        i32::from(geom.width),
        i32::from(geom.height),
    ))
}

pub(super) fn x11_top_level_geometry(xid: u64) -> Option<(i32, i32, i32, i32)> {
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;

    let (conn, _) = RustConnection::connect(None).ok()?;
    let mut window = u32::try_from(xid).ok()?;
    loop {
        let tree = conn.query_tree(window).ok()?.reply().ok()?;
        if tree.parent == tree.root || tree.parent == x11rb::NONE {
            break;
        }
        window = tree.parent;
    }
    let geom = conn.get_geometry(window).ok()?.reply().ok()?;
    Some((
        i32::from(geom.x),
        i32::from(geom.y),
        i32::from(geom.width),
        i32::from(geom.height),
    ))
}

/// Read the GTK4 client-side-decoration shadow inset from the X11
/// `_GTK_FRAME_EXTENTS` property (`CARDINAL[4]` = left, right, top, bottom).
///
/// A GTK4 window is an outer X11 window whose *visible content* starts `left`
/// px in and `top` px down — the rest is the invisible CSD shadow. AT-SPI
/// `CoordType::Window` coordinates are relative to that content origin, so
/// reconstructing true screen coords needs this inset added to the X11 window
/// origin. Returns `None` (treated as no inset, i.e. `(0,0)`) for non-GTK /
/// server-side-decorated windows that don't set the property — which is also
/// how we tell GTK4-CSD apart from everyone else.
pub(super) fn gtk_frame_extents(xid: u64) -> Option<(i32, i32)> {
    use x11rb::protocol::xproto::*;
    use x11rb::rust_connection::RustConnection;

    let (conn, _) = RustConnection::connect(None).ok()?;
    // only_if_exists=true → atom is 0 when no client ever set the property.
    let atom = conn
        .intern_atom(true, b"_GTK_FRAME_EXTENTS")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if atom == 0 {
        return None;
    }
    let reply = conn
        .get_property(
            false,
            u32::try_from(xid).ok()?,
            atom,
            AtomEnum::CARDINAL,
            0,
            4,
        )
        .ok()?
        .reply()
        .ok()?;
    let vals: Vec<u32> = reply.value32()?.collect();
    parse_gtk_frame_extents(&vals)
}

/// Parse a `_GTK_FRAME_EXTENTS` `CARDINAL[4]` (`[left, right, top, bottom]`) into
/// the `(left, top)` shadow inset. `None` when fewer than 4 values (property
/// absent or malformed). Split out from [`gtk_frame_extents`] so the index
/// mapping (left = `[0]`, top = `[2]`, *not* `[1]`/`[3]`) is unit-tested without
/// an X server.
pub(super) fn parse_gtk_frame_extents(vals: &[u32]) -> Option<(i32, i32)> {
    if vals.len() < 4 {
        return None;
    }
    Some((vals[0] as i32, vals[2] as i32))
}

/// Additive screen-coordinate offset that turns an element's
/// `CoordType::Window` extents into true screen coordinates:
/// `screen = x11_window_origin + _GTK_FRAME_EXTENTS.(left,top) + window_xy`.
///
/// AT-SPI `CoordType::Window` coords are relative to the toolkit's *content*
/// toplevel. The content's screen position is the X11 window's root-relative
/// origin plus the GTK4 CSD shadow inset (`_GTK_FRAME_EXTENTS`). This is
/// deterministic and replaces the old frame-(0,0)-detection heuristic; it fixes
/// GTK4, whose `CoordType::Screen` collapses *every* element to (0,0) so a
/// constant offset could never separate them (GNOME/gtk a11y rework, issues
/// #1564 / #1739) — `CoordType::Window` returns the distinct per-widget offsets
/// instead.
///
/// **Gated on `_GTK_FRAME_EXTENTS` presence**: only GTK toolkits set that
/// property (for CSD), and only GTK's Screen extents are unreliable. Non-GTK
/// toolkits (Qt, etc.) have no such property *and* report correct Screen
/// extents, so we return `None` for them — callers keep the unchanged Screen
/// path and the WINDOW reconstruction can never regress a toolkit that was
/// already correct. Also returns `None` on native Wayland (clients may not
/// query screen origins, by design) or when no X11 window resolves.
pub(super) fn window_to_screen_offset(
    pid: u32,
    xid: u64,
    title: Option<&str>,
) -> Option<(i32, i32)> {
    if crate::wayland::is_wayland() {
        if crate::wayland::hyprland::is_session() {
            // Never promote toolkit-local coordinates or a stale PID origin
            // to screen coordinates when native target geometry is missing.
            let window = if xid != 0 {
                crate::wayland::hyprland::window_for_address(xid)
            } else {
                crate::wayland::hyprland::window_for_pid(pid)
            }?;
            return (window.pid == pid).then_some((window.x, window.y));
        }
        if crate::wayland::niri::is_session() {
            // Only a placed floating niri window has an origin. A tiled one
            // has none, and no observed or default origin may stand in.
            let window = if xid != 0 {
                crate::wayland::niri::window_for_id(xid).ok()
            } else {
                crate::wayland::niri::window_for_pid(pid)
            }?;
            let placed = window.placement.ok()?;
            return (window.pid == Some(pid)).then_some((placed.rect.x, placed.rect.y));
        }
        // Native Wayland: clients can't query a window's screen origin, and
        // AT-SPI CoordType::Screen collapses to (0,0) on Mutter. The bundled
        // `org.cua.WinRects` GNOME Shell extension supplies the window's screen
        // origin (`meta_window.get_frame_rect()`); combined with the per-widget
        // CoordType::Window coords (which GTK4 reports correctly on Wayland too)
        // this reconstructs real screen coords — the GNOME analogue of the X11
        // `_GTK_FRAME_EXTENTS` path below. `None` (no extension) keeps the
        // legacy Screen path (still (0,0), but no worse than before).
        let authoritative = authoritative_wayland_origin(pid, xid, title);
        // AT-SPI discovery can only guess a native Wayland origin when the
        // compositor exposes no geometry. Keep that observation as the final
        // fallback so stale default placement cannot override Sway IPC or a
        // shell helper's authoritative frame.
        return wayland_window_origin(
            authoritative,
            || crate::wayland::observed_window_origin(pid),
            crate::wayland::shell_helper::available,
        );
    }
    let win_xid = x11_bounds_window(pid, xid)?;
    // `?` here is the GTK gate: no _GTK_FRAME_EXTENTS → non-GTK toolkit → keep
    // the legacy Screen path (which those toolkits report correctly).
    let (fl, ft) = gtk_frame_extents(win_xid)?;
    let (ox, oy) = x11_window_origin(win_xid)?;
    Some((ox + fl, oy + ft))
}

/// Resolve a native Wayland window origin from compositor-owned metadata.
/// These sources are authoritative over AT-SPI's observed frame location,
/// which can remain at a toolkit default after Sway places the real window.
pub(super) fn authoritative_wayland_origin(
    pid: u32,
    xid: u64,
    title: Option<&str>,
) -> Option<(i32, i32)> {
    if !crate::wayland::is_wayland() {
        return None;
    }
    use crate::wayland::{shell_helper, window_tree};
    if let Some(origin) = crate::wayland::inject_accessibility_offset(pid) {
        return Some(origin);
    }
    let tree = window_tree::snapshot();
    let windows = tree.as_deref().unwrap_or_default();
    window_tree::by_pid(windows, pid)
        .or_else(|| windows.iter().find(|w| xid != 0 && w.id == xid))
        .map(|w| (w.x, w.y))
        .or_else(|| {
            (xid != 0 && tree.is_some())
                .then(|| crate::wayland::window_geometry(xid))
                .flatten()
                .map(|(x, y, _, _)| (x, y))
        })
        .or_else(|| shell_helper::window_origin(pid, xid))
        .or_else(|| window_tree::by_title(windows, title?).map(|w| (w.x, w.y)))
}

pub(super) fn prefer_authoritative_wayland_origin(
    authoritative: Option<(i32, i32)>,
    observed: Option<(i32, i32)>,
) -> Option<(i32, i32)> {
    authoritative.or(observed)
}

/// [`prefer_authoritative_wayland_origin`] for one window's element geometry.
/// The observation is keyed by PID alone, so it may be a sibling window's
/// origin. An attested GNOME Shell helper reports every window's exact frame;
/// when it has none for this window, the observation must not stand in.
pub(super) fn wayland_window_origin(
    authoritative: Option<(i32, i32)>,
    observed: impl FnOnce() -> Option<(i32, i32)>,
    shell_reports_exact_frames: impl FnOnce() -> bool,
) -> Option<(i32, i32)> {
    if authoritative.is_some() || shell_reports_exact_frames() {
        return authoritative;
    }
    observed()
}

/// A window-bound geometry query that must refuse instead of falling back to
/// `CoordType::Screen`: the attested GNOME Shell helper reports exact frames,
/// and Mutter's Screen extents are not screen coordinates.
pub(super) fn exact_wayland_origin_required(xid: u64) -> bool {
    xid != 0
        && crate::wayland::is_wayland()
        && !crate::wayland::hyprland::is_session()
        && crate::wayland::shell_helper::available()
}

pub(super) fn combine_wayland_content_offsets(
    compositor: Option<(i32, i32)>,
    document: Option<(i32, i32)>,
    document_is_separate: bool,
) -> Option<(i32, i32)> {
    if !document_is_separate {
        // Chromium descendants' CoordType::Window extents are already rooted
        // below the document accessible. Adding that document's own (x,y)
        // double-counts its renderer inset. WebKitGTK exports page content on
        // a distinct WebProcess bus, so only that bridge needs the extra hop.
        return compositor;
    }
    match (compositor, document) {
        (Some((cx, cy)), Some((dx, dy))) => Some((cx + dx, cy + dy)),
        (Some(offset), None) | (None, Some(offset)) => Some(offset),
        (None, None) => None,
    }
}

pub(super) fn hyprland_document_top_inset(
    target: (u64, u32),
    window: Option<(u64, u32, u32, u32)>,
    document: (i32, i32, i32, i32),
) -> Option<i32> {
    let (address, pid, window_width, window_height) = window?;
    let (x, y, width, height) = document;
    if target.0 == 0 || target != (address, pid) || x != 0 || y < 0 || width <= 0 || height <= 0 {
        return None;
    }
    let top = i64::from(window_height) - i64::from(height);
    // A full-width embedded document can omit GTK's CSD header from its
    // WINDOW origin. Reject partial panes and gaps larger than a title bar.
    if (i64::from(window_width) - i64::from(width)).abs() > 4 || !(1..=128).contains(&top) {
        return None;
    }
    Some(y.max(top as i32))
}

pub(super) fn select_web_document<T>(
    candidates: impl Iterator<Item = (T, usize, bool)>,
    require_web_process_bus: bool,
) -> Option<T> {
    candidates
        .filter(|(_, _, on_web_process_bus)| !require_web_process_bus || *on_web_process_bus)
        .min_by_key(|(_, depth, _)| *depth)
        .map(|(document, _, _)| document)
}

/// Offset of embedded web content inside a captured Wayland toplevel.
/// Compositor decorations and toolkit document offsets are independent and
/// therefore additive: choosing one or the other leaves WebKit controls one
/// title bar away from the pixels shown to the caller.
pub(super) async fn web_document_origin_for_visited(
    visited: &[Visited<'_>],
    pid: u32,
    xid: u64,
    scoped_frame: Option<usize>,
) -> Option<(i32, i32)> {
    if !crate::wayland::is_wayland() {
        return None;
    }
    use crate::wayland::window_tree::{by_pid, Surface};
    let tree = crate::wayland::sway_ipc::list_windows();
    let sway_window = tree.as_deref().and_then(|windows| by_pid(windows, pid));
    let compositor = sway_window.and_then(|window| match window.surface {
        Surface::Sway { content } => Some(content),
        _ => None,
    });
    let web_view = visited
        .iter()
        .filter(|node| scoped_frame.is_none_or(|scope| node.frame_ordinal == scope))
        .find_map(|node| node.web_view);
    let document_is_separate = web_view.is_some();
    if let Some(view) = web_view {
        if bounded_blocking(move || exact_wayland_origin_required(xid)).await? {
            let toplevel = top_level_component_node(visited, scoped_frame)?;
            let toplevel = extents_in(&toplevel.acc, CoordType::Screen).await?;
            let shifts = web_view_shifts(visited, scoped_frame).await;
            return web_view_origin(*shifts.get(&view)?, toplevel);
        }
    }
    // Only a correlated AX frame proves these document dimensions belong to
    // the named client; an application-wide walk could select a sibling.
    let hyprland_window = if document_is_separate
        && scoped_frame.is_some()
        && xid != 0
        && crate::wayland::hyprland::is_session()
    {
        crate::wayland::hyprland::accessibility_window(xid, pid)
            .map(|window| (window.address, window.pid, window.width, window.height))
    } else {
        None
    };
    // Hyprland's inferred inset must use dimensions from the WebProcess whose
    // descendants receive that inset, not a shallower application-bus document.
    let document = select_web_document(
        visited
            .iter()
            .filter(|node| scoped_frame.is_none_or(|scope| node.frame_ordinal == scope))
            .filter(|node| node.has_component)
            .filter(|node| is_document_role(&node.role) || node.in_web_doc)
            .map(|node| (node, node.depth, node.web_view.is_some())),
        hyprland_window.is_some(),
    );
    let document = if let Some(document) = document {
        match call(document.acc.proxies()).await {
            Some(Ok(proxies)) => match call(proxies.component()).await {
                Some(Ok(component)) => match call(component.get_extents(CoordType::Window)).await {
                    Some(Ok((x, y, width, height))) if x >= 0 && y >= 0 => {
                        tracing::debug!(
                            "Wayland web document extents: target={xid:#x} pid={pid} document=({x},{y},{width},{height}) hyprland={hyprland_window:?}"
                        );
                        let inferred_top = match (compositor, sway_window) {
                            (Some((_, 0)), Some(window))
                                if width > 0
                                    && height > 0
                                    && (i64::from(window.width) - i64::from(width)).abs() <= 4
                                    && i64::from(window.height) > i64::from(height) =>
                            {
                                (i64::from(window.height) - i64::from(height))
                                    .min(i64::from(i32::MAX)) as i32
                            }
                            _ => 0,
                        };
                        let top = hyprland_document_top_inset(
                            (xid, pid),
                            hyprland_window,
                            (x, y, width, height),
                        )
                        .unwrap_or(y.max(inferred_top));
                        Some((x, top))
                    }
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        }
    } else {
        None
    };
    let combined = combine_wayland_content_offsets(compositor, document, document_is_separate);
    tracing::debug!(
        "Wayland web content offset: compositor={compositor:?} document={document:?} separate_process={document_is_separate} combined={combined:?}"
    );
    combined
}

pub(super) fn screen_extent_rebase(
    x11_window: (i32, i32, i32, i32),
    accessible_frame_extents: (i32, i32, i32, i32),
    top_level: Option<(i32, i32, i32, i32)>,
) -> Option<(i32, i32)> {
    if !crate::snapshot_queries::plausible_raw_extents(accessible_frame_extents) {
        return None;
    }
    let (frame_x, frame_y, _, _) = accessible_frame_extents;
    // Chromium's broken "Screen" provider is rooted at the renderer-local
    // origin. A legitimate screen provider may differ from the X11 client
    // origin by title-bar/CSD extents; rebasing that small decoration delta
    // would move otherwise-correct GTK coordinates off their controls.
    // A frame whose size differs from the target X11 window belongs to
    // another window (or is in DIPs under a device scale), so it is not
    // this window's renderer origin.
    if top_level == Some(accessible_frame_extents)
        || (accessible_frame_extents.2, accessible_frame_extents.3) != (x11_window.2, x11_window.3)
    {
        return None;
    }
    if frame_x.abs() <= 2 && frame_y.abs() <= 2 {
        Some((x11_window.0 - frame_x, x11_window.1 - frame_y))
    } else {
        None
    }
}

pub(super) fn top_level_component_node<'a, 'b>(
    visited: &'a [Visited<'b>],
    scoped_frame: Option<usize>,
) -> Option<&'a Visited<'b>> {
    visited.iter().find(|node| {
        scoped_frame.is_none_or(|scope| node.frame_ordinal == scope)
            && node.has_component
            && matches!(
                node.role.to_ascii_lowercase().as_str(),
                "frame" | "window" | "dialog" | "alert" | "file chooser"
            )
    })
}

pub(super) fn x11_bounds_window(pid: u32, xid: u64) -> Option<u64> {
    // Guard `xid == 0`: `x11_window_origin(0)` would resolve the root window to
    // `(0, 0)` instead of `None`. Fall back to the pid's first window.
    if xid != 0 {
        Some(xid)
    } else {
        crate::x11::list_windows(Some(pid)).first().map(|w| w.xid)
    }
}

pub(super) fn x11_collapsed_screen_fallback(pid: u32, xid: u64) -> Option<X11WindowFallback> {
    let win_xid = x11_bounds_window(pid, xid)?;
    let client_origin = x11_window_origin(win_xid)?;
    let top_level_origin = x11_top_level_geometry(win_xid).map(|(x, y, _, _)| (x, y));
    Some(X11WindowFallback {
        client_origin,
        top_level_origin,
        window_frame_origin: None,
        frame_screen_collapsed: false,
    })
}

/// Recover screen bounds from `CoordType::Window` on X11 when `raw_screen`
/// collapsed onto `(0, 0, w, h)` (for example GTK4 under a WM without
/// `_GTK_FRAME_EXTENTS` such as Openbox).
pub(super) async fn recover_collapsed_x11_screen_extents(
    component: &atspi::proxy::component::ComponentProxy<'_>,
    raw_screen: (i32, i32, i32, i32),
    fallback: Option<X11WindowFallback>,
) -> Option<(i32, i32, u32, u32)> {
    let fallback = fallback?;
    if !is_collapsed_screen_origin(raw_screen) {
        return None;
    }
    let raw_window = call(component.get_extents(CoordType::Window)).await?.ok()?;
    resolve_collapsed_x11_screen_extents(raw_screen, raw_window, fallback)
}

pub(super) async fn recover_collapsed_x11_screen_extents_for_window(
    component: &atspi::proxy::component::ComponentProxy<'_>,
    pid: u32,
    xid: u64,
    raw_screen: (i32, i32, i32, i32),
) -> Option<(i32, i32, u32, u32)> {
    if crate::wayland::is_wayland() || !is_collapsed_screen_origin(raw_screen) {
        return None;
    }
    let fallback = bounded_blocking(move || x11_collapsed_screen_fallback(pid, xid))
        .await
        .flatten();
    recover_collapsed_x11_screen_extents(component, raw_screen, fallback).await
}

/// Maximum display scale accepted when inferring Chromium/Electron web-content
/// scaling on KWin/Wayland (400%, an exact multiple of 1/120).
pub(super) const MAX_WEB_CONTENT_SCALE: f64 = 4.0;

/// Minimum logical width and height (in pixels) of the enclosing view before a
/// document-to-view ratio can be treated as a display scale.
pub(super) const MIN_WEB_CONTENT_VIEW_PX: i32 = 16;

/// The display scale at which a page is reported larger than the `view` that
/// shows it. Chromium on Wayland gives its window and controls in logical
/// pixels but web content in physical ones, and a page's `document` fills its
/// view. `None` when the page isn't larger than its view by one of Wayland's
/// scales, which are multiples of 1/120, or when the extents are implausible,
/// have negative origins, are smaller than [`MIN_WEB_CONTENT_VIEW_PX`], or
/// imply a scale above [`MAX_WEB_CONTENT_SCALE`].
pub(super) fn web_content_scale(
    view: (i32, i32, i32, i32),
    document: (i32, i32, i32, i32),
) -> Option<f64> {
    if view.0 < 0 || view.1 < 0 || document.0 < 0 || document.1 < 0 {
        return None;
    }
    screen_web_content_scale(view, document)
}

/// [`web_content_scale`] from screen positions, which are negative where a
/// window is partly off the screen's left or top edge.
pub(super) fn screen_web_content_scale(
    view: (i32, i32, i32, i32),
    document: (i32, i32, i32, i32),
) -> Option<f64> {
    if !crate::snapshot_queries::plausible_raw_extents(view)
        || !crate::snapshot_queries::plausible_raw_extents(document)
        || view.2 < MIN_WEB_CONTENT_VIEW_PX
        || view.3 < MIN_WEB_CONTENT_VIEW_PX
    {
        return None;
    }
    let rounding = [
        (view.0, document.0),
        (view.1, document.1),
        (view.2, document.2),
        (view.3, document.3),
    ]
    .iter()
    .all(|(logical, physical)| logical.abs_diff(*physical) <= 1);
    if rounding {
        return None;
    }
    // The longer side has the least rounding in it.
    let (logical, physical) = if view.2 >= view.3 {
        (view.2, document.2)
    } else {
        (view.3, document.3)
    };
    let scale = (f64::from(physical) / f64::from(logical) * 120.0).round() / 120.0;
    if !scale.is_finite() || scale <= 1.0 || scale > MAX_WEB_CONTENT_SCALE {
        return None;
    }
    let fits = |logical: i32, physical: i32| {
        (f64::from(physical) / scale - f64::from(logical)).abs() <= 1.0
    };
    (fits(view.0, document.0)
        && fits(view.1, document.1)
        && fits(view.2, document.2)
        && fits(view.3, document.3))
    .then_some(scale)
}

pub(super) fn unscale_extents(
    (x, y, w, h): (i32, i32, i32, i32),
    scale: f64,
) -> Option<(i32, i32, i32, i32)> {
    if !crate::snapshot_queries::plausible_raw_extents((x, y, w, h))
        || !scale.is_finite()
        || scale <= 1.0
        || scale > MAX_WEB_CONTENT_SCALE
    {
        return None;
    }
    let logical = |value: i32| -> Option<i32> {
        let scaled = (f64::from(value) / scale).round();
        if !scaled.is_finite() || !(f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&scaled) {
            return None;
        }
        Some(scaled as i32)
    };
    Some((logical(x)?, logical(y)?, logical(w)?, logical(h)?))
}

pub(super) fn project_scaled_screen_extents(
    raw: (i32, i32, i32, i32),
    scale: Option<f64>,
    offset: (i32, i32),
    document_origin: Option<(i32, i32)>,
) -> Option<(i32, i32, u32, u32)> {
    // Reject unrealized-widget sentinels before unscaling so values such as
    // `(-32768, -32768, ..)` cannot shrink inside the plausible range;
    // `project_screen_extents` still checks the unscaled size (`w <= 1 || h <= 1`).
    if !crate::snapshot_queries::plausible_raw_extents(raw) {
        return None;
    }
    let raw = match scale {
        Some(scale) => unscale_extents(raw, scale)?,
        None => raw,
    };
    project_screen_extents(raw, offset, document_origin)
}

pub(super) fn web_content_scale_allowed(
    attested: bool,
    xid: u64,
    scoped_frame: Option<usize>,
) -> bool {
    attested && xid != 0 && scoped_frame.is_some()
}

/// [`web_content_scale`] of the scoped window's visible pages. Only for windows
/// on KWin with an attested [`KwinOrigin`], whose frame is then known to be in
/// logical pixels; unattested or revoked windows stay on the unscaled path.
pub(super) async fn web_content_scale_for_visited(
    visited: &[Visited<'_>],
    xid: u64,
    scoped_frame: Option<usize>,
    attested: bool,
    coord: CoordType,
) -> Option<f64> {
    use crate::wayland::kwin_capture;
    if !web_content_scale_allowed(attested, xid, scoped_frame) {
        return None;
    }
    let scope = scoped_frame?;
    if !bounded_blocking(move || {
        kwin_capture::knows_window(xid) && kwin_capture::popup_owner(xid).is_none()
    })
    .await
    .unwrap_or(false)
    {
        return None;
    }
    // One surface has one scale, and its largest visible page has the least rounding.
    let mut largest = None;
    for node in visited.iter().filter(|node| {
        node.frame_ordinal == scope
            && node.showing
            && node.has_component
            && !node.in_web_doc
            && is_web_document_role(&node.role)
    }) {
        let Some(extents) = extents_in(&node.acc, coord).await else {
            continue;
        };
        if !crate::snapshot_queries::plausible_raw_extents(extents)
            || (coord == CoordType::Window && (extents.0 < 0 || extents.1 < 0))
        {
            continue;
        }
        let size = i64::from(extents.2) * i64::from(extents.3);
        if largest.is_none_or(|(_, _, most)| size > most) {
            largest = Some((node, extents, size));
        }
    }
    let (document, extents, _) = largest?;
    let view = RawObjectRef::from_atspi(&call(document.acc.parent()).await?.ok()?)?;
    if document.object_ref.bus.is_empty()
        || view.name != document.object_ref.bus
        || view.path.ends_with("/null")
    {
        return None;
    }
    let conn = shared_connection().await.ok()?;
    let view = call(accessible_for(conn, &view)).await?.ok()?;
    let view = extents_in(&view, coord).await?;
    let scale = match coord {
        CoordType::Screen => screen_web_content_scale(view, extents),
        _ => web_content_scale(view, extents),
    }?;
    tracing::debug!("element bounds: web content is reported at {scale} times its size");
    Some(scale)
}

pub(super) async fn window_extents(acc: &AccessibleProxy<'_>) -> Option<(i32, i32, i32, i32)> {
    extents_in(acc, CoordType::Window).await
}

/// `acc`'s bounds in `coord`. An object without a `Component` interface answers
/// `GetExtents` with a D-Bus error, which reads as `None`.
pub(super) async fn extents_in(
    acc: &AccessibleProxy<'_>,
    coord: CoordType,
) -> Option<(i32, i32, i32, i32)> {
    let component = interface_of::<ComponentProxy<'_>>(acc).await?;
    call(component.get_extents(coord)).await?.ok()
}

pub(super) fn project_screen_extents(
    (x, y, w, h): (i32, i32, i32, i32),
    (offset_x, offset_y): (i32, i32),
    document_origin: Option<(i32, i32)>,
) -> Option<(i32, i32, u32, u32)> {
    // Reject unrealized-widget sentinels before applying any offsets.
    if !crate::snapshot_queries::plausible_raw_extents((x, y, w, h)) {
        return None;
    }
    let (document_x, document_y) = document_origin.unwrap_or((0, 0));
    let projected_x = x.checked_add(offset_x)?.checked_add(document_x)?;
    let projected_y = y.checked_add(offset_y)?.checked_add(document_y)?;
    Some((projected_x, projected_y, w as u32, h as u32))
}

pub(super) fn scoped_component_nodes<'a, T>(
    nodes: &'a [T],
    scoped_frame: Option<usize>,
    component: impl Fn(&T) -> (usize, bool) + 'a,
) -> impl Iterator<Item = (usize, &'a T)> + 'a {
    // Filter after enumeration: public element indices belong to the whole app.
    nodes.iter().enumerate().filter(move |(_, node)| {
        let (frame, has_component) = component(node);
        has_component && scoped_frame.is_none_or(|scope| scope == frame)
    })
}

/// Screen-coordinate bounds for the exact visited sequence rendered into the
/// current snapshot. Nodes without a usable Component interface, or whose
/// extents query fails/times out, are omitted rather than borrowing another
/// live traversal's ordinal.
///
/// GTK4 caveat: GTK4's AT-SPI bridge returns `GetExtents(Screen)` as `(0,0)`
/// for every element (issue #1564 / the #1739 a11y rework), so a screen query
/// is useless. Instead we query `CoordType::Window` (which GTK4 *does* report
/// correctly, per-widget) and add a deterministic screen offset — the X11
/// window origin plus the GTK4 CSD shadow inset from `_GTK_FRAME_EXTENTS` (see
/// [`window_to_screen_offset`]). For GTK3/Qt the inset is absent, so the
/// offset is just the X11 origin and the result matches the old screen path.
///
/// Returns `(element_index, x, y, width, height)` tuples.
pub(super) async fn element_bounds_for_visited(
    visited: &[Visited<'_>],
    pid: u32,
    xid: u64,
    scoped_frame: Option<usize>,
) -> (Vec<(usize, i32, i32, u32, u32)>, bool, Option<String>) {
    let (bounds, _display, complete, suppressed) =
        element_and_display_bounds(visited, pid, xid, scoped_frame, false).await;
    (bounds, complete, suppressed)
}

/// Screen extents of the display-only rows (`WindowObservation`s) are what a
/// text-only model needs to aim a hover at a label or a hot zone that has no
/// index. They are measured in the same pass and with the same projection as
/// the indexed elements, keyed by the display row's ordinal.
pub(super) type DisplayBounds = Vec<(usize, i32, i32, u32, u32)>;

/// What KWin attests about where a window is. With a `scale`, the client reports
/// all its extents that many times too large.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum KwinOrigin {
    /// Where the surface starts that the client's Window extents are in.
    Surface {
        origin: (i32, i32),
        scale: Option<f64>,
    },
    /// That the client's own Screen extents are right.
    Screen { scale: Option<f64> },
}

/// The scoped window's [`KwinOrigin`]. `None` when KWin capture is disabled or
/// denied by the portal, for popups, for PID mismatches, for unattested windows,
/// or for a frame KWin's geometry does not explain; those keep the general path.
pub(super) async fn kwin_origin(
    visited: &[Visited<'_>],
    pid: u32,
    xid: u64,
    scoped_frame: Option<usize>,
) -> Option<KwinOrigin> {
    use crate::wayland::kwin_capture;
    if pid == 0 || xid == 0 || !crate::wayland::is_wayland() {
        return None;
    }
    let root = scoped_toplevel(visited, scoped_frame)?;
    if !kwin_capture::listed(xid) || kwin_capture::popup_owner(xid).is_some() {
        return None;
    }
    // `knows_window` checks `kwin_access::allowed()`, which may query the
    // portal permission store synchronously when its 1s cache expires.
    if !bounded_blocking(move || kwin_capture::knows_window(xid))
        .await
        .unwrap_or(false)
    {
        return None;
    }
    let frame = extents_in(&root.acc, CoordType::Screen).await?;
    bounded_blocking(move || {
        if !kwin_capture::knows_window(xid) || kwin_capture::popup_owner(xid).is_some() {
            return None;
        }
        let windows = kwin_capture::list_windows().ok()?;
        let gate = KwinSurfaceGate {
            allowed: kwin_capture::knows_window(xid),
            is_popup: kwin_capture::popup_owner(xid).is_some(),
            native_wayland: kwin_capture::is_native_wayland(xid),
        };
        let placement = || kwin_capture::placement(xid);
        if gate.native_wayland {
            resolve_kwin_native_surface(&windows, pid, xid, frame, placement, gate).map(|origin| {
                KwinOrigin::Surface {
                    origin,
                    scale: None,
                }
            })
        } else {
            let display_scale = || {
                crate::wayland::logical_layout::largest_scale()
                    .ok()
                    .flatten()
            };
            resolve_kwin_xwayland_client(&windows, pid, xid, frame, placement, display_scale, gate)
        }
    })
    .await
    .flatten()
}

/// What turns the Window extents of each web view into Screen ones.
///
/// WebKit answers both from the same rectangle, translated once for the whole
/// view, but its Screen answer costs a synchronous call to the UI process. So
/// the view's topmost node is asked for both and the others only for Window.
/// A view whose two answers are not a plain translation has no entry.
pub(super) async fn web_view_shifts(
    visited: &[Visited<'_>],
    scoped_frame: Option<usize>,
) -> HashMap<u64, (i32, i32)> {
    let mut shifts = HashMap::new();
    let mut asked = HashSet::new();
    for node in visited {
        let in_scope = scoped_frame.is_none_or(|scope| scope == node.frame_ordinal);
        let Some(view) = node.web_view.filter(|_| in_scope && node.has_component) else {
            continue;
        };
        if !asked.insert(view) {
            continue;
        }
        let (screen, window) = tokio::join!(
            extents_in(&node.acc, CoordType::Screen),
            extents_in(&node.acc, CoordType::Window)
        );
        if let Some(shift) = screen.zip(window).and_then(|(s, w)| translation(w, s)) {
            shifts.insert(view, shift);
        }
    }
    shifts
}

/// The offset from one rectangle to the other, if they are the same size.
pub(super) fn translation(
    from: (i32, i32, i32, i32),
    to: (i32, i32, i32, i32),
) -> Option<(i32, i32)> {
    if (from.2, from.3) != (to.2, to.3) || from.2 <= 0 || from.3 <= 0 {
        return None;
    }
    Some((to.0.checked_sub(from.0)?, to.1.checked_sub(from.1)?))
}

/// Where a web view is in its toplevel, from its entry in [`web_view_shifts`] and
/// the toplevel's Screen extents. A page's Window extents start at the view, not
/// at the toplevel like those of the widgets around it, so a GNOME window's
/// origin (see [`mutter_origin`]) leaves out the shadow and header bar the client
/// draws around the page.
pub(super) fn web_view_origin(
    shift: (i32, i32),
    toplevel: (i32, i32, i32, i32),
) -> Option<(i32, i32)> {
    Some((
        shift.0.checked_sub(toplevel.0)?,
        shift.1.checked_sub(toplevel.1)?,
    ))
}

/// What to add to a node's Window extents for its `wanted` ones, or `None` to
/// ask for `wanted` itself. A view's own scroll bars are outside its page and
/// answer Window like Screen, so the page's offset is not theirs.
pub(super) fn window_shift(
    role: &str,
    web_view: Option<u64>,
    wanted: CoordType,
    shifts: &HashMap<u64, (i32, i32)>,
) -> Option<(i32, i32)> {
    if wanted != CoordType::Screen || role.eq_ignore_ascii_case("scroll bar") {
        return None;
    }
    shifts.get(&web_view?).copied()
}

pub(super) async fn element_and_display_bounds(
    visited: &[Visited<'_>],
    pid: u32,
    xid: u64,
    scoped_frame: Option<usize>,
    include_display: bool,
) -> (
    Vec<(usize, i32, i32, u32, u32)>,
    DisplayBounds,
    bool,
    Option<String>,
) {
    // Query WINDOW-relative extents and add a deterministic screen offset
    // (X11 window origin + GTK4 CSD inset). This fixes GTK4 — whose
    // CoordType::Screen reports every element at (0,0) — by using the
    // distinct per-widget WINDOW coords instead. On Wayland / when no X11
    // window resolves, `offset` is None and we keep the legacy Screen path
    // so non-X11 behaviour is unchanged.
    let window_title = visited.iter().find_map(|node| {
        (scoped_frame.is_none_or(|scope| node.frame_ordinal == scope)
            && matches!(
                node.role.to_ascii_lowercase().as_str(),
                "frame" | "window" | "dialog" | "alert" | "file chooser"
            ))
        .then_some(node.name.as_str())
    });
    // Wayland's `window_to_screen_offset` path never touches X11 (it reads
    // compositor IPC / AT-SPI state instead), so only the X11 branch risks an
    // un-timed blocking round-trip; still route both through `bounded_blocking`
    // so this single call site can't stall the walk past its budget (#42).
    let window_title_owned = window_title.map(str::to_owned);
    let offset =
        bounded_blocking(move || window_to_screen_offset(pid, xid, window_title_owned.as_deref()))
            .await
            .flatten();
    let (kwin_surface, screen_client, client_scale) =
        match kwin_origin(visited, pid, xid, scoped_frame).await {
            Some(KwinOrigin::Surface { origin, scale }) => (Some(origin), false, scale),
            Some(KwinOrigin::Screen { scale }) => (None, true, scale),
            None => (None, false, None),
        };
    let mutter_surface = mutter_origin(
        pid,
        xid,
        scoped_toplevel(visited, scoped_frame).map(|node| &node.acc),
    )
    .await;
    let offset = kwin_surface.or(mutter_surface).or(offset);
    if crate::wayland::is_wayland()
        && (crate::wayland::hyprland::is_session() || crate::wayland::niri::is_session())
        && (offset.is_none() || scoped_frame.is_none())
    {
        return (
            Vec::new(),
            Vec::new(),
            true,
            Some("the compositor window origin could not be proven; element frames are omitted. Use element_token clicks instead of pixel coordinates.".into()),
        );
    }
    if offset.is_none()
        && bounded_blocking(move || exact_wayland_origin_required(xid))
            .await
            .unwrap_or(true)
    {
        return (
            Vec::new(),
            Vec::new(),
            true,
            Some("the compositor window origin could not be proven; element frames are omitted. Use element_token clicks instead of pixel coordinates.".into()),
        );
    }
    if !window_scope_proven_async(pid, xid, scoped_frame).await {
        return (
            Vec::new(),
            Vec::new(),
            true,
            Some("the window scope could not be proven; element frames are omitted. Use element_token clicks instead of pixel coordinates.".into()),
        );
    }
    let coord = if offset.is_some() {
        CoordType::Window
    } else {
        CoordType::Screen
    };
    let display = if crate::wayland::is_wayland() {
        None
    } else {
        bounded_blocking(x11_display_size).await.flatten()
    };
    // Chromium on X11 labels its component extents as Screen while
    // returning coordinates relative to the renderer frame. Rebase
    // those values by comparing the top-level accessible frame with
    // the actual X11 window origin. Correct screen-coordinate providers
    // produce a zero delta; Chromium's local (0,0) frame produces the
    // required window-origin delta. GTK's explicit Window-coordinate
    // path above remains authoritative when available.
    let top_level_frame = top_level_component_node(visited, scoped_frame);
    let (x11_window, top_level, accessible_frame, screen_rebase) =
        if offset.is_none() && !crate::wayland::is_wayland() && xid != 0 {
            let x11_window = bounded_blocking(move || x11_window_geometry(xid))
                .await
                .flatten();
            let top_level = bounded_blocking(move || x11_top_level_geometry(xid))
                .await
                .flatten();
            let accessible_frame = match (x11_window, top_level_frame) {
                (Some(_), Some(frame)) => extents_in(&frame.acc, CoordType::Screen).await,
                _ => None,
            };
            let screen_rebase = match (x11_window, accessible_frame) {
                (Some(window), Some(frame)) => screen_extent_rebase(window, frame, top_level),
                _ => None,
            };
            (x11_window, top_level, accessible_frame, screen_rebase)
        } else {
            (None, None, None, None)
        };
    // Renderer bridges can expose Window coordinates relative to an internal
    // frame whose origin is not (0,0) (Chromium commonly reports a negative
    // title-bar offset). Normalize that frame to the compositor window origin
    // before adding the screen offset. Native GTK reports (0,0), so this is a
    // no-op there.
    let window_frame_extents = if offset.is_some() {
        match top_level_frame {
            Some(frame) => window_extents(&frame.acc).await,
            None => None,
        }
    } else {
        None
    };
    let window_frame_extents = match client_scale {
        Some(scale) => window_frame_extents.and_then(|extents| unscale_extents(extents, scale)),
        None => window_frame_extents,
    };
    let window_frame_origin = window_frame_extents.map(|(x, y, _, _)| (x, y));
    // GTK4 on X11 without `_GTK_FRAME_EXTENTS` (for example under Openbox, which
    // does not advertise that hint) stays on `CoordType::Screen` even though
    // `GetExtents(Screen)` returns `(0, 0, w, h)` for every widget. Recover
    // those elements from `CoordType::Window` plus the verified client origin
    // instead of shifting every control onto `(window_x, window_y)`.
    let collapsed_x11_fallback =
        match x11_window.and_then(|window| collapsed_x11_window_origin(window, accessible_frame)) {
            Some((client_origin, frame_screen_collapsed)) => {
                let collapsed_frame_origin = match top_level_frame {
                    Some(frame) => window_extents(&frame.acc).await.map(|(x, y, _, _)| (x, y)),
                    None => None,
                };
                Some(X11WindowFallback {
                    client_origin,
                    top_level_origin: top_level.map(|(x, y, _, _)| (x, y)),
                    window_frame_origin: collapsed_frame_origin,
                    frame_screen_collapsed,
                })
            }
            None => None,
        };
    // niri's origin is its window geometry. A toolkit's Window extents start
    // there only when its frame is that size: GTK 3 measures from its
    // client-side shadow, Chromium from its resize margins, and where the
    // window starts inside such a frame is not on the bus. Publish no frames
    // rather than shifted ones.
    if crate::wayland::is_wayland() && crate::wayland::niri::is_session() {
        let window = bounded_blocking(move || {
            if xid != 0 {
                crate::wayland::niri::window_for_id(xid).ok()
            } else {
                crate::wayland::niri::window_for_pid(pid)
            }
        })
        .await
        .flatten();
        let window_size = window
            .and_then(|window| window.placement.ok())
            .map(|placed| (placed.rect.width, placed.rect.height));
        if !niri_frame_fits(window_frame_extents, window_size) {
            tracing::debug!(
                "element bounds: niri window {xid} is {window_size:?} but its accessible frame \
                 is {window_frame_extents:?}; publishing no frames"
            );
            return (
                Vec::new(),
                Vec::new(),
                true,
                Some(
                    "the toolkit frame includes client-side decoration margins and does not match niri's window size, so shifted element frames were not published. Use element_token clicks; to get frames, set niri's prefer-no-csd window rule for this app and re-read.".into(),
                ),
            );
        }
    }
    // Add compositor decorations and the embedded document origin for web
    // descendants only. Electron commonly contributes zero for both; WebKitGTK
    // under Sway needs the sum.
    let web_document_origin = if offset.is_some() {
        let origin = web_document_origin_for_visited(visited, pid, xid, scoped_frame).await;
        let scale = client_scale.unwrap_or(1.0);
        let logical = |value: i32| (f64::from(value) / scale).round() as i32;
        origin.map(|(x, y)| (logical(x), logical(y)))
    } else {
        None
    };
    let (offset_x, offset_y) = rebase_renderer_window_offset(
        offset.or(screen_rebase).unwrap_or((0, 0)),
        window_frame_origin,
    );
    if let Some((ox, oy)) = offset {
        tracing::debug!("element bounds: WINDOW coords + screen offset ({ox},{oy})");
    } else if let Some((ox, oy)) = screen_rebase {
        tracing::debug!("element bounds: SCREEN coords + X11 frame rebase ({ox},{oy})");
    }

    let mut action_nodes: Vec<&Visited> = visited.iter().filter(|v| is_indexable(v)).collect();
    let action_count = action_nodes.len();
    if include_display {
        // The rows `render` shows without an index, in the same order.
        action_nodes.extend(visited.iter().filter(|v| {
            scoped_frame.is_none_or(|frame| frame == v.frame_ordinal)
                && !is_indexable(v)
                && !v.name.is_empty()
                && v.showing
        }));
    }
    // Hard wall-clock budget for the whole collection: on pathological
    // trees individual D-Bus calls each burn up to CALL_TIMEOUT (geany's
    // unrealized nodes did exactly that). Return whatever was collected
    // in time, but do not impose an index-based node cap: a cap silently
    // stripped frames from valid controls later in renderer trees and
    // made PX targeting depend on DOM order.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(20).min(remaining_budget());
    // Bounds are independent read-only queries. Overlap a bounded number of
    // calls instead of serializing thousands of unrealized menu components.
    // Preserve original indices, all extents checks, and per-call timeouts.
    let origin_attested = kwin_surface.is_some()
        || mutter_surface.is_some()
        || bounded_blocking(move || native_wayland_origin_attested(pid, xid))
            .await
            .unwrap_or(false);
    // Under a scale, Chromium's Window extents for a page on X11 are its physical
    // screen position less the frame's logical one. Its Screen extents are sound.
    let web_coord = if screen_client {
        CoordType::Screen
    } else {
        coord
    };
    let attested = kwin_surface.is_some() || screen_client;
    let web_scale = if attested && client_scale.is_none() {
        within_half_budget(web_content_scale_for_visited(
            visited,
            xid,
            scoped_frame,
            attested,
            web_coord,
        ))
        .await
        .flatten()
    } else {
        None
    };
    let shifts = if coord == CoordType::Screen || screen_client {
        web_view_shifts(visited, scoped_frame).await
    } else {
        HashMap::new()
    };
    let shifts = &shifts;
    let queries = scoped_component_nodes(&action_nodes, scoped_frame, |node| {
        (node.frame_ordinal, node.has_component)
    })
    .map(|(idx, node)| async move {
        let in_web_content = node.in_web_doc || is_web_document_role(&node.role);
        let scale = client_scale.or(web_scale.filter(|_| in_web_content));
        let on_screen = screen_client && (in_web_content || client_scale.is_some());
        let comp = interface_of::<ComponentProxy<'_>>(&node.acc).await?;
        let comp = &comp;
        let extents = |wanted| async move {
            let Some((dx, dy)) = window_shift(&node.role, node.web_view, wanted, shifts) else {
                return call(comp.get_extents(wanted)).await?.ok();
            };
            let (x, y, w, h) = call(comp.get_extents(CoordType::Window)).await?.ok()?;
            Some((x.checked_add(dx)?, y.checked_add(dy)?, w, h))
        };
        // A trustworthy Screen answer wins over the Window reconstruction
        // (see `screen_extents_trusted`); web content keeps its document
        // origin path.
        if coord == CoordType::Window && !node.in_web_doc && scale.is_none() && !on_screen {
            if let Some(raw) = extents(CoordType::Screen).await {
                if screen_answer_overrides_window(raw, display, origin_attested) {
                    return project_screen_extents(raw, (0, 0), None).map(|bounds| (idx, bounds));
                }
            }
        }
        let (coord, offset) = if on_screen {
            (web_coord, (0, 0))
        } else {
            (coord, (offset_x, offset_y))
        };
        if let Some(raw) = extents(coord).await {
            if coord == CoordType::Screen && !node.in_web_doc && scale.is_none() {
                if let Some(bounds) =
                    recover_collapsed_x11_screen_extents(comp, raw, collapsed_x11_fallback).await
                {
                    return Some((idx, bounds));
                }
            }
            let document_origin = if node.in_web_doc && !on_screen {
                web_document_origin
            } else {
                None
            };
            return project_scaled_screen_extents(raw, scale, offset, document_origin)
                .map(|bounds| (idx, bounds));
        }
        None
    });
    let collected = crate::snapshot_queries::collect_indexed(queries, deadline).await;
    let complete = tokio::time::Instant::now() < deadline;
    if !complete {
        tracing::debug!(
            "snapshot bounds: time budget exhausted; returning {} bound(s)",
            collected.len()
        );
    }
    let (mut actions, mut display) = (Vec::new(), Vec::new());
    for (idx, (x, y, w, h)) in collected {
        if idx < action_count {
            actions.push((idx, x, y, w, h));
        } else {
            display.push((idx - action_count, x, y, w, h));
        }
    }
    (actions, display, complete, None)
}

#[cfg(test)]
mod web_content_scale_tests {
    use super::{
        project_scaled_screen_extents, screen_web_content_scale, unscale_extents,
        web_content_scale, web_content_scale_allowed, web_content_scale_for_visited,
        MAX_WEB_CONTENT_SCALE, MIN_WEB_CONTENT_VIEW_PX,
    };

    #[test]
    fn a_page_reported_in_physical_pixels_gives_the_display_scale() {
        // Chromium 159 and Electron 39 at 125%.
        assert_eq!(
            web_content_scale((16, 97, 668, 371), (20, 121, 835, 464)),
            Some(1.25)
        );
        assert_eq!(
            web_content_scale((0, 29, 600, 371), (0, 36, 750, 464)),
            Some(1.25)
        );
        // 1.1 is 132/120; the sizes alone would give 1.1002.
        assert_eq!(
            web_content_scale((0, 0, 1897, 900), (0, 0, 2087, 990)),
            Some(1.1)
        );
        assert_eq!(
            web_content_scale((0, 0, 300, 700), (0, 0, 600, 1400)),
            Some(2.0)
        );
        assert_eq!(
            unscale_extents((50, 86, 250, 75), 1.25),
            Some((40, 69, 200, 60))
        );
    }

    #[test]
    fn a_window_partly_off_the_screen_still_gives_the_display_scale() {
        // Chromium and Electron 39 under XWayland at 125%, 23 pixels past the
        // left edge.
        for (view, document) in [
            ((-24, 106, 670, 373), (-30, 132, 838, 467)),
            ((-24, 309, 600, 371), (-30, 386, 750, 464)),
        ] {
            assert_eq!(screen_web_content_scale(view, document), Some(1.25));
            // A position in the window's own surface can't be negative.
            assert_eq!(web_content_scale(view, document), None);
        }
    }

    #[test]
    fn a_page_that_does_not_fill_its_view_at_one_scale_is_left_alone() {
        let view = (16, 97, 668, 371);
        for document in [
            view,
            // Within rounding of the same size.
            (16, 97, 669, 372),
            // A page as tall as its content.
            (16, 97, 668, 2400),
            // The right size in the wrong place, and the reverse.
            (16, 97, 835, 464),
            (20, 121, 835, 480),
            (20, 121, 0, 0),
            // Smaller than its view.
            (8, 49, 334, 186),
        ] {
            assert_eq!(web_content_scale(view, document), None, "{document:?}");
        }
        // A pixel of rounding is most of 1% in a small view.
        assert_eq!(
            web_content_scale((16, 97, 100, 80), (16, 97, 101, 81)),
            None
        );
        assert_eq!(
            web_content_scale((16, 97, 371, 668), (16, 97, 371, 2400)),
            None
        );
        assert_eq!(web_content_scale((0, 0, 0, 0), (0, 0, 835, 464)), None);
    }

    #[test]
    fn web_content_scale_rejects_tiny_huge_negative_and_sentinel_extents() {
        // Boundary acceptance at the minimum view size and maximum scale.
        assert_eq!(
            web_content_scale(
                (0, 0, MIN_WEB_CONTENT_VIEW_PX, MIN_WEB_CONTENT_VIEW_PX),
                (
                    0,
                    0,
                    MIN_WEB_CONTENT_VIEW_PX * 2,
                    MIN_WEB_CONTENT_VIEW_PX * 2
                ),
            ),
            Some(2.0)
        );
        assert_eq!(
            web_content_scale((0, 0, 120, 120), (0, 0, 480, 480)),
            Some(MAX_WEB_CONTENT_SCALE)
        );

        for (view, document) in [
            // Tiny views cannot reliably infer a scale.
            ((0, 0, 1, 1), (0, 0, 800, 600)),
            ((0, 0, 1, 1), (0, 0, 2, 2)),
            (
                (0, 0, MIN_WEB_CONTENT_VIEW_PX - 1, 100),
                (0, 0, (MIN_WEB_CONTENT_VIEW_PX - 1) * 2, 200),
            ),
            (
                (0, 0, 100, MIN_WEB_CONTENT_VIEW_PX - 1),
                (0, 0, 200, (MIN_WEB_CONTENT_VIEW_PX - 1) * 2),
            ),
            // Implied scale above MAX_WEB_CONTENT_SCALE (481/120, 5.0, huge).
            ((0, 0, 120, 120), (0, 0, 481, 481)),
            ((0, 0, 300, 200), (0, 0, 1500, 1000)),
            ((0, 0, 16, 16), (0, 0, i32::MAX, i32::MAX)),
            // Negative origins and unrealized-widget sentinels.
            ((-1, 0, 600, 400), (-2, 0, 1200, 800)),
            ((0, -1, 600, 400), (0, -2, 1200, 800)),
            ((-16384, -16384, 600, 400), (-32768, -32768, 1200, 800)),
            ((0, 0, 600, 400), (i32::MIN, 0, 1200, 800)),
            ((i32::MIN, 0, 600, 400), (0, 0, 1200, 800)),
        ] {
            assert_eq!(
                web_content_scale(view, document),
                None,
                "view={view:?} document={document:?}"
            );
        }
    }

    #[test]
    fn unscale_extents_rejects_invalid_scales_and_sentinels() {
        for bad_scale in [
            0.0,
            -0.0,
            -1.0,
            -2.5,
            0.5,
            1.0 - f64::EPSILON,
            1.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            MAX_WEB_CONTENT_SCALE + 0.01,
            100.0,
        ] {
            assert_eq!(
                unscale_extents((50, 86, 250, 75), bad_scale),
                None,
                "scale={bad_scale:?}"
            );
        }
        assert_eq!(
            unscale_extents((40, 80, 200, 60), MAX_WEB_CONTENT_SCALE),
            Some((10, 20, 50, 15))
        );
        assert_eq!(
            unscale_extents((-16384, -16384, 100, 100), 2.0),
            Some((-8192, -8192, 50, 50))
        );
        assert_eq!(
            unscale_extents((i32::MAX, i32::MAX, 100, 100), 2.0),
            Some((1_073_741_824, 1_073_741_824, 50, 50))
        );
    }

    #[test]
    fn project_scaled_screen_extents_rejects_sentinels_before_unscaling() {
        for sentinel in [
            (-32768, -32768, 100, 100),
            (-16385, 0, 100, 100),
            (0, -16385, 100, 100),
            (i32::MIN, 0, 100, 100),
            (0, i32::MIN, 100, 100),
        ] {
            assert_eq!(
                unscale_extents(sentinel, 2.0),
                None,
                "sentinel={sentinel:?}"
            );
            assert_eq!(
                project_scaled_screen_extents(sentinel, Some(2.0), (100, 200), None),
                None,
                "sentinel={sentinel:?}"
            );
        }
        // Still rejects extents whose size shrinks to <= 1 after unscaling.
        assert_eq!(
            project_scaled_screen_extents((10, 20, 2, 2), Some(2.0), (0, 0), None),
            None
        );
        // Invalid scale fails closed instead of passing unscaled coordinates through.
        assert_eq!(
            project_scaled_screen_extents((50, 86, 250, 75), Some(f64::NAN), (0, 0), None),
            None
        );
        assert_eq!(
            project_scaled_screen_extents((50, 86, 250, 75), Some(1.0), (0, 0), None),
            None
        );
        // Valid scaled and unscaled extents project with the supplied offset.
        assert_eq!(
            project_scaled_screen_extents((50, 86, 250, 75), Some(1.25), (100, 200), None),
            Some((140, 269, 200, 60))
        );
        assert_eq!(
            project_scaled_screen_extents((50, 86, 250, 75), None, (100, 200), None),
            Some((150, 286, 250, 75))
        );
    }

    #[tokio::test]
    async fn web_content_scale_requires_attested_kwin_surface() {
        assert!(!web_content_scale_allowed(false, 0xE000_0001, Some(0)));
        assert!(!web_content_scale_allowed(true, 0, Some(0)));
        assert!(!web_content_scale_allowed(true, 0xE000_0001, None));
        assert!(web_content_scale_allowed(true, 0xE000_0001, Some(0)));
        assert_eq!(
            web_content_scale_for_visited(
                &[],
                0xE000_0001,
                Some(0),
                false,
                atspi::CoordType::Window
            )
            .await,
            None
        );
        assert_eq!(
            web_content_scale_for_visited(&[], 0, Some(0), true, atspi::CoordType::Window).await,
            None
        );
        assert_eq!(
            web_content_scale_for_visited(&[], 0xE000_0001, None, true, atspi::CoordType::Window)
                .await,
            None
        );
    }
}

#[cfg(test)]
mod walk_bounds_tests {
    use super::walk_bounds_usable;

    #[test]
    fn degenerate_window_origin_is_rejected() {
        // A closed menu item projects (0,0,0,0) onto the window origin.
        assert_eq!(
            walk_bounds_usable(Some((40, 60, 0, 0)), Some((1920, 1080))),
            None
        );
        assert_eq!(walk_bounds_usable(None, Some((1920, 1080))), None);
    }

    #[test]
    fn off_screen_bounds_are_rejected() {
        assert_eq!(
            walk_bounds_usable(Some((2000, 10, 50, 20)), Some((1920, 1080))),
            None
        );
        assert_eq!(
            walk_bounds_usable(Some((-80, 10, 50, 20)), Some((1920, 1080))),
            None
        );
    }

    #[test]
    fn real_bounds_pass_through() {
        assert_eq!(
            walk_bounds_usable(Some((100, 200, 80, 24)), Some((1920, 1080))),
            Some((100, 200, 80, 24))
        );
        assert_eq!(
            walk_bounds_usable(Some((100, 200, 80, 24)), None),
            Some((100, 200, 80, 24))
        );
    }
}

#[cfg(test)]
mod screen_extents_tests {
    use super::screen_extents_trusted;

    #[test]
    fn trusts_plausible_on_screen_extents() {
        assert!(screen_extents_trusted(
            (70, 110, 848, 433),
            Some((1920, 1080))
        ));
        assert!(screen_extents_trusted(
            (76, 1045, 43, 32),
            Some((1920, 1080))
        ));
    }

    #[test]
    fn rejects_sentinels_and_off_screen_answers() {
        // GTK4 (newer a11y) collapses every element to the origin.
        assert!(!screen_extents_trusted((0, 0, 100, 20), Some((1920, 1080))));
        // Unrealized widgets report INT_MIN.
        assert!(!screen_extents_trusted(
            (i32::MIN, i32::MIN, 1, 1),
            Some((1920, 1080))
        ));
        // Entirely off the display.
        assert!(!screen_extents_trusted(
            (2000, 10, 40, 20),
            Some((1920, 1080))
        ));
        assert!(!screen_extents_trusted(
            (-500, 10, 40, 20),
            Some((1920, 1080))
        ));
    }
}

#[cfg(test)]
mod screen_override_tests {
    use super::{
        project_screen_extents, screen_answer_overrides_window, translation, web_view_origin,
    };

    #[test]
    fn attested_origin_rejects_window_local_screen_answer() {
        // GTK3 on Hyprland reports window-local (12,211) as Screen; with no
        // display bounds it would otherwise pass `screen_extents_trusted`.
        let local = (12, 211, 917, 34);
        assert!(screen_answer_overrides_window(local, None, false));
        assert!(!screen_answer_overrides_window(local, None, true));
        // Window extents plus the attested nonzero origin give screen space.
        assert_eq!(
            project_screen_extents(local, (955, 349), None),
            Some((967, 560, 917, 34))
        );
    }

    #[test]
    fn xwayland_or_unattested_screen_answer_wins() {
        // XWayland GTK/LibreOffice report true screen extents; without an
        // exact native-client attestation they must not be discarded. A zero
        // address never attests, without consulting the compositor.
        assert!(!super::native_wayland_origin_attested(1, 0));
        assert!(super::screen_answer_overrides_window(
            (967, 560, 917, 34),
            None,
            super::native_wayland_origin_attested(1, 0)
        ));
    }

    #[test]
    fn x11_screen_answer_still_wins_with_display_bounds() {
        let screen = (70, 110, 848, 433);
        assert!(screen_answer_overrides_window(
            screen,
            Some((1920, 1080)),
            false
        ));
    }

    #[test]
    fn invalid_screen_answers_never_override() {
        for attested in [false, true] {
            assert!(!screen_answer_overrides_window(
                (i32::MIN, i32::MIN, 1, 1),
                None,
                attested
            ));
            assert!(!screen_answer_overrides_window(
                (0, 0, 100, 20),
                None,
                attested
            ));
        }
        assert_eq!(
            project_screen_extents((i32::MIN, i32::MIN, 1, 1), (955, 349), None),
            None
        );
    }

    #[test]
    fn a_page_on_gnome_is_below_its_windows_shadow_and_header_bar() {
        // A Tauri window on GNOME Shell 46: Mutter puts its surface at (33,92)
        // and the visible window, 26 px in and 23 px down, at (59,115).
        let toplevel = (0, 0, 952, 849);
        let shift = translation((0, 0, 900, 760), (26, 60, 900, 760)).unwrap();
        let view = web_view_origin(shift, toplevel);
        assert_eq!(
            project_screen_extents((0, 0, 900, 760), (33, 92), view),
            Some((59, 152, 900, 760))
        );
        // A client that knows its place says it for the toplevel too.
        let placed = web_view_origin((shift.0 + 300, shift.1 + 200), (300, 200, 952, 849));
        assert_eq!(placed, view);
        assert_eq!(web_view_origin((i32::MIN, 0), (1, 0, 1, 1)), None);
    }

    #[test]
    fn web_document_origin_is_added_after_window_offset() {
        assert_eq!(
            project_screen_extents((10, 20, 30, 40), (955, 349), Some((0, 80))),
            Some((965, 449, 30, 40))
        );
    }

    #[test]
    fn project_screen_extents_rejects_coordinate_overflow() {
        for (raw, offset, doc) in [
            ((i32::MAX, 0, 10, 10), (1, 0), None),
            ((0, i32::MAX, 10, 10), (0, 1), None),
            ((10, 20, 10, 10), (i32::MAX - 5, 0), None),
            ((10, 20, 10, 10), (0, 0), Some((i32::MAX, 0))),
            ((-16, 0, 10, 10), (i32::MIN, 0), None),
            ((0, -16, 10, 10), (0, 0), Some((0, i32::MIN))),
        ] {
            assert_eq!(
                project_screen_extents(raw, offset, doc),
                None,
                "{raw:?} + {offset:?} + {doc:?}"
            );
        }
    }
}

#[cfg(test)]
mod coord_tests {
    use super::parse_gtk_frame_extents;
    use super::OP_DEADLINE;
    use super::{
        activation_index, atspi_state_flags, before_snapshot_deadline, bounded_blocking,
        combine_wayland_content_offsets, counts_as_showing, descend_into_children, display_row,
        hyprland_document_top_inset, indexed_row_line, is_activation_action, is_anonymous_wrapper,
        is_indexable_capabilities, listing_state, project_screen_extents,
        rebase_renderer_window_offset, scoped_component_nodes, screen_extent_rebase,
        select_click_target, select_web_document, wayland_window_origin, ApplicationSelection,
        Node, ParentChain,
    };
    use atspi::{State, StateSet};
    use std::time::Duration;

    #[test]
    fn duplicate_pid_prefers_populated_application_after_empty_registration() {
        let target_pid = 4242;
        let candidates = [
            (Some(9000), "other-process", true),
            (Some(target_pid), "empty-root", false),
            (Some(target_pid), "live-tree", true),
        ];
        let mut selection = ApplicationSelection::new(target_pid);
        for (pid, app, has_children) in candidates {
            if selection.matches_pid(pid) {
                selection.consider_matching(app, has_children);
            }
        }

        assert_eq!(selection.into_selected(), Ok(Some("live-tree")));
    }

    #[test]
    fn childless_exact_pid_application_remains_the_fallback() {
        let mut selection = ApplicationSelection::new(4242);
        selection.consider_matching("first-empty", false);
        selection.consider_matching("second-empty", false);

        assert_eq!(selection.into_selected(), Ok(Some("first-empty")));
    }

    #[test]
    fn multiple_populated_exact_pid_applications_are_ambiguous() {
        let mut selection = ApplicationSelection::new(4242);
        selection.consider_matching("first-live-tree", true);
        selection.consider_matching("second-live-tree", true);

        assert_eq!(selection.into_selected(), Err(2));
    }

    #[tokio::test(start_paused = true)]
    async fn one_absolute_deadline_spans_traversal_and_bounds() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(100);

        before_snapshot_deadline(deadline, tokio::time::sleep(Duration::from_millis(60)))
            .await
            .expect("traversal should fit the shared budget");
        before_snapshot_deadline(deadline, tokio::time::sleep(Duration::from_millis(60)))
            .await
            .expect_err("bounds must receive only the traversal's remaining budget");

        assert_eq!(tokio::time::Instant::now(), deadline);
    }

    // Regression coverage for #42: a synchronous, un-timed blocking call
    // (the shape of `window_to_screen_offset`/`x11_window_origin`'s raw X11
    // round-trips) executed directly inside the bounds phase must not be
    // able to hold the walk hostage past the operation's deadline, even
    // though the blocking work itself cannot be cancelled once started.
    #[tokio::test]
    async fn bounded_blocking_returns_none_once_the_operation_deadline_passes() {
        let deadline = tokio::time::Instant::now() + Duration::from_millis(20);
        let started = std::time::Instant::now();

        let result = OP_DEADLINE
            .scope(deadline, async {
                // Simulates a wedged X11 socket read: a plain blocking sleep
                // with no cooperative await points of its own, far longer
                // than the operation's deadline.
                bounded_blocking(|| {
                    std::thread::sleep(Duration::from_secs(2));
                    "would-be X11 reply"
                })
                .await
            })
            .await;

        assert_eq!(
            result, None,
            "bounded_blocking must give up once the deadline passes rather than \
             waiting for the blocking closure to finish"
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "the caller must not be held up by the still-running blocking thread; \
             took {:?}",
            started.elapsed()
        );
    }

    #[tokio::test]
    async fn bounded_blocking_returns_none_immediately_once_budget_is_exhausted() {
        // A deadline already in the past means `remaining_budget()` is zero,
        // so `bounded_blocking` must refuse to even spawn the closure —
        // exercising the fast-bail branch the per-node `call()` helper shares.
        let deadline = tokio::time::Instant::now();
        tokio::time::sleep(Duration::from_millis(1)).await;

        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let ran_in_closure = ran.clone();
        let result = OP_DEADLINE
            .scope(deadline, async {
                bounded_blocking(move || {
                    ran_in_closure.store(true, std::sync::atomic::Ordering::SeqCst);
                    42
                })
                .await
            })
            .await;

        assert_eq!(result, None);
        assert!(
            !ran.load(std::sync::atomic::Ordering::SeqCst),
            "an already-exhausted budget must skip the closure entirely"
        );
    }

    /// Capabilities a node reports, for [`is_indexable_capabilities`].
    fn indexed(role: &str, has: &[&str], enabled: Option<bool>) -> bool {
        let has = |name| has.contains(&name);
        is_indexable_capabilities(
            role,
            has("action"),
            has("editable text"),
            has("value"),
            has("selectable"),
            has("editable state"),
            has("component"),
            enabled,
        )
    }

    #[test]
    fn a_node_is_indexed_for_what_a_caller_can_do_with_it() {
        for (role, has) in [
            ("button", &["action"][..]),
            ("entry", &["editable text", "component"]),
            ("slider", &["value", "component"]),
            ("list item", &["selectable", "component"]),
            // Bounds alone make a button, or a text input that says it is
            // editable, reachable by the pointer.
            ("button", &["component"]),
            ("push button", &["component"]),
            (" Button ", &["component"]),
            ("entry", &["editable state", "component"]),
            (" Entry ", &["editable state", "component"]),
            ("Password Text", &["editable state", "component"]),
        ] {
            assert!(indexed(role, has, Some(true)), "{role} {has:?}");
            // A disabled one stays listed, so its `enabled: false` can be read.
            assert!(indexed(role, has, Some(false)), "disabled {role} {has:?}");
            // An unreadable state set proves nothing.
            assert!(!indexed(role, has, None), "{role} {has:?} without states");
        }
    }

    #[test]
    fn a_node_without_a_route_is_not_indexed() {
        for (role, has) in [
            ("button", &[][..]),
            ("entry", &["component"]),
            ("password text", &["component"]),
            ("text", &["component"]),
            ("entry", &["editable state"]),
            ("password text", &["editable state"]),
            ("label", &["action", "component"]),
            ("application", &["component"]),
            ("frame", &["component"]),
            ("window", &["component"]),
        ] {
            assert!(!indexed(role, has, Some(true)), "{role} {has:?}");
        }
        // Passive nodes and rich-text containers can inherit the editable state.
        for role in [
            "label",
            "static",
            "static text",
            "separator",
            "filler",
            "image",
            "icon",
            "paragraph",
            "section",
            "panel",
        ] {
            for has in [&["component"][..], &["component", "editable state"]] {
                assert!(!indexed(role, has, Some(true)), "{role} {has:?}");
            }
        }
    }

    #[test]
    fn hidden_controls_are_not_listed_and_offscreen_ones_are_marked() {
        // A Visible-but-not-Showing control (scrolled out of its viewport, a
        // hover-only eject button) stays listed, marked off-screen; a hidden
        // one (not Visible) is left out.
        assert_eq!(
            listing_state(
                "push button",
                &StateSet::new(State::Enabled | State::Visible)
            ),
            (true, true)
        );
        assert_eq!(
            listing_state("push button", &StateSet::new(State::Enabled)),
            (false, false)
        );
        assert_eq!(
            listing_state(
                "push button",
                &StateSet::new(State::Enabled | State::Visible | State::Showing)
            ),
            (true, false)
        );
        // ...but a GTK2 menu item is never `Showing`, and stays indexed while `Visible`.
        assert!(!counts_as_showing(
            "push button",
            &StateSet::new(State::Enabled | State::Visible)
        ));
        assert!(counts_as_showing(
            "menu item",
            &StateSet::new(State::Enabled | State::Visible)
        ));
        assert!(counts_as_showing(
            "check menu item",
            &StateSet::new(State::Visible)
        ));
        assert!(!counts_as_showing(
            "menu item",
            &StateSet::new(State::Enabled)
        ));
    }

    #[test]
    fn a_disabled_control_row_says_so() {
        let row = |enabled, actions: &[String]| {
            indexed_row_line(
                Node {
                    index: Some(1),
                    role: "button",
                    enabled,
                    actions,
                    ..Default::default()
                },
                "Save",
                None,
                None,
            )
        };
        let click = vec!["click".to_owned()];
        assert!(row(Some(false), &click).ends_with("[enabled=false actions=[click]]"));
        assert!(row(Some(true), &click).ends_with("[actions=[click]]"));
        assert!(row(None, &[]).ends_with("[actions=[]]"));
    }

    #[test]
    fn checkbox_state_is_distinct_from_the_action_catalogue() {
        use cua_driver_contract::CheckedState;

        let row = |checked, expanded| {
            indexed_row_line(
                Node {
                    index: Some(1),
                    role: "check box",
                    checked,
                    expanded,
                    ..Default::default()
                },
                "Save",
                None,
                None,
            )
        };
        assert!(row(Some(CheckedState::Checked), None).contains(" checked=true [actions="));
        assert!(row(Some(CheckedState::Unchecked), None).contains(" checked=false [actions="));
        assert!(row(Some(CheckedState::Mixed), None).contains(" checked=mixed [actions="));
        assert!(!row(None, None).contains("checked="));
        assert!(row(None, Some(true)).contains(" expanded=true [actions="));
        assert!(row(None, Some(false)).contains(" expanded=false [actions="));
        assert!(!row(None, None).contains("expanded="));
    }

    #[test]
    fn atspi_state_flags_reads_checked_expanded_and_selected_bits() {
        use crate::atspi_state::{resolve_control_states, ControlStates};
        use cua_driver_contract::CheckedState;

        let resolve = |role, set| resolve_control_states(role, Some(atspi_state_flags(&set)));
        assert_eq!(
            resolve(
                "check box",
                StateSet::new(State::Checkable | State::Checked)
            ),
            ControlStates {
                checked: Some(CheckedState::Checked),
                expanded: None,
                selected: None,
            }
        );
        assert_eq!(
            resolve("check box", StateSet::new(State::Checkable)),
            ControlStates {
                checked: Some(CheckedState::Unchecked),
                expanded: None,
                selected: None,
            }
        );
        assert_eq!(
            resolve(
                "check box",
                StateSet::new(State::Checkable | State::Indeterminate)
            ),
            ControlStates {
                checked: Some(CheckedState::Mixed),
                expanded: None,
                selected: None,
            }
        );
        assert_eq!(
            resolve(
                "check box",
                StateSet::new(State::Checkable | State::Selected)
            ),
            ControlStates {
                checked: Some(CheckedState::Unchecked),
                expanded: None,
                selected: Some(true),
            }
        );
        assert_eq!(
            resolve("push button", StateSet::new(State::Enabled)),
            ControlStates::default()
        );
        assert_eq!(
            resolve(
                "tree item",
                StateSet::new(State::Expandable | State::Expanded)
            ),
            ControlStates {
                checked: None,
                expanded: Some(true),
                selected: None,
            }
        );
        assert_eq!(
            resolve("tree item", StateSet::new(State::Expandable)),
            ControlStates {
                checked: None,
                expanded: Some(false),
                selected: None,
            }
        );
        assert_eq!(
            resolve("tree item", StateSet::new(State::Expanded)),
            ControlStates::default()
        );
    }

    /// A query walk counts the row `render` prints, index and notes
    /// included, so a query for any part of it spends the budget (#6270).
    #[test]
    fn a_query_walk_counts_the_rendered_row() {
        let click = vec!["click".to_owned()];
        let row = indexed_row_line(
            Node {
                index: Some(4),
                role: "menu",
                description: Some("Apply the changes"),
                enabled: Some(true),
                actions: &click,
                ..Default::default()
            },
            "File",
            Some(7),
            None,
        );
        assert_eq!(
            row,
            "- [4] menu \"File\" (description \"Apply the changes\") [actions=[click]] \
             (closed menu, 7 items; click it to open)"
        );
        for query in ["closed menu", "[4]", "menu \"file"] {
            let query = cua_driver_core::element_query::Query::parse(query);
            assert!(query.matches(&row));
        }
        assert_eq!(display_row("label", "Status"), "- label = \"Status\"");
    }

    /// The walk's parents, one node at a time, are `true_parents`'.
    #[test]
    fn the_walk_tracks_each_nodes_true_parent() {
        let mut chain = ParentChain::default();
        let nodes = [(0, 0), (1, 0), (2, 0), (1, 0), (0, 1), (1, 1)];
        let parents: Vec<_> = nodes
            .iter()
            .enumerate()
            .map(|(pos, (depth, frame))| chain.next(pos, *depth, *frame))
            .collect();
        assert_eq!(
            parents,
            vec![None, Some(0), Some(1), Some(0), None, Some(4)]
        );
    }

    /// Nested anonymous wrappers (Electron's divs) spend no `max_depth`, so
    /// a shallow read reaches the pane inside them (#6270).
    #[test]
    fn anonymous_wrappers_spend_no_max_depth() {
        assert_eq!(descend_into_children(Some(2), 1, false), (true, 2));
        assert_eq!(descend_into_children(Some(2), 2, false), (false, 3));
        assert_eq!(descend_into_children(Some(2), 2, true), (true, 2));
        assert_eq!(descend_into_children(None, 40, false), (true, 41));
        // window(0) > three wrappers > pane: the pane stays at logical depth 1.
        let mut logical = 0;
        for wrapper in [false, true, true, true] {
            let (descend, child) = descend_into_children(Some(1), logical, wrapper);
            assert!(descend);
            logical = child;
        }
        assert_eq!(logical, 1);
    }

    #[test]
    fn only_generic_containers_with_nothing_of_their_own_are_wrappers() {
        for role in ["panel", "section", "filler", "grouping", "scroll pane"] {
            assert!(
                is_anonymous_wrapper(role, "", "", None, false, false),
                "{role}"
            );
        }
        assert!(is_anonymous_wrapper(
            "section",
            " ",
            "",
            Some(""),
            false,
            false
        ));
        assert!(!is_anonymous_wrapper(
            "panel", "Sidebar", "", None, false, false
        ));
        assert!(!is_anonymous_wrapper(
            "panel", "", "tip", None, false, false
        ));
        assert!(!is_anonymous_wrapper(
            "panel",
            "",
            "",
            Some("3"),
            false,
            false
        ));
        assert!(!is_anonymous_wrapper("section", "", "", None, true, false));
        assert!(!is_anonymous_wrapper("section", "", "", None, false, true));
        assert!(!is_anonymous_wrapper("list", "", "", None, false, false));
        assert!(!is_anonymous_wrapper(
            "document web",
            "",
            "",
            None,
            false,
            false
        ));
    }

    #[test]
    fn screen_extents_are_rebased_from_accessible_frame_to_x11_origin() {
        let frame = Some((600, 50, 800, 600));
        assert_eq!(
            screen_extent_rebase((604, 80, 792, 566), (0, 0, 792, 566), frame),
            Some((604, 80))
        );
        assert_eq!(
            screen_extent_rebase((604, 100, 792, 566), (604, 80, 792, 566), frame),
            None
        );
        assert_eq!(
            screen_extent_rebase((604, 80, 792, 566), (604, 80, 792, 566), frame),
            None
        );
    }

    #[test]
    fn sentinel_frame_extents_are_not_a_renderer_origin() {
        assert_eq!(
            screen_extent_rebase((155, 149, 800, 600), (-1, -1, -1, -1), None),
            None
        );
        assert_eq!(
            screen_extent_rebase((155, 149, 800, 600), (0, 0, 0, 0), None),
            None
        );
    }

    #[test]
    fn a_renderer_local_frame_at_the_corner_keeps_its_rebase() {
        let window = (5, 29, 640, 480);
        assert_eq!(
            screen_extent_rebase(window, (0, 0, 640, 480), Some((0, 0, 650, 514))),
            Some((5, 29))
        );
        assert_eq!(
            screen_extent_rebase((5, 56, 640, 480), (0, 0, 640, 480), Some((0, 27, 650, 514))),
            Some((5, 56))
        );
        assert_eq!(
            screen_extent_rebase(window, (0, 0, 640, 480), None),
            Some((5, 29))
        );
    }

    #[test]
    fn a_gtk_frame_matching_its_window_manager_frame_at_the_corner_is_not_rebased() {
        assert_eq!(
            screen_extent_rebase((5, 29, 640, 480), (0, 0, 650, 514), Some((0, 0, 650, 514))),
            None
        );
    }

    #[test]
    fn a_frame_of_another_window_is_not_rebased_onto_a_popup() {
        let popup = (171, 205, 155, 33);
        assert_eq!(
            screen_extent_rebase(popup, (0, 0, 1280, 27), Some(popup)),
            None
        );
        let popup = (1086, 513, 173, 287);
        assert_eq!(
            screen_extent_rebase(popup, (0, 0, 1280, 800), Some(popup)),
            None
        );
    }

    #[test]
    fn a_chromium_frame_in_dips_under_device_scale_2_is_not_rebased() {
        let window = (604, 80, 1584, 1132);
        assert_eq!(
            screen_extent_rebase(window, (0, 0, 792, 566), Some((600, 50, 1600, 1200))),
            None
        );
        assert_eq!(screen_extent_rebase(window, (0, 0, 792, 566), None), None);
    }

    #[test]
    fn renderer_window_offset_only_rebases_negative_frame_origins() {
        assert_eq!(
            rebase_renderer_window_offset((100, 50), Some((-8, -29))),
            (108, 79)
        );
        assert_eq!(
            rebase_renderer_window_offset((100, 50), Some((0, 29))),
            (100, 50)
        );
    }

    #[test]
    fn point_hit_combines_negative_renderer_origin_and_web_process_inset() {
        let offset = rebase_renderer_window_offset((100, 50), Some((-8, -29)));
        let document = combine_wayland_content_offsets(None, Some((0, 47)), true);
        let (x, y, w, h) = project_screen_extents((450, 270, 40, 20), offset, document).unwrap();
        assert_eq!((x, y, w, h), (558, 396, 40, 20));
        // Keep the application-wide index and prefer the button over its label.
        let frames = [(82, x, y, w, h, false), (83, x + 1, y + 1, 38, 18, true)];
        assert_eq!(select_click_target(&frames, 569, 404), Some(82));
        assert_eq!(select_click_target(&frames, 569, 375), None);
        assert_eq!(
            project_screen_extents((450, 270, 40, 20), offset, None),
            Some((558, 349, 40, 20))
        );
    }

    #[test]
    fn point_hit_projection_rejects_unrealized_extents_before_offsets() {
        // The -16390 rows fall below the -16384 sentinel floor only before
        // the offsets are applied, so they fail if the check moves after them.
        for raw in [
            (i32::MIN, 0, 40, 20),
            (0, i32::MIN, 40, 20),
            (-16390, 0, 40, 20),
            (0, -16390, 40, 20),
            (0, 0, 1, 1),
        ] {
            assert_eq!(project_screen_extents(raw, (108, 79), Some((0, 47))), None);
        }
    }

    #[test]
    fn scoped_bounds_keep_application_indices_and_original_target_nodes() {
        let nodes = [
            (0, true, "sibling button"),
            (1, false, "target without geometry"),
            (1, true, "target button"),
            (0, true, "sibling entry"),
            (1, true, "target entry"),
        ];
        let scoped: Vec<_> = scoped_component_nodes(&nodes, Some(1), |node| (node.0, node.1))
            .map(|(index, node)| (index, node.2))
            .collect();
        assert_eq!(scoped, [(2, "target button"), (4, "target entry")]);
        assert_eq!(nodes[scoped[0].0].2, "target button");
        let all: Vec<_> = scoped_component_nodes(&nodes, None, |node| (node.0, node.1))
            .map(|(index, _)| index)
            .collect();
        assert_eq!(all, [0, 2, 3, 4]);
        assert_eq!(
            scoped_component_nodes(&nodes, Some(2), |node| (node.0, node.1)).count(),
            0
        );
    }

    #[test]
    fn an_attested_shell_without_the_exact_frame_admits_no_pid_observation() {
        let observed = || Some((120, 120));
        assert_eq!(
            wayland_window_origin(Some((600, 0)), observed, || true),
            Some((600, 0))
        );
        assert_eq!(wayland_window_origin(None, observed, || true), None);
        // Without a Shell helper (Sway, KDE, GNOME without it) the
        // observation stays the last fallback.
        assert_eq!(
            wayland_window_origin(None, observed, || false),
            Some((120, 120))
        );
        assert_eq!(
            wayland_window_origin(Some((0, 0)), observed, || false),
            Some((0, 0))
        );
    }

    #[test]
    fn wayland_compositor_and_document_offsets_are_additive() {
        assert_eq!(
            combine_wayland_content_offsets(Some((0, 47)), Some((0, 0)), true),
            Some((0, 47))
        );
        assert_eq!(
            combine_wayland_content_offsets(Some((2, 20)), Some((0, 47)), true),
            Some((2, 67))
        );
        assert_eq!(
            combine_wayland_content_offsets(None, Some((0, 47)), true),
            Some((0, 47))
        );
        assert_eq!(combine_wayland_content_offsets(None, None, true), None);
    }

    #[test]
    fn hyprland_document_selection_requires_its_own_web_process_bus() {
        let mixed_bus_documents = [("application", 1, false), ("web-process", 3, true)];
        assert_eq!(
            select_web_document(mixed_bus_documents.into_iter(), true),
            Some("web-process")
        );
        // Sway retains its existing shallowest-document selection.
        assert_eq!(
            select_web_document(mixed_bus_documents.into_iter(), false),
            Some("application")
        );
        assert_eq!(
            select_web_document([("application", 1, false)].into_iter(), true),
            None
        );
    }

    #[test]
    fn hyprland_document_infers_csd_without_double_counting() {
        let target = (0x1234_5678_9abc, 42);
        let window = Some((target.0, target.1, 940, 700));
        for y in [0, 20, 47] {
            assert_eq!(
                hyprland_document_top_inset(target, window, (0, y, 940, 653)),
                Some(47)
            );
        }
        assert_eq!(
            combine_wayland_content_offsets(None, Some((0, 47)), false),
            None
        );
    }

    #[test]
    fn hyprland_document_rejects_invalid_or_partial_dimensions() {
        let target = (0x1234_5678_9abc, 42);
        let window = Some((target.0, target.1, 940, 700));
        for document in [
            (0, 0, 0, 653),
            (0, 0, 940, 0),
            (0, 0, -1, 653),
            (0, 0, 940, -1),
            (0, 0, 935, 653),
            (0, 0, 945, 653),
            (0, 0, 940, 700),
            (0, 0, 940, 701),
            (0, 0, 940, 500),
            (1, 0, 940, 653),
            (0, -1, 940, 653),
        ] {
            assert_eq!(hyprland_document_top_inset(target, window, document), None);
        }
    }

    #[test]
    fn hyprland_document_requires_full_address_and_pid() {
        let target = (0x1234_5678_9abc, 42);
        let document = (0, 0, 940, 653);
        for window in [
            None,
            Some((0x5678_9abc, 42, 940, 700)),
            Some((0x1234_5678_9abd, 42, 940, 700)),
            Some((target.0, 43, 940, 700)),
        ] {
            assert_eq!(hyprland_document_top_inset(target, window, document), None);
        }
        assert_eq!(
            hyprland_document_top_inset((0, 42), Some((0, 42, 940, 700)), document),
            None
        );
    }

    #[test]
    fn chromium_window_extents_do_not_double_count_document_origin() {
        assert_eq!(
            combine_wayland_content_offsets(Some((2, 20)), Some((22, 55)), false),
            Some((2, 20))
        );
        assert_eq!(
            combine_wayland_content_offsets(None, Some((22, 55)), false),
            None
        );
    }

    #[test]
    fn click_target_prefers_button_over_its_inner_label() {
        // The exact live GTK4 gnome-calculator case this fixes: button "7"
        // (idx 6, role 'button', 82,331 64x44) wraps a slightly smaller inner
        // label (idx 7, role 'label', 82,331 56x40). A click at the shared
        // center must actuate the BUTTON (idx 6) — area alone would pick the
        // smaller inert label (idx 7) → silent no-op "false success".
        let frames = vec![
            (6usize, 82, 331, 64, 44, false), // button "7"
            (7usize, 82, 331, 56, 40, true),  // inner label "7"
        ];
        assert_eq!(select_click_target(&frames, 114, 353), Some(6));
    }

    #[test]
    fn click_target_smallest_active_over_enclosing_panel() {
        let frames = vec![
            (0usize, 0, 0, 400, 600, false),   // panel
            (3usize, 80, 320, 64, 44, false),  // button "7"
            (5usize, 150, 320, 64, 44, false), // button "8"
        ];
        assert_eq!(select_click_target(&frames, 100, 340), Some(3));
        assert_eq!(select_click_target(&frames, 180, 340), Some(5));
    }

    #[test]
    fn click_target_falls_back_to_label_when_no_actuator_covers() {
        // A lone clickable label (no button covers the point) is still a valid
        // last-resort target — don't drop the click entirely.
        let frames = vec![(9usize, 10, 10, 30, 20, true)];
        assert_eq!(select_click_target(&frames, 20, 15), Some(9));
    }

    #[test]
    fn click_target_edges_exclusive_and_misses_return_none() {
        let frames = vec![(7usize, 10, 10, 20, 20, false)];
        assert_eq!(select_click_target(&frames, 10, 10), Some(7)); // top-left inclusive
        assert_eq!(select_click_target(&frames, 29, 29), Some(7)); // inside
        assert_eq!(select_click_target(&frames, 30, 20), None); // right edge exclusive
        assert_eq!(select_click_target(&frames, 20, 30), None); // bottom edge exclusive
        assert_eq!(select_click_target(&frames, 5, 5), None); // outside
        assert_eq!(select_click_target(&[], 0, 0), None); // no frames
    }

    #[test]
    fn frame_extents_maps_left_and_top_not_right_or_bottom() {
        // _GTK_FRAME_EXTENTS = [left, right, top, bottom]; we need (left, top).
        assert_eq!(parse_gtk_frame_extents(&[61, 61, 55, 67]), Some((61, 55)));
        // Asymmetric values prove we don't accidentally read right([1])/bottom([3]).
        assert_eq!(parse_gtk_frame_extents(&[10, 20, 30, 40]), Some((10, 30)));
        // Maximized GTK4 window: zero inset, but property present.
        assert_eq!(parse_gtk_frame_extents(&[0, 0, 0, 0]), Some((0, 0)));
    }

    #[test]
    fn frame_extents_absent_or_short_is_none() {
        assert_eq!(parse_gtk_frame_extents(&[]), None);
        assert_eq!(parse_gtk_frame_extents(&[61, 61]), None);
        assert_eq!(parse_gtk_frame_extents(&[61, 61, 55]), None);
    }

    #[test]
    fn plain_activation_names_are_recognised() {
        for name in [
            "click",
            "activate",
            "press",
            "Toggle",
            "do default",
            "do-default",
        ] {
            assert!(is_activation_action(name), "{name} should activate");
        }
    }

    #[test]
    fn gtk4_namespaced_editing_actions_are_not_activations() {
        // Live capture from gnome-text-editor's GTK4 text view. `do_action(0)`
        // here deletes a line of the user's document.
        for name in [
            "buffer.delete-line",
            "buffer.select-line",
            "clipboard.copy",
            "clipboard.cut",
            "selection.delete",
            "text.clear",
            "menu.popup",
        ] {
            assert!(!is_activation_action(name), "{name} must not activate");
        }
    }

    #[test]
    fn a_qt_split_button_does_not_activate_its_popup_or_take_focus() {
        let actions = ["ShowMenu".into(), "SetFocus".into()];
        assert_eq!(activation_index("button menu", &actions), None);
        assert_eq!(activation_index("menu item", &["Press".into()]), Some(0));
    }

    #[test]
    fn a_text_view_action_list_has_no_activation_index() {
        let text_view: Vec<String> = [
            "buffer.delete-line",
            "buffer.select-line",
            "misc.insert-emoji",
            "clipboard.copy",
            "selection.select-all",
        ]
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
        assert_eq!(activation_index("text", &text_view), None);
    }

    #[test]
    fn chromium_action_names_stay_activatable() {
        // Live capture from Chromium on GNOME Wayland. These elements were
        // actuable before this change and must remain so; only
        // `showContextMenu` is not an activation.
        assert!(is_activation_action("activate")); // entry
        assert!(is_activation_action("press")); // button
        assert!(is_activation_action("clickAncestor")); // static in web content
        assert!(!is_activation_action("showContextMenu"));
        let entry = vec!["activate".to_owned(), "showContextMenu".to_owned()];
        let statisch = vec!["clickAncestor".to_owned(), "showContextMenu".to_owned()];
        assert_eq!(activation_index("entry", &entry), Some(0));
        assert_eq!(activation_index("static", &statisch), Some(0));
    }

    #[test]
    fn only_a_matched_popup_option_can_invoke_chromiums_select_action() {
        let actions = ["showContextMenu".to_owned(), "select".to_owned()];
        assert_eq!(
            super::option_activation_index("menu item", &actions),
            Some(1)
        );
        assert_eq!(super::option_activation_index("text", &actions), None);
        assert_eq!(
            super::option_activation_index("menu item", &["text.select".into()]),
            None
        );
        assert_eq!(activation_index("menu item", &actions), None);
    }

    #[test]
    fn chromium_checkable_verbs_are_role_gated() {
        let check = vec!["check".to_owned(), "showContextMenu".to_owned()];
        let uncheck = vec!["uncheck".to_owned(), "showContextMenu".to_owned()];

        assert_eq!(activation_index("check box", &check), Some(0));
        assert_eq!(activation_index("checkbox", &uncheck), Some(0));
        assert_eq!(activation_index("toggle button", &check), Some(0));
        assert_eq!(activation_index("toggle button", &uncheck), Some(0));
        // Chromium exposes only `check` on an unchecked radio button.
        assert_eq!(activation_index("radio button", &check), Some(0));
        assert_eq!(activation_index("radio button", &uncheck), Some(0));
        assert_eq!(activation_index("menu item", &check), None);
        assert_eq!(activation_index("push button", &check), None);
        assert_eq!(activation_index("text", &check), None);
        assert_eq!(activation_index("entry", &uncheck), None);
        assert!(!is_activation_action("check"));
        assert!(!is_activation_action("uncheck"));
    }

    #[test]
    fn a_button_activates_on_its_click_action() {
        let button = vec!["click".to_owned()];
        assert_eq!(activation_index("button", &button), Some(0));
        // Position is not meaning: the activation may sit anywhere.
        let mixed = vec!["clipboard.copy".to_owned(), "activate".to_owned()];
        assert_eq!(activation_index("button", &mixed), Some(1));
        // Failed action-name lookups are retained as empty placeholders so
        // the selected vector position is still the original AT-SPI index.
        let sparse = vec![
            String::new(),
            "buffer.delete-line".to_owned(),
            "activate".to_owned(),
        ];
        assert_eq!(activation_index("button", &sparse), Some(2));
    }
}
