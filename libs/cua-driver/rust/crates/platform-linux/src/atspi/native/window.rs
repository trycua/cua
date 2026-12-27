// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The accessibility frame of one compositor or X11 window, matched
//! exactly or refused.

use super::*;

/// Screen-space distance between an AT-SPI frame's extents and a native
/// window's geometry. Lower is a better correspondence; `None` when the frame
/// reports no usable extents.
pub(super) fn frame_geometry_distance(
    frame: (i32, i32, i32, i32),
    window: &crate::x11::WindowInfo,
) -> Option<u64> {
    let (fx, fy, fw, fh) = frame;
    if fw <= 0 || fh <= 0 {
        return None;
    }
    let dx = i64::from(fx) - i64::from(window.x);
    let dy = i64::from(fy) - i64::from(window.y);
    let dw = i64::from(fw) - i64::from(window.width);
    let dh = i64::from(fh) - i64::from(window.height);
    Some(dx.unsigned_abs() + dy.unsigned_abs() + dw.unsigned_abs() + dh.unsigned_abs())
}

/// Server-side decorations offset a frame's reported origin from the native
/// window's outer geometry, so an exact match is not required. The correlation
/// must still be unambiguous: the best candidate has to be within this budget
/// AND either beat every other frame by [`FRAME_MATCH_MARGIN_PX`] or be the
/// only exact match while every close frame has the window's size.
pub(super) const FRAME_MATCH_TOLERANCE_PX: u64 = 160;

/// How decisively the best frame must beat every other frame, unless it alone
/// matches the window exactly and every frame within this margin is the
/// window's size too, only moved, as a cascaded sibling is. A close frame of
/// another size may be the window's own frame reporting decorated bounds,
/// while a sibling's frame happens to equal the window's client rectangle.
/// Two windows of genuinely similar geometry are not disambiguated by this
/// heuristic, and a caller that needs proof of window identity must get a
/// refusal instead of a coin flip.
pub(super) const FRAME_MATCH_MARGIN_PX: u64 = 24;

/// Pick the unique application top-level that corresponds to native window
/// `xid`, or `None` when the correspondence cannot be proven.
///
/// AT-SPI publishes one application per process: every window of a multi-window
/// app shares a single tree, and the protocol exposes no window handle to join
/// on. Geometry is the available bridge — `Component.GetExtents` in screen
/// coordinates against the X11 outer geometry the caller already named. This
/// refuses ties rather than guessing, because callers use the result to decide
/// which window they are about to act inside.
/// An AT-SPI frame ordinal and its screen extents (x, y, width, height).
pub(super) type FrameExtents = (usize, (i32, i32, i32, i32));

pub(super) fn correlate_frame_to_window(
    candidates: &[FrameExtents],
    window: &crate::x11::WindowInfo,
) -> Option<usize> {
    let mut scored: Vec<(u64, usize, (i32, i32))> = candidates
        .iter()
        .filter_map(|(ordinal, (x, y, width, height))| {
            frame_geometry_distance((*x, *y, *width, *height), window)
                .map(|distance| (distance, *ordinal, (*width, *height)))
        })
        .collect();
    scored.sort_by_key(|(distance, ordinal, _)| (*distance, *ordinal));
    let (best_distance, best_ordinal, _) = *scored.first()?;
    if best_distance > FRAME_MATCH_TOLERANCE_PX {
        return None;
    }
    let mut contenders = scored[1..]
        .iter()
        .filter(|(distance, ..)| distance.saturating_sub(best_distance) < FRAME_MATCH_MARGIN_PX)
        .peekable();
    if contenders.peek().is_some() {
        let exact = best_distance == 0
            && contenders.all(|&(distance, _, (width, height))| {
                distance > 0
                    && i64::from(width) == i64::from(window.width)
                    && i64::from(height) == i64::from(window.height)
            });
        if !exact {
            return None;
        }
    }
    Some(best_ordinal)
}

/// [`correlate_frame_to_window`], with an exact match confirmed before it
/// skips [`FRAME_MATCH_MARGIN_PX`]. A frame on the window's exact bounds is
/// another window's when one of the process's other native windows (`others`)
/// has the same bounds, or when the window moved while the extents were read
/// (`reread` reports its bounds afterwards): AT-SPI extents can lag a move,
/// leaving a sibling's frame on the window's bounds and the window's own frame
/// a few pixels away.
pub(super) fn settled_frame_match(
    candidates: &[FrameExtents],
    window: &crate::x11::WindowInfo,
    others: &[crate::x11::WindowInfo],
    reread: impl FnOnce() -> Option<crate::x11::WindowInfo>,
) -> Option<usize> {
    let ordinal = correlate_frame_to_window(candidates, window)?;
    let exact = candidates.iter().any(|&(candidate, extents)| {
        candidate == ordinal && frame_geometry_distance(extents, window) == Some(0)
    });
    if !exact {
        return Some(ordinal);
    }
    let bounds = |w: &crate::x11::WindowInfo| (w.x, w.y, w.width, w.height);
    let shared = others
        .iter()
        .any(|other| other.xid != window.xid && bounds(other) == bounds(window));
    if !shared && reread().as_ref().map(bounds) == Some(bounds(window)) {
        Some(ordinal)
    } else {
        tracing::debug!(
            "xid {} shares its bounds or moved while its frames were read; \
             refusing the exact match",
            window.xid
        );
        None
    }
}

#[derive(Debug)]
pub(super) struct HyprlandFrame {
    pub(super) ordinal: usize,
    pub(super) title: String,
    pub(super) browser_root: bool,
    pub(super) size: Option<(i32, i32)>,
}

pub(super) fn chromium_title_matches(accessible: &str, native: &str) -> bool {
    if native.is_empty() {
        return false;
    }
    accessible == native
        || accessible
            .strip_prefix(native)
            .and_then(|suffix| suffix.strip_prefix(" - "))
            .is_some_and(|profile| {
                !profile.trim().is_empty() && !profile.chars().any(char::is_control)
            })
}

/// An installed web app's native title is `<app name> - <page title>`, while
/// its BrowserRootView exposes only `<page title>`.
pub(super) fn web_app_title_matches(accessible: &str, native: &str) -> bool {
    !accessible.is_empty()
        && native
            .strip_suffix(accessible)
            .and_then(|prefix| prefix.strip_suffix(" - "))
            .is_some_and(|app| !app.trim().is_empty() && !app.chars().any(char::is_control))
}

/// Chromium-family root view classes: Chromium's own and Brave's subclass.
pub(super) fn is_browser_root_class(class: &str) -> bool {
    matches!(class, "BrowserRootView" | "BraveBrowserRootView")
}

/// Whether a native app id names a Chromium installed web app, which the
/// browser derives from the 32-letter (`a`-`p`) app id, for example
/// `brave-agimnkijcaahngcdmfeangaknmldooml-Default` or `chrome-<id>-Profile_1`.
pub(super) fn is_chromium_web_app_id(app_id: &str) -> bool {
    let mut tokens = app_id.split('-');
    tokens
        .next()
        .is_some_and(crate::chromium::is_chromium_identity)
        && tokens
            .any(|token| token.len() == 32 && token.bytes().all(|b| (b'a'..=b'p').contains(&b)))
}

/// A native window as a correlation client: title, width, height, and whether
/// its app id marks a Chromium installed web app.
pub(super) type FrameClient<'a> = (&'a str, u32, u32, bool);

pub(super) fn correlate_hyprland_frame(
    frames: &[HyprlandFrame],
    clients: &[FrameClient<'_>],
    target: usize,
) -> Option<usize> {
    let &(title, _, _, _) = clients.get(target)?;
    if title.is_empty() || clients.iter().filter(|client| client.0 == title).count() != 1 {
        return None;
    }
    let matches = |frame: &HyprlandFrame, client: &FrameClient<'_>| {
        frame.title == client.0
            || (frame.browser_root
                && frame.size.is_some_and(|(width, height)| {
                    width > 0
                        && height > 0
                        && i64::from(width) == i64::from(client.1)
                        && i64::from(height) == i64::from(client.2)
                })
                && (chromium_title_matches(&frame.title, client.0)
                    || (client.3 && web_app_title_matches(&frame.title, client.0))))
    };
    let mut candidates = frames
        .iter()
        .filter(|frame| matches(frame, &clients[target]));
    let frame = candidates.next()?;
    if candidates.next().is_some()
        || clients
            .iter()
            .filter(|client| matches(frame, client))
            .count()
            != 1
    {
        return None;
    }
    Some(frame.ordinal)
}

/// A niri window as a correlation client: its title and size. Tiled windows
/// have a size but no placement; an unknown size (0x0) never matches.
pub(super) fn niri_client(window: &crate::wayland::niri::Window) -> (String, u32, u32, bool) {
    let (width, height) = window.size.unwrap_or((0, 0));
    (
        window.title.clone(),
        width,
        height,
        is_chromium_web_app_id(&window.app_id),
    )
}

/// A process's native windows as correlation clients (title, width, height,
/// Chromium web app), and the position of the requested window among them.
pub(super) type OwnedClients = (Vec<(String, u32, u32, bool)>, usize);

pub(super) fn tree_clients(
    windows: &[crate::wayland::window_tree::Window],
    pid: u32,
    id: u64,
) -> Option<OwnedClients> {
    let owned: Vec<_> = windows.iter().filter(|window| window.pid == pid).collect();
    let target = owned.iter().position(|window| window.id == id)?;
    let owned = owned
        .iter()
        .map(|window| {
            (
                window.title.clone(),
                window.width,
                window.height,
                is_chromium_web_app_id(&window.app_id),
            )
        })
        .collect();
    Some((owned, target))
}

