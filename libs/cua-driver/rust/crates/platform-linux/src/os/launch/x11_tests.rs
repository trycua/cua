// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The focus after a launch, on a live X11 server.

use super::*;

fn wait_for_window_viewable(
    conn: &x11rb::rust_connection::RustConnection,
    window: x11rb::protocol::xproto::Window,
) -> anyhow::Result<()> {
    use x11rb::protocol::xproto::{ConnectionExt as _, MapState};
    let deadline = Instant::now() + Duration::from_secs(2);
    while Instant::now() < deadline {
        if conn.get_window_attributes(window)?.reply()?.map_state == MapState::VIEWABLE {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    anyhow::bail!("window 0x{window:x} did not become viewable within 2s");
}

fn create_test_window(
    conn: &x11rb::rust_connection::RustConnection,
    root: x11rb::protocol::xproto::Window,
    pos: i16,
    pid: Option<u32>,
) -> anyhow::Result<x11rb::protocol::xproto::Window> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{
        AtomEnum, ConnectionExt as _, CreateWindowAux, PropMode, WindowClass,
    };
    use x11rb::wrapper::ConnectionExt as _;
    let id = conn.generate_id()?;
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        id,
        root,
        pos,
        pos,
        64,
        64,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new(),
    )?
    .check()?;
    if let Some(pid) = pid {
        let pid_atom = conn.intern_atom(false, b"_NET_WM_PID")?.reply()?.atom;
        conn.change_property32(PropMode::REPLACE, id, pid_atom, AtomEnum::CARDINAL, &[pid])?
            .check()?;
    }
    Ok(id)
}

fn read_window_prop32(
    conn: &x11rb::rust_connection::RustConnection,
    window: x11rb::protocol::xproto::Window,
    atom: u32,
) -> Option<Vec<u32>> {
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _};
    let reply = conn
        .get_property(false, window, atom, AtomEnum::ANY, 0, u32::MAX)
        .ok()?
        .reply()
        .ok()?;
    (reply.type_ != 0 && reply.format == 32)
        .then(|| reply.value32().map(Iterator::collect))
        .flatten()
}

struct RootPropertyGuard {
    root: x11rb::protocol::xproto::Window,
    saved: Vec<(u32, Option<Vec<u32>>)>,
}

impl RootPropertyGuard {
    fn capture(
        conn: &x11rb::rust_connection::RustConnection,
        root: x11rb::protocol::xproto::Window,
        atoms: &[u32],
    ) -> Self {
        let saved = atoms
            .iter()
            .copied()
            .map(|atom| (atom, read_window_prop32(conn, root, atom)))
            .collect();
        Self { root, saved }
    }
}

impl Drop for RootPropertyGuard {
    fn drop(&mut self) {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, PropMode};
        use x11rb::wrapper::ConnectionExt as _;
        if let Ok((conn, _)) = x11rb::rust_connection::RustConnection::connect(None) {
            for (atom, value) in &self.saved {
                match value {
                    Some(values) => {
                        let _ = conn.change_property32(
                            PropMode::REPLACE,
                            self.root,
                            *atom,
                            AtomEnum::WINDOW,
                            values,
                        );
                    }
                    None => {
                        let _ = conn.delete_property(self.root, *atom);
                    }
                }
            }
            let _ = conn.flush();
        }
    }
}

