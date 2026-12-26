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
use windows::Win32::Foundation::{HWND, POINT, RECT};
use windows::Win32::UI::WindowsAndMessaging::{
    GetAncestor, GetClassNameW, GetForegroundWindow, GetWindowPlacement, GetWindowRect,
    GetWindowTextW, GetWindowThreadProcessId, IsIconic, SetWindowPlacement, ShowWindow,
    WindowFromPoint, GA_ROOT, SW_MINIMIZE, SW_SHOWNOACTIVATE, WINDOWPLACEMENT,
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
// Each element in `get_window_state` carries `screenshot_frame`, its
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
            "get_window_state",
            serde_json::json!({ "pid": pid, "window_id": wid, "include_screenshot": false }),
        );
        if page.text().contains("WEB_HARNESS_MARKER_v1") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "window accessibility tree never showed the marker: {:?}",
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
fn harness_webview_accessibility_marker() {
    // Observe the page and find the Increment button through accessibility.
    // The fixture journal independently verifies the DOM update.
    let case = native_background_case(
        "webview2",
        "webview_accessibility",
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
fn harness_electron_accessibility_marker() {
    let case = native_background_case(
        "electron",
        "electron_accessibility",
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

/// Click the Increment button through its snapshot element token.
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

/// A button that moved after its snapshot is clicked where it is now, not where
/// the snapshot saw it.
#[test]
#[ignore]
fn harness_electron_click_follows_moved_button() {
    let case = native_background_case(
        "electron",
        "click_moved_button",
        Targeting::Ax,
        DriverRoute::PostMessage,
    );
    let target = RefCell::new(None);
    run_web_case_with_preparation(
        case,
        "electron",
        electron_exe(),
        "CuaTestHarness Electron",
        |pid, wid, driver, journal| {
            let decoy = find_button(driver, pid, wid, "Reset");
            // The latest read owns the live tokens, so read Increment last.
            let increment = find_button(driver, pid, wid, "Increment");
            right_click_foreground(
                driver,
                serde_json::json!({ "pid": pid, "window_id": wid, "x": decoy.x, "y": decoy.y }),
            );
            wait_for_journal_text(journal, "lbl-counter", "counter=swapped");
            // Let the accessibility tree take the new layout before the
            // sentinel covers the window and throttles its renderer.
            std::thread::sleep(Duration::from_millis(500));
            target.replace(Some(increment));
        },
        |pid, wid, driver, journal| {
            let target = target.take().expect("no Increment button was prepared");
            let click = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid, "window_id": wid, "element_token": target.token,
                    "delivery_mode": "background"
                }),
            );
            assert!(!click.is_error(), "moved click failed: {}", click.text());
            wait_for_journal_text(journal, "lbl-counter", "counter=1");
            // The old place does hold the decoy: a click there resets.
            click_px(driver, pid, wid, &target, "background");
            wait_for_journal_text(journal, "lbl-counter", "counter=0");
        },
        |(), passed| Observation::delivered_with_fixture_state(passed),
    );
}

fn right_click_foreground(driver: &mut McpDriver, mut target: serde_json::Value) {
    target["button"] = serde_json::json!("right");
    target["delivery_mode"] = serde_json::json!("foreground");
    let click = driver.call("click", target);
    assert!(!click.is_error(), "right click failed: {}", click.text());
}

fn select_token(driver: &mut McpDriver, pid: i64, wid: u64) -> String {
    let state = page_snapshot(driver, pid, wid);
    let index = ax::element_index_by_id(state.tree_text(), "cbo-color")
        .expect("select missing from the Electron snapshot");
    state.element_token(index).to_owned()
}

fn press_background(
    driver: &mut McpDriver,
    pid: i64,
    wid: u64,
    token: &str,
    key: &str,
) -> ToolResponse {
    driver.call(
        "press_key",
        serde_json::json!({
            "pid": pid, "window_id": wid, "element_token": token,
            "key": key, "delivery_mode": "background"
        }),
    )
}

/// A covered page ignores posted keys, so the arrow is refused there. It steps
/// the select once the page is visible behind the foreground window.
#[test]
#[ignore]
fn harness_electron_arrow_steps_focused_select() {
    let case = native_background_case(
        "electron",
        "select_step",
        Targeting::Ax,
        DriverRoute::PostMessage,
    );
    let token = RefCell::new(String::new());
    run_web_case_with_preparation(
        case,
        "electron",
        electron_exe(),
        "CuaTestHarness Electron",
        |pid, wid, driver, journal| {
            let select = select_token(driver, pid, wid);
            // A right click focuses the select without opening its list.
            right_click_foreground(
                driver,
                serde_json::json!({ "pid": pid, "window_id": wid, "element_token": select }),
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            while journal.snapshot()["cbo-color"]["focused"] != true {
                assert!(
                    Instant::now() < deadline,
                    "select did not take focus: {}",
                    journal.snapshot()
                );
                std::thread::sleep(Duration::from_millis(50));
            }
            token.replace(select);
        },
        |pid, wid, driver, journal| {
            let covered = press_background(driver, pid, wid, &token.borrow(), "down");
            assert!(covered.is_error(), "covered down sent: {}", covered.raw);
            assert_eq!(covered.structured()["code"], "background_occluded");
            // The covered page publishes about once a second.
            std::thread::sleep(Duration::from_millis(2500));
            assert_eq!(journal.snapshot()["cbo-color"]["value"], "green");

            with_page_uncovered(wid, || {
                for (key, value) in [("down", "blue"), ("up", "green")] {
                    let pressed = press_background(driver, pid, wid, &token.borrow(), key);
                    assert!(!pressed.is_error(), "{key} failed: {}", pressed.raw);
                    let state = wait_for_journal_value(journal, "cbo-color", value);
                    assert_eq!(state["lbl-combo-value"]["text"], format!("color={value}"));
                }
            });
        },
        |(), passed| Observation::delivered_with_fixture_state(passed),
    );
}

#[test]
#[ignore]
fn harness_electron_arrow_refuses_unfocused_select() {
    let case = native_background_case(
        "electron",
        "select_step_unfocused",
        Targeting::Ax,
        DriverRoute::PostMessage,
    )
    .expecting_refusal(vec![RefusalCode::BackgroundUnavailable]);
    let token = RefCell::new(String::new());
    run_web_case_with_preparation(
        case,
        "electron",
        electron_exe(),
        "CuaTestHarness Electron",
        |pid, wid, driver, _| {
            token.replace(select_token(driver, pid, wid));
        },
        |pid, wid, driver, journal| {
            let mut messages = Vec::new();
            for key in ["down", "up", "down"] {
                let pressed = press_background(driver, pid, wid, &token.borrow(), key);
                assert!(pressed.is_error(), "{key} was sent: {}", pressed.raw);
                assert_eq!(pressed.structured()["code"], "background_unavailable");
                messages.push(pressed.text().to_owned());
            }
            // The covered page publishes about once a second.
            std::thread::sleep(Duration::from_millis(2500));
            let state = journal.snapshot();
            assert_eq!(state["cbo-color"]["value"], "green");
            assert_eq!(state["cbo-color"]["focused"], false);
            // The page's focused number field would have taken a stray arrow.
            assert_eq!(state["number-input"]["value"], "42");
            messages.join("\n")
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

fn window_rect(hwnd: HWND) -> RECT {
    let mut rect = RECT::default();
    unsafe { GetWindowRect(hwnd, &mut rect) }.expect("read window bounds");
    rect
}

fn describe_window(hwnd: HWND) -> String {
    let (mut class, mut title, mut pid) = ([0u16; 128], [0u16; 128], 0);
    let (class_len, title_len) = unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        (
            GetClassNameW(hwnd, &mut class),
            GetWindowTextW(hwnd, &mut title),
        )
    };
    format!(
        "{hwnd:?} class={:?} pid={pid} title={:?} rect={:?}",
        String::from_utf16_lossy(&class[..class_len as usize]),
        String::from_utf16_lossy(&title[..title_len as usize]),
        window_rect(hwnd),
    )
}

/// Wait until `expected` is the top window at a screen point.
fn wait_for_top_window((x, y): (i32, i32), expected: HWND, what: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let top = unsafe { GetAncestor(WindowFromPoint(POINT { x, y }), GA_ROOT) };
        if top == expected {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{what}: found {} at ({x},{y}), expected {}",
            describe_window(top),
            describe_window(expected)
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Run `action` while the page is visible but not foreground. The foreground
/// sentinel keeps covering one corner of the page, which shows that the action
/// did not raise it, then covers all of it again for the usual oracles.
fn with_page_uncovered(wid: u64, action: impl FnOnce()) {
    let page = HWND(wid as *mut _);
    let sentinel = unsafe { GetForegroundWindow() };
    assert_ne!(sentinel, page);
    let target = window_rect(page);
    let mut maximized = WINDOWPLACEMENT {
        length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
        ..Default::default()
    };
    unsafe { GetWindowPlacement(sentinel, &mut maximized) }.expect("read the sentinel");
    // Unmaximize the sentinel onto the page's top right corner.
    let mut cornered = maximized;
    cornered.showCmd = SW_SHOWNOACTIVATE.0 as u32;
    cornered.rcNormalPosition = RECT {
        left: target.right - 200,
        top: target.top,
        right: target.right + 60,
        bottom: target.top + 200,
    };
    unsafe { SetWindowPlacement(sentinel, &cornered) }.expect("uncover the page");
    let middle = (
        target.left.midpoint(target.right),
        target.top.midpoint(target.bottom),
    );
    let corner = (target.right - 20, target.top + 100);
    wait_for_top_window(middle, page, "the page is still covered");
    wait_for_top_window(corner, sentinel, "the sentinel left the page");
    // Chromium resumes a page shortly after it becomes visible.
    std::thread::sleep(Duration::from_secs(1));

    action();

    let top = unsafe {
        let point = POINT {
            x: corner.0,
            y: corner.1,
        };
        GetAncestor(WindowFromPoint(point), GA_ROOT)
    };
    assert_eq!(top, sentinel, "the page was raised");
    unsafe { SetWindowPlacement(sentinel, &maximized) }.expect("cover the page again");
    wait_for_top_window(middle, sentinel, "the sentinel does not cover the page");
}

/// A pixel scroll reaches a visible page behind another foreground window.
#[test]
#[ignore]
fn harness_electron_scroll_px_background_visible() {
    let case = native_background_case(
        "electron",
        "scroll_visible",
        Targeting::Px,
        DriverRoute::PostMessage,
    );
    let point = Cell::new((0.0, 0.0));
    run_web_case_with_preparation(
        case,
        "electron",
        electron_exe(),
        "CuaTestHarness Electron",
        |pid, wid, driver, _| {
            let state = page_snapshot(driver, pid, wid);
            let index = ax::element_index_by_id(state.tree_text(), "scroll-tall")
                .expect("scroll container missing from the Electron snapshot");
            let frame = state.structured()["elements"]
                .as_array()
                .and_then(|elements| elements.iter().find(|e| e["element_index"] == index))
                .map(|e| e["screenshot_frame"].clone())
                .expect("scroll container has no row");
            let center = |start: &str, size: &str| {
                frame[start].as_f64().expect("frame origin")
                    + frame[size].as_f64().expect("frame size") / 2.0
            };
            point.set((center("x", "w"), center("y", "h")));
        },
        |pid, wid, driver, journal| {
            assert_eq!(journal.snapshot()["scroll-tall"]["scrollTop"], 0);
            with_page_uncovered(wid, || {
                let (x, y) = point.get();
                let scrolled = driver.call(
                    "scroll",
                    serde_json::json!({
                        "pid": pid, "window_id": wid, "x": x, "y": y,
                        "direction": "down", "by": "page", "amount": 2,
                        "delivery_mode": "background"
                    }),
                );
                assert!(!scrolled.is_error(), "scroll failed: {}", scrolled.raw);
                let deadline = Instant::now() + Duration::from_secs(3);
                while journal.snapshot()["scroll-tall"]["scrollTop"]
                    .as_f64()
                    .unwrap_or(0.0)
                    <= 0.0
                {
                    assert!(
                        Instant::now() < deadline,
                        "the page did not scroll: {}; response={}",
                        journal.snapshot()["scroll-tall"],
                        scrolled.raw
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
            });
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
