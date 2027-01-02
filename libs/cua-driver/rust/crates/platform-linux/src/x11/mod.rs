// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! X11 window enumeration via x11rb.
//!
//! Uses _NET_CLIENT_LIST_STACKING to get the list of top-level windows,
//! then reads WM_NAME/_NET_WM_NAME, the owner, and geometry per window.
//! A toplevel is attributed through the X-Resource extension when the server
//! can prove it is a local client (see [`crate::x11_client_pid`]), else by its
//! `_NET_WM_PID`; with neither, its `pid` stays `None`.

pub(crate) mod visibility;

use anyhow::Result;
use cua_driver_core::{
    os::{Refusal, RefusalCode},
    window_target::WindowOwnerLookup,
};
use std::{ffi::OsString, sync::Mutex};
use x11rb::connection::Connection;
use x11rb::cookie::Cookie;
use x11rb::errors::ReplyError;
use x11rb::protocol::res::{ClientIdMask, ClientIdSpec, ConnectionExt as _, QueryClientIdsReply};
use x11rb::protocol::xproto::*;
use x11rb::protocol::ErrorKind;
use x11rb::rust_connection::RustConnection;

#[derive(Debug, Clone)]
pub struct WindowInfo {
    /// X11 Window (XID) cast to u64.
    pub xid: u64,
    pub pid: Option<u32>,
    pub app_name: String,
    pub title: String,
    pub is_on_screen: bool,
    pub z_index: Option<usize>,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

/// The windows in property `name` of `root`, at most `max`. `None` means the
/// server gave no answer, or the property is absent or not a window list.
fn root_windows(conn: &RustConnection, root: Window, name: &[u8], max: u32) -> Option<Vec<Window>> {
    let atom = conn.intern_atom(true, name).ok()?.reply().ok()?.atom;
    if atom == 0 {
        return None;
    }
    let reply = conn
        .get_property(false, root, atom, AtomEnum::WINDOW, 0, max)
        .ok()?
        .reply()
        .ok()?;
    if reply.type_ != u32::from(AtomEnum::WINDOW) {
        return None;
    }
    let windows = reply.value32()?.collect();
    Some(windows)
}

/// The window the window manager reports as active (`_NET_ACTIVE_WINDOW`
/// on the root), if any.
pub fn active_window() -> Option<u64> {
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let root = conn.setup().roots[screen_num].root;
    let id = *root_windows(&conn, root, b"_NET_ACTIVE_WINDOW", 1)?.first()?;
    (id != 0).then_some(u64::from(id))
}

/// Whether an X11 app has keyboard focus. `None` means the X server can't say,
/// which includes a window manager that doesn't publish the active window and
/// its clients.
pub fn active_window_is_a_client() -> Option<bool> {
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let root = conn.setup().roots.get(screen_num)?.root;
    is_a_client(
        &root_windows(&conn, root, b"_NET_ACTIVE_WINDOW", 1)?,
        &root_windows(&conn, root, b"_NET_CLIENT_LIST", 4096)?,
    )
}

/// KWin keeps its own helper window in `_NET_ACTIVE_WINDOW` while a Wayland app
/// has focus, so a window only counts when it is also a listed client. An empty
/// `_NET_ACTIVE_WINDOW` says nothing.
fn is_a_client(active: &[Window], clients: &[Window]) -> Option<bool> {
    let window = *active.first()?;
    Some(window != 0 && clients.contains(&window))
}

/// List top-level windows, optionally filtered by pid.
pub fn list_windows(filter_pid: Option<u32>) -> Vec<WindowInfo> {
    list_windows_checked(filter_pid).unwrap_or_default()
}

/// Fallible top-level window enumeration over X11, returning an error when
/// connecting to the X server or querying its window list fails.
pub fn list_windows_checked(filter_pid: Option<u32>) -> Result<Vec<WindowInfo>> {
    list_windows_inner(filter_pid)
}

/// Launchers share the same native subscription as input. Only window
/// inventory changes (not cursor movement or title edits) end the wait.
pub struct ClientListWatch(std::sync::atomic::AtomicU64);

impl ClientListWatch {
    pub fn open() -> Option<Self> {
        if cua_driver_core::desktop_state::DesktopMode::foreground()
            || !crate::input::focus_guard::events::start()
        {
            return None;
        }
        Some(Self(
            cua_driver_core::desktop_state::desktop()
                .snapshot()
                .windows_epoch
                .into(),
        ))
    }

