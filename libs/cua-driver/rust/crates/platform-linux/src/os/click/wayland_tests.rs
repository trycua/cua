// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Element clicks on native Wayland, against a fake of each compositor. Every
//! case runs in a child process whose session names only that fake. Its
//! `DISPLAY` has no server, so a click that turned to X11 would fail.

use super::*;
use crate::atspi::{snapshot::CachedElement, AtspiIdentity};
use crate::input::{ForegroundOptions, Request};
use crate::interaction::{session_policy, ForegroundGuard};
use crate::os::reach::admit_wayland_focus;
use crate::wayland::click_focused;
use crate::wayland::fake_pointer::{serve, OutputSpec, VptrReq};
use crate::wayland::niri::test_support as niri;
use cua_driver_core::desktop_state::Window;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

const CASE: &str = "CUA_TEST_WAYLAND_ELEMENT_CLICK";
/// The window clicked, one niri gives no place, and the one focused before.
const TARGET: u64 = 42;
const TILED: u64 = 43;
const PRIOR: u64 = 10;
const UNPLACED: u64 = 44;
/// The target's place, and an element centred at (350, 220) inside it.
const WINDOW: (i32, i32, i32, i32) = (100, 50, 800, 600);
const ELEMENT: (i32, i32, u32, u32) = (300, 200, 100, 40);
const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;

/// Run `test` again as `case`, in a session that has only `variables`.
fn run_case(test: &str, case: &str, variables: &[(&str, &str)]) {
    let runtime = tempfile::tempdir().unwrap();
    let test = format!("os::click::wayland::tests::{test}");
    let mut child = crate::test_env::child(&test, runtime.path());
    child
        .env("WAYLAND_DISPLAY", "wayland-7")
        .env("DISPLAY", ":4242")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env(crate::wayland::ENABLE_WAYLAND_ENV, "1")
        .env(CASE, case);
    for (name, value) in variables {
        let path = runtime.path().join("ipc.sock");
        child.env(name, value.replace("{ipc}", path.to_str().unwrap()));
    }
    crate::test_env::assert_passes(&mut child);
}

fn runtime(name: &str) -> PathBuf {
    Path::new(&std::env::var_os("XDG_RUNTIME_DIR").unwrap()).join(name)
}

/// Serve `WAYLAND_DISPLAY` with one 1280x720 output and, as wlroots and niri
/// do, a virtual pointer. Yields what each connection did with the pointer.
fn serve_display() -> mpsc::Receiver<Vec<VptrReq>> {
    let listener = UnixListener::bind(runtime("wayland-7")).unwrap();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let sender = sender.clone();
            std::thread::spawn(move || {
                let output = OutputSpec {
                    name: "winit",
                    transform: 0,
                    modes: vec![(1, 1280, 720)],
                };
                let _ = sender.send(serve(stream, vec![output], Vec::new()));
            });
        }
    });
    receiver
}

/// Answer each connection to the compositor's IPC socket with `reply`.
fn serve_ipc(reply: impl Fn(UnixStream) + Clone + Send + 'static) {
    let listener = UnixListener::bind(runtime("ipc.sock")).unwrap();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let reply = reply.clone();
            std::thread::spawn(move || reply(stream));
        }
    });
}

