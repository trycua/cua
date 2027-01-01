// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Keep the first map of a background handler out of the foreground.
//! A handback cannot undo a FocusOut already delivered to the user's app.
//! Hints are advisory. The regular focus guard still checks the result.

use super::X;
use crate::x11::LocalClients;
use anyhow::Result;
use std::{collections::BTreeMap, sync::Mutex};
use x11rb::{
    connection::Connection,
    protocol::xproto::{
        AtomEnum, ChangeWindowAttributesAux, ClientMessageEvent, ConnectionExt as _,
        CreateNotifyEvent, EventMask, MapState, PropMode,
    },
    wrapper::ConnectionExt as _,
};

/// Only a directly launched process may opt in, and only until it shows
/// a window or exits. The event feeder owns no lasting launch authority.
static STARTING: Mutex<BTreeMap<u32, BTreeMap<u32, Below>>> = Mutex::new(BTreeMap::new());

pub(crate) struct BackgroundLaunch(u32);

impl BackgroundLaunch {
    pub(crate) fn track(pid: u32) -> Self {
        STARTING.lock().unwrap().insert(pid, BTreeMap::new());
        Self(pid)
    }
}

impl Drop for BackgroundLaunch {
    fn drop(&mut self) {
        let pending = STARTING.lock().unwrap().remove(&self.0).unwrap_or_default();
        if pending.is_empty() {
            return;
        }
        // A timeout or an inventory read can beat the native notifications.
        // Release a temporary stacking hint even on these paths.
        let Ok(x) = X::open() else { return };
        let local = LocalClients::default();
        for (window, hint) in pending {
            let Some((pid, state)) = local.owner(&x.conn, window) else {
                continue;
            };
            if pid != self.0 {
                continue;
            }
            if state != MapState::UNMAPPED {
                hint.release(&x, window);
            } else if x.window_property(window, hint.state, 2) == [hint.below] {
                let _ = x.conn.delete_property(window, hint.state);
            }
        }
        // The cleanup connection is short-lived. Ensure X has consumed
        // our requests before it is closed.
        let _ = x.conn.sync();
    }
}

pub(super) struct Hints {
    local: LocalClients,
    time: u32,
    time_window: u32,
    state: u32,
    below: Option<u32>,
}

impl Hints {
    pub(super) fn open(x: &X, state: u32) -> Result<Self> {
        let atom = |name: &[u8]| anyhow::Ok(x.conn.intern_atom(false, name)?.reply()?.atom);
        let below = atom(b"_NET_WM_STATE_BELOW")?;
        let supported = x.window_property(x.root, atom(b"_NET_SUPPORTED")?, 1024);
        Ok(Self {
            local: LocalClients::default(),
            time: atom(b"_NET_WM_USER_TIME")?,
            time_window: atom(b"_NET_WM_USER_TIME_WINDOW")?,
            state,
            below: supported.contains(&below).then_some(below),
        })
    }

    pub(super) fn created(&self, x: &X, event: CreateNotifyEvent) -> Result<()> {
        if STARTING.lock().unwrap().is_empty() {
            return Ok(());
        }
        let (c, window) = (&x.conn, event.window);
        let time = c.get_property(false, window, self.time, AtomEnum::ANY, 0, 0)?;
        let state = c.get_property(false, window, self.state, AtomEnum::ANY, 0, 0)?;
        // A client-supplied _NET_WM_PID is not proof of ownership.
        let Some((pid, MapState::UNMAPPED)) = self.local.owner(c, window) else {
            return Ok(());
        };
        if time.reply()?.type_ != x11rb::NONE {
            return Ok(());
        }
        let empty = state.reply()?.type_ == x11rb::NONE;
        // EWMH user time zero asks the WM not to activate on first map.
        let hint =
            |id| c.change_property32(PropMode::REPLACE, id, self.time, AtomEnum::CARDINAL, &[0]);
        {
            let mut starting = STARTING.lock().unwrap();
            let Some(pending) = starting.get_mut(&pid) else {
                return Ok(());
            };
            hint(window)?;
            if let Some(below) = self
                .below
                .filter(|_| empty && event.width > 1 && event.height > 1)
            {
                let mask = ChangeWindowAttributesAux::new().event_mask(EventMask::PROPERTY_CHANGE);
                c.change_window_attributes(window, &mask)?;
                let hint = Below {
                    state: self.state,
                    below,
                    repeated: false,
                };
                hint.request(x, window)?;
                pending.insert(window, hint);
            }
        }
        // GTK stores the timestamp on an input-only child. xfwm4 reads it
        // there. Never follow a reference into another window or client.
        let Some(child) = x.first(window, self.time_window, AtomEnum::WINDOW) else {
            return Ok(());
        };
        let base = |id| crate::x11_client_pid::client_base(id, c.setup().resource_id_mask);
        if base(child) == base(window) {
            let tree = c.query_tree(child)?;
            let time = c.get_property(false, child, self.time, AtomEnum::ANY, 0, 0)?;
            if tree.reply()?.parent == window && time.reply()?.type_ == x11rb::NONE {
                // Both replies can race the end of the launch.
                let starting = STARTING.lock().unwrap();
                if starting.contains_key(&pid) {
                    hint(child)?;
                    c.flush()?;
                }
            }
        }
        Ok(())
    }
}

/// A WM can respect user time but still stack the app above the user.
/// Request the lower layer for initial placement only.
struct Below {
    state: u32,
    below: u32,
    repeated: bool,
}

impl Below {
    fn request(&self, x: &X, window: u32) -> Result<()> {
        x.conn.change_property32(
            PropMode::APPEND,
            window,
            self.state,
            AtomEnum::ATOM,
            &[self.below],
        )?;
        x.conn.flush()?;
        Ok(())
    }

    fn release(&self, x: &X, window: u32) {
        // The WM can read the initial state between GTK clearing it and
        // our retry. In that case it believes BELOW is already off, so
        // REMOVE alone leaves the property stale. Confirm just our hint
        // through the WM first. Never lower an activated window.
        let mask = EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY;
        let request = |action| {
            let event =
                ClientMessageEvent::new(32, window, self.state, [action, self.below, 0, 2, 0]);
            let _ = x.conn.send_event(false, x.root, mask, event);
        };
        if self.repeated
            && x.window_property(window, self.state, 2) == [self.below]
            && x.active_window().is_some_and(|active| active != window)
        {
            request(1);
        }
        request(0);
        let _ = x.conn.sync();
    }
}

/// GTK clears the initial state immediately before mapping. Reapply at
/// most once, never after the WM has taken the window.
pub(super) fn state_cleared(x: &X, window: u32) -> Result<()> {
    let mut starting = STARTING.lock().unwrap();
    if let Some(hint) = starting.values_mut().find_map(|app| app.get_mut(&window)) {
        if !hint.repeated {
            hint.repeated = true;
            hint.request(x, window)?;
        }
    }
    Ok(())
}

fn take(window: u32) -> Option<Below> {
    STARTING
        .lock()
        .unwrap()
        .values_mut()
        .find_map(|app| app.remove(&window))
}

pub(super) fn managed(x: &X, window: u32) {
    if let Some(hint) = take(window) {
        hint.release(x, window);
    }
}

pub(super) fn forget(window: u32) {
    take(window);
}
