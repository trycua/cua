// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! X11 foreground steps (`delivery_mode:"foreground"`) that
//! [`crate::interaction::ForegroundGuard`] runs.
//!
//! A foreground action behaves like a user at the keyboard: activate + raise the
//! target toplevel, wait until the window manager confirms that it is the
//! active window AND that the core X input focus sits inside it, then inject
//! real input (XTest) and report where focus ended up. The transaction then
//! gives the active window back to the one that had it, as on macOS, Windows
//! and Wayland, unless the input opened a menu: restoring would close it, so
//! the target keeps the focus and the report says why
//! ([`crate::interaction::foreground_policy`]).
//!
//! Everything here is bounded: the activation/confirmation phase and the
//! post-check run on watchdog threads with hard deadlines, so a wedged X
//! server, a client holding a server grab, or a window that never takes focus
//! yields a structured `foreground_timeout` / `foreground_unavailable` error
//! instead of a hung tool call. Only x11rb (a pure-Rust, thread-safe client)
//! is used: protocol errors come back as `Result`s rather than going through
//! Xlib's process-wide error handler.

use super::focus_guard::X as X11;
use super::Request;
use crate::x11_focus_ready::{
    ensure_keyboard_ready, format_readiness_error, is_already_active_for_persistent,
    window_has_focused_state, wm_advertises_focused_state, FocusCheck, PingOutcome, ReadinessError,
    ReadinessHost,
};
use anyhow::{anyhow, Result};
use cua_driver_core::desktop_state::{desktop, DesktopMode, Dispatch, Worker};
use cua_driver_core::window_observation::window_change_timeout;
use std::os::fd::AsRawFd;
use std::sync::mpsc;
use std::time::{Duration, Instant};
use x11rb::connection::Connection as _;
#[cfg(test)]
use x11rb::protocol::xproto::PropMode;
use x11rb::protocol::xproto::{
    AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask, GrabMode,
    GrabStatus, InputFocus, MapState, Window, WindowClass, CLIENT_MESSAGE_EVENT,
};
#[cfg(test)]
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
#[cfg(test)]
use x11rb::COPY_DEPTH_FROM_PARENT;

/// Error-code prefixes carried in the `anyhow` message (`<code>: <detail>`)
/// so tool handlers can attach a structured `code` without a bespoke error type.
pub const CODE_UNAVAILABLE: &str = "foreground_unavailable";
pub const CODE_TIMEOUT: &str = "foreground_timeout";

/// Where the input focus was after the body ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusAfter {
    /// Inside the target toplevel.
    Target,
    /// Inside another toplevel owned by the same process (a dialog opened or
    /// closed, a new document window, ...).
    SamePid,
    /// Somewhere else entirely.
    Elsewhere,
    /// Could not be determined before the post-check deadline.
    Unknown,
}

impl FocusAfter {
    /// Judge from where the focused window sits: inside the target, inside
    /// another window of the target process, or owned by the target's pid.
    /// The pid was read before the body, so a body that closed the target
    /// (Escape on a dialog, alt+F4, a popup item click) still compares.
    /// Unknown owners are elsewhere.
    pub fn of(
        in_target: bool,
        in_target_process_window: bool,
        target_pid: Option<u32>,
        focused_pid: Option<u32>,
    ) -> Self {
        match (target_pid, focused_pid) {
            _ if in_target => Self::Target,
            _ if in_target_process_window => Self::SamePid,
            (Some(target), Some(focused)) if target == focused => Self::SamePid,
            _ => Self::Elsewhere,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::SamePid => "same_pid",
            Self::Elsewhere => "elsewhere",
            Self::Unknown => "unknown",
        }
    }
}

/// Tunables for one foreground transaction.
#[derive(Clone, Copy, Debug)]
pub struct ForegroundOptions {
    /// How long to wait for the WM to confirm activation + input focus.
    pub settle: Duration,
    /// Whether the body injects keyboard input. Keyboard delivery is routed by
    /// the X input focus, so the post-check is reported for it.
    pub keyboard: bool,
    /// The process the caller resolved the target window to. The post-check
    /// otherwise reads `_NET_WM_PID` off the window itself, which an
    /// override-redirect popup (a LibreOffice VCL menu) never carries — and
    /// which is gone by the post-check when the click closed it.
    pub target_pid: Option<u32>,
}

impl ForegroundOptions {
    /// Pointer actions land by stacking; a short confirmation suffices.
    pub fn pointer() -> Self {
        Self {
            settle: Duration::from_millis(800),
            keyboard: false,
            target_pid: None,
        }
    }

    /// Keyboard actions need the input focus, which GTK/VCL toplevels accept a
    /// beat after being raised; give them a real budget.
    pub fn keyboard() -> Self {
        Self {
            settle: Duration::from_millis(1500),
            keyboard: true,
            target_pid: None,
        }
    }
}

/// What the transaction observed; surfaced in tool structured content.
#[derive(Clone, Debug)]
pub struct ForegroundReport {
    /// The target was already active and focused; no activation was sent.
    pub already_active: bool,
    /// Focus location after the body.
    pub focus_after: FocusAfter,
    /// Toplevels of the target's process (managed windows and popup menus)
    /// that appeared or vanished between the activation and the post-check:
    /// a menu opened, a dialog mapped or closed. `None` when nothing changed
    /// or the observation was unavailable.
    pub window_change: Option<String>,
    /// A window in `window_change` is positively attributed to the target
    /// process: its pid was known and the window resolved to it. The window
    /// set also lists override-redirect popups that name no pid (a VCL menu,
    /// but equally another client's popup) and, when the target pid is
    /// unknown, every on-screen window; a change among those alone is not
    /// the target's own.
    pub window_change_owned: bool,
    /// The input opened a menu, so the target was left focused rather than
    /// restored: the pid whose new popup it is.
    pub menu_open: Option<u32>,
    /// A keyboard action found the keyboard actively grabbed, just before
    /// sending, by a client it could not prove to be the target, and sent
    /// its keys anyway (see
    /// `grab_verdict`): delivery to the target is unproven. Always
    /// `false` for a pointer action.
    pub keyboard_grabbed: bool,
}

impl ForegroundReport {
    /// Focus is proven to have stayed inside the target process after the
    /// body ran (the target toplevel itself, or a dialog/popup it owns).
    pub fn focus_kept(&self) -> bool {
        matches!(self.focus_after, FocusAfter::Target | FocusAfter::SamePid)
    }

    /// The window change confirms the action wherever the focus ended up
    /// when the changed window is the target process's own (a dialog closed
    /// by its own OK button takes the focus with it); a change among
    /// unattributed windows only counts while the focus stayed in the
    /// target process. No change confirms keys sent while a keyboard grab
    /// of unknown owner routed them: the target's windows may change on
    /// their own while the keys went to the grab's owner.
    pub fn window_change_confirms(&self) -> bool {
        !self.keyboard_grabbed
            && self.window_change.is_some()
            && (self.window_change_owned || self.focus_kept())
    }
}

/// One on-screen toplevel of a window set read for a before/after diff.
#[derive(Clone, Debug)]
struct WindowEntry {
    window: u64,
    description: String,
    /// Positively attributed to the target pid (see
    /// [`ForegroundReport::window_change_owned`]).
    owned: bool,
}

/// What changed between two window sets.
#[derive(Clone, Debug, PartialEq, Eq)]
struct WindowChange {
    summary: String,
    owned: bool,
}

/// The on-screen toplevels of `pid` (managed windows plus override-redirect
/// popups) for a before/after diff. Managed windows are listed by resolved
/// owner, so they are `owned` whenever `pid` is known; a popup is `owned`
/// only when it carries `pid` itself.
fn pid_window_set(x: &X11, pid: Option<u32>) -> Vec<WindowEntry> {
    let mut set: Vec<WindowEntry> = crate::x11::list_windows_on(&x.conn, x.root, pid)
        .unwrap_or_default()
        .into_iter()
        .filter(|w| w.is_on_screen)
        .map(|w| {
            let title = if w.title.is_empty() {
                String::new()
            } else {
                format!(" \"{}\"", w.title)
            };
            WindowEntry {
                window: w.xid,
                description: format!("window {}{title}", w.xid),
                owned: pid.is_some(),
            }
        })
        .collect();
    set.extend(
        x.popup_windows()
            .into_iter()
            .filter(|p| !crate::overlay::is_x11_overlay_window(p.window as Window))
            .filter(|p| pid.is_none() || p.pid.is_none() || p.pid == pid)
            .map(|p| WindowEntry {
                window: p.window,
                description: p.describe(),
                owned: pid.is_some() && p.pid == pid,
            }),
    );
    set
}

