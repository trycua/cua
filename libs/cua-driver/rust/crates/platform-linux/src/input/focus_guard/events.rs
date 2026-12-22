// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One event source per desktop generation. No pixel reads or input grabs.
//! Select on managed clients too: reparenting WMs only deliver frame events
//! on the root. FocusIn preserves a switch back between two property reads.

use super::X;
use crate::session::{self, Backend, Compositor, LinuxSession};
use crate::wayland::{self, IpcLines};
use anyhow::{bail, Context, Result};
use cua_driver_core::desktop_state::{
    filter::{Bounds, WindowFilter},
    Coverage, Event, Window,
};
use std::collections::{HashMap, HashSet};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use x11rb::connection::Connection;
use x11rb::protocol::{
    damage::{ConnectionExt as _, ReportLevel},
    xfixes::{ConnectionExt as _, CursorNotifyMask},
    xproto::{ChangeWindowAttributesAux, ConnectionExt as _, EventMask, NotifyMode},
    Event as XEvent,
};

const IDLE_WAKE: Duration = Duration::from_millis(300);
const HANDSHAKE: Duration = Duration::from_secs(2);

/// A generation has at most one event owner. Discovery only installs the
/// hook. The first authorized read or input starts it.
pub(crate) fn start() -> Result<()> {
    static THREAD: Mutex<Option<(u64, std::thread::JoinHandle<()>)>> = Mutex::new(None);
    let session = session::current();
    let generation = session.generation;
    let mut slot = THREAD.lock().unwrap_or_else(|p| p.into_inner());
    if slot
        .as_ref()
        .is_some_and(|(active, worker)| *active == generation && !worker.is_finished())
    {
        return Ok(());
    }
    let worker = std::thread::Builder::new().name("cua-desktop-events".into());
    let handle = match session.native() {
        None => {
            // The synchronous first baseline is part of the X11 focus guard.
            let source = Source::open(generation, session.backend)?;
            worker.spawn(move || supervise(&session, Subscription::X11(Some(Box::new(source)))))?
        }
        Some(
            kind @ (Compositor::Niri | Compositor::Sway | Compositor::Hyprland | Compositor::KWin),
        ) if session.unproven().is_none() => {
            worker.spawn(move || supervise(&session, Subscription::Wayland(kind)))?
        }
        _ => return Ok(()),
    };
    *slot = Some((generation, handle));
    Ok(())
}

pub(crate) fn readable(fd: RawFd) -> Result<bool> {
    let mut descriptor = libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    };
    // SAFETY: the caller owns the socket throughout this one-element poll.
    let rc = unsafe { libc::poll(&mut descriptor, 1, IDLE_WAKE.as_millis() as i32) };
    if rc < 0 {
        let error = std::io::Error::last_os_error();
        if error.kind() == std::io::ErrorKind::Interrupted {
            return Ok(false);
        }
        return Err(error.into());
    }
    Ok(rc != 0)
}

fn publish(generation: u64, event: Event) {
    session::publish_event(generation, Some(event));
}

/// A subscription has no authority until its baseline is complete. On a
/// framing error or a lost socket, drop the live state before reconnecting.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    Baseline,
    Live,
}

pub(crate) struct NativeFeed<'a> {
    phase: Phase,
    owners: HashMap<u64, u32>,
    filter: WindowFilter<u64>,
    focused: Window,
    emit: &'a mut dyn FnMut(Event),
}

impl Drop for NativeFeed<'_> {
    fn drop(&mut self) {
        self.notice(Event::Disconnected);
    }
}

impl<'a> NativeFeed<'a> {
    fn new(emit: &'a mut dyn FnMut(Event)) -> Self {
        Self {
            phase: Phase::Baseline,
            owners: HashMap::new(),
            filter: WindowFilter::default(),
            focused: Window::default(),
            emit,
        }
    }

    pub(crate) fn connected(&mut self, coverage: Coverage) {
        if self.phase == Phase::Live {
            return;
        }
        if coverage.contains(Coverage::FOCUS) {
            (self.emit)(Event::Focus(self.focused));
        }
        self.phase = Phase::Live;
        (self.emit)(Event::Connected(coverage));
    }

