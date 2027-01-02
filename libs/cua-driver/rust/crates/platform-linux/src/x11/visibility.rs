// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Identity and geometry without an AT-SPI walk. The foreground query reads
//! just one XID. A filtered capture and desktop input also account for window
//! manager frames, override-redirect windows and clients without titles.

use super::{get_window_class, get_window_list, get_window_title, root_windows, OwnerResolver};
use anyhow::{ensure, Result};
use cua_driver_core::{
    accessibility::Frame,
    active_context::Frontmost,
    capture_filter::{CaptureWindow, InputSurface},
    ActiveContext, CaptureFilter,
};
use std::collections::HashMap;
use x11rb::{
    connection::{Connection, RequestConnection as _},
    protocol::{
        shape::{self, ConnectionExt as _, SK},
        xproto::{ConnectionExt, MapState, Rectangle, Window, WindowClass},
    },
    rust_connection::RustConnection,
};

pub(crate) fn process_names(pid: u32) -> Vec<String> {
    let mut names = Vec::new();
    if let Some(image) = crate::proc_fs::running_executable(pid) {
        if let Some(name) = image.path.file_name().and_then(|s| s.to_str()) {
            names.push(name.to_owned());
        }
        names.extend(image.comm);
    }
    if names.is_empty() {
        names.extend(crate::proc_fs::live_process_name(pid));
    }
    names
}

/// A dialog or helper may advertise a different WM_CLASS from its owning
/// application's main window. Check both instance and class for that PID.
/// This is used only for identity-based exclusions, never an ordinary read.
pub(crate) fn app_identifiers(pid: u32, target: Option<u64>) -> Result<Vec<String>> {
    let (conn, screen) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen].root;
    let (mut clients, _) = get_window_list(&conn, root)?;
    if let Some(id) = target {
        let id = Window::try_from(id)?;
        if !clients.contains(&id) {
            clients.push(id);
        }
    }
    let owners = OwnerResolver::new(&conn);
    let mut names = process_names(pid);
    for id in clients {
        if owners.owner_pid(id) == Some(pid) {
            if let Some((instance, class)) = get_window_class(&conn, id) {
                names.extend([instance, class]);
            }
        }
    }
    Ok(names)
}

/// Give every surface its owner's matching class, including popups that
/// have no class of their own. Resolve process names outside the server grab.
pub(crate) fn bind_owners(windows: &mut [CaptureWindow], filter: &CaptureFilter) {
    let mut classes = HashMap::new();
    let mut processes = HashMap::new();
    for window in windows.iter() {
        if let Some(pid) = window.pid {
            if let Some(name) = window.identifiers.iter().find(|id| filter.excludes_id(id)) {
                classes.insert(pid, name.clone());
            }
        }
    }
    for window in windows {
        if let Some(pid) = window.pid {
            let names = processes.entry(pid).or_insert_with(|| process_names(pid));
            window.identifiers.extend(names.iter().cloned());
            window.identifiers.extend(classes.get(&pid).cloned());
        }
    }
}

pub(crate) fn owner(id: u64) -> Option<u32> {
    let (conn, _) = RustConnection::connect(None).ok()?;
    OwnerResolver::new(&conn).owner_pid(id.try_into().ok()?)
}

pub(crate) fn frontmost() -> Option<Frontmost> {
    let (conn, screen) = RustConnection::connect(None).ok()?;
    let root = conn.setup().roots.get(screen)?.root;
    let active = || {
        root_windows(&conn, root, b"_NET_ACTIVE_WINDOW", 1)?
            .first()
            .copied()
            .filter(|id| *id != 0)
    };
    let id = active()?;
    let owners = OwnerResolver::new(&conn);
    let pid = owners.owner_pid(id);
    let geometry = conn.get_geometry(id).ok()?;
    let position = conn.translate_coordinates(id, root, 0, 0).ok()?;
    let (instance, class) = get_window_class(&conn, id).unwrap_or_default();
    let window_title = get_window_title(&conn, id).ok().filter(|s| !s.is_empty());
    let geometry = geometry.reply().ok()?;
    let position = position.reply().ok()?;
    if active() != Some(id) || owners.owner_pid(id) != pid {
        return None;
    }
    let mut aliases = pid.map(process_names).unwrap_or_default();
    let app = [&class, &instance]
        .into_iter()
        .find(|s| !s.is_empty())
        .cloned()
        .or_else(|| aliases.first().cloned());
    aliases.push(instance);
    Some(Frontmost {
        hosted_pid: None,
        context: ActiveContext {
            frontmost_pid: pid,
            frontmost_window_id: Some(id.into()),
            app_name: app,
            bundle_id: (!class.is_empty()).then_some(class),
            window_title,
            ..Default::default()
        },
        aliases,
        bounds: Some(Frame::Pixels(
            position.dst_x.into(),
            position.dst_y.into(),
            geometry.width.into(),
            geometry.height.into(),
        )),
    })
}