/// Sway's tree and `focus` command. Returns the windows focused, in order.
fn serve_sway() -> Arc<Mutex<Vec<u64>>> {
    let focused = Arc::new(Mutex::new(vec![PRIOR]));
    let log = focused.clone();
    serve_ipc(move |mut stream| {
        let mut header = [0u8; 14];
        while stream.read_exact(&mut header).is_ok() {
            let word = |at: usize| u32::from_ne_bytes(header[at..at + 4].try_into().unwrap());
            let mut payload = vec![0u8; word(6) as usize];
            stream.read_exact(&mut payload).unwrap();
            let reply = if payload.is_empty() {
                let focused = *log.lock().unwrap().last().unwrap();
                let window = |id: u64| {
                    let (x, y, width, height) = WINDOW;
                    json!({"id": id, "name": format!("Window {id}"), "app_id": "app",
                        "pid": std::process::id(), "focused": id == focused,
                        "rect": {"x": x, "y": y, "width": width, "height": height}})
                };
                let mut unplaced = window(UNPLACED);
                unplaced["rect"]["width"] = 0.into();
                json!({"id": 1, "nodes": [window(PRIOR), window(TARGET), unplaced]})
            } else {
                let command = String::from_utf8(payload).unwrap();
                let id = command
                    .strip_prefix("[con_id=")
                    .and_then(|rest| rest.strip_suffix("] focus"))
                    .unwrap_or_else(|| panic!("{command}"));
                log.lock().unwrap().push(id.parse().unwrap());
                json!([{"success": true}])
            }
            .to_string();
            let mut frame = header[..6].to_vec();
            frame.extend((reply.len() as u32).to_ne_bytes());
            frame.extend(&header[10..]);
            frame.extend(reply.as_bytes());
            stream.write_all(&frame).unwrap();
        }
    });
    focused
}

/// niri with the target floating beside a focused tiled window.
fn serve_niri() {
    let (x, y, width, height) = WINDOW;
    let at = (f64::from(x), f64::from(y));
    let mut windows = vec![
        niri::tiled(TILED, 1, (640.0, 720.0)),
        niri::floating(TARGET, 1, at, (width, height)),
    ];
    for window in &mut windows {
        window["pid"] = json!(std::process::id());
    }
    windows[0]["is_focused"] = json!(true);
    let fake = Arc::new(Mutex::new(niri::Fake {
        windows,
        workspaces: vec![niri::workspace(1, "winit", true, Some(TILED))],
        outputs: vec![niri::output("winit", 0, 0, (1280, 720), 1.0, "Normal")],
        ..Default::default()
    }));
    serve_ipc(move |stream| {
        for request in BufReader::new(&stream).lines().map_while(Result::ok) {
            let reply: Value = fake.lock().unwrap().reply(&request);
            writeln!(&stream, "{reply}").unwrap();
        }
    });
}

fn element(bounds: (i32, i32, u32, u32)) -> TokenElement {
    TokenElement::new(
        3,
        CachedElement {
            key: 0,
            identity: AtspiIdentity {
                bus_name: ":1.42".into(),
                path: "/button".into(),
                frame_bus_name: ":1.42".into(),
                frame_path: "/frame".into(),
            },
            object_ref: None,
            role: "button".into(),
            disabled: false,
            in_web_content: false,
            bounds: Some(bounds),
        },
    )
}

/// Press the element as the engine does: place it, take the foreground, send.
fn click(window: u64, bounds: (i32, i32, u32, u32), count: u32, button: u8) -> Result<()> {
    let pid = std::process::id();
    let (_, output) = find(pid, window, &element(bounds))?;
    let target = Window { pid, id: window };
    let mode = session_policy().click_of(button);
    let options = ForegroundOptions::pointer();
    let guard = ForegroundGuard::acquire(Request::default(), target, options, mode)?;
    guard.run(|req| click_focused(req, output.unwrap(), count, button))
}

fn assert_refused(result: Result<()>, why: &str) {
    let refusal = no_pointer(&result.unwrap_err());
    assert!(refusal.is(RefusalCode::ForegroundUnavailable));
    assert!(refusal.to_string().contains(why), "{refusal}");
}

/// The last point the pointer reached and every button event after it.
fn landed(events: &[VptrReq]) -> ((u32, u32), Vec<(u32, u32)>) {
    let point = events.iter().rev().find_map(|event| match event {
        VptrReq::MotionAbsolute { x, y, .. } => Some((*x, *y)),
        _ => None,
    });
    let buttons = events.iter().filter_map(|event| match event {
        VptrReq::Button { button, state } => Some((*button, *state)),
        _ => None,
    });
    (point.unwrap(), buttons.collect())
}