    pub(crate) fn notice(&mut self, event: Event) {
        if self.phase == Phase::Live {
            (self.emit)(event);
        }
    }

    pub(crate) fn focus(&mut self, id: Option<u64>) -> Result<()> {
        let next = match id {
            Some(id) => Window {
                id,
                pid: *self
                    .owners
                    .get(&id)
                    .context("focus for an unknown window")?,
            },
            None => Window::default(),
        };
        if self.focused != next {
            self.focused = next;
            self.notice(Event::Focus(next));
        }
        Ok(())
    }

    pub(crate) fn active(&mut self, id: u64, on: bool) -> Result<()> {
        if on {
            self.focus(Some(id))?;
        } else if self.focused.id == id {
            self.focus(None)?;
        }
        Ok(())
    }

    pub(crate) fn close(&mut self, id: u64) {
        if let Some(pid) = self.owners.remove(&id) {
            self.filter.record_hide(id);
            if self.focused.id == id {
                self.focused = Window::default();
            }
            self.notice(Event::Close(Window { id, pid }));
        }
    }

    pub(crate) fn observe(&mut self, window: Window, bounds: Option<Bounds>) -> Result<()> {
        let Window { id, pid } = window;
        anyhow::ensure!(id != 0, "zero native window id");
        if self.owners.get(&id).is_some_and(|owner| *owner != pid) {
            self.close(id);
        }
        self.owners.insert(id, pid);
        if !self.filter.is_known(id) {
            // niri can announce a window without layout. A later layout
            // change is geometry, not a second open.
            if bounds.is_none() {
                self.filter.remember(id, None);
                self.notice(Event::Open(window));
            } else if self.filter.record_open(id, bounds) {
                self.notice(Event::Open(window));
            }
        } else if bounds.is_some() && self.filter.record_geometry(id, bounds) {
            self.notice(Event::Configure(window));
        }
        Ok(())
    }

    fn replace(
        &mut self,
        windows: impl IntoIterator<Item = (Window, Option<Bounds>, bool)>,
    ) -> Result<()> {
        let mut missing: HashSet<_> = self.owners.keys().copied().collect();
        let mut focus = None;
        for (window, rect, focused) in windows {
            self.observe(window, rect)?;
            missing.remove(&window.id);
            if focused {
                anyhow::ensure!(
                    focus.replace(window.id).is_none(),
                    "ambiguous focus baseline"
                );
            }
        }
        for id in missing {
            self.close(id);
        }
        self.focus(focus)
    }

    /// Subscribe first. Read the baseline after the socket is listening so
    /// that rapid focus switches between two readbacks are still observed.
    fn inventory(&mut self, kind: Compositor) -> Result<()> {
        let listing = crate::inventory::list(None)?;
        // Hyprland publishes focus separately from its client inventory.
        // Join before diffing to avoid manufacturing focus-out / focus-in
        // pairs whenever a background window moves.
        let active = if kind == Compositor::Hyprland {
            let active = wayland::hyprland::focused()?.map(|(_, id)| id);
            if let Some(id) = active {
                anyhow::ensure!(
                    listing.windows.iter().any(|w| w.info.xid == id),
                    "Hyprland changed focus during enumeration"
                );
            }
            active
        } else {
            None
        };
        self.replace(listing.windows.into_iter().map(|record| {
            let w = record.info;
            let bounds = Some((w.x, w.y, w.width as i32, w.height as i32));
            (
                Window {
                    id: w.xid,
                    pid: w.pid.unwrap_or_default(),
                },
                bounds,
                record.focused.unwrap_or(active == Some(w.xid)),
            )
        }))
    }

