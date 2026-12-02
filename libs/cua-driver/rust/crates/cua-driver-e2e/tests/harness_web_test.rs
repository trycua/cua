// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Integration tests against the CuaTestHarness.WebView (WPF + WebView2)
//! and CuaTestHarness.Electron hosts. Both load the same
//! `tests/fixtures/shared/web/index.html`.
//!
//! Run via:
//!   cargo test --test harness_web_test -- --ignored --nocapture

#![cfg(target_os = "windows")]

use std::cell::{Cell, RefCell};
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cua_driver_testkit::e2e::{
    execute_case, native_background_case, recording_evidence, CaseSpec, Delivery, DriverRoute,
    Evidence, Observation, OracleKind, RefusalCode, Scope, Targeting,
};
use cua_driver_testkit::observer::TargetWindow;
use cua_driver_testkit::sentinel::run_with_background_oracles;
use cua_driver_testkit::{
    ax, harness_app, spawn_in_job, Driver, FixtureJournal, McpDriver, ToolResponse,
};
use windows::Win32::Foundation::HWND;
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, ShowWindow, SW_MINIMIZE, SW_SHOWNOACTIVATE,
};

// ── workspace paths ──────────────────────────────────────────────────────────

fn webview_exe() -> PathBuf {
    if let Ok(p) = std::env::var("HARNESS_WEBVIEW_EXE") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    harness_app("harness-webview", "CuaTestHarness.WebView.exe")
}

fn electron_exe() -> PathBuf {
    if let Ok(p) = std::env::var("HARNESS_ELECTRON_EXE") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    harness_app("harness-electron", "CuaTestHarness.Electron.exe")
}

// ── shared session helper ────────────────────────────────────────────────────

fn allocate_loopback_port() -> u16 {
    let listener =
        std::net::TcpListener::bind(("127.0.0.1", 0)).expect("allocate an ephemeral CDP port");
    listener.local_addr().expect("read CDP port").port()
}