pub(super) fn correlate_niri_frame(
    frames: &[HyprlandFrame],
    clients: &[FrameClient<'_>],
    target: usize,
    roots: usize,
) -> Option<usize> {
    if roots == 1 && clients.len() == 1 && target == 0 {
        return Some(0);
    }
    correlate_hyprland_frame(frames, clients, target)
}

/// Whether a toolkit frame's Window extents are niri's window size, give or
/// take a pixel of rounding. An unknown frame or window never fits.
pub(super) fn niri_frame_fits(
    frame: Option<(i32, i32, i32, i32)>,
    window: Option<(u32, u32)>,
) -> bool {
    let (Some((_, _, width, height)), Some((window_width, window_height))) = (frame, window) else {
        return false;
    };
    (i64::from(width) - i64::from(window_width)).abs() <= 1
        && (i64::from(height) - i64::from(window_height)).abs() <= 1
}

/// Whether KWin's window geometry explains a toolkit frame whose Screen extents
/// start at (0,0): a native Wayland client does not know its place on screen and
/// reports positions relative to its own surface. Returns that surface's screen
/// origin, inside the title bar and equal side and bottom borders KWin draws.
/// `None` when the sizes don't fit, as with client-side shadows.
pub(super) fn kwin_surface_origin(
    (x, y, width, height): (i32, i32, u32, u32),
    (frame_width, frame_height): (i32, i32),
) -> Option<(i32, i32)> {
    if frame_width <= 0 || frame_height <= 0 {
        return None;
    }
    let sides = i32::try_from(width).ok()?.checked_sub(frame_width)?;
    let border = sides / 2;
    let title_bar = i32::try_from(height)
        .ok()?
        .checked_sub(frame_height)?
        .checked_sub(border)?;
    if sides % 2 != 0 || !(0..=32).contains(&border) || !(0..=128).contains(&title_bar) {
        return None;
    }
    Some((x.checked_add(border)?, y.checked_add(title_bar)?))
}

/// Maximum allowed client-side shadow margin on any edge (in logical pixels),
/// keeping normal toolkit drop shadows while rejecting oversized `wl_buffer`
/// surfaces.
pub(super) const MAX_SHADOW_MARGIN: i32 = 256;

/// [`kwin_surface_origin`] for a client that draws its own shadow around the
/// window, from where KWin's helper places its surface. The toolkit's frame is
/// either that whole surface (GTK 3, Chromium) or the window inside it
/// (Firefox); any other frame is not explained.
pub(super) fn kwin_shadowed_surface_origin(
    listed: (i32, i32, u32, u32),
    frame: (i32, i32, i32, i32),
    placement: &crate::wayland::kwin_capture::Placement,
) -> Option<(i32, i32)> {
    if frame.0 < 0 || frame.1 < 0 || frame.2 <= 0 || frame.3 <= 0 {
        return None;
    }
    // KWin's geometry is fractional under a display scale.
    let near = |a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)| {
        a.0.abs_diff(b.0) <= 1
            && a.1.abs_diff(b.1) <= 1
            && a.2.abs_diff(b.2) <= 1
            && a.3.abs_diff(b.3) <= 1
    };
    let (window, surface) = (placement.frame, placement.surface?);
    let listed = (
        listed.0,
        listed.1,
        i32::try_from(listed.2).ok()?,
        i32::try_from(listed.3).ok()?,
    );
    // A window that moved or resized since it was listed proves nothing.
    if !near(listed, (window.x, window.y, window.w, window.h)) {
        return None;
    }
    let left = window.x.checked_sub(surface.x)?;
    let top = window.y.checked_sub(surface.y)?;
    let right = surface.w.checked_sub(left.checked_add(window.w)?)?;
    let bottom = surface.h.checked_sub(top.checked_add(window.h)?)?;
    let around = window.w > 0
        && window.h > 0
        && [left, top, right, bottom]
            .into_iter()
            .all(|margin| (0..=MAX_SHADOW_MARGIN).contains(&margin));
    let whole = (frame.0, frame.1) == (0, 0) && near(frame, (0, 0, surface.w, surface.h));
    (around && (whole || near(frame, (left, top, window.w, window.h))))
        .then_some((surface.x, surface.y))
}

/// Where a client's Window extents start on a GNOME desktop, from its toplevel's
/// own Screen extents and where Mutter puts that window. A native Wayland client
/// doesn't know its place on screen, so its toplevel starts at (0,0): with the
/// size of its whole surface, shadow included (GTK 3, Chromium), or of the
/// window Mutter manages (GTK 4). `None` for anything else, such as an XWayland
/// client, whose own Screen extents are right.
pub(super) fn mutter_surface_origin(
    toplevel: (i32, i32, i32, i32),
    placement: crate::wayland::shell_helper::Placement,
) -> Option<(i32, i32)> {
    let (0, 0, width, height) = toplevel else {
        return None;
    };
    let (x, y, window_width, window_height) = placement.frame;
    let sides = width.checked_sub(i32::try_from(window_width).ok()?)?;
    let ends = height.checked_sub(i32::try_from(window_height).ok()?)?;
    // Mutter's geometry is rounded under a display scale.
    if sides.abs() <= 1 && ends.abs() <= 1 {
        return Some((x, y));
    }
    let left = x.checked_sub(placement.surface.0)?;
    let top = y.checked_sub(placement.surface.1)?;
    [left, top, sides.checked_sub(left)?, ends.checked_sub(top)?]
        .into_iter()
        .all(|margin| (0..=MAX_SHADOW_MARGIN).contains(&margin))
        .then_some(placement.surface)
}

/// [`mutter_surface_origin`] of the window `xid`. `None` off GNOME, or without
/// a Shell helper that places the window.
pub(super) async fn mutter_origin(
    pid: u32,
    xid: u64,
    toplevel: Option<&AccessibleProxy<'_>>,
) -> Option<(i32, i32)> {
    let toplevel = toplevel?;
    let placement = bounded_blocking(move || {
        exact_wayland_origin_required(xid)
            .then(|| crate::wayland::shell_helper::window_placement(pid, xid))
            .flatten()
    })
    .await
    .flatten()?;
    mutter_surface_origin(extents_in(toplevel, CoordType::Screen).await?, placement)
}

/// The toplevel `acc` is in: its ancestor right below the application.
pub(super) async fn toplevel_of<'a>(
    conn: &'a AccessibilityConnection,
    acc: &AccessibleProxy<'a>,
) -> Option<AccessibleProxy<'a>> {
    let mut node = acc.clone();
    for _ in 0..MAX_TOPLEVEL_DISTANCE {
        let parent = RawObjectRef::from_atspi(&call(node.parent()).await?.ok()?)?;
        let parent = call(accessible_for(conn, &parent)).await?.ok()?;
        if call(parent.get_role()).await?.ok()? == atspi::Role::Application {
            return Some(node);
        }
        node = parent;
    }
    None
}

/// Ancestors [`toplevel_of`] visits before it gives up on a broken tree.
pub(super) const MAX_TOPLEVEL_DISTANCE: usize = 64;

/// The toplevel of the scoped window in a walk.
pub(super) fn scoped_toplevel<'a, 'b>(
    visited: &'a [Visited<'b>],
    scoped_frame: Option<usize>,
) -> Option<&'a Visited<'b>> {
    let scope = scoped_frame?;
    visited
        .iter()
        .find(|node| node.frame_ordinal == scope && node.depth == 0 && node.has_component)
}

#[derive(Clone, Copy)]
pub(super) struct KwinSurfaceGate {
    pub(super) allowed: bool,
    pub(super) is_popup: bool,
    pub(super) native_wayland: bool,
}

/// Resolve a KWin window's native Wayland surface origin from a refreshed
/// listing and explicit gate checks. Fails closed when KWin capture is not
/// allowed, when `xid` is a popup, when the window is not confirmed native
/// Wayland (for example XWayland), when `pid` or `xid` is zero, when
/// `window.pid` or `placement.pid` does not match `pid`, or when neither
/// KWin's geometry nor the helper's `placement`, asked for only then, fits
/// `frame`.
pub(super) fn resolve_kwin_native_surface(
    windows: &[crate::x11::WindowInfo],
    pid: u32,
    xid: u64,
    frame: (i32, i32, i32, i32),
    placement: impl FnOnce() -> Option<crate::wayland::kwin_capture::Placement>,
    gate: KwinSurfaceGate,
) -> Option<(i32, i32)> {
    if !gate.allowed || gate.is_popup || !gate.native_wayland || pid == 0 || xid == 0 {
        return None;
    }
    let window = windows
        .iter()
        .find(|window| window.xid == xid && window.pid == Some(pid))?;
    let window = (window.x, window.y, window.width, window.height);
    let decorated = match frame {
        (0, 0, width, height) => kwin_surface_origin(window, (width, height)),
        _ => None,
    };
    decorated.or_else(|| {
        let placement = placement()?;
        if placement.pid != pid {
            return None;
        }
        kwin_shadowed_surface_origin(window, frame, &placement)
    })
}

/// How an XWayland window's accessible extents map to KWin's logical pixels,
/// from its accessible `frame` and KWin's listing and `placement` of it. `None`
/// when they don't fit together, for example for a client scaled differently
/// from the display.
///
/// Firefox and GTK report physical pixels, which `display_scale` takes back to
/// logical ones. Chromium and Electron scale their own frame, so it fits as is.
pub(super) fn resolve_kwin_xwayland_client(
    windows: &[crate::x11::WindowInfo],
    pid: u32,
    xid: u64,
    frame: (i32, i32, i32, i32),
    placement: impl FnOnce() -> Option<crate::wayland::kwin_capture::Placement>,
    display_scale: impl FnOnce() -> Option<f64>,
    gate: KwinSurfaceGate,
) -> Option<KwinOrigin> {
    if !gate.allowed || gate.is_popup || gate.native_wayland || pid == 0 || xid == 0 {
        return None;
    }
    if frame.2 <= 0 || frame.3 <= 0 {
        return None;
    }
    let window = windows
        .iter()
        .find(|window| window.xid == xid && window.pid == Some(pid))?;
    let window = (
        window.x,
        window.y,
        i32::try_from(window.width).ok()?,
        i32::try_from(window.height).ok()?,
    );
    // Asked only when the window's own geometry doesn't settle it.
    let surface = std::cell::LazyCell::new(|| {
        placement()
            .filter(|placement| placement.pid == pid)
            .and_then(|placement| placement.surface)
            .map(|surface| (surface.x, surface.y, surface.w, surface.h))
    });
    // GTK 4 doesn't know its place and always says this.
    let unplaced = (frame.0, frame.1) == (0, 0);
    let fit = |frame: (i32, i32, i32, i32), scale| {
        if unplaced {
            let origin = xwayland_surface_origin(window, || *surface, (frame.2, frame.3));
            if let Some(origin) = origin {
                return Some(KwinOrigin::Surface { origin, scale });
            }
        }
        xwayland_frame_fits(window, || *surface, frame).then_some(KwinOrigin::Screen { scale })
    };
    // As is first: a small logical frame could also fit scaled down, but a
    // physical one is too large to fit as is.
    fit(frame, None).or_else(|| {
        let scale = display_scale()?;
        fit(unscale_extents(frame, scale)?, Some(scale))
    })
}

/// Whether KWin puts a client's `frame` where the client says it is: inside
/// KWin's own title bar and borders, if any, or around KWin's window with the
/// shadow the client draws. Only the helper knows that `surface`; without it, an
/// even shadow that falls downwards has to do.
pub(super) fn xwayland_frame_fits(
    window: (i32, i32, i32, i32),
    surface: impl FnOnce() -> Option<(i32, i32, i32, i32)>,
    frame: (i32, i32, i32, i32),
) -> bool {
    // How far `frame` is inside each edge. Both sides round under a display
    // scale, by at most a pixel an edge.
    let insets = |outer: (i32, i32, i32, i32)| {
        let (left, top) = (
            i64::from(frame.0) - i64::from(outer.0),
            i64::from(frame.1) - i64::from(outer.1),
        );
        let right = i64::from(outer.2) - left - i64::from(frame.2);
        let bottom = i64::from(outer.3) - top - i64::from(frame.3);
        [left, top, right, bottom]
    };
    let [left, top, right, bottom] = insets(window);
    // Bottom borders are no larger than title bars, and shadows fall downwards.
    let even = left.abs_diff(right) <= 2 && bottom <= top + 2;
    let border = -1..=32;
    let decorated = border.contains(&left)
        && border.contains(&right)
        && border.contains(&bottom)
        && (-1..=128).contains(&top);
    let shadowed = || match surface() {
        Some(surface) => insets(surface).iter().all(|edge| edge.abs() <= 1),
        None => {
            even && [left, top, right, bottom]
                .iter()
                .all(|edge| (-64..=1).contains(edge))
        }
    };
    (even && decorated) || shadowed()
}