/// Describe what changed between two window sets, or `None` when nothing did.
fn describe_window_change(before: &[WindowEntry], after: &[WindowEntry]) -> Option<WindowChange> {
    let absent_from =
        |set: &[WindowEntry], entry: &WindowEntry| !set.iter().any(|e| e.window == entry.window);
    let appeared: Vec<&WindowEntry> = after.iter().filter(|e| absent_from(before, e)).collect();
    let vanished: Vec<&WindowEntry> = before.iter().filter(|e| absent_from(after, e)).collect();
    if appeared.is_empty() && vanished.is_empty() {
        return None;
    }
    let join = |entries: &[&WindowEntry]| {
        entries
            .iter()
            .map(|e| e.description.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut parts = Vec::new();
    if !appeared.is_empty() {
        parts.push(format!("appeared: {}", join(&appeared)));
    }
    if !vanished.is_empty() {
        parts.push(format!("closed: {}", join(&vanished)));
    }
    Some(WindowChange {
        summary: parts.join("; "),
        owned: appeared.iter().chain(&vanished).any(|e| e.owned),
    })
}

/// How long the post-check retries a core focus that says nothing about
/// where input went: `None` / `PointerRoot`, or a window of the window
/// manager's own X client. A popup destroyed by the click leaves the focus
/// unset for a beat before the toolkit re-focuses its toplevel, and mutter
/// parks the focus on its `no_focus_window` while it picks the next window
/// after a dialog closes (measured on GNOME 42: from ~500 ms after the close
/// for ~200 ms).
const FOCUS_RETRY: Duration = Duration::from_millis(500);

/// Compare real windows after a native queue barrier. Operators can still
/// select a longer event wait. A zero observation window cannot give credit.
fn wait_for_window_change(
    mut windows: impl FnMut() -> Vec<WindowEntry>,
    before: &[WindowEntry],
    wait: Option<(&X11, Window, Instant)>,
) -> (Vec<WindowEntry>, Option<WindowChange>) {
    let Some((x, target, deadline)) = wait else {
        return (windows(), None);
    };
    let mut result = (Vec::new(), None);
    let mut changed = || {
        result.0 = windows();
        result.1 = describe_window_change(before, &result.0);
        result.1.is_some()
    };
    if DesktopMode::foreground() {
        read_on_change(&x.conn, x.root, target, deadline, || {
            changed().then_some(())
        });
    } else {
        desktop().confirm(deadline, changed);
    }
    result
}

/// Extract the structured code prefix from a foreground error message.
pub fn error_code(error: &anyhow::Error) -> Option<&'static str> {
    let text = error.to_string();
    if text.starts_with(CODE_TIMEOUT) {
        Some(CODE_TIMEOUT)
    } else if text.starts_with(CODE_UNAVAILABLE) {
        Some(CODE_UNAVAILABLE)
    } else {
        None
    }
}

/// Tool calls already have a bounded blocking worker. Never detach an
/// activation from it: the focus guard must outlive the last native send.
/// Standalone callers without such a worker still need a socket deadline.
fn run_with_deadline<T: Send + 'static>(
    req: Request<'_>,
    deadline: Instant,
    f: impl FnOnce(Request<'_>) -> T + Send + 'static,
) -> Option<T> {
    if req.action.is_some() {
        return Some(f(req));
    }
    let (tx, rx) = mpsc::channel();
    let dispatch = Dispatch::current();
    std::thread::Builder::new()
        .name("cua-x11-foreground".into())
        .spawn(move || {
            let _ = tx.send(dispatch.run(|| f(Request::default())));
        })
        .ok()?;
    rx.recv_timeout(deadline.saturating_duration_since(Instant::now()))
        .ok()
}

/// Whether two X resource ids were allocated by the same client: the server
/// hands each client a base and lets it fill in the bits under
/// `resource_id_mask`.
pub(super) fn same_x11_client(a: Window, b: Window, resource_id_mask: u32) -> bool {
    a & !resource_id_mask == b & !resource_id_mask
}

impl X11 {
    /// The focus sits on a window the window manager created for itself
    /// (mutter's `no_focus_window` between two focused clients): a parking
    /// spot, not a destination.
    fn held_by_window_manager(&self, focused: Window) -> bool {
        self.atom_if_exists(b"_NET_SUPPORTING_WM_CHECK")
            .and_then(|atom| self.first(self.root, atom, AtomEnum::WINDOW))
            .is_some_and(|check| {
                same_x11_client(focused, check, self.conn.setup().resource_id_mask)
            })
    }

    fn request_activation(
        &self,
        req: Request<'_>,
        target: Window,
        prior: Window,
        deadline: Instant,
    ) -> Result<()> {
        let event = self.activation_event(target, prior);
        anyhow::ensure!(
            Instant::now() < deadline,
            "{CODE_TIMEOUT}: activation deadline passed"
        );
        debug_assert_eq!(event.response_type, CLIENT_MESSAGE_EVENT);
        req.activate(|| {
            self.conn.send_event(
                false,
                self.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                event,
            )
        })??;
        // Set the core focus explicitly as well (what `xdotool windowactivate`
        // does): WMs with focus-stealing prevention honour `_NET_ACTIVE_WINDOW`
        // as raise-only. BadMatch on a not-yet-viewable window is expected and
        // ignored; the confirmation loop decides.
        if let Ok(cookie) = req.activate(|| {
            self.conn
                .set_input_focus(InputFocus::PARENT, target, x11rb::CURRENT_TIME)
        })? {
            let _ = cookie.check();
        }
        self.conn.flush()?;
        Ok(())
    }

    fn focused(&self) -> Option<Window> {
        let focus = self.core_focus().0;
        (focus > 1).then_some(focus)
    }

    /// Whether `focused` is `target` or one of its descendants.
    fn is_within(&self, focused: Window, target: Window) -> bool {
        self.ancestors(focused).any(|w| w == target)
    }

    /// Walk up from `window` to the first ancestor carrying `_NET_WM_PID`.
    pub(super) fn owning_pid(&self, window: Window) -> Option<u32> {
        self.ancestors(window)
            .find_map(|window| self.window_pid(window))
    }

    /// `window` and its ancestors below the root (bounded).
    fn ancestors(&self, window: Window) -> impl Iterator<Item = Window> + '_ {
        let mut current = window;
        // Fetch a parent only after the caller has ruled out the current window.
        std::iter::once(window)
            .chain(std::iter::from_fn(move || {
                let next = self.parent(current)?;
                if next == current {
                    return None;
                }
                current = next;
                Some(current)
            }))
            .take(64)
    }

    /// First `WM_CLASS` class (else instance) name on `window` or one of its
    /// ancestors.
    fn wm_class(&self, window: Window) -> Option<String> {
        self.ancestors(window).find_map(|window| {
            let (instance, class) = crate::x11::get_window_class(&self.conn, window)?;
            Some(if class.is_empty() { instance } else { class })
        })
    }

    /// Who holds the X input focus, for a refusal that has to explain why the
    /// target could not take it.
    fn focus_holder(&self) -> String {
        let focus = self
            .conn
            .get_input_focus()
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .map(|reply| reply.focus);
        let Some(focus) = focus else {
            return "unknown".into();
        };
        let pid = (focus > 1).then(|| self.owning_pid(focus)).flatten();
        let comm = pid.and_then(|pid| {
            std::fs::read_to_string(format!("/proc/{pid}/comm"))
                .ok()
                .map(|comm| comm.trim().to_owned())
        });
        let class = (focus > 1).then(|| self.wm_class(focus)).flatten();
        describe_focus_holder(focus, class.as_deref(), pid, comm.as_deref())
    }

    fn focus_is_within(&self, target: Window) -> bool {
        match self.focused() {
            Some(f) => self.is_within(f, target),
            None => false,
        }
    }

    /// Whether another client holds an active keyboard grab (core or XI2).
    ///
    /// Probes with `GrabKeyboard` on a window of our own that is never
    /// mapped. The server answers `AlreadyGrabbed` for another client's grab
    /// before it checks viewability, and `GrabNotViewable` otherwise, so the
    /// probe never takes a grab: the focused window sees no
    /// `NotifyGrab`/`NotifyUngrab` focus events and an open menu is left
    /// alone. A server that grants the grab anyway gets it released at once.
    fn keyboard_grabbed(&self) -> Result<bool> {
        let probe = self.conn.generate_id()?;
        self.conn
            .create_window(
                0,
                probe,
                self.root,
                -1,
                -1,
                1,
                1,
                0,
                WindowClass::INPUT_ONLY,
                0,
                &CreateWindowAux::new(),
            )?
            .check()?;
        let status = self
            .conn
            .grab_keyboard(
                false,
                probe,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .map_err(anyhow::Error::from)
            .and_then(|cookie| Ok(cookie.reply()?.status));
        if matches!(status, Ok(GrabStatus::SUCCESS)) {
            let _ = self.conn.ungrab_keyboard(x11rb::CURRENT_TIME);
        }
        let _ = self.conn.destroy_window(probe);
        let _ = self.conn.flush();
        Ok(keyboard_grab_held(status?))
    }

    /// Every mapped popup that could hold a grab (a menu, combo list or
    /// popover; not a tooltip, notification, drag icon or the driver's own
    /// cursor overlay), top to bottom, each compared with `target`. None of
    /// them is known to hold the grab: X does not say who does.
    fn grabbing_popups(&self, target: Window, target_pid: Option<u32>) -> Vec<GrabPopup> {
        let Some(tree) = self
            .conn
            .query_tree(self.root)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
        else {
            return Vec::new();
        };
        let window_type = self.atom_if_exists(b"_NET_WM_WINDOW_TYPE");
        let passive: Vec<u32> = [
            &b"_NET_WM_WINDOW_TYPE_TOOLTIP"[..],
            b"_NET_WM_WINDOW_TYPE_NOTIFICATION",
            b"_NET_WM_WINDOW_TYPE_DND",
        ]
        .into_iter()
        .filter_map(|name| self.atom_if_exists(name))
        .collect();
        // Children come bottom to top.
        tree.children
            .iter()
            .rev()
            .filter_map(|&window| {
                let attrs = self.conn.get_window_attributes(window).ok()?.reply().ok()?;
                if !attrs.override_redirect
                    || attrs.map_state != MapState::VIEWABLE
                    || crate::overlay::is_x11_overlay_window(window)
                {
                    return None;
                }
                let geometry = self.conn.get_geometry(window).ok()?.reply().ok()?;
                if geometry.width <= 1 || geometry.height <= 1 {
                    return None;
                }
                let is_passive = window_type.is_some_and(|atom| {
                    self.conn
                        .get_property(false, window, atom, AtomEnum::ATOM, 0, 16)
                        .ok()
                        .and_then(|cookie| cookie.reply().ok())
                        .and_then(|reply| {
                            reply
                                .value32()
                                .map(|mut types| types.any(|t| passive.contains(&t)))
                        })
                        .unwrap_or(false)
                });
                if is_passive {
                    return None;
                }
                Some(GrabPopup {
                    window,
                    same_client: same_x11_client(
                        window,
                        target,
                        self.conn.setup().resource_id_mask,
                    ),
                    pid: self.window_pid(window),
                    target_pid,
                })
            })
            .collect()
    }

    fn atom_if_exists(&self, name: &[u8]) -> Option<u32> {
        self.conn
            .intern_atom(true, name)
            .ok()?
            .reply()
            .ok()
            .map(|reply| reply.atom)
            .filter(|atom| *atom != 0)
    }

    /// Resolve `(_NET_WM_STATE, _NET_WM_STATE_FOCUSED)` when the window manager
    /// advertises `_NET_WM_STATE_FOCUSED` in `_NET_SUPPORTED` on the root window.
    fn focused_state_atoms(&self) -> Option<(u32, u32)> {
        let names: [&[u8]; 3] = [
            b"_NET_SUPPORTED",
            b"_NET_WM_STATE",
            b"_NET_WM_STATE_FOCUSED",
        ];
        let queries = names.map(|name| self.conn.intern_atom(true, name));
        let [supported, wm_state, focused] = queries.map(|cookie| {
            cookie
                .ok()?
                .reply()
                .ok()
                .map(|reply| reply.atom)
                .filter(|atom| *atom != 0)
        });
        let (supported, wm_state, focused) = (supported?, wm_state?, focused?);
        let reply = self
            .conn
            .get_property(false, self.root, supported, AtomEnum::ATOM, 0, 1024)
            .ok()?
            .reply()
            .ok()?;
        let advertised: Vec<u32> = reply.value32()?.collect();
        wm_advertises_focused_state(&advertised, focused).then_some((wm_state, focused))
    }

    fn has_wm_state(&self, window: Window, wm_state: u32, flag: u32) -> bool {
        self.conn
            .get_property(false, window, wm_state, AtomEnum::ATOM, 0, 64)
            .ok()
            .and_then(|cookie| cookie.reply().ok())
            .and_then(|reply| reply.value32().map(|values| values.collect::<Vec<u32>>()))
            .is_some_and(|states| window_has_focused_state(&states, flag))
    }

    /// Wait up to `budget` for the WM to publish `_NET_WM_STATE_FOCUSED` on
    /// `target` when `_NET_SUPPORTED` advertises it. Stops early if focus is no
    /// longer held inside `target` or the connection errors/closes.
    fn wait_for_focused_state(&self, target: Window, require_active: bool, budget: Duration) {
        let Some((wm_state, focused_atom)) = self.focused_state_atoms() else {
            return;
        };
        if self.has_wm_state(target, wm_state, focused_atom) {
            return;
        }
        read_on_change(
            &self.conn,
            self.root,
            target,
            Instant::now() + budget,
            || {
                (self.has_wm_state(target, wm_state, focused_atom)
                    || !matches!(
                        check_focus(self, target, require_active),
                        FocusCheck::Held(_)
                    ))
                .then_some(())
            },
        );
    }

    /// Direct input has no background event feed. Subscribe on this
    /// activation's own socket before reading, so a fast switch cannot get lost.
    fn wait_focus<T>(
        &self,
        target: Window,
        until: Instant,
        mut read: impl FnMut() -> Option<T>,
    ) -> Option<T> {
        if DesktopMode::foreground() {
            read_on_change(&self.conn, self.root, target, until, read)
        } else {
            desktop().until(until, |_| read())
        }
    }
}

/// Subscribe on an operation-owned connection before the first native read.
pub(super) fn read_on_change<T>(
    conn: &RustConnection,
    root: Window,
    target: Window,
    until: Instant,
    mut read: impl FnMut() -> Option<T>,
) -> Option<T> {
    let select = |window, mask| {
        conn.change_window_attributes(window, &ChangeWindowAttributesAux::new().event_mask(mask))
    };
    let _ = select(
        root,
        EventMask::PROPERTY_CHANGE | EventMask::SUBSTRUCTURE_NOTIFY,
    );
    if target != root {
        let _ = select(target, EventMask::FOCUS_CHANGE | EventMask::PROPERTY_CHANGE);
    }
    let result = loop {
        let expired = Instant::now() >= until;
        if let Some(value) = read() {
            break Some(value);
        }
        if expired {
            break None;
        }
        match conn.poll_for_event() {
            Ok(Some(_)) => continue,
            Err(_) => break None,
            Ok(None) => {}
        }
        let mut socket = libc::pollfd {
            fd: conn.stream().as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        // Some changes, such as focus moving into a descendant, have
        // no root event. Bound the wait for the next native read.
        let wait = until
            .saturating_duration_since(Instant::now())
            .min(Duration::from_millis(50));
        // SAFETY: socket is initialized and the connection outlives poll.
        let ready = unsafe { libc::poll(&mut socket, 1, wait.as_millis() as i32 + 1) };
        if ready < 0 && std::io::Error::last_os_error().kind() != std::io::ErrorKind::Interrupted
            || ready > 0 && socket.revents & libc::POLLIN == 0
        {
            break None;
        }
    };
    let _ = select(root, EventMask::NO_EVENT);
    if target != root {
        let _ = select(target, EventMask::NO_EVENT);
    }
    let _ = conn.flush();
    result
}

/// A `GrabKeyboard` status that means another client's grab decides where
/// keys go: `AlreadyGrabbed`, or `GrabFrozen` (another client's grab froze
/// the keyboard). `GrabNotViewable` is the answer of a free keyboard to the
/// probe's unmapped window.
fn keyboard_grab_held(status: GrabStatus) -> bool {
    matches!(status, GrabStatus::ALREADY_GRABBED | GrabStatus::FROZEN)
}

/// A mapped popup that could hold a grab, as [`X11::grabbing_popups`] read it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct GrabPopup {
    window: Window,
    /// Created by the same X client as the target toplevel.
    same_client: bool,
    /// The popup's `_NET_WM_PID`, if it names one.
    pid: Option<u32>,
    target_pid: Option<u32>,
}

impl GrabPopup {
    /// The popup is the target's own: same X client, or the same process.
    fn owned(&self) -> bool {
        self.same_client || (self.pid.is_some() && self.pid == self.target_pid)
    }

    fn describe(&self) -> String {
        match self.pid {
            Some(pid) => format!("popup window 0x{:x} of pid {pid}", self.window),
            None => format!("popup window 0x{:x} of another X client", self.window),
        }
    }
}

/// What a keyboard action does about the grab state read once the target
/// was confirmed active and focused. An active grab routes keys to its
/// owner, not to the focused window, so the confirmation alone proves
/// nothing, and X names no grab owner: popups are only candidates, and
/// stacking order proves nothing either. So:
/// - any popup of another client is mapped: refused, since it may hold the
///   grab (an open menu of another application);
/// - otherwise, when the target has a popup of its own mapped (its open
///   menu) or was already active and focused (it may hold the grab itself),
///   the keys go through flagged `keyboard_grabbed`: delivery is unproven;
/// - otherwise, a target that had to be activated is refused: the grab
///   cannot be its own menu's.
///
/// `Ok(true)` lets the keys through flagged, `Ok(false)` means no grab, and
/// `Err` is the refusal's reason; no input is sent then.
fn grab_verdict(
    held: bool,
    popups: &[GrabPopup],
    already_active: bool,
) -> std::result::Result<bool, String> {
    if !held {
        return Ok(false);
    }
    if let Some(foreign) = popups.iter().find(|popup| !popup.owned()) {
        return Err(format!(
            "an X client holds an active keyboard grab while another client's popup is \
             open ({}, likely a menu), so keys may go to it rather than the target. Close \
             that popup (press Escape on it or click elsewhere) and retry",
            foreign.describe()
        ));
    }
    if already_active || !popups.is_empty() {
        return Ok(true);
    }
    Err(
        "another X client holds an active keyboard grab, so keys would go to it \
         rather than the target. Release that grab (close its menu or dialog) and retry"
            .to_owned(),
    )
}

fn check_focus(x: &X11, target: Window, require_active: bool) -> FocusCheck {
    let active = x.active_window();
    let focused = x.focused();
    let active_ok = !require_active || active == Some(target);
    if active_ok {
        if let Some(window) = focused.filter(|&window| x.is_within(window, target)) {
            return FocusCheck::Held(window);
        }
    }
    if focused.is_none_or(|window| x.held_by_window_manager(window))
        && (!require_active || active.is_none() || active == Some(target))
    {
        return FocusCheck::Parked;
    }
    FocusCheck::Lost
}

fn ping_target(x: &X11, target: Window, focused: Window, timeout: Duration) -> super::ClientSync {
    if focused != target {
        let descendant = super::ping_client(&x.conn, Some(focused), timeout);
        if descendant != super::ClientSync::Unsupported {
            return descendant;
        }
    }
    super::ping_client(&x.conn, Some(target), timeout)
}

struct X11ReadinessHost<'a> {
    x: &'a X11,
    target: Window,
    require_active: bool,
    deadline: Instant,
    pinged: bool,
}

