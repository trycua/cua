// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Background non-invasiveness safety net for X11.
//!
//! A `delivery_mode:"background"` action must leave the user's desktop as it
//! found it: the core keyboard focus (`XGetInputFocus`), the window manager's
//! active window (`_NET_ACTIVE_WINDOW`) and the top of the stacking order.
//! The focus-free routes (MPX virtual keyboard, AT-SPI actions) never touch
//! those themselves, but the *application* may: GTK/VCL activate their
//! toplevel when a menu opens, mutter focuses a freshly mapped transient
//! dialog, Nautilus presents its window after a navigation shortcut.
//!
//! [`FocusSnapshot::capture`] records the three signals before an action and
//! [`FocusSnapshot::restore_if_changed`] re-asserts them afterwards when they
//! moved *away from the user*: the previously active window is re-activated
//! through EWMH (so the WM's own bookkeeping and stacking follow) and the
//! previous core focus is re-set.
//!
//! A move that stays inside the target application is not an intrusion: when
//! the target app already owned the focus and it opens a dialog that mutter
//! focuses, the user (or the agent) asked for that dialog. Re-activating the
//! main window there would undo the app's own behaviour and send the next
//! pid-only keystrokes to the wrong window, so the guard leaves it and reports
//! `focus_outcome: same_app_dialog` instead. The outcome is reported, never
//! hidden: a toolkit keyboard grab held by an open menu cannot be undone
//! without closing the menu, so it is surfaced as `grab_held_by`.

pub(crate) mod events;
pub mod live;
mod stacking;
pub(crate) use stacking::accessibility;

use super::Request;
use crate::interaction::policy::{guard_restore, GuardRestore};
use anyhow::{anyhow, Result};
use cua_driver_core::desktop_state::{
    desktop, DesktopMode, Dispatch, Mode, Release, Window as DesktopWindow, Worker,
};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection as _;
use x11rb::protocol::xproto::{
    AtomEnum, ClientMessageEvent, ConnectionExt as _, CreateWindowAux, EventMask, InputFocus,
    MapState, PropMode, Window, WindowClass,
};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use x11rb::COPY_DEPTH_FROM_PARENT;

/// Even a client that answered _NET_WM_PING can schedule a menu on
/// a toolkit timer. Only the final handback of a loan needs this check.
/// This guard is independent of the host's evidence/observation budget.
const MENU_GUARD: Duration = Duration::from_millis(220);
const MAPPING_GUARD: Duration = Duration::from_millis(900);
const RESTORE_LIMIT: Duration = Duration::from_millis(100);
/// Fallback poll interval while waiting for an async launcher (e.g. `xdg-open`)
/// to map its window or move focus. The desktop event stream wakes the wait
/// earlier whenever X11 publishes property/focus/map events.
const ASYNC_WAIT_POLL: Duration = Duration::from_millis(25);
/// Bound on the ancestor / transient walk when attributing a window to a pid.
const OWNER_WALK_LIMIT: usize = 16;

pub(super) struct Atoms {
    pub(super) net_active_window: u32,
    net_client_list: u32,
    net_client_list_stacking: u32,
    pub(super) net_wm_pid: u32,
    net_wm_name: u32,
}

pub(crate) struct X {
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
        let atoms = Atoms {
            net_active_window: active.reply()?.atom,
            net_client_list: list.reply()?.atom,
            net_client_list_stacking: stack.reply()?.atom,
            net_wm_pid: pid.reply()?.atom,
            net_wm_name: name.reply()?.atom,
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

    pub(super) fn focus_pair(&self) -> (Option<Window>, Window) {
        (self.active_window(), self.core_focus().0)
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
        self.first(window, self.atoms.net_wm_pid, AtomEnum::CARDINAL)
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

    /// `window` says it is a tooltip, notification or drag icon: mapped and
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
        let Some(kind) = kind else { return false };
        let passive = [tooltip, notice, drag];
        self.conn
            .get_property(false, window, kind, AtomEnum::ATOM, 0, 8)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| {
                r.value32()
                    .is_some_and(|mut v| v.any(|id| passive.contains(&Some(id))))
            })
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

/// A window of the target application that appeared or took the focus.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SameAppWindow {
    pub window: u64,
    pub title: String,
    /// It received the desktop focus (else it was merely mapped).
    pub focused: bool,
}

/// Outcome of the post-action check and restore.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FocusGuardReport {
    /// The core focus, active window or stacking top moved after the action.
    pub changed: bool,
    /// They were moved back (verified stable) before the tool returned.
    pub restored: bool,
    /// The user selected the current foreground during delivery.
    pub user_selection: bool,
    /// Human-readable list of what moved (`focus 0x..->0x..`, ...).
    pub changes: Vec<String>,
    /// A new override-redirect popup (menu, combo list) appeared, so its
    /// toolkit now holds a keyboard grab that cannot be released without
    /// closing it; the pid that owns it (falls back to the action's target).
    pub grab_held_by: Option<u32>,
    /// The target application opened (and possibly focused) one of its own
    /// windows; the guard left it alone.
    pub same_app_window: Option<SameAppWindow>,
    /// The window that held the focus before the action no longer exists
    /// (the action closed a dialog); there is nothing to restore to, the
    /// focus went to `same_app_window` / wherever the WM put it.
    pub closed_window: Option<u64>,
    /// The action opened a dialog transient for the window that held the
    /// focus (`WM_TRANSIENT_FOR`), and the dialog took the focus: that window
    /// is blocked by the dialog, so the focus was left on it. The dialog is
    /// `same_app_window`.
    pub modal_for: Option<u64>,
    /// Milliseconds spent watching and restoring after delivery.
    pub elapsed_ms: u64,
}