    fn niri(&mut self, line: &[u8]) -> Result<()> {
        use wayland::niri::{IpcLayout, IpcWindow};
        fn bounds(layout: IpcLayout) -> Option<Bounds> {
            let (x, y) = layout.tile_pos_in_workspace_view?;
            Some((
                (x + layout.window_offset_in_tile.0).round() as i32,
                (y + layout.window_offset_in_tile.1).round() as i32,
                layout.window_size.0,
                layout.window_size.1,
            ))
        }
        fn row(w: IpcWindow) -> (Window, Option<Bounds>, bool) {
            (
                Window {
                    id: w.id,
                    pid: w.pid.and_then(|p| p.try_into().ok()).unwrap_or_default(),
                },
                w.layout.and_then(bounds),
                w.is_focused,
            )
        }
        let mut value: serde_json::Value = serde_json::from_slice(line)?;
        let object = value
            .as_object_mut()
            .context("invalid niri event envelope")?;
        anyhow::ensure!(object.len() == 1, "ambiguous niri event");
        if let Some(mut event) = object.remove("WindowsChanged") {
            let windows: Vec<IpcWindow> = serde_json::from_value(event["windows"].take())?;
            self.replace(windows.into_iter().map(row))?;
            self.connected(Coverage::LIFETIME | Coverage::FOCUS);
        } else if self.phase == Phase::Live {
            if let Some(event) = object.get_mut("WindowOpenedOrChanged") {
                let (window, rect, focused) = row(serde_json::from_value(event["window"].take())?);
                self.observe(window, rect)?;
                self.active(window.id, focused)?;
            } else if let Some(event) = object.get("WindowClosed") {
                self.close(event["id"].as_u64().context("invalid closed window")?);
            } else if let Some(event) = object.get("WindowFocusChanged") {
                let next = event.get("id").context("missing focus id")?;
                self.focus(serde_json::from_value(next.clone())?)?;
            } else if let Some(event) = object.get_mut("WindowLayoutsChanged") {
                let changes: Vec<(u64, IpcLayout)> =
                    serde_json::from_value(event["changes"].take())?;
                for (id, layout) in changes {
                    let pid = *self
                        .owners
                        .get(&id)
                        .context("layout for an unknown window")?;
                    self.observe(Window { id, pid }, bounds(layout))?;
                }
            }
        }
        Ok(())
    }

    fn hyprland(&mut self, line: &[u8]) -> Result<()> {
        let (topic, payload) = std::str::from_utf8(line)?
            .split_once(">>")
            .context("invalid Hyprland event")?;
        let address = || {
            u64::from_str_radix(
                payload
                    .split(',')
                    .next()
                    .unwrap_or_default()
                    .trim_start_matches("0x"),
                16,
            )
        };
        match topic {
            "activewindowv2" if payload.is_empty() || payload == "," => self.focus(None)?,
            "activewindowv2" => {
                let id = address()?;
                if id != 0 && !self.owners.contains_key(&id) {
                    self.inventory(Compositor::Hyprland)?;
                }
                self.focus((id != 0).then_some(id))?;
            }
            "closewindow" => self.close(address()?),
            "openwindow" | "movewindowv2" | "changefloatingmode" | "fullscreen" => {
                self.inventory(Compositor::Hyprland)?
            }
            _ => {}
        }
        Ok(())
    }

    fn sway(&mut self, kind: u32, bytes: &[u8]) -> Result<()> {
        const WINDOW: u32 = 0x8000_0003;
        const WORKSPACE: u32 = 0x8000_0000;
        let event: serde_json::Value = serde_json::from_slice(bytes)?;
        let change = event["change"]
            .as_str()
            .context("missing Sway event change")?;
        if kind == WORKSPACE {
            if matches!(change, "focus" | "move" | "empty") {
                self.inventory(Compositor::Sway)?;
            }
            return Ok(());
        }
        anyhow::ensure!(kind == WINDOW, "Sway subscription ended");
        if !matches!(
            change,
            "new" | "close" | "focus" | "move" | "floating" | "fullscreen_mode"
        ) {
            return Ok(());
        }
        let node = &event["container"];
        let id = node["id"].as_u64().context("Sway event has no container")?;
        if change == "close" {
            self.close(id);
            return Ok(());
        }
        let Some(pid) = node["pid"].as_u64() else {
            return self.inventory(Compositor::Sway);
        };
        let rect = &node["rect"];
        let coord = |key: &str| -> Result<i32> {
            Ok(rect[key]
                .as_i64()
                .context("invalid Sway rectangle")?
                .try_into()?)
        };
        self.observe(
            Window {
                id,
                pid: pid.try_into()?,
            },
            Some((coord("x")?, coord("y")?, coord("width")?, coord("height")?)),
        )?;
        if change == "focus" || node["focused"] == true {
            self.focus(Some(id))?;
        }
        Ok(())
    }
}

