// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The focus after a launch, on a live X11 server.

use super::*;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use x11rb::{
    connection::Connection as _,
    protocol::{
        xproto::{
            AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, CreateWindowAux, EventMask,
            InputFocus, MapState, PropMode, WindowClass,
        },
        Event,
    },
    rust_connection::RustConnection,
    wrapper::ConnectionExt as _,
};

/// The root properties a window manager would keep.
#[derive(Clone, Copy)]
struct Atoms {
    active: u32,
    clients: u32,
    stacking: u32,
}

struct Server {
    conn: RustConnection,
    root: u32,
    atoms: Atoms,
    windows: Vec<u32>,
    saved: Vec<(u32, Option<Vec<u32>>)>,
}

impl Server {
    fn open() -> anyhow::Result<Self> {
        let (conn, screen) = RustConnection::connect(None)?;
        let root = conn.setup().roots[screen].root;
        let atom = |name: &str| anyhow::Ok(conn.intern_atom(false, name.as_bytes())?.reply()?.atom);
        let atoms = Atoms {
            active: atom("_NET_ACTIVE_WINDOW")?,
            clients: atom("_NET_CLIENT_LIST")?,
            stacking: atom("_NET_CLIENT_LIST_STACKING")?,
        };
        let mut server = Self {
            conn,
            root,
            atoms,
            windows: Vec::new(),
            saved: Vec::new(),
        };
        for atom in [atoms.active, atoms.clients, atoms.stacking] {
            server.saved.push((atom, server.read(atom)));
        }
        Ok(server)
    }

    /// A new, unmapped window of `pid`.
    fn window(&mut self, pid: u32) -> anyhow::Result<u32> {
        let (conn, id) = (&self.conn, self.conn.generate_id()?);
        let at = 20 + 120 * self.windows.len() as i16;
        let (depth, class) = (x11rb::COPY_DEPTH_FROM_PARENT, WindowClass::INPUT_OUTPUT);
        let aux = CreateWindowAux::new();
        conn.create_window(depth, id, self.root, at, at, 64, 64, 0, class, 0, &aux)?
            .check()?;
        let atom = conn.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
        conn.change_property32(PropMode::REPLACE, id, atom, AtomEnum::CARDINAL, &[pid])?
            .check()?;
        self.windows.push(id);
        Ok(id)
    }

    fn map(&self, window: u32) -> anyhow::Result<()> {
        self.conn.map_window(window)?.check()?;
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            let attributes = self.conn.get_window_attributes(window)?.reply()?;
            if attributes.map_state == MapState::VIEWABLE {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        anyhow::bail!("window 0x{window:x} did not become viewable within 2s");
    }

    fn read(&self, atom: u32) -> Option<Vec<u32>> {
        let ask = self
            .conn
            .get_property(false, self.root, atom, AtomEnum::ANY, 0, u32::MAX);
        let reply = ask.ok()?.reply().ok()?;
        let words = reply.value32().map(Iterator::collect);
        words.filter(|_| reply.type_ != 0)
    }

    fn set(&self, atom: u32, windows: &[u32]) -> anyhow::Result<()> {
        self.conn
            .change_property32(
                PropMode::REPLACE,
                self.root,
                atom,
                AtomEnum::WINDOW,
                windows,
            )?
            .check()?;
        Ok(())
    }

    fn focus(&self, window: u32) -> anyhow::Result<()> {
        self.conn
            .set_input_focus(InputFocus::PARENT, window, x11rb::CURRENT_TIME)?
            .check()?;
        Ok(())
    }

    fn focused(&self) -> anyhow::Result<u32> {
        Ok(self.conn.get_input_focus()?.reply()?.focus)
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        for (atom, value) in &self.saved {
            let _ = match value {
                Some(windows) => self.set(*atom, windows),
                None => self
                    .conn
                    .delete_property(self.root, *atom)
                    .map(drop)
                    .map_err(Into::into),
            };
        }
        for window in &self.windows {
            let _ = self.conn.destroy_window(*window);
        }
        let _ = self.conn.sync();
    }
}

/// A window manager that answers `_NET_ACTIVE_WINDOW` requests in the
/// properties and moves no input focus.
struct FakeEwmhWm {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<anyhow::Result<()>>>,
}

impl FakeEwmhWm {
    fn start() -> anyhow::Result<Self> {
        let server = Server::open()?;
        let events = ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY);
        server
            .conn
            .change_window_attributes(server.root, &events)?
            .check()?;
        let stop = Arc::new(AtomicBool::new(false));
        let stopped = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut server = server;
            // The test's own server puts the properties back.
            server.saved.clear();
            let atoms = server.atoms;
            while !stopped.load(Ordering::Acquire) {
                while let Some(event) = server.conn.poll_for_event()? {
                    let Event::ClientMessage(asked) = event else {
                        continue;
                    };
                    let target = asked.window;
                    if asked.type_ != atoms.active || target == 0 {
                        continue;
                    }
                    server.set(atoms.active, &[target])?;
                    let mut stack = server.read(atoms.stacking).unwrap_or_default();
                    stack.retain(|window| *window != 0 && *window != target);
                    if !stack.is_empty() {
                        stack.push(target);
                        server.set(atoms.stacking, &stack)?;
                    }
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        });
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for FakeEwmhWm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn snapshot() -> FocusSnapshot {
    FocusSnapshot::capture().expect("focus snapshot on live X11")
}

/// Give the focus back within the wait of a launch that showed no window yet,
/// and check that it went to `prior` as soon as it had moved.
async fn restored(
    server: &Server,
    focus: FocusSnapshot,
    prior: u32,
) -> anyhow::Result<FocusGuardReport> {
    let started = Instant::now();
    let report = give_focus_back(Some(focus), Some(started + FOCUS_WAIT)).await;
    let elapsed = started.elapsed();
    let report = report.expect("focus guard report");
    assert!(report.changed, "the change was not seen: {report:?}");
    assert_eq!(report.outcome(), Some("restored"), "{report:?}");
    assert_eq!(server.focused()?, prior);
    let early = Duration::from_millis(1200);
    assert!(elapsed < early, "waited on for {elapsed:?}");
    Ok(report)
}

/// An `xdg-open` handler (exo-open, gio open) whose child takes the focus
/// after the launcher exited 0. The same pid gets no exception.
#[tokio::test]
#[ignore = "requires a live X11 server (run under xvfb-run)"]
async fn a_late_focus_change_is_undone_even_for_the_same_pid() -> anyhow::Result<()> {
    let _lock = crate::test_env::x11_focus_lock().lock().await;
    let mut server = Server::open()?;
    let pid = std::process::id();
    let (prior, second) = (server.window(pid)?, server.window(pid)?);
    server.map(prior)?;
    server.map(second)?;
    server.focus(prior)?;
    let focus = snapshot();

    let thief = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(120));
        let mut server = Server::open()?;
        server.saved.clear();
        server.focus(second)
    });
    restored(&server, focus, prior).await?;
    thief.join().expect("thief")
}