/// Where the frame of a client that only knows its size starts: inside KWin's
/// title bar and equal side and bottom borders. The helper's `surface` says
/// exactly where, unless it is larger than the window and so has a shadow, which
/// GTK 4 leaves out of its frame.
pub(super) fn xwayland_surface_origin(
    window: (i32, i32, i32, i32),
    surface: impl FnOnce() -> Option<(i32, i32, i32, i32)>,
    (width, height): (i32, i32),
) -> Option<(i32, i32)> {
    let fits_window = |surface: &(i32, i32, i32, i32)| {
        i64::from(surface.2) <= i64::from(window.2) + 1
            && i64::from(surface.3) <= i64::from(window.3) + 1
    };
    if let Some(surface) = surface().filter(fits_window) {
        let same = surface.2.abs_diff(width) <= 1 && surface.3.abs_diff(height) <= 1;
        return same.then_some((surface.0, surface.1));
    }
    let sides = window.2.checked_sub(width)?;
    let border = sides / 2;
    let title_bar = window.3.checked_sub(height)?.checked_sub(border)?;
    if !(-1..=64).contains(&sides) || !(-1..=128).contains(&title_bar) {
        return None;
    }
    Some((
        window.0.checked_add(border)?,
        window.1.checked_add(title_bar.max(0))?,
    ))
}

pub(super) fn is_kwin_window_role(role: &str) -> bool {
    matches!(
        role,
        "frame" | "window" | "dialog" | "alert" | "file chooser" | "filler" | "panel"
    )
}

/// Whether KWin's `caption` is the caption of a window the application titles
/// `frame_name`. KWin simplifies whitespace and marks equal captions " <2>",
/// and QtQuick leaves the " — <display name>" suffix out of the frame's name.
pub(super) fn kwin_caption_names(caption: &str, frame_name: &str) -> bool {
    let simplified = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
    let (caption, name) = (simplified(caption), simplified(frame_name));
    if name.is_empty() {
        return false;
    }
    let unmarked = without_kwin_duplicate_marker(&caption);
    let suffix_at = [" — ", " -- "]
        .iter()
        .filter_map(|separator| unmarked.rfind(separator))
        .max();
    // Simplified text never ends in a space, so a separator found here always
    // has a suffix after it.
    name == caption || name == unmarked || suffix_at.is_some_and(|at| name == unmarked[..at])
}

/// `caption` without the " <N>" KWin appends, with a left-to-right mark, to
/// tell windows of equal caption apart.
pub(super) fn without_kwin_duplicate_marker(caption: &str) -> &str {
    caption
        .strip_suffix('\u{200e}')
        .unwrap_or(caption)
        .strip_suffix('>')
        .and_then(|rest| rest.rsplit_once(" <"))
        .filter(|(_, number)| !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit()))
        .map_or(caption, |(title, _)| title)
}

pub(super) fn kwin_owned_top_levels(
    windows: &[crate::x11::WindowInfo],
    pid: u32,
    is_popup: impl Fn(u64) -> bool,
) -> Vec<&crate::x11::WindowInfo> {
    windows
        .iter()
        .filter(|w| w.pid == Some(pid) && !is_popup(w.xid))
        .collect()
}

/// Correlate a KWin top-level window against AT-SPI top-level `(ordinal, role, name)`
/// entries. The caption must name exactly one frame, and that frame's name must
/// fit no other window of the process.
pub(super) fn correlate_kwin_frame(
    frames: &[(usize, &str, &str)],
    owned: &[&crate::x11::WindowInfo],
    xid: u64,
) -> Option<usize> {
    let target = owned.iter().find(|w| w.xid == xid)?;
    let mut matching = frames.iter().filter(|(_, role, name)| {
        is_kwin_window_role(role) && kwin_caption_names(&target.title, name)
    });
    let &(ordinal, _, name) = matching.next()?;
    let unique = matching.next().is_none()
        && owned
            .iter()
            .filter(|w| kwin_caption_names(&w.title, name))
            .count()
            == 1;
    unique.then_some(ordinal)
}

/// Resolve native window `xid` to the ordinal of the application top-level that
/// renders it, or `None` when that cannot be proven. `None` means the walk stays
/// application-wide except on KWin, which withholds ambiguous trees: callers
/// that merely want a tree carry on, and callers that need window identity must
/// refuse.
pub(super) async fn resolve_window_frame(
    conn: &AccessibilityConnection,
    pid: u32,
    xid: u64,
    seeds: &[RawObjectRef],
) -> Option<usize> {
    if crate::wayland::kwin_capture::listed(xid) {
        use crate::wayland::kwin_capture;
        if !kwin_capture::knows_window(xid) {
            return None;
        }
        // Plasma gives exact window IDs, but Qt may expose client-local frames.
        // Match a unique caption on both sides instead of guessing by position.
        if kwin_capture::popup_owner(xid).is_some() {
            return None;
        }
        let windows = bounded_blocking(kwin_capture::list_windows).await?.ok()?;
        let owned =
            kwin_owned_top_levels(&windows, pid, |id| kwin_capture::popup_owner(id).is_some());
        let mut frames = Vec::new();
        for (ordinal, oref) in seeds.iter().enumerate() {
            let acc = call(accessible_for(conn, oref)).await?.ok()?;
            let role = accessible_role_name(&acc).await?.ok()?;
            if !is_kwin_window_role(&role) {
                continue;
            }
            let name = call(acc.name()).await?.ok()?;
            frames.push((ordinal, role, name));
        }
        let borrowed: Vec<_> = frames
            .iter()
            .map(|(ordinal, role, name)| (*ordinal, role.as_str(), name.as_str()))
            .collect();
        return correlate_kwin_frame(&borrowed, &owned, xid);
    }
    let hyprland = crate::wayland::is_wayland() && crate::wayland::hyprland::is_session();
    // Before the single-root shortcut: niri may list a window whose root is
    // not exported yet, and the one root then belongs to another window.
    let niri = !hyprland && crate::wayland::is_wayland() && crate::wayland::niri::is_session();
    // Sway names a native window by its container id. An id Sway does not
    // list for this pid keeps the routes below.
    let sway = if hyprland || niri || !crate::wayland::is_wayland() {
        None
    } else {
        crate::wayland::window_tree::snapshot().and_then(|windows| tree_clients(&windows, pid, xid))
    };
    let on_sway = sway.is_some();
    if hyprland || niri || on_sway {
        let (owned, target): OwnedClients = if let Some(sway) = sway {
            sway
        } else if hyprland {
            let windows = crate::wayland::hyprland::list_windows().ok()?;
            let owned: Vec<_> = windows.iter().filter(|window| window.pid == pid).collect();
            let target = owned.iter().position(|window| window.address == xid)?;
            let owned = owned
                .iter()
                .map(|window| {
                    (
                        window.title.clone(),
                        window.width,
                        window.height,
                        is_chromium_web_app_id(&window.app_id),
                    )
                })
                .collect();
            (owned, target)
        } else {
            // An X11 client's niri pid is xwayland-satellite's, so it never
            // matches and its walk stays unscoped.
            let windows = crate::wayland::niri::list_windows().ok()?;
            let owned: Vec<_> = windows
                .iter()
                .filter(|window| window.pid == Some(pid))
                .collect();
            let target = owned.iter().position(|window| window.id == xid)?;
            let owned = owned.iter().map(|window| niri_client(window)).collect();
            (owned, target)
        };
        let chromium = std::fs::read_link(format!("/proc/{pid}/exe"))
            .ok()
            .and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .is_some_and(|name| crate::chromium::is_chromium_identity(&name));
        let mut frames = Vec::new();
        for (ordinal, oref) in seeds.iter().enumerate() {
            let acc = call(accessible_for(conn, oref)).await?.ok()?;
            let role = accessible_role_name(&acc).await?.ok()?;
            if !is_window_role(&role) {
                continue;
            }
            let title = call(acc.name()).await?.ok()?;
            let browser_root = if chromium {
                call(acc.get_attributes())
                    .await?
                    .ok()?
                    .get("class")
                    .is_some_and(|class| is_browser_root_class(class))
            } else {
                false
            };
            let size = if browser_root {
                let (_, _, width, height) = extents_in(&acc, CoordType::Screen).await?;
                Some((width, height))
            } else {
                None
            };
            frames.push(HyprlandFrame {
                ordinal,
                title,
                browser_root,
                size,
            });
        }
        let clients = owned
            .iter()
            .map(|(title, width, height, web_app)| (title.as_str(), *width, *height, *web_app))
            .collect::<Vec<_>>();
        return if niri || on_sway {
            correlate_niri_frame(&frames, &clients, target, seeds.len())
        } else {
            correlate_hyprland_frame(&frames, &clients, target)
        };
    }
    if crate::wayland::is_wayland() && !crate::wayland::shell_helper::gnome_shell_session() {
        if let Some(ordinal) = (0..seeds.len()).find(|&i| accessibility_window_id(pid, i) == xid) {
            return Some(ordinal);
        }
    }
    if seeds.len() == 1 {
        // One top-level: on X11, and on compositors without a GNOME Shell,
        // the caller's window is the only thing this application could be
        // showing, and no geometry round-trip can make that more certain.
        // GNOME's AT-SPI tree can omit a window the Shell has mapped, so
        // there the Shell must vouch for it (`lone_top_level_renders`).
        let proven = !crate::wayland::is_wayland()
            || bounded_blocking(move || lone_top_level_proves_window(pid, xid))
                .await
                .unwrap_or(false);
        if proven {
            return Some(0);
        }
    }
    if crate::wayland::is_wayland() {
        return None;
    }
    // A popup menu / popover is an override-redirect window the WM's client
    // list never carries: describe it from the server directly, and let it
    // correlate with the toolkit's popup toplevels (role `window` for GTK
    // menus, `menu` / `popup menu` elsewhere).
    let natives = crate::x11::list_windows(Some(pid));
    let (window, popup) = match natives.iter().find(|candidate| candidate.xid == xid) {
        Some(window) => (window.clone(), false),
        None => (
            crate::x11::window_info(xid).filter(|w| w.is_on_screen)?,
            true,
        ),
    };
    let mut candidates: Vec<(usize, (i32, i32, i32, i32))> = Vec::new();
    for (ordinal, oref) in seeds.iter().enumerate() {
        let Some(Ok(acc)) = call(accessible_for(conn, oref)).await else {
            continue;
        };
        // Menus, tooltips and other transients are top-level accessibles too;
        // only real windows can correspond to a managed native window id.
        let role = match accessible_role_name(&acc).await {
            Some(Ok(role)) => role,
            _ => continue,
        };
        let real_window = is_window_role(&role);
        let popup_toplevel = matches!(role.as_str(), "window" | "menu" | "popup menu");
        if !(real_window || (popup && popup_toplevel)) {
            continue;
        }
        if let Some(extents) = extents_in(&acc, CoordType::Screen).await {
            candidates.push((ordinal, extents));
        }
    }
    let resolved = settled_frame_match(&candidates, &window, &natives, || {
        crate::x11::window_info(xid)
    });
    if resolved.is_none() {
        tracing::debug!(
            "could not correlate xid {xid} to one of pid {pid}'s {} top-level frame(s); \
             walk stays application-scoped",
            candidates.len()
        );
    }
    resolved
}

/// Enumerate top-level windows from the AT-SPI registry — the window-listing
/// fallback for Wayland compositors that DON'T implement
/// `zwlr_foreign_toplevel_management` (GNOME Mutter, KDE KWin). Native Wayland
/// apps have no X11 XID and Mutter/KWin expose no foreign-toplevel list, so
/// `wayland::list_windows` comes back empty there and the whole element flow
/// (get_window_state -> click by element_index) is unreachable — even though the
/// AT-SPI tree itself is keyed by PID and works fine (see `walk_tree_bounded`,
/// whose walk ignores the xid). This bridges that gap: it returns one
/// [`WindowInfo`] per application top-level frame, with a SYNTHETIC but stable
/// `xid`. Downstream `get_window_state` / `click` walk the tree by PID and never
/// dereference the xid against X11, so the synthetic value only needs to be
/// non-zero and to round-trip back from the caller.
pub fn list_windows(filter_pid: Option<u32>) -> Vec<crate::x11::WindowInfo> {
    list_windows_checked(filter_pid).unwrap_or_default()
}