    pub fn wait(&self, timeout: std::time::Duration) {
        use std::sync::atomic::Ordering;
        let seen = self.0.load(Ordering::Relaxed);
        if let Some(epoch) = cua_driver_core::desktop_state::desktop()
            .until(std::time::Instant::now() + timeout, |s| {
                (s.windows_epoch > seen).then_some(s.windows_epoch)
            })
        {
            self.0.fetch_max(epoch, Ordering::Relaxed);
        }
    }
}

/// Whether the X server still knows a window by this id.
pub fn window_exists(xid: u64) -> bool {
    let Ok(xid) = u32::try_from(xid) else {
        return false;
    };
    let Ok((conn, _)) = RustConnection::connect(None) else {
        return false;
    };
    conn.get_window_attributes(xid)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .is_some()
}

/// Verify that an X11 window still exists and belongs to the requested process.
///
/// Checking `/proc/<pid>` alone is insufficient because Linux may recycle the
/// PID after the original application exits. The XID owner binds the two parts
/// of a `get_window_state` target and fails closed when either is stale.
pub fn window_belongs_to_pid(xid: u64, pid: u32) -> bool {
    RustConnection::connect(None).is_ok_and(|(conn, _)| window_belongs_to_pid_on(&conn, xid, pid))
}

pub(crate) fn window_belongs_to_pid_on(conn: &RustConnection, xid: u64, pid: u32) -> bool {
    u32::try_from(xid)
        .is_ok_and(|id| window_owner_matches(OwnerResolver::new(conn).owner_pid(id), pid))
}

fn window_owner_matches(owner: Option<u32>, requested_pid: u32) -> bool {
    owner == Some(requested_pid)
}

fn list_windows_inner(filter_pid: Option<u32>) -> Result<Vec<WindowInfo>> {
    let (conn, screen_num) = RustConnection::connect(None)?;
    list_windows_on(&conn, conn.setup().roots[screen_num].root, filter_pid)
}

pub(crate) fn list_windows_on(
    conn: &RustConnection,
    root: Window,
    filter_pid: Option<u32>,
) -> Result<Vec<WindowInfo>> {
    // Prefer _NET_CLIENT_LIST_STACKING; an unordered client list reports null z_index.
    let (windows, source) = get_window_list(conn, root)?;

    // Resolve these atoms once per inventory. Queue all ownership reads
    // before waiting, without looking up titles on filtered-out windows.
    let name = conn.intern_atom(false, b"_NET_WM_NAME")?;
    let utf8 = conn.intern_atom(false, b"UTF8_STRING")?;
    let titles = (name.reply()?.atom, utf8.reply()?.atom);
    let owners = OwnerResolver::new(conn);
    let pending: Vec<_> = windows.into_iter().map(|w| (w, owners.ask(w))).collect();
    let mut result = Vec::new();
    for (xid, reads) in pending {
        let pid = reads.and_then(|r| owners.answer(r)).and_then(|o| o.pid);
        if let Some(fp) = filter_pid {
            if pid != Some(fp) {
                continue;
            }
        }

        let title = window_title_on(conn, xid, titles).unwrap_or_default();
        if !window_is_listable(source, &title) {
            continue;
        }
        // These replies are independent. Queue them before waiting for
        // the class to avoid a round trip per field on every live check.
        let attributes = conn.get_window_attributes(xid)?;
        let geometry = conn.get_geometry(xid)?;
        let translated = conn.translate_coordinates(xid, root, 0, 0)?;
        let app_name = get_window_class(conn, xid)
            .map(|(instance, class)| if class.is_empty() { instance } else { class })
            .unwrap_or_default();
        let is_on_screen = attributes
            .reply()
            .ok()
            .is_some_and(|attributes| attributes.map_state == MapState::VIEWABLE);

        let geom = geometry.reply().ok();
        let (x, y, w, h) = if let Some(g) = geom {
            // Translate to root coordinates.
            let trans = translated.reply().ok();
            let (rx, ry) = trans
                .map(|t| (t.dst_x as i32, t.dst_y as i32))
                .unwrap_or((0, 0));
            (rx, ry, g.width as u32, g.height as u32)
        } else {
            (0, 0, 0, 0)
        };

        result.push(WindowInfo {
            xid: xid as u64,
            pid,
            app_name,
            title,
            is_on_screen,
            // Stacking sources are bottom-to-top, so the position among the
            // listed windows follows the shared "higher z_index is frontmost"
            // contract and stays contiguous after filtering.
            z_index: source.is_stacked().then_some(result.len()),
            x,
            y,
            width: w,
            height: h,
        });
    }

    Ok(result)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WindowSource {
    /// Managed clients in bottom-to-top stacking order.
    ClientList,
    /// `_NET_CLIENT_LIST`: managed clients in mapping order, not stacking order.
    UnorderedClientList,
    RootChildren,
}

impl WindowSource {
    fn is_stacked(self) -> bool {
        self != WindowSource::UnorderedClientList
    }
}

/// A window the window manager manages is listed even without a title: GTK
/// message dialogs (a LibreOffice or GIMP confirmation) are untitled, and one
/// is often the modal window holding the focus. Without a window manager the
/// title is the only hint that a mapped root child is an application window
/// rather than a popup or tooltip. An agent cursor is a root child too.
fn window_is_listable(source: WindowSource, title: &str) -> bool {
    source != WindowSource::RootChildren
        || !title.trim().is_empty() && !crate::overlay::is_overlay_title(title)
}

pub(crate) fn get_window_list(
    conn: &RustConnection,
    root: Window,
) -> Result<(Vec<Window>, WindowSource)> {
    let mut ewmh = false;
    let atoms = [
        ("_NET_CLIENT_LIST_STACKING", WindowSource::ClientList),
        ("_NET_CLIENT_LIST", WindowSource::UnorderedClientList),
    ];
    for (name, source) in atoms {
        if let Ok(atom) = get_atom(conn, name) {
            if let Ok(reply) = conn
                .get_property(false, root, atom, AtomEnum::WINDOW, 0, u32::MAX)?
                .reply()
            {
                ewmh |= reply.type_ != x11rb::NONE;
                let windows: Vec<Window> = reply
                    .value32()
                    .map(|iter| iter.collect())
                    .unwrap_or_default();
                if client_list_property(reply.type_, windows.as_slice()).is_some() {
                    return Ok((windows, source));
                }
            }
        }
    }

    let tree = conn.query_tree(root)?.reply()?;
    let state = get_atom(conn, "WM_STATE")?;
    let pid = get_atom(conn, "_NET_WM_PID")?;
    let name = get_atom(conn, "_NET_WM_NAME")?;
    let clients = walk_clients(&tree.children, 1, &mut 0, &mut |windows| {
        let requests = windows
            .iter()
            .map(|&w| {
                Ok((
                    conn.get_window_attributes(w)?,
                    conn.get_property(false, w, state, state, 0, 2)?,
                    conn.query_tree(w)?,
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        requests
            .into_iter()
            .zip(windows)
            .map(|((attrs, wm, tree), &w)| {
                let valid = attrs
                    .reply()
                    .ok()
                    .is_some_and(|a| a.map_state == MapState::VIEWABLE)
                    && wm.reply().ok().is_some_and(|r| {
                        valid_wm_state(
                            r.value32()
                                .map(|v| v.collect::<Vec<_>>())
                                .unwrap_or_default()
                                .as_slice(),
                        )
                    });
                let client = if valid {
                    let owner = conn.get_property(false, w, pid, AtomEnum::CARDINAL, 0, 1)?;
                    let title = conn.get_property(false, w, name, AtomEnum::ANY, 0, 1024)?;
                    let legacy =
                        conn.get_property(false, w, AtomEnum::WM_NAME, AtomEnum::ANY, 0, 1024)?;
                    let owner = owner
                        .reply()
                        .ok()
                        .and_then(|r| r.value32().and_then(|mut v| v.next()));
                    let title = title
                        .reply()
                        .ok()
                        .filter(|r| !r.value.is_empty())
                        .or_else(|| legacy.reply().ok());
                    title.is_some_and(|r| {
                        client_has_identity(owner, &String::from_utf8_lossy(&r.value))
                    })
                } else {
                    false
                };
                Ok((tree.reply().map(|r| r.children).unwrap_or_default(), client))
            })
            .collect()
    })?;
    if let Some(clients) = clients.filter(|clients| ewmh || !clients.is_empty()) {
        return Ok((clients, WindowSource::ClientList));
    }
    let windows = tree
        .children
        .into_iter()
        .filter(|window| !crate::overlay::is_x11_overlay_window(*window))
        .filter(|window| {
            conn.get_window_attributes(*window)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .map(|attributes| fallback_window_is_listable(attributes.map_state))
                .unwrap_or(false)
        })
        .collect();
    Ok((windows, WindowSource::RootChildren))
}

fn client_list_property(property_type: Atom, windows: &[Window]) -> Option<&[Window]> {
    (property_type != x11rb::NONE && !windows.is_empty()).then_some(windows)
}

fn client_has_identity(pid: Option<u32>, title: &str) -> bool {
    pid.is_some() && !title.trim_end_matches('\0').trim().is_empty()
}

fn valid_wm_state(values: &[u32]) -> bool {
    values.len() >= 2 && matches!(values[0], 1 | 3)
}

fn walk_clients(
    windows: &[Window],
    depth: usize,
    queued: &mut usize,
    lookup: &mut impl FnMut(&[Window]) -> Result<Vec<(Vec<Window>, bool)>>,
) -> Result<Option<Vec<Window>>> {
    if windows.is_empty() {
        return Ok(Some(Vec::new()));
    }
    if depth > 8 || windows.len() > 1024 - *queued {
        return Ok(None);
    }
    *queued += windows.len();
    let mut clients = Vec::new();
    for (&window, (children, client)) in windows.iter().zip(lookup(windows)?) {
        if client {
            clients.push(window);
        } else if let Some(found) = walk_clients(&children, depth + 1, queued, lookup)? {
            clients.extend(found);
        } else {
            return Ok(None);
        }
    }
    Ok(Some(clients))
}

fn fallback_window_is_listable(map_state: MapState) -> bool {
    map_state == MapState::VIEWABLE
}

pub(crate) fn get_atom(conn: &RustConnection, name: &str) -> Result<Atom> {
    Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom)
}

/// Ask the X11 window manager to set one exact top-level window frame. Uses
/// EWMH rather than configuring a client directly. `Some` says why the request
/// may not have reached it.
pub fn request_window_frame(
    xid: u64,
    pid: u32,
    [x, y, width, height]: [i32; 4],
) -> Result<Option<String>> {
    let xid = u32::try_from(xid).map_err(|_| anyhow::anyhow!("window_id is out of X11 range"))?;
    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    match OwnerResolver::new(&conn).owner_pid(xid) {
        Some(owner) if owner == pid => {}
        Some(owner) => anyhow::bail!("window_id {xid} belongs to pid {owner}, not pid {pid}"),
        None => anyhow::bail!("window_id {xid} has no verifiable owner pid ({UNATTRIBUTED_OWNER})"),
    }

    let atom = get_atom(&conn, "_NET_MOVERESIZE_WINDOW")?;
    let fields = moveresize_window_flags();
    let source_indication = 1_u32 << 12; // normal application (EWMH §4.1.5)
    let event = ClientMessageEvent::new(
        32,
        xid,
        atom,
        ClientMessageData::from([
            fields | source_indication,
            x as u32,
            y as u32,
            width as u32,
            height as u32,
        ]),
    );
    Ok(conn
        .send_event(
            false,
            root,
            EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
            event,
        )
        .and_then(|_| conn.flush())
        .err()
        .map(|error| format!("_NET_MOVERESIZE_WINDOW request failed: {error}")))
}

/// EWMH §4.2 requires an explicit StaticGravity when a pager-style client
/// wants the requested geometry to include server-side window decorations.
/// A zero gravity delegates to WM_NORMAL_HINTS and makes the same request land
/// at different client offsets under window managers such as Xfwm.
fn moveresize_window_flags() -> u32 {
    const STATIC_GRAVITY: u32 = 10;
    const X_PRESENT: u32 = 1 << 8;
    const Y_PRESENT: u32 = 1 << 9;
    const WIDTH_PRESENT: u32 = 1 << 10;
    const HEIGHT_PRESENT: u32 = 1 << 11;
    STATIC_GRAVITY | X_PRESENT | Y_PRESENT | WIDTH_PRESENT | HEIGHT_PRESENT
}

/// The listed toplevel that holds the core keyboard focus (`XGetInputFocus`),
/// if any: the focus usually sits on a child of the client window, so the
/// ancestors are walked until one of `candidates` is met.
pub fn focused_window_among(candidates: &[u64]) -> Option<u64> {
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let root = conn.setup().roots[screen_num].root;
    let focus = conn.get_input_focus().ok()?.reply().ok()?.focus;
    if focus <= 1 {
        return None;
    }
    let mut current = focus;
    for _ in 0..32 {
        if candidates.contains(&u64::from(current)) {
            return Some(u64::from(current));
        }
        let tree = conn.query_tree(current).ok()?.reply().ok()?;
        if tree.parent == 0 || tree.parent == root {
            return None;
        }
        current = tree.parent;
    }
    None
}

/// `WM_TRANSIENT_FOR` of a toplevel: the window it is a dialog of. `None`
/// when unset or pointing at the root (group-transient utility windows).
pub fn transient_for(xid: u64) -> Option<u64> {
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    transient_for_on(&conn, conn.setup().roots[screen_num].root, xid)
}

pub(crate) fn transient_for_on(conn: &RustConnection, root: Window, xid: u64) -> Option<u64> {
    let xid = Window::try_from(xid).ok()?;
    let transient = AtomEnum::WM_TRANSIENT_FOR;
    let reply = conn
        .get_property(false, xid, transient, AtomEnum::WINDOW, 0, 1)
        .ok()?
        .reply()
        .ok()?;
    let owner = reply.value32()?.next()?;
    (owner != 0 && owner != root).then_some(u64::from(owner))
}

/// Read one inventory for a surface observation. Resolve cross-process
/// transients on the same connection, keeping the existing owner-chain rule.
pub(crate) fn observation_windows(
    conn: &RustConnection,
    root: Window,
    pid: u32,
) -> Result<Vec<WindowInfo>> {
    let all = list_windows_on(conn, root, None)?;
    let mut windows: Vec<_> = all.iter().filter(|w| w.pid == Some(pid)).cloned().collect();
    windows.extend(cross_pid_transients(pid, all, |id| {
        transient_for_on(conn, root, id)
    }));
    Ok(windows)
}

/// A dialog can run in another process, as GIMP's export dialogs do.
fn cross_pid_transients(
    pid: u32,
    all_windows: Vec<WindowInfo>,
    transient_for: impl Fn(u64) -> Option<u64>,
) -> Vec<WindowInfo> {
    let own_xids: std::collections::HashSet<u64> = all_windows
        .iter()
        .filter(|w| w.pid == Some(pid))
        .map(|w| w.xid)
        .collect();
    if own_xids.is_empty() {
        return Vec::new();
    }
    all_windows
        .into_iter()
        .filter(|w| w.pid != Some(pid))
        .filter(|w| ancestors(w.xid, &transient_for).any(|id| own_xids.contains(&id)))
        .collect()
}

/// Follow at most eight links, stopping before any repeated window.
fn ancestors<T: Copy + Eq>(mut id: T, parent: impl Fn(T) -> Option<T>) -> impl Iterator<Item = T> {
    (0..8).scan([id; 8], move |seen, i| {
        seen[i] = id;
        id = parent(id)?;
        (!seen[..=i].contains(&id)).then_some(id)
    })
}

/// The window a pid-only keyboard action means in a multi-window app, in
/// order: the pid's window holding the core focus; its topmost on-screen
/// transient dialog (a file chooser, a filter dialog); the WM's active
/// window when it is the pid's; the largest mapped toplevel. `transient_for`
/// answers `WM_TRANSIENT_FOR` for a window id.
pub fn pick_pid_window(
    windows: &[WindowInfo],
    focused: Option<u64>,
    transient_for: impl Fn(u64) -> Option<u64>,
    active: Option<u64>,
) -> Option<u64> {
    if let Some(focused) = focused.filter(|f| windows.iter().any(|w| w.xid == *f)) {
        return Some(focused);
    }
    let on_screen: Vec<&WindowInfo> = windows.iter().filter(|w| w.is_on_screen).collect();
    if let Some(dialog) = on_screen
        .iter()
        .filter(|w| w.width > 0 && w.height > 0 && transient_for(w.xid).is_some())
        .max_by_key(|w| w.z_index.unwrap_or(0))
    {
        return Some(dialog.xid);
    }
    if let Some(active) = active.filter(|a| windows.iter().any(|w| w.xid == *a)) {
        return Some(active);
    }
    on_screen
        .iter()
        .max_by_key(|w| {
            (
                u64::from(w.width) * u64::from(w.height),
                w.z_index.unwrap_or(0),
            )
        })
        .map(|w| w.xid)
}

/// Geometry, title and owner of ANY mapped X window (an override-redirect
/// popup menu included), unlike [`list_windows`], which only enumerates the
/// WM's client list. `None` when the window does not exist.
pub fn window_info(xid: u64) -> Option<WindowInfo> {
    let window = u32::try_from(xid).ok()?;
    let (conn, screen_num) = RustConnection::connect(None).ok()?;
    let root = conn.setup().roots[screen_num].root;
    let attributes = conn.get_window_attributes(window).ok()?.reply().ok()?;
    let geom = conn.get_geometry(window).ok()?.reply().ok()?;
    let trans = conn
        .translate_coordinates(window, root, 0, 0)
        .ok()?
        .reply()
        .ok()?;
    let pid = get_window_pid(&conn, window);
    let title = get_window_title(&conn, window).unwrap_or_default();
    let app_name = get_window_class(&conn, window)
        .map(|(instance, class)| if class.is_empty() { instance } else { class })
        .unwrap_or_default();
    Some(WindowInfo {
        xid,
        pid,
        app_name,
        title,
        is_on_screen: attributes.map_state == MapState::VIEWABLE,
        z_index: None,
        x: i32::from(trans.dst_x),
        y: i32::from(trans.dst_y),
        width: u32::from(geom.width),
        height: u32::from(geom.height),
    })
}

/// Only for read-only input probes. Capture must use its own server-grab connection.
/// Cache the connection and its atoms and XRes capabilities, never a window's state.
fn probe<T>(
    xid: u64,
    read: impl Fn(&OwnerResolver<RustConnection>, Window, Window) -> Result<T, ReplyError>,
) -> Result<Option<T>> {
    type Probe = (Option<OsString>, OwnerResolver<RustConnection>, Window);
    static CACHE: Mutex<Option<Probe>> = Mutex::new(None);
    let Ok(window) = Window::try_from(xid) else {
        return Ok(None);
    };
    let display = std::env::var_os("DISPLAY");
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let mut retry = true;
    loop {
        if cache.as_ref().is_none_or(|(name, ..)| *name != display) {
            let (conn, screen) = RustConnection::connect(None)?;
            let root = conn.setup().roots[screen].root;
            *cache = Some((display.clone(), OwnerResolver::new(conn), root));
        }
        let (_, owners, root) = cache.as_ref().expect("probe connected");
        while owners.conn.poll_for_event().ok().flatten().is_some() {}
        let reply = read(owners, *root, window);
        if matches!(reply, Err(ReplyError::ConnectionError(_))) {
            *cache = None;
            if retry {
                retry = false;
                continue;
            }
        }
        return window_reply(reply);
    }
}

/// Only a bad window or drawable proves that the window is missing.
pub(crate) fn window_reply<T>(reply: Result<T, ReplyError>) -> Result<Option<T>> {
    match reply {
        Err(ReplyError::X11Error(e))
            if matches!(e.error_kind, ErrorKind::Window | ErrorKind::Drawable) =>
        {
            Ok(None)
        }
        other => Ok(Some(other?)),
    }
}

pub(crate) fn window_owner_lookup(xid: u64, expected: Option<u32>) -> WindowOwnerLookup {
    match probe(xid, |owners, root, w| {
        owners.target_owner(root, w, expected)
    }) {
        Ok(Some(Some(pid))) => WindowOwnerLookup::Owned(pid),
        Ok(Some(None)) => WindowOwnerLookup::Unattributed,
        Ok(None) => WindowOwnerLookup::NotFound,
        Err(e) => WindowOwnerLookup::Unavailable(e.to_string()),
    }
}

pub(crate) type Frame = ((f64, f64), (u32, u32));

pub(crate) fn x11_frame(xid: u64) -> Result<Frame> {
    probe(xid, |owners, root, w| {
        let size = owners.conn.get_geometry(w)?;
        let at = owners.conn.translate_coordinates(w, root, 0, 0)?.reply()?;
        let size = size.reply()?;
        Ok((
            (at.dst_x.into(), at.dst_y.into()),
            (size.width.into(), size.height.into()),
        ))
    })?
    .ok_or_else(|| {
        Refusal::new(
            RefusalCode::WindowNotFound,
            format!("window_id {xid} no longer exists"),
        )
        .target(None, xid)
        .into()
    })
}

/// Ask the window manager to close `xid` (EWMH `_NET_CLOSE_WINDOW`, which
/// the WM turns into `WM_DELETE_WINDOW` for a cooperating client): what
/// Alt+F4 does through mutter's passive grab, which a virtual keyboard cannot
/// reach. Only a window of `pid` is accepted.
pub fn close_window(xid: u64, pid: u32) -> Result<()> {
    let window =
        u32::try_from(xid).map_err(|_| anyhow::anyhow!("window_id is out of X11 range"))?;
    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    match OwnerResolver::new(&conn).owner_pid(window) {
        Some(owner) if owner == pid => {}
        Some(owner) => anyhow::bail!("window_id {xid} belongs to pid {owner}, not pid {pid}"),
        None => anyhow::bail!("window_id {xid} has no verifiable owner pid ({UNATTRIBUTED_OWNER})"),
    }
    let atom = get_atom(&conn, "_NET_CLOSE_WINDOW")?;
    let event = ClientMessageEvent::new(
        32,
        window,
        atom,
        ClientMessageData::from([0u32, 1u32, 0, 0, 0]),
    );
    conn.send_event(
        false,
        root,
        EventMask::SUBSTRUCTURE_REDIRECT | EventMask::SUBSTRUCTURE_NOTIFY,
        event,
    )?;
    conn.flush()?;
    Ok(())
}

/// `_NET_WM_STATE` carries `_NET_WM_STATE_MODAL`: the dialog blocks input to
/// the window it is transient for.
pub fn window_is_modal(xid: u64) -> bool {
    let Ok(xid) = u32::try_from(xid) else {
        return false;
    };
    let Ok((conn, _)) = RustConnection::connect(None) else {
        return false;
    };
    let (Ok(state_atom), Ok(modal_atom)) = (
        get_atom(&conn, "_NET_WM_STATE"),
        get_atom(&conn, "_NET_WM_STATE_MODAL"),
    ) else {
        return false;
    };
    conn.get_property(false, xid, state_atom, AtomEnum::ATOM, 0, 64)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|reply| reply.value32().map(|atoms| atoms.collect::<Vec<_>>()))
        .is_some_and(|atoms| atoms.contains(&modal_atom))
}

/// `_NET_WM_WINDOW_TYPE` carries `_NET_WM_WINDOW_TYPE_SPLASH`: a startup
/// screen, often drawn by a launcher process that never owns the app window.
pub fn window_is_splash(xid: u64) -> bool {
    let Ok(xid) = u32::try_from(xid) else {
        return false;
    };
    let Ok((conn, _)) = RustConnection::connect(None) else {
        return false;
    };
    let (Ok(type_atom), Ok(splash_atom)) = (
        get_atom(&conn, "_NET_WM_WINDOW_TYPE"),
        get_atom(&conn, "_NET_WM_WINDOW_TYPE_SPLASH"),
    ) else {
        return false;
    };
    conn.get_property(false, xid, type_atom, AtomEnum::ATOM, 0, 64)
        .ok()
        .and_then(|cookie| cookie.reply().ok())
        .and_then(|reply| reply.value32().map(|atoms| atoms.collect::<Vec<_>>()))
        .is_some_and(|atoms| atoms.contains(&splash_atom))
}

/// True while `xid` exists on the server and is viewable.
pub fn window_is_viewable(xid: u64) -> bool {
    window_info(xid).is_some_and(|w| w.is_on_screen)
}

/// Owner pid of a window that publishes `_NET_WM_PID`.
///
/// `None` for a window that publishes none, even when the server knows its
/// creator: input paths walk this up through child and window-manager frame
/// windows, where that would name the window manager. Client-list toplevels
/// use [`OwnerResolver`] instead.
pub fn window_pid(xid: u64) -> Option<u32> {
    let xid = u32::try_from(xid).ok()?;
    let (conn, _) = RustConnection::connect(None).ok()?;
    get_window_pid(&conn, xid)
}

/// [`window_pid`] on an open connection.
pub(crate) fn get_window_pid(conn: &RustConnection, window: Window) -> Option<u32> {
    OwnerResolver::new(conn).published_pid(window)
}

/// Why an X11 toplevel can be listed with no owner pid.
const UNATTRIBUTED_OWNER: &str = "the X server's X-Resource extension could not attribute it to \
a local process (XRes 1.2 is unavailable, the client is remote or forwarded, or the server is \
outside this PID namespace) and the client publishes no _NET_WM_PID of this host";

/// Owner pid of client-list toplevels: the X-Resource `LocalClientPID` of the
/// connection that created the window, else its `_NET_WM_PID`, subject to the
/// fail-closed rules in [`crate::x11_client_pid`]. The XRes probe runs at most
/// once per connection.
pub(crate) struct OwnerResolver<C> {
    conn: C,
    net_wm_pid: std::cell::OnceCell<Option<Atom>>,
    local: LocalClients,
}

/// The queued reads that name one window's owner.
struct OwnerReads<'c> {
    window: Window,
    published: Cookie<'c, RustConnection, GetPropertyReply>,
    client: ClientReads<'c>,
}

struct Owner {
    pid: Option<u32>,
    /// The window carries a `_NET_WM_PID`, whatever it says.
    published: bool,
    popup: bool,
}

/// XRes reports the local client that created even an unmapped window
/// which has yet to publish a PID. Cache the server probe per connection.
#[derive(Default)]
pub(crate) struct LocalClients {
    xres: std::cell::OnceCell<bool>,
    hostname: std::cell::OnceCell<Option<String>>,
}

/// The queued reads that identify the client that created one window.
struct ClientReads<'c> {
    ids: Option<Cookie<'c, RustConnection, QueryClientIdsReply>>,
    attributes: Cookie<'c, RustConnection, GetWindowAttributesReply>,
    machine: Cookie<'c, RustConnection, GetPropertyReply>,
}

/// The client that created a window, as the server knows it.
struct Creator {
    pid: Option<u32>,
    /// `WM_CLIENT_MACHINE` does not name another host.
    local: bool,
    attributes: GetWindowAttributesReply,
}

impl<C: std::borrow::Borrow<RustConnection>> OwnerResolver<C> {
    pub(crate) fn new(conn: C) -> Self {
        Self {
            conn,
            net_wm_pid: std::cell::OnceCell::new(),
            local: LocalClients::default(),
        }
    }

    fn owner_pid(&self, window: Window) -> Option<u32> {
        self.answer(self.ask(window)?)?.pid
    }

    fn published_pid(&self, window: Window) -> Option<u32> {
        let owner = self.answer(self.ask(window)?)?;
        owner.pid.filter(|_| owner.published)
    }

    /// The action and observation rule. Capture and restrictions always use the direct owner.
    pub(crate) fn target_owner(
        &self,
        root: Window,
        w: Window,
        expected: Option<u32>,
    ) -> Result<Option<u32>, ReplyError> {
        let conn = self.conn.borrow();
        let Some(owner) = self.ask(w).and_then(|r| self.answer(r)) else {
            conn.get_window_attributes(w)?.reply()?;
            return Ok(None);
        };
        if owner.pid.is_some() && (expected.is_none() || owner.pid == expected) {
            return Ok(owner.pid);
        }
        if let Some(pid) = expected.filter(|_| owner.popup) {
            let geometry = conn.get_geometry(w)?;
            let tree = conn.query_tree(w)?;
            let g = geometry.reply()?;
            if g.width > 1 && g.height > 1 {
                let tree = tree.reply()?;
                // A menu without a published owner may name one on a child.
                let children = tree.children;
                let child = || children.into_iter().find_map(|id| self.published_pid(id));
                let parent = |id| conn.query_tree(id).ok()?.reply().ok().map(|t| t.parent);
                let mut parents = std::iter::once(tree.parent)
                    .chain(ancestors(tree.parent, parent))
                    .take_while(|&id| id != 0 && id != root);
                if ((!owner.published || owner.pid.is_none()) && child() == Some(pid))
                    || parents.any(|id| self.owner_pid(id) == Some(pid))
                {
                    return Ok(Some(pid));
                }
            }
        }
        let transient = ancestors(u64::from(w), |id| transient_for_on(conn, root, id))
            .filter_map(|id| self.owner_pid(Window::try_from(id).ok()?))
            .find(|&pid| expected.is_none_or(|p| pid == p));
        Ok(transient.or(owner.pid))
    }

    /// Queue the reads of one window, so that an inventory can ask about all
    /// of its windows before it waits for the first answer.
    fn ask(&self, window: Window) -> Option<OwnerReads<'_>> {
        let conn = self.conn.borrow();
        let atom = (*self
            .net_wm_pid
            .get_or_init(|| get_atom(conn, "_NET_WM_PID").ok()))?;
        let published = conn.get_property(false, window, atom, AtomEnum::CARDINAL, 0, 1);
        Some(OwnerReads {
            window,
            published: published.ok()?,
            client: self.local.ask(conn, window)?,
        })
    }

    /// `None` when a lookup failed (e.g. BadWindow): the owner is unknown.
    fn answer(&self, reads: OwnerReads<'_>) -> Option<Owner> {
        use crate::x11_client_pid::{attribute_owner, namespace_pids};
        let published = reads.published.reply().ok()?;
        let published = published.value32().and_then(|mut pids| pids.next());
        let client = self
            .local
            .answer(self.conn.borrow(), reads.window, reads.client)?;
        let known = published.filter(|pid| *pid != 0);
        let pid = attribute_owner(client.pid, known, client.local, |peer| {
            std::fs::read_to_string(format!("/proc/{peer}/status"))
                .map(|status| namespace_pids(&status))
                .unwrap_or_default()
        });
        Some(Owner {
            pid,
            published: published.is_some(),
            popup: client.attributes.override_redirect
                && client.attributes.map_state == MapState::VIEWABLE,
        })
    }
}

impl LocalClients {
    /// The local process that created `window`, as the server alone proves it.
    pub(crate) fn owner(&self, conn: &RustConnection, window: Window) -> Option<(u32, MapState)> {
        let client = self.answer(conn, window, self.ask(conn, window)?)?;
        Some((
            client.pid.filter(|_| client.local)?,
            client.attributes.map_state,
        ))
    }

