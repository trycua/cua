// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The X11 half of the focus guard: what holds the focus, what an action
//! moved, and the requests that move it back.
//!
//! X11 keeps three separate records of "in front": the core keyboard focus
//! (`XGetInputFocus`), the window manager's active window
//! (`_NET_ACTIVE_WINDOW`) and the top of the stacking order.
//! [`FocusSnapshot`] saves all three before an action and compares them
//! afterwards. The previously active window is re-activated through EWMH (so
//! the WM's own bookkeeping and stacking follow) and the previous core focus
//! is re-set. When to do that, and which moves are left alone, is decided by
//! [`super::handback`].

pub(crate) mod events;
pub mod live;
mod stacking;
pub(crate) use stacking::accessibility;

use super::Request;
use super::{
    handback::{self, Borrowed, FocusNative, SavedFocus},
    FocusGuardReport,
};
use anyhow::{anyhow, Result};
use cua_driver_core::desktop_state::{DesktopMode, Dispatch, Window as DesktopWindow};
use std::collections::HashSet;
use std::time::{Duration, Instant};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, InputFocus,
    KeyButMask, MapState, PropMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::COPY_DEPTH_FROM_PARENT;

/// Bound on the ancestor / transient walk when attributing a window to a pid.
const OWNER_WALK_LIMIT: usize = 16;

/// ICCCM §4.1.3.1 `WM_STATE` value for an iconified (minimized) window.
const WM_STATE_ICONIC: u32 = 3;
#[cfg(test)]
const WM_STATE_WITHDRAWN: u32 = 0;
#[cfg(test)]
const WM_STATE_NORMAL: u32 = 1;

pub(super) struct Atoms {
    pub(super) net_active_window: u32,
    net_client_list: u32,
    net_client_list_stacking: u32,
    pub(super) net_wm_pid: u32,
    net_wm_name: u32,
    net_wm_state: u32,
    net_wm_state_hidden: u32,
    wm_state: u32,
}

pub struct X {
    pub(crate) conn: RustConnection,
    pub(crate) root: Window,
    pub(super) atoms: Atoms,
}

impl X {
    pub(crate) fn open() -> Result<Self> {
        Self::connect(Request::default())
    }

    pub(super) fn connect(req: Request<'_>) -> Result<Self> {
        let (conn, screen) = RustConnection::connect(None)
            .map_err(|e| anyhow!("focus guard: cannot open DISPLAY: {e}"))?;
        req.fence(conn.stream())?;
        Self::on((conn, screen))
    }

    pub(super) fn on((conn, screen): (RustConnection, usize)) -> Result<Self> {
        let root = conn.setup().roots[screen].root;
        // Resolve independent atoms in one round trip.
        let active = conn.intern_atom(false, b"_NET_ACTIVE_WINDOW")?;
        let list = conn.intern_atom(false, b"_NET_CLIENT_LIST")?;
        let stack = conn.intern_atom(false, b"_NET_CLIENT_LIST_STACKING")?;
        let pid = conn.intern_atom(false, b"_NET_WM_PID")?;
        let name = conn.intern_atom(false, b"_NET_WM_NAME")?;
        let state = conn.intern_atom(false, b"_NET_WM_STATE")?;
        let state_hidden = conn.intern_atom(false, b"_NET_WM_STATE_HIDDEN")?;
        let wm_state = conn.intern_atom(false, b"WM_STATE")?;
        let atoms = Atoms {
            net_active_window: active.reply()?.atom,
            net_client_list: list.reply()?.atom,
            net_client_list_stacking: stack.reply()?.atom,
            net_wm_pid: pid.reply()?.atom,
            net_wm_name: name.reply()?.atom,
            net_wm_state: state.reply()?.atom,
            net_wm_state_hidden: state_hidden.reply()?.atom,
            wm_state: wm_state.reply()?.atom,
        };
        Ok(Self { conn, root, atoms })
    }

    fn window_property(&self, window: Window, atom: u32, len: u32) -> Vec<u32> {
        self.conn
            .get_property(false, window, atom, AtomEnum::ANY, 0, len)
            .ok()
            .and_then(|c| c.reply().ok())
            .and_then(|r| r.value32().map(|v| v.collect()))
            .unwrap_or_default()
    }

    pub(super) fn first(&self, window: Window, atom: u32, kind: AtomEnum) -> Option<u32> {
        let reply = self
            .conn
            .get_property(false, window, atom, kind, 0, 1)
            .ok()?
            .reply()
            .ok()?;
        let value = reply.value32()?.next();
        value.filter(|v| *v != 0)
    }

    /// Verify both halves of the EWMH self-reference before trusting a WM name.
    pub(super) fn window_manager(&self) -> Option<String> {
        let atom = self
            .conn
            .intern_atom(true, b"_NET_SUPPORTING_WM_CHECK")
            .ok()?
            .reply()
            .ok()?
            .atom;
        let wm = self.first(self.root, atom, AtomEnum::WINDOW)?;
        (self.first(wm, atom, AtomEnum::WINDOW) == Some(wm)).then(|| self.window_title(wm))
    }

    pub(super) fn active_window(&self) -> Option<Window> {
        self.first(self.root, self.atoms.net_active_window, AtomEnum::WINDOW)
    }

    fn client_list(&self) -> Vec<Window> {
        self.window_property(self.root, self.atoms.net_client_list_stacking, u32::MAX)
    }

    /// Read `(stacking_top, managed_clients)` from a single
    /// `_NET_CLIENT_LIST_STACKING` read, falling back to `_NET_CLIENT_LIST`
    /// only for the client list when no non-zero entries exist.
    fn stacking_and_clients(&self) -> (Option<Window>, Vec<Window>) {
        resolve_managed_clients(self.client_list(), || {
            self.window_property(self.root, self.atoms.net_client_list, u32::MAX)
        })
    }

    /// Managed toplevels, topmost last when stacking is available. Falls back
    /// to `_NET_CLIENT_LIST` when `_NET_CLIENT_LIST_STACKING` has no non-zero
    /// entries (xfwm4 4.18 omits the stacking list while only one client exists).
    fn managed_clients(&self) -> Vec<Window> {
        self.stacking_and_clients().1
    }

    fn stacking_top(&self) -> Option<Window> {
        self.client_list().into_iter().rev().find(|w| *w != 0)
    }