/// What the next connection that used the pointer did.
fn pointer_use(display: &mpsc::Receiver<Vec<VptrReq>>) -> Option<Vec<VptrReq>> {
    let mut used = std::iter::from_fn(|| display.recv_timeout(Duration::from_millis(300)).ok());
    used.find(|events| !events.is_empty())
}

#[test]
fn a_foreground_element_click_uses_the_sessions_virtual_pointer() {
    let Ok(case) = std::env::var(CASE) else {
        let test = "a_foreground_element_click_uses_the_sessions_virtual_pointer";
        run_case(
            test,
            "sway",
            &[("SWAYSOCK", "{ipc}"), ("XDG_CURRENT_DESKTOP", "sway")],
        );
        run_case(test, "niri", &[("NIRI_SOCKET", "{ipc}")]);
        return;
    };
    let display = serve_display();
    let focused = (case == "sway").then(serve_sway);
    if case == "niri" {
        serve_niri();
    }

    click(TARGET, ELEMENT, 2, 1).unwrap();
    assert_eq!(
        landed(&pointer_use(&display).expect("double click")),
        ((350, 220), vec![(LEFT, 1), (LEFT, 0), (LEFT, 1), (LEFT, 0)])
    );
    click(TARGET, ELEMENT, 1, 3).unwrap();
    assert_eq!(
        landed(&pointer_use(&display).expect("right click")),
        ((350, 220), vec![(RIGHT, 1), (RIGHT, 0)])
    );
    if let Some(focused) = &focused {
        assert_eq!(
            *focused.lock().unwrap(),
            [PRIOR, TARGET, PRIOR, TARGET],
            "a left click gives the focus back; a right click keeps it for its menu"
        );
    }

    // Nothing below may focus a window or move the pointer.
    assert_refused(
        click(TARGET, (0, 0, 20, 20), 1, 3),
        "outside its 800x600 window",
    );
    let corner = (WINDOW.0, WINDOW.1, 0, 0);
    assert_refused(click(TARGET, corner, 1, 3), "empty screen bounds");
    if case == "niri" {
        assert_refused(click(TILED, ELEMENT, 1, 3), "tiled");
    } else {
        assert_refused(click(UNPLACED, ELEMENT, 1, 3), "No Wayland geometry");
        // This fake has a tree but no wlroots toplevel protocol. A lookup
        // outside the tree must report the failed listing.
        let error = crate::wayland::list_windows_checked(None).unwrap_err();
        assert_refused(click(999, ELEMENT, 1, 3), &error.to_string());
    }
    assert!(pointer_use(&display).is_none());
    if let Some(focused) = focused {
        assert_eq!(focused.lock().unwrap().len(), 4);
    }

    assert!(admit_wayland_focus(DeliveryMode::Foreground, true).is_ok());
    let behind = admit_wayland_focus(DeliveryMode::BackgroundStrict, true).unwrap_err();
    assert_eq!(behind.code(), "background_unavailable");
}

#[test]
fn the_nested_compositor_clicks_elements_over_its_control_socket() {
    if std::env::var_os(CASE).is_none() {
        run_case(
            "the_nested_compositor_clicks_elements_over_its_control_socket",
            "inject",
            &[("CUA_INJECT_SOCKET", "{ipc}")],
        );
        return;
    }
    let display = serve_display();
    let sent = Arc::new(Mutex::new(Vec::new()));
    let log = sent.clone();
    serve_ipc(move |stream| {
        for line in BufReader::new(&stream).lines().map_while(Result::ok) {
            if line.starts_with("cua-inject") {
                writeln!(&stream, "{line}").unwrap();
            } else {
                log.lock().unwrap().push(line);
                writeln!(&stream, "ok").unwrap();
            }
        }
    });

    let click = |count, button| {
        let at = (250.0, 170.0);
        crate::wayland::inject_click(Request::default(), 77, at.0, at.1, count, button).unwrap();
    };
    let point = "m root:77 0 250.0 170.0";
    click(1, 3);
    assert_eq!(
        std::mem::take(&mut *sent.lock().unwrap()),
        [point, "b root:77 0 273 1", "b root:77 0 273 0"]
    );
    click(2, 1);
    let press = ["b root:77 0 272 1", "b root:77 0 272 0"];
    assert_eq!(
        std::mem::take(&mut *sent.lock().unwrap()),
        [point, press[0], press[1], point, point, press[0], press[1]]
    );

    // No focus is needed, so background delivery is allowed; a window without
    // a place is not clicked.
    assert!(admit_wayland_focus(DeliveryMode::BackgroundStrict, true).is_ok());
    let error = crate::wayland::list_windows_checked(None).unwrap_err();
    assert_refused(self::click(TARGET, ELEMENT, 1, 3), &error.to_string());
    assert_eq!(
        window_local_to_output(TARGET, 10, 20)
            .unwrap_err()
            .to_string(),
        error.to_string()
    );
    assert!(sent.lock().unwrap().is_empty());
    assert!(pointer_use(&display).is_none());
}