/// Associate an EWMH client with its outer frame. Trusting just the client
/// rectangle would leave title bars and borders of protected windows visible.
fn outer(conn: &RustConnection, root: Window, mut id: Window) -> Result<Window> {
    for _ in 0..16 {
        let tree = conn.query_tree(id)?.reply()?;
        ensure!(tree.root == root && tree.parent != 0, "invalid X11 parent");
        if tree.parent == root {
            return Ok(id);
        }
        id = tree.parent;
    }
    anyhow::bail!("the X11 window hierarchy is too deep to verify")
}

/// QueryTree lists root children bottom first, including unmanaged popups.
/// EWMH identifies the client in each frame, but may omit those popups or
/// supply an unordered _NET_CLIENT_LIST. Take Z-order from the root alone.
fn front_to_back(
    children: Vec<Window>,
    mut frames: HashMap<Window, Window>,
) -> impl Iterator<Item = (Window, Window)> {
    children.into_iter().rev().map(move |parent| {
        let client = frames.remove(&parent).unwrap_or(parent);
        (parent, client)
    })
}

/// Called on the very connection reading the pixels, while holding the
/// server grab. Never open another connection or invoke a compositor here.
pub(crate) fn surfaces(conn: &RustConnection, root: Window) -> Result<Vec<CaptureWindow>> {
    let shown = stack(conn, root)?.into_iter().filter(|s| s.painted);
    Ok(shown.map(|surface| surface.window).collect())
}