    pub(super) fn core_focus(&self) -> (Window, InputFocus) {
        match self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|c| c.reply().ok())
        {
            Some(reply) => (reply.focus, reply.revert_to),
            None => (0, InputFocus::NONE),
        }
    }

    fn idle_time(&self) -> Option<Duration> {
        use x11rb::protocol::screensaver::ConnectionExt as _;
        self.conn
            .screensaver_query_info(self.root)
            .ok()?
            .reply()
            .ok()
            .map(|info| Duration::from_millis(info.ms_since_user_input.into()))
    }

    pub(super) fn window_pid(&self, window: Window) -> Option<u32> {
        crate::x11::get_window_pid(&self.conn, window)
    }

    fn transient_for(&self, window: Window) -> Option<Window> {
        self.window_property(window, AtomEnum::WM_TRANSIENT_FOR.into(), 1)
            .first()
            .copied()
            .filter(|w| *w != 0 && *w != self.root)
    }

    /// `window`'s `WM_TRANSIENT_FOR` chain names `ancestor`.
    fn transient_of(&self, window: Window, ancestor: Window) -> bool {
        transient_chain_reaches(window, ancestor, |w| self.transient_for(w))
    }

    fn own_dialog(&self, pid: u32, window: Window) -> bool {
        if self.window_pid(window) != Some(pid) {
            return false;
        }
        if self.transient_for(window).is_some() {
            return true;
        }
        let atom = |name| crate::x11::get_atom(&self.conn, name);
        match (
            atom("_NET_WM_WINDOW_TYPE"),
            atom("_NET_WM_WINDOW_TYPE_DIALOG"),
        ) {
            (Ok(kind), Ok(dialog)) => self.window_property(window, kind, 32).contains(&dialog),
            _ => false,
        }
    }

    /// Core focus can already be inside a new dialog while the WM still
    /// advertises the blocked parent as active. GTK focuses a child of the
    /// transient, so checking WM_TRANSIENT_FOR on the focus XID alone misses it.
    fn focused_transient(&self, prior: Window, active: Option<Window>) -> Option<Window> {
        if let Some(dialog) = active.filter(|w| *w != prior && self.transient_of(*w, prior)) {
            return Some(dialog);
        }
        let mut w = self.core_focus().0;
        for _ in 0..OWNER_WALK_LIMIT {
            if w <= 1 || w == self.root || w == prior {
                return None;
            }
            if self.transient_of(w, prior) {
                return Some(w);
            }
            w = self.parent(w)?;
        }
        None
    }

    /// The window still exists and is mapped (a destroyed dialog fails both).
    fn window_viewable(&self, window: Window) -> bool {
        self.conn
            .get_window_attributes(window)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|a| a.map_state == MapState::VIEWABLE)
    }

    pub(super) fn parent(&self, window: Window) -> Option<Window> {
        let tree = self.conn.query_tree(window).ok()?.reply().ok()?;
        (tree.parent != 0 && tree.parent != self.root).then_some(tree.parent)
    }

    /// The pid that owns `window`: its own `_NET_WM_PID`, else the one of
    /// the window it is transient for, else its ancestors' (the core focus
    /// often sits on a child of the client toplevel).
    fn owner_pid(&self, window: Window) -> Option<u32> {
        let mut current = window;
        for _ in 0..OWNER_WALK_LIMIT {
            if current == 0 || current == self.root {
                return None;
            }
            if let Some(pid) = self.window_pid(current) {
                return Some(pid);
            }
            match self.transient_for(current).or_else(|| self.parent(current)) {
                Some(next) if next != current => current = next,
                _ => return None,
            }
        }
        None
    }

    pub(super) fn window_title(&self, window: Window) -> String {
        // WM_NAME also permits COMPOUND_TEXT. Keep only byte strings.
        [self.atoms.net_wm_name, AtomEnum::WM_NAME.into()]
            .into_iter()
            .find_map(|atom| {
                let reply = self
                    .conn
                    .get_property(false, window, atom, AtomEnum::ANY, 0, 256)
                    .ok()?
                    .reply()
                    .ok()?;
                let value = String::from_utf8_lossy(&reply.value);
                (reply.format == 8 && !value.trim().is_empty()).then(|| value.into_owned())
            })
            .unwrap_or_default()
    }

    fn children(&self, w: Window) -> Vec<Window> {
        self.conn
            .query_tree(w)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.children)
            .unwrap_or_default()
    }

    pub(super) fn child_owner(&self, w: Window) -> Option<(Window, u32)> {
        self.children(w)
            .into_iter()
            .find_map(|child| self.window_pid(child).map(|pid| (child, pid)))
    }

    pub(super) fn popup_owner(&self, w: Window) -> Option<u32> {
        self.window_pid(w)
            .or_else(|| self.child_owner(w).map(|(_, pid)| pid))
    }

    pub(super) fn title_or_child(&self, w: Window) -> String {
        let title = self.window_title(w);
        if !title.is_empty() {
            return title;
        }
        self.children(w)
            .into_iter()
            .rev()
            .map(|child| self.window_title(child))
            .find(|title| !title.is_empty())
            .unwrap_or_default()
    }

    /// `window` is a tooltip, notification or drag icon: mapped and
    /// override-redirect, but it holds no grab.
    pub(super) fn passive_popup(&self, window: Window) -> bool {
        // Preserve the ATOM type check. A client with an ill-typed list
        // must not cause us to dismiss a real menu as a tooltip.
        let names: [&[u8]; 4] = [
            b"_NET_WM_WINDOW_TYPE",
            b"_NET_WM_WINDOW_TYPE_TOOLTIP",
            b"_NET_WM_WINDOW_TYPE_NOTIFICATION",
            b"_NET_WM_WINDOW_TYPE_DND",
        ];
        let queries = names.map(|n| self.conn.intern_atom(true, n));
        let [kind, tooltip, notice, drag] =
            queries.map(|c| c.ok()?.reply().ok().map(|r| r.atom).filter(|id| *id != 0));
        let Some(kind) = kind else {
            return self.is_drag_picture(window);
        };
        let passive = [tooltip, notice, drag];
        self.conn
            .get_property(false, window, kind, AtomEnum::ATOM, 0, 8)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| {
                if r.type_ == x11rb::NONE {
                    return self.is_drag_picture(window);
                }
                r.value32()
                    .is_some_and(|mut v| v.any(|id| passive.contains(&Some(id))))
            })
    }

    /// GTK 4 states no type for the picture of what a drag carries. An XDND
    /// source owns `XdndSelection` from before it shows that picture until the
    /// drop is done, so an untyped popup of the same X client while a button
    /// is down is the picture. Menus of such toolkits do state their type.
    fn is_drag_picture(&self, window: Window) -> bool {
        let source = || {
            let atom = self.conn.intern_atom(true, b"XdndSelection").ok()?;
            let atom = atom.reply().ok()?.atom;
            if atom == x11rb::NONE {
                return None;
            }
            let owner = self.conn.get_selection_owner(atom).ok()?;
            let pointer = self.conn.query_pointer(self.root).ok()?;
            let buttons = KeyButMask::BUTTON1 | KeyButMask::BUTTON2 | KeyButMask::BUTTON3;
            let owner = owner.reply().ok()?.owner;
            let held = pointer.reply().ok()?.mask.intersects(buttons);
            (held && owner != x11rb::NONE).then_some(owner)
        };
        let ids = self.conn.setup().resource_id_mask;
        source().is_some_and(|owner| super::foreground::same_x11_client(window, owner, ids))
    }

    /// Mapped override-redirect children of the root: menus, combo popups,
    /// tooltips. Requests are pipelined so a busy desktop costs one round trip.
    pub(super) fn mapped_popups(&self) -> Vec<Window> {
        let children = self.children(self.root);
        let cookies: Vec<_> = children
            .iter()
            .filter_map(|w| self.conn.get_window_attributes(*w).ok().map(|c| (*w, c)))
            .collect();
        cookies
            .into_iter()
            .filter_map(|(w, c)| c.reply().ok().map(|a| (w, a)))
            .filter(|(_, a)| a.override_redirect && a.map_state == MapState::VIEWABLE)
            .map(|(w, _)| w)
            .collect()
    }

    pub(crate) fn popup_windows(&self) -> Vec<super::PopupWindow> {
        self.mapped_popups()
            .into_iter()
            .filter_map(|w| self.describe_popup(w))
            .collect()
    }

    pub(crate) fn popup_info(&self, xid: u64) -> Option<super::PopupWindow> {
        let w = Window::try_from(xid).ok()?;
        let a = self.conn.get_window_attributes(w).ok()?.reply().ok()?;
        if !a.override_redirect || a.map_state != MapState::VIEWABLE {
            return None;
        }
        self.describe_popup(w)
    }

    fn describe_popup(&self, w: Window) -> Option<super::PopupWindow> {
        let g = self.conn.get_geometry(w).ok()?.reply().ok()?;
        if g.width <= 1 || g.height <= 1 {
            return None;
        }
        Some(super::PopupWindow {
            window: w.into(),
            x: g.x.into(),
            y: g.y.into(),
            width: g.width.into(),
            height: g.height.into(),
            title: self.title_or_child(w),
            pid: self.popup_owner(w),
        })
    }

    pub(super) fn activation_event(&self, target: Window, current: Window) -> ClientMessageEvent {
        let time = server_time(&self.conn, self.root, self.atoms.net_wm_pid);
        ClientMessageEvent::new(
            32,
            target,
            self.atoms.net_active_window,
            [2, time, current, 0, 0],
        )
    }

    pub(super) fn activate(&self, target: Window, current: Window) {
        let event = self.activation_event(target, current);
        let _ = self.conn.send_event(
            false,
            self.root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        );
        let _ = self.conn.flush();
    }

    /// Persistent activation for `bring_to_front`: unminimize `target` first
    /// when it is currently minimized, then send `_NET_ACTIVE_WINDOW`.
    ///
    /// Kept separate from [`Self::activate`] so [`FocusSnapshot::reassert`]
    /// never maps or unminimizes a window the user minimized.
    ///
    /// Per ICCCM §4.1.4, transitioning from `IconicState` to `NormalState`
    /// uses `MapWindow` (`map_window`), followed by EWMH `_NET_ACTIVE_WINDOW`
    /// (`source = 2`). We intentionally omit sending a `_NET_WM_STATE` remove
    /// client message for `_NET_WM_STATE_HIDDEN`, because EWMH defines
    /// `_NET_WM_STATE_HIDDEN` as WM-managed read-only state derived from
    /// minimization rather than a directly toggleable property.
    ///
    /// Returns the pre-activation minimized state (`None` on X11 query error).
    pub(super) fn activate_for_bring_to_front(
        &self,
        target: Window,
        current: Window,
    ) -> Option<bool> {
        let was_minimized = self.is_minimized(target);
        if was_minimized == Some(true) {
            let _ = self.conn.map_window(target);
        }
        self.activate(target, current);
        was_minimized
    }

    /// Whether `window` is currently minimized.
    ///
    /// Checks ICCCM `WM_STATE` first: `IconicState` (3) is minimized, while
    /// `NormalState` (1) and `WithdrawnState` (0) are not (avoiding false
    /// positives from `_NET_WM_STATE_HIDDEN` on shaded or other-workspace
    /// windows). When `WM_STATE` is absent, falls back to requiring both
    /// `_NET_WM_STATE_HIDDEN` and a non-viewable `MapState`.
    ///
    /// Returns `None` on X11 connection or protocol errors so callers never
    /// conflate a query failure with a non-minimized state.
    pub(super) fn is_minimized(&self, window: Window) -> Option<bool> {
        let wm_reply = self
            .conn
            .get_property(false, window, self.atoms.wm_state, AtomEnum::ANY, 0, 2)
            .ok()?
            .reply()
            .ok()?;
        let wm_state = (wm_reply.type_ != x11rb::NONE)
            .then(|| wm_reply.value32().and_then(|mut values| values.next()))
            .flatten();
        if wm_state.is_some() {
            return classify_minimized(wm_state, None, None);
        }

        let state_cookie = self
            .conn
            .get_property(
                false,
                window,
                self.atoms.net_wm_state,
                AtomEnum::ATOM,
                0,
                1024,
            )
            .ok()?;
        let attrs_cookie = self.conn.get_window_attributes(window).ok()?;
        let state_reply = state_cookie.reply().ok()?;
        let attrs_reply = attrs_cookie.reply().ok()?;
        let has_hidden = state_reply
            .value32()
            .is_some_and(|mut atoms| atoms.any(|atom| atom == self.atoms.net_wm_state_hidden));
        classify_minimized(None, Some(has_hidden), Some(attrs_reply.map_state))
    }

    pub(super) fn set_focus(&self, window: Window, revert_to: InputFocus) {
        // BadWindow / BadMatch (destroyed or unmapped meanwhile) are expected
        // and swallowed: the verification loop decides what to do next.
        if let Ok(cookie) = self
            .conn
            .set_input_focus(revert_to, window, x11rb::CURRENT_TIME)
        {
            let _ = cookie.check();
        }
        let _ = self.conn.flush();
    }
}