#[tokio::test]
async fn known_geometry_places_the_cursor_and_checks_pixels_even_in_inject_mode() {
    use crate::os::element::checked_screen_point;
    use crate::wayland::{window_geometry, window_geometry_checked};

    let Ok(case) = std::env::var(CASE) else {
        let test = "known_geometry_places_the_cursor_and_checks_pixels_even_in_inject_mode";
        let mut vars = vec![("SWAYSOCK", "{ipc}"), ("XDG_CURRENT_DESKTOP", "sway")];
        run_case(test, "sway", &vars);
        vars.push(("CUA_INJECT_SOCKET", "{ipc}.inject"));
        run_case(test, "inject", &vars);
        return;
    };
    let display = serve_display();
    let focused = serve_sway();
    assert_eq!(is_inject_mode(), case == "inject");
    let (screen, aimed) = checked_screen_point(TARGET, (250.0, 170.0)).await.unwrap();
    assert_eq!(screen, (350.0, 220.0));
    assert_eq!(aimed.unwrap().point, (350, 220));
    for (x, y) in [(-1, 0), (0, -1), (800, 0), (0, 600)] {
        let error = window_local_to_output(TARGET, x, y).unwrap_err();
        assert!(error.is::<crate::input::PointOutsideWindow>(), "{error:?}");
    }
    assert_eq!(window_geometry_checked(UNPLACED).unwrap(), None);
    assert_eq!(window_geometry(UNPLACED), None);
    assert_eq!(
        window_local_to_output(UNPLACED, 12, 13).unwrap().point,
        (12, 13)
    );
    if is_inject_mode() {
        // Element injection still uses the surface's own local coordinates.
        let (local, output) =
            find(std::process::id(), TARGET, &element((910, 80, 10, 10))).unwrap();
        assert_eq!(local, (815.0, 35.0));
        assert_eq!(output, None);
    }
    assert_eq!(*focused.lock().unwrap(), [PRIOR]);
    assert!(pointer_use(&display).is_none());
}

#[test]
fn native_geometry_distinguishes_an_absent_or_unplaced_window_from_lost_ipc() {
    use crate::wayland::{window_geometry, window_geometry_checked};

    if std::env::var_os(CASE).is_none() {
        run_case(
            "native_geometry_distinguishes_an_absent_or_unplaced_window_from_lost_ipc",
            "niri",
            &[("NIRI_SOCKET", "{ipc}")],
        );
        return;
    }
    let _display = serve_display();
    serve_niri();
    assert_eq!(
        window_geometry_checked(TARGET).unwrap(),
        Some((100, 50, 800, 600))
    );
    assert_eq!(window_geometry_checked(TILED).unwrap(), None);
    assert_eq!(window_geometry_checked(999).unwrap(), None);

    std::fs::remove_file(runtime("ipc.sock")).unwrap();
    let error = window_geometry_checked(TARGET).unwrap_err();
    assert!(!error.is::<Refusal>(), "{error:?}");
    assert_eq!(window_geometry(TARGET), None);
}