    fn ask<'c>(&self, conn: &'c RustConnection, window: Window) -> Option<ClientReads<'c>> {
        use crate::x11_client_pid::xres_supports_client_ids;
        let available = *self.xres.get_or_init(|| {
            conn.res_query_version(1, 2)
                .ok()
                .and_then(|cookie| cookie.reply().ok())
                .is_some_and(|v| xres_supports_client_ids(v.server_major, v.server_minor))
        });
        let specs = [
            ClientIdSpec {
                client: conn.setup().resource_id_base,
                mask: ClientIdMask::LOCAL_CLIENT_PID,
            },
            ClientIdSpec {
                client: window,
                mask: ClientIdMask::LOCAL_CLIENT_PID,
            },
        ];
        // Queue the three reads in order, in a single round trip. On
        // CreateNotify they must finish before the WM handles the map.
        let ids = match available {
            true => Some(conn.res_query_client_ids(&specs).ok()?),
            false => None,
        };
        let machine = AtomEnum::WM_CLIENT_MACHINE;
        Some(ClientReads {
            ids,
            attributes: conn.get_window_attributes(window).ok()?,
            machine: conn
                .get_property(false, window, machine, AtomEnum::ANY, 0, 256)
                .ok()?,
        })
    }

    /// `None` when the window is gone.
    fn answer(
        &self,
        conn: &RustConnection,
        window: Window,
        reads: ClientReads<'_>,
    ) -> Option<Creator> {
        use crate::x11_client_pid::{
            client_base, client_machine_is_local, select_owner_pid, XresClientValue,
        };
        let setup = conn.setup();
        let machine = client_machine(&reads.machine.reply().ok()?);
        let hostname = self.hostname.get_or_init(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|h| h.trim().to_owned())
        });
        let reply = reads.ids.and_then(|ids| ids.reply().ok());
        let values: Vec<XresClientValue<'_>> = reply
            .iter()
            .flat_map(|reply| &reply.ids)
            .map(|id| XresClientValue {
                client: id.spec.client,
                mask: u32::from(id.spec.mask),
                value: &id.value,
            })
            .collect();
        let pid = select_owner_pid(
            &values,
            setup.resource_id_base,
            std::process::id(),
            client_base(window, setup.resource_id_mask),
        );
        // The server keys the query by the client slot in the XID. A window
        // that still exists after the reply proves its creator held that slot
        // when the server answered, so a recycled slot cannot be attributed.
        Some(Creator {
            pid,
            local: client_machine_is_local(machine.as_deref(), hostname.as_deref()),
            attributes: reads.attributes.reply().ok()?,
        })
    }
}