/// Classify whether an X11 window is minimized from its ICCCM `WM_STATE`
/// property (preferred) or EWMH `_NET_WM_STATE_HIDDEN` + `MapState` fallback.
///
/// When `WM_STATE` is present it is authoritative: `IconicState` (3) is
/// minimized, while `NormalState` (1) and `WithdrawnState` (0) are not,
/// preventing false positives from `_NET_WM_STATE_HIDDEN` on shaded or
/// other-workspace windows. When `WM_STATE` is absent, a window counts as
/// minimized only when it carries `_NET_WM_STATE_HIDDEN` and is not viewable.
/// Returns `None` if the fallback inputs are incomplete due to an X11 error.
fn classify_minimized(
    wm_state: Option<u32>,
    has_hidden: Option<bool>,
    map_state: Option<MapState>,
) -> Option<bool> {
    if let Some(state) = wm_state {
        return Some(state == WM_STATE_ICONIC);
    }
    match (has_hidden, map_state) {
        (Some(hidden), Some(state)) => Some(hidden && state != MapState::VIEWABLE),
        _ => None,
    }
}

/// Whether a `bring_to_front` transition proved that a minimized window was
/// restored. Only `(Some(true), Some(false))` counts; any X11 query error
/// (`None`) on either side returns `false` rather than inverting into `true`.
pub(crate) fn compute_unminimized(
    was_minimized: Option<bool>,
    still_minimized: Option<bool>,
) -> bool {
    matches!((was_minimized, still_minimized), (Some(true), Some(false)))
}

/// X timestamps come from PropertyNotify. Checking the request is a
/// server round trip, so the matching event must already be queued. These
/// connections are private to activation/restore, never the event feeder.
fn server_time(conn: &RustConnection, root: Window, property: u32) -> u32 {
    let Ok(probe) = conn.generate_id() else {
        return 0;
    };
    let aux = CreateWindowAux::new().event_mask(EventMask::PROPERTY_CHANGE);
    let time = (|| -> Result<u32> {
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            probe,
            root,
            -1,
            -1,
            1,
            1,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &aux,
        )?;
        conn.change_property(
            PropMode::REPLACE,
            probe,
            property,
            AtomEnum::STRING,
            8,
            1,
            &[0],
        )?
        .check()?;
        while let Some(event) = conn.poll_for_event()? {
            if let Event::PropertyNotify(e) = event {
                if e.window == probe {
                    return Ok(e.time);
                }
            }
        }
        Ok(0)
    })();
    let _ = conn.destroy_window(probe);
    let _ = conn.flush();
    time.unwrap_or_default()
}

/// The X requests the core-focus bounce makes.
trait FocusRequests {
    type Pending<'a>
    where
        Self: 'a;
    fn request_focus(&self, window: Window, revert_to: InputFocus) -> Option<Self::Pending<'_>>;
    fn succeeded(&self, pending: Self::Pending<'_>) -> bool;
    fn focused_window(&self) -> Window;
}

impl FocusRequests for X {
    type Pending<'a> = x11rb::cookie::VoidCookie<'a, RustConnection>;

    fn request_focus(&self, window: Window, revert_to: InputFocus) -> Option<Self::Pending<'_>> {
        self.conn
            .set_input_focus(revert_to, window, x11rb::CURRENT_TIME)
            .ok()
    }

    fn succeeded(&self, pending: Self::Pending<'_>) -> bool {
        pending.check().is_ok()
    }

    fn focused_window(&self) -> Window {
        self.core_focus().0
    }
}