/// xfwm4 with one window: `_NET_CLIENT_LIST_STACKING` has no non-zero entry
/// and only `_NET_CLIENT_LIST` names it, until a second window opens.
#[tokio::test]
#[ignore = "requires a bare live X11 server (run under xvfb-run)"]
async fn a_window_that_opens_late_is_seen_through_the_client_list() -> anyhow::Result<()> {
    let _lock = crate::test_env::x11_focus_lock().lock().await;
    let mut server = Server::open()?;
    let (atoms, pid) = (server.atoms, std::process::id());
    let (prior, second) = (server.window(pid)?, server.window(pid)?);
    server.map(prior)?;
    server.set(atoms.clients, &[0, prior])?;
    server.set(atoms.stacking, &[0])?;
    server.set(atoms.active, &[prior])?;
    server.focus(prior)?;
    let focus = snapshot();
    let _wm = FakeEwmhWm::start()?;

    let thief = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(100));
        let mut server = Server::open()?;
        server.saved.clear();
        server.map(second)?;
        server.set(atoms.clients, &[prior, second])?;
        server.set(atoms.stacking, &[prior, second])?;
        server.set(atoms.active, &[second])?;
        server.focus(second)
    });
    restored(&server, focus, prior).await?;
    thief.join().expect("thief")?;
    assert_eq!(server.read(atoms.active), Some(vec![prior]));
    assert_eq!(server.read(atoms.stacking), Some(vec![second, prior]));
    Ok(())
}

/// A warm browser that opens a tab: no user chose its window.
#[tokio::test]
#[ignore = "requires a bare live X11 server with MIT-SCREEN-SAVER (run under xvfb-run)"]
async fn an_open_window_of_another_app_that_activates_itself_is_undone() -> anyhow::Result<()> {
    let _lock = crate::test_env::x11_focus_lock().lock().await;
    let mut server = Server::open()?;
    let (atoms, pid) = (server.atoms, std::process::id());
    let other = if pid == 1 { 2 } else { pid - 1 };
    let (prior, browser) = (server.window(pid)?, server.window(other)?);
    server.map(prior)?;
    server.map(browser)?;
    server.set(atoms.clients, &[prior, browser])?;
    server.set(atoms.stacking, &[browser, prior])?;
    server.set(atoms.active, &[prior])?;
    server.focus(prior)?;
    // The idle time of a fresh Xvfb has to exceed the snapshot's age.
    std::thread::sleep(Duration::from_millis(20));
    let focus = snapshot();
    let _wm = FakeEwmhWm::start()?;

    server.set(atoms.stacking, &[prior, browser])?;
    server.set(atoms.active, &[browser])?;
    server.focus(browser)?;
    let report = restored(&server, focus, prior).await?;
    assert!(!report.user_selection, "{report:?}");
    assert_eq!(server.read(atoms.active), Some(vec![prior]));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a live X11 server (run under xvfb-run)"]
async fn the_wait_ends_with_the_deadline_of_its_action() -> anyhow::Result<()> {
    let _lock = crate::test_env::x11_focus_lock().lock().await;
    let mut server = Server::open()?;
    let prior = server.window(std::process::id())?;
    server.map(prior)?;
    server.focus(prior)?;
    let focus = snapshot();

    let action = crate::input::action::Action::new(Duration::from_millis(80));
    let until = crate::input::Request::new(&action).deadline(Duration::from_secs(5));
    let started = Instant::now();
    let report = give_focus_back(Some(focus), Some(until)).await;
    let report = report.expect("focus guard report");
    assert!(!report.changed, "{report:?}");
    assert!(started.elapsed() < Duration::from_secs(1));
    Ok(())
}
