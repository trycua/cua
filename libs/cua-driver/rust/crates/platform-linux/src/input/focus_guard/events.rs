// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Process-wide X11 event source. No redirect, pixel reads or input grabs.
//! Select on managed clients too: reparenting WMs only deliver frame events
//! on the root. FocusIn preserves a switch back between two property reads.

use super::X;
use anyhow::Result;
use cua_driver_core::desktop_state::{desktop, Coverage, Event, Window};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use x11rb::connection::Connection;
use x11rb::protocol::{
    damage::{ConnectionExt as _, ReportLevel},
    xfixes::{ConnectionExt as _, CursorNotifyMask},
    xproto::{ChangeWindowAttributesAux, ConnectionExt as _, EventMask, NotifyMode},
    Event as XEvent,
};

pub(crate) fn start() -> Result<()> {
    static THREAD: Mutex<Option<std::thread::JoinHandle<()>>> = Mutex::new(None);
    let mut slot = THREAD.lock().unwrap_or_else(|p| p.into_inner());
    if slot.as_ref().is_some_and(|t| !t.is_finished()) {
        return Ok(());
    }
    let source = Source::open()?;
    *slot = Some(
        std::thread::Builder::new()
            .name("cua-x11-events".into())
            .spawn(move || {
                if let Err(error) = source.run() {
                    desktop().publish(Event::Disconnected);
                    tracing::warn!(%error, "X11 desktop subscription ended");
                }
            })?,
    );
    Ok(())
}

struct Source {
    x: X,
    clients: HashMap<u32, (Window, Option<u32>)>,
    list: u32,
    wm_state: u32,
    modal: u32,
    damage: bool,
    coverage: Coverage,
}