/// Move the core focus through None back to `window`. Both requests leave
/// before either is checked, so the core focus is None for no longer than
/// the server takes to process them. True only when `window` holds the core
/// focus afterwards.
fn bounce_core_focus(x: &impl FocusRequests, window: Window, revert_to: InputFocus) -> bool {
    let none = x.request_focus(x11rb::NONE, InputFocus::NONE);
    let saved = x.request_focus(window, revert_to);
    if let Some(none) = none {
        x.succeeded(none);
    }
    saved.is_some_and(|saved| x.succeeded(saved)) && x.focused_window() == window
}

/// Whether following `transient_for` from `window` reaches `ancestor`
/// (a dialog of a dialog of `ancestor` counts), within [`OWNER_WALK_LIMIT`]
/// steps so a cyclic hint cannot loop.
fn transient_chain_reaches(
    window: Window,
    ancestor: Window,
    transient_for: impl Fn(Window) -> Option<Window>,
) -> bool {
    let mut current = window;
    for _ in 0..OWNER_WALK_LIMIT {
        match transient_for(current) {
            Some(parent) if parent == ancestor => return true,
            Some(parent) if parent != current => current = parent,
            _ => return false,
        }
    }
    false
}

/// What a background action must not change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FocusSnapshot {
    captured: Instant,
    core_focus: Window,
    revert_to: InputFocus,
    active: Option<Window>,
    /// Whether `active` had `MapState::VIEWABLE` when captured.
    /// `_NET_ACTIVE_WINDOW` can linger on an unmapped, off-workspace, or
    /// recently destroyed window (including on XWayland); applying the same
    /// viewability check as [`Self::current_focus_window`] prevents spurious
    /// validation failures when focus did not move.
    active_viewable: bool,
    stacking_top: Option<Window>,
    popups: HashSet<Window>,
    clients: HashSet<Window>,
    /// Pid that owned the active window (else the core focus) before the
    /// action: the application the user was working in.
    previous_owner: Option<u32>,
}

impl FocusSnapshot {
    /// Record the current state. `None` when there is no usable X display
    /// (the guard then degrades to a no-op rather than failing the action).
    pub fn capture() -> Option<Self> {
        Some(Self::capture_on(&X::open().ok()?))
    }

    fn capture_on(x: &X) -> Self {
        let (core_focus, revert_to) = x.core_focus();
        let active = x.active_window();
        let active_viewable = active.is_some_and(|w| x.window_viewable(w));
        let previous_owner = effective_focus_window(active, active_viewable, || core_focus)
            .and_then(|w| x.owner_pid(w));
        let (stacking_top, managed) = x.stacking_and_clients();
        Self {
            captured: Instant::now(),
            core_focus,
            revert_to,
            active,
            active_viewable,
            stacking_top,
            popups: x.mapped_popups().into_iter().collect(),
            clients: managed.into_iter().collect(),
            previous_owner,
        }
    }

    /// Expected top of `_NET_CLIENT_LIST_STACKING`. Some WMs (notably xfwm4
    /// 4.18) omit `_NET_CLIENT_LIST_STACKING` while only one managed window
    /// exists and start publishing it once a second window maps. When no
    /// stacking top was published at capture time, fall back to the prior
    /// focus window (`active`, else `core_focus` when `_NET_ACTIVE_WINDOW` was
    /// transiently cleared) so raising it back to the top verifies as restored
    /// instead of reporting `stacking_top 0x0->0x<prior>`.
    fn expected_stacking_top(&self) -> Option<Window> {
        self.stacking_top
            .or(self.active)
            .or_else(|| self.previous_focus_window())
    }

    /// Whether `top` still matches the expected stacking top. Matches `None`
    /// (matching [`Self::diff_state`]) so a 2-to-1 window transition where a
    /// WM such as xfwm4 drops `_NET_CLIENT_LIST_STACKING` does not break
    /// `wm_only`, and matches [`Self::expected_stacking_top`] once a
    /// single-window WM begins publishing it.
    fn stacking_top_matches(&self, top: Option<Window>) -> bool {
        top.is_none() || top == self.expected_stacking_top()
    }

    /// What moved since capture. PointerRoot (1) / None (0) focus and a
    /// cleared active window are transient while the WM moves focus, so they
    /// are skipped unless `strict`: the foreground restore owes back exactly
    /// the saved focus.
    fn diff_state(
        &self,
        focus: Window,
        active: Option<Window>,
        top: Option<Window>,
        strict: bool,
    ) -> Vec<String> {
        let mut changes = Vec::new();
        let known = |now: bool, saved: bool| now || (strict && saved);
        if known(focus > 1, self.core_focus > 1) && focus != self.core_focus {
            changes.push(format!("focus 0x{:x}->0x{:x}", self.core_focus, focus));
        }
        if active != self.active && known(active.is_some(), self.active.is_some()) {
            changes.push(format!(
                "active 0x{:x}->0x{:x}",
                self.active.unwrap_or(0),
                active.unwrap_or(0)
            ));
        }
        if !self.stacking_top_matches(top) {
            changes.push(format!(
                "stacking_top 0x{:x}->0x{:x}",
                self.expected_stacking_top().unwrap_or(0),
                top.unwrap_or(0)
            ));
        }
        changes
    }

    /// The window that held the focus at capture time (active while viewable,
    /// else core).
    pub(crate) fn previous_focus_window(&self) -> Option<Window> {
        effective_focus_window(self.active, self.active_viewable, || self.core_focus)
    }

    /// Restore the recorded focus when it moved, first waiting up to
    /// `wait_until` for an async launcher (e.g. `xdg-open` under
    /// XFCE/GNOME/KDE) whose handler window has not mapped yet. Callers
    /// crossing `spawn_blocking` should resolve `wait_until` via
    /// `cua_driver_core::desktop_state::foreground::operation_deadline` on the originating task first.
    pub(crate) fn restore_if_changed_until(
        &self,
        target_pid: Option<u32>,
        wait_until: Option<Instant>,
    ) -> FocusGuardReport {
        handback::restore_if_changed(self, target_pid, wait_until)
    }
}

impl FocusNative for X {
    fn open() -> Result<Self> {
        X::open()
    }

    fn subscribe(&self) {
        events::start();
    }

    /// The WM's active window when it still exists (`_NET_ACTIVE_WINDOW`
    /// lags a destroyed dialog by a beat), else the core focus.
    fn focused(&self) -> Option<u64> {
        let active = self.active_window();
        let active_viewable = active.is_some_and(|w| self.window_viewable(w));
        effective_focus_window(active, active_viewable, || self.core_focus().0).map(u64::from)
    }

    fn active(&self) -> Option<u64> {
        self.active_window().map(u64::from)
    }

    fn owner(&self, window: u64) -> Option<u32> {
        self.owner_pid(xid(window)?)
    }

    fn popup_pid(&self, popup: u64) -> Option<u32> {
        self.window_pid(xid(popup)?)
    }

    fn viewable(&self, window: u64) -> bool {
        xid(window).is_some_and(|w| self.window_viewable(w))
    }

    fn title(&self, window: u64) -> String {
        xid(window)
            .map(|w| self.window_title(w))
            .unwrap_or_default()
    }

    /// XScreenSaver reports elapsed time only. No keycodes, coordinates or
    /// user history are collected.
    fn idle(&self) -> Option<Duration> {
        self.idle_time()
    }

    fn focused_dialog(&self, prior: u64, focused: Option<u64>) -> Option<u64> {
        self.focused_transient(xid(prior)?, focused.and_then(xid))
            .map(u64::from)
    }

    fn own_dialog(&self, pid: u32, window: u64) -> bool {
        xid(window).is_some_and(|w| X::own_dialog(self, pid, w))
    }