/// `WM_CLIENT_MACHINE`, `None` when unset.
fn client_machine(reply: &GetPropertyReply) -> Option<String> {
    let value = String::from_utf8_lossy(&reply.value);
    (reply.type_ != x11rb::NONE).then(|| value.trim_end_matches('\0').to_owned())
}

pub(crate) fn get_window_title(conn: &RustConnection, window: Window) -> Result<String> {
    let name = conn.intern_atom(false, b"_NET_WM_NAME")?;
    let utf8 = conn.intern_atom(false, b"UTF8_STRING")?;
    window_title_on(conn, window, (name.reply()?.atom, utf8.reply()?.atom))
}

fn window_title_on(
    conn: &RustConnection,
    window: Window,
    (name, utf8): (Atom, Atom),
) -> Result<String> {
    if let Ok(reply) = conn
        .get_property(false, window, name, utf8, 0, 1024)?
        .reply()
    {
        if !reply.value.is_empty() {
            return Ok(String::from_utf8_lossy(&reply.value).into_owned());
        }
    }
    // Fallback: WM_NAME (latin-1 / ASCII).
    let reply = conn
        .get_property(false, window, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 1024)?
        .reply()?;
    Ok(String::from_utf8_lossy(&reply.value).into_owned())
}

/// Return the WM_CLASS pair for `xid` as `(instance, class)`.
///
/// X11's `WM_CLASS` property is two NUL-separated strings; the first is
/// the instance name, the second is the class name. Either field can
/// be empty. Used by [`crate::terminal::is_terminal_window`] to detect
/// terminal emulators that share a process tree with another GUI
/// (e.g. Ghostty's `WM_CLASS = "ghostty\0Ghostty\0"`).
///
/// Returns `None` when no X connection is available, the window has no
/// WM_CLASS atom set, or the property could not be read.
pub fn wm_class_for_window(xid: u64) -> Option<(String, String)> {
    let (conn, _) = RustConnection::connect(None).ok()?;
    get_window_class(&conn, xid as u32)
}