/// Every surface a press on the root can reach, including windows that only
/// take input and paint nothing.
pub(crate) fn input_surfaces(filter: &CaptureFilter) -> Result<Vec<InputSurface>> {
    let (stack, whole) = {
        let (conn, screen) = RustConnection::connect(None)?;
        let root = conn.setup().roots[screen].root;
        // Dropping the connection also ends the grab.
        conn.grab_server()?.check()?;
        let stack = stack(&conn, root)?;
        // Without the extension no window can have a shape.
        let shapes = conn.extension_information(shape::X11_EXTENSION_NAME)?;
        let whole = stack
            .iter()
            .map(|surface| {
                if shapes.is_none() {
                    return Ok(true);
                }
                let input = conn.shape_get_rectangles(surface.parent, SK::INPUT)?;
                Ok(takes_all(
                    &input.reply()?.rectangles,
                    surface.size,
                    surface.border,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        (stack, whole)
    };
    let mut windows: Vec<_> = stack.into_iter().map(|surface| surface.window).collect();
    if !filter.exclude_bundle_ids.is_empty() {
        bind_owners(&mut windows, filter);
    }
    let surface = |(depth, (window, absorbs))| InputSurface {
        window,
        depth: Some(depth),
        absorbs,
    };
    Ok(windows
        .into_iter()
        .zip(whole)
        .enumerate()
        .map(surface)
        .collect())
}

/// Whether an input shape spans the whole window, its border included.
/// Translucent pixels take input as well, but a shape can leave holes.
fn takes_all(shape: &[Rectangle], (width, height): (u16, u16), border: u16) -> bool {
    let border = i32::from(border);
    let spans = |at: i16, length: u16, side: u16| {
        i32::from(at) <= -border && i32::from(at) + i32::from(length) >= i32::from(side) + border
    };
    shape
        .iter()
        .any(|r| spans(r.x, r.width, width) && spans(r.y, r.height, height))
}

struct Surface {
    window: CaptureWindow,
    /// The child of the root: the client's frame, or the window itself.
    parent: Window,
    size: (u16, u16),
    border: u16,
    painted: bool,
}

/// The viewable children of the root, front to back.
fn stack(conn: &RustConnection, root: Window) -> Result<Vec<Surface>> {
    let children = conn.query_tree(root)?.reply()?.children;
    let (clients, _) = get_window_list(conn, root)?;
    ensure!(
        clients.len() <= 4096 && children.len() <= 4096,
        "too many X11 windows to verify"
    );
    let mut frames = HashMap::new();
    for client in clients {
        let parent = outer(conn, root, client)?;
        ensure!(
            frames.insert(parent, client).is_none(),
            "multiple clients share one X11 frame"
        );
    }
    let owners = OwnerResolver::new(conn);
    let mut windows = Vec::new();
    for (parent, id) in front_to_back(children, frames) {
        let attributes = conn.get_window_attributes(parent)?.reply()?;
        if attributes.map_state != MapState::VIEWABLE {
            continue;
        }
        let bounds = conn.get_geometry(parent)?.reply()?;
        let border = u32::from(bounds.border_width);
        let pid = owners.owner_pid(id);
        let mut identifiers = Vec::new();
        if let Some((instance, class)) = get_window_class(conn, id) {
            identifiers.extend([instance, class]);
        }
        windows.push(Surface {
            window: CaptureWindow {
                id: id.into(),
                pid,
                identifiers,
                bounds: Frame::Pixels(
                    bounds.x.into(),
                    bounds.y.into(),
                    u32::from(bounds.width) + 2 * border,
                    u32::from(bounds.height) + 2 * border,
                ),
            },
            parent,
            size: (bounds.width, bounds.height),
            border: bounds.border_width,
            painted: attributes.class != WindowClass::INPUT_ONLY,
        });
    }
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::image_utils::RgbaFrame;

    #[test]
    fn a_window_with_holes_in_its_input_shape_hides_nothing() {
        let rect = |x, y, width, height| Rectangle {
            x,
            y,
            width,
            height,
        };
        assert!(takes_all(&[rect(0, 0, 80, 60)], (80, 60), 0));
        assert!(takes_all(&[rect(-2, -2, 84, 64)], (80, 60), 2));
        // The border lets clicks through.
        assert!(!takes_all(&[rect(0, 0, 80, 60)], (80, 60), 2));
        // Click-through, and a shape with a hole.
        assert!(!takes_all(&[], (80, 60), 0));
        let halves = [rect(0, 0, 80, 20), rect(0, 40, 80, 20)];
        assert!(!takes_all(&halves, (80, 60), 0));
    }

    #[test]
    fn root_stacking_keeps_override_redirect_popups_between_client_frames() {
        let frames = HashMap::from([(10, 300), (20, 200), (30, 100)]);
        let windows: Vec<_> = front_to_back(vec![10, 20, 99, 30], frames)
            .map(|(parent, id)| CaptureWindow {
                id: id.into(),
                pid: Some(id),
                identifiers: vec![],
                bounds: match parent {
                    10 => Frame::Pixels(0, 0, 8, 1),
                    20 => Frame::Pixels(0, 0, 6, 1),
                    99 => Frame::Pixels(2, 0, 4, 1),
                    30 => Frame::Pixels(4, 0, 4, 1),
                    _ => unreachable!(),
                },
            })
            .collect();
        for (include_window_ids, exclude_pids, expected) in [
            (vec![100], vec![], vec![4, 5, 6, 7]),
            (vec![200], vec![], vec![0, 1]),
            (vec![200, 100], vec![], vec![0, 1, 4, 5, 6, 7]),
            (vec![200, 100], vec![99], vec![0, 1, 6, 7]),
            (vec![100], vec![300], vec![]),
        ] {
            let filter = CaptureFilter {
                include_window_ids,
                exclude_pids,
                ..Default::default()
            };
            let mut image = RgbaFrame::from_bgra(vec![255; 32], 8, 1).unwrap();
            filter
                .mask(&mut image, Frame::Pixels(0, 0, 8, 1), &windows)
                .unwrap();
            let visible: Vec<_> = (0..8)
                .filter(|&x| image.rgba_at(x, 0) == [255; 4])
                .collect();
            assert_eq!(visible, expected, "{filter:?}");
        }
    }
}
