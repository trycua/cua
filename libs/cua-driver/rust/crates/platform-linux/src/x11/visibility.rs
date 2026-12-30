// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Identity and geometry without an AT-SPI walk. The foreground query reads
//! just one XID. A filtered capture also accounts for window manager frames,
//! override-redirect windows and clients without titles.

use super::{get_window_class, get_window_list, get_window_title, root_windows, OwnerResolver};
use anyhow::{ensure, Result};
use cua_driver_core::{
    accessibility::Frame, active_context::Frontmost, capture_filter::CaptureWindow, ActiveContext,
};
use std::collections::HashMap;
use x11rb::{
    connection::Connection,
    protocol::xproto::{ConnectionExt, MapState, Window, WindowClass},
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
pub(crate) fn bind_owners(windows: &mut [CaptureWindow], filter: &cua_driver_core::CaptureFilter) {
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
        if attributes.map_state != MapState::VIEWABLE || attributes.class == WindowClass::INPUT_ONLY
        {
            continue;
        }
        let bounds = conn.get_geometry(parent)?.reply()?;
        let border = u32::from(bounds.border_width);
        let pid = owners.owner_pid(id);
        let mut identifiers = Vec::new();
        if let Some((instance, class)) = get_window_class(conn, id) {
            identifiers.extend([instance, class]);
        }
        windows.push(CaptureWindow {
            id: id.into(),
            pid,
            identifiers,
            bounds: Frame::Pixels(
                bounds.x.into(),
                bounds.y.into(),
                u32::from(bounds.width) + 2 * border,
                u32::from(bounds.height) + 2 * border,
            ),
        });
    }
    Ok(windows)
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::{image_utils::RgbaFrame, CaptureFilter};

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