pub(crate) fn get_window_class(conn: &RustConnection, xid: Window) -> Option<(String, String)> {
    let reply = conn
        .get_property(false, xid, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 512)
        .ok()?
        .reply()
        .ok()?;
    // Two NUL-terminated strings, instance then class; either may be empty
    // (`\0Foo\0`), so the position decides which is which.
    let raw = reply.value;
    let mut parts = raw.split(|&b| b == 0);
    let instance = parts
        .next()
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .unwrap_or_default();
    let class = parts
        .next()
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .unwrap_or_default();
    if instance.is_empty() && class.is_empty() {
        return None;
    }
    Some((instance, class))
}

#[cfg(test)]
mod tests {
    #[test]
    fn only_a_listed_client_counts_as_the_active_x11_window() {
        const KWIN_HELPER: u32 = 0x200000;
        const X11_APP: u32 = 0x600007;
        assert_eq!(super::is_a_client(&[X11_APP], &[X11_APP]), Some(true));
        assert_eq!(super::is_a_client(&[KWIN_HELPER], &[X11_APP]), Some(false));
        assert_eq!(super::is_a_client(&[0], &[]), Some(false));
        assert_eq!(super::is_a_client(&[], &[X11_APP]), None);
    }

    use super::*;

    #[test]
    #[ignore = "requires a live X11 server (run under xvfb-run)"]
    fn only_a_client_list_change_ends_a_watch_wait() -> Result<()> {
        use x11rb::wrapper::ConnectionExt as _;

        let tick = std::time::Duration::from_millis(200);
        let watch = ClientListWatch::open().expect("an X server");
        let (conn, screen_num) = RustConnection::connect(None)?;
        let root = conn.setup().roots[screen_num].root;
        let started = std::time::Instant::now();
        watch.wait(tick);
        assert!(started.elapsed() >= tick);

        conn.change_property8(
            PropMode::REPLACE,
            root,
            AtomEnum::WM_NAME,
            AtomEnum::STRING,
            b"x",
        )?
        .check()?;
        let started = std::time::Instant::now();
        watch.wait(tick);
        assert!(started.elapsed() >= tick);

        let list = get_atom(&conn, "_NET_CLIENT_LIST")?;
        conn.change_property32(PropMode::REPLACE, root, list, AtomEnum::WINDOW, &[])?
            .check()?;
        let started = std::time::Instant::now();
        watch.wait(std::time::Duration::from_secs(5));
        assert!(started.elapsed() < tick);
        conn.delete_property(root, AtomEnum::WM_NAME.into())?
            .check()?;
        conn.delete_property(root, list)?.check()?;
        Ok(())
    }