impl<'a> X11ReadinessHost<'a> {
    fn new(x: &'a X11, target: Window, require_active: bool, deadline: Instant) -> Self {
        Self {
            x,
            target,
            require_active,
            deadline,
            pinged: false,
        }
    }
}

impl Drop for X11ReadinessHost<'_> {
    fn drop(&mut self) {
        if self.pinged {
            let root = self.x.conn.setup().roots[0].root;
            let _ = self.x.conn.change_window_attributes(
                root,
                &ChangeWindowAttributesAux::new().event_mask(EventMask::NO_EVENT),
            );
            let _ = self.x.conn.flush();
        }
    }
}

impl ReadinessHost for X11ReadinessHost<'_> {
    fn remaining(&mut self) -> Duration {
        self.deadline.saturating_duration_since(Instant::now())
    }

    fn wait_focused_state(&mut self, budget: Duration) {
        if self.require_active {
            self.x
                .wait_for_focused_state(self.target, self.require_active, budget);
        }
    }

    fn check_focus(&mut self) -> FocusCheck {
        check_focus(self.x, self.target, self.require_active)
    }

    fn ping(&mut self, focused: u32, budget: Duration) -> (PingOutcome, Duration) {
        self.pinged = true;
        let started = Instant::now();
        let outcome = match ping_target(self.x, self.target, focused, budget) {
            super::ClientSync::Confirmed => PingOutcome::Confirmed,
            super::ClientSync::Unsupported => PingOutcome::Unsupported,
            super::ClientSync::Unanswered => PingOutcome::Unanswered,
        };
        (outcome, started.elapsed())
    }

    fn sleep(&mut self, duration: Duration) {
        std::thread::sleep(duration);
    }

    fn wait_for_focus_return(&mut self, budget: Duration) -> bool {
        let until = self.deadline.min(Instant::now() + budget);
        matches!(
            self.x.wait_focus(self.target, until, || {
                match check_focus(self.x, self.target, self.require_active) {
                    FocusCheck::Parked => None,
                    other => Some(other),
                }
            }),
            Some(FocusCheck::Held(_))
        )
    }
}