/// Launch the harness exe + a cua-driver child. Polls list_windows until the
/// host's window appears.
fn run_web_case_with_preparation<P, F, R, O>(
    case: cua_driver_testkit::e2e::CaseSpec,
    toolkit: &str,
    host_exe: PathBuf,
    title_substr: &str,
    prepare: P,
    f: F,
    observe: O,
) where
    P: FnOnce(i64, u64, &mut McpDriver, &FixtureJournal),
    F: FnOnce(i64, u64, &mut McpDriver, &FixtureJournal) -> R,
    O: FnOnce(R, Vec<OracleKind>) -> Observation,
{
    let cell_id = case.cell_id.clone();
    execute_case(case, |evidence| {
        assert!(
            host_exe.exists(),
            "required {toolkit} host is missing at {host_exe:?}"
        );
        let cdp_port = allocate_loopback_port();
        let cdp_port_string = cdp_port.to_string();
        let journal = FixtureJournal::start();
        let mut driver = McpDriver::spawn_named_with_env(&cell_id, &[])
            .expect("required source-built Windows driver did not start");
        *evidence = recording_evidence(driver.recording_dir());

        let env_var = if toolkit == "webview2" {
            "CUA_WEBVIEW_CDP_PORT"
        } else {
            "CUA_ELECTRON_CDP_PORT"
        };
        let mut cmd = Command::new(&host_exe);
        cmd.env(env_var, &cdp_port_string)
            .env("CUA_E2E_FORCE_A11Y", "1")
            .env("CUA_E2E_FIXTURE_JOURNAL_URL", journal.url())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        let mut app = spawn_in_job(&mut cmd).expect("spawn web harness");
        let pid = app.id() as i64;
        // WebView2's first CoreWebView2Environment creation can exceed 12s on a
        // cold hosted runner. Keep polling the externally visible ready title;
        // process exit and the final deadline still fail closed.
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let mut observed_titles = Vec::new();
        let (wid, _) = 'ready: loop {
            if let Some(status) = app.try_wait().expect("poll web harness process") {
                let mut stderr = String::new();
                if let Some(mut pipe) = app.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                panic!(
                    "{toolkit} fixture exited before readiness with {status}: {}",
                    stderr.trim()
                );
            }
            let response = driver.call("list_windows", serde_json::json!({ "pid": pid }));
            observed_titles.clear();
            if let Some(windows) = response.structured()["windows"].as_array() {
                for window in windows {
                    let title = window["title"].as_str().unwrap_or("");
                    observed_titles.push(title.to_owned());
                    if title.contains(title_substr) {
                        if let Some(wid) = window["window_id"].as_u64() {
                            break 'ready (wid, title.to_owned());
                        }
                    }
                }
            }
            if std::time::Instant::now() >= deadline {
                let _ = app.kill();
                let _ = app.wait();
                let mut stderr = String::new();
                if let Some(mut pipe) = app.stderr.take() {
                    let _ = pipe.read_to_string(&mut stderr);
                }
                panic!(
                    "{toolkit} window with title containing {title_substr:?} did not become ready; \
                     observed titles={observed_titles:?}; stderr={:?}",
                    stderr.trim()
                );
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        driver.reaper().push(app);
        let journal_deadline = Instant::now() + Duration::from_secs(5);
        while !journal.contains("WEB_HARNESS_MARKER_v1") {
            assert!(
                Instant::now() < journal_deadline,
                "{toolkit} fixture journal did not become ready: {}",
                journal.snapshot()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
        prepare(pid, wid, &mut driver, &journal);
        let (result, passed) = run_with_background_oracles(
            &mut driver,
            TargetWindow {
                pid: pid as u32,
                native_id: wid,
            },
            |driver| f(pid, wid, driver, &journal),
        )
        .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
        observe(result, passed)
    });
}

fn snapshot(driver: &mut McpDriver, pid: i64, wid: u64) -> ToolResponse {
    driver.call(
        "get_window_state",
        serde_json::json!({
            "pid": pid,
            "window_id": wid,
            "capture_mode": "ax"
        }),
    )
}

fn wait_for_journal_text(journal: &FixtureJournal, id: &str, expected: &str) {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        if journal.text(id).as_deref() == Some(expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "WebView2 fixture journal {id:?} did not reach {expected:?}: {}",
            journal.snapshot()
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
#[ignore]
fn harness_webview_type_text_refuses_value_assignment_before_mutation() {
    let case = native_background_case(
        "webview2",
        "type_text",
        Targeting::Ax,
        DriverRoute::UiaValue,
    )
    .expecting_refusal(vec![RefusalCode::BackgroundUnavailable]);
    let token = RefCell::new(None);
    let fence = RefCell::new(None);
    let payload = RefCell::new(String::new());
    run_web_case_with_preparation(
        case,
        "webview2",
        webview_exe(),
        "CuaTestHarness WebView [ready",
        |pid, wid, driver, journal| {
            let state = page_snapshot(driver, pid, wid);
            let index = ax::element_index_by_id(state.tree_text(), "txt-input")
                .expect("text input missing from WebView2 snapshot");
            let element = state.element_token(index);
            // An intentional value write stays supported. Its DOM value is
            // separate from the payload consumed by an input-event editor.
            for value in ["seed", ""] {
                let assigned = driver.call(
                    "set_value",
                    serde_json::json!({
                        "pid": pid, "window_id": wid,
                        "element_token": element, "value": value,
                    }),
                );
                assert!(
                    !assigned.is_error(),
                    "explicit assignment failed: {}",
                    assigned.text()
                );
                wait_for_journal_text(journal, "lbl-input-mirror", &format!("mirror={value}"));
            }
            payload.replace(journal.text("lbl-input-payload").unwrap_or_default());
            let state = page_snapshot(driver, pid, wid);
            let index = ax::element_index_by_id(state.tree_text(), "txt-input")
                .expect("text input missing from fresh WebView2 snapshot");
            token.replace(Some(state.element_token(index).to_owned()));
            let index = ax::element_index_by_id(state.tree_text(), "keyboard-input")
                .expect("fence input missing from fresh WebView2 snapshot");
            fence.replace(Some(state.element_token(index).to_owned()));
        },
        |pid, wid, driver, journal| {
            let response = driver.call(
                "type_text",
                serde_json::json!({
                    "pid": pid, "window_id": wid,
                    "element_token": token.borrow().as_ref().unwrap(),
                    "text": "typed-payload", "delivery_mode": "background",
                }),
            );
            assert!(
                response.is_error(),
                "web typing became a value write: {}",
                response.text()
            );
            assert_eq!(response.structured()["code"], "background_unavailable");
            // A later write to another field forces a fresh fixture sample, so
            // a write the refused call made cannot hide behind a stale one.
            let fenced = driver.call(
                "set_value",
                serde_json::json!({
                    "pid": pid, "window_id": wid,
                    "element_token": fence.borrow().as_ref().unwrap(),
                    "value": "after-refusal",
                }),
            );
            assert!(!fenced.is_error(), "fence write failed: {}", fenced.text());
            let state = wait_for_journal_value(journal, "keyboard-input", "after-refusal");
            assert_eq!(state["txt-input"]["value"], "");
            assert_eq!(state["lbl-input-mirror"]["text"], "mirror=");
            assert_eq!(
                state["lbl-input-payload"]["text"],
                payload.borrow().as_str()
            );
            response.text().to_owned()
        },
        |message, mut passed| {
            passed.extend([OracleKind::FixtureState, OracleKind::Protocol]);
            passed.sort();
            passed.dedup();
            Observation::refused(
                RefusalCode::BackgroundUnavailable,
                passed,
                message,
                Evidence::default(),
            )
        },
    );
}

/// A snapshot that includes the page. Chromium builds its accessibility tree
/// lazily after the first UIA client touches it, so early snapshots can come
/// back without the page.
fn page_snapshot(driver: &mut McpDriver, pid: i64, wid: u64) -> ToolResponse {
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let state = snapshot(driver, pid, wid);
        if ax::element_index_by_id(state.tree_text(), "txt-input").is_some() {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "WebView2 page missing from the accessibility tree: {}",
            state.tree_text()
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn wait_for_journal_value(journal: &FixtureJournal, id: &str, expected: &str) -> serde_json::Value {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let state = journal.snapshot();
        if state[id]["value"] == expected {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "WebView2 fixture journal {id:?} value did not reach {expected:?}: {state}"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ── element geometry from the accessibility tree ───────────────────────────
//
// The web hosts used to learn the Increment button position from the `page`
// tool's DOM actions. Those are gone, so the position now comes from
// `get_window_state`: every element row carries `screenshot_frame`, its
// rectangle in pixels of the screenshot returned by the same call, which is
// the space window-local `x`/`y` clicks use.

/// Index, token and screenshot-pixel centre of the Increment button.
struct ButtonTarget {
    token: String,
    x: f64,
    y: f64,
}

fn find_button(driver: &mut McpDriver, pid: i64, wid: u64, label: &str) -> ButtonTarget {
    // Chromium builds its accessibility tree lazily after the first UIA
    // client touches it, so the first snapshots can come back without the page.
    let deadline = Instant::now() + Duration::from_secs(15);
    loop {
        let state = snapshot(driver, pid, wid);
        let found = state.structured()["elements"]
            .as_array()
            .and_then(|elements| {
                elements.iter().find(|e| {
                    e["label"].as_str() == Some(label)
                        && e["role"]
                            .as_str()
                            .is_some_and(|r| r.to_ascii_lowercase().contains("button"))
                        && e["screenshot_frame"]["w"].as_i64().unwrap_or(0) > 0
                })
            })
            .map(|e| {
                let f = &e["screenshot_frame"];
                let c = |a: &str, b: &str| f[a].as_f64().unwrap() + f[b].as_f64().unwrap() / 2.0;
                ButtonTarget {
                    token: e["element_token"].as_str().unwrap_or_default().to_owned(),
                    x: c("x", "w"),
                    y: c("y", "h"),
                }
            });
        if let Some(target) = found {
            return target;
        }
        assert!(
            Instant::now() < deadline,
            "no {label:?} button with a screenshot_frame in the accessibility tree: {}",
            state.tree_text()
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

fn click_px(
    driver: &mut McpDriver,
    pid: i64,
    wid: u64,
    t: &ButtonTarget,
    mode: &str,
) -> ToolResponse {
    let click = driver.call(
        "click",
        serde_json::json!({
            "pid": pid, "window_id": wid, "x": t.x, "y": t.y, "delivery_mode": mode
        }),
    );
    assert!(
        !click.is_error(),
        "PX {mode} click failed: {}",
        click.text()
    );
    click
}

fn assert_page_marker(driver: &mut McpDriver, pid: i64, wid: u64) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let page = driver.call(
            "page",
            serde_json::json!({ "pid": pid, "window_id": wid, "action": "get_text" }),
        );
        if page.text().contains("WEB_HARNESS_MARKER_v1") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "page get_text never showed the marker: {:?}",
            page.text()
        );
        std::thread::sleep(Duration::from_millis(250));
    }
}

// ── WebView2 ─────────────────────────────────────────────────────────────────

#[test]
#[ignore]
fn harness_webview_left_click_px_background() {
    let case = native_background_case(
        "webview2",
        "left_click",
        Targeting::Px,
        DriverRoute::Composite,
    );
    let target = RefCell::new(None);
    let fg_done = Cell::new(false);
    run_web_case_with_preparation(
        case,
        "webview2",
        webview_exe(),
        "CuaTestHarness WebView [ready",
        |pid, wid, driver, journal| {
            wait_for_journal_text(journal, "lbl-counter", "counter=0");
            let t = find_button(driver, pid, wid, "Increment");
            // Foreground click proves the tree-derived pixel is on the button.
            click_px(driver, pid, wid, &t, "foreground");
            wait_for_journal_text(journal, "lbl-counter", "counter=1");
            fg_done.set(true);
            *target.borrow_mut() = Some(t);
        },
        |pid, wid, driver, journal| {
            assert!(fg_done.get(), "foreground geometry probe did not run");
            let t = target.borrow();
            let t = t
                .as_ref()
                .expect("no PX target from the accessibility tree");
            let click = click_px(driver, pid, wid, t, "background");
            wait_for_journal_text(journal, "lbl-counter", "counter=2");
            let route = click.action_route();
            assert!(
                matches!(route, Some("accessibility" | "synthetic_events")),
                "WebView2 PX background click used an unsupported driver route {route:?}: {}",
                click.text(),
            );
        },
        |(), passed| Observation::delivered_with_fixture_state(passed),
    );
}

#[test]
#[ignore]
fn harness_webview_page_tool() {
    // `page get_text` still reads the page, and the Increment button found in
    // the accessibility tree still moves the DOM counter.
    let case = native_background_case(
        "webview2",
        "page_roundtrip",
        Targeting::Px,
        DriverRoute::Composite,
    );
    run_web_case_with_preparation(
        case,
        "webview2",
        webview_exe(),
        "CuaTestHarness WebView [ready",
        |_, _, _, _| {},
        |pid, wid, driver, journal| {
            assert_page_marker(driver, pid, wid);
            let t = find_button(driver, pid, wid, "Increment");
            click_px(driver, pid, wid, &t, "background");
            wait_for_journal_text(journal, "lbl-counter", "counter=1");
        },
        |(), passed| Observation::delivered_with_fixture_state(passed),
    );
}

// ── Electron ─────────────────────────────────────────────────────────────────

#[test]
#[ignore]
fn harness_electron_page_tool() {
    let case = native_background_case(
        "electron",
        "page_execute",
        Targeting::Px,
        DriverRoute::Composite,
    );
    run_web_case_with_preparation(
        case,
        "electron",
        electron_exe(),
        "CuaTestHarness Electron",
        |_, _, _, _| {},
        |pid, wid, driver, journal| {
            assert_page_marker(driver, pid, wid);
            let t = find_button(driver, pid, wid, "Increment");
            click_px(driver, pid, wid, &t, "background");
            wait_for_journal_text(journal, "lbl-counter", "counter=1");
        },
        |(), passed| Observation::delivered_with_fixture_state(passed),
    );
}

/// Click the Increment button through its snapshot element token (the
/// replacement for the removed `page click_element` selector click).
#[test]
#[ignore]
fn harness_electron_click_element() {
    let case = native_background_case(
        "electron",
        "click_element_probe",
        Targeting::Px,
        DriverRoute::Composite,
    );
    run_web_case_with_preparation(
        case,
        "electron",
        electron_exe(),
        "CuaTestHarness Electron",
        |_, _, _, _| {},
        |pid, wid, driver, journal| {
            let t = find_button(driver, pid, wid, "Increment");
            let click = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid, "window_id": wid, "element_token": t.token,
                    "delivery_mode": "background"
                }),
            );
            assert!(!click.is_error(), "element click failed: {}", click.text());
            wait_for_journal_text(journal, "lbl-counter", "counter=1");
        },
        |(), passed| Observation::delivered_with_fixture_state(passed),
    );
}

// ── Electron minimized snapshot ──────────────────────────────────────────────

fn wait_for_iconic(hwnd: HWND, iconic: bool) {
    let deadline = Instant::now() + Duration::from_secs(2);
    while unsafe { IsIconic(hwnd) }.as_bool() != iconic {
        assert!(
            Instant::now() < deadline,
            "Electron window did not reach iconic={iconic}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

#[test]
#[ignore]
fn harness_electron_minimized_snapshot_click_refuses_without_side_effects() {
    let case = CaseSpec::delivered(
        "windows-electron-minimized-snapshot-click-refusal",
        "electron",
        "electron",
        "left_click",
        Targeting::Ax,
        Delivery::Background,
        Scope::Window,
        DriverRoute::PostMessage,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::Cursor,
            OracleKind::NoLeakedInput,
            OracleKind::Protocol,
        ],
    )
    .expecting_refusal(vec![RefusalCode::ElementNotVisible]);
    let token = RefCell::new(None);
    run_web_case_with_preparation(
        case,
        "electron",
        electron_exe(),
        "CuaTestHarness Electron",
        |pid, wid, driver, journal| {
            wait_for_journal_text(journal, "lbl-counter", "counter=0");
            // A visible read first, so the minimized read below sees the
            // renderer's accessibility tree.
            let _ = snapshot(driver, pid, wid);
            let hwnd = HWND(wid as *mut _);
            let _ = unsafe { ShowWindow(hwnd, SW_MINIMIZE) };
            wait_for_iconic(hwnd, true);
            let minimized = snapshot(driver, pid, wid);
            let idx = ax::element_index_by_id(minimized.tree_text(), "btn-increment")
                .expect("btn-increment not in the minimized snapshot");
            token.replace(Some(minimized.element_token(idx).to_owned()));
            let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            wait_for_iconic(hwnd, false);
        },
        |pid, wid, driver, journal| {
            let token = token
                .take()
                .expect("minimized snapshot did not set a token");
            let response = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid,
                    "window_id": wid,
                    "element_token": token,
                    "delivery_mode": "background"
                }),
            );
            assert!(
                response.is_error(),
                "click with a minimized-snapshot token reported success: {}",
                response.text()
            );
            assert_eq!(response.structured()["status"], "refused");
            assert_eq!(
                response.structured()["refusal"]["code"],
                "element_not_visible"
            );
            std::thread::sleep(Duration::from_millis(300));
            wait_for_journal_text(journal, "lbl-counter", "counter=0");
            response.text().to_owned()
        },
        |message, mut passed| {
            passed.extend([OracleKind::FixtureState, OracleKind::Protocol]);
            passed.sort();
            passed.dedup();
            Observation::refused(
                RefusalCode::ElementNotVisible,
                passed,
                message,
                Evidence::default(),
            )
        },
    );
}