pub(crate) fn list_windows_checked(
    filter_pid: Option<u32>,
) -> anyhow::Result<Vec<crate::x11::WindowInfo>> {
    if tokio::runtime::Handle::try_current().is_ok() {
        return std::thread::spawn(move || list_windows_blocking(filter_pid))
            .join()
            .map_err(|_| anyhow!("atspi list_windows worker panicked"))?;
    }
    list_windows_blocking(filter_pid)
}

/// Stacking position (`_NET_CLIENT_LIST_STACKING`, bottom-to-top) for an
/// AT-SPI frame, joined to the X11 toplevels of the same pid by title (the
/// AT-SPI xid is synthetic). `None` when X11 does not know the window.
pub(super) fn z_index_from_stacking(
    stacking: &[crate::x11::WindowInfo],
    pid: u32,
    title: &str,
) -> Option<usize> {
    let same_pid: Vec<&crate::x11::WindowInfo> =
        stacking.iter().filter(|w| w.pid == Some(pid)).collect();
    same_pid
        .iter()
        .find(|w| w.title == title)
        .copied()
        .or_else(|| (same_pid.len() == 1).then(|| same_pid[0]))
        .and_then(|w| w.z_index)
}

pub(super) fn list_windows_blocking(
    filter_pid: Option<u32>,
) -> anyhow::Result<Vec<crate::x11::WindowInfo>> {
    use crate::x11::WindowInfo;
    // X11 knows the stacking order the AT-SPI registry does not; on an X
    // session the frames get their `z_index` from it so callers can rank
    // an app's dialog above the main window it covers.
    let stacking: Vec<WindowInfo> = if crate::wayland::is_wayland() {
        Vec::new()
    } else {
        crate::x11::list_windows(filter_pid)
    };
    runtime().block_on(async {
        let work = async {
            let conn = shared_connection().await?;
            let zconn = conn.connection();
            let root = match call(conn.root_accessible_on_registry()).await {
                Some(Ok(r)) => r,
                Some(Err(e)) => return Err(anyhow!("AT-SPI registry root failed: {e}")),
                None => return Err(anyhow!("AT-SPI registry root timed out")),
            };
            let dbus = atspi::zbus::fdo::DBusProxy::new(zconn)
                .await
                .map_err(|e| anyhow!("DBus proxy unavailable: {e}"))?;
            let apps = match call(root.get_children()).await {
                Some(Ok(a)) => a,
                Some(Err(e)) => return Err(anyhow!("AT-SPI registry children failed: {e}")),
                None => return Err(anyhow!("AT-SPI registry children timed out")),
            };
            let mut out: Vec<WindowInfo> = Vec::new();
            let mut registrations = Vec::new();
            let mut counts = HashMap::<u32, usize>::new();
            for app_ref in apps {
                // Skip apps that can't answer the pid query (modal-grabbed) and
                // apps that don't match the filter.
                let cpid = match call(pid_of(&dbus, &app_ref)).await {
                    Some(Some(p)) => p,
                    _ => continue,
                };
                if let Some(want) = filter_pid {
                    if cpid != want {
                        continue;
                    }
                }
                *counts.entry(cpid).or_default() += 1;
                registrations.push((cpid, app_ref));
            }
            for (cpid, app_ref) in registrations {
                let app_ref = match RawObjectRef::from_atspi(&app_ref) {
                    Some(app_ref) => app_ref,
                    None => continue,
                };
                let app = match call(accessible_for(conn, &app_ref)).await {
                    Some(Ok(a)) => a,
                    _ => continue,
                };
                let app_name = call(app.name())
                    .await
                    .and_then(|r| r.ok())
                    .unwrap_or_default();
                let frames = match call(app.get_children()).await {
                    Some(Ok(c)) => c,
                    _ => Vec::new(),
                };
                let mut emitted = 0usize;
                for (i, frame_ref) in frames.iter().enumerate() {
                    let frame_ref = match RawObjectRef::from_atspi(frame_ref) {
                        Some(frame_ref) => frame_ref,
                        None => continue,
                    };
                    let frame = match call(accessible_for(conn, &frame_ref)).await {
                        Some(Ok(f)) => f,
                        _ => continue,
                    };
                    let role = accessible_role_name(&frame)
                        .await
                        .and_then(|r| r.ok())
                        .unwrap_or_default();
                    if !is_window_role(&role) {
                        continue;
                    }
                    let title = call(frame.name())
                        .await
                        .and_then(|r| r.ok())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| app_name.clone());
                    let geometry = extents_in(&frame, CoordType::Screen).await;
                    let (observed_x, observed_y, width, height) = geometry
                        .filter(|(_, _, width, height)| *width > 0 && *height > 0)
                        .map(|(x, y, width, height)| {
                            (x, y, width.max(0) as u32, height.max(0) as u32)
                        })
                        .unwrap_or((0, 0, 0, 0));
                    // On native Wayland, AT-SPI frame extents can be a stale
                    // toolkit default even when the compositor has already
                    // placed the window elsewhere. Prefer compositor metadata
                    // by pid/title so list_windows and later element geometry
                    // share the same screen origin.
                    let (x, y) = prefer_authoritative_wayland_origin(
                        authoritative_wayland_origin(cpid, 0, Some(&title)),
                        Some((observed_x, observed_y)),
                    )
                    .unwrap_or((observed_x, observed_y));
                    let xid = if counts[&cpid] > 1 && crate::wayland::is_wayland() {
                        registration_window_id(cpid, &app_ref.name, &frame_ref)
                    } else {
                        accessibility_window_id(cpid, i)
                    };
                    let z_index = z_index_from_stacking(&stacking, cpid, &title);
                    out.push(WindowInfo {
                        xid,
                        pid: Some(cpid),
                        app_name: app_name.clone(),
                        title,
                        is_on_screen: width > 0 && height > 0,
                        z_index,
                        x,
                        y,
                        width,
                        height,
                    });
                    emitted += 1;
                }
                // App with no enumerable top-level frame still gets one handle so
                // the by-pid AT-SPI element flow stays reachable.
                if emitted == 0 {
                    out.push(WindowInfo {
                        xid: (cpid as u64).max(1),
                        pid: Some(cpid),
                        app_name: app_name.clone(),
                        title: app_name,
                        is_on_screen: true,
                        z_index: None,
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 0,
                    });
                }
            }
            let framed: HashSet<_> = out
                .iter()
                .filter_map(|window| window.pid.filter(|&pid| window.xid != u64::from(pid)))
                .collect();
            out.retain(|window| {
                !window
                    .pid
                    .is_some_and(|pid| window.xid == u64::from(pid) && framed.contains(&pid))
            });
            Ok::<_, anyhow::Error>(out)
        };
        match tokio::time::timeout(OP_TIMEOUT, work).await {
            Ok(Ok(v)) => Ok(v),
            Ok(Err(e)) => {
                tracing::debug!("atspi list_windows failed: {e}");
                Err(e)
            }
            Err(_) => {
                tracing::debug!("atspi list_windows timed out");
                Err(anyhow!("AT-SPI list_windows timed out"))
            }
        }
    })
}

/// Text of the tooltips `pid` currently shows, read from its AT-SPI
/// top-levels of role `tool tip` (GTK, Qt and LibreOffice publish the tooltip
/// window there while it is mapped). Reads only the name of the tooltip and of
/// its first labelled descendants. A GTK2/gail application is skipped: a
/// gail tooltip-role object answers `name` with a `g_message` (the "GIMP
/// Message" dialog, see the walk's tooltip rule), so its tooltips are read
/// from pixels instead. Bounded by [`INPUT_QUERY_BUDGET`]; empty on any miss.
pub(crate) fn tooltip_texts(pid: u32) -> Vec<String> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Some(app) = app_for_pid(conn, pid).await? else {
                return Ok(Vec::new());
            };
            if toolkit_of(&app)
                .await
                .is_some_and(|toolkit| toolkit.eq_ignore_ascii_case("gail"))
            {
                return Ok(Vec::new());
            }
            let zconn = conn.connection();
            let root = RawObjectRef {
                name: app.inner().destination().to_string(),
                path: app.inner().path().to_string(),
            };
            let mut texts = Vec::new();
            for top in raw_children(zconn, &root).await.unwrap_or_default() {
                let Some(Ok(acc)) = call(accessible_for(conn, &top)).await else {
                    continue;
                };
                let Some(Ok(role)) = accessible_role_name(&acc).await else {
                    continue;
                };
                if !is_tooltip_role(&role) {
                    continue;
                }
                let mut text = call(acc.name())
                    .await
                    .and_then(Result::ok)
                    .unwrap_or_default();
                if text.trim().is_empty() {
                    for child in raw_children(zconn, &top).await.unwrap_or_default() {
                        if let Some(Ok(label)) = call(accessible_for(conn, &child)).await {
                            if let Some(Ok(name)) = call(label.name()).await {
                                if !name.trim().is_empty() {
                                    text = name;
                                    break;
                                }
                            }
                        }
                    }
                }
                if !text.trim().is_empty() {
                    texts.push(text.trim().to_owned());
                }
            }
            Ok(texts)
        },
        || Ok(Vec::new()),
    )
    .unwrap_or_default()
}

#[cfg(test)]
mod mutter_surface_origin_tests {
    use super::{mutter_surface_origin, MAX_SHADOW_MARGIN};
    use crate::wayland::shell_helper::Placement;

    // Toplevels of the harness apps on GNOME Shell 46, as measured.
    const GTK3: Placement = Placement {
        frame: (118, 128, 560, 757),
        surface: (92, 105),
    };
    const CHROMIUM: Placement = Placement {
        frame: (678, 128, 896, 736),
        surface: (656, 109),
    };
    const GTK4: Placement = Placement {
        frame: (118, 885, 420, 187),
        surface: (104, 873),
    };

    #[test]
    fn extents_start_where_the_rectangle_the_toolkit_means_does() {
        assert_eq!(
            mutter_surface_origin((0, 0, 612, 809), GTK3),
            Some((92, 105))
        );
        assert_eq!(
            mutter_surface_origin((0, 0, 940, 780), CHROMIUM),
            Some((656, 109))
        );
        assert_eq!(
            mutter_surface_origin((0, 0, 420, 187), GTK4),
            Some((118, 885))
        );
        // A maximized or tiled window has no shadow.
        let flush = Placement {
            frame: (0, 32, 1920, 1048),
            surface: (0, 32),
        };
        assert_eq!(
            mutter_surface_origin((0, 0, 1920, 1048), flush),
            Some((0, 32))
        );
    }

    #[test]
    fn a_client_that_knows_its_place_or_does_not_fit_has_no_origin_here() {
        let (x, y) = GTK3.surface;
        for toplevel in [
            (x, y, 612, 809),
            (0, 0, 0, 0),
            (0, 0, 585, 809),
            (0, 0, 612, 779),
            (0, 0, 560 + 26 + MAX_SHADOW_MARGIN + 1, 809),
            (0, 0, i32::MIN, i32::MAX),
        ] {
            assert_eq!(mutter_surface_origin(toplevel, GTK3), None, "{toplevel:?}");
        }
    }
}

