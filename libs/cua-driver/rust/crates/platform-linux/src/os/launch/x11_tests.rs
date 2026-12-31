// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The focus after a launch, on a live X11 server.

use super::*;
use crate::{proc_fs::is_process_live, test_env};
use cua_driver_core::wire::Operation;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::{env, fs, path::PathBuf};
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
    state: u32,
    below: u32,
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
            state: atom("_NET_WM_STATE")?,
            below: atom("_NET_WM_STATE_BELOW")?,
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

    /// A new, unmapped window that says it is of `pid`.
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
        self.property(self.root, atom)
    }

    fn property(&self, window: u32, atom: u32) -> Option<Vec<u32>> {
        let ask = self
            .conn
            .get_property(false, window, atom, AtomEnum::ANY, 0, u32::MAX);
        let reply = ask.ok()?.reply().ok()?;
        let words = reply.value32().map(Iterator::collect);
        words.filter(|_| reply.type_ != 0)
    }

    fn expect_property(&self, window: u32, atom: u32, expected: Option<Vec<u32>>) {
        let deadline = Instant::now() + Duration::from_secs(2);
        while self.property(window, atom) != expected {
            assert!(
                Instant::now() < deadline,
                "window {window} property {atom} expected {expected:?}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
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
            let mut below = HashSet::new();
            while !stopped.load(Ordering::Acquire) {
                while let Some(event) = server.conn.poll_for_event()? {
                    let Event::ClientMessage(asked) = event else {
                        continue;
                    };
                    let target = asked.window;
                    if asked.type_ == atoms.state && asked.data.as_data32()[1] == atoms.below {
                        // Only a published client or an explicit ADD has
                        // informed this WM of the temporary layer.
                        if asked.data.as_data32()[0] == 1 {
                            below.insert(target);
                        } else if below.remove(&target)
                            || server
                                .read(atoms.clients)
                                .is_some_and(|ids| ids.contains(&target))
                        {
                            server.conn.delete_property(target, atoms.state)?.check()?;
                        }
                        continue;
                    }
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
fn restored(
    server: &Server,
    focus: FocusSnapshot,
    prior: u32,
    pid: Option<u32>,
) -> anyhow::Result<FocusGuardReport> {
    let started = Instant::now();
    let report = give_focus_back(Some(focus), pid, Some(started + FOCUS_WAIT));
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
    restored(&server, focus, prior, Some(pid))?;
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
        // A desktop opener can exit successfully almost a second before
        // its handler appears in the client list.
        std::thread::sleep(Duration::from_millis(890));
        let mut server = Server::open()?;
        server.saved.clear();
        server.map(second)?;
        server.set(atoms.clients, &[prior, second])?;
        server.set(atoms.stacking, &[prior, second])?;
        server.set(atoms.active, &[second])?;
        server.focus(second)
    });
    restored(&server, focus, prior, None)?;
    thief.join().expect("thief")?;
    assert_eq!(server.read(atoms.active), Some(vec![prior]));
    assert_eq!(server.read(atoms.stacking), Some(vec![second, prior]));
    Ok(())
}

/// A warm browser that opens a tab: no user chose its window.
#[tokio::test]
#[ignore = "starts its own Xvfb"]
async fn an_open_window_of_another_app_that_activates_itself_is_undone() -> anyhow::Result<()> {
    const TEST: &str =
        "os::launch::x11_tests::an_open_window_of_another_app_that_activates_itself_is_undone";
    // One client plays both apps.
    if !test_env::has_own_xvfb(TEST, test_env::Xvfb::TRUSTS_NET_WM_PID) {
        return Ok(());
    }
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
    let report = restored(&server, focus, prior, Some(other))?;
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
    let report = give_focus_back(Some(focus), None, Some(until));
    let report = report.expect("focus guard report");
    assert!(!report.changed, "{report:?}");
    assert!(started.elapsed() < Duration::from_secs(1));
    Ok(())
}

fn run_on_display(test: &str, exec: &str) -> anyhow::Result<()> {
    let dir = tempfile::tempdir()?;
    let mut child = super::tests::xdg_child(test, dir.path(), exec);
    child.arg("--ignored").env("DISPLAY", env::var("DISPLAY")?);
    if let Some(auth) = env::var_os("XAUTHORITY") {
        child.env("XAUTHORITY", auth);
    }
    test_env::assert_passes(&mut child);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a bare live X11 server (run under xvfb-run)"]
async fn a_browser_tab_does_not_claim_an_existing_window_or_an_exited_pid() -> anyhow::Result<()> {
    const TEST: &str =
        "os::launch::x11_tests::a_browser_tab_does_not_claim_an_existing_window_or_an_exited_pid";
    let _lock = test_env::x11_focus_lock().lock().await;
    if env::var_os("CUA_TEST_CHILD").is_none() {
        return run_on_display(TEST, "reader %F");
    }
    let mut server = Server::open()?;
    let (atoms, pid) = (server.atoms, std::process::id());
    let prior = server.window(pid)?;
    server
        .conn
        .change_property8(
            PropMode::REPLACE,
            prior,
            AtomEnum::WM_CLASS,
            AtomEnum::STRING,
            b"web\0web\0",
        )?
        .check()?;
    server.map(prior)?;
    for atom in [atoms.clients, atoms.stacking, atoms.active] {
        server.set(atom, &[prior])?;
    }
    server.focus(prior)?;
    let urls = ["http://example.org/a", "https://example.org/b?x=1&y=2"];
    let response = crate::registry::State::new()
        .tool(Operation::Launch)
        .invoke(serde_json::json!({"urls": urls}))
        .await;
    assert_ne!(response.is_error, Some(true), "{response:?}");
    let app = response.structured_content.unwrap();
    assert_eq!(app["name"], "Bound Browser");
    assert!(app["pid"].is_null());
    assert_eq!(app["windows"], serde_json::json!([]));
    assert_eq!(app["launch_state"]["window_ready"], false);
    let home = PathBuf::from(env::var_os("HOME").unwrap());
    assert_eq!(
        fs::read_to_string(home.join("web-opened"))?,
        format!("{}\n{}\n", urls[0], urls[1])
    );
    assert_eq!(server.focused()?, prior);
    Ok(())
}

/// Re-run this test as the desktop entry's executable. Its own X connection,
/// PID and argument receipt are independent of the driver's launch response.
#[tokio::test]
#[ignore = "requires a bare X11 server with X-Resource and MIT-SCREEN-SAVER (run under xvfb-run)"]
async fn a_delayed_file_handler_is_tracked_and_gives_focus_back() -> anyhow::Result<()> {
    const TEST: &str =
        "os::launch::x11_tests::a_delayed_file_handler_is_tracked_and_gives_focus_back";
    let _lock = test_env::x11_focus_lock().lock().await;
    if env::var_os("CUA_TEST_CHILD").is_none() {
        let exe = env::current_exe()?;
        let exec = format!(r#""{}" --ignored --exact {TEST} handler %f"#, exe.display());
        return run_on_display(TEST, &exec);
    }

    let home = PathBuf::from(env::var_os("HOME").unwrap());
    let file = home.join("archive access.log");
    let receipt = home.join("receipt");
    let mut server = Server::open()?;
    let (atoms, pid) = (server.atoms, std::process::id());
    if env::args().any(|arg| arg == "handler") {
        assert_eq!(env::args_os().next_back().unwrap(), file);
        server.saved.clear();
        let prior = server.focused()?;
        // Later even than the bounded fallback watch. The PID watch must
        // still be armed when this process maps and takes the keyboard.
        std::thread::sleep(FOCUS_WAIT + Duration::from_millis(150));
        let atom = |name: &[u8]| anyhow::Ok(server.conn.intern_atom(false, name)?.reply()?.atom);
        let time = atom(b"_NET_WM_USER_TIME")?;
        let time_window = atom(b"_NET_WM_USER_TIME_WINDOW")?;
        // Publish an explicit user time on one window before the event
        // subscriber can see it. Only the unstamped window needs a hint.
        server.conn.grab_server()?.check()?;
        let stamped = server.window(pid)?;
        server
            .conn
            .change_property32(PropMode::REPLACE, stamped, time, AtomEnum::CARDINAL, &[42])?
            .check()?;
        // This other toplevel will never map. Its pointer into a different
        // client's window must be ignored, and its below hint withdrawn.
        let pending = server.window(pid)?;
        server
            .conn
            .change_property32(
                PropMode::REPLACE,
                pending,
                time_window,
                AtomEnum::WINDOW,
                &[prior],
            )?
            .check()?;
        let reparented = server.window(pid)?;
        let window = server.window(pid)?;
        // Like GTK on xfwm4, store the user time on a separate child.
        let conn = &server.conn;
        let aux = conn.generate_id()?;
        conn.create_window(
            0,
            aux,
            window,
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
        conn.change_property32(
            PropMode::REPLACE,
            window,
            time_window,
            AtomEnum::WINDOW,
            &[aux],
        )?
        .check()?;
        server.conn.ungrab_server()?.check()?;
        server.expect_property(aux, time, Some(vec![0]));
        assert_eq!(server.property(window, time), Some(vec![0]));
        assert_eq!(server.property(stamped, time), Some(vec![42]));
        assert_eq!(server.property(prior, time), None);
        assert_eq!(
            server.property(pending, atoms.state),
            Some(vec![atoms.below])
        );
        for id in [reparented, window] {
            server.expect_property(id, atoms.state, Some(vec![atoms.below]));
            // GTK clears its state once between realization and mapping.
            conn.delete_property(id, atoms.state)?.check()?;
            server.expect_property(id, atoms.state, Some(vec![atoms.below]));
        }
        // Reparenting can precede publication in the client list. This
        // WM sampled the cleared state and ignores a redundant REMOVE.
        conn.reparent_window(reparented, stamped, 0, 0)?.check()?;
        server.expect_property(reparented, atoms.state, None);
        // A WM that ignores the hint must still get a verified handback.
        server.map(window)?;
        server.conn.grab_server()?.check()?;
        server.set(atoms.clients, &[prior, window])?;
        server.set(atoms.stacking, &[prior, window])?;
        server.set(atoms.active, &[window])?;
        server.focus(window)?;
        assert_eq!(server.focused()?, window);
        fs::write(receipt, format!("{pid} {window} {pending}"))?;
        server.conn.ungrab_server()?.check()?;
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline && !home.join("done").exists() {
            std::thread::sleep(Duration::from_millis(20));
        }
        return Ok(());
    }

    let prior = server.window(pid)?;
    server.map(prior)?;
    for atom in [atoms.clients, atoms.stacking, atoms.active] {
        server.set(atom, &[prior])?;
    }
    server.focus(prior)?;
    let _wm = FakeEwmhWm::start()?;
    let supported = server
        .conn
        .intern_atom(false, b"_NET_SUPPORTED")?
        .reply()?
        .atom;
    assert!(server.read(supported).is_none(), "expected a bare X server");
    server.saved.push((supported, None));
    server
        .conn
        .change_property32(
            PropMode::REPLACE,
            server.root,
            supported,
            AtomEnum::ATOM,
            &[atoms.below],
        )?
        .check()?;
    let url = url::Url::from_file_path(file).unwrap().to_string();
    let response = crate::registry::State::new()
        .tool(Operation::Launch)
        .invoke(serde_json::json!({"urls": [url]}))
        .await;
    assert_ne!(response.is_error, Some(true), "{response:?}");
    let app = response.structured_content.unwrap();
    let owner = app["pid"].as_u64().expect("tracked handler pid") as u32;
    let window = app["windows"][0]["window_id"].as_u64().unwrap() as u32;
    let claimed = fs::read_to_string(receipt)?;
    let pending: u32 = claimed
        .strip_prefix(&format!("{owner} {window} "))
        .expect("handler PID and XID")
        .parse()?;
    assert!(is_process_live(owner));
    assert_eq!(app["name"], "Log Reader");
    assert_eq!(app["bundle_id"], "log");
    assert_eq!(app["launch_state"]["window_ready"], true);
    assert_eq!(app["launch_state"]["process_running"], true);
    assert!(!home.join("opened").exists(), "xdg-open ran");
    assert_eq!(server.focused()?, prior);
    assert_eq!(server.read(atoms.active), Some(vec![prior]));
    assert_eq!(server.read(atoms.stacking), Some(vec![window, prior]));
    server.expect_property(window, atoms.state, None);
    server.expect_property(pending, atoms.state, None);
    fs::write(home.join("done"), "")?;
    let deadline = Instant::now() + Duration::from_secs(3);
    while is_process_live(owner) {
        assert!(Instant::now() < deadline, "handler did not exit");
        std::thread::sleep(Duration::from_millis(10));
    }
    Ok(())
}
