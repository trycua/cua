// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Sway and Umbriel report the complete desktop tree over IPC. Join each
//! operation against one live snapshot, including when matching AT-SPI frames
//! without a native ID. Only the compositor can supply a capture identifier.

use super::{sway_ipc, umbriel_ipc};

#[derive(Clone, Debug, PartialEq)]
pub enum Surface {
    Sway {
        content: (i32, i32),
    },
    /// `scale` is the window's output scale, at which Umbriel copies it.
    Umbriel {
        identifier: String,
        scale: f64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub id: u64,
    pub pid: u32,
    pub title: String,
    pub app_id: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub surface: Surface,
    pub focused: bool,
    pub visible: bool,
    pub fullscreen: bool,
}

impl Window {
    pub(super) fn bounds(&self) -> super::compositor::Bounds {
        (self.x, self.y, self.width, self.height)
    }
}

/// The `(pid, id)` of the focused window, `None` when none has focus.
pub(super) fn focused(windows: &[Window]) -> Option<(u32, u64)> {
    let window = windows.iter().find(|window| window.focused)?;
    Some((window.pid, window.id))
}

pub fn snapshot() -> Option<Vec<Window>> {
    umbriel_ipc::list_windows().or_else(sway_ipc::list_windows)
}

pub fn by_id(id: u64) -> Option<Window> {
    snapshot()?.into_iter().find(|w| w.id == id)
}

pub fn by_pid(windows: &[Window], pid: u32) -> Option<&Window> {
    windows
        .iter()
        .filter(|w| w.pid == pid && w.width > 0 && w.height > 0)
        .max_by_key(|w| {
            (
                w.focused,
                w.visible,
                u64::from(w.width) * u64::from(w.height),
            )
        })
}

pub fn by_title<'a>(windows: &'a [Window], title: &str) -> Option<&'a Window> {
    windows
        .iter()
        .filter(|w| {
            w.width > 0
                && w.height > 0
                && (w.title == title
                    || (!w.title.is_empty() && title.starts_with(&w.title))
                    || (!title.is_empty() && w.title.starts_with(title)))
        })
        .max_by_key(|w| (w.focused, w.visible))
}

pub fn reconcile(windows: &[Window], info: &mut crate::x11::WindowInfo) {
    let Some(window) = info
        .pid
        .and_then(|pid| by_pid(windows, pid))
        .or_else(|| by_title(windows, &info.title))
        .or_else(|| {
            windows
                .iter()
                .filter(|w| {
                    !info.app_name.is_empty()
                        && w.app_id == info.app_name
                        && w.width > 0
                        && w.height > 0
                })
                .max_by_key(|w| (w.focused, w.visible))
        })
    else {
        return;
    };
    info.xid = window.id;
    (info.x, info.y, info.width, info.height) = window.bounds();
    info.is_on_screen = window.visible;
}