    fn modal_of(&self, dialog: DesktopWindow, target: DesktopWindow) -> bool {
        let (Some(id), Some(parent)) = (xid(dialog.id), xid(target.id)) else {
            return false;
        };
        self.window_pid(id) == Some(target.pid)
            && self.window_pid(parent) == Some(target.pid)
            && self.transient_of(id, parent)
            && crate::x11::window_is_modal(dialog.id)
    }
}

/// X ids are 32-bit; a wider one names no X window.
fn xid(window: u64) -> Option<Window> {
    Window::try_from(window).ok()
}

impl SavedFocus for FocusSnapshot {
    type Native = X;

    fn prior(&self) -> DesktopWindow {
        DesktopWindow {
            id: self.previous_focus_window().unwrap_or_default().into(),
            pid: self.previous_owner.unwrap_or_default(),
        }
    }

    fn captured(&self) -> Instant {
        self.captured
    }

    fn changes(&self, x: &X, strict: bool) -> Vec<String> {
        self.diff_state(
            x.core_focus().0,
            x.active_window(),
            x.stacking_top(),
            strict,
        )
    }

    fn input_moved(&self, x: &X) -> bool {
        x.core_focus().0 != self.core_focus
    }

    fn active_moved(&self, x: &X) -> bool {
        x.active_window() != self.active
    }

    fn record_only(&self, x: &X) -> bool {
        self.core_focus > 1
            && !self.input_moved(x)
            && self.stacking_top_matches(x.stacking_top())
            && self.active_moved(x)
    }

    fn new_windows(&self, x: &X) -> Vec<u64> {
        x.managed_clients()
            .into_iter()
            .filter(|w| !self.clients.contains(w))
            .map(u64::from)
            .collect()
    }

    /// Override-redirect popups only: not the driver's own cursor overlay,
    /// not a tooltip.
    fn new_popups(&self, x: &X, owner: Option<u32>) -> Vec<u64> {
        let foreign =
            |w: Window| owner.is_some() && x.popup_owner(w).is_some_and(|p| Some(p) != owner);
        x.mapped_popups()
            .into_iter()
            .filter(|w| !self.popups.contains(w))
            .filter(|w| !crate::overlay::is_x11_overlay_window(*w) && !x.passive_popup(*w))
            .filter(|w| !foreign(*w))
            .map(u64::from)
            .collect()
    }

    /// EWMH re-activation makes the WM restore stacking and its own focus
    /// bookkeeping; the explicit XSetInputFocus covers WMs that treat
    /// _NET_ACTIVE_WINDOW as raise-only and the no-WM case.
    fn reassert(&self, x: &X, record_only: bool) -> bool {
        if record_only {
            return bounce_core_focus(x, self.core_focus, self.revert_to);
        }
        if let Some(prev) = self.active {
            x.activate(prev, x.active_window().unwrap_or(0));
        }
        if self.core_focus > 1 {
            x.set_focus(self.core_focus, self.revert_to);
        }
        true
    }
}

fn effective_focus_window(
    active: Option<Window>,
    active_viewable: bool,
    core_focus: impl FnOnce() -> Window,
) -> Option<Window> {
    active.filter(|_| active_viewable).or_else(|| {
        let focus = core_focus();
        (focus > 1).then_some(focus)
    })
}

/// Borrow the focus for `xid`; see [`handback::borrow`].
pub(crate) fn borrow(
    xid: u64,
    pid: Option<u32>,
    mode: crate::interaction::RestoreMode,
) -> Result<Borrowed<FocusSnapshot>> {
    let target = DesktopWindow {
        pid: pid.unwrap_or_default(),
        id: xid,
    };
    let restore = mode == crate::interaction::RestoreMode::RestorePrevious;
    handback::borrow(target, restore, || {
        FocusSnapshot::capture().ok_or_else(|| {
            anyhow!(
                "{}: the prior X11 focus could not be read, so nothing was focused",
                super::foreground::CODE_UNAVAILABLE
            )
        })
    })
}

/// Run `body` (a background delivery) under [`handback::guard_background`].
pub fn guarded<T>(
    req: Request<'_>,
    target_pid: Option<u32>,
    body: impl FnOnce() -> Result<T>,
) -> Result<(T, Option<FocusGuardReport>)> {
    guarded_on(req, crate::wayland::is_wayland, X::open, target_pid, body)
}

fn guarded_on<T>(
    req: Request<'_>,
    wayland: impl FnOnce() -> bool,
    open: impl FnOnce() -> Result<X>,
    target_pid: Option<u32>,
    body: impl FnOnce() -> Result<T>,
) -> Result<(T, Option<FocusGuardReport>)> {
    // Native Wayland sessions do not expose desktop focus over X11. Opening
    // XWayland here would validate XWayland state against native Wayland
    // window ids and revoke `Dispatch` on any mismatch or action miss.
    if DesktopMode::foreground() || wayland() {
        return Ok((body()?, None));
    }
    let x = match open() {
        Ok(x) => x,
        Err(error) if Dispatch::current().focus_guard().is_some() => return Err(error),
        Err(_) => return Ok((body()?, None)),
    };
    let target = DesktopWindow {
        pid: target_pid.unwrap_or_default(),
        ..Dispatch::current().target()
    };
    let (value, report) = handback::guard_background(
        FocusSnapshot::capture_on(&x),
        &x,
        target,
        req.action.map(|a| a.deadline()),
        body,
    )?;
    Ok((value, Some(report)))
}

/// Filter zero XIDs out of `_NET_CLIENT_LIST_STACKING` before checking
/// emptiness, falling back to `_NET_CLIENT_LIST` (also filtered) only for the
/// managed client list. The returned stacking top stays `None` on fallback
/// because `_NET_CLIENT_LIST` is not guaranteed to be in stacking order.
fn resolve_managed_clients(
    stacking: Vec<Window>,
    fallback: impl FnOnce() -> Vec<Window>,
) -> (Option<Window>, Vec<Window>) {
    let stacking: Vec<Window> = stacking.into_iter().filter(|w| *w != 0).collect();
    if let Some(&top) = stacking.last() {
        return (Some(top), stacking);
    }
    let clients = fallback().into_iter().filter(|w| *w != 0).collect();
    (None, clients)
}

#[cfg(test)]
mod own_dialog_tests {
    use super::*;
    use crate::input::handback::Owed;
    use crate::test_env::Xvfb;
    use x11rb::protocol::xproto::ChangeWindowAttributesAux;
    use x11rb::wrapper::ConnectionExt as _;

    fn set32(conn: &RustConnection, win: u32, name: &str, ty: AtomEnum, values: &[u32]) {
        let atom = crate::x11::get_atom(conn, name).unwrap();
        conn.change_property32(PropMode::REPLACE, win, atom, ty, values)
            .unwrap();
    }
    /// The guard refuses background input when the owner it reads is not the
    /// PID `list_windows` gave out.
    #[test]
    fn a_sandboxed_app_owns_its_windows_by_its_host_pid() {
        // What the app calls itself in its PID namespace. Out here it is init.
        const INNER: u32 = 1;
        let host = std::process::id();
        let server = Xvfb::start(&[]);
        let (conn, screen) = RustConnection::connect(Some(&server.display)).unwrap();
        let root = conn.setup().roots[screen].root;
        let window = |parent, popup: bool| {
            let win = conn.generate_id().unwrap();
            let (class, aux) = (WindowClass::INPUT_OUTPUT, CreateWindowAux::new());
            let aux = aux.override_redirect(u32::from(popup));
            conn.create_window(0, win, parent, 0, 0, 50, 50, 0, class, 0, &aux)
                .unwrap();
            if parent == root {
                set32(&conn, win, "_NET_WM_PID", AtomEnum::CARDINAL, &[INNER]);
            }
            conn.map_window(win).unwrap().check().unwrap();
            win
        };
        let main = window(root, false);
        let focused_child = window(main, false);
        let dialog = window(root, false);
        let menu = window(root, true);
        let parent = [main];
        set32(&conn, dialog, "WM_TRANSIENT_FOR", AtomEnum::WINDOW, &parent);
        conn.get_input_focus().unwrap().reply().unwrap();

        let x = X::on(RustConnection::connect(Some(&server.display)).unwrap()).unwrap();
        for win in [main, focused_child, dialog, menu] {
            assert_eq!(x.owner(win.into()), Some(host));
        }
        assert!(x.own_dialog(host, dialog));
        assert!(!x.own_dialog(INNER, dialog));
        assert_eq!(x.popup_pid(menu.into()), Some(host));
        assert_eq!(x.popup_info(menu.into()).unwrap().pid, Some(host));
    }