    struct Server {
        _xvfb: crate::test_env::Xvfb,
        conn: RustConnection,
        root: Window,
    }

    impl Server {
        fn start(args: &[&str]) -> Self {
            let xvfb = crate::test_env::Xvfb::start(args);
            let (conn, screen) = RustConnection::connect(Some(&xvfb.display)).unwrap();
            let root = conn.setup().roots[screen].root;
            Self {
                _xvfb: xvfb,
                conn,
                root,
            }
        }

        /// A mapped, titled window of this process that says it is `pid` on
        /// `machine`.
        fn window(&self, pid: Option<u32>, machine: Option<&str>) -> Window {
            use x11rb::wrapper::ConnectionExt as _;
            let (conn, window) = (&self.conn, self.conn.generate_id().unwrap());
            let (class, aux) = (WindowClass::INPUT_OUTPUT, CreateWindowAux::new());
            conn.create_window(0, window, self.root, 0, 0, 64, 64, 0, class, 0, &aux)
                .unwrap();
            let text = |property: AtomEnum, value: &str| {
                conn.change_property8(
                    PropMode::REPLACE,
                    window,
                    property,
                    AtomEnum::STRING,
                    value.as_bytes(),
                )
                .unwrap();
            };
            text(AtomEnum::WM_NAME, "app");
            if let Some(machine) = machine {
                text(AtomEnum::WM_CLIENT_MACHINE, machine);
            }
            if let Some(pid) = pid {
                let atom = get_atom(conn, "_NET_WM_PID").unwrap();
                conn.change_property32(PropMode::REPLACE, window, atom, AtomEnum::CARDINAL, &[pid])
                    .unwrap();
            }
            conn.map_window(window).unwrap().check().unwrap();
            window
        }

        fn listed(&self, pid: u32) -> Vec<Window> {
            let listed = list_windows_on(&self.conn, self.root, Some(pid)).unwrap();
            listed.iter().map(|window| window.xid as Window).collect()
        }
    }

    #[test]
    fn targeting_a_dialog_accepts_its_chain_without_changing_its_direct_owner() -> Result<()> {
        use x11rb::wrapper::ConnectionExt as _;
        use WindowOwnerLookup::{NotFound, Owned, Unattributed};

        let server = Server::start(crate::test_env::Xvfb::TRUSTS_NET_WM_PID);
        let _display = crate::test_env::x11_display(&server._xvfb.display);
        let conn = &server.conn;
        let pid = std::process::id();
        let parent = server.window(Some(pid), None);
        let helper = server.window(Some(42), None);
        let dialog = server.window(Some(43), None);
        let silent = server.window(None, None);
        let link = |w, owner| -> Result<()> {
            conn.change_property32(
                PropMode::REPLACE,
                w,
                AtomEnum::WM_TRANSIENT_FOR,
                AtomEnum::WINDOW,
                &[owner],
            )?
            .check()?;
            Ok(())
        };
        link(helper, parent)?;
        link(dialog, helper)?;
        let id = u64::from(dialog);
        assert_eq!(window_owner_lookup(id, Some(pid)), Owned(pid));
        assert_eq!(window_owner_lookup(id, Some(42)), Owned(42));
        assert_eq!(window_owner_lookup(id, Some(44)), Owned(43));
        assert_eq!(window_owner_lookup(id, None), Owned(43));
        assert_eq!(visibility::owner(id), Some(43));
        assert!(
            crate::os::observe::verify(cua_driver_core::os::WindowTarget::new(pid, id)).is_ok()
        );

        assert_eq!(window_owner_lookup(silent.into(), Some(pid)), Unattributed);
        assert_eq!(window_owner_lookup(silent.into(), None), Unattributed);
        link(silent, dialog)?;
        assert_eq!(window_owner_lookup(silent.into(), None), Owned(43));
        link(helper, dialog)?;
        assert_eq!(window_owner_lookup(id, Some(pid)), Owned(43));

        assert_eq!(x11_frame(id)?, ((0.0, 0.0), (64, 64)));
        conn.configure_window(dialog, &ConfigureWindowAux::new().x(12).y(21).width(91))?
            .check()?;
        assert_eq!(x11_frame(id)?, ((12.0, 21.0), (91, 64)));
        conn.destroy_window(dialog)?.check()?;
        for missing in [id, id + (1 << 32)] {
            assert_eq!(window_owner_lookup(missing, Some(pid)), NotFound);
            assert_eq!(
                x11_frame(missing)
                    .unwrap_err()
                    .downcast::<Refusal>()?
                    .code(),
                "window_not_found"
            );
        }
        Ok(())
    }

