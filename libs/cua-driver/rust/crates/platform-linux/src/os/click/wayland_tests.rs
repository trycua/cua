// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Clicks on native Wayland, against a fake of each compositor. Every
//! case runs in a child process whose session names only that fake. Its
//! `DISPLAY` has no server, so a click that turned to X11 would fail.

use super::super::{
    element::Way, Act, Aim, Attempt, Click, DeliveryRoute, Input, Native, Press, State, Target,
};
use super::*;
use crate::atspi::{snapshot::CachedElement, AtspiIdentity};
use crate::input::{ForegroundOptions, Request};
use crate::interaction::{session_policy, ForegroundGuard};
use crate::os::reach::admit_wayland_focus;
use crate::os::windows::tests::{serve_queries, session};
use crate::wayland::click_focused;
use crate::wayland::fake_pointer::{serve, OutputSpec, VptrReq};
use crate::wayland::niri::test_support as niri;
use crate::wayland_display::IpcCompositor;
use cua_driver_core::desktop_state::Window;
use cua_driver_core::{
    command::{Call, Pixels},
    element_token::ResolvedElement,
    os::Effect,
};
use serde_json::{json, Value};
use socket2::{Domain, SockAddr, Socket, Type};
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
                json!({"id": 1, "nodes": [window(PRIOR), window(TARGET)]})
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
    let (_, (screen, frame_point, output)) = find(pid, window, &element(bounds), false)?;
    let output = output.unwrap();
    assert_eq!(frame_point, screen);
    assert_eq!(frame_point.map(super::super::rounded), Some(output.point));
    let target = Window { pid, id: window };
    let mode = session_policy().click_of(button);
    let options = ForegroundOptions::pointer();
    let guard = ForegroundGuard::acquire(Request::default(), target, options, mode)?;
    guard.run(|req| click_focused(req, output, count, button))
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
        assert_refused(click(999, ELEMENT, 1, 3), "geometry");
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
    assert_refused(self::click(TARGET, ELEMENT, 1, 3), "geometry");
    assert!(sent.lock().unwrap().is_empty());
    assert!(pointer_use(&display).is_none());
}

fn seat_socket() -> Socket {
    let listener = Socket::new(Domain::UNIX, Type::from(libc::SOCK_SEQPACKET), None).unwrap();
    listener
        .bind(&SockAddr::unix(runtime("hypr/test/cua-input-v3.sock")).unwrap())
        .unwrap();
    listener.listen(1).unwrap();
    listener
}

fn seat_input(id: Option<&str>, delivery: DeliveryMode, button: &str) -> Input<Native, Click> {
    let mut call = Call::parse(&json!({"session":id}));
    call.delivery = delivery;
    call.pixels = Pixels::Native;
    Input {
        call,
        action: Click {
            hold: None,
            button: button.into(),
            count: 1,
            modifiers: vec![],
            action: "click".into(),
            debug_image_out: None,
            recorded: None,
        },
        desktop: false,
        pid: std::process::id(),
        window_id: Some(TARGET),
        element: ResolvedElement::None,
        point: Some((10.0, 20.0)),
    }
}

fn seat_layout() -> (Value, Value) {
    let monitors = json!([{
        "activeWorkspace": {"id": 1}, "specialWorkspace": {},
        "name": "DP-2", "x": 1920, "y": -730, "width": 2560, "height": 1440,
        "scale": 1.0, "transform": 0
    }]);
    let clients = json!([{
        "address": format!("0x{TARGET:x}"), "pid": std::process::id(), "title": "Editor", "xwayland": false,
        "mapped": true, "hidden": false, "workspace": {"id": 1},
        "class": "app", "at": [2020, -670], "size": [300, 200]
    }]);
    (monitors, clients)
}

#[tokio::test]
async fn seat_element_fallback_reports_the_frame_point_and_sends_the_local_point() {
    let test = "os::click::wayland::tests::seat_element_fallback_reports_the_frame_point_and_sends_the_local_point";
    let Some((_display, ipc, case)) = session(
        test,
        IpcCompositor::Hyprland,
        &[
            "foreground",
            "background",
            "numeric-mirror",
            "null-mirror",
            "null-disabled",
            "bad-width",
        ],
    ) else {
        return;
    };
    check_seat_click(ipc, &case, false).await;
}

#[tokio::test]
async fn seat_pixel_click_reports_the_frame_point_and_sends_the_local_point() {
    let test = "os::click::wayland::tests::seat_pixel_click_reports_the_frame_point_and_sends_the_local_point";
    let Some((_display, ipc, case)) = session(
        test,
        IpcCompositor::Hyprland,
        &[
            "foreground",
            "background",
            "background-left",
            "standby",
            "bad-width",
        ],
    ) else {
        return;
    };
    check_seat_click(ipc, &case, true).await;
}