    #[test]
    fn focus_restore_leaves_focus_on_a_dialog_the_app_opened() {
        let server = Xvfb::start(Xvfb::TRUSTS_NET_WM_PID);
        let name = &server.display;
        let (conn, screen) = RustConnection::connect(Some(name)).unwrap();
        let root = conn.setup().roots[screen].root;
        let window = |pid, transient| {
            let win = conn.generate_id().unwrap();
            conn.create_window(
                0,
                win,
                root,
                0,
                0,
                50,
                50,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new(),
            )
            .unwrap();
            if pid != 0 {
                set32(&conn, win, "_NET_WM_PID", AtomEnum::CARDINAL, &[pid]);
            }
            if transient != 0 {
                set32(
                    &conn,
                    win,
                    "WM_TRANSIENT_FOR",
                    AtomEnum::WINDOW,
                    &[transient],
                );
            }
            conn.map_window(win).unwrap();
            win
        };
        let main = window(4242, 0);
        let dialog = window(4242, main);
        let sibling = window(4242, 0);
        let foreign = window(4343, main);
        let typed = window(4242, 0);
        let pidless = window(0, main);
        set32(
            &conn,
            typed,
            "_NET_WM_WINDOW_TYPE",
            AtomEnum::ATOM,
            &[crate::x11::get_atom(&conn, "_NET_WM_WINDOW_TYPE_DIALOG").unwrap()],
        );
        set32(&conn, root, "_NET_ACTIVE_WINDOW", AtomEnum::WINDOW, &[main]);
        conn.set_input_focus(InputFocus::PARENT, main, 0u32)
            .unwrap()
            .check()
            .unwrap();
        let x = X::on(RustConnection::connect(Some(name)).unwrap()).unwrap();
        assert!(x.own_dialog(4242, dialog));
        assert!(x.own_dialog(4242, typed));
        for win in [sibling, foreign, pidless] {
            assert!(!x.own_dialog(4242, win));
        }
        let saved = FocusSnapshot::capture_on(&x);
        let restore = |saved: &FocusSnapshot| {
            handback::restore(saved, &x, None, Owed::Intrusion, None, || true)
        };
        // With no single target (parallel drag), preserve both a transient
        // and a typed dialog owned by the previously active app.
        for win in [dialog, typed] {
            set32(&conn, root, "_NET_ACTIVE_WINDOW", AtomEnum::WINDOW, &[win]);
            conn.set_input_focus(InputFocus::PARENT, win, 0u32)
                .unwrap()
                .check()
                .unwrap();
            let report = restore(&saved);
            assert_eq!(report.modal_for, Some(main.into()));
            assert_eq!(x.core_focus().0, win);
        }
        // One fake WM for the whole test. Only one client may select
        // SubstructureRedirect on the root, and the server releases a closed
        // client's selection when it gets to that disconnect, not when the
        // client drops it, so a second WM connection can get BadAccess.
        let wm = std::sync::Arc::new(RustConnection::connect(Some(name)).unwrap().0);
        wm.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_REDIRECT),
        )
        .unwrap()
        .check()
        .unwrap();
        // Each case starts with no activation left over from the one before.
        let drain = |wm: &RustConnection| {
            wm.get_input_focus().unwrap().reply().unwrap();
            while wm.poll_for_event().unwrap().is_some() {}
        };
        // The WM honors every activation, except the first delayed request opens a dialog.
        for delayed in [false, true] {
            drain(&wm);
            set32(
                &conn,
                root,
                "_NET_ACTIVE_WINDOW",
                AtomEnum::WINDOW,
                &[sibling],
            );
            conn.set_input_focus(InputFocus::PARENT, sibling, 0u32)
                .unwrap();
            conn.get_input_focus().unwrap().reply().unwrap();
            let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let done = stop.clone();
            let wm = wm.clone();
            let thread = std::thread::spawn(move || {
                let mut first = delayed;
                while !done.load(std::sync::atomic::Ordering::Relaxed) {
                    match wm.poll_for_event().unwrap() {
                        Some(Event::ClientMessage(event)) => {
                            let target = if first { dialog } else { event.window };
                            first = false;
                            set32(&wm, root, "_NET_ACTIVE_WINDOW", AtomEnum::WINDOW, &[target]);
                            wm.set_input_focus(InputFocus::PARENT, target, 0u32)
                                .unwrap();
                            wm.flush().unwrap();
                        }
                        _ => std::thread::sleep(Duration::from_millis(1)),
                    }
                }
            });
            restore(&saved);
            let focus = conn.get_input_focus().unwrap().reply().unwrap().focus;
            stop.store(true, std::sync::atomic::Ordering::Relaxed);
            thread.join().unwrap();
            assert_eq!(focus, if delayed { dialog } else { main });
        }
        // A click that closed the saved window leaves nothing to re-activate.
        drain(&wm);
        set32(
            &conn,
            root,
            "_NET_ACTIVE_WINDOW",
            AtomEnum::WINDOW,
            &[sibling],
        );
        conn.destroy_window(main).unwrap();
        conn.get_input_focus().unwrap().reply().unwrap();
        assert_eq!(restore(&saved).closed_window, Some(main.into()));
        wm.get_input_focus().unwrap().reply().unwrap();
        let mut activations = 0;
        while let Some(event) = wm.poll_for_event().unwrap() {
            activations += usize::from(matches!(event, Event::ClientMessage(_)));
        }
        assert_eq!(activations, 0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::desktop_state::desktop;

    #[test]
    #[ignore = "maps a real popup on a private X11 desktop"]
    fn popup_observation_and_desktop_agree_when_only_the_child_names_its_owner() -> Result<()> {
        use x11rb::wrapper::ConnectionExt as _;
        let _lock = crate::test_env::x11_focus_lock().blocking_lock();
        assert!(events::start());
        let x = X::open()?;
        let c = &x.conn;
        let pid = std::process::id();
        let popup = c.generate_id()?;
        let child = c.generate_id()?;
        for (id, parent, pos) in [(popup, x.root, 110), (child, popup, 0)] {
            c.create_window(
                COPY_DEPTH_FROM_PARENT,
                id,
                parent,
                pos,
                pos,
                48,
                32,
                0,
                WindowClass::INPUT_OUTPUT,
                0,
                &CreateWindowAux::new().override_redirect(1),
            )?
            .check()?;
        }
        c.change_property32(
            PropMode::REPLACE,
            child,
            x.atoms.net_wm_pid,
            AtomEnum::CARDINAL,
            &[pid],
        )?;
        c.change_property8(
            PropMode::REPLACE,
            child,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"Choices",
        )?;
        c.map_window(child)?;
        c.map_window(popup)?.check()?;
        let id = popup.into();
        let observed = x.popup_info(id).expect("mapped popup");
        assert_eq!(observed.pid, Some(pid));
        assert_eq!(observed.title, "Choices");
        assert_eq!(
            super::super::popup_under_screen_point(115, 115),
            Some(observed.clone())
        );
        assert_eq!(super::super::popup_of_pid(pid), Some(observed));
        let hint = Some(DesktopWindow { id, pid });
        let deadline = || Instant::now() + Duration::from_secs(1);
        assert!(desktop()
            .until(deadline(), |s| (s.menu == hint).then_some(()))
            .is_some());
        let kind = c.intern_atom(false, b"_NET_WM_WINDOW_TYPE")?.reply()?.atom;
        let tooltip = c
            .intern_atom(false, b"_NET_WM_WINDOW_TYPE_TOOLTIP")?
            .reply()?
            .atom;
        for (ty, passive) in [(AtomEnum::CARDINAL, false), (AtomEnum::ATOM, true)] {
            c.change_property32(PropMode::REPLACE, popup, kind, ty, &[tooltip])?
                .check()?;
            assert_eq!(x.passive_popup(popup), passive);
        }
        c.destroy_window(popup)?.check()?;
        assert!(desktop()
            .until(deadline(), |s| s.menu.is_none().then_some(()))
            .is_some());
        assert!(x.popup_info(id).is_none());
        Ok(())
    }

    #[test]
    fn a_transient_chain_reaches_its_ancestor_and_stops_on_a_cycle() {
        let hints = |w: Window| match w {
            3 => Some(2),
            2 => Some(1),
            8 => Some(9),
            9 => Some(8),
            _ => None,
        };
        assert!(transient_chain_reaches(2, 1, hints));
        assert!(transient_chain_reaches(3, 1, hints));
        assert!(!transient_chain_reaches(1, 1, hints));
        assert!(!transient_chain_reaches(5, 1, hints));
        assert!(!transient_chain_reaches(8, 1, hints));
    }

    #[test]
    fn capture_without_display_degrades_to_none() {
        let display = crate::test_env::unreachable_x11_display();
        let snapshot = FocusSnapshot::capture();
        drop(display);
        assert!(snapshot.is_none());
    }

    fn snapshot_with(
        core_focus: Window,
        active: Option<Window>,
        stacking_top: Option<Window>,
    ) -> FocusSnapshot {
        FocusSnapshot {
            captured: Instant::now(),
            core_focus,
            revert_to: InputFocus::PARENT,
            active,
            active_viewable: active.is_some(),
            stacking_top,
            popups: HashSet::new(),
            clients: active.into_iter().collect(),
            previous_owner: None,
        }
    }

    #[test]
    fn single_window_without_stacking_list_restores_to_active_window() {
        // xfwm4 4.18 omits `_NET_CLIENT_LIST_STACKING` when only one window is
        // open, then begins publishing it once a second window maps.
        let prior = 0x60_000c;
        let second = 0xa0_0003;
        let snap = snapshot_with(prior, Some(prior), None);
        assert_eq!(snap.expected_stacking_top(), Some(prior));

        // Still absent: unchanged in both non-strict and strict checks.
        assert!(snap.diff_state(prior, Some(prior), None, false).is_empty());
        assert!(snap.diff_state(prior, Some(prior), None, true).is_empty());
        assert!(snap.stacking_top_matches(None));

        // Second window maps and steals focus/stacking.
        assert_eq!(
            snap.diff_state(second, Some(second), Some(second), false),
            vec![
                format!("focus 0x{prior:x}->0x{second:x}"),
                format!("active 0x{prior:x}->0x{second:x}"),
                format!("stacking_top 0x{prior:x}->0x{second:x}"),
            ]
        );
        assert!(!snap.stacking_top_matches(Some(second)));

        // Second window rises on top without stealing focus: still detected.
        assert_eq!(
            snap.diff_state(prior, Some(prior), Some(second), false),
            vec![format!("stacking_top 0x{prior:x}->0x{second:x}")]
        );
        // Active/focus restored while second remains on top: not yet restored.
        assert_eq!(
            snap.diff_state(prior, Some(prior), Some(second), true),
            vec![format!("stacking_top 0x{prior:x}->0x{second:x}")]
        );

        // Prior window raised back to the top once the stacking list exists.
        assert!(snap
            .diff_state(prior, Some(prior), Some(prior), false)
            .is_empty());
        assert!(snap
            .diff_state(prior, Some(prior), Some(prior), true)
            .is_empty());
        assert!(snap.stacking_top_matches(Some(prior)));

        // Recorded stacking top distinct from active (e.g. always-on-top) is preserved,
        // while `None` matches (consistent with `diff_state`) when a WM omits
        // `_NET_CLIENT_LIST_STACKING` after dropping from 2 windows back to 1.
        let layered = snapshot_with(prior, Some(prior), Some(0x11_1111));
        assert_eq!(layered.expected_stacking_top(), Some(0x11_1111));
        assert!(layered.stacking_top_matches(Some(0x11_1111)));
        assert!(!layered.stacking_top_matches(Some(prior)));
        assert!(layered.stacking_top_matches(None));

        // 2-to-1 window drop on xfwm4: `stacking_top` becomes absent while prior stays focused.
        let two_windows = snapshot_with(prior, Some(prior), Some(prior));
        assert!(two_windows.stacking_top_matches(None));
        assert!(two_windows
            .diff_state(prior, Some(prior), None, false)
            .is_empty());
        assert!(two_windows
            .diff_state(prior, Some(prior), None, true)
            .is_empty());

        // Transiently cleared `_NET_ACTIVE_WINDOW` during capture falls back to `core_focus`.
        let transient_active = snapshot_with(prior, None, None);
        assert_eq!(transient_active.expected_stacking_top(), Some(prior));
        assert!(transient_active.stacking_top_matches(None));
        assert!(transient_active.stacking_top_matches(Some(prior)));
        assert!(!transient_active.stacking_top_matches(Some(second)));
        assert!(transient_active
            .diff_state(prior, None, Some(prior), true)
            .is_empty());
        assert_eq!(
            transient_active.diff_state(prior, None, Some(second), true),
            vec![format!("stacking_top 0x{prior:x}->0x{second:x}")]
        );

        // Empty desktop with no active window still treats None as expected in `diff_state`.
        let empty = snapshot_with(1, None, None);
        assert_eq!(empty.expected_stacking_top(), None);
        assert_eq!(
            empty.diff_state(1, None, Some(second), false),
            vec![format!("stacking_top 0x0->0x{second:x}")]
        );
    }

    #[test]
    fn resolve_managed_clients_filters_zeroes_before_falling_back() {
        let fallback_called = std::cell::Cell::new(false);
        let res = resolve_managed_clients(vec![0, 0x10, 0], || {
            fallback_called.set(true);
            vec![0x99]
        });
        assert_eq!(res, (Some(0x10), vec![0x10]));
        assert!(!fallback_called.get());

        // All-zero stacking list must fall back to `_NET_CLIENT_LIST` (also filtered),
        // keeping `stacking_top` as `None`.
        assert_eq!(
            resolve_managed_clients(vec![0], || vec![0, 0x10, 0, 0x20]),
            (None, vec![0x10, 0x20])
        );
        assert_eq!(
            resolve_managed_clients(vec![], || vec![0x10, 0x20]),
            (None, vec![0x10, 0x20])
        );
        assert_eq!(resolve_managed_clients(vec![0], || vec![0]), (None, vec![]));
    }

    #[test]
    fn stale_unviewable_active_window_matches_current_focus_window() {
        for (core_focus, expected) in [(0, None), (1, None), (0x200, Some(0x200))] {
            let stale = FocusSnapshot {
                active_viewable: false,
                ..snapshot_with(core_focus, Some(0x100), None)
            };
            assert_eq!(stale.previous_focus_window(), expected, "core={core_focus}");
            assert_eq!(
                effective_focus_window(Some(0x100), false, || core_focus),
                expected,
                "core={core_focus}"
            );
        }

        let live = snapshot_with(0, Some(0x100), None);
        assert_eq!(live.previous_focus_window(), Some(0x100));
        assert_eq!(
            effective_focus_window(Some(0x100), true, || {
                panic!("core_focus should not be queried when active is viewable")
            }),
            Some(0x100)
        );
        // A window that was viewable at capture and became unviewable before
        // validation still counts as a focus change.
        assert_ne!(
            effective_focus_window(Some(0x100), false, || 0),
            live.previous_focus_window()
        );
    }

    #[tokio::test]
    async fn direct_host_skips_even_session_detection_and_focus_capture() {
        DesktopMode::Foreground
            .scope(async {
                let result = guarded_on(
                    Request::default(),
                    || panic!("guard detected session"),
                    || panic!("guard opened X11"),
                    Some(123),
                    || Ok(7),
                )
                .unwrap();
                assert_eq!(result, (7, None));
                assert!(Dispatch::current().focus_guard().is_none());
            })
            .await;
    }

    #[tokio::test]
    async fn guarded_skips_x11_on_wayland_without_revoking_dispatch() {
        cua_driver_core::desktop_state::request(async {
            let (value, report) = guarded_on(
                Request::default(),
                || true,
                || panic!("must not open X11 on native Wayland"),
                Some(123),
                || Ok(7),
            )
            .expect("Wayland body runs without X11 guard");
            assert_eq!((value, report), (7, None));
            assert!(Dispatch::current().focus_guard().is_none());

            let error = guarded_on(
                Request::default(),
                || true,
                || panic!("must not open X11 on native Wayland"),
                Some(123),
                || Err::<(), _>(anyhow!("missing action")),
            )
            .unwrap_err();
            assert!(error.to_string().contains("missing action"), "{error}");
            assert!(Dispatch::current().check().is_ok());
            assert!(
                cua_driver_core::desktop_state::foreground::operation_deadline(
                    Duration::from_secs(3)
                ) > Instant::now() + Duration::from_secs(2),
                "Wayland guarded call must not collapse operation_deadline"
            );
        })
        .await
        .unwrap();
    }

    #[test]
    fn empty_desktop_snapshot_exits_restore_early() {
        for focus in [0, 1] {
            let empty = snapshot_with(focus, None, None);
            assert!(empty.previous_focus_window().is_none());
            assert_eq!(
                empty.restore_if_changed_until(None, None),
                FocusGuardReport::default()
            );
            let started = Instant::now();
            let report =
                empty.restore_if_changed_until(None, Some(Instant::now() + Duration::from_secs(5)));
            assert_eq!(report, FocusGuardReport::default());
            assert!(
                started.elapsed() < Duration::from_millis(200),
                "empty desktop restore should not wait, took {:?}",
                started.elapsed()
            );
        }
    }
}