#[cfg(test)]
mod kwin_surface_origin_tests {
    use super::{
        kwin_shadowed_surface_origin, kwin_surface_origin, resolve_kwin_native_surface,
        resolve_kwin_xwayland_client, screen_answer_overrides_window, KwinOrigin, KwinSurfaceGate,
    };
    use crate::wayland::kwin_capture::Placement;
    use crate::x11::WindowInfo;

    fn sample_window(
        xid: u64,
        pid: Option<u32>,
        (x, y, width, height): (i32, i32, u32, u32),
    ) -> WindowInfo {
        WindowInfo {
            xid,
            pid,
            app_name: "app".into(),
            title: "title".into(),
            is_on_screen: true,
            z_index: Some(0),
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn a_surface_starts_below_the_title_bar() {
        let window = (140, 32, 1000, 736);
        assert_eq!(kwin_surface_origin(window, (1000, 700)), Some((140, 68)));
        // Side and bottom borders of 4.
        assert_eq!(kwin_surface_origin(window, (992, 696)), Some((144, 68)));
        // Client-side decorations: KWin draws nothing.
        assert_eq!(kwin_surface_origin(window, (1000, 736)), Some((140, 32)));
    }

    #[test]
    fn a_frame_that_does_not_fit_has_no_origin() {
        let window = (140, 32, 1000, 736);
        for frame in [(1052, 788), (999, 700), (500, 350), (1000, 400), (0, 0)] {
            assert_eq!(kwin_surface_origin(window, frame), None, "{frame:?}");
        }
        // An unrealized frame reports no size, which a small window would fit.
        assert_eq!(kwin_surface_origin((10, 10, 60, 100), (0, 0)), None);
    }

    #[test]
    fn extreme_bounds_never_overflow() {
        for (window, frame) in [
            // Guard-false extremes that would panic under eager addition.
            ((i32::MAX, 0, 1000, 736), (1, 700)),
            ((i32::MIN, 0, 100, 736), (200, 700)),
            ((0, i32::MAX, 1000, 1000), (1000, 1)),
            ((0, i32::MIN, 1000, 100), (1000, 200)),
            // Guard-true offsets that overflow i32.
            ((i32::MAX, 32, 1000, 736), (992, 696)),
            ((i32::MAX - 3, 32, 1000, 736), (992, 696)),
            ((140, i32::MAX, 1000, 736), (1000, 700)),
            ((140, i32::MAX - 35, 1000, 736), (1000, 700)),
            // Unrepresentable sizes and negative frames.
            ((0, 0, u32::MAX, 736), (1000, 700)),
            ((0, 0, 1000, u32::MAX), (1000, 700)),
            ((0, 0, 1000, 736), (i32::MIN, i32::MIN)),
            ((i32::MAX, i32::MAX, 1000, 736), (i32::MAX, i32::MAX)),
        ] {
            assert_eq!(
                kwin_surface_origin(window, frame),
                None,
                "{window:?} / {frame:?}"
            );
        }
        assert_eq!(
            kwin_surface_origin((i32::MAX - 4, 32, 1000, 736), (992, 696)),
            Some((i32::MAX, 68))
        );
        assert_eq!(
            kwin_surface_origin((140, i32::MAX - 36, 1000, 736), (1000, 700)),
            Some((140, i32::MAX))
        );
        assert_eq!(
            kwin_surface_origin((i32::MAX, i32::MAX, 1000, 736), (1000, 736)),
            Some((i32::MAX, i32::MAX))
        );
        assert_eq!(
            kwin_surface_origin((i32::MIN, i32::MIN, 1000, 736), (992, 696)),
            Some((i32::MIN + 4, i32::MIN + 36))
        );
    }

    const WINDOW: (i32, i32, u32, u32) = (417, 249, 500, 347);
    const SURFACE: (i32, i32, i32, i32) = (391, 226, 552, 399);

    fn placed_with_pid(
        pid: u32,
        (x, y, w, h): (i32, i32, u32, u32),
        surface: Option<(i32, i32, i32, i32)>,
    ) -> Placement {
        let mut window =
            serde_json::json!({"uuid": "a", "pid": pid, "x": x, "y": y, "w": w, "h": h});
        if let Some((x, y, w, h)) = surface {
            window["surface"] = serde_json::json!({"x": x, "y": y, "w": w, "h": h});
        }
        serde_json::from_value(window).unwrap()
    }

    fn placed(window: (i32, i32, u32, u32), surface: Option<(i32, i32, i32, i32)>) -> Placement {
        placed_with_pid(42, window, surface)
    }

    #[test]
    fn a_shadowed_surface_starts_where_the_helper_says() {
        let origin =
            |frame| kwin_shadowed_surface_origin(WINDOW, frame, &placed(WINDOW, Some(SURFACE)));
        // GTK 3 and Chromium report the whole surface, Firefox the window in it.
        assert_eq!(origin((0, 0, 552, 399)), Some((391, 226)));
        assert_eq!(origin((26, 23, 500, 347)), Some((391, 226)));
        // A pixel of rounding under a display scale still fits; more doesn't.
        assert_eq!(origin((0, 0, 551, 400)), Some((391, 226)));
        for frame in [
            (0, 0, 550, 399),
            (0, 0, 500, 347),
            (-1, 0, 552, 399),
            (26, 23, 552, 399),
            (24, 23, 500, 347),
            (0, 0, 0, 0),
        ] {
            assert_eq!(origin(frame), None, "{frame:?}");
        }
    }

    #[test]
    fn a_surface_that_is_stale_or_not_around_its_window_is_refused() {
        let origin = |listed, window, surface| {
            kwin_shadowed_surface_origin(listed, (0, 0, 552, 399), &placed(window, surface))
        };
        // Unmaximized between the two reads.
        assert_eq!(origin((0, 0, 1920, 1080), WINDOW, Some(SURFACE)), None);
        assert_eq!(origin(WINDOW, WINDOW, None), None);
        for surface in [
            (418, 249, 552, 399),
            (391, 226, 552, 300),
            (391, 226, 0, 0),
            (i32::MIN, 226, 552, 399),
        ] {
            assert_eq!(origin(WINDOW, WINDOW, Some(surface)), None, "{surface:?}");
        }
        assert_eq!(
            kwin_shadowed_surface_origin(
                (5, 5, 0, 0),
                (0, 0, 1, 1),
                &placed((5, 5, 0, 0), Some((5, 5, 0, 0)))
            ),
            None
        );
    }

    #[test]
    fn shadowed_surface_rejects_partial_containment_bad_frames_and_huge_margins() {
        // Surface wider/taller than the window but shifted so its right or bottom
        // edge stops short of the window, or strictly smaller than the window.
        for surface in [
            (391, 226, 525, 399),
            (391, 226, 500, 399),
            (391, 226, 552, 369),
            (391, 226, 552, 347),
            (417, 249, 499, 347),
            (417, 249, 500, 346),
        ] {
            let frame = (0, 0, surface.2, surface.3);
            assert_eq!(
                kwin_shadowed_surface_origin(WINDOW, frame, &placed(WINDOW, Some(surface))),
                None,
                "surface {surface:?} does not contain window on right/bottom"
            );
        }

        // Unrealized (0, 0, 0, 0) frame against a 1x1 window/surface must fail
        // rather than match within the 1px display-scale tolerance.
        let tiny = placed((5, 5, 1, 1), Some((5, 5, 1, 1)));
        for frame in [(0, 0, 0, 0), (0, 0, 0, 1), (0, 0, 1, 0), (0, 0, -1, 1)] {
            assert_eq!(
                kwin_shadowed_surface_origin((5, 5, 1, 1), frame, &tiny),
                None,
                "{frame:?}"
            );
        }

        // Negative frame offsets are rejected even when left/top margins are 0.
        let tight = placed(WINDOW, Some((417, 249, 500, 347)));
        for frame in [(-1, 0, 500, 347), (0, -1, 500, 347), (-1, -1, 500, 347)] {
            assert_eq!(
                kwin_shadowed_surface_origin(WINDOW, frame, &tight),
                None,
                "{frame:?}"
            );
        }

        // Maximum shadow margin (256) on all four edges is accepted.
        let max_surface = (417 - 256, 249 - 256, 500 + 512, 347 + 512);
        assert_eq!(
            kwin_shadowed_surface_origin(
                WINDOW,
                (0, 0, max_surface.2, max_surface.3),
                &placed(WINDOW, Some(max_surface)),
            ),
            Some((161, -7))
        );
        assert_eq!(
            kwin_shadowed_surface_origin(
                WINDOW,
                (256, 256, 500, 347),
                &placed(WINDOW, Some(max_surface)),
            ),
            Some((161, -7))
        );

        // Any single margin above 256 is rejected (both whole-surface and
        // inner-window toolkit frames).
        for (surface, frame) in [
            ((417 - 257, 249, 500 + 257, 347), (0, 0, 500 + 257, 347)),
            ((417 - 257, 249, 500 + 257, 347), (257, 0, 500, 347)),
            ((417, 249 - 257, 500, 347 + 257), (0, 0, 500, 347 + 257)),
            ((417, 249, 500 + 257, 347), (0, 0, 500 + 257, 347)),
            ((417, 249, 500, 347 + 257), (0, 0, 500, 347 + 257)),
        ] {
            assert_eq!(
                kwin_shadowed_surface_origin(WINDOW, frame, &placed(WINDOW, Some(surface))),
                None,
                "oversized margin {surface:?} / {frame:?}"
            );
        }

        // Extreme dimensions must not overflow checked containment math.
        assert_eq!(
            kwin_shadowed_surface_origin(
                (0, 0, i32::MAX as u32, 10),
                (0, 0, i32::MAX, 10),
                &placed((0, 0, i32::MAX as u32, 10), Some((-1, 0, i32::MAX, 10))),
            ),
            None
        );
    }

    #[test]
    fn shadowed_surface_rejects_helper_placement_pid_mismatch() {
        let allow = KwinSurfaceGate {
            allowed: true,
            is_popup: false,
            native_wayland: true,
        };
        let xid = 0xE000_0001;
        let windows = [sample_window(xid, Some(42), WINDOW)];
        for placement_pid in [0, 43] {
            let mut asked = false;
            let origin = resolve_kwin_native_surface(
                &windows,
                42,
                xid,
                (0, 0, 552, 399),
                || {
                    asked = true;
                    Some(placed_with_pid(placement_pid, WINDOW, Some(SURFACE)))
                },
                allow,
            );
            assert_eq!(
                (origin, asked),
                (None, true),
                "placement pid {placement_pid}"
            );
        }
    }

    #[test]
    fn the_helper_is_asked_only_for_an_allowed_window_kwin_does_not_explain() {
        let allow = KwinSurfaceGate {
            allowed: true,
            is_popup: false,
            native_wayland: true,
        };
        let xid = 0xE000_0001;
        let windows = [sample_window(xid, Some(42), WINDOW)];
        let shadowed = (0, 0, 552, 399);
        let ask = |pid, frame, gate| {
            let mut asked = false;
            let placement = || {
                asked = true;
                Some(placed(WINDOW, Some(SURFACE)))
            };
            let origin = resolve_kwin_native_surface(&windows, pid, xid, frame, placement, gate);
            (origin, asked)
        };
        assert_eq!(ask(42, shadowed, allow), (Some((391, 226)), true));
        // A title bar, and GTK 4, which reports the window from its own corner.
        assert_eq!(ask(42, (0, 0, 500, 311), allow), (Some((417, 285)), false));
        assert_eq!(ask(42, (0, 0, 500, 347), allow), (Some((417, 249)), false));
        // A client that knows its place on screen keeps the general path.
        assert_eq!(ask(42, (417, 249, 500, 347), allow), (None, true));
        assert_eq!(ask(43, shadowed, allow), (None, false));
        for gate in [
            KwinSurfaceGate {
                allowed: false,
                ..allow
            },
            KwinSurfaceGate {
                is_popup: true,
                ..allow
            },
            KwinSurfaceGate {
                native_wayland: false,
                ..allow
            },
        ] {
            assert_eq!(ask(42, shadowed, gate), (None, false));
        }
    }

    #[test]
    fn a_native_surface_needs_its_own_pid_and_window_id() {
        let gate = KwinSurfaceGate {
            allowed: true,
            is_popup: false,
            native_wayland: true,
        };
        let xid = 0xE000_0001;
        let bounds = (140, 32, 1000, 736);
        let resolve = |listed_xid, listed_pid, pid, xid| {
            let windows = [sample_window(listed_xid, listed_pid, bounds)];
            resolve_kwin_native_surface(&windows, pid, xid, (0, 0, 992, 696), || None, gate)
        };
        assert_eq!(resolve(xid, Some(42), 42, xid), Some((144, 68)));
        for (listed_xid, listed_pid, pid, asked_xid) in [
            (xid, Some(42), 43, xid),
            (xid, Some(42), 42, xid + 1),
            (xid, None, 42, xid),
            (xid, Some(0), 0, xid),
            (0, Some(42), 42, 0),
        ] {
            assert_eq!(resolve(listed_xid, listed_pid, pid, asked_xid), None);
        }
    }

    #[test]
    fn only_a_native_window_at_the_screen_corner_is_attested() {
        let xid = 0xE000_0001;
        let windows = [sample_window(xid, Some(42), (0, 0, 1000, 736))];
        let resolve = |native_wayland| {
            let gate = KwinSurfaceGate {
                allowed: true,
                is_popup: false,
                native_wayland,
            };
            resolve_kwin_native_surface(&windows, 42, xid, (0, 0, 1000, 736), || None, gate)
        };
        assert_eq!(resolve(true), Some((0, 0)));
        // Under XWayland the screen extents stay authoritative.
        assert_eq!(resolve(false), None);
        assert!(screen_answer_overrides_window(
            (70, 110, 200, 40),
            None,
            false
        ));
    }

    #[test]
    fn a_decorated_xwayland_window_needs_neither_the_helper_nor_the_scale() {
        let id = 0xE000_0001;
        let gate = KwinSurfaceGate {
            allowed: true,
            is_popup: false,
            native_wayland: false,
        };
        // Electron under KWin's title bar, and Firefox at 100%.
        for (window, frame) in [
            ((660, 364, 600, 436), (660, 400, 600, 400)),
            ((830, 507, 700, 500), (830, 507, 700, 500)),
        ] {
            let origin = resolve_kwin_xwayland_client(
                &[sample_window(id, Some(42), window)],
                42,
                id,
                frame,
                || panic!("asked the helper"),
                || panic!("asked for the display scale"),
                gate,
            );
            assert_eq!(origin, Some(KwinOrigin::Screen { scale: None }));
        }
    }

    #[test]
    fn an_xwayland_client_is_placed_only_where_kwin_puts_it() {
        let id = 0xE000_0001;
        let place = |window, frame, surface: Option<_>, scale: f64, gate| {
            let windows = [sample_window(id, Some(42), window)];
            let placement = || surface.map(|surface| placed(window, Some(surface)));
            let scale = || Some(scale);
            resolve_kwin_xwayland_client(&windows, 42, id, frame, placement, scale, gate)
        };
        let gate = KwinSurfaceGate {
            allowed: true,
            is_popup: false,
            native_wayland: false,
        };
        let screen = |scale| Some(KwinOrigin::Screen { scale });
        let surface_at = |origin, scale| Some(KwinOrigin::Surface { origin, scale });

        // Electron under KWin's title bar, without a helper.
        let electron = (660, 364, 600, 436);
        let frame = (660, 400, 600, 400);
        assert_eq!(place(electron, frame, None, 1.0, gate), screen(None));
        // Chromium rounds its frame outwards on displays at 110% and 175%.
        for (window, frame, scale) in [
            ((571, 307, 601, 437), (570, 343, 602, 402), 1.1),
            ((430, 220, 601, 437), (429, 256, 602, 400), 1.75),
        ] {
            assert_eq!(place(window, frame, None, scale, gate), screen(None));
        }
        // Chromium with its own shadow, at 100% and with the display and the
        // client both at 125%, with and without a helper.
        for (window, frame, surface, scale) in [
            (
                (26, 20, 668, 458),
                (10, 10, 700, 500),
                (10, 10, 700, 500),
                1.0,
            ),
            (
                (26, 20, 669, 458),
                (9, 9, 702, 502),
                (10, 10, 701, 501),
                1.25,
            ),
        ] {
            for surface in [Some(surface), None] {
                assert_eq!(place(window, frame, surface, scale, gate), screen(None));
            }
            // The helper has the last word.
            let elsewhere = Some((surface.0 + 9, surface.1, surface.2, surface.3));
            assert_eq!(place(window, frame, elsewhere, scale, gate), None);
        }

        // Physical pixels on a display at 125%: Firefox inside its shadow, GTK 3
        // with its own and with KWin's title bar, and that with wide borders.
        for (window, frame) in [
            ((500, 264, 701, 501), (625, 330, 876, 626)),
            ((568, 341, 400, 278), (684, 403, 552, 399)),
            ((568, 341, 400, 277), (710, 426, 500, 346)),
            ((558, 336, 419, 286), (698, 420, 524, 358)),
        ] {
            assert_eq!(place(window, frame, None, 1.25, gate), screen(Some(1.25)));
            assert_eq!(place(window, frame, None, 1.0, gate), None);
        }

        // GTK 4 with its own and with KWin's title bar, at 100% and 125%.
        let physical = (0, 0, 500, 300);
        for (window, scale, client_scale, origin) in [
            ((710, 450, 500, 300), 1.0, None, (710, 450)),
            ((710, 432, 500, 336), 1.0, None, (710, 468)),
            ((568, 360, 400, 240), 1.25, Some(1.25), (568, 360)),
            ((568, 341, 400, 277), 1.25, Some(1.25), (568, 378)),
        ] {
            assert_eq!(
                place(window, physical, None, scale, gate),
                surface_at(origin, client_scale)
            );
        }
        // With wide borders the helper's surface is exact.
        assert_eq!(
            place(
                (558, 336, 419, 286),
                physical,
                Some((568, 373, 400, 240)),
                1.25,
                gate
            ),
            surface_at((568, 373), Some(1.25))
        );
        // A small one in physical pixels: as large as KWin's window with wide
        // borders, and as its own surface with the shadow in logical pixels.
        for (window, frame, surface, origin) in [
            (
                (552, 336, 160, 152),
                (0, 0, 160, 125),
                (568, 372, 128, 100),
                (568, 372),
            ),
            (
                (568, 360, 168, 164),
                (0, 0, 210, 205),
                (547, 342, 210, 205),
                (568, 360),
            ),
        ] {
            assert_eq!(
                place(window, frame, Some(surface), 1.25, gate),
                surface_at(origin, Some(1.25))
            );
        }
        // Chromium's shadow in the screen's corner isn't GTK 4 scaled down.
        assert_eq!(
            place((16, 10, 400, 400), (0, 0, 432, 442), None, 1.25, gate),
            screen(None)
        );
        // A small dialog in logical pixels on a scaled display stays as it is.
        assert_eq!(
            place((300, 200, 240, 136), (0, 0, 240, 100), None, 1.25, gate),
            surface_at((300, 236), None)
        );

        // Clients scaled to 125% and 110% on a display at 100%, one of them in
        // the screen's corner.
        let surface = Some((585, 350, 750, 500));
        let window = (585, 314, 750, 536);
        assert_eq!(
            place(window, (468, 280, 600, 400), surface, 1.0, gate),
            None
        );
        let window = (0, 0, 660, 476);
        assert_eq!(place(window, (0, 33, 600, 400), None, 1.0, gate), None);
        // Frames that neither KWin's title bar and borders nor a shadow explain.
        let window = (100, 100, 500, 400);
        for (frame, why) in [
            ((100, 100, 500, 372), "a gap below"),
            ((110, 130, 485, 370), "uneven borders"),
            ((140, 140, 420, 320), "borders too wide"),
            ((100, 300, 500, 200), "title bar too tall"),
            ((90, 90, 530, 440), "uneven shadow"),
            ((20, 20, 660, 560), "shadow too wide"),
            ((0, 0, 500, 200), "title bar too tall for GTK 4"),
        ] {
            assert_eq!(place(window, frame, None, 1.0, gate), None, "{why}");
        }
        // No size, and coordinates that would overflow.
        let corner = (0, 0, 20, 20);
        assert_eq!(place(corner, (0, 0, 0, 0), None, 1.0, gate), None);
        let extreme = (i32::MIN, i32::MAX, i32::MAX, i32::MAX);
        assert_eq!(place(electron, extreme, None, 1.25, gate), None);
        // Native clients, popups and denied windows are never placed here.
        for gate in [
            KwinSurfaceGate {
                native_wayland: true,
                ..gate
            },
            KwinSurfaceGate {
                is_popup: true,
                ..gate
            },
            KwinSurfaceGate {
                allowed: false,
                ..gate
            },
        ] {
            assert_eq!(place(electron, frame, None, 1.0, gate), None);
        }
    }
}

#[cfg(test)]
mod hyprland_frame_tests {
    use super::*;

    fn frame(title: &str) -> HyprlandFrame {
        HyprlandFrame {
            ordinal: 7,
            title: title.into(),
            browser_root: true,
            size: Some((800, 600)),
        }
    }

    #[test]
    fn binds_unique_chromium_profile_title() {
        assert_eq!(
            correlate_hyprland_frame(
                &[frame("Page - Google Chrome - Cua Test")],
                &[
                    ("Page - Google Chrome", 800, 600, false),
                    ("Other", 800, 600, false)
                ],
                0,
            ),
            Some(7)
        );
    }

    #[test]
    fn rejects_generic_prefixes_unknown_roots_and_wrong_sizes() {
        assert!(!chromium_title_matches("Pageant", "Page"));
        assert!(!chromium_title_matches("Page - ", "Page"));
        let mut candidate = frame("Page - Google Chrome - Cua Test");
        candidate.browser_root = false;
        assert_eq!(
            correlate_hyprland_frame(
                &[candidate],
                &[("Page - Google Chrome", 800, 600, false)],
                0
            ),
            None
        );
        assert_eq!(
            correlate_hyprland_frame(
                &[frame("Page - Google Chrome - Cua Test")],
                &[("Page - Google Chrome", 801, 600, false)],
                0,
            ),
            None
        );
    }

    #[test]
    fn rejects_ambiguous_native_and_accessibility_candidates() {
        assert_eq!(
            correlate_hyprland_frame(
                &[frame("Page - Google Chrome - Cua Test")],
                &[
                    ("Page - Google Chrome", 800, 600, false),
                    ("Page - Google Chrome - Cua Test", 800, 600, false),
                ],
                0,
            ),
            None
        );
        assert_eq!(
            correlate_hyprland_frame(
                &[
                    frame("Page - Google Chrome"),
                    frame("Page - Google Chrome - Cua Test"),
                ],
                &[("Page - Google Chrome", 800, 600, false)],
                0,
            ),
            None
        );
    }

    #[test]
    fn niri_binds_only_the_window_a_lone_root_belongs_to() {
        // niri lists A and B for the process; only B's root is exported yet.
        let mut b = frame("B");
        b.browser_root = false;
        b.size = None;
        let clients = [("A", 800, 600, false), ("B", 800, 600, false)];
        assert_eq!(correlate_niri_frame(&[b], &clients, 0, 1), None);
        let mut b = frame("B");
        b.browser_root = false;
        assert_eq!(correlate_niri_frame(&[b], &clients, 1, 1), Some(7));
        // With one window for the process, its lone root is that window's,
        // whatever the toolkit names it.
        assert_eq!(
            correlate_niri_frame(&[frame("untitled")], &[("A", 800, 600, false)], 0, 1),
            Some(0)
        );
    }

    #[test]
    fn niri_frames_publish_only_when_the_toolkit_frame_is_the_window() {
        // Measured in the nested niri lane: GTK 3's frame with client-side
        // decorations includes a 26 px shadow on every side of a 940x780
        // window, which put every element 26 px right and below its pixels.
        assert!(!niri_frame_fits(Some((0, 0, 992, 832)), Some((940, 780))));
        // With niri's prefer-no-csd the frame is the window.
        assert!(niri_frame_fits(Some((0, 0, 940, 780)), Some((940, 780))));
        // A pixel of rounding (fractional scale) and nothing more.
        assert!(niri_frame_fits(Some((0, 0, 627, 519)), Some((626, 520))));
        assert!(!niri_frame_fits(Some((0, 0, 942, 780)), Some((940, 780))));
        // An unknown frame or an unplaced window proves nothing.
        assert!(!niri_frame_fits(None, Some((940, 780))));
        assert!(!niri_frame_fits(Some((0, 0, 940, 780)), None));
    }

    #[test]
    fn niri_binds_a_tiled_chromium_root_by_size() {
        // niri reports no position for tiled windows, but their size still
        // identifies the BrowserRootView whose title carries the profile.
        let tiled = |id, title: &str, size| crate::wayland::niri::Window {
            id,
            pid: Some(42),
            title: title.into(),
            app_id: "chromium".into(),
            workspace: Some(1),
            focused: false,
            focus_rank: 0,
            on_screen: true,
            size: Some(size),
            placement: Err(crate::wayland::niri::Unplaced::Tiled),
        };
        let owned = [
            niri_client(&tiled(1, "Page - Google Chrome", (800, 600))),
            niri_client(&tiled(2, "Other - Google Chrome", (640, 480))),
        ];
        let clients = owned
            .iter()
            .map(|(title, width, height, web_app)| (title.as_str(), *width, *height, *web_app))
            .collect::<Vec<_>>();
        let mut other = frame("Other - Google Chrome - Cua Test");
        other.ordinal = 8;
        other.size = Some((640, 480));
        let frames = [frame("Page - Google Chrome - Cua Test"), other];
        assert_eq!(correlate_niri_frame(&frames, &clients, 0, 2), Some(7));
        assert_eq!(correlate_niri_frame(&frames, &clients, 1, 2), Some(8));
    }

    const BRAVE_APP: &str = "brave-agimnkijcaahngcdmfeangaknmldooml-Default";

    #[test]
    fn recognizes_brave_root_and_web_app_ids_only() {
        assert!(is_browser_root_class("BrowserRootView"));
        assert!(is_browser_root_class("BraveBrowserRootView"));
        assert!(!is_browser_root_class("RootView"));
        assert!(!is_browser_root_class("FakeBrowserRootView"));
        assert!(is_chromium_web_app_id(BRAVE_APP));
        assert!(is_chromium_web_app_id(
            "chrome-agimnkijcaahngcdmfeangaknmldooml-Profile_1"
        ));
        assert!(!is_chromium_web_app_id("brave-browser"));
        assert!(!is_chromium_web_app_id("chromium"));
        // A 32-letter token outside Chromium's a-p alphabet, or from a
        // non-Chromium product, is not an installed web app.
        assert!(!is_chromium_web_app_id(
            "brave-zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz-Default"
        ));
        assert!(!is_chromium_web_app_id(
            "firefox-agimnkijcaahngcdmfeangaknmldooml-Default"
        ));
    }

    #[test]
    fn binds_brave_web_app_with_app_name_prefix() {
        // #4239: Brave's native title is `X - <page>`, its root exposes `<page>`.
        assert_eq!(
            correlate_hyprland_frame(
                &[frame("Home")],
                &[("X - Home", 800, 600, true), ("Other", 800, 600, false)],
                0,
            ),
            Some(7)
        );
    }

    #[test]
    fn refuses_web_app_prefix_without_proof() {
        // Not an installed web app: the prefix form is not accepted.
        assert_eq!(
            correlate_hyprland_frame(&[frame("Home")], &[("X - Home", 800, 600, false)], 0),
            None
        );
        // Not a browser root.
        let mut candidate = frame("Home");
        candidate.browser_root = false;
        assert_eq!(
            correlate_hyprland_frame(&[candidate], &[("X - Home", 800, 600, true)], 0),
            None
        );
        // Mismatched geometry.
        assert_eq!(
            correlate_hyprland_frame(&[frame("Home")], &[("X - Home", 801, 600, true)], 0),
            None
        );
        // Unrelated prefixes: no separator, empty app name, or partial title.
        assert!(!web_app_title_matches("Home", "XHome"));
        assert!(!web_app_title_matches("Home", " - Home"));
        assert!(!web_app_title_matches("Home", "X - MyHome"));
        assert!(!web_app_title_matches("", "X - "));
        // Two web-app windows whose titles both end in the frame's title.
        assert_eq!(
            correlate_hyprland_frame(
                &[frame("Home")],
                &[("X - Home", 800, 600, true), ("Y - Home", 800, 600, true)],
                0,
            ),
            None
        );
        // Two roots that both fit the one window.
        let mut other = frame("X - Home");
        other.ordinal = 8;
        assert_eq!(
            correlate_hyprland_frame(&[frame("Home"), other], &[("X - Home", 800, 600, true)], 0,),
            None
        );
    }

    #[test]
    fn sway_binds_only_the_requested_containers_root() {
        // Measured on headless Sway 1.12 with Chrome 157: beside the
        // BrowserRootView titled as Sway names the container, Chrome exports
        // an untitled RootView popup, and its root is larger than the
        // container, so the title is what correlates.
        let window = |id, pid, title: &str| crate::wayland::window_tree::Window {
            id,
            pid,
            title: title.into(),
            app_id: "google-chrome".into(),
            x: 0,
            y: 0,
            width: 1600,
            height: 1000,
            surface: crate::wayland::window_tree::Surface::Sway { content: (2, 2) },
            focused: false,
            visible: true,
            fullscreen: false,
        };
        let windows = [
            window(5, 42, "Page - Google Chrome"),
            window(6, 43, "Page - Google Chrome"),
            window(9, 42, "Other - Google Chrome"),
        ];
        // Another process's container, or an X11 window id, keeps its route.
        assert_eq!(tree_clients(&windows, 42, 6), None);
        assert_eq!(tree_clients(&windows, 42, 0x1a0_0003), None);
        let mut root = frame("Page - Google Chrome");
        root.size = Some((1616, 1016));
        let popup = HyprlandFrame {
            ordinal: 8,
            title: String::new(),
            browser_root: false,
            size: None,
        };
        let frames = [root, popup];
        let correlate = |id| {
            let (owned, target) = tree_clients(&windows, 42, id)?;
            let clients = owned
                .iter()
                .map(|(title, width, height, web_app)| (title.as_str(), *width, *height, *web_app))
                .collect::<Vec<_>>();
            correlate_niri_frame(&frames, &clients, target, frames.len())
        };
        assert_eq!(correlate(5), Some(7));
        // No exported root carries the other container's title.
        assert_eq!(correlate(9), None);
    }

    #[test]
    fn preserves_exact_non_chromium_matching() {
        let mut candidate = frame("Editor");
        candidate.browser_root = false;
        candidate.size = None;
        assert_eq!(
            correlate_hyprland_frame(&[candidate], &[("Editor", 800, 600, false)], 0),
            Some(7)
        );
        assert_eq!(
            correlate_hyprland_frame(&[frame("")], &[("", 800, 600, false)], 0),
            None
        );
    }

    fn kwin_window(xid: u64, title: &str, app_name: &str) -> crate::x11::WindowInfo {
        crate::x11::WindowInfo {
            xid,
            pid: Some(42),
            app_name: app_name.into(),
            title: title.into(),
            is_on_screen: true,
            z_index: Some(0),
            x: 0,
            y: 0,
            width: 800,
            height: 600,
        }
    }

    #[test]
    fn kwin_caption_names_the_frame_past_the_marker_and_suffix() {
        for (caption, frame) in [
            ("Alpha", "Alpha"),
            ("Alpha — DemoApp", "Alpha"),
            ("Alpha -- DemoApp", "Alpha"),
            ("Alpha — DemoApp", "Alpha — DemoApp"),
            // Only the last separator starts the suffix.
            ("a — b -- c — DemoApp", "a — b -- c"),
            ("a — b -- DemoApp", "a — b"),
            // KWin simplifies whitespace; the application's title keeps it.
            ("Alpha Beta — DemoApp", " Alpha \n Beta "),
            ("Alpha <2>", "Alpha"),
            ("Alpha <2>\u{200e}", "Alpha"),
            ("Alpha — DemoApp <12>\u{200e}", "Alpha"),
            ("Alpha — DemoApp <2>\u{200e}", "Alpha — DemoApp"),
            ("Alpha <2>", "Alpha <2>"),
        ] {
            assert!(kwin_caption_names(caption, frame), "{caption:?} {frame:?}");
        }
        for (caption, frame) in [
            ("", ""),
            ("  ", " "),
            ("Alpha", ""),
            (" — DemoApp", ""),
            ("Alpha — ", "Alpha"),
            ("Alpha - DemoApp", "Alpha"),
            ("a — b — DemoApp", "a"),
            ("Alpha <two>", "Alpha"),
            ("Alpha <>", "Alpha"),
            ("Alpha<2>", "Alpha"),
            ("Alpha", "Alpha — DemoApp"),
        ] {
            assert!(!kwin_caption_names(caption, frame), "{caption:?} {frame:?}");
        }
    }

    #[test]
    fn kwin_correlates_each_window_by_its_caption() {
        let first = kwin_window(0xE000_0001, "Alpha", "kate");
        let second = kwin_window(0xE000_0002, "Beta", "kate");
        let owned = [&first, &second];
        let frames = [(0, "frame", "Alpha"), (1, "frame", "Beta")];
        assert_eq!(correlate_kwin_frame(&frames, &owned, first.xid), Some(0));
        assert_eq!(correlate_kwin_frame(&frames, &owned, second.xid), Some(1));

        // QtQuick frames omit the suffix KWin shows, in every window.
        let first = kwin_window(0xE000_0003, "Alpha — DemoApp", "demoapp");
        let second = kwin_window(0xE000_0004, "Beta — DemoApp", "demoapp");
        let owned = [&first, &second];
        assert_eq!(correlate_kwin_frame(&frames, &owned, first.xid), Some(0));
        assert_eq!(correlate_kwin_frame(&frames, &owned, second.xid), Some(1));

        // The suffix is a display name, which need not resemble the app id,
        // and a top-level that is not a window does not compete for it.
        let solo = kwin_window(
            0xE000_0005,
            "Solo — System Monitor",
            "org.kde.plasma-systemmonitor",
        );
        assert_eq!(
            correlate_kwin_frame(
                &[(0, "tool tip", "Solo"), (1, "frame", "Solo")],
                &[&solo],
                solo.xid
            ),
            Some(1)
        );
        // A frame of any other name is not proven, even when it is alone.
        assert_eq!(
            correlate_kwin_frame(&[(0, "frame", "Other")], &[&solo], solo.xid),
            None
        );
    }

    #[test]
    fn kwin_duplicate_marker_matches_only_across_processes() {
        let other = crate::x11::WindowInfo {
            pid: Some(99),
            ..kwin_window(0xE000_0001, "x", "kate")
        };
        let marked = kwin_window(0xE000_0002, "x <2>\u{200e}", "kate");
        let all = [other, marked.clone()];
        let owned = kwin_owned_top_levels(&all, 42, |_| false);
        assert_eq!(
            correlate_kwin_frame(&[(0, "frame", "x")], &owned, marked.xid),
            Some(0)
        );

        // In one process nothing says which "x" is which, even while only one
        // of the two frames is published.
        let first = kwin_window(0xE000_0003, "x", "kate");
        let owned = [&first, &marked];
        let frames = [(0, "frame", "x"), (1, "frame", "x")];
        for frames in [&frames[..], &frames[..1]] {
            for window in owned {
                assert_eq!(correlate_kwin_frame(frames, &owned, window.xid), None);
            }
        }
    }

    #[test]
    fn kwin_exact_titles_do_not_outrank_suffixed_ones() {
        // One frame fits both windows.
        let plain = kwin_window(0xE000_0001, "Document", "kate");
        let suffixed = kwin_window(0xE000_0002, "Document — Kate", "kate");
        let owned = [&plain, &suffixed];
        for window in owned {
            assert_eq!(
                correlate_kwin_frame(&[(0, "frame", "Document")], &owned, window.xid),
                None
            );
        }
        // One window fits both frames.
        assert_eq!(
            correlate_kwin_frame(
                &[(0, "frame", "Document"), (1, "frame", "Document — Kate")],
                &[&suffixed],
                suffixed.xid
            ),
            None
        );
    }

    #[test]
    fn kwin_popup_filtering_keeps_top_level_single_and_unique() {
        let top = kwin_window(0xE000_0010, "Document — Kate", "org.kde.kate");
        let popup = kwin_window(0xE000_0011, "Document — Kate", "org.kde.kate");
        let other_pid = crate::x11::WindowInfo {
            pid: Some(99),
            ..kwin_window(0xE000_0012, "Document — Kate", "org.kde.kate")
        };
        let all = [top.clone(), popup.clone(), other_pid];
        let owned = kwin_owned_top_levels(&all, 42, |id| id == popup.xid);
        assert_eq!(owned.len(), 1);
        assert_eq!(owned[0].xid, top.xid);
        assert_eq!(
            correlate_kwin_frame(&[(0, "frame", "Document")], &owned, top.xid),
            Some(0)
        );
    }

    #[test]
    fn kwin_withholds_ambiguous_untitled_or_non_window_frames() {
        let dup_a = kwin_window(0xE000_0001, "Same", "kate");
        let dup_b = kwin_window(0xE000_0002, "Same", "kate");
        assert_eq!(
            correlate_kwin_frame(&[(0, "frame", "Same")], &[&dup_a, &dup_b], dup_a.xid),
            None
        );

        let untitled = kwin_window(0xE000_0003, "   ", "kate");
        assert_eq!(
            correlate_kwin_frame(&[(0, "frame", "")], &[&untitled], untitled.xid),
            None
        );

        let single = kwin_window(0xE000_0004, "Unique", "kate");
        // Two matching AT-SPI frames are ambiguous.
        assert_eq!(
            correlate_kwin_frame(
                &[(0, "frame", "Unique"), (1, "panel", "Unique")],
                &[&single],
                single.xid,
            ),
            None
        );
        // Non-window roles (e.g., menu / tooltip) are ignored.
        assert_eq!(
            correlate_kwin_frame(&[(0, "menu", "Unique")], &[&single], single.xid),
            None
        );
        // Qt filler/panel top-levels are accepted.
        assert_eq!(
            correlate_kwin_frame(&[(0, "filler", "Unique")], &[&single], single.xid),
            Some(0)
        );
    }
}

#[cfg(test)]
mod stacking_z_index_tests {
    use super::z_index_from_stacking;
    use crate::x11::WindowInfo;

    fn window(pid: u32, title: &str, z: usize) -> WindowInfo {
        WindowInfo {
            xid: 100 + z as u64,
            pid: Some(pid),
            app_name: "app".into(),
            title: title.into(),
            is_on_screen: true,
            z_index: Some(z),
            x: 0,
            y: 0,
            width: 10,
            height: 10,
        }
    }

    #[test]
    fn frames_take_the_stacking_position_of_the_same_pid_and_title() {
        let stacking = vec![
            window(7, "GNU Image Manipulation Program", 2),
            window(9, "Other", 3),
            window(7, "Brightness-Contrast", 4),
        ];
        assert_eq!(
            z_index_from_stacking(&stacking, 7, "Brightness-Contrast"),
            Some(4)
        );
        assert_eq!(
            z_index_from_stacking(&stacking, 7, "GNU Image Manipulation Program"),
            Some(2)
        );
        // Unknown title with several candidates: no guess.
        assert_eq!(z_index_from_stacking(&stacking, 7, "Untitled"), None);
        // A pid with exactly one X toplevel maps regardless of the title.
        assert_eq!(z_index_from_stacking(&stacking, 9, "anything"), Some(3));
        assert_eq!(z_index_from_stacking(&stacking, 11, "anything"), None);
        assert_eq!(z_index_from_stacking(&[], 7, "anything"), None);
    }
}

#[cfg(test)]
mod frame_correlation_tests {
    use super::{correlate_frame_to_window, settled_frame_match, FRAME_MATCH_TOLERANCE_PX};
    use crate::x11::WindowInfo;

    fn window(x: i32, y: i32, width: u32, height: u32) -> WindowInfo {
        WindowInfo {
            xid: 4242,
            pid: Some(99),
            app_name: "Google-chrome".to_owned(),
            title: "Cua - Google Chrome".to_owned(),
            is_on_screen: true,
            z_index: Some(3),
            x,
            y,
            width,
            height,
        }
    }

    /// The configuration that made the existing-profile route unreachable: one
    /// browser process publishing three windows.
    #[test]
    fn picks_the_frame_matching_the_named_window_among_siblings() {
        let candidates = [
            (0usize, (144, 51, 1244, 953)),
            (1, (438, 80, 1050, 953)),
            (2, (550, 225, 500, 584)),
        ];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            Some(1)
        );
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(550, 225, 500, 584)),
            Some(2)
        );
    }

    /// Server-side decorations shift a frame's reported origin; a small offset
    /// must still resolve rather than fall back to an application-wide walk.
    #[test]
    fn tolerates_decoration_offsets() {
        let candidates = [(0usize, (440, 108, 1050, 925)), (1, (144, 51, 1244, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            Some(0)
        );
    }

    /// Two windows of the same geometry cannot be told apart this way, and the
    /// caller needs a refusal rather than a coin flip.
    #[test]
    fn refuses_when_two_frames_are_equally_plausible() {
        let candidates = [(0usize, (438, 80, 1050, 953)), (1, (438, 80, 1050, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            None
        );
    }

    #[test]
    fn an_exact_match_resolves_among_cascaded_windows_of_one_size() {
        let candidates = [(0usize, (10, 37, 1050, 753)), (1, (20, 47, 1050, 753))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(10, 37, 1050, 753)),
            Some(0)
        );
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(20, 47, 1050, 753)),
            Some(1)
        );
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(15, 42, 1050, 753)),
            None
        );
    }

    /// GTK3 under a WM with 1 px borders reports each frame's decorated
    /// bounds, so the second window's frame equals the first window's client
    /// rectangle while the first window's own frame is 2 px larger.
    #[test]
    fn refuses_an_exact_match_when_the_runner_up_may_be_the_decorated_window() {
        let candidates = [(0usize, (100, 100, 602, 402)), (1, (101, 101, 600, 400))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(101, 101, 600, 400)),
            None
        );
    }

    /// A same-size sibling closer than the decorated frame must not hide it.
    #[test]
    fn refuses_an_exact_match_when_any_close_frame_may_be_the_decorated_window() {
        let candidates = [
            (0usize, (100, 100, 602, 402)),
            (1, (101, 101, 600, 400)),
            (2, (103, 103, 600, 400)),
        ];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(101, 101, 600, 400)),
            None
        );
    }

    /// Two stacked same-size windows: the target moved 2 px after its bounds
    /// were read, so the stationary sibling's frame sits exactly on the stale
    /// bounds. The exact match must not stand.
    #[test]
    fn refuses_an_exact_match_when_the_window_moved_while_frames_were_read() {
        let candidates = [(0usize, (100, 100, 600, 400)), (1, (102, 102, 600, 400))];
        let stale = window(100, 100, 600, 400);
        assert_eq!(
            settled_frame_match(&candidates, &stale, &[], || Some(window(
                102, 102, 600, 400
            ))),
            None
        );
        assert_eq!(
            settled_frame_match(&candidates, &stale, &[], || Some(window(
                100, 100, 600, 400
            ))),
            Some(0)
        );
        assert_eq!(settled_frame_match(&candidates, &stale, &[], || None), None);
    }

    /// The target moved onto a same-size sibling and AT-SPI still reports the
    /// target's old position: the sibling's frame is the exact match. Both
    /// native reads agree, so only the shared native bounds give it away.
    #[test]
    fn refuses_an_exact_match_when_another_native_window_shares_the_bounds() {
        let candidates = [(0usize, (100, 100, 600, 400)), (1, (110, 110, 600, 400))];
        let target = window(100, 100, 600, 400);
        let sibling = WindowInfo {
            xid: 7,
            ..window(100, 100, 600, 400)
        };
        let elsewhere = WindowInfo {
            xid: 7,
            ..window(300, 300, 600, 400)
        };
        assert_eq!(
            settled_frame_match(&candidates, &target, &[target.clone(), sibling], || {
                Some(target.clone())
            }),
            None
        );
        assert_eq!(
            settled_frame_match(&candidates, &target, &[target.clone(), elsewhere], || {
                Some(target.clone())
            }),
            Some(0)
        );
    }

    /// Zero-area extents are what a frame reports before it has been mapped;
    /// they must never be treated as a match for a real window.
    #[test]
    fn ignores_frames_without_usable_extents() {
        let candidates = [(0usize, (0, 0, 0, 0)), (1, (438, 80, 1050, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            Some(1)
        );
    }

    /// Being the only candidate is not evidence of correspondence. (The walk
    /// does short-circuit a genuinely single-top-level application before it
    /// reaches this function — see `resolve_window_frame`.)
    #[test]
    fn a_sole_candidate_still_has_to_be_close_enough() {
        let far_away = i32::try_from(FRAME_MATCH_TOLERANCE_PX).unwrap() + 500;
        let candidates = [(0usize, (far_away, far_away, 1050, 953))];
        assert_eq!(
            correlate_frame_to_window(&candidates, &window(438, 80, 1050, 953)),
            None
        );
    }
}