async fn check_seat_click(ipc: UnixListener, case: &str, pixel: bool) {
    let left = pixel && matches!(case, "foreground" | "background-left");
    let button = if left { LEFT } else { RIGHT };
    let deferred = pixel && case != "background-left";
    let pid = std::process::id();
    let (route, delivery, target, ack) = if case == "foreground" {
        (
            DeliveryRoute::Foreground,
            DeliveryMode::Foreground,
            "FOREGROUND_TARGET",
            "primary_foreground",
        )
    } else {
        (
            DeliveryRoute::Background,
            DeliveryMode::BackgroundStrict,
            "TARGET",
            "synthetic_events",
        )
    };
    let (mut monitors, clients) = seat_layout();
    match case {
        "standby" => monitors.as_array_mut().unwrap().push(json!({
            "activeWorkspace": {"id": 2}, "specialWorkspace": {}, "dpmsStatus": false,
            "name": "DP-1", "x": 0, "y": -1080, "width": 1920, "height": 1080,
            "scale": 1.0, "transform": 0
        })),
        "numeric-mirror" => monitors[0]["mirrorOf"] = json!(123),
        "null-mirror" => monitors[0]["mirrorOf"] = Value::Null,
        "null-disabled" => monitors[0]["disabled"] = Value::Null,
        "bad-width" => monitors[0]["width"] = json!("bad"),
        _ => {}
    }
    let reported = matches!(
        case,
        "foreground" | "background" | "background-left" | "standby"
    )
    .then_some((110.0, 80.0));
    let queries = serve_queries(ipc, [("j/monitors", monitors), ("j/clients", clients)]);
    let listener = seat_socket();
    let (_wire, id, _lease) = crate::wayland::admitted_worker().await;
    let native = Native {
        state: State::new(),
    };
    let cursors = native.state.cursor_registry.clone();
    let cursor = id.clone();
    let server = std::thread::spawn(move || {
        let (mut peer, _) = listener.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        let mut reply = |expected: &str, response: Value| {
            let mut buf = [0; 2048];
            let count = peer.read(&mut buf).unwrap();
            assert_eq!(std::str::from_utf8(&buf[..count]).unwrap(), expected);
            peer.send(response.to_string().as_bytes()).unwrap();
        };
        let token = "0123456789abcdef0123456789abcdef";
        reply(
            "HELLO",
            json!({"ok":true,"protocol":3,"epoch":token,"foreground_target":true}),
        );
        reply("CLAIM", json!({"ok":true,"lane":0}));
        let bind = format!("{target} {pid} {TARGET:x} 1");
        reply(
            &bind,
            json!({"ok":true,"route":ack,"target":token,"revision":1,"width":300,"height":200}),
        );
        if pixel {
            assert_eq!(cursors.position(&cursor), Some((2030.0, -650.0)));
        }
        reply(
            &format!("CLICK 1 {token} 1 10 20 {button} 1"),
            json!({"ok":true,"effect":"unverifiable","route":ack}),
        );
        reply(
            &bind,
            json!({"ok":false,"code":"stale_geometry","detail":"moved"}),
        );
    });
    for refused in [false, true] {
        let mut input = seat_input(Some(&id), delivery, if left { "left" } else { "right" });
        let aim = if pixel {
            native.click_aim(&input).await.unwrap()
        } else {
            input.point = None;
            Aim {
                xid: TARGET,
                press: Press::of(&input.action),
                seat: Some(route),
                screen: None,
                reported_screen: None,
                target: Target::Element {
                    token: Box::new(element((2025, -655, 10, 10))),
                    way: Way::Press { redirected: None },
                },
                output: None,
            }
        };
        let mut act = Act { input, aim };
        native.click_show(&act).await;
        assert!(matches!(
            native.control_press(&mut act).await.unwrap(),
            Attempt::Fallback
        ));
        let listing = ["j/monitors", "j/clients"];
        if deferred {
            assert_eq!(act.aim.screen, None);
            assert_eq!(act.aim.reported_screen, None);
            assert!(act.aim.output.is_none());
            assert!(queries.try_recv().is_err());
        } else {
            assert_eq!(act.aim.screen, Some((2030.0, -650.0)));
            assert_eq!(act.aim.reported_screen, reported);
            assert_eq!(queries.try_iter().collect::<Vec<_>>(), listing);
        }
        let sent = native.bg_pointer(act).await;
        // Background admission independently checks the exact native client.
        let expected = usize::from(deferred) + usize::from(route == DeliveryRoute::Background);
        assert_eq!(
            queries.try_iter().collect::<Vec<_>>(),
            listing.repeat(expected)
        );
        if refused {
            let refusal = sent.unwrap_err();
            let fault = refusal.fault().unwrap();
            assert_eq!(fault.reason, Some("stale_geometry"));
            let at = fault.at.unwrap();
            assert_eq!(at.window, (10, 20));
            assert_eq!(at.screen, reported.map(super::super::rounded));
        } else {
            assert_eq!(sent.unwrap().screen, reported);
        }
    }
    server.join().unwrap();
}