#[cfg(test)]
mod grab_tests {
    use super::*;

    /// Records the bounce's requests; the request for `fail` errors, and
    /// `focus` is what the server reports afterwards.
    struct FakeFocus {
        log: std::cell::RefCell<Vec<String>>,
        fail: Option<Window>,
        focus: Window,
    }

    impl FocusRequests for FakeFocus {
        type Pending<'a> = Window;

        fn request_focus(&self, window: Window, _: InputFocus) -> Option<Window> {
            self.log.borrow_mut().push(format!("send {window}"));
            Some(window)
        }

        fn succeeded(&self, window: Window) -> bool {
            self.log.borrow_mut().push(format!("check {window}"));
            self.fail != Some(window)
        }

        fn focused_window(&self) -> Window {
            self.focus
        }
    }

    fn fake(fail: Option<Window>, focus: Window) -> FakeFocus {
        FakeFocus {
            log: Default::default(),
            fail,
            focus,
        }
    }

    #[test]
    fn the_bounce_sends_both_focus_requests_before_checking_either() {
        let x = fake(None, 0x42);
        assert!(bounce_core_focus(&x, 0x42, InputFocus::PARENT));
        assert_eq!(
            *x.log.borrow(),
            ["send 0", "send 66", "check 0", "check 66"]
        );
    }

