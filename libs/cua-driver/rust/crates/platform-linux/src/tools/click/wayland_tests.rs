// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Element clicks on native Wayland, against a fake of each compositor. Every
//! case runs in a child process whose session names only that fake. Its
//! `DISPLAY` has no server, so a click that turned to X11 would fail.

use super::{
    no_wayland_pointer, wayland_element_click, wayland_element_click_error, wayland_element_refusal,
};
use crate::atspi::snapshot::CachedElement;
use crate::atspi::{AtspiIdentity, TokenElement};
use crate::input::delivery::DeliveryMode;
use crate::input::Request;
use crate::wayland::fake_pointer::{serve, OutputSpec, VptrReq};
use crate::wayland::niri::test_support as niri;
use cua_driver_contract::ActionEffect;
use cua_driver_core::action_record::ActionExecutionRecord;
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
/// The target's place, and an element centred at (350, 220) inside it.
const WINDOW: (i32, i32, i32, i32) = (100, 50, 800, 600);
const ELEMENT: (i32, i32, u32, u32) = (300, 200, 100, 40);
const LEFT: u32 = 0x110;
const RIGHT: u32 = 0x111;

/// Run `test` again as `case`, in a session that has only `variables`.
fn run_case(test: &str, case: &str, variables: &[(&str, &str)]) {
    let runtime = tempfile::tempdir().unwrap();
    let mut child = std::process::Command::new(std::env::current_exe().unwrap());
    child
        .args([
            "--exact",
            &format!("tools::click::wayland_tests::{test}"),
            "--nocapture",
        ])
        .env_clear()
        .env("HOME", runtime.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("WAYLAND_DISPLAY", "wayland-7")
        .env("DISPLAY", ":4242")
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .env(crate::wayland::ENABLE_WAYLAND_ENV, "1")
        .env(CASE, case);
    if let Some(path) = std::env::var_os("LD_LIBRARY_PATH") {
        child.env("LD_LIBRARY_PATH", path);
    }
    for (name, value) in variables {
        let path = runtime.path().join("ipc.sock");
        child.env(name, value.replace("{ipc}", path.to_str().unwrap()));
    }
    let result = child.output().unwrap();
    let stdout = String::from_utf8_lossy(&result.stdout);
    assert!(
        result.status.success() && stdout.contains("1 passed"),
        "{case}: {stdout}{}",
        String::from_utf8_lossy(&result.stderr)
    );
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
        true,
    )
}

fn click(
    window: Option<u64>,
    bounds: (i32, i32, u32, u32),
    count: u32,
    button: u8,
) -> anyhow::Result<&'static str> {
    let pid = std::process::id();
    wayland_element_click(
        Request::default(),
        pid,
        window,
        &element(bounds),
        count,
        button,
    )
}

/// The refusal keeps the wording callers know and says what is missing.
fn assert_refused(result: anyhow::Result<&'static str>, reason: &str) {
    let error = result.unwrap_err().to_string();
    let known = "foreground_unavailable: this Wayland element has no pointer fallback (";
    assert!(error.starts_with(known), "{error}");
    assert!(error.contains(reason), "{error}");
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
fn an_element_without_a_point_is_recorded_as_refused_and_a_failed_click_is_not() {
    let effect = |error| {
        let result = wayland_element_click_error(error)
            .structured_content
            .unwrap();
        let args = json!({"pid": 1, "element_token": "s1:2", "button": "right", "delivery_mode": "foreground"});
        let record = ActionExecutionRecord::from_legacy("click", &args, &result).unwrap();
        (result, record.effect)
    };
    let (refused, recorded) = effect(no_wayland_pointer("its window is unknown"));
    assert_eq!(recorded, ActionEffect::Refused);
    assert_eq!(refused["code"], "foreground_unavailable");
    let suggestion = refused["suggestion"].as_str().unwrap();
    assert!(
        suggestion.contains("click a verified pixel"),
        "{suggestion}"
    );

    let moved = "foreground_unavailable: focus left the window while the click went out";
    let (_, recorded) = effect(anyhow::anyhow!(moved));
    assert_eq!(recorded, ActionEffect::Unverifiable);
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

    assert_eq!(
        click(Some(TARGET), ELEMENT, 2, 1).unwrap(),
        "wayland_activate"
    );
    assert_eq!(
        landed(&pointer_use(&display).expect("double click")),
        ((350, 220), vec![(LEFT, 1), (LEFT, 0), (LEFT, 1), (LEFT, 0)])
    );
    assert_eq!(
        click(Some(TARGET), ELEMENT, 1, 3).unwrap(),
        "wayland_activate"
    );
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
    assert_refused(click(None, ELEMENT, 1, 3), "its window is unknown");
    assert_refused(
        click(Some(TARGET), (0, 0, 20, 20), 1, 3),
        "outside its 800x600 window",
    );
    let corner = (WINDOW.0, WINDOW.1, 0, 0);
    assert_refused(click(Some(TARGET), corner, 1, 3), "empty screen bounds");
    if case == "niri" {
        assert_refused(click(Some(TILED), ELEMENT, 1, 3), "tiled");
    } else {
        assert_refused(click(Some(999), ELEMENT, 1, 3), "geometry");
    }
    assert!(pointer_use(&display).is_none());
    if let Some(focused) = focused {
        assert_eq!(focused.lock().unwrap().len(), 4);
    }

    let refused = |delivery, modified| {
        wayland_element_refusal(delivery, modified).map(|refusal| {
            let refusal = serde_json::to_value(refusal).unwrap();
            assert_eq!(refusal["isError"], true);
            refusal.to_string()
        })
    };
    assert!(refused(DeliveryMode::Foreground, false).is_none());
    assert!(refused(DeliveryMode::BackgroundStrict, false)
        .unwrap()
        .contains("background_unavailable"));
    assert!(refused(DeliveryMode::Foreground, true)
        .unwrap()
        .contains("modified element clicks are unavailable on native Wayland"));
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

    // The window list of this session is AT-SPI's, which the fake lacks, so
    // the point is given; the element route calls the same function with it.
    let click = |count, button| {
        crate::wayland::click_window(
            Request::default(),
            77,
            TARGET,
            (250.0, 170.0),
            || panic!("the control socket takes window-local points"),
            count,
            button,
        )
        .unwrap()
    };
    let point = "m root:77 0 250.0 170.0";
    assert_eq!(click(1, 3), "wayland_cua_compositor");
    assert_eq!(
        std::mem::take(&mut *sent.lock().unwrap()),
        [point, "b root:77 0 273 1", "b root:77 0 273 0"]
    );
    assert_eq!(click(2, 1), "wayland_cua_compositor");
    let press = ["b root:77 0 272 1", "b root:77 0 272 0"];
    assert_eq!(
        std::mem::take(&mut *sent.lock().unwrap()),
        [point, press[0], press[1], point, point, press[0], press[1]]
    );

    // No focus is needed, so background delivery is allowed; a modifier is
    // not, and a window without a place is not clicked.
    assert!(wayland_element_refusal(DeliveryMode::BackgroundStrict, false).is_none());
    assert!(wayland_element_refusal(DeliveryMode::BackgroundStrict, true).is_some());
    assert_refused(self::click(Some(TARGET), ELEMENT, 1, 3), "geometry");
    assert!(sent.lock().unwrap().is_empty());
    assert!(pointer_use(&display).is_none());
}