struct FakeEwmhWm {
    stop: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl FakeEwmhWm {
    fn start(
        root: x11rb::protocol::xproto::Window,
        active_atom: u32,
        stacking_atom: u32,
    ) -> anyhow::Result<Self> {
        use x11rb::connection::Connection as _;
        use x11rb::protocol::xproto::{
            AtomEnum, ChangeWindowAttributesAux, ConnectionExt as _, EventMask, PropMode,
        };
        use x11rb::protocol::Event;
        use x11rb::rust_connection::RustConnection;
        use x11rb::wrapper::ConnectionExt as _;

        let (conn, _) = RustConnection::connect(None)?;
        conn.change_window_attributes(
            root,
            &ChangeWindowAttributesAux::new().event_mask(EventMask::SUBSTRUCTURE_NOTIFY),
        )?
        .check()?;
        let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_flag = std::sync::Arc::clone(&stop);
        let handle = std::thread::Builder::new()
            .name("cua-test-fake-wm".into())
            .spawn(move || {
                while !stop_flag.load(std::sync::atomic::Ordering::Acquire) {
                    loop {
                        match conn.poll_for_event() {
                            Ok(Some(Event::ClientMessage(msg)))
                                if msg.type_ == active_atom && msg.window != 0 =>
                            {
                                let target = msg.window;
                                let _ = conn.change_property32(
                                    PropMode::REPLACE,
                                    root,
                                    active_atom,
                                    AtomEnum::WINDOW,
                                    &[target],
                                );
                                if let Some(mut stack) =
                                    read_window_prop32(&conn, root, stacking_atom)
                                {
                                    stack.retain(|&w| w != 0 && w != target);
                                    if !stack.is_empty() {
                                        stack.push(target);
                                        let _ = conn.change_property32(
                                            PropMode::REPLACE,
                                            root,
                                            stacking_atom,
                                            AtomEnum::WINDOW,
                                            &stack,
                                        );
                                    }
                                }
                                let _ = conn.flush();
                            }
                            Ok(Some(_)) => {}
                            Ok(None) => break,
                            Err(_) => return,
                        }
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            })?;
        Ok(Self {
            stop,
            handle: Some(handle),
        })
    }
}

impl Drop for FakeEwmhWm {
    fn drop(&mut self) {
        self.stop.store(true, std::sync::atomic::Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[tokio::test]
#[ignore = "requires a live X11 server (run under xvfb-run)"]
async fn restore_launch_focus_restores_prior_window_even_for_same_pid() -> anyhow::Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};
    use x11rb::rust_connection::RustConnection;

    let _lock = crate::test_env::x11_focus_lock().lock().await;

    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let pid = std::process::id();
    let prior = create_test_window(&conn, root, 20, Some(pid))?;
    let second = create_test_window(&conn, root, 140, Some(pid))?;
    for id in [prior, second] {
        conn.map_window(id)?.check()?;
        wait_for_window_viewable(&conn, id)?;
    }
    conn.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)?
        .check()?;
    assert_eq!(conn.get_input_focus()?.reply()?.focus, prior);

    let snapshot = crate::input::FocusSnapshot::capture().expect("focus snapshot on live X11");

    conn.set_input_focus(InputFocus::PARENT, second, x11rb::CURRENT_TIME)?
        .check()?;
    assert_eq!(conn.get_input_focus()?.reply()?.focus, second);

    let report = give_focus_back(Some(snapshot), None)
        .await
        .expect("focus guard report");
    let restored_focus = conn.get_input_focus()?.reply()?.focus;
    let _ = conn.destroy_window(second);
    let _ = conn.destroy_window(prior);
    let _ = conn.flush();

    assert!(report.changed, "expected focus change to be detected");
    assert!(report.restored, "expected focus to be restored: {report:?}");
    assert_eq!(report.outcome(), Some("restored"));
    assert_eq!(restored_focus, prior);
    Ok(())
}

#[tokio::test]
#[ignore = "requires a live X11 server (run under xvfb-run)"]
async fn restore_launch_focus_waits_for_async_focus_change_on_x11() -> anyhow::Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};
    use x11rb::rust_connection::RustConnection;

    let _lock = crate::test_env::x11_focus_lock().lock().await;
    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let prior = create_test_window(&conn, root, 20, None)?;
    let second = create_test_window(&conn, root, 140, None)?;
    for id in [prior, second] {
        conn.map_window(id)?.check()?;
        wait_for_window_viewable(&conn, id)?;
    }
    conn.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)?
        .check()?;
    let snapshot = crate::input::FocusSnapshot::capture().expect("focus snapshot on live X11");

    // Simulate an async `xdg-open` handler (e.g. exo-open / gio open) whose
    // child steals focus after the launcher process has already exited 0.
    let stealer = std::thread::spawn(move || -> anyhow::Result<()> {
        std::thread::sleep(Duration::from_millis(120));
        let (conn, _) = RustConnection::connect(None)?;
        conn.set_input_focus(InputFocus::PARENT, second, x11rb::CURRENT_TIME)?
            .check()?;
        Ok(())
    });

    let started = Instant::now();
    let report = give_focus_back(Some(snapshot), Some(Instant::now() + FOCUS_WAIT))
        .await
        .expect("focus guard report");
    let elapsed = started.elapsed();
    stealer.join().expect("stealer thread")?;

    let restored_focus = conn.get_input_focus()?.reply()?.focus;
    let _ = conn.destroy_window(second);
    let _ = conn.destroy_window(prior);
    let _ = conn.flush();