fn await_keyboard_readiness(
    x: &X11,
    target: Window,
    require_active: bool,
    already_active: bool,
    deadline: Instant,
    mention_no_input: bool,
) -> Option<String> {
    let mut host = X11ReadinessHost::new(x, target, require_active, deadline);
    let error = ensure_keyboard_ready(&mut host, already_active).err()?;
    drop(host);
    let holder = (error == ReadinessError::FocusLost).then(|| x.focus_holder());
    Some(format_readiness_error(
        CODE_UNAVAILABLE,
        u64::from(target),
        error,
        holder.as_deref(),
        mention_no_input,
    ))
}

struct ConfirmOutcome {
    confirmed: bool,
    already_active: bool,
    elapsed: Duration,
    active_after: Window,
    focus_within: bool,
    /// Set when the activation was not confirmed: see [`X11::focus_holder`].
    focus_holder: Option<String>,
    /// For a keyboard action, structured refusal when the client did not
    /// confirm it processed the focus change or lost focus while settling.
    readiness_error: Option<String>,
    /// For a keyboard action, what [`grab_verdict`] made of the grab state
    /// once confirmed.
    keyboard_grab: std::result::Result<bool, String>,
}

fn confirmed(target: Window, active: Option<Window>, focus_within: bool) -> bool {
    focus_within && active == Some(target)
}

fn confirm_phase(
    req: Request<'_>,
    x: &X11,
    target: Window,
    deadline: Instant,
    keyboard: bool,
    target_pid: Option<u32>,
    may_activate: bool,
) -> Result<ConfirmOutcome> {
    let start = Instant::now();
    let prior = x.active_window().unwrap_or(0);
    let ready = |already_active: bool| -> Option<String> {
        if !keyboard {
            return None;
        }
        await_keyboard_readiness(x, target, true, already_active, deadline, true)
    };
    let grab = |already_active: bool| -> Result<_> {
        if !keyboard {
            return Ok(Ok(false));
        }
        let held = x.keyboard_grabbed()?;
        let popups = if held {
            x.grabbing_popups(target, target_pid.or_else(|| x.owning_pid(target)))
        } else {
            Vec::new()
        };
        Ok(grab_verdict(held, &popups, already_active))
    };
    // Already active and focused: leave the window (and any open menu / grab)
    // untouched — re-activating is what popped GTK menus back down.
    if confirmed(target, Some(prior), x.focus_is_within(target)) {
        let readiness_error = ready(true);
        let keyboard_grab = if readiness_error.is_none() {
            grab(true)?
        } else {
            Ok(false)
        };
        return Ok(ConfirmOutcome {
            confirmed: true,
            already_active: true,
            elapsed: start.elapsed(),
            active_after: target,
            focus_within: true,
            focus_holder: None,
            readiness_error,
            keyboard_grab,
        });
    }
    anyhow::ensure!(
        may_activate,
        "{CODE_UNAVAILABLE}: focus left the guarded window"
    );
    let retry_at = start + deadline.saturating_duration_since(start).mul_f32(0.4);
    x.request_activation(req, target, prior, deadline)?;
    let held = || confirmed(target, x.active_window(), x.focus_is_within(target));
    let mut got_focus = x
        .wait_focus(target, retry_at, || held().then_some(()))
        .is_some();
    if !got_focus && Instant::now() < deadline {
        x.request_activation(req, target, x.active_window().unwrap_or(0), deadline)?;
        got_focus = x
            .wait_focus(target, deadline, || held().then_some(()))
            .is_some();
    }
    let readiness_error = if got_focus { ready(false) } else { None };
    let keyboard_grab = if got_focus && readiness_error.is_none() {
        grab(false)?
    } else {
        Ok(false)
    };
    Ok(ConfirmOutcome {
        confirmed: got_focus,
        already_active: false,
        elapsed: start.elapsed(),
        active_after: x.active_window().unwrap_or(0),
        focus_within: x.focus_is_within(target),
        focus_holder: (!got_focus).then(|| x.focus_holder()),
        readiness_error,
        keyboard_grab,
    })
}

/// Wait for a notification that names a window that is not a parking spot
/// (`read_focus` already drops `None` / `PointerRoot`; `parked` marks the
/// window manager's own windows) or `deadline` passes.
fn await_focus_destination(
    wait: impl FnOnce(&mut dyn FnMut() -> Option<Window>) -> Option<Window>,
    mut read_focus: impl FnMut() -> Option<Window>,
    parked: impl Fn(Window) -> bool,
) -> Option<Window> {
    wait(&mut || read_focus().filter(|f| !parked(*f)))
}

/// Where the focus sits after the body. `pid_windows` is the target
/// process's window set read after the body (managed windows and popups):
/// focus inside any of them is `SamePid` even when neither the target nor
/// the focused window carries `_NET_WM_PID` (a VCL popup menu closed by the
/// click, the popup that the click opened). A focus that is unset or parked
/// on the window manager's own window for the whole `FOCUS_RETRY` is
/// `Unknown`: it names no client the input could have reached.
fn post_check(
    x: &X11,
    target: Window,
    target_pid: Option<u32>,
    pid_windows: &[WindowEntry],
    deadline: Instant,
) -> FocusAfter {
    let Some(focused) = await_focus_destination(
        |read| x.wait_focus(target, deadline, read),
        || x.focused(),
        |focused| x.held_by_window_manager(focused),
    ) else {
        return FocusAfter::Unknown;
    };
    FocusAfter::of(
        x.is_within(focused, target),
        pid_windows
            .iter()
            .any(|entry| x.is_within(focused, entry.window as Window)),
        target_pid.or_else(|| x.owning_pid(target)),
        x.owning_pid(focused),
    )
}

/// The target window confirmed active and focused, with the target
/// process's window set read before the body for [`Activated::report`].
pub struct Activated {
    x: X11,
    keyboard_grabbed: bool,
    target: Window,
    target_pid: Option<u32>,
    outcome: ConfirmOutcome,
    windows_before: Vec<WindowEntry>,
}

/// Activate `xid` and read back that it holds the active window + input
/// focus within `opts.settle`, capped by the action's deadline. Returns `foreground_unavailable` (no input
/// sent) when the WM never confirms, and `foreground_timeout` when the X
/// server stops answering.
pub fn activate(
    req: Request<'_>,
    xid: u64,
    opts: ForegroundOptions,
    may_activate: bool,
) -> Result<Activated> {
    let target = xid as Window;
    let started = Instant::now();
    let settle = req.deadline(opts.settle);
    let phase = req.deadline(opts.settle + Duration::from_millis(1500));
    let (keyboard, caller_pid) = (opts.keyboard, opts.target_pid);
    let (x, outcome) = run_with_deadline(req, phase, move |req| -> Result<_> {
        let x = X11::connect(req).map_err(|e| {
            anyhow!("{CODE_UNAVAILABLE}: cannot open DISPLAY to verify X11 input focus: {e}")
        })?;
        let outcome = confirm_phase(req, &x, target, settle, keyboard, caller_pid, may_activate)?;
        Ok((x, outcome))
    })
    .ok_or_else(|| {
        anyhow!(
            "{CODE_TIMEOUT}: the X server did not answer the activation of window \
                 0x{xid:x} within {:?}; no input was sent",
            started.elapsed()
        )
    })??;
    if !outcome.confirmed {
        let holder = outcome.focus_holder.as_deref().unwrap_or("unknown");
        let cause = if outcome.active_after == 0 {
            "No window is active at all: the window manager has not set \
             _NET_ACTIVE_WINDOW (it may be restarting, or showing a modal surface of \
             its own that no window list includes)"
        } else {
            "The window may be minimized, on another workspace, or blocked by a modal \
             dialog — bring_to_front it or target that dialog instead"
        };
        return Err(anyhow!(
            "{CODE_UNAVAILABLE}: window 0x{xid:x} did not become the active, focused \
             window within {:?} (active=0x{:x}, focus_within_target={}, \
             input focus: {holder}); no input was sent. {cause}",
            outcome.elapsed,
            outcome.active_after,
            outcome.focus_within
        ));
    }
    if let Some(message) = outcome.readiness_error.as_deref() {
        return Err(anyhow!("{message}"));
    }
    let keyboard_grabbed = match &outcome.keyboard_grab {
        Ok(grabbed) => *grabbed,
        Err(why) => {
            return Err(anyhow!(
                "{CODE_UNAVAILABLE}: window 0x{xid:x} is the active, focused window, but \
                 {why}; no input was sent"
            ))
        }
    };
    let target_pid = x.window_pid(target).or(opts.target_pid);
    let windows_before = if Dispatch::current().sample_windows() {
        pid_window_set(&x, target_pid)
    } else {
        Vec::new()
    };
    Ok(Activated {
        x,
        keyboard_grabbed,
        target,
        target_pid,
        outcome,
        windows_before,
    })
}