fn assert_no_seat_connection(listener: &Socket) {
    listener.set_nonblocking(true).unwrap();
    assert_eq!(
        listener.accept().unwrap_err().kind(),
        std::io::ErrorKind::WouldBlock
    );
}

#[tokio::test]
async fn seat_pixel_click_refuses_before_dispatch_without_geometry_or_admission() {
    use futures_util::FutureExt;

    let test = "os::click::wayland::tests::seat_pixel_click_refuses_before_dispatch_without_geometry_or_admission";
    let Some((_display, ipc, case)) = session(
        test,
        IpcCompositor::Hyprland,
        &["missing", "refused", "anonymous"],
    ) else {
        return;
    };
    let listener = seat_socket();
    let (monitors, _) = seat_layout();
    let clients = if case == "refused" {
        Value::Null
    } else {
        json!([])
    };
    let queries = serve_queries(ipc, [("j/monitors", monitors), ("j/clients", clients)]);
    let native = Native {
        state: State::new(),
    };
    let (_wire, id, _lease) = crate::wayland::admitted_worker().await;
    let anonymous = case == "anonymous";
    let mut input = seat_input(
        (!anonymous).then_some(&id),
        DeliveryMode::Foreground,
        "left",
    );
    input.point = Some((10.5, 20.5));
    let click = native.send_click(input);
    let refused = if anonymous {
        click
            .now_or_never()
            .expect("admission must precede the worker")
    } else {
        click.await
    }
    .unwrap_err();
    assert!(refused.is(RefusalCode::ForegroundUnavailable), "{refused}");
    let fault = refused.fault().unwrap();
    assert_eq!(fault.effect, Effect::Refused);
    assert!(fault.sent.is_none());
    assert_ne!(fault.reason, Some("transport_or_protocol_error"));
    if anonymous {
        assert_eq!(fault.detail, "authenticated admitted lifecycle required");
        let at = fault.at.unwrap();
        assert_eq!(at.window, (11, 21));
        assert_eq!(at.screen, None);
        assert!(queries.try_recv().is_err());
    } else {
        assert!(fault.detail.contains("geometry"), "{refused}");
        assert_eq!(
            queries.try_iter().collect::<Vec<_>>(),
            ["j/monitors", "j/clients"]
        );
    }
    assert!(native.state.cursor_registry.sessions().is_empty());
    assert_no_seat_connection(&listener);
}

#[test]
fn cancellation_during_seat_aim_skips_the_cursor_and_input() {
    let test = "os::click::wayland::tests::cancellation_during_seat_aim_skips_the_cursor_and_input";
    let Some((_display, ipc, _)) = session(test, IpcCompositor::Hyprland, &["cancel"]) else {
        return;
    };
    let listener = seat_socket();
    let (asking, asked) = tokio::sync::oneshot::channel();
    let (release, released) = mpsc::channel();
    let server = std::thread::spawn(move || {
        let (monitors, clients) = seat_layout();
        for mut peer in ipc.incoming().flatten() {
            let mut command = [0; 32];
            let n = peer.read(&mut command).unwrap();
            match &command[..n] {
                b"" => continue,
                b"j/monitors" => writeln!(peer, "{monitors}").unwrap(),
                b"j/clients" => {
                    asking.send(()).unwrap();
                    released.recv_timeout(Duration::from_secs(3)).unwrap();
                    writeln!(peer, "{clients}").unwrap();
                    return;
                }
                other => panic!("unexpected query {other:?}"),
            }
        }
    });
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let native = Native {
        state: State::new(),
    };
    let (_wire, id, _lease) = runtime.block_on(crate::wayland::admitted_worker());
    let input = seat_input(Some(&id), DeliveryMode::Foreground, "left");
    runtime.block_on(async {
        tokio::select! {
            ready = asked => ready.unwrap(),
            result = native.send_click(input) => panic!("finished before geometry: {result:?}"),
        }
    });
    release.send(()).unwrap();
    server.join().unwrap();
    // Shutdown joins the blocked worker while its session is still live.
    drop(runtime);
    assert!(native.state.cursor_registry.sessions().is_empty());
    assert_no_seat_connection(&listener);
}