    assert!(
        report.changed,
        "expected delayed focus steal to be detected"
    );
    assert!(report.restored, "expected focus to be restored: {report:?}");
    assert_eq!(report.outcome(), Some("restored"));
    assert_eq!(restored_focus, prior);
    assert!(
        elapsed < Duration::from_millis(1200),
        "expected early exit once focus moved, took {elapsed:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a bare live X11 server (run under xvfb-run)"]
async fn restore_launch_focus_handles_client_list_fallback_to_stacking_publication(
) -> anyhow::Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, InputFocus, PropMode};
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    let _lock = crate::test_env::x11_focus_lock().lock().await;
    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let active_atom = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
        .reply()?
        .atom;
    let list_atom = conn.intern_atom(false, b"_NET_CLIENT_LIST")?.reply()?.atom;
    let stacking_atom = conn
        .intern_atom(false, b"_NET_CLIENT_LIST_STACKING")?
        .reply()?
        .atom;
    let _props = RootPropertyGuard::capture(&conn, root, &[active_atom, list_atom, stacking_atom]);

    let prior = create_test_window(&conn, root, 20, Some(std::process::id()))?;
    let second = create_test_window(&conn, root, 140, Some(std::process::id()))?;
    conn.map_window(prior)?.check()?;
    wait_for_window_viewable(&conn, prior)?;

    // Mimic single-window xfwm4 where `_NET_CLIENT_LIST_STACKING` carries
    // no non-zero entries (`[0]`) and only `_NET_CLIENT_LIST` names `prior`.
    conn.change_property32(
        PropMode::REPLACE,
        root,
        list_atom,
        AtomEnum::WINDOW,
        &[0, prior],
    )?
    .check()?;
    conn.change_property32(
        PropMode::REPLACE,
        root,
        stacking_atom,
        AtomEnum::WINDOW,
        &[0],
    )?
    .check()?;
    conn.change_property32(
        PropMode::REPLACE,
        root,
        active_atom,
        AtomEnum::WINDOW,
        &[prior],
    )?
    .check()?;
    conn.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)?
        .check()?;

    let snapshot = crate::input::FocusSnapshot::capture().expect("focus snapshot on live X11");
    let _wm = FakeEwmhWm::start(root, active_atom, stacking_atom)?;

    let stealer = std::thread::spawn(move || -> anyhow::Result<()> {
        std::thread::sleep(Duration::from_millis(100));
        let (conn, _) = RustConnection::connect(None)?;
        conn.map_window(second)?.check()?;
        wait_for_window_viewable(&conn, second)?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            list_atom,
            AtomEnum::WINDOW,
            &[prior, second],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            stacking_atom,
            AtomEnum::WINDOW,
            &[prior, second],
        )?;
        conn.change_property32(
            PropMode::REPLACE,
            root,
            active_atom,
            AtomEnum::WINDOW,
            &[second],
        )?;
        conn.set_input_focus(InputFocus::PARENT, second, x11rb::CURRENT_TIME)?
            .check()?;
        Ok(())
    });

    let started = Instant::now();
    let report = give_focus_back(Some(snapshot), Some(Instant::now() + FOCUS_WAIT))
        .await
        .expect("focus guard report");
    let elapsed = started.elapsed();
    stealer.join().expect("stealer thread")?;

    let restored_focus = conn.get_input_focus()?.reply()?.focus;
    let restored_active = read_window_prop32(&conn, root, active_atom);
    let restored_stack = read_window_prop32(&conn, root, stacking_atom);
    drop(_wm);
    drop(_props);
    let _ = conn.destroy_window(second);
    let _ = conn.destroy_window(prior);
    let _ = conn.flush();

    assert!(report.changed, "expected delayed launch change: {report:?}");
    assert!(report.restored, "expected restore to hold: {report:?}");
    assert_eq!(report.outcome(), Some("restored"));
    assert_eq!(restored_focus, prior);
    assert_eq!(restored_active, Some(vec![prior]));
    assert_eq!(restored_stack, Some(vec![second, prior]));
    assert!(
        elapsed < Duration::from_millis(1200),
        "expected early exit once stacking published, took {elapsed:?}"
    );
    Ok(())
}