    #[test]
    fn mapped_override_redirect_popup_can_name_a_child_or_parent_owner() -> Result<()> {
        let server = Server::start(crate::test_env::Xvfb::TRUSTS_NET_WM_PID);
        let _display = crate::test_env::x11_display(&server._xvfb.display);
        let popup = server.window(None, None);
        let child = server.window(Some(7), None);
        let parent = server.window(Some(8), None);
        let conn = &server.conn;
        conn.reparent_window(child, popup, 0, 0)?.check()?;
        conn.reparent_window(popup, parent, 0, 0)?.check()?;
        let lookup = |pid| window_owner_lookup(popup.into(), Some(pid));
        assert_eq!(lookup(7), WindowOwnerLookup::Unattributed);
        assert_eq!(lookup(8), WindowOwnerLookup::Unattributed);
        conn.change_window_attributes(
            popup,
            &ChangeWindowAttributesAux::new().override_redirect(1),
        )?
        .check()?;
        assert_eq!(lookup(7), WindowOwnerLookup::Owned(7));
        assert_eq!(lookup(8), WindowOwnerLookup::Owned(8));
        conn.unmap_window(popup)?.check()?;
        assert_eq!(lookup(7), WindowOwnerLookup::Unattributed);
        Ok(())
    }

    #[tokio::test]
    async fn a_drag_must_start_inside_but_can_cross_the_window_edges() -> Result<()> {
        use crate::os::element::checked_x11_screen_points;
        let server = Server::start(&[]);
        let _display = crate::test_env::x11_display(&server._xvfb.display);
        let window = server.window(None, None);
        server
            .conn
            .configure_window(window, &ConfigureWindowAux::new().x(20).y(40))?
            .check()?;
        let id = u64::from(window);
        let mut path = [(3.5, 4.), (-10., 75.), (100., -5.)];
        checked_x11_screen_points(id, &mut path).await.unwrap();
        assert_eq!(path, [(23.5, 44.), (10., 115.), (120., 35.)]);
        for start in [(-0.1, 3.), (10., 64.), (64., 0.)] {
            let error = checked_x11_screen_points(id, &mut [start, (1., 1.)])
                .await
                .unwrap_err();
            assert!(error.is(RefusalCode::InvalidArguments));
        }
        Ok(())
    }

    #[test]
    fn the_probe_follows_display_changes() {
        use crate::test_env::{x11_display, Xvfb};
        let a = Server::start(Xvfb::TRUSTS_NET_WM_PID);
        let b = Server::start(Xvfb::TRUSTS_NET_WM_PID);
        let id = a.window(Some(10), None);
        assert_eq!(id, b.window(Some(11), None));
        for (server, pid) in [(&a, 10), (&b, 11), (&a, 10)] {
            let _display = x11_display(&server._xvfb.display);
            assert_eq!(
                window_owner_lookup(id.into(), None),
                WindowOwnerLookup::Owned(pid)
            );
        }
        let _display = crate::test_env::unreachable_x11_display();
        assert!(matches!(
            window_owner_lookup(id.into(), None),
            WindowOwnerLookup::Unavailable(_)
        ));
        assert!(!x11_frame(id.into()).unwrap_err().is::<Refusal>());
        let target = cua_driver_core::os::WindowTarget::new(std::process::id(), id.into());
        let error = crate::os::observe::verify(target)
            .err()
            .expect("unavailable display");
        assert!(error.is(RefusalCode::FacilityUnavailable));
    }

    #[test]
    fn a_probe_retries_only_connection_errors_and_only_once() {
        use std::cell::Cell;
        use x11rb::errors::ConnectionError;
        let server = Server::start(&[]);
        let _display = crate::test_env::x11_display(&server._xvfb.display);
        let attempts = Cell::new(0);
        let fail = |error: fn() -> ReplyError| {
            attempts.set(0);
            probe::<()>(42, |_, _, _| {
                attempts.set(attempts.get() + 1);
                Err(error())
            })
        };
        fn x11_error(error_kind: ErrorKind, error_code: u8) -> ReplyError {
            ReplyError::X11Error(x11rb::x11_utils::X11Error {
                error_kind,
                error_code,
                sequence: 1,
                bad_value: 42,
                minor_opcode: 0,
                major_opcode: 14,
                extension_name: None,
                request_name: Some("GetGeometry"),
            })
        }
        assert_eq!(fail(|| x11_error(ErrorKind::Window, 3)).unwrap(), None);
        assert_eq!(attempts.get(), 1);
        assert_eq!(fail(|| x11_error(ErrorKind::Drawable, 9)).unwrap(), None);
        assert_eq!(attempts.get(), 1);
        assert!(fail(|| x11_error(ErrorKind::Match, 8))
            .unwrap_err()
            .is::<ReplyError>());
        assert_eq!(attempts.get(), 1);
        assert!(fail(|| ConnectionError::UnknownError.into())
            .unwrap_err()
            .is::<ReplyError>());
        assert_eq!(attempts.get(), 2);
        assert_eq!(
            window_owner_lookup(server.root.into(), None),
            WindowOwnerLookup::Unattributed
        );
    }

    #[test]
    fn ancestry_stops_before_revisiting_a_window_or_following_a_ninth_link() {
        assert_eq!(ancestors(1, |x| Some(3 - x)).collect::<Vec<_>>(), [2]);
        assert_eq!(ancestors(0, |x| Some(x + 1)).last(), Some(8));
    }

    const ANOTHER_HOST: Option<&str> = Some("not-this-host.invalid");

    #[test]
    fn a_window_belongs_to_its_creator_whatever_pid_it_publishes() {
        let server = Server::start(&[]);
        let (conn, own) = (&server.conn, std::process::id());
        // 1 is init here; the other PID is above any the kernel gives out.
        let sandboxed = [1, 0x40_0001].map(|inner| server.window(Some(inner), None));
        let plain = server.window(Some(own), None);
        let silent = server.window(None, None);
        // A container has its own host name, but its PIDs are known here.
        let container = server.window(Some(own), ANOTHER_HOST);
        let remote = server.window(Some(1), ANOTHER_HOST);

        let owned = [sandboxed[0], sandboxed[1], plain, silent, container];
        for window in owned {
            assert!(window_belongs_to_pid_on(conn, window.into(), own));
            assert!(!window_belongs_to_pid_on(conn, window.into(), 1));
        }
        assert_eq!(OwnerResolver::new(conn).owner_pid(remote), None);
        assert_eq!(server.listed(own), owned);
        assert!(server.listed(1).is_empty());

        // Input paths look further up from a window that publishes no PID.
        assert_eq!(get_window_pid(conn, sandboxed[0]), Some(own));
        assert_eq!(get_window_pid(conn, silent), None);

        conn.destroy_window(plain).unwrap().check().unwrap();
        assert_eq!(OwnerResolver::new(conn).owner_pid(plain), None);
    }