impl FocusGuardReport {
    /// `window_closed` / `modal_dialog` / `same_app_dialog` / `restored` /
    /// `grab_held` / `not_restored` once something moved.
    pub fn outcome(&self) -> Option<&'static str> {
        if !self.changed {
            return None;
        }
        Some(if self.user_selection {
            "user_selection"
        } else if self.closed_window.is_some() {
            "window_closed"
        } else if self.modal_for.is_some() {
            "modal_dialog"
        } else if self.same_app_window.as_ref().is_some_and(|w| w.focused) {
            "same_app_dialog"
        } else if self.restored {
            "restored"
        } else if self.grab_held_by.is_some() {
            "grab_held"
        } else {
            "not_restored"
        })
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "focus_changed": self.changed,
            "focus_restored": self.restored,
        });
        if let Some(outcome) = self.outcome() {
            v["focus_outcome"] = serde_json::json!(outcome);
        }
        if !self.changes.is_empty() {
            v["focus_changes"] = serde_json::json!(self.changes);
        }
        if let Some(pid) = self.grab_held_by {
            v["grab_held_by"] = serde_json::json!(pid);
        }
        if let Some(closed) = self.closed_window {
            v["focus_window_closed"] = serde_json::json!(closed);
        }
        if let Some(parent) = self.modal_for {
            v["focus_modal_for"] = serde_json::json!(parent);
        }
        if let Some(window) = &self.same_app_window {
            v["app_window_opened"] = serde_json::json!({
                "window_id": window.window,
                "title": window.title,
                "focused": window.focused,
            });
        }
        v
    }

    /// A `window_change` evidence item when the target application mapped or
    /// focused one of its own windows, or closed the one holding the focus:
    /// the public action contract keeps `evidence[]`, while the flat guard
    /// fields are reduced away.
    pub fn evidence_item(&self) -> Option<serde_json::Value> {
        if let Some(closed) = self.closed_window {
            return Some(serde_json::json!({
                "kind": "window_change",
                "detail": format!(
                    "window {closed}, which held the focus, was closed by the action{}",
                    self.same_app_window
                        .as_ref()
                        .map(|w| format!("; the focus moved to {} \"{}\"", w.window, w.title))
                        .unwrap_or_default()
                ),
            }));
        }
        let window = self.same_app_window.as_ref()?;
        if let Some(parent) = self.modal_for {
            return Some(serde_json::json!({
                "kind": "window_change",
                "detail": format!(
                    "the action opened dialog {} \"{}\" over window {parent}, \
                     which held the focus; the dialog now holds it",
                    window.window, window.title
                ),
            }));
        }
        Some(serde_json::json!({
            "kind": "window_change",
            "detail": format!(
                "the application {} its own window {} \"{}\"",
                if window.focused { "opened and focused" } else { "opened" },
                window.window,
                window.title
            ),
        }))
    }

    /// One sentence for the tool's text content; empty when nothing moved.
    pub fn summary(&self) -> String {
        let mut s = String::new();
        match (&self.same_app_window, self.changed) {
            _ if self.user_selection => s.push_str(
                " User input changed focus. The selection was left in place (focus_outcome=user_selection)."
            ),
            _ if self.closed_window.is_some() => s.push_str(&format!(
                " The window that held the focus ({}) was closed by this action \
                 (focus_outcome=window_closed); the focus moved to {}.",
                self.closed_window.unwrap_or(0),
                self.same_app_window
                    .as_ref()
                    .map(|w| format!("{} \"{}\"", w.window, w.title))
                    .unwrap_or_else(|| "another window".to_owned())
            )),
            (Some(window), _) if self.modal_for.is_some() => s.push_str(&format!(
                " The action opened dialog {} \"{}\" over the window that held the \
                 focus ({}), and the dialog now holds the focus \
                 (focus_outcome=modal_dialog, left in place).",
                window.window,
                window.title,
                self.modal_for.unwrap_or(0)
            )),
            (Some(window), _) if window.focused => s.push_str(&format!(
                " The application opened its own window {} \"{}\" and it now holds the \
                 focus (focus_outcome=same_app_dialog, left in place); pid-only \
                 type_text/press_key go to that window.",
                window.window, window.title
            )),
            (Some(window), false) => s.push_str(&format!(
                " The application opened its own window {} \"{}\".",
                window.window, window.title
            )),
            (_, true) if self.grab_held_by.is_some() && !self.restored => s.push_str(&format!(
                " The application moved the desktop focus ({}) and its open popup holds \
                 the keyboard grab, so it was left in place (focus_outcome=grab_held).",
                self.changes.join(", ")
            )),
            (_, true) => s.push_str(&format!(
                " The application moved the desktop focus ({}); {}.",
                self.changes.join(", "),
                if self.restored {
                    "it was restored to the previous window (focus_outcome=restored)"
                } else {
                    "restoring it did not hold (focus_outcome=not_restored)"
                }
            )),
            _ => {}
        }
        if let Some(pid) = self.grab_held_by {
            s.push_str(&format!(
                " A popup menu is open, so pid {pid} holds a keyboard grab until it closes."
            ));
        }
        s
    }
}