#[tokio::test]
#[ignore = "requires a bare live X11 server with MIT-SCREEN-SAVER (run under xvfb-run)"]
async fn restore_launch_focus_restores_when_preexisting_other_pid_window_activates(
) -> anyhow::Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{AtomEnum, ConnectionExt as _, InputFocus, PropMode};
    use x11rb::rust_connection::RustConnection;
    use x11rb::wrapper::ConnectionExt as _;

    let _lock = crate::test_env::x11_focus_lock().lock().await;
    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let active_atom = conn
        .intern_atom(false, b"_NET_ACTIVE_WINDOW")?
        .reply()?
        .atom;
    let list_atom = conn.intern_atom(false, b"_NET_CLIENT_LIST")?.reply()?.atom;
    let stacking_atom = conn
        .intern_atom(false, b"_NET_CLIENT_LIST_STACKING")?
        .reply()?
        .atom;
    let _props = RootPropertyGuard::capture(&conn, root, &[active_atom, list_atom, stacking_atom]);

    let prior_pid = std::process::id();
    let browser_pid = if prior_pid == 1 { 2 } else { prior_pid - 1 };
    let prior = create_test_window(&conn, root, 20, Some(prior_pid))?;
    let browser = create_test_window(&conn, root, 140, Some(browser_pid))?;
    for id in [prior, browser] {
        conn.map_window(id)?.check()?;
        wait_for_window_viewable(&conn, id)?;
    }

    // Both windows already exist in `_NET_CLIENT_LIST` (warm browser opening a new tab).
    conn.change_property32(
        PropMode::REPLACE,
        root,
        list_atom,
        AtomEnum::WINDOW,
        &[prior, browser],
    )?
    .check()?;
    conn.change_property32(
        PropMode::REPLACE,
        root,
        stacking_atom,
        AtomEnum::WINDOW,
        &[browser, prior],
    )?
    .check()?;
    conn.change_property32(
        PropMode::REPLACE,
        root,
        active_atom,
        AtomEnum::WINDOW,
        &[prior],
    )?
    .check()?;
    conn.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)?
        .check()?;

    // Ensure XScreenSaver idle time strictly exceeds `captured.elapsed() + 2ms`
    // even on a freshly started Xvfb server.
    std::thread::sleep(Duration::from_millis(20));
    let snapshot = crate::input::FocusSnapshot::capture().expect("focus snapshot on live X11");
    let _wm = FakeEwmhWm::start(root, active_atom, stacking_atom)?;

    // Activate the already-open browser without any user input.
    conn.change_property32(
        PropMode::REPLACE,
        root,
        stacking_atom,
        AtomEnum::WINDOW,
        &[prior, browser],
    )?;
    conn.change_property32(
        PropMode::REPLACE,
        root,
        active_atom,
        AtomEnum::WINDOW,
        &[browser],
    )?;
    conn.set_input_focus(InputFocus::PARENT, browser, x11rb::CURRENT_TIME)?
        .check()?;

    let report = give_focus_back(Some(snapshot), Some(Instant::now() + FOCUS_WAIT))
        .await
        .expect("focus guard report");
    let restored_focus = conn.get_input_focus()?.reply()?.focus;
    let restored_active = read_window_prop32(&conn, root, active_atom);
    drop(_wm);
    drop(_props);
    let _ = conn.destroy_window(browser);
    let _ = conn.destroy_window(prior);
    let _ = conn.flush();

    assert!(report.changed, "expected focus change: {report:?}");
    assert!(
        !report.user_selection,
        "programmatic activation of an existing window must not be treated as user_selection: {report:?}"
    );
    assert!(report.restored, "expected restore to hold: {report:?}");
    assert_eq!(report.outcome(), Some("restored"));
    assert_eq!(restored_focus, prior);
    assert_eq!(restored_active, Some(vec![prior]));
    Ok(())
}

#[tokio::test]
#[ignore = "requires a live X11 server (run under xvfb-run)"]
async fn restore_launch_focus_respects_bound_action_deadline_across_spawn_blocking(
) -> anyhow::Result<()> {
    use x11rb::connection::Connection as _;
    use x11rb::protocol::xproto::{ConnectionExt as _, InputFocus};
    use x11rb::rust_connection::RustConnection;

    let _lock = crate::test_env::x11_focus_lock().lock().await;
    let (conn, screen_num) = RustConnection::connect(None)?;
    let root = conn.setup().roots[screen_num].root;
    let prior = create_test_window(&conn, root, 20, None)?;
    conn.map_window(prior)?.check()?;
    wait_for_window_viewable(&conn, prior)?;
    conn.set_input_focus(InputFocus::PARENT, prior, x11rb::CURRENT_TIME)?
        .check()?;
    let snapshot = crate::input::FocusSnapshot::capture().expect("focus snapshot on live X11");

    let action = crate::input::action::Action::new(Duration::from_millis(80));
    let started = Instant::now();
    let report = {
        let until = crate::input::Request::new(&action).deadline(Duration::from_secs(5));
        give_focus_back(Some(snapshot), Some(until))
            .await
            .expect("focus guard report")
    };
    let elapsed = started.elapsed();

    let _ = conn.destroy_window(prior);
    let _ = conn.flush();

    assert!(!report.changed, "unexpected focus change: {report:?}");
    assert!(
        elapsed < Duration::from_millis(1000),
        "expected outer 80ms Action deadline to clamp 5s wait across spawn_blocking, took {elapsed:?}"
    );
    Ok(())
}