impl Source {
    fn open() -> Result<Self> {
        let x = X::open()?;
        let c = &x.conn;
        c.change_window_attributes(
            x.root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE | EventMask::SUBSTRUCTURE_NOTIFY),
        )?
        .check()?;
        let mut coverage = if crate::session::backend() == crate::session::Backend::X11 {
            Coverage::STRUCTURE
        } else {
            Coverage::WINDOWS
        };
        if c.xfixes_query_version(2, 0)
            .is_ok_and(|cookie| cookie.reply().is_ok())
        {
            coverage |= Coverage::CURSOR;
            c.xfixes_select_cursor_input(x.root, CursorNotifyMask::DISPLAY_CURSOR)?
                .check()?;
        }
        let atom = |name: &[u8]| -> Result<u32> { Ok(c.intern_atom(false, name)?.reply()?.atom) };
        let mut source = Self {
            list: atom(b"_NET_CLIENT_LIST")?,
            wm_state: atom(b"_NET_WM_STATE")?,
            modal: atom(b"_NET_WM_STATE_MODAL")?,
            damage: c
                .damage_query_version(1, 1)
                .is_ok_and(|cookie| cookie.reply().is_ok()),
            x,
            coverage,
            clients: HashMap::new(),
        };
        if source.damage {
            source.coverage |= Coverage::PAINT;
        }
        source.refresh()?;
        source.focus();
        Ok(source)
    }

    fn window(&self, id: u32) -> Window {
        self.clients
            .get(&id)
            .map(|c| c.0)
            .unwrap_or_else(|| Window {
                id: id.into(),
                pid: self.x.window_pid(id).unwrap_or_default(),
            })
    }

    fn focus(&self) {
        if !self.coverage.contains(Coverage::FOCUS) {
            return;
        }
        let focus = self.x.active_window().map(|id| self.window(id));
        desktop().publish(Event::Focus(focus.unwrap_or_default()));
    }

    fn refresh(&mut self) -> Result<()> {
        let x = &self.x;
        let current: HashSet<_> = x
            .window_property(x.root, self.list, u32::MAX)
            .into_iter()
            .collect();
        self.clients.retain(|id, (window, damage)| {
            if current.contains(id) {
                return true;
            }
            if let Some(damage) = damage {
                let _ = x.conn.damage_destroy(*damage);
            }
            desktop().publish(Event::Close(*window));
            false
        });
        for id in current {
            if self.clients.contains_key(&id) {
                continue;
            }
            let mask =
                EventMask::FOCUS_CHANGE | EventMask::STRUCTURE_NOTIFY | EventMask::PROPERTY_CHANGE;
            if x.conn
                .change_window_attributes(id, &ChangeWindowAttributesAux::new().event_mask(mask))?
                .check()
                .is_err()
            {
                continue; // disappeared between list and subscribe
            }
            let damage = if self.damage {
                let handle = x.conn.generate_id()?;
                x.conn
                    .damage_create(handle, id, ReportLevel::NON_EMPTY)?
                    .check()
                    .ok()
                    .map(|_| handle)
            } else {
                None
            };
            let window = self.window(id);
            self.clients.insert(id, (window, damage));
            desktop().publish(if self.is_modal(id) {
                Event::Modal(window)
            } else {
                Event::Open(window)
            });
        }
        x.conn.flush()?;
        Ok(())
    }

    fn is_modal(&self, id: u32) -> bool {
        self.x
            .window_property(id, self.wm_state, 64)
            .contains(&self.modal)
    }

    fn is_tiny_or_offscreen_helper(&self, id: u32) -> bool {
        let Ok(cookie) = self.x.conn.get_geometry(id) else {
            return false;
        };
        let Ok(geom) = cookie.reply() else {
            return false;
        };
        is_tiny_or_offscreen_geometry(geom.x, geom.y, geom.width, geom.height)
    }

    fn run(mut self) -> Result<()> {
        desktop().publish(Event::Connected(self.coverage));
        loop {
            let event = match self.x.conn.wait_for_event()? {
                XEvent::PropertyNotify(e) if e.window == self.x.root => {
                    if e.atom == self.list {
                        self.refresh()?;
                        desktop().publish(Event::WindowList);
                    } else if e.atom == self.x.atoms.net_active_window {
                        self.focus();
                    } else if e.atom == self.x.atoms.net_client_list_stacking {
                        desktop().publish(Event::WindowList);
                    }
                    continue;
                }
                XEvent::FocusIn(e)
                    if self.coverage.contains(Coverage::FOCUS)
                        && e.mode == NotifyMode::NORMAL
                        && self.clients.contains_key(&e.event) =>
                {
                    Event::Focus(self.window(e.event))
                }
                XEvent::PropertyNotify(e) if e.atom == self.wm_state && self.is_modal(e.window) => {
                    Event::Modal(self.window(e.window))
                }
                XEvent::PropertyNotify(e) if e.atom == self.x.atoms.net_wm_pid => {
                    if let Some((w, _)) = self.clients.get_mut(&e.window) {
                        let pid = self.x.window_pid(e.window).unwrap_or_default();
                        if w.pid != pid {
                            desktop().publish(Event::Close(*w));
                            w.pid = pid;
                            desktop().publish(Event::Open(*w));
                        }
                    }
                    continue;
                }
                XEvent::MapNotify(e) if e.override_redirect => {
                    // Never fall through to Event::Open for override-redirect
                    // helpers: overlays, tooltips, notifications, DND icons,
                    // and 1x1 offscreen XDND IPC windows (e.g. GTK3 1x1@-99,-99)
                    // are neither interactive menus nor managed toplevels.
                    if crate::overlay::is_x11_overlay_window(e.window)
                        || self.x.passive_popup(e.window)
                        || self.is_tiny_or_offscreen_helper(e.window)
                    {
                        continue;
                    }
                    // Some toolkits publish the popup's owner on a child.
                    let popup = Window {
                        id: e.window.into(),
                        pid: self.x.popup_owner(e.window).unwrap_or_default(),
                    };
                    Event::Menu(popup, true)
                }
                XEvent::MapNotify(e) => {
                    if !self.clients.contains_key(&e.window)
                        && self.is_tiny_or_offscreen_helper(e.window)
                    {
                        continue;
                    }
                    Event::Open(self.window(e.window))
                }
                XEvent::UnmapNotify(e) => Event::Close(self.window(e.window)),
                XEvent::ConfigureNotify(e) => Event::Configure(self.window(e.window)),
                XEvent::DamageNotify(e) => {
                    self.x
                        .conn
                        .damage_subtract(e.damage, x11rb::NONE, x11rb::NONE)?;
                    self.x.conn.flush()?;
                    Event::Paint(e.drawable.into())
                }
                XEvent::XfixesCursorNotify(_) => Event::Cursor,
                _ => continue,
            };
            desktop().publish(event);
        }
    }
}

fn is_tiny_or_offscreen_geometry(x: i16, y: i16, width: u16, height: u16) -> bool {
    width < 2
        || height < 2
        || i32::from(x) + i32::from(width) <= 0
        || i32::from(y) + i32::from(height) <= 0
}

#[cfg(test)]
mod tests {
    use super::is_tiny_or_offscreen_geometry;

    #[test]
    fn filters_gtk_xdnd_tiny_and_offscreen_helpers() {
        assert!(is_tiny_or_offscreen_geometry(-99, -99, 1, 1));
        assert!(is_tiny_or_offscreen_geometry(100, 100, 1, 1));
        assert!(is_tiny_or_offscreen_geometry(-50, 20, 40, 40));
        assert!(!is_tiny_or_offscreen_geometry(380, 100, 32, 32));
        assert!(!is_tiny_or_offscreen_geometry(41, 62, 760, 540));
    }
}