/// Whether `xid` currently holds core input focus (and `_NET_ACTIVE_WINDOW`
/// when an EWMH window manager is present). Returns `false` if the display
/// cannot be reached or `xid` is out of range.
pub fn is_active_and_focused(xid: u64) -> bool {
    let Ok(target) = Window::try_from(xid) else {
        return false;
    };
    let Ok(x) = X11::open() else {
        return false;
    };
    let require_active = x.window_manager().is_some() || x.active_window().is_some();
    (!require_active || x.active_window() == Some(target)) && x.focus_is_within(target)
}

/// Wait for a persistent X11 activation (`bring_to_front`) to take focus and
/// for the target client to finish processing the focus change before
/// returning. When no EWMH window manager is present, confirms only core input
/// focus and client readiness so headless displays without a WM still succeed.
///
/// Returns whether activation restored a minimized window. A skipped check,
/// a still-minimized window, ambiguous HIDDEN + SHADED flags, or a failed
/// state query all yield `false`.
pub fn confirm_persistent_activation(
    xid: u64,
    prior: Option<u64>,
    was_focused: bool,
    check_minimized: bool,
) -> Result<bool> {
    let target = Window::try_from(xid)
        .map_err(|_| anyhow!("{CODE_UNAVAILABLE}: invalid X11 window id {xid}"))?;
    let opts = ForegroundOptions::keyboard();
    let req = Request::default();
    let started = Instant::now();
    let settle = req.deadline(opts.settle);
    let phase = req.deadline(opts.settle + Duration::from_millis(1500));
    run_with_deadline(req, phase, move |req| -> Result<bool> {
        let x = X11::connect(req).map_err(|e| {
            anyhow!("{CODE_UNAVAILABLE}: cannot open DISPLAY to verify X11 input focus: {e}")
        })?;
        let require_active = x.window_manager().is_some() || x.active_window().is_some();
        let mut already_active =
            is_already_active_for_persistent(require_active, prior, xid, was_focused);
        let is_focused =
            || (!require_active || x.active_window() == Some(target)) && x.focus_is_within(target);
        if !already_active || !is_focused() {
            already_active = false;
            let retry_at = started + settle.saturating_duration_since(started).mul_f32(0.4);
            let mut got_focus = x
                .wait_focus(target, retry_at, || is_focused().then_some(()))
                .is_some();
            if !got_focus && Instant::now() < settle {
                x.request_activation(req, target, x.active_window().unwrap_or(0), settle)?;
                got_focus = x
                    .wait_focus(target, settle, || is_focused().then_some(()))
                    .is_some();
            }
            if !got_focus {
                let holder = x.focus_holder();
                let active_after = x.active_window().unwrap_or(0);
                return Err(anyhow!(
                    "{CODE_UNAVAILABLE}: window 0x{xid:x} did not become the active, focused \
                     window within {:?} (active=0x{active_after:x}, focus_within_target={}, \
                     input focus: {holder})",
                    started.elapsed(),
                    x.focus_is_within(target)
                ));
            }
        }
        if let Some(message) =
            await_keyboard_readiness(&x, target, require_active, already_active, settle, false)
        {
            return Err(anyhow::Error::msg(message));
        }
        Ok(check_minimized && x.is_minimized(target) == Some(false))
    })
    .ok_or_else(|| {
        anyhow!(
            "{CODE_TIMEOUT}: the X server did not answer the activation of window 0x{xid:x} \
             within {:?}",
            started.elapsed()
        )
    })?
}

impl Activated {
    pub fn validate(&self, worker: &Worker) -> Result<()> {
        let x = &self.x;
        worker.validate(|| {
            anyhow::ensure!(
                confirmed(
                    self.target,
                    x.active_window(),
                    x.focus_is_within(self.target)
                ) && self
                    .target_pid
                    .zip(x.window_pid(self.target))
                    .is_none_or(|(pid, now)| pid == now),
                "{CODE_UNAVAILABLE}: the confirmed target lost focus or changed owner"
            );
            Ok(())
        })
    }

    /// Where focus and the target process's window set ended up once the
    /// body ran.
    pub fn report(&self, req: Request<'_>) -> ForegroundReport {
        let Activated {
            ref x,
            ref outcome,
            ref windows_before,
            keyboard_grabbed,
            target,
            target_pid,
        } = *self;
        let mut report = ForegroundReport {
            already_active: outcome.already_active,
            focus_after: FocusAfter::Unknown,
            window_change_owned: false,
            window_change: None,
            menu_open: None,
            keyboard_grabbed,
        };
        if !Dispatch::current().sample_windows() {
            return report;
        }
        // The ping goes behind input in the toolkit queue. Its reply is
        // never delivery evidence. Only an independently observed window
        // change can provide that. A non-cooperating app gets an event wait.
        let drained = super::ping_client(&x.conn, Some(target), Duration::from_millis(60))
            == super::ClientSync::Confirmed;
        let timeout = window_change_timeout();
        let full = std::env::var(cua_driver_core::pacing::BATCH_PACING_ENV)
            .is_ok_and(|s| s.trim().eq_ignore_ascii_case("full"));
        let wait = if full {
            timeout
        } else if drained {
            Duration::ZERO
        } else {
            Dispatch::current().report_budget(timeout, Duration::from_millis(100))
        };
        let (windows_after, window_change) = wait_for_window_change(
            || pid_window_set(x, target_pid),
            windows_before,
            (!timeout.is_zero()).then(|| (x, target, req.deadline(wait))),
        );
        let focus_after = post_check(
            x,
            target,
            target_pid,
            &windows_after,
            req.deadline(FOCUS_RETRY),
        );
        if focus_after != FocusAfter::Target {
            Dispatch::current().interrupt("focus changed after input");
        }
        report.focus_after = focus_after;
        report.window_change_owned = window_change.as_ref().is_some_and(|c| c.owned);
        report.window_change = window_change.map(|c| c.summary);
        report
    }
}