enum Subscription {
    X11(Option<Box<Source>>),
    Wayland(Compositor),
}

fn supervise(session: &LinuxSession, mut subscription: Subscription) {
    let generation = session.generation;
    let mut delay = Duration::from_millis(100);
    while session::publish_event(generation, None) {
        let mut emit = |event| publish(generation, event);
        let mut feed = NativeFeed::new(&mut emit);
        let result = match &mut subscription {
            Subscription::X11(first) => first
                .take()
                .map_or_else(
                    || Source::open(generation, session.backend),
                    |source| Ok(*source),
                )
                .and_then(|source| {
                    feed.phase = Phase::Live;
                    source.run()
                }),
            Subscription::Wayland(Compositor::Sway) => sway_events(session, &mut feed),
            Subscription::Wayland(kind @ (Compositor::Niri | Compositor::Hyprland)) => {
                line_events(session, *kind, &mut feed)
            }
            Subscription::Wayland(Compositor::KWin) => {
                wayland::kwin_capture::events(session, &mut feed)
            }
            _ => return,
        };
        if feed.phase == Phase::Live {
            delay = Duration::from_millis(100);
        }
        drop(feed);
        if let Err(error) = result {
            tracing::debug!(backend=?session.backend,compositor=?session.compositor,%error,"desktop event stream unavailable");
        }
        if !session::publish_event(generation, None) {
            return;
        }
        std::thread::sleep(delay);
        delay = (delay * 2).min(Duration::from_secs(4));
    }
}

fn sway_events(session: &LinuxSession, feed: &mut NativeFeed<'_>) -> Result<()> {
    let mut stream = wayland::sway_ipc::subscribe(session)?;
    feed.inventory(Compositor::Sway)?;
    // The window stream includes some floating moves. It cannot promise
    // every layout change, so geometry waiters retain a timed readback.
    feed.connected(Coverage::FOCUS | Coverage::LIFETIME);
    while session::publish_event(session.generation, None) {
        if readable(stream.as_raw_fd())? {
            let (kind, bytes) = wayland::sway_ipc::read_message(&mut stream)?;
            feed.sway(kind, &bytes)?;
        }
    }
    Ok(())
}

fn line_events(session: &LinuxSession, kind: Compositor, feed: &mut NativeFeed<'_>) -> Result<()> {
    use std::io::Write;
    let until = Instant::now() + HANDSHAKE;
    let mut lines = match kind {
        Compositor::Niri => {
            let mut socket = session.connect_ipc(kind, HANDSHAKE)?;
            socket.set_write_timeout(Some(HANDSHAKE))?;
            socket.write_all(b"\"EventStream\"\n")?;
            let mut lines = IpcLines::new(socket);
            let reply = lines.next(until)?.context("niri subscription timed out")?;
            let ack: serde_json::Value = serde_json::from_slice(&reply)?;
            anyhow::ensure!(
                ack["Ok"] == "Handled",
                "niri declined the event subscription"
            );
            lines
        }
        Compositor::Hyprland => {
            let path = session
                .endpoints
                .hyprland_dir()
                .context("missing event directory")?
                .join(".socket2.sock");
            let socket = session.connect_peer(path, HANDSHAKE)?;
            feed.inventory(kind)?;
            feed.connected(Coverage::FOCUS | Coverage::LIFETIME);
            IpcLines::new(socket)
        }
        _ => bail!("unsupported event protocol"),
    };
    while session::publish_event(session.generation, None) {
        anyhow::ensure!(
            feed.phase == Phase::Live || Instant::now() < until,
            "missing event baseline"
        );
        let Some(line) = lines.next(Instant::now() + IDLE_WAKE)? else {
            continue;
        };
        if kind == Compositor::Niri {
            feed.niri(&line)?;
        } else {
            feed.hyprland(&line)?;
        }
    }
    Ok(())
}