    #[test]
    fn without_x_resource_only_a_published_pid_of_this_host_counts() {
        let server = Server::start(crate::test_env::Xvfb::TRUSTS_NET_WM_PID);
        let own = std::process::id();
        let published = server.window(Some(own), None);
        let silent = server.window(None, None);
        let remote = server.window(Some(own), ANOTHER_HOST);
        let owners = OwnerResolver::new(&server.conn);
        assert_eq!(owners.owner_pid(published), Some(own));
        assert_eq!(owners.owner_pid(silent), None);
        assert_eq!(owners.owner_pid(remote), None);
        assert_eq!(server.listed(own), [published]);
    }

    #[test]
    fn framed_clients_are_depth_first_and_stop_at_clients() {
        let found = walk_clients(&[1, 2], 1, &mut 0, &mut |ids| {
            Ok(ids
                .iter()
                .map(|id| match id {
                    1 => (vec![3], false),
                    3 => (vec![4], false),
                    4 => (vec![99], true),
                    2 => (vec![], true),
                    _ => panic!("rendering descendant visited"),
                })
                .collect())
        })
        .unwrap();
        assert_eq!(found, Some(vec![4, 2]));
        assert_eq!(client_list_property(1, &[7]), Some([7].as_slice()));
    }

    #[test]
    fn traversal_exhaustion_discards_partial_clients() {
        let mut queued = 0;
        assert_eq!(
            walk_clients(&vec![7; 1024], 1, &mut queued, &mut |ids| {
                Ok(ids.iter().map(|_| (vec![], true)).collect())
            })
            .unwrap()
            .unwrap()
            .len(),
            1024
        );
        assert_eq!(queued, 1024);
        let mut calls = 0;
        assert!(walk_clients(&vec![7; 1025], 1, &mut 0, &mut |_| {
            calls += 1;
            Ok(vec![])
        })
        .unwrap()
        .is_none());
        assert_eq!(calls, 0);
        for children in [vec![1; 1025], vec![1]] {
            let mut calls = 0;
            let result = walk_clients(&children, 1, &mut 0, &mut |ids| {
                calls += 1;
                Ok(ids.iter().map(|_| (vec![1], false)).collect())
            })
            .unwrap();
            assert_eq!(result, None);
            assert!(calls <= 8);
        }
        assert_eq!(
            walk_clients(&[1], 1, &mut 0, &mut |_| Ok(vec![(vec![], false)])).unwrap(),
            Some(vec![])
        );
    }

    #[test]
    fn no_wm_budget_exhaustion_keeps_complete_root_children() {
        let roots = vec![1, 2];
        let clients = walk_clients(&roots, 1, &mut 0, &mut |ids| {
            Ok(ids.iter().map(|_| (vec![3; 1024], false)).collect())
        })
        .unwrap();
        assert!(clients.is_none());
        let selected = clients
            .filter(|clients| !clients.is_empty())
            .unwrap_or_else(|| {
                roots
                    .iter()
                    .copied()
                    .filter(|_| fallback_window_is_listable(MapState::VIEWABLE))
                    .collect()
            });
        assert_eq!(selected, roots);
    }

    #[test]
    fn clients_require_pid_and_nonblank_title() {
        assert!(!client_has_identity(None, "browser"));
        assert!(!client_has_identity(Some(42), ""));
        assert!(!client_has_identity(Some(42), " \t"));
        assert!(client_has_identity(Some(42), "browser"));
    }

    #[test]
    fn only_normal_and_iconic_wm_states_are_clients() {
        for state in [vec![], vec![1], vec![0, 0], vec![2, 0]] {
            assert!(!valid_wm_state(&state));
        }
        assert!(valid_wm_state(&[1, 0]));
        assert!(valid_wm_state(&[3, 0]));
    }

    #[test]
    fn stale_or_reused_pid_window_owner_fails_closed() {
        assert!(window_owner_matches(Some(42), 42));
        assert!(!window_owner_matches(Some(43), 42));
        assert!(!window_owner_matches(None, 42));
    }

    #[test]
    fn untitled_windows_are_listed_only_when_the_window_manager_manages_them() {
        assert!(window_is_listable(WindowSource::ClientList, ""));
        assert!(window_is_listable(WindowSource::ClientList, "Save Changes"));
        assert!(window_is_listable(WindowSource::UnorderedClientList, ""));
        assert!(window_is_listable(
            WindowSource::RootChildren,
            "Save Changes"
        ));
        assert!(!window_is_listable(WindowSource::RootChildren, " "));
    }

    #[test]
    fn an_agent_cursor_is_never_an_app_window() {
        for title in ["Cua.AgentCursorOverlay", "Cua.AgentCursorOverlay.default"] {
            assert!(!window_is_listable(WindowSource::RootChildren, title));
        }
    }

    fn win(xid: u64, pid: Option<u32>, title: &str) -> WindowInfo {
        WindowInfo {
            xid,
            pid,
            app_name: String::new(),
            title: title.into(),
            is_on_screen: true,
            z_index: None,
            x: 0,
            y: 0,
            width: 400,
            height: 300,
        }
    }

    #[test]
    fn a_different_process_dialog_transient_to_the_target_pid_is_surfaced() {
        // GIMP-style separate-process export dialog: xid 90 belongs to pid 999
        // (not the target pid 7) but is WM_TRANSIENT_FOR the target's own
        // window (10).
        let windows = vec![
            win(10, Some(7), "GIMP"),
            win(90, Some(999), "Export Image as JPEG"),
        ];
        let cross = cross_pid_transients(7, windows, |xid| match xid {
            90 => Some(10),
            _ => None,
        });
        assert_eq!(cross.len(), 1);
        assert_eq!(cross[0].xid, 90);
        assert_eq!(cross[0].pid, Some(999));
    }

    #[test]
    fn a_transitive_transient_chain_through_another_cross_pid_window_still_resolves() {
        // xid 91 is transient-for xid 90, which is transient-for the target's
        // own window 10: both 90 and 91 should be attributed to pid 7.
        let windows = vec![
            win(10, Some(7), "LibreOffice"),
            win(90, Some(999), "Recovery helper"),
            win(91, Some(999), "Document Recovery"),
        ];
        let cross = cross_pid_transients(7, windows, |xid| match xid {
            90 => Some(10),
            91 => Some(90),
            _ => None,
        });
        let mut xids: Vec<u64> = cross.iter().map(|w| w.xid).collect();
        xids.sort();
        assert_eq!(xids, vec![90, 91]);
    }

    #[test]
    fn an_unrelated_window_of_a_totally_different_app_is_not_attributed() {
        // No transient_for relationship at all to the target's windows: this
        // must never be surfaced, no matter how similar its title/class.
        let windows = vec![win(10, Some(7), "GIMP"), win(50, Some(555), "Firefox")];
        let cross = cross_pid_transients(7, windows, |_| None);
        assert!(cross.is_empty());
    }

    #[test]
    fn a_transient_cycle_fails_closed_instead_of_looping_forever() {
        let windows = vec![win(10, Some(7), "target"), win(90, Some(999), "cyclic")];
        let cross = cross_pid_transients(7, windows, |xid| match xid {
            90 => Some(91),
            91 => Some(90),
            _ => None,
        });
        assert!(cross.is_empty());
    }

    #[test]
    fn no_own_windows_for_the_pid_yields_nothing_to_correlate_against() {
        let windows = vec![win(90, Some(999), "orphan dialog")];
        let cross = cross_pid_transients(7, windows, |xid| (xid == 90).then_some(10));
        assert!(cross.is_empty());
    }
}