fn user_activity_after_input(background: bool, elapsed: Duration, idle: Option<Duration>) -> bool {
    match idle {
        None => background,
        Some(idle) if background => idle <= elapsed + Duration::from_millis(2),
        // Server time is quantized to milliseconds and XTest can remain in
        // flight after admission. Do not attribute our own tap to the user.
        Some(idle) => idle + Duration::from_millis(10) < elapsed,
    }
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
    fn diff(&self, x: &X, strict: bool) -> Vec<String> {
        self.diff_state(
            x.core_focus().0,
            x.active_window(),
            x.stacking_top(),
            strict,
        )
    }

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

    /// Managed toplevels that were not in the client list at capture time,
    /// topmost last when stacking order is published.
    fn new_clients(&self, x: &X) -> Vec<Window> {
        x.managed_clients()
            .into_iter()
            .filter(|w| !self.clients.contains(w))
            .collect()
    }

    /// Whether focus/stacking moved, a new managed toplevel appeared, or the
    /// prior focus window is no longer viewable.
    fn activity_observed(&self, x: &X) -> bool {
        !self.diff(x, false).is_empty()
            || !self.new_clients(x).is_empty()
            || self
                .previous_focus_window()
                .is_some_and(|w| !x.window_viewable(w))
    }

    /// The window the desktop focus sits on now (the WM's active window when
    /// it still exists — `_NET_ACTIVE_WINDOW` lags a destroyed dialog by a
    /// beat — else the core focus).
    fn current_focus_window(&self, x: &X) -> Option<Window> {
        let active = x.active_window();
        let active_viewable = active.is_some_and(|w| x.window_viewable(w));
        effective_focus_window(active, active_viewable, || x.core_focus().0)
    }

    /// The window that held the focus at capture time (active while viewable,
    /// else core).
    pub(crate) fn previous_focus_window(&self) -> Option<Window> {
        effective_focus_window(self.active, self.active_viewable, || self.core_focus)
    }

    pub(crate) fn previous(&self) -> DesktopWindow {
        DesktopWindow {
            id: self.previous_focus_window().unwrap_or_default().into(),
            pid: self.previous_owner.unwrap_or_default(),
        }
    }

    pub fn restore_if_changed(&self, target_pid: Option<u32>) -> FocusGuardReport {
        self.restore_if_changed_until(target_pid, None)
    }

    /// Like [`Self::restore_if_changed`], but when `wait_until` is `Some` and
    /// a prior window held focus, first waits up to `wait_until` (further
    /// clamped by the current operation deadline) for focus drift, a newly
    /// mapped managed client, or closure of the prior window before restoring.
    /// Used after an async launcher (e.g. `xdg-open` under XFCE/GNOME/KDE) or
    /// slow direct launch finishes before the handler window maps. Callers
    /// crossing `spawn_blocking` should resolve `wait_until` via
    /// `crate::interaction::operation_deadline` on the originating task first.
    pub(crate) fn restore_if_changed_until(
        &self,
        target_pid: Option<u32>,
        wait_until: Option<Instant>,
    ) -> FocusGuardReport {
        if self.previous_focus_window().is_none() {
            return FocusGuardReport::default();
        }
        let Ok(x) = X::open() else {
            return FocusGuardReport::default();
        };
        if let Some(deadline) = wait_until {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let budget = crate::interaction::operation_deadline(remaining)
                .saturating_duration_since(Instant::now());
            if !budget.is_zero() {
                let _ = events::start();
                let seen = std::cell::Cell::new(desktop().snapshot().epoch);
                wait_for_activity(
                    budget,
                    ASYNC_WAIT_POLL,
                    Instant::now,
                    || {
                        seen.set(desktop().snapshot().epoch);
                        self.activity_observed(&x)
                    },
                    |until| {
                        let epoch = seen.get();
                        desktop().until(until, |s| (s.epoch > epoch).then_some(()));
                    },
                );
            }
        }
        self.restore_when(&x, target_pid, true, wait_until, || true)
    }

    pub(crate) fn restore_after_foreground(
        &self,
        target_pid: Option<u32>,
    ) -> Option<FocusGuardReport> {
        Some(self.restore_when(&X::open().ok()?, target_pid, false, None, || true))
    }

    pub(crate) fn menu_after(&self, target: Window, pid: Option<u32>) -> Option<u32> {
        let x = X::open().ok()?;
        let mut popup = None;
        desktop().confirm(desktop().guard_until(MENU_GUARD), || {
            let popups = self.new_popups(&x, pid);
            popup = (!popups.is_empty())
                .then(|| popups.iter().find_map(|w| x.window_pid(*w)).or(pid))
                .flatten();
            popup.is_some() || x.active_window().is_some_and(|w| w != target)
        });
        popup
    }

    /// Override-redirect popups mapped since capture that hold a grab: not
    /// the driver's own cursor overlay, not a tooltip. With `owner`, not a
    /// popup another process says is its own either.
    fn new_popups(&self, x: &X, owner: Option<u32>) -> Vec<Window> {
        let foreign =
            |w: Window| owner.is_some() && x.popup_owner(w).is_some_and(|p| Some(p) != owner);
        x.mapped_popups()
            .into_iter()
            .filter(|w| !self.popups.contains(w))
            .filter(|w| !crate::overlay::is_x11_overlay_window(*w) && !x.passive_popup(*w))
            .filter(|w| !foreign(*w))
            .collect()
    }

    // XScreenSaver reports elapsed time only. No keycodes, coordinates or
    // user history are collected. Background guards compare `self.captured`
    // directly against `X::idle_time()` (they do not depend on `desktop()` or
    // `events::start()`). In the foreground our own XTest events reset this
    // clock, so require activity after the last send. A passive guard must also
    // yield when the user chose the guarded target itself.
    fn user_switched(&self, x: &X, current: Option<u32>, background: bool) -> bool {
        if current.is_none() || current == self.previous_owner {
            return false;
        }
        let since = if background {
            self.captured
        } else {
            let Some(last) = desktop().last_foreground_input() else {
                return false;
            };
            last
        };
        user_activity_after_input(background, since.elapsed(), x.idle_time())
    }

    /// The prior was already returned. Only a newly active, transient
    /// modal of this target can justify a second correction. Unavailable
    /// idle information, a menu, a user selection or XID reuse vetoes it.
    pub(crate) fn restore_late_dialog(
        &self,
        target: DesktopWindow,
        dialog: DesktopWindow,
    ) -> Result<()> {
        let x = X::open()?;
        let Some(sent) = desktop().last_foreground_input() else {
            return Ok(());
        };
        let id = dialog.id as Window;
        let pid = Some(target.pid);
        // FocusIn may arrive before the WM has replaced the prior (or
        // cleared) active-window property. Wait only for this selection.
        let prior = self.previous_focus_window();
        let selected = desktop().until(Instant::now() + RESTORE_LIMIT, |_| {
            if !desktop().late_dialog_selected(dialog)? {
                return Some(false);
            }
            let active = x.active_window()?;
            (Some(active) != prior).then_some(active == id)
        });
        if selected != Some(true)
            || x.window_pid(id) != pid
            || x.window_pid(target.id as Window) != pid
            || prior.and_then(|w| x.owner_pid(w)) != self.previous_owner
            || !x.transient_of(id, target.id as Window)
            || !crate::x11::window_is_modal(dialog.id)
        {
            return Ok(());
        }
        let report = self.restore_when(&x, pid, false, None, || {
            x.idle_time()
                .is_some_and(|idle| !user_activity_after_input(false, sent.elapsed(), Some(idle)))
                && x.active_window() == Some(id)
                && desktop().late_dialog_selected(dialog) == Some(true)
        });
        if let Some(why) = unrestored_reason(Some(&report)) {
            anyhow::bail!("{why}");
        }
        Ok(())
    }

    fn restore_when(
        &self,
        x: &X,
        target_pid: Option<u32>,
        same_app: bool,
        mapping_until: Option<Instant>,
        selection_still_safe: impl FnOnce() -> bool,
    ) -> FocusGuardReport {
        if self.previous_focus_window().is_none() {
            return FocusGuardReport::default();
        }
        let started = Instant::now();
        let mut report = FocusGuardReport::default();
        let mut changes = self.diff(x, !same_app);
        let mut new_clients = self.new_clients(x);
        let describe = |window: Window, focused| SameAppWindow {
            window: window.into(),
            title: x.window_title(window),
            focused,
        };
        let topmost = |windows: &[Window]| {
            let pid = target_pid?;
            windows
                .iter()
                .rev()
                .copied()
                .find(|w| x.owner_pid(*w) == Some(pid))
        };
        // When the target already owned focus, its own new window is
        // sufficient evidence without waiting for the WM to focus it.
        let own_window = if changes.is_empty() && self.previous_owner == target_pid {
            topmost(&new_clients)
        } else {
            None
        };
        // A just-created toplevel may still be waiting for the WM to map
        // it. Only an actual new window needs this longer guard.
        if same_app && changes.is_empty() && !new_clients.is_empty() && own_window.is_none() {
            let deadline = crate::interaction::operation_deadline(MAPPING_GUARD);
            desktop().confirm(
                mapping_until.map_or(deadline, |end| end.min(deadline)),
                || {
                    changes = self.diff(x, false);
                    new_clients = self.new_clients(x);
                    !changes.is_empty() || new_clients.is_empty()
                },
            );
        }
        let new_popups = self.new_popups(x, target_pid.filter(|_| !same_app));
        if !new_popups.is_empty() {
            report.grab_held_by = new_popups
                .iter()
                .find_map(|w| x.window_pid(*w))
                .or(target_pid);
        }

        if changes.is_empty() {
            report.same_app_window = own_window.map(|w| describe(w, false));
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            return report;
        }
        report.changed = true;
        report.changes = changes;
        // The target application mapped one of its own top-levels (a dialog
        // opened by a key or a menu item) while another application owned the
        // focus: the focus may still be restored below, but the new window is
        // the action's effect and is reported as such.
        let focus_window = self.current_focus_window(x);
        report.same_app_window =
            topmost(&new_clients).map(|w| describe(w, focus_window == Some(w)));

        // The action closed the window that held the focus (Escape / OK on
        // a dialog): nothing to restore to, the WM already moved on.
        let closed = self
            .previous_focus_window()
            .filter(|w| !x.window_viewable(*w));
        // The action opened a dialog over the window that held the focus and
        // the dialog took it (a click that opens a modal): restoring would
        // re-activate the blocked parent, which the WM hands back to the
        // dialog, so the restore can never hold.
        let dialog = self.previous_focus_window().and_then(|prior| {
            let dialog = x.focused_transient(prior, focus_window).or_else(|| {
                focus_window.filter(|&w| {
                    same_app
                        && target_pid.is_none()
                        && w != prior
                        && self.previous_owner.is_some_and(|pid| x.own_dialog(pid, w))
                })
            })?;
            Some((prior, dialog))
        });
        let new_owner = focus_window.and_then(|w| x.owner_pid(w));
        // Only the WM's active-window record moved: the core focus and the
        // stacking top are as saved. The same-app rule does not apply, since
        // the focus never left the saved window.
        let wm_only = self.core_focus > 1
            && x.core_focus().0 == self.core_focus
            && self.stacking_top_matches(x.stacking_top())
            && x.active_window() != self.active;
        if !wm_only && self.user_switched(x, new_owner, same_app) {
            report.user_selection = true;
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            return report;
        }
        match guard_restore(
            closed.is_some(),
            dialog.is_some(),
            target_pid.filter(|_| same_app),
            self.previous_owner,
            new_owner.filter(|_| !wm_only),
            report.grab_held_by.is_some(),
        ) {
            GuardRestore::PriorClosed => {
                report.closed_window = closed.map(u64::from);
                report.same_app_window = focus_window.map(|w| describe(w, true));
                report.elapsed_ms = started.elapsed().as_millis() as u64;
                return report;
            }
            GuardRestore::ModalOfPrior => {
                let (prior, window) =
                    dialog.expect("modal disposition requires a focused transient");
                report.modal_for = Some(prior.into());
                report.same_app_window = Some(describe(window, true));
                report.elapsed_ms = started.elapsed().as_millis() as u64;
                return report;
            }
            GuardRestore::SameAppDialog => {
                let window = focus_window.unwrap_or(0);
                report.same_app_window = Some(describe(window, true));
                report.elapsed_ms = started.elapsed().as_millis() as u64;
                return report;
            }
            GuardRestore::GrabHeld => {
                report.elapsed_ms = started.elapsed().as_millis() as u64;
                return report;
            }
            GuardRestore::Restore => {}
        }

        // Restore. EWMH re-activation makes the WM restore stacking and its
        // own focus bookkeeping; the explicit XSetInputFocus covers WMs that
        // treat _NET_ACTIVE_WINDOW as raise-only and the no-WM case.
        let before = desktop().snapshot();
        let expected = self.previous();
        let focus_changed = x.active_window() != self.active || x.core_focus().0 != self.core_focus;
        if !selection_still_safe() {
            report.user_selection = true;
            report.elapsed_ms = started.elapsed().as_millis() as u64;
            return report;
        }
        if self.reassert(x, wm_only) {
            let verified = || self.diff(x, true).is_empty();
            let end = Instant::now() + RESTORE_LIMIT;
            report.restored = if focus_changed && expected.id != 0 {
                desktop().confirm_focus(before, expected, end, verified)
            } else {
                desktop().confirm(end, verified)
            };
        }
        if !report.restored {
            tracing::warn!(
                "background focus guard: could not restore {:?}",
                report.changes
            );
        }
        report.elapsed_ms = started.elapsed().as_millis() as u64;
        report
    }

    /// False when a core-focus bounce failed, which ends the restore.
    fn reassert(&self, x: &X, wm_only: bool) -> bool {
        if wm_only {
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

/// The previous window may have closed or yielded to a dialog, menu or
/// user selection. Only an unexplained transfer of focus is a failure.
pub(crate) fn unrestored_reason(report: Option<&FocusGuardReport>) -> Option<String> {
    match report {
        None => Some("the display could not be opened".to_owned()),
        Some(r)
            if r.changed
                && !r.restored
                && !r.user_selection
                && r.closed_window.is_none()
                && r.modal_for.is_none()
                && r.grab_held_by.is_none() =>
        {
            Some(format!("not_restored ({})", r.changes.join(", ")))
        }
        Some(_) => None,
    }
}

/// Let the desktop worker own restoration for the entire loan, including
/// failed activation, cancelled batches and dialogs arriving after handback.
/// Only a single borrowed call needs the snapshot for an immediate menu report.
pub(crate) fn borrow(
    xid: u64,
    pid: Option<u32>,
    mode: crate::interaction::RestoreMode,
) -> Result<(Worker, Option<Arc<FocusSnapshot>>, bool)> {
    let target = DesktopWindow {
        pid: pid.unwrap_or_default(),
        id: xid,
    };
    let retained = matches!(Dispatch::current().focus_guard(),
        Some((Mode::Active | Mode::Borrowed, window)) if window == target);
    let prior = if !retained && mode == crate::interaction::RestoreMode::RestorePrevious {
        Some(Arc::new(FocusSnapshot::capture().ok_or_else(|| {
            anyhow!(
                "{}: the prior X11 focus could not be read, so nothing was focused",
                super::foreground::CODE_UNAVAILABLE
            )
        })?))
    } else {
        None
    };
    let saved = prior
        .as_deref()
        .map(FocusSnapshot::previous)
        .unwrap_or_default();
    let borrowed = saved.id != 0 && saved.id != xid;
    let report_menu = borrowed && !cua_driver_core::pacing::in_batch();
    let report = prior.as_ref().filter(|_| report_menu).cloned();
    let worker = Worker::begin_with_modal_guard(
        target,
        saved,
        if borrowed {
            Mode::Borrowed
        } else {
            Mode::Active
        },
        move |release| {
            let Some(saved) = prior.filter(|p| p.previous_focus_window().is_some()) else {
                return Ok(None);
            };
            if borrowed && (!report_menu || release == Release::Interrupted) {
                saved.menu_after(xid as Window, pid);
            }
            let restored = saved.restore_after_foreground(pid);
            if let Some(why) = unrestored_reason(restored.as_ref()) {
                anyhow::bail!("{why}");
            }
            if borrowed && restored.is_some_and(|r| r.restored) {
                return Ok(Some(Box::new(move |dialog| {
                    saved.restore_late_dialog(target, dialog)
                })));
            }
            Ok(None)
        },
    )?;
    // Never reactivate a lost target between SDK calls.
    let may_activate = worker.first && saved.id != xid;
    Ok((worker, report, may_activate))
}

/// Run `body` (a background delivery) between a snapshot and a restore.
/// The restore runs whether or not the body succeeded: a delivery that fails
/// after it opened a popup or let the app take the focus must still give the
/// focus back. The body's error still propagates; the guard only adds its
/// report on success.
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
    let saved = Arc::new(FocusSnapshot::capture_on(&x));
    let dispatch = Dispatch::current();
    let target = DesktopWindow {
        pid: target_pid.unwrap_or_default(),
        ..dispatch.target()
    };
    let prior = saved.previous();
    let worker = Worker::begin(target, prior, Mode::Background, {
        let saved = saved.clone();
        move |release| {
            let x = X::open()?;
            let owner = || saved.current_focus_window(&x).and_then(|w| x.owner_pid(w));
            // A modal/Stop can arrive while the toolkit is still mapping
            // a new window. A terminating process cannot leave a passive
            // watch behind. Await the actual WM change before handing back.
            let prior_closed = saved
                .previous_focus_window()
                .is_some_and(|w| !x.window_viewable(w));
            let wait = handback_wait(release, prior_closed, x.core_focus().0 != saved.core_focus);
            desktop().confirm(Instant::now() + wait, || owner() != saved.previous_owner);
            let current = owner();
            if current != saved.previous_owner
                && (release != Release::LateReaction
                    || (current.is_some() && current == target_pid))
                && !saved.user_switched(&x, current, true)
            {
                let report = saved.restore_when(&x, target_pid, true, None, || true);
                if unrestored_reason(Some(&report)).is_some() {
                    anyhow::bail!("background target retained the focus");
                }
            }
            Ok(())
        }
    })?;
    worker.validate(|| {
        anyhow::ensure!(
            saved.current_focus_window(&x) == saved.previous_focus_window(),
            "focus changed before background input"
        );
        if let (Some(pid), Ok(id)) = (target_pid, Window::try_from(target.id)) {
            anyhow::ensure!(
                id == 0 || x.owner_pid(id).is_none_or(|owner| owner == pid),
                "background window changed owner"
            );
        }
        Ok(())
    })?;

    restore_after(
        Some(saved),
        || worker.run(body),
        |s| {
            s.restore_when(
                &x,
                target_pid,
                true,
                req.action.map(|a| a.deadline()),
                || true,
            )
        },
    )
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

/// Poll `ready` until it returns `true` or `wait` elapses according to `now`.
/// Between probes, `pause` sleeps until the earlier of `deadline` and
/// `now() + tick` (or wakes early on a desktop event).
fn wait_for_activity(
    wait: Duration,
    tick: Duration,
    mut now: impl FnMut() -> Instant,
    mut ready: impl FnMut() -> bool,
    mut pause: impl FnMut(Instant),
) -> bool {
    if ready() {
        return true;
    }
    if wait.is_zero() {
        return false;
    }
    let deadline = now() + wait;
    loop {
        let current = now();
        if current >= deadline {
            return false;
        }
        pause(deadline.min(current + tick));
        if ready() {
            return true;
        }
    }
}

/// Run `body`, then `restore` the snapshot on every exit path, and only then
/// propagate the body's error.
fn restore_after<S, T, R>(
    snapshot: Option<S>,
    body: impl FnOnce() -> Result<T>,
    restore: impl FnOnce(S) -> R,
) -> Result<(T, Option<R>)> {
    let outcome = body();
    let report = snapshot.map(restore);
    Ok((outcome?, report))
}

fn handback_wait(release: Release, prior_closed: bool, core_moved: bool) -> Duration {
    if prior_closed {
        Duration::ZERO
    } else if release == Release::Interrupted {
        MENU_GUARD
    } else if core_moved {
        RESTORE_LIMIT
    } else {
        Duration::ZERO
    }
}

#[cfg(test)]
mod own_dialog_tests {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};
    use x11rb::protocol::xproto::ChangeWindowAttributesAux;
    use x11rb::wrapper::ConnectionExt as _;

    struct Server(std::process::Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    fn set32(conn: &RustConnection, win: u32, name: &str, ty: AtomEnum, values: &[u32]) {
        let atom = crate::x11::get_atom(conn, name).unwrap();
        conn.change_property32(PropMode::REPLACE, win, atom, ty, values)
            .unwrap();
    }
    #[test]
    fn focus_restore_leaves_focus_on_a_dialog_the_app_opened() {
        let mut server = Server(
            Command::new("Xvfb")
                .args(["-displayfd", "1", "-nolisten", "tcp"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("install xvfb to run focus tests"),
        );
        let mut number = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        let name = format!(":{}", number.trim());
        let (conn, screen) = RustConnection::connect(Some(&name)).unwrap();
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
        let x = X::on(RustConnection::connect(Some(&name)).unwrap()).unwrap();
        assert!(x.own_dialog(4242, dialog));
        assert!(x.own_dialog(4242, typed));
        for win in [sibling, foreign, pidless] {
            assert!(!x.own_dialog(4242, win));
        }
        let saved = FocusSnapshot::capture_on(&x);
        // With no single target (parallel drag), preserve both a transient
        // and a typed dialog owned by the previously active app.
        for win in [dialog, typed] {
            set32(&conn, root, "_NET_ACTIVE_WINDOW", AtomEnum::WINDOW, &[win]);
            conn.set_input_focus(InputFocus::PARENT, win, 0u32)
                .unwrap()
                .check()
                .unwrap();
            let report = saved.restore_when(&x, None, true, None, || true);
            assert_eq!(report.modal_for, Some(main.into()));
            assert_eq!(x.core_focus().0, win);
        }
        // One fake WM for the whole test. Only one client may select
        // SubstructureRedirect on the root, and the server releases a closed
        // client's selection when it gets to that disconnect, not when the
        // client drops it, so a second WM connection can get BadAccess.
        let wm = std::sync::Arc::new(RustConnection::connect(Some(&name)).unwrap().0);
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
            saved.restore_when(&x, None, true, None, || true);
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
        assert_eq!(
            saved
                .restore_when(&x, None, true, None, || true)
                .closed_window,
            Some(main.into())
        );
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

    #[test]
    #[ignore = "maps a real popup on a private X11 desktop"]
    fn popup_observation_and_desktop_agree_when_only_the_child_names_its_owner() -> Result<()> {
        use x11rb::wrapper::ConnectionExt as _;
        let _lock = crate::test_env::x11_focus_lock().blocking_lock();
        events::start()?;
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
        let observed = super::super::popup_window_info(id).expect("mapped popup");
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
        assert!(super::super::popup_window_info(id).is_none());
        Ok(())
    }

    #[test]
    fn user_input_takes_precedence_over_compensation() {
        let ms = Duration::from_millis;
        assert!(user_activity_after_input(true, ms(80), Some(ms(1))));
        assert!(user_activity_after_input(false, ms(80), Some(ms(1))));
        assert!(!user_activity_after_input(false, ms(80), Some(ms(78))));
        assert!(!user_activity_after_input(true, ms(80), Some(ms(190))));
        assert!(user_activity_after_input(true, ms(80), None));
        let report = FocusGuardReport {
            changed: true,
            user_selection: true,
            ..Default::default()
        };
        assert_eq!(report.outcome(), Some("user_selection"));
        assert!(report.summary().contains("left in place"));
        assert_eq!(report.to_json()["focus_restored"], false);
    }

    #[test]
    fn report_json_and_summary_name_what_moved() {
        let report = FocusGuardReport {
            changed: true,
            restored: true,
            changes: vec!["focus 0x1->0x2".into()],
            grab_held_by: Some(42),
            elapsed_ms: 7,
            ..Default::default()
        };
        let json = report.to_json();
        assert_eq!(json["focus_changed"], true);
        assert_eq!(json["focus_restored"], true);
        assert_eq!(json["focus_outcome"], "restored");
        assert_eq!(json["grab_held_by"], 42);
        assert_eq!(json["focus_changes"][0], "focus 0x1->0x2");
        assert!(report.evidence_item().is_none());
        let summary = report.summary();
        assert!(summary.contains("restored"), "{summary}");
        assert!(summary.contains("pid 42"), "{summary}");
    }

    #[test]
    fn quiet_report_is_silent() {
        let report = FocusGuardReport::default();
        assert_eq!(report.summary(), "");
        let json = report.to_json();
        assert_eq!(json["focus_changed"], false);
        assert!(json.get("focus_outcome").is_none());
        assert!(json.get("grab_held_by").is_none());
        assert!(json.get("focus_changes").is_none());
    }

    #[test]
    fn same_app_dialog_is_reported_not_restored() {
        let report = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            same_app_window: Some(SameAppWindow {
                window: 2,
                title: "Brightness-Contrast".into(),
                focused: true,
            }),
            elapsed_ms: 3,
            ..Default::default()
        };
        let json = report.to_json();
        assert_eq!(json["focus_outcome"], "same_app_dialog");
        assert_eq!(json["app_window_opened"]["window_id"], 2);
        assert_eq!(json["app_window_opened"]["focused"], true);
        let evidence = report.evidence_item().expect("window_change evidence");
        assert_eq!(evidence["kind"], "window_change");
        assert!(evidence["detail"]
            .as_str()
            .unwrap()
            .contains("Brightness-Contrast"));
        let summary = report.summary();
        assert!(summary.contains("same_app_dialog"), "{summary}");
        assert!(summary.contains("Brightness-Contrast"), "{summary}");
        assert!(!summary.contains("restored"), "{summary}");
    }

    #[test]
    fn mapped_but_unfocused_own_window_is_mentioned_without_a_focus_outcome() {
        let report = FocusGuardReport {
            same_app_window: Some(SameAppWindow {
                window: 9,
                title: "Format Cells".into(),
                focused: false,
            }),
            ..FocusGuardReport::default()
        };
        assert!(report.outcome().is_none());
        assert!(report.summary().contains("Format Cells"));
        assert!(report.evidence_item().is_some());
    }

    #[test]
    fn a_closed_focus_holder_is_window_closed_evidence_not_a_failed_restore() {
        let report = FocusGuardReport {
            changed: true,
            restored: false,
            changes: vec!["focus 0x2->0x1".into()],
            closed_window: Some(2),
            same_app_window: Some(SameAppWindow {
                window: 1,
                title: "GNU Image Manipulation Program".into(),
                focused: true,
            }),
            ..FocusGuardReport::default()
        };
        assert_eq!(report.outcome(), Some("window_closed"));
        assert_eq!(report.to_json()["focus_outcome"], "window_closed");
        assert_eq!(report.to_json()["focus_window_closed"], 2);
        let evidence = report.evidence_item().unwrap();
        assert!(evidence["detail"].as_str().unwrap().contains("closed"));
        assert!(report.summary().contains("window_closed"));
        assert!(!report.summary().contains("not_restored"));
    }

    #[test]
    fn a_closed_prior_hands_back_without_a_wait() {
        assert_eq!(
            handback_wait(Release::Interrupted, true, true),
            Duration::ZERO
        );
        assert_eq!(
            handback_wait(Release::Interrupted, true, false),
            Duration::ZERO
        );
        assert_eq!(handback_wait(Release::Request, true, true), Duration::ZERO);
        assert_eq!(
            handback_wait(Release::Interrupted, false, false),
            MENU_GUARD
        );
        assert_eq!(handback_wait(Release::Request, false, true), RESTORE_LIMIT);
        assert_eq!(
            handback_wait(Release::LateReaction, false, true),
            RESTORE_LIMIT
        );
        assert_eq!(
            handback_wait(Release::Request, false, false),
            Duration::ZERO
        );
    }

    #[test]
    fn a_viewable_prior_keeps_the_wait_for_a_third_app_takeover() {
        assert_eq!(handback_wait(Release::Interrupted, false, true), MENU_GUARD);
        assert_eq!(
            guard_restore(false, false, Some(7), Some(7), Some(3), false),
            GuardRestore::Restore
        );
        assert_eq!(
            guard_restore(true, false, Some(7), Some(7), Some(3), false),
            GuardRestore::PriorClosed
        );
    }

    #[test]
    fn a_modal_over_the_prior_window_is_modal_dialog_not_a_failed_restore() {
        let report = FocusGuardReport {
            changed: true,
            restored: false,
            changes: vec!["active 0x1->0x2".into()],
            modal_for: Some(1),
            same_app_window: Some(SameAppWindow {
                window: 2,
                title: "Confirm".into(),
                focused: true,
            }),
            ..FocusGuardReport::default()
        };
        assert_eq!(report.outcome(), Some("modal_dialog"));
        let json = report.to_json();
        assert_eq!(json["focus_outcome"], "modal_dialog");
        assert_eq!(json["focus_modal_for"], 1);
        let evidence = report.evidence_item().unwrap();
        assert!(evidence["detail"].as_str().unwrap().contains("Confirm"));
        let summary = report.summary();
        assert!(summary.contains("modal_dialog"), "{summary}");
        assert!(!summary.contains("not_restored"), "{summary}");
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
    fn a_failed_delivery_still_restores_the_focus_and_returns_its_error() {
        let restored = std::cell::Cell::new(false);
        let result: Result<((), Option<()>)> = restore_after(
            Some("snapshot"),
            || anyhow::bail!("the combo box popup listed no options"),
            |_| restored.set(true),
        );
        assert!(restored.get(), "the focus was not restored after an error");
        assert_eq!(
            result.unwrap_err().to_string(),
            "the combo box popup listed no options"
        );
    }

    #[test]
    fn a_successful_delivery_restores_once_and_returns_the_report() {
        let restores = std::cell::Cell::new(0);
        let (value, report) = restore_after(
            Some("snapshot"),
            || Ok(7),
            |s| {
                restores.set(restores.get() + 1);
                s
            },
        )
        .unwrap();
        assert_eq!((value, report, restores.get()), (7, Some("snapshot"), 1));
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
                crate::interaction::operation_deadline(Duration::from_secs(3))
                    > Instant::now() + Duration::from_secs(2),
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
            assert_eq!(empty.restore_if_changed(None), FocusGuardReport::default());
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

    #[test]
    fn wait_for_activity_exits_early_and_respects_budget() {
        let ms = Duration::from_millis;
        let start = Instant::now();

        // Already ready: zero pauses, single probe.
        let clock = std::cell::Cell::new(start);
        let probes = std::cell::Cell::new(0usize);
        let pauses = std::cell::Cell::new(0usize);
        let seen = wait_for_activity(
            ms(1500),
            ms(25),
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                true
            },
            |until| {
                pauses.set(pauses.get() + 1);
                clock.set(until);
            },
        );
        assert!(seen);
        assert_eq!(
            (probes.get(), pauses.get(), clock.get() - start),
            (1, 0, Duration::ZERO)
        );

        // Zero budget and not ready: zero pauses, single probe.
        probes.set(0);
        pauses.set(0);
        let seen = wait_for_activity(
            Duration::ZERO,
            ms(25),
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                false
            },
            |_| pauses.set(pauses.get() + 1),
        );
        assert!(!seen);
        assert_eq!((probes.get(), pauses.get()), (1, 0));

        // Ready on the 3rd probe: stops after 2 ticks without burning the 1500ms cap.
        clock.set(start);
        probes.set(0);
        pauses.set(0);
        let seen = wait_for_activity(
            ms(1500),
            ms(25),
            || clock.get(),
            || {
                let n = probes.get() + 1;
                probes.set(n);
                n >= 3
            },
            |until| {
                pauses.set(pauses.get() + 1);
                clock.set(until);
            },
        );
        assert!(seen);
        assert_eq!(
            (probes.get(), pauses.get(), clock.get() - start),
            (3, 2, ms(50))
        );

        // Never ready with non-multiple budget: stops exactly at deadline without overshoot.
        clock.set(start);
        pauses.set(0);
        let seen = wait_for_activity(
            ms(60),
            ms(25),
            || clock.get(),
            || false,
            |until| {
                pauses.set(pauses.get() + 1);
                clock.set(until);
            },
        );
        assert!(!seen);
        assert_eq!((pauses.get(), clock.get() - start), (3, ms(60)));

        // Ready right after the final pause hits deadline: still observed.
        clock.set(start);
        let seen = wait_for_activity(
            ms(50),
            ms(25),
            || clock.get(),
            || clock.get() >= start + ms(50),
            |until| clock.set(until),
        );
        assert!(seen);
        assert_eq!(clock.get() - start, ms(50));
    }
}

#[cfg(test)]
mod grab_tests {
    use super::*;

    #[test]
    fn a_popup_grab_is_reported_instead_of_a_failed_restore() {
        let report = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            grab_held_by: Some(77),
            elapsed_ms: 40,
            ..Default::default()
        };
        assert_eq!(report.outcome(), Some("grab_held"));
        assert_eq!(report.to_json()["focus_outcome"], "grab_held");
        let summary = report.summary();
        assert!(summary.contains("focus_outcome=grab_held"), "{summary}");
        assert!(
            summary.contains("pid 77 holds a keyboard grab"),
            "{summary}"
        );
    }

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

    #[test]
    fn restore_and_settle_budgets_bound_the_guard_under_1500ms() {
        assert!(MAPPING_GUARD + RESTORE_LIMIT <= Duration::from_millis(1500));
    }
}