struct Source {
    generation: u64,
    x: X,
    clients: HashMap<u32, (Window, Option<u32>)>,
    list: u32,
    wm_state: u32,
    modal: u32,
    damage: bool,
    coverage: Coverage,
}

impl Source {
    fn open(generation: u64, backend: Backend) -> Result<Self> {
        let x = X::open()?;
        let c = &x.conn;
        c.change_window_attributes(
            x.root,
            &ChangeWindowAttributesAux::new()
                .event_mask(EventMask::PROPERTY_CHANGE | EventMask::SUBSTRUCTURE_NOTIFY),
        )?
        .check()?;
        let mut coverage = if backend == Backend::X11 {
            Coverage::STRUCTURE
        } else {
            Coverage::WINDOWS
        };
        // XWayland cannot report a cursor or focus change over native
        // surfaces. Advertising either would suppress required readback.
        if backend == Backend::X11
            && c.xfixes_query_version(2, 0)
                .is_ok_and(|cookie| cookie.reply().is_ok())
        {
            coverage |= Coverage::CURSOR;
            c.xfixes_select_cursor_input(x.root, CursorNotifyMask::DISPLAY_CURSOR)?
                .check()?;
        }
        let atom = |name: &[u8]| -> Result<u32> { Ok(c.intern_atom(false, name)?.reply()?.atom) };
        let mut source = Self {
            generation,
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
        publish(self.generation, Event::Focus(focus.unwrap_or_default()));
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
            publish(self.generation, Event::Close(*window));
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
            publish(
                self.generation,
                if self.is_modal(id) {
                    Event::Modal(window)
                } else {
                    Event::Open(window)
                },
            );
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
        publish(self.generation, Event::Connected(self.coverage));
        while session::publish_event(self.generation, None) {
            let Some(incoming) = self.x.conn.poll_for_event()? else {
                readable(self.x.conn.stream().as_raw_fd())?;
                continue;
            };
            let event = match incoming {
                XEvent::PropertyNotify(e) if e.window == self.x.root => {
                    if e.atom == self.list {
                        self.refresh()?;
                        publish(self.generation, Event::WindowList);
                    } else if e.atom == self.x.atoms.net_active_window {
                        self.focus();
                    } else if e.atom == self.x.atoms.net_client_list_stacking {
                        publish(self.generation, Event::WindowList);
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
                            publish(self.generation, Event::Close(*w));
                            w.pid = pid;
                            publish(self.generation, Event::Open(*w));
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
            publish(self.generation, event);
        }
        Ok(())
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
    use super::*;
    use cua_driver_core::desktop_state::DesktopState;

    const A: Window = Window { id: 10, pid: 44 };
    const B: Window = Window { id: 11, pid: 44 };
    const PARTIAL: Coverage = Coverage::LIFETIME.union(Coverage::FOCUS);
    const WINDOW: u32 = 0x8000_0003;

    #[test]
    fn niri_advertises_only_a_live_baseline_and_reconnects_after_invalid_focus() {
        let state = DesktopState::default();
        let mut publish = |e| state.publish(e);
        {
            let mut feed = NativeFeed::new(&mut publish);
            feed.niri(br#"{"WorkspacesChanged":{"workspaces":[]}}"#)
                .unwrap();
            assert_eq!(state.snapshot().sequence, 0);
            feed.niri(br#"{"WindowsChanged":{"windows":[{"id":10,"pid":44,"is_focused":true},{"id":11,"pid":44,"is_focused":false}]}}"#).unwrap();
            let baseline = state.snapshot();
            assert_eq!(baseline.coverage, PARTIAL);
            assert_eq!(baseline.focus, Some(A));
            assert!(!baseline
                .coverage
                .intersects(Coverage::MENU | Coverage::GEOMETRY));
            for _ in 0..600 {
                feed.niri(br#"{"WindowOpenedOrChanged":{"window":{"id":11,"pid":44,"title":"busy","is_focused":false}}}"#).unwrap();
            }
            assert_eq!(state.snapshot(), baseline);
            feed.niri(br#"{"WindowFocusChanged":{"id":11}}"#).unwrap();
            assert_eq!(state.snapshot().focus, Some(B));
            let before_move = state.snapshot().epoch;
            let moved = br#"{"WindowLayoutsChanged":{"changes":[[11,{"tile_size":[800,600],"window_size":[790,590],"tile_pos_in_workspace_view":[12,20],"window_offset_in_tile":[5,5]}]]}}"#;
            feed.niri(moved).unwrap();
            let epoch = state.snapshot().epoch;
            assert!(epoch > before_move);
            feed.niri(moved).unwrap();
            assert_eq!(state.snapshot().epoch, epoch);
            feed.niri(br#"{"WindowClosed":{"id":11}}"#).unwrap();
            assert_eq!(state.snapshot().focus, None);
            assert!(feed.niri(br#"{"WindowFocusChanged":{"id":11}}"#).is_err());
        }
        let lost = state.snapshot();
        assert!(lost.coverage.is_empty());
        let mut replacement = NativeFeed::new(&mut publish);
        replacement
            .niri(br#"{"WindowsChanged":{"windows":[]}}"#)
            .unwrap();
        assert_eq!(state.snapshot().coverage, PARTIAL);
        assert!(state.snapshot().epoch > lost.epoch);
    }

    #[test]
    fn sway_and_hyprland_keep_transient_switches_and_ignore_title_churn() {
        let mut events = Vec::new();
        let rect = Some((-50, 50, 600, 480));
        {
            let mut emit = |e| events.push(e);
            let mut feed = NativeFeed::new(&mut emit);
            feed.replace([(A, rect, true), (B, rect, false)]).unwrap();
            feed.connected(PARTIAL);
            feed.sway(WINDOW, br#"{"change":"title","container":{"id":10}}"#)
                .unwrap();
            feed.sway(WINDOW,br#"{"change":"focus","container":{"id":11,"pid":44,"rect":{"x":-50,"y":50,"width":600,"height":480}}}"#).unwrap();
            feed.sway(WINDOW,br#"{"change":"focus","container":{"id":10,"pid":44,"rect":{"x":-50,"y":50,"width":600,"height":480}}}"#).unwrap();
            feed.hyprland(b"windowtitlev2>>a,changed").unwrap();
            feed.hyprland(b"activewindowv2>>b").unwrap();
            feed.hyprland(b"activewindowv2>>0xa").unwrap();
            feed.hyprland(b"closewindow>>b").unwrap();
            assert!(feed.sway(0x80000006, br#"{"change":"exit"}"#).is_err());
        }
        assert_eq!(
            events,
            [
                Event::Focus(A),
                Event::Connected(PARTIAL),
                Event::Focus(B),
                Event::Focus(A),
                Event::Focus(B),
                Event::Focus(A),
                Event::Close(B),
                Event::Disconnected
            ]
        );
    }

    #[test]
    fn plasma_active_edges_and_reused_ids_are_not_suppressed() {
        let state = DesktopState::default();
        let mut publish = |e| state.publish(e);
        let mut feed = NativeFeed::new(&mut publish);
        feed.observe(A, None).unwrap();
        feed.observe(B, None).unwrap();
        feed.active(A.id, true).unwrap();
        feed.connected(Coverage::WINDOWS | Coverage::FOCUS);
        feed.active(B.id, true).unwrap();
        // The old window's deactivation may follow the new activation.
        feed.active(A.id, false).unwrap();
        assert_eq!(state.snapshot().focus, Some(B));
        let replacement = Window { id: B.id, pid: 89 };
        feed.observe(replacement, None).unwrap();
        assert_eq!(state.snapshot().focus, None);
        feed.active(replacement.id, true).unwrap();
        assert_eq!(state.snapshot().focus, Some(replacement));
    }

    #[test]
    fn filters_gtk_xdnd_tiny_and_offscreen_helpers() {
        assert!(is_tiny_or_offscreen_geometry(-99, -99, 1, 1));
        assert!(is_tiny_or_offscreen_geometry(100, 100, 1, 1));
        assert!(is_tiny_or_offscreen_geometry(-50, 20, 40, 40));
        assert!(!is_tiny_or_offscreen_geometry(380, 100, 32, 32));
        assert!(!is_tiny_or_offscreen_geometry(41, 62, 760, 540));
    }
}