    #[test]
    fn a_bounce_whose_saved_window_is_gone_does_not_restore() {
        // BadMatch: the saved window unmapped before the second request.
        assert!(!bounce_core_focus(
            &fake(Some(0x42), 0),
            0x42,
            InputFocus::PARENT
        ));
        // The request went through, but the core focus is still not there.
        assert!(!bounce_core_focus(&fake(None, 0), 0x42, InputFocus::PARENT));
    }
}

#[cfg(test)]
mod minimize_tests {
    use super::*;

    #[test]
    fn wm_state_iconic_normal_and_withdrawn_are_authoritative() {
        // IconicState (3) is minimized regardless of EWMH/MapState fallback inputs.
        assert_eq!(
            classify_minimized(Some(WM_STATE_ICONIC), None, None),
            Some(true)
        );
        assert_eq!(
            classify_minimized(Some(WM_STATE_ICONIC), Some(false), Some(MapState::VIEWABLE)),
            Some(true)
        );

        // NormalState (1) is never minimized even if _NET_WM_STATE_HIDDEN is
        // set (e.g. shaded windows or windows on another workspace).
        assert_eq!(
            classify_minimized(Some(WM_STATE_NORMAL), None, None),
            Some(false)
        );
        assert_eq!(
            classify_minimized(Some(WM_STATE_NORMAL), Some(true), Some(MapState::UNMAPPED)),
            Some(false)
        );

        // WithdrawnState (0) is not minimized so bring_to_front never sends a
        // spurious MapRequest for a withdrawn window.
        assert_eq!(
            classify_minimized(Some(WM_STATE_WITHDRAWN), None, None),
            Some(false)
        );
        assert_eq!(
            classify_minimized(
                Some(WM_STATE_WITHDRAWN),
                Some(true),
                Some(MapState::UNMAPPED),
            ),
            Some(false)
        );
    }

    #[test]
    fn fallback_uses_hidden_and_non_viewable_map_state_when_wm_state_is_absent() {
        assert_eq!(
            classify_minimized(None, Some(true), Some(MapState::UNMAPPED)),
            Some(true)
        );
        assert_eq!(
            classify_minimized(None, Some(true), Some(MapState::UNVIEWABLE)),
            Some(true)
        );
        assert_eq!(
            classify_minimized(None, Some(true), Some(MapState::VIEWABLE)),
            Some(false)
        );
        assert_eq!(
            classify_minimized(None, Some(false), Some(MapState::UNMAPPED)),
            Some(false)
        );
        assert_eq!(
            classify_minimized(None, Some(false), Some(MapState::VIEWABLE)),
            Some(false)
        );

        // X11 query failures in the fallback must propagate as None.
        assert_eq!(
            classify_minimized(None, None, Some(MapState::UNMAPPED)),
            None
        );
        assert_eq!(classify_minimized(None, Some(true), None), None);
        assert_eq!(classify_minimized(None, None, None), None);
    }

    #[test]
    fn compute_unminimized_never_inverts_x11_errors_into_true() {
        assert!(compute_unminimized(Some(true), Some(false)));

        // X11 query errors (None) on either side must never become true.
        assert!(!compute_unminimized(Some(true), None));
        assert!(!compute_unminimized(None, Some(false)));
        assert!(!compute_unminimized(None, None));
        assert!(!compute_unminimized(Some(false), None));
        assert!(!compute_unminimized(None, Some(true)));

        // Still minimized or was never minimized.
        assert!(!compute_unminimized(Some(true), Some(true)));
        assert!(!compute_unminimized(Some(false), Some(false)));
        assert!(!compute_unminimized(Some(false), Some(true)));
    }
}