/// `0x…` plus what owns it: the class and process of a client window, or a
/// note that the focus sits on a window no client claims (the window
/// manager's own, or the root).
fn describe_focus_holder(
    focus: Window,
    class: Option<&str>,
    pid: Option<u32>,
    comm: Option<&str>,
) -> String {
    match focus {
        0 => return "none".into(),
        1 => return "PointerRoot".into(),
        _ => {}
    }
    let owner = match (pid, comm) {
        (Some(pid), Some(comm)) => format!("pid {pid} {comm}"),
        (Some(pid), None) => format!("pid {pid}"),
        _ => "no _NET_WM_PID".into(),
    };
    match class {
        Some(class) => format!("0x{focus:x} ({class}, {owner})"),
        None => format!("0x{focus:x} (no WM_CLASS, {owner})"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_after_prefers_the_target_then_its_process_and_never_guesses_an_owner() {
        use FocusAfter::{Elsewhere, SamePid, Target};
        assert_eq!(FocusAfter::of(true, false, None, None), Target);
        assert_eq!(FocusAfter::of(false, true, None, None), SamePid);
        assert_eq!(FocusAfter::of(false, false, Some(7), Some(7)), SamePid);
        for (target, focused) in [(Some(7), Some(8)), (Some(7), None), (None, Some(7))] {
            assert_eq!(FocusAfter::of(false, false, target, focused), Elsewhere);
        }
    }

    #[test]
    fn focus_holder_names_the_owner() {
        assert_eq!(describe_focus_holder(0, None, None, None), "none");
        assert_eq!(describe_focus_holder(1, None, None, None), "PointerRoot");
        assert_eq!(
            describe_focus_holder(
                0x520000a,
                Some("Gnome-terminal"),
                Some(1865),
                Some("gnome-terminal-")
            ),
            "0x520000a (Gnome-terminal, pid 1865 gnome-terminal-)"
        );
        assert_eq!(
            describe_focus_holder(0x800003, None, None, None),
            "0x800003 (no WM_CLASS, no _NET_WM_PID)"
        );
    }

    #[test]
    fn error_code_recognises_prefixes() {
        assert_eq!(
            error_code(&anyhow!("{CODE_TIMEOUT}: x")),
            Some(CODE_TIMEOUT)
        );
        assert_eq!(
            error_code(&anyhow!("{CODE_UNAVAILABLE}: y")),
            Some(CODE_UNAVAILABLE)
        );
        assert_eq!(error_code(&anyhow!("other")), None);
    }

    #[test]
    fn deadline_returns_none_when_work_hangs() {
        let started = Instant::now();
        let result = run_with_deadline(
            Request::default(),
            Instant::now() + Duration::from_millis(50),
            |_| {
                std::thread::sleep(Duration::from_secs(5));
                1
            },
        );
        assert!(result.is_none());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn window_change_bounds_default_to_the_linux_deadline() {
        use cua_driver_core::window_observation::timeout_from;
        assert_eq!(timeout_from(None), Duration::from_millis(800));
        assert_eq!(timeout_from(Some("120")), Duration::from_millis(120));
    }

    /// A zero host timeout never reports window-change evidence (which would
    /// upgrade the action to `effect: confirmed`) even when the before-set
    /// differs from the live one. Read-only: no input is sent.
    #[test]
    fn zero_window_change_timeout_reports_no_change() {
        let before = vec![entry(u64::MAX, "window that never existed", true)];
        let started = Instant::now();
        let (_after, change) = wait_for_window_change(Vec::new, &before, None);
        assert_eq!(change, None);
        assert!(started.elapsed() < Duration::from_millis(800));
    }

    /// mutter's `no_focus_window` (0x1600058) and its `_NET_SUPPORTING_WM_CHECK`
    /// window (0x1600006) share the client base above the 21-bit resource mask;
    /// a LibreOffice toplevel (0x3e00096) does not.
    #[test]
    fn wm_windows_share_the_wm_check_client_base() {
        let mask = 0x1f_ffff;
        assert!(same_x11_client(0x160_0058, 0x160_0006, mask));
        assert!(!same_x11_client(0x3e0_0096, 0x160_0006, mask));
    }

    /// The focus sequence mutter produces after a focused dialog closes:
    /// unset, then parked on its own window, then the next toplevel. The
    /// post-check waits the parking out and reports the toplevel.
    #[test]
    fn focus_parked_on_the_window_manager_is_waited_out() {
        let mask = 0x1f_ffff;
        let wm_check = 0x160_0006;
        let mut readings = [None, Some(0x160_0058), Some(0x160_0058), Some(0x3e0_0096)].into_iter();
        let focused = await_focus_destination(
            |read| desktop().until(Instant::now() + Duration::from_secs(2), |_| read()),
            || {
                desktop().publish(cua_driver_core::desktop_state::Event::Cursor);
                readings.next().flatten()
            },
            |w| same_x11_client(w, wm_check, mask),
        );
        assert_eq!(focused, Some(0x3e0_0096));
    }

    /// A focus that never leaves the window manager names no destination:
    /// `None` at the deadline, never the parking window itself.
    #[test]
    fn focus_left_on_the_window_manager_is_unknown_at_the_deadline() {
        let mask = 0x1f_ffff;
        let deadline = Instant::now() + Duration::from_millis(80);
        let focused = await_focus_destination(
            |read| desktop().until(deadline, |_| read()),
            || Some(0x160_0058),
            |w| same_x11_client(w, 0x160_0006, mask),
        );
        assert_eq!(focused, None);
        assert!(Instant::now() >= deadline);
    }

    /// A focus already on a client window returns on the first read: the
    /// happy path pays no retry.
    #[test]
    fn settled_focus_returns_without_waiting() {
        let started = Instant::now();
        let focused = await_focus_destination(
            |read| desktop().until(started + Duration::from_secs(2), |_| read()),
            || Some(0x3e0_0096),
            |_| false,
        );
        assert_eq!(focused, Some(0x3e0_0096));
        assert!(started.elapsed() < Duration::from_millis(25));
    }

    #[test]
    fn deadline_returns_value_when_work_finishes() {
        assert_eq!(
            run_with_deadline(
                Request::default(),
                Instant::now() + Duration::from_secs(2),
                |_| 7
            ),
            Some(7)
        );
    }

    fn entry(window: u64, description: &str, owned: bool) -> WindowEntry {
        WindowEntry {
            window,
            description: description.to_string(),
            owned,
        }
    }

    #[test]
    fn title_changes_are_not_delivery_evidence() {
        assert_eq!(
            describe_window_change(
                &[entry(1, "editor", true)],
                &[entry(1, "editor updated", true)]
            ),
            None
        );
    }

    #[test]
    fn window_change_diff_names_appeared_and_closed() {
        let before = vec![
            entry(1, "window 1 \"GIMP\"", true),
            entry(2, "window 2", true),
        ];
        let after = vec![
            entry(1, "window 1 \"GIMP\"", true),
            entry(9, "popup window 9", false),
        ];
        assert_eq!(
            describe_window_change(&before, &after),
            Some(WindowChange {
                summary: "appeared: popup window 9; closed: window 2".into(),
                owned: true,
            })
        );
        assert_eq!(describe_window_change(&before, &before), None);
    }

    /// A popup that names no pid (a VCL menu, or another client's) is listed
    /// in the target's set, but its change alone is not the target's own.
    #[test]
    fn unattributed_popup_change_is_not_owned() {
        let before = vec![entry(1, "window 1 \"Calc\"", true)];
        let after = vec![
            entry(1, "window 1 \"Calc\"", true),
            entry(9, "popup window 9", false),
        ];
        let change = describe_window_change(&before, &after).expect("a popup appeared");
        assert!(!change.owned);
    }

    fn popup(same_client: bool, pid: Option<u32>, target_pid: Option<u32>) -> GrabPopup {
        GrabPopup {
            window: 0x40_0001,
            same_client,
            pid,
            target_pid,
        }
    }

    /// `GrabNotViewable` is a free keyboard's answer to the unmapped probe;
    /// `AlreadyGrabbed` and `GrabFrozen` are another client's grab.
    #[test]
    fn only_a_foreign_grab_status_means_the_keyboard_is_held() {
        assert!(keyboard_grab_held(GrabStatus::ALREADY_GRABBED));
        assert!(keyboard_grab_held(GrabStatus::FROZEN));
        assert!(!keyboard_grab_held(GrabStatus::NOT_VIEWABLE));
        assert!(!keyboard_grab_held(GrabStatus::SUCCESS));
        assert!(!keyboard_grab_held(GrabStatus::INVALID_TIME));
    }

    /// #5674: an active grab routes keys to its owner, which X does not
    /// name. Any mapped popup of another client may hold it, so it refuses
    /// on both paths, wherever it sits in the stack; the target's own menu,
    /// or no popup on an already-focused target, goes through flagged as
    /// unproven; no popup on a target that had to be activated refuses.
    #[test]
    fn grab_verdict_refuses_keys_another_client_may_receive() {
        assert_eq!(grab_verdict(false, &[], true), Ok(false));
        assert_eq!(grab_verdict(false, &[], false), Ok(false));
        let foreign = popup(false, Some(7), Some(42));
        let own = popup(true, None, Some(42));
        for already_active in [true, false] {
            // The target's popup on top does not clear a foreign one below.
            for popups in [vec![foreign], vec![own, foreign], vec![foreign, own]] {
                let refusal = grab_verdict(true, &popups, already_active).unwrap_err();
                assert!(refusal.contains("active keyboard grab"), "{refusal}");
                assert!(
                    refusal.contains("popup window 0x400001 of pid 7"),
                    "{refusal}"
                );
            }
        }
        let anonymous = grab_verdict(true, &[popup(false, None, Some(42))], true).unwrap_err();
        assert!(anonymous.contains("of another X client"), "{anonymous}");
        assert_eq!(grab_verdict(true, &[own], false), Ok(true));
        assert_eq!(
            grab_verdict(true, &[popup(false, Some(42), Some(42))], true),
            Ok(true)
        );
        assert_eq!(grab_verdict(true, &[], true), Ok(true));
        assert!(grab_verdict(true, &[], false).is_err());
    }

    /// A popup naming no pid is not the target's just because the target's
    /// pid is unknown too.
    #[test]
    fn unknown_pids_do_not_attribute_a_popup() {
        assert!(!popup(false, None, None).owned());
        assert!(!popup(false, Some(3), None).owned());
        assert!(popup(true, Some(3), Some(4)).owned());
    }

    #[test]
    fn unavailable_display_is_structured() {
        let display = crate::test_env::unreachable_x11_display();
        let result = activate(
            Request::default(),
            0x1234,
            ForegroundOptions::pointer(),
            true,
        );
        drop(display);
        let Err(error) = result else {
            panic!("connect must fail")
        };
        assert!(error_code(&error).is_some(), "{error}");
    }
}

#[cfg(test)]
mod x11_test_support {
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::process::{Command, Stdio};

    pub(super) struct Server(pub(super) std::process::Child);
    impl Drop for Server {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    pub(super) fn start_xvfb() -> (Server, String) {
        let mut server = Server(
            Command::new("Xvfb")
                .args(["-displayfd", "1", "-nolisten", "tcp", "-noreset"])
                .stdout(Stdio::piped())
                .spawn()
                .expect("install xvfb to run X11 tests"),
        );
        let mut number = String::new();
        BufReader::new(server.0.stdout.take().unwrap())
            .read_line(&mut number)
            .unwrap();
        (server, format!(":{}", number.trim()))
    }

    pub(super) fn window(conn: &RustConnection, root: Window, override_redirect: bool) -> Window {
        let window = conn.generate_id().unwrap();
        conn.create_window(
            COPY_DEPTH_FROM_PARENT,
            window,
            root,
            10,
            10,
            200,
            100,
            0,
            WindowClass::INPUT_OUTPUT,
            0,
            &CreateWindowAux::new()
                .override_redirect(u32::from(override_redirect))
                .event_mask(EventMask::FOCUS_CHANGE),
        )
        .unwrap()
        .check()
        .unwrap();
        conn.map_window(window).unwrap().check().unwrap();
        window
    }

    pub(super) fn intern(conn: &RustConnection, name: &[u8]) -> u32 {
        conn.intern_atom(false, name).unwrap().reply().unwrap().atom
    }
}

#[cfg(test)]
mod persistent_activation_tests {
    use super::x11_test_support::{intern, start_xvfb, window, Server};
    use super::*;
    use crate::input::x11_activate_window_persistent;
    use std::process::Command;
    use x11rb::protocol::xproto::ClientMessageEvent;

    fn wait_for(x: &X11, target: Window, what: &str, ready: impl Fn() -> bool) {
        read_on_change(
            &x.conn,
            x.root,
            target,
            Instant::now() + Duration::from_secs(5),
            || ready().then_some(()),
        )
        .unwrap_or_else(|| panic!("timed out waiting for {what}"));
    }

    fn request(x: &X11, target: Window, message: u32, data: [u32; 5]) {
        x.conn
            .send_event(
                false,
                x.root,
                EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
                ClientMessageEvent::new(32, target, message, data),
            )
            .unwrap()
            .check()
            .unwrap();
    }

    fn activate(target: Window, expected_minimized: bool) -> Result<bool> {
        let xid = u64::from(target);
        let was_focused = is_active_and_focused(xid);
        let activation = x11_activate_window_persistent(xid).unwrap();
        assert_eq!(activation.was_minimized, expected_minimized);
        if was_focused {
            assert_eq!(activation.previous, Some(xid));
        }
        confirm_persistent_activation(
            xid,
            activation.previous,
            was_focused,
            activation.was_minimized,
        )
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn restoration_requires_an_unambiguous_state_after_activation() {
        use x11rb::wrapper::ConnectionExt as _;

        let (_server, display) = start_xvfb();
        let _env = crate::test_env::x11_display(&display);
        let x = X11::open().unwrap();
        let target = window(&x.conn, x.root, false);
        let state = intern(&x.conn, b"_NET_WM_STATE");
        let hidden = intern(&x.conn, b"_NET_WM_STATE_HIDDEN");
        let shaded = intern(&x.conn, b"_NET_WM_STATE_SHADED");
        let set_state = |kind: AtomEnum, flags: &[u32]| {
            x.conn
                .change_property32(PropMode::REPLACE, target, state, kind, flags)
                .unwrap()
                .check()
                .unwrap();
        };

        // Without a WM the client stays viewable and we control its flags.
        set_state(AtomEnum::ATOM, &[hidden]);
        assert!(!activate(target, true).unwrap());
        let restored = || confirm_persistent_activation(target.into(), None, true, true).unwrap();
        set_state(AtomEnum::ATOM, &[hidden, shaded]);
        assert!(!restored());
        set_state(AtomEnum::CARDINAL, &[hidden]);
        assert!(!restored());
        set_state(AtomEnum::ATOM, &[]);
        assert!(restored());
        x.conn.destroy_window(target).unwrap().check().unwrap();
        assert_eq!(x.is_minimized(target), None);
    }

    #[test]
    #[ignore = "starts its own Xvfb and openbox"]
    fn openbox_restores_only_minimized_windows() {
        const ICONIC: u32 = 3;
        let (_server, display) = start_xvfb();
        let _env = crate::test_env::x11_display(&display);
        let home = tempfile::tempdir().unwrap();
        let ready = home.path().join("openbox-ready");
        let _wm = Server(
            Command::new("openbox")
                .args(["--sm-disable", "--startup", "touch openbox-ready"])
                .current_dir(home.path())
                .env_clear()
                .env("HOME", home.path())
                .env("DISPLAY", &display)
                .spawn()
                .expect("install openbox to run the activation test"),
        );
        let x = X11::open().unwrap();
        let atom = |name: &[u8]| intern(&x.conn, name);
        // Openbox publishes _NET_SUPPORTING_WM_CHECK before it handles MapRequest.
        wait_for(&x, x.root, "Openbox startup", || {
            ready.exists() && x.window_manager().is_some()
        });

        let target = window(&x.conn, x.root, false);
        let wm_state = atom(b"WM_STATE");
        let state = atom(b"_NET_WM_STATE");
        let hidden = atom(b"_NET_WM_STATE_HIDDEN");
        let shaded = atom(b"_NET_WM_STATE_SHADED");
        let iconic = || x.first(target, wm_state, AtomEnum::ANY) == Some(ICONIC);
        let has = |flag| x.has_wm_state(target, state, flag);
        let viewable = || {
            x.conn
                .get_window_attributes(target)
                .unwrap()
                .reply()
                .unwrap()
                .map_state
                == MapState::VIEWABLE
        };
        let focused = || x.active_window() == Some(target) && x.core_focus().0 == target;
        wait_for(&x, target, "a focused window", || viewable() && focused());
        assert!(!activate(target, false).unwrap());

        request(&x, target, atom(b"WM_CHANGE_STATE"), [ICONIC, 0, 0, 0, 0]);
        wait_for(&x, target, "minimization", || {
            iconic() && has(hidden) && !viewable()
        });
        assert!(activate(target, true).unwrap());
        assert!(!has(hidden));
        assert!(viewable() && focused());

        request(&x, target, state, [1, shaded, 0, 2, 0]);
        wait_for(&x, target, "shading", || iconic() && has(shaded));
        assert!(!has(hidden));
        assert!(!activate(target, false).unwrap());

        request(&x, target, state, [0, shaded, 0, 2, 0]);
        wait_for(&x, target, "unshading", || !has(shaded) && !iconic());
        // Desktop zero is valid, whereas X11::first filters out zero XIDs.
        let cardinal = |window, property: u32| {
            let reply = x
                .conn
                .get_property(false, window, property, AtomEnum::CARDINAL, 0, 1)
                .unwrap()
                .reply()
                .unwrap();
            reply.value32().and_then(|mut values| values.next())
        };
        let desktops = atom(b"_NET_NUMBER_OF_DESKTOPS");
        let count = || cardinal(x.root, desktops);
        if count().unwrap_or_default() < 2 {
            request(&x, x.root, desktops, [2, 0, 0, 0, 0]);
            wait_for(&x, x.root, "two desktops", || count() == Some(2));
        }
        let current = atom(b"_NET_CURRENT_DESKTOP");
        let desktop = atom(b"_NET_WM_DESKTOP");
        let on_other_desktop =
            || cardinal(target, desktop) == Some(1) && cardinal(x.root, current) == Some(0);
        request(&x, target, desktop, [1, 2, 0, 0, 0]);
        wait_for(&x, target, "a window on desktop 1", || {
            on_other_desktop() && iconic() && !viewable()
        });
        assert!(!has(hidden));
        assert_eq!(x.is_minimized(target), Some(false));
        // Openbox may refuse to switch desktops for an activation request.
        match activate(target, false) {
            Ok(restored) => assert!(!restored),
            Err(error) => {
                assert_eq!(error_code(&error), Some(CODE_UNAVAILABLE), "{error}");
                assert!(on_other_desktop() && !focused(), "{error}");
            }
        }
    }
}

/// The grab probe against a real X server (#5674): another client's popup
/// holding an active keyboard grab while the target is the active, focused
/// window, as in the issue's reproduction.
#[cfg(test)]
mod grab_probe_tests {
    use super::x11_test_support::{intern, start_xvfb, window};
    use super::*;
    use x11rb::wrapper::ConnectionExt as _;

    /// A grabbing popup of `conn`'s client, as the issue's `popupgrab.c`.
    fn grab_from_popup(conn: &RustConnection, root: Window) -> Window {
        let popup = window(conn, root, true);
        let status = conn
            .grab_keyboard(
                true,
                popup,
                x11rb::CURRENT_TIME,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
            )
            .unwrap()
            .reply()
            .unwrap()
            .status;
        assert_eq!(status, GrabStatus::SUCCESS);
        popup
    }

    fn release(conn: &RustConnection, popup: Window) {
        conn.ungrab_keyboard(x11rb::CURRENT_TIME).unwrap();
        conn.destroy_window(popup).unwrap().check().unwrap();
    }

    /// Whether the keys went through flagged as grabbed; `Err` is a refusal.
    fn keyboard_outcome(target: Window) -> Result<bool> {
        activate(
            Request::default(),
            u64::from(target),
            ForegroundOptions::keyboard(),
            true,
        )
        .map(|a| a.keyboard_grabbed)
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn a_foreign_keyboard_grab_refuses_keys_to_the_focused_target() {
        let (_server, display) = start_xvfb();
        let _env = crate::test_env::x11_display(&display);
        let (app, screen) = RustConnection::connect(Some(&display)).unwrap();
        let root = app.setup().roots[screen].root;
        let target = window(&app, root, false);
        // No window manager: publish the target as active and focus it, so
        // the transaction takes its already-active path, as in the issue.
        let active = app
            .intern_atom(false, b"_NET_ACTIVE_WINDOW")
            .unwrap()
            .reply()
            .unwrap()
            .atom;
        app.change_property32(PropMode::REPLACE, root, active, AtomEnum::WINDOW, &[target])
            .unwrap()
            .check()
            .unwrap();
        app.set_input_focus(InputFocus::PARENT, target, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        while app.poll_for_event().unwrap().is_some() {}

        // A free keyboard: keys go through, and the probe took no grab, so
        // the focused target saw no NotifyGrab/NotifyUngrab focus events.
        assert!(!keyboard_outcome(target).unwrap());
        app.get_input_focus().unwrap().reply().unwrap();
        let focus_events: Vec<_> = std::iter::from_fn(|| app.poll_for_event().unwrap())
            .filter(|e| matches!(e, Event::FocusIn(_) | Event::FocusOut(_)))
            .collect();
        assert!(focus_events.is_empty(), "{focus_events:?}");

        // Another client's popup holds the grab: refused, no input sent.
        let (other, _) = RustConnection::connect(Some(&display)).unwrap();
        let popup = grab_from_popup(&other, root);
        let refusal = keyboard_outcome(target).unwrap_err();
        assert_eq!(error_code(&refusal), Some(CODE_UNAVAILABLE), "{refusal}");
        let text = refusal.to_string();
        assert!(text.contains("active keyboard grab"), "{text}");
        assert!(text.contains(&format!("0x{popup:x}")), "{text}");
        assert!(text.contains("no input was sent"), "{text}");
        // A popup of the target's stacked above the grabbing one proves
        // nothing about the grab's owner: still refused.
        let own_popup = window(&app, root, true);
        let refusal = keyboard_outcome(target).unwrap_err();
        assert!(
            refusal.to_string().contains(&format!("0x{popup:x}")),
            "{refusal}"
        );
        app.destroy_window(own_popup).unwrap().check().unwrap();
        // A pointer action is routed by stacking, not by the keyboard grab.
        assert!(activate(
            Request::default(),
            u64::from(target),
            ForegroundOptions::pointer(),
            true
        )
        .is_ok());
        release(&other, popup);

        // The target's own open menu holds the grab: the keys go through,
        // flagged, since X cannot prove who holds it.
        let menu = grab_from_popup(&app, root);
        assert!(keyboard_outcome(target).unwrap());
        release(&app, menu);
        assert!(!keyboard_outcome(target).unwrap());
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn keyboard_activation_waits_for_net_wm_ping_before_returning() {
        use std::sync::{
            atomic::{AtomicBool, AtomicUsize, Ordering},
            Arc, Mutex,
        };

        let (_server, display) = start_xvfb();
        let _env = crate::test_env::x11_display(&display);
        let (app, screen) = RustConnection::connect(Some(&display)).unwrap();
        let root = app.setup().roots[screen].root;
        let prior = window(&app, root, false);
        let target = window(&app, root, false);
        let active = intern(&app, b"_NET_ACTIVE_WINDOW");
        let protocols = intern(&app, b"WM_PROTOCOLS");
        let ping = intern(&app, b"_NET_WM_PING");
        app.change_property32(
            PropMode::REPLACE,
            target,
            protocols,
            AtomEnum::ATOM,
            &[ping],
        )
        .unwrap()
        .check()
        .unwrap();
        app.change_property32(PropMode::REPLACE, root, active, AtomEnum::WINDOW, &[prior])
            .unwrap()
            .check()
            .unwrap();
        app.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();
        while app.poll_for_event().unwrap().is_some() {}

        let (wm, _) = RustConnection::connect(Some(&display)).unwrap();
        wm.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
        )
        .unwrap()
        .check()
        .unwrap();

        let stop = Arc::new(AtomicBool::new(false));
        let pings_answered = Arc::new(AtomicUsize::new(0));
        let second_pong_at = Arc::new(Mutex::new(None));

        let wm_stop = stop.clone();
        let wm_thread = std::thread::spawn(move || {
            let limit = Instant::now() + Duration::from_secs(5);
            while !wm_stop.load(Ordering::SeqCst) && Instant::now() < limit {
                if let Some(Event::ClientMessage(msg)) = wm.poll_for_event().unwrap() {
                    if msg.type_ == active && msg.window == target {
                        wm.change_property32(
                            PropMode::REPLACE,
                            root,
                            active,
                            AtomEnum::WINDOW,
                            &[target],
                        )
                        .unwrap()
                        .check()
                        .unwrap();
                        wm.set_input_focus(InputFocus::PARENT, target, x11rb::CURRENT_TIME)
                            .unwrap()
                            .check()
                            .unwrap();
                        desktop().publish(cua_driver_core::desktop_state::Event::Focus(
                            cua_driver_core::desktop_state::Window {
                                id: u64::from(target),
                                pid: 0,
                            },
                        ));
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        });

        let app_stop = stop.clone();
        let app_pings = pings_answered.clone();
        let app_pong_at = second_pong_at.clone();
        let app_thread = std::thread::spawn(move || {
            let limit = Instant::now() + Duration::from_secs(5);
            while !app_stop.load(Ordering::SeqCst) && Instant::now() < limit {
                if let Some(Event::ClientMessage(mut pong)) = app.poll_for_event().unwrap() {
                    if pong.type_ == protocols && pong.data.as_data32()[0] == ping {
                        let count = app_pings.fetch_add(1, Ordering::SeqCst) + 1;
                        if count == 1 {
                            std::thread::sleep(Duration::from_millis(40));
                        }
                        if count == 2 {
                            *app_pong_at.lock().unwrap() = Some(Instant::now());
                        }
                        pong.response_type = CLIENT_MESSAGE_EVENT;
                        pong.window = root;
                        app.send_event(
                            false,
                            root,
                            EventMask::SUBSTRUCTURE_NOTIFY | EventMask::SUBSTRUCTURE_REDIRECT,
                            pong,
                        )
                        .unwrap();
                        app.flush().unwrap();
                    }
                } else {
                    std::thread::sleep(Duration::from_millis(2));
                }
            }
        });

        let activated = activate(
            Request::default(),
            u64::from(target),
            ForegroundOptions::keyboard(),
            true,
        );
        let returned_at = Instant::now();
        stop.store(true, Ordering::SeqCst);
        wm_thread.join().unwrap();
        app_thread.join().unwrap();

        assert!(
            activated.is_ok(),
            "activation failed: {:?}",
            activated.err()
        );
        assert_eq!(pings_answered.load(Ordering::SeqCst), 2);
        let pong_at = second_pong_at
            .lock()
            .unwrap()
            .expect("second ping must have been answered");
        assert!(
            returned_at.saturating_duration_since(pong_at)
                >= crate::x11_focus_ready::POST_FOCUS_SETTLE
                    .saturating_sub(Duration::from_millis(5)),
            "activate returned before the post-focus settle elapsed"
        );
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn keyboard_activation_refuses_unresponsive_ping_and_pointer_skips_it() {
        let (_server, display) = start_xvfb();
        let _env = crate::test_env::x11_display(&display);
        let (app, screen) = RustConnection::connect(Some(&display)).unwrap();
        let root = app.setup().roots[screen].root;
        let target = window(&app, root, false);
        let active = intern(&app, b"_NET_ACTIVE_WINDOW");
        let protocols = intern(&app, b"WM_PROTOCOLS");
        let ping = intern(&app, b"_NET_WM_PING");
        app.change_property32(
            PropMode::REPLACE,
            target,
            protocols,
            AtomEnum::ATOM,
            &[ping],
        )
        .unwrap()
        .check()
        .unwrap();
        app.change_property32(PropMode::REPLACE, root, active, AtomEnum::WINDOW, &[target])
            .unwrap()
            .check()
            .unwrap();
        app.set_input_focus(InputFocus::PARENT, target, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();

        let pointer_started = Instant::now();
        let pointer = activate(
            Request::default(),
            u64::from(target),
            ForegroundOptions::pointer(),
            true,
        );
        assert!(pointer.is_ok(), "pointer failed: {:?}", pointer.err());
        assert!(pointer_started.elapsed() < Duration::from_millis(250));

        let opts = ForegroundOptions {
            settle: Duration::from_millis(120),
            ..ForegroundOptions::keyboard()
        };
        let Err(error) = activate(Request::default(), u64::from(target), opts, true) else {
            panic!("unresponsive _NET_WM_PING client must be refused");
        };
        assert_eq!(error_code(&error), Some(CODE_UNAVAILABLE), "{error}");
        let text = error.to_string();
        assert!(text.contains("_NET_WM_PING"), "{text}");
        assert!(text.contains("no input was sent"), "{text}");
    }

    #[test]
    #[ignore = "starts its own Xvfb"]
    fn keyboard_activation_waits_for_net_wm_state_focused_when_advertised() {
        let (_server, display) = start_xvfb();
        let _env = crate::test_env::x11_display(&display);
        let (app, screen) = RustConnection::connect(Some(&display)).unwrap();
        let root = app.setup().roots[screen].root;
        let target = window(&app, root, false);
        let supported = intern(&app, b"_NET_SUPPORTED");
        let active = intern(&app, b"_NET_ACTIVE_WINDOW");
        let wm_state = intern(&app, b"_NET_WM_STATE");
        let focused = intern(&app, b"_NET_WM_STATE_FOCUSED");
        app.change_property32(
            PropMode::REPLACE,
            root,
            supported,
            AtomEnum::ATOM,
            &[focused],
        )
        .unwrap()
        .check()
        .unwrap();
        app.change_property32(PropMode::REPLACE, root, active, AtomEnum::WINDOW, &[target])
            .unwrap()
            .check()
            .unwrap();
        app.set_input_focus(InputFocus::PARENT, target, x11rb::CURRENT_TIME)
            .unwrap()
            .check()
            .unwrap();

        let (wm, _) = RustConnection::connect(Some(&display)).unwrap();
        let publisher = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(60));
            wm.change_property32(
                PropMode::REPLACE,
                target,
                wm_state,
                AtomEnum::ATOM,
                &[focused],
            )
            .unwrap()
            .check()
            .unwrap();
        });

        let started = Instant::now();
        let result = activate(
            Request::default(),
            u64::from(target),
            ForegroundOptions::keyboard(),
            true,
        );
        publisher.join().unwrap();
        assert!(result.is_ok(), "activation failed: {:?}", result.err());
        assert!(
            started.elapsed() >= Duration::from_millis(50),
            "activate returned after {:?} before _NET_WM_STATE_FOCUSED arrived",
            started.elapsed()
        );
    }
}
