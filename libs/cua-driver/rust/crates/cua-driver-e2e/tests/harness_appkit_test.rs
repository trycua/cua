// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Integration test against the CuaTestHarness.AppKit Swift app.
//!
//! Mirror of `harness_wpf_test.rs` for the macOS AppKit hosting pattern.
//! The harness app lives at `libs/cua-driver/tests/fixtures/apps/macos/appkit`
//! and is published into `libs/cua-driver/rust/test-apps/harness-appkit/`
//! by `libs/cua-driver/tests/fixtures/build/macos.sh`.
//!
//! Scenarios (see `libs/cua-driver/tests/fixtures/shared/scenarios.json`
//! `appkit` section):
//!   - counter        : NSButton AXPress invocation increments counter
//!   - text_body      : get_window_state extracts known marker text
//!   - text_input     : type_text into NSTextField updates mirror label
//!   - click_target   : right_click / double_click recognised by NSView
//!   - scroll_target  : scroll updates VerticalOffset label
//!   - ns_menubar     : main menubar item enumerable (Mac-specific)
//!   - save_sheet     : NSSavePanel sheet acts through its window
//!
//! Run locally (after `libs/cua-driver/tests/fixtures/build/macos.sh`):
//!   cargo test --test harness_appkit_test -- --ignored --nocapture
//!
//! Tests are `#[ignore]` so they don't run in plain `cargo test`.
//!
//! The macOS lane preflight verifies the installed daemon identity and TCC
//! grants before these tests run. Missing fixtures or AX trees fail here too.

#![cfg(target_os = "macos")]

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

use cua_driver_testkit::ax::{element_index_by_id, element_index_containing, has_id, looks_empty};
use cua_driver_testkit::e2e::{
    execute_case, native_background_case, native_foreground_case, native_readonly_case,
    recording_evidence, Delivery, DriverRoute, Evidence, Observation, OracleKind, RefusalCode,
    Targeting,
};
use cua_driver_testkit::observer::{NativeObserver, ObserverBackend, TargetWindow};
use cua_driver_testkit::sentinel::{run_with_background_oracles, ForegroundSentinel};
use cua_driver_testkit::{Driver, McpDriver, ToolResponse};

#[path = "support/pixels.rs"]
mod pixels;
use pointer::snapshot as snapshot_elements;
#[path = "support/pointer.rs"]
mod pointer;

#[path = "support/appkit_snapshot_publication.rs"]
mod snapshot_publication;

// ── paths ────────────────────────────────────────────────────────────────────

fn harness_app() -> PathBuf {
    if let Ok(p) = std::env::var("HARNESS_APPKIT_APP") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    cua_driver_testkit::harness_app("harness-appkit", "CuaTestHarness.AppKit.app")
}

fn harness_exe() -> PathBuf {
    harness_app().join("Contents/MacOS/CuaTestHarness.AppKit")
}

// ── harness fixture ──────────────────────────────────────────────────────────

struct Harness {
    _app: Child,
    pid: u32,
}

impl Harness {
    fn launch() -> Self {
        Self::launch_with_command_oracle(None)
    }

    fn launch_with_command_oracle(command_oracle: Option<&Path>) -> Self {
        Self::launch_with_oracles(command_oracle, None)
    }

    fn launch_with_oracles(command_oracle: Option<&Path>, pointer_oracle: Option<&Path>) -> Self {
        Self::launch_with_options(command_oracle, pointer_oracle, false)
    }

    fn launch_with_options(
        command_oracle: Option<&Path>,
        pointer_oracle: Option<&Path>,
        keep_ordered_front: bool,
    ) -> Self {
        Self::spawn(
            command_oracle,
            pointer_oracle,
            keep_ordered_front,
            None,
            &[],
        )
        .presented()
    }

    /// Launch with the opt-in erroring toggles (`erroring_toggles` scenario).
    fn launch_with_erroring_toggles() -> Self {
        Self::spawn(
            None,
            None,
            false,
            None,
            &[("CUA_APPKIT_ERRORING_TOGGLES", "1")],
        )
        .presented()
    }

    /// Launch with the opt-in disabled checkbox (`disabled_control` scenario).
    fn launch_with_disabled_control() -> Self {
        Self::spawn(
            None,
            None,
            false,
            None,
            &[("CUA_APPKIT_DISABLED_CONTROL", "1")],
        )
        .presented()
    }

    /// Launch with the opt-in task controls, among them the Note field
    /// (`txt-note`), recording their state at `state_path`.
    fn launch_with_task_controls(state_path: &Path) -> Self {
        let state_path = state_path.to_str().expect("UTF-8 task state path");
        Self::spawn(
            None,
            None,
            false,
            None,
            &[("CUA_APPKIT_TASK_STATE", state_path)],
        )
        .presented()
    }

    /// Launch with the opt-in Save sheet button (`save_sheet` scenario).
    fn launch_with_save_sheet() -> Self {
        Self::spawn(None, None, false, None, &[("CUA_APPKIT_SAVE_SHEET", "1")]).presented()
    }

    fn presented(self) -> Self {
        // Settle for window creation + activation.
        std::thread::sleep(Duration::from_millis(800));
        self.await_presented();
        self
    }

    /// Launch a harness that holds off entering its run loop for `delay`
    /// after registering its window, without waiting for its launch posture.
    fn launch_slowly(delay: Duration) -> Self {
        Self::spawn(None, None, false, Some(delay), &[])
    }

    fn spawn(
        command_oracle: Option<&Path>,
        pointer_oracle: Option<&Path>,
        keep_ordered_front: bool,
        launch_delay: Option<Duration>,
        env: &[(&str, &str)],
    ) -> Self {
        let exe = harness_exe();
        assert!(
            exe.exists(),
            "required AppKit harness is missing at {exe:?}; run the fixture build"
        );
        // Launch the binary directly (not via `open`) so we control the pid
        // and can kill it cleanly on Drop. The app still installs an AppKit
        // window via NSApp.run().
        let mut command = Command::new(&exe);
        command.stdout(Stdio::null()).stderr(Stdio::null());
        if let Some(path) = command_oracle {
            command.env("CUA_APPKIT_COMMAND_ORACLE", path);
        }
        if let Some(path) = pointer_oracle {
            command.env("CUA_APPKIT_POINTER_ORACLE", path);
        }
        if keep_ordered_front {
            command.env("CUA_APPKIT_KEEP_ORDERED_FRONT", "1");
        }
        if let Some(delay) = launch_delay {
            command.env("CUA_APPKIT_LAUNCH_DELAY_MS", delay.as_millis().to_string());
        }
        command.envs(env.iter().copied());
        let app = command
            .spawn()
            .unwrap_or_else(|error| panic!("launch AppKit harness {exe:?}: {error}"));
        let pid = app.id();
        Self { _app: app, pid }
    }

    /// Wait until the harness has finished launching and shows its window.
    ///
    /// Its window is registered with WindowServer before the app enters its
    /// run loop, so `find_window` can succeed while every accessibility
    /// request still fails. On a cold hosted runner the first launch spends
    /// seconds in that state; a case must not start there.
    fn await_presented(&self) {
        let deadline = Instant::now() + HARNESS_LAUNCH_TIMEOUT;
        while !cua_driver_testkit::observer::macos::application_presented(self.pid) {
            assert!(
                Instant::now() < deadline,
                "AppKit harness pid {} did not finish launching and show its window within {:?}",
                self.pid,
                HARNESS_LAUNCH_TIMEOUT
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Upper bound for a harness launch, cold first launches included.
const HARNESS_LAUNCH_TIMEOUT: Duration = Duration::from_secs(20);

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self._app.kill();
        let _ = self._app.wait();
        std::thread::sleep(Duration::from_millis(200));
    }
}

// ── window / element helpers ─────────────────────────────────────────────────

struct FrontWindow {
    window_id: u64,
    z_index: i64,
    app_name: String,
    title: String,
}

impl std::fmt::Display for FrontWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "window {} (z_index {}, {} {:?})",
            self.window_id, self.z_index, self.app_name, self.title
        )
    }
}

/// The window WindowServer ranks first in the global layer-0 order, read from
/// `list_windows` (`z_index`: higher values are closer to the front) so the
/// observation does not depend on the tool under test.
fn front_layer_zero_window(driver: &mut McpDriver) -> Option<FrontWindow> {
    let response = driver.call("list_windows", serde_json::json!({"on_screen_only": true}));
    response.structured()["windows"]
        .as_array()?
        .iter()
        .filter(|window| window["layer"].as_i64() == Some(0))
        .filter_map(|window| {
            Some(FrontWindow {
                window_id: window["window_id"].as_u64()?,
                z_index: window["z_index"].as_i64()?,
                app_name: window["app_name"].as_str().unwrap_or_default().to_owned(),
                title: window["title"].as_str().unwrap_or_default().to_owned(),
            })
        })
        .max_by_key(|window| window.z_index)
}

/// Poll the global layer-0 order until `window_id` leads it, up to 3s, and
/// return the last observation so a caller can name whatever leads instead.
fn await_front_layer_zero_window(driver: &mut McpDriver, window_id: u64) -> Option<FrontWindow> {
    let deadline = Instant::now() + Duration::from_secs(3);
    loop {
        let front = front_layer_zero_window(driver);
        if front.as_ref().map(|window| window.window_id) == Some(window_id)
            || Instant::now() >= deadline
        {
            return front;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn element_by_id(snapshot: &ToolResponse, identifier: &str) -> serde_json::Value {
    let index = element_index_by_id(snapshot.tree_text(), identifier)
        .unwrap_or_else(|| panic!("{identifier} element_index not found"));
    snapshot.element(index).clone()
}

fn element_token_by_id(snapshot: &ToolResponse, identifier: &str) -> String {
    let index = element_index_by_id(snapshot.tree_text(), identifier)
        .unwrap_or_else(|| panic!("{identifier} element_index not found"));
    snapshot.element_token(index).to_owned()
}

/// The AppKit harness's `activations=` count (`disabled_control` scenario).
fn activations(snapshot: &ToolResponse) -> u64 {
    snapshot
        .tree_text()
        .split("activations=")
        .nth(1)
        .and_then(|rest| rest.split(|c: char| !c.is_ascii_digit()).next())
        .and_then(|count| count.parse().ok())
        .unwrap_or_else(|| panic!("no activations= label:\n{}", snapshot.tree_text()))
}

fn element_pixel_frame(snapshot: &ToolResponse, identifier: &str) -> pixels::Rect {
    let index = element_index_by_id(snapshot.tree_text(), identifier)
        .unwrap_or_else(|| panic!("{identifier} element_index not found"));
    pixels::project(snapshot, index, pixels::window_bounds(snapshot))
}

fn run_case(
    case: cua_driver_testkit::e2e::CaseSpec,
    test: impl FnOnce(u32, u64, &mut McpDriver) -> Observation,
) {
    run_case_with(case, Harness::launch, test);
}

fn run_case_with(
    case: cua_driver_testkit::e2e::CaseSpec,
    launch: impl FnOnce() -> Harness,
    test: impl FnOnce(u32, u64, &mut McpDriver) -> Observation,
) {
    let cell_id = case.cell_id.clone();
    let delivery = case.delivery;
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_macos_daemon_proxy_named(&cell_id)
            .expect("start installed macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let harness = launch();
        let (wid, _) = driver
            .find_window(harness.pid as i64, "CuaTestHarness AppKit")
            .expect("AppKit main window not found");
        if delivery != Delivery::Background {
            driver.start_behavior_recording();
        }
        test(harness.pid, wid, &mut driver)
    });
}

fn run_background_case(
    action: &str,
    route: DriverRoute,
    test: impl FnOnce(u32, u64, &mut McpDriver),
) {
    run_background_case_targeting(action, Targeting::Ax, route, test);
}

fn run_background_case_targeting(
    action: &str,
    targeting: Targeting,
    route: DriverRoute,
    test: impl FnOnce(u32, u64, &mut McpDriver),
) {
    run_case(
        native_background_case("appkit", action, targeting, route),
        |pid, wid, driver| {
            let (_, passed) = run_with_background_oracles(
                driver,
                TargetWindow {
                    pid,
                    native_id: wid,
                },
                |driver| test(pid, wid, driver),
            )
            .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
            Observation::delivered_with_fixture_state(passed)
        },
    );
}

// ── tests ────────────────────────────────────────────────────────────────────

#[test]
#[ignore]
fn harness_appkit_exact_activation_with_agent_cursor() {
    let mut case = native_foreground_case(
        "appkit",
        "exact_activation_with_agent_cursor",
        Targeting::NotApplicable,
        DriverRoute::WindowState,
    );
    case.oracles.extend([OracleKind::Focus, OracleKind::Cursor]);
    run_case(case, |pid, wid, driver| {
        let snapshot = snapshot_elements(driver, pid, wid);
        assert!(!snapshot.is_error(), "snapshot: {}", snapshot.text());
        let target = TargetWindow {
            pid,
            native_id: wid,
        };
        let observer = NativeObserver::new();
        let before = observer.snapshot(target).expect("observe native desktop");
        let socket = std::env::var("CUA_E2E_MACOS_DAEMON_SOCKET")
            .expect("canonical installed daemon socket");
        let mut peer = McpDriver::spawn_daemon_proxy_unrecorded(&socket)
            .expect("start concurrent cursor session");
        let verifies_target = |response: &ToolResponse| {
            let state = response.structured();
            !response.is_error()
                && state["activated"] == true
                && state["exact_window_effect"]["verified"] == true
                && state["front_window_id"].as_u64() == Some(wid)
                && state["pid"].as_u64() == Some(u64::from(pid))
        };
        let stopped = std::sync::atomic::AtomicBool::new(false);
        let (ready, started) = std::sync::mpsc::sync_channel(1);
        let activated = std::thread::scope(|scope| {
            let moving = scope.spawn(|| {
                let snapshot = snapshot_elements(&mut peer, pid, wid);
                assert!(!snapshot.is_error(), "peer snapshot: {}", snapshot.text());
                let shown = peer.call("set_agent_cursor", serde_json::json!({"enabled": true}));
                assert!(!shown.is_error(), "show cursor: {}", shown.text());
                let deadline = std::time::Instant::now() + Duration::from_secs(60);
                let mut first = true;
                let mut x = 120;
                while !stopped.load(std::sync::atomic::Ordering::Relaxed)
                    && std::time::Instant::now() < deadline
                {
                    let moved = peer.call(
                        "hover",
                        serde_json::json!({
                            "target": {"kind": "window", "pid": pid, "window_id": wid},
                            "x": x,
                            "y": 100
                        }),
                    );
                    assert!(!moved.is_error(), "agent cursor: {}", moved.text());
                    if first {
                        ready.send(()).expect("cursor readiness");
                        first = false;
                    }
                    x = if x == 120 { 121 } else { 120 };
                    std::thread::sleep(Duration::from_millis(20));
                }
                assert!(
                    stopped.load(std::sync::atomic::Ordering::Relaxed),
                    "cursor producer expired before the activation interval completed"
                );
            });
            started
                .recv_timeout(Duration::from_secs(15))
                .expect("live cursor ready");
            let mut result = driver.call(
                "bring_to_front",
                serde_json::json!({"pid": pid, "window_id": wid}),
            );
            for _ in 1..20 {
                if !verifies_target(&result) {
                    break;
                }
                result = driver.call(
                    "bring_to_front",
                    serde_json::json!({"pid": pid, "window_id": wid}),
                );
            }
            stopped.store(true, std::sync::atomic::Ordering::Relaxed);
            moving.join().expect("concurrent cursor transport");
            result
        });
        assert!(
            verifies_target(&activated),
            "active agent cursor must not invalidate exact activation: {}",
            activated.raw
        );
        let after = observer.snapshot(target).expect("observe activated target");
        assert_eq!(after.foreground, Some(u64::from(pid)));
        assert_eq!(after.cursor_pos, before.cursor_pos, "real pointer moved");
        Observation::delivered_with_fixture_state(vec![OracleKind::Focus, OracleKind::Cursor])
    });
}

#[test]
#[ignore]
fn harness_appkit_exact_activation_ignores_competing_application_window() {
    let mut case = native_foreground_case(
        "appkit",
        "exact_activation_competing_window",
        Targeting::NotApplicable,
        DriverRoute::WindowState,
    );
    case.oracles.push(OracleKind::Cursor);
    run_case(case, |pid, wid, driver| {
        let competitor = Harness::launch_with_options(None, None, true);
        let (competing_wid, _) = driver
            .find_window(competitor.pid as i64, "CuaTestHarness AppKit")
            .expect("find competing ordinary window");
        assert_ne!(competing_wid, wid);
        let snapshot = snapshot_elements(driver, pid, wid);
        assert!(!snapshot.is_error(), "target snapshot: {}", snapshot.text());
        let observer = NativeObserver::new();
        let target = TargetWindow {
            pid,
            native_id: wid,
        };
        let before = observer.snapshot(target).expect("observe competing window");
        let front = await_front_layer_zero_window(driver, competing_wid);
        let leader = front
            .as_ref()
            .map(FrontWindow::to_string)
            .unwrap_or_else(|| "no on-screen layer-0 window".to_owned());
        assert_eq!(
            front.map(|window| window.window_id),
            Some(competing_wid),
            "competing window {competing_wid} must lead the global layer-0 order before \
             bring_to_front; list_windows ranks {leader} first"
        );
        let response = driver.call(
            "bring_to_front",
            serde_json::json!({"pid": pid, "window_id": wid}),
        );
        assert!(
            !response.is_error(),
            "another application ordering its window front must not unverify activation: {}",
            response.raw
        );
        assert_eq!(response.structured()["activated"], true);
        assert_eq!(
            response.structured()["exact_window_effect"]["verified"],
            true
        );
        let after = observer.snapshot(target).expect("observe activated target");
        assert_eq!(after.cursor_pos, before.cursor_pos, "real pointer moved");
        Observation::delivered_with_fixture_state(vec![OracleKind::Cursor])
    });
}

#[test]
#[ignore]
fn harness_appkit_foreground_single_click_has_one_ordered_native_pair() {
    let case = native_foreground_case(
        "appkit",
        "single_click_native_pair",
        Targeting::Px,
        DriverRoute::MacosCgEventHid,
    );
    execute_case(case, |evidence| {
        let mut driver =
            McpDriver::spawn_macos_daemon_proxy_named("appkit-single-click-native-pair")
                .expect("start macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let directory = tempfile::tempdir().expect("create native pointer journal directory");
        let journal = directory.path().join("pointer.jsonl");
        std::fs::write(&journal, "").expect("initialize native pointer journal");
        let harness = Harness::launch_with_oracles(None, Some(&journal));
        let (wid, _) = driver
            .find_window(harness.pid as i64, "CuaTestHarness AppKit")
            .expect("find native receiver window");
        driver.start_behavior_recording();
        let read_events = || -> Vec<serde_json::Value> {
            std::fs::read_to_string(&journal)
                .expect("read native pointer journal")
                .lines()
                .map(|line| serde_json::from_str(line).expect("parse native pointer event"))
                .collect()
        };
        let initial = read_events();
        assert_eq!(
            initial.len(),
            1,
            "receiver must be idle before the request: {initial:?}"
        );
        assert_eq!(initial[0]["kind"], "ready");
        assert_eq!(initial[0]["window_id"].as_u64(), Some(wid));
        let snapshot = snapshot_elements(&mut driver, harness.pid, wid);
        assert!(
            !snapshot.is_error(),
            "capture receiver: {}",
            snapshot.text()
        );
        let width = snapshot.structured()["screenshot_width"]
            .as_f64()
            .expect("screenshot width");
        let height = snapshot.structured()["screenshot_height"]
            .as_f64()
            .expect("screenshot height");
        assert!(width > 0.0 && height > 0.0);
        let response = driver.call(
            "click",
            serde_json::json!({
                "pid": harness.pid,
                "window_id": wid,
                "x": width / 2.0,
                "y": height / 2.0,
                "count": 1,
                "delivery_mode": "foreground"
            }),
        );
        assert!(
            !response.is_error(),
            "single click request failed: {}",
            response.text()
        );
        std::thread::sleep(Duration::from_millis(750));
        let events = read_events();
        let received: Vec<&serde_json::Value> = events[1..]
            .iter()
            .filter(|event| event["kind"] != "moved")
            .collect();
        assert_eq!(
        received.len(),
        2,
        "one request must deliver one native down/up pair: {received:?}; receiver={initial:?}; screenshot={width}x{height}"
    );
        assert_eq!(received[0]["kind"], "down");
        assert_eq!(received[1]["kind"], "up");
        let expected_x = initial[0]["width"].as_f64().unwrap() / 2.0;
        let expected_y = initial[0]["height"].as_f64().unwrap() / 2.0;
        // A view that arms a control on pointer movement must see the pointer
        // arrive at the target before the press, as with a physical mouse.
        let down_index = events
            .iter()
            .position(|event| event["kind"] == "down")
            .expect("down event");
        assert!(
            events[1..down_index]
                .iter()
                .any(|event| event["kind"] == "moved"
                    && event["window_id"].as_u64() == Some(wid)
                    && (event["x"].as_f64().unwrap() - expected_x).abs() <= 1.0
                    && (event["y"].as_f64().unwrap() - expected_y).abs() <= 1.0),
            "the pointer must move to the target before the press: {events:?}"
        );
        for event in &received {
            assert_eq!(event["window_id"].as_u64(), Some(wid));
            assert_eq!(event["click_count"], 1);
            assert!(
                (event["x"].as_f64().unwrap() - expected_x).abs() <= 1.0,
                "wrong horizontal target: {event}"
            );
            assert!(
                (event["y"].as_f64().unwrap() - expected_y).abs() <= 1.0,
                "wrong vertical target: {event}"
            );
        }
        assert!(
            received[0]["timestamp"].as_f64().unwrap()
                <= received[1]["timestamp"].as_f64().unwrap()
        );
        println!("native pointer events: {received:?}");
        Observation::delivered_with_fixture_state(vec![])
    });
}

#[test]
#[ignore]
fn harness_appkit_middle_click_px_background_reaches_exact_window() {
    let case = native_background_case(
        "appkit",
        "middle_click",
        Targeting::Px,
        DriverRoute::MacosCgEventPid,
    );
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_macos_daemon_proxy_named("appkit-middle-click")
            .expect("start macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let directory = tempfile::tempdir().expect("create middle-click journal directory");
        let journal = directory.path().join("pointer.jsonl");
        std::fs::write(&journal, "").expect("initialize native pointer journal");
        let harness = Harness::launch_with_oracles(None, Some(&journal));
        let (wid, _) = driver
            .find_window(harness.pid as i64, "CuaTestHarness AppKit")
            .expect("find middle-click receiver window");
        let read_events = || -> Vec<serde_json::Value> {
            std::fs::read_to_string(&journal)
                .expect("read native pointer journal")
                .lines()
                .map(|line| serde_json::from_str(line).expect("parse native pointer event"))
                .collect()
        };
        let initial = read_events();
        assert_eq!(initial.len(), 1, "receiver must be idle: {initial:?}");
        assert_eq!(initial[0]["kind"], "ready");
        assert_eq!(initial[0]["window_id"].as_u64(), Some(wid));
        let snapshot = snapshot_elements(&mut driver, harness.pid, wid);
        assert!(
            !snapshot.is_error(),
            "capture receiver: {}",
            snapshot.text()
        );
        let width = snapshot.structured()["screenshot_width"]
            .as_f64()
            .expect("screenshot width");
        let height = snapshot.structured()["screenshot_height"]
            .as_f64()
            .expect("screenshot height");
        let (_, passed) = run_with_background_oracles(
            &mut driver,
            TargetWindow {
                pid: harness.pid,
                native_id: wid,
            },
            |driver| {
                let response = driver.call(
                    "click",
                    serde_json::json!({
                        "pid": harness.pid, "window_id": wid,
                        "x": width / 2.0, "y": height / 2.0,
                        "button": "middle", "delivery_mode": "background"
                    }),
                );
                assert!(
                    !response.is_error(),
                    "middle-click request: {}",
                    response.text()
                );
                assert_eq!(response.action_delivery_mode(), Some("background"));
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let events = read_events();
                    if events.iter().any(|event| event["kind"] == "middle_up") {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "middle-click did not arrive: {events:?}"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
                std::thread::sleep(Duration::from_millis(750));
                let events = read_events();
                let received: Vec<&serde_json::Value> = events[1..]
                    .iter()
                    .filter(|event| event["kind"] != "moved")
                    .collect();
                assert_eq!(
                    received.len(),
                    2,
                    "one request must deliver one native middle down/up pair: {received:?}"
                );
                assert_eq!(received[0]["kind"], "middle_down");
                assert_eq!(received[1]["kind"], "middle_up");
                let expected_x = initial[0]["width"].as_f64().unwrap() / 2.0;
                let expected_y = initial[0]["height"].as_f64().unwrap() / 2.0;
                for event in &received {
                    assert_eq!(event["window_id"].as_u64(), Some(wid));
                    assert!((event["x"].as_f64().unwrap() - expected_x).abs() <= 1.0);
                    assert!((event["y"].as_f64().unwrap() - expected_y).abs() <= 1.0);
                }
            },
        )
        .expect("middle-click must preserve background desktop state");
        Observation::delivered_with_fixture_state(passed)
    });
}

/// Issue #4242: a background pixel click on the receiver at a point its own
/// untitled popup covers (Chrome's omnibox dropdown shape) is refused, and
/// neither window gets a press. A point outside the popup still lands on the
/// receiver, so the check covers only the popup. That control click is a
/// middle click, which skips the background AX press and reaches the routed
/// path the check guards.
#[test]
#[ignore]
fn harness_appkit_left_click_px_background_refuses_point_under_own_popup() {
    let case = native_background_case(
        "appkit",
        "left_click_under_own_popup",
        Targeting::Px,
        DriverRoute::MacosCgEventPid,
    );
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_macos_daemon_proxy_named("appkit-click-under-popup")
            .expect("start macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let directory = tempfile::tempdir().expect("create popup journal directory");
        let journal = directory.path().join("pointer.jsonl");
        std::fs::write(&journal, "").expect("initialize native pointer journal");
        let harness = Harness::spawn(
            None,
            Some(&journal),
            false,
            None,
            &[("CUA_APPKIT_POPUP_OVER_RECEIVER", "1")],
        )
        .presented();
        let (wid, _) = driver
            .find_window(harness.pid as i64, "CuaTestHarness AppKit")
            .expect("find receiver window");
        let read_events = || -> Vec<serde_json::Value> {
            std::fs::read_to_string(&journal)
                .expect("read native pointer journal")
                .lines()
                .map(|line| serde_json::from_str(line).expect("parse native pointer event"))
                .collect()
        };
        let initial = read_events();
        assert_eq!(
            initial.len(),
            2,
            "receiver and popup must be idle: {initial:?}"
        );
        assert_eq!(initial[0]["kind"], "ready");
        assert_eq!(initial[1]["kind"], "popup_ready");
        let popup = initial[1]["window_id"].as_u64().expect("popup window id");
        let snapshot = snapshot_elements(&mut driver, harness.pid, wid);
        assert!(
            !snapshot.is_error(),
            "capture receiver: {}",
            snapshot.text()
        );
        let width = snapshot.structured()["screenshot_width"]
            .as_f64()
            .expect("screenshot width");
        let height = snapshot.structured()["screenshot_height"]
            .as_f64()
            .expect("screenshot height");
        let (_, passed) = run_with_background_oracles(
            &mut driver,
            TargetWindow {
                pid: harness.pid,
                native_id: wid,
            },
            |driver| {
                // The popup covers the receiver's top-left quarter, under
                // the title bar.
                let covered = driver.call(
                    "click",
                    serde_json::json!({
                        "pid": harness.pid, "window_id": wid,
                        "x": width / 4.0, "y": height / 3.0,
                        "delivery_mode": "background"
                    }),
                );
                assert!(
                    covered.is_error(),
                    "click under the popup was sent: {}",
                    covered.raw
                );
                assert_eq!(
                    covered.structured()["code"],
                    "target_occluded",
                    "{}",
                    covered.raw
                );
                assert!(
                    covered.text().contains(&format!("popup window {popup}")),
                    "{}",
                    covered.raw
                );
                std::thread::sleep(Duration::from_millis(500));
                assert_eq!(read_events().len(), 2, "a refused click reached a window");

                let open = driver.call(
                    "click",
                    serde_json::json!({
                        "pid": harness.pid, "window_id": wid,
                        "x": width * 3.0 / 4.0, "y": height * 3.0 / 4.0,
                        "button": "middle", "delivery_mode": "background"
                    }),
                );
                assert!(!open.is_error(), "click outside the popup: {}", open.text());
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let events = read_events();
                    if events.iter().any(|event| event["kind"] == "middle_up") {
                        for event in &events[2..] {
                            assert_eq!(event["window_id"].as_u64(), Some(wid), "{events:?}");
                        }
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "click outside the popup did not arrive: {events:?}"
                    );
                    std::thread::sleep(Duration::from_millis(50));
                }
            },
        )
        .expect("refusal must preserve background desktop state");
        Observation::delivered_with_fixture_state(passed)
    });
}

#[test]
#[ignore]
fn harness_appkit_smoke() {
    run_case(
        native_readonly_case(
            "appkit",
            "ax_tree",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        ),
        |pid, wid, driver| {
            let snap = snapshot_elements(driver, pid, wid);

            assert!(
                !looks_empty(snap.tree_text()),
                "required AppKit AX tree is empty"
            );

            let text = snap.tree_text();
            println!("snapshot:\n{text}");

            // AppKit AX quirk (mirrors the WPF behavior documented in
            // harness_wpf_test.rs::harness_wpf_smoke): NSTextField in label mode
            // and other AXStaticText leaves do NOT propagate
            // setAccessibilityIdentifier into the AX tree's identifier slot, so
            // we don't assert on ids for labels. We assert on text-presence for
            // those, and on AX ids only for actionable controls whose AppKit
            // identifiers are actually propagated (Buttons and TextFields).
            // NSMenuItem behaves like the static leaves here: its title is
            // exposed, but setAccessibilityIdentifier is not.
            for aid in [
                "wnd-main", // NSWindow
                "btn-increment",
                "btn-reset", // NSButton
                "txt-input", // editable NSTextField
                "btn-exit",
            ] {
                assert!(
                    has_id(snap.tree_text(), aid),
                    "missing AX identifier {aid} in AppKit snapshot"
                );
            }

            // text_body marker carried by the visible string of the NSTextField
            assert!(
                text.contains("HARNESS_TEXT_MARKER_v1"),
                "text_body marker not in AppKit snapshot"
            );
            // The two label-mode NSTextFields under click_target render as
            // AXStaticText nodes — assert on their starting text instead of ids.
            assert!(text.contains("counter=0"), "counter label missing");
            assert!(text.contains("clicks=0"), "click_count label missing");
            // Closed-menu items (e.g. "Harness Test Item") are intentionally
            // excluded from snapshots (#9253). The menu bar itself is still
            // present — verify a top-level menu title instead.
            assert!(
                text.contains("Window"),
                "menu bar title missing from AppKit snapshot"
            );
            assert!(
                text.contains("last_action=none"),
                "last_action label missing"
            );
            Observation::delivered(vec![OracleKind::AxState], Evidence::default())
        },
    );
}

/// AppKit registers a window with WindowServer when the app constructs it, but
/// the app answers accessibility only once it enters its run loop; a cold
/// launch can sit between the two for seconds. The first snapshot waits for
/// the launch within `timeout_ms`, and a launch that outlasts the budget is
/// reported as such instead of as an unexplained empty tree.
#[test]
#[ignore]
fn harness_appkit_first_snapshot_waits_for_a_launching_app() {
    let case = native_readonly_case(
        "appkit",
        "launching_app_snapshot",
        Targeting::Ax,
        DriverRoute::AxRead,
        vec![OracleKind::AxState],
    );
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_macos_daemon_proxy_named("appkit-launching-app-snapshot")
            .expect("start installed macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        driver.start_behavior_recording();
        let snapshot = |driver: &mut McpDriver, pid: u32, wid: u64, timeout_ms: u64| {
            driver.call(
                "get_window_state",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "timeout_ms": timeout_ms,
                    "include_screenshot": false
                }),
            )
        };
        let launching_window = |driver: &mut McpDriver, harness: &Harness| {
            let (wid, _) = driver
                .find_window(harness.pid as i64, "CuaTestHarness AppKit")
                .expect("a launching AppKit window is listed before it can answer AX");
            assert!(
                !cua_driver_testkit::observer::macos::application_presented(harness.pid),
                "the harness must still be launching when the snapshot starts"
            );
            wid
        };

        let stalled = Harness::launch_slowly(Duration::from_secs(4));
        let wid = launching_window(&mut driver, &stalled);
        let early = snapshot(&mut driver, stalled.pid, wid, 300);
        let state = early.structured();
        assert!(
            !early.is_error(),
            "a launching app degrades; it does not error: {}",
            early.text()
        );
        assert_eq!(state["truncated"], true, "{state}");
        assert_eq!(state["truncation_reason"], "app_lookup_timeout", "{state}");
        assert_eq!(state["degraded"], true, "{state}");
        assert!(
            state["degraded_reason"]
                .as_str()
                .is_some_and(|reason| reason.starts_with("ax_app_launching")),
            "{state}"
        );
        assert_eq!(state["elements"], serde_json::json!([]), "{state}");
        assert!(
            state.get("snapshot_id").is_none(),
            "an unresolved launch must not publish element tokens: {state}"
        );
        drop(stalled);

        let slow = Harness::launch_slowly(Duration::from_millis(2500));
        let wid = launching_window(&mut driver, &slow);
        let started = Instant::now();
        let first = snapshot(&mut driver, slow.pid, wid, 10_000);
        let waited = started.elapsed();
        let state = first.structured();
        assert!(!first.is_error(), "first snapshot: {}", first.text());
        assert!(state.get("degraded").is_none(), "{state}");
        assert_eq!(state["truncated"], false, "{state}");
        for aid in ["wnd-main", "btn-increment", "btn-clicktarget", "txt-input"] {
            assert!(
                has_id(first.tree_text(), aid),
                "first snapshot of a launching app is missing {aid}: {}",
                first.tree_text()
            );
        }
        assert!(first.tree_text().contains("slider_value=0"));
        println!("first snapshot of a launching app returned the whole window after {waited:?}");
        Observation::delivered(vec![OracleKind::AxState], Evidence::default())
    });
}

#[test]
#[ignore]
fn harness_appkit_query_projects_structured_elements() {
    run_case(
        pointer::tree_case("appkit", "query_projection"),
        pointer::query_projection,
    );
}

#[test]
#[ignore]
fn harness_appkit_stale_element_token_fails_closed() {
    run_case(
        pointer::tree_case("appkit", "stale_element_token"),
        pointer::stale_element_token,
    );
}

#[test]
#[ignore]
fn harness_appkit_invoke_menu_live_path() {
    run_case(
        native_foreground_case(
            "appkit",
            "invoke_menu",
            Targeting::Ax,
            DriverRoute::MacosAxAction,
        ),
        |pid, wid, driver| {
            let refused = driver.call(
                "invoke_menu",
                serde_json::json!({
                    "pid": pid,
                    "window_id": wid,
                    "path": ["Window", "Arrange", "Missing"]
                }),
            );
            assert!(refused.is_error(), "missing menu path was accepted");
            // Only the missing leaf may refuse; a pid, window, or activation
            // failure would share the code but name a different cause.
            assert_eq!(
                refused.structured()["refusal"]["code"],
                "menu_path_unavailable",
                "{}",
                refused.raw
            );
            assert!(
                refused.structured()["refusal"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("\"Missing\" was not found")),
                "{}",
                refused.raw
            );
            assert!(snapshot_elements(driver, pid, wid)
                .tree_text()
                .contains("menu_action=none"));

            // A second native process deliberately steals AppKit activation
            // and key-window status. The target menu item validates against
            // both, so an AXFocused-only implementation cannot pass this cell.
            let distractor = Harness::launch();
            // Closed-menu items are excluded from snapshots (#9253), so we
            // cannot observe the item's enabled state directly. Wait for the
            // distractor to become the frontmost app: once it is, the target
            // app has lost activation and the call below runs in the
            // background state it is meant to test.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                if frontmost_pid() == distractor.pid {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "distractor never became the frontmost app"
                );
                std::thread::sleep(Duration::from_millis(100));
            }

            // invoke_menu does not activate a background app (#4955). The item
            // is disabled only because the app is inactive, so the call makes
            // the window key inside the app, opens the menu levels above the
            // item so AppKit re-validates it, and presses it, with the
            // distractor still in front.
            let background = driver.call(
                "invoke_menu",
                serde_json::json!({
                    "pid": pid,
                    "window_id": wid,
                    "path": ["Window", "Arrange", "Left"]
                }),
            );
            assert!(
                !background.is_error(),
                "background invoke_menu failed: {}",
                background.raw
            );
            assert_eq!(background.action_effect(), Some("unverifiable"));
            // Poll for the fixture's menu_action instead of sleeping a fixed
            // 300 ms: a loaded runner delivers the action later.
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            loop {
                let post = snapshot_elements(driver, pid, wid);
                if post.tree_text().contains("menu_action=window_arrange_left") {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "menu action did not reach fixture: {}",
                    post.tree_text()
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            assert_eq!(
                frontmost_pid(),
                distractor.pid,
                "the background menu call took the front app from the distractor"
            );
            // The press closes the menu it opened: none of the fixture's menu
            // windows stays on screen over the distractor.
            assert!(
                !own_menu_window_on_screen(driver, pid),
                "a menu opened by the background call was left on screen"
            );
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        },
    );
}

/// A path that fails after opening a menu closes it again: the next command
/// through the same menu, with no other activation in between, still runs.
#[test]
#[ignore]
fn harness_appkit_invoke_menu_failed_path_leaves_no_menu_open() {
    run_case(
        native_foreground_case(
            "appkit",
            "invoke_menu_failed_path",
            Targeting::Ax,
            DriverRoute::MacosAxAction,
        ),
        |pid, wid, driver| {
            let refused = driver.call(
                "invoke_menu",
                serde_json::json!({
                    "pid": pid,
                    "window_id": wid,
                    "path": ["Window", "Arrange", "Missing"]
                }),
            );
            assert!(refused.is_error(), "missing menu path was accepted");
            assert_eq!(
                refused.structured()["refusal"]["code"],
                "menu_path_unavailable",
                "{}",
                refused.raw
            );

            let invoked = driver.call(
                "invoke_menu",
                serde_json::json!({
                    "pid": pid,
                    "window_id": wid,
                    "path": ["Window", "Arrange", "Left"]
                }),
            );
            assert!(
                !invoked.is_error(),
                "invoke_menu failed: {}",
                invoked.text()
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(3);
            while !snapshot_elements(driver, pid, wid)
                .tree_text()
                .contains("menu_action=window_arrange_left")
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "menu command after a failed path did not reach fixture; refusal: {}; command: {}",
                    refused.raw,
                    invoked.raw
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            assert!(
                refused.structured()["refusal"]["message"]
                    .as_str()
                    .is_some_and(|message| message.contains("\"Missing\" was not found")),
                "{}",
                refused.raw
            );
            // It warns when a menu that it opened is still on screen.
            assert!(refused.structured()["warning"].is_null(), "{}", refused.raw);
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        },
    );
}

/// text_input: type_text into the NSTextField, verify the mirror label
/// shows the typed string. Exercises the AX type_text path
/// (AXSetAttribute on AXValue, or CGEvent fallback).
#[test]
#[ignore]
fn harness_appkit_text_input() {
    run_background_case(
        "set_value",
        DriverRoute::MacosAxValue,
        |pid, wid, driver| {
            let snap_pre = snapshot_elements(driver, pid, wid);
            assert!(
                !looks_empty(snap_pre.tree_text()),
                "required AppKit AX tree is empty"
            );
            let idx = element_index_by_id(snap_pre.tree_text(), "txt-input")
                .expect("txt-input element_index not found");

            // set_value via AX is the deterministic background path; type_text would
            // also work but races with cursor focus on cold-launched windows.
            let resp = driver.call(
                "set_value",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": snap_pre.element_token(idx),
                    "value": "hello-cua"
                }),
            );
            assert!(!resp.is_error(), "AppKit set_value failed: {}", resp.text());
            println!("set_value resp: {}", resp.text());

            std::thread::sleep(Duration::from_millis(250));
            let snap_post = snapshot_elements(driver, pid, wid);
            let post_text = snap_post.tree_text().to_owned();
            assert!(
                post_text.contains("hello-cua"),
                "text_input value did not propagate to mirror; snapshot:\n{post_text}"
            );
        },
    );
}

#[test]
#[ignore]
fn harness_appkit_set_value_commits_the_edit() {
    run_background_case(
        "set_value_commit",
        DriverRoute::MacosCgEventPid,
        |pid, wid, driver| {
            let before = snapshot_elements(driver, pid, wid);
            assert!(
                before.tree_text().contains("committed=none"),
                "fixture did not start uncommitted:\n{}",
                before.tree_text()
            );
            let set = driver.call(
                "set_value",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": element_token_by_id(&before, "txt-input"),
                    "value": "commit-cua"
                }),
            );
            assert!(!set.is_error(), "set_value failed: {}", set.text());
            assert_eq!(
                set.structured()["committed"],
                serde_json::json!("committed"),
                "set_value did not report a committed write: {}",
                set.raw
            );
            assert_eq!(
                set.action_route(),
                Some("synthetic_events"),
                "a bound field must be written through the keystroke rung: {}",
                set.raw
            );

            std::thread::sleep(Duration::from_millis(250));
            let after = snapshot_elements(driver, pid, wid);
            assert!(
                after.tree_text().contains("committed=commit-cua"),
                "the app never registered the write:\n{}",
                after.tree_text()
            );
            assert!(
                after.tree_text().contains("AXStaticText = \"commit-cua\""),
                "controlTextDidChange never fired, so the value was echoed rather than typed:\n{}",
                after.tree_text()
            );
        },
    );
}

#[test]
#[ignore]
fn harness_appkit_set_value_replaces_a_non_bmp_value_whole() {
    run_background_case(
        "set_value_non_bmp",
        DriverRoute::MacosCgEventPid,
        |pid, wid, driver| {
            for value in ["\u{1F600}AB", "zed"] {
                let before = snapshot_elements(driver, pid, wid);
                let set = driver.call(
                    "set_value",
                    serde_json::json!({
                        "pid": pid as i64,
                        "window_id": wid,
                        "element_token": element_token_by_id(&before, "txt-input"),
                        "value": value
                    }),
                );
                assert!(
                    !set.is_error(),
                    "set_value {value:?} failed: {}",
                    set.text()
                );
                assert_eq!(
                    set.structured()["committed"],
                    serde_json::json!("committed"),
                    "set_value {value:?} did not replace the whole value: {}",
                    set.raw
                );
                std::thread::sleep(Duration::from_millis(250));
            }
            let after = snapshot_elements(driver, pid, wid);
            assert!(
                after.tree_text().contains("\"committed=zed\""),
                "the app did not commit exactly the replacement:\n{}",
                after.tree_text()
            );
        },
    );
}

/// set_value keeps a numeric-looking value exact in a text field, and still
/// gives a slider the number.
#[test]
#[ignore]
fn harness_appkit_set_value_keeps_numeric_text_exact() {
    run_background_case(
        "set_value_numeric_text",
        DriverRoute::MacosAxValue,
        |pid, wid, driver| {
            for (identifier, value) in [("txt-input", "007"), ("sld-value", "42")] {
                let before = snapshot_elements(driver, pid, wid);
                let set = driver.call(
                    "set_value",
                    serde_json::json!({
                        "pid": pid as i64,
                        "window_id": wid,
                        "element_token": element_token_by_id(&before, identifier),
                        "value": value
                    }),
                );
                assert!(!set.is_error(), "set_value failed: {}", set.text());
                let shown = element_by_id(&snapshot_elements(driver, pid, wid), identifier);
                assert_eq!(
                    shown["value"].as_str(),
                    Some(value),
                    "{identifier} does not hold {value:?}: {shown}"
                );
            }
        },
    );
}

#[test]
#[ignore]
fn harness_appkit_a_content_bearing_group_stays_addressable() {
    run_background_case(
        "group_with_help",
        DriverRoute::MacosAxAction,
        |pid, wid, driver| {
            let before = snapshot_elements(driver, pid, wid);
            assert!(
                before
                    .tree_text()
                    .contains("help=\"To mark the row as done, press Control-Option-Space.\""),
                "the group's own help never reached the tree:\n{}",
                before.tree_text()
            );
            // A group with only help and no action is a display row: its
            // help is published, and it takes no element_index.
            let help_only_row = before
                .tree_text()
                .lines()
                .find(|line| line.contains("help=\"Rows sync when the window closes.\""))
                .unwrap_or_else(|| {
                    panic!(
                        "the help-only group's help never reached the tree:\n{}",
                        before.tree_text()
                    )
                })
                .trim()
                .to_owned();
            assert_eq!(
                help_only_row, "- AXGroup [help=\"Rows sync when the window closes.\"]",
                "the help-only group is not an unindexed row"
            );
            let pressed = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": element_token_by_id(&before, "grp-row-help"),
                    "action": "press"
                }),
            );
            assert!(
                !pressed.is_error(),
                "group press failed: {}",
                pressed.text()
            );
            std::thread::sleep(Duration::from_millis(300));
            let after = snapshot_elements(driver, pid, wid);
            assert!(
                after.tree_text().contains("group_pressed=1"),
                "the collapsed group was not addressable:\n{}",
                after.tree_text()
            );
        },
    );
}

#[test]
#[ignore]
fn harness_appkit_custom_actions_are_published_and_dispatch_by_name_or_envelope() {
    run_background_case(
        "group_custom_action",
        DriverRoute::MacosAxAction,
        |pid, wid, driver| {
            for use_raw in [false, true] {
                let before = driver.call(
                    "get_window_state",
                    serde_json::json!({
                        "pid": pid, "window_id": wid,
                        "include_screenshot": false, "tree_format": "both"
                    }),
                );
                assert!(!before.is_error(), "snapshot: {}", before.text());
                let data = before.structured();
                let element = data["elements"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|element| {
                        element["custom_actions"].as_array().is_some_and(|actions| {
                            actions.iter().any(|action| action["name"] == "Pin Row")
                        })
                    })
                    .expect("custom action missing from structured snapshot");
                let action = element["custom_actions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|action| action["name"] == "Pin Row")
                    .unwrap();
                assert!(action["raw"]
                    .as_str()
                    .unwrap()
                    .starts_with("Name:Pin Row\n"));
                assert!(before.tree_text().contains("custom_actions=[\"Pin Row\"]"));
                let clicked = driver.call(
                    "click",
                    serde_json::json!({
                        "pid": pid, "window_id": wid,
                        "element_token": element["element_token"],
                        "action": action[if use_raw { "raw" } else { "name" }]
                    }),
                );
                assert!(!clicked.is_error(), "custom action: {}", clicked.text());
                let after = snapshot_elements(driver, pid, wid);
                assert!(
                    after.tree_text().contains(if use_raw {
                        "group_custom=2"
                    } else {
                        "group_custom=1"
                    }),
                    "{}",
                    after.tree_text()
                );
                assert!(
                    !after.tree_text().contains("group_pressed=1"),
                    "custom action pressed instead"
                );
            }
        },
    );
}

#[test]
#[ignore]
fn harness_appkit_unlabeled_group_custom_action_is_published_and_dispatches() {
    run_background_case(
        "unlabeled_group_custom_action",
        DriverRoute::MacosAxAction,
        |pid, wid, driver| {
            for (use_raw, count) in [(false, 1), (true, 2)] {
                let before = driver.call(
                    "get_window_state",
                    serde_json::json!({
                        "pid": pid, "window_id": wid,
                        "include_screenshot": false, "tree_format": "both"
                    }),
                );
                assert!(!before.is_error(), "snapshot: {}", before.text());
                let data = before.structured();
                let element = data["elements"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|element| {
                        element["custom_actions"].as_array().is_some_and(|actions| {
                            actions.iter().any(|action| action["name"] == "Archive Row")
                        })
                    })
                    .unwrap_or_else(|| {
                        panic!(
                            "the unlabeled group's custom action was not published:\n{}",
                            before.tree_text()
                        )
                    });
                assert_eq!(element["role"], "AXGroup", "{element}");
                assert!(
                    element.get("title").is_none_or(|title| title.is_null())
                        && element
                            .get("description")
                            .is_none_or(|description| description.is_null()),
                    "the fixture group is not unlabeled: {element}"
                );
                assert_eq!(
                    element["element_token"],
                    element_token_by_id(&before, "grp-unlabeled-action").as_str(),
                    "the custom action is not on the unlabeled group"
                );
                let action = element["custom_actions"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .find(|action| action["name"] == "Archive Row")
                    .unwrap();
                assert!(action["raw"]
                    .as_str()
                    .unwrap()
                    .starts_with("Name:Archive Row\n"));
                assert!(before
                    .tree_text()
                    .contains("custom_actions=[\"Archive Row\"]"));
                let clicked = driver.call(
                    "click",
                    serde_json::json!({
                        "pid": pid, "window_id": wid,
                        "element_token": element["element_token"],
                        "action": action[if use_raw { "raw" } else { "name" }]
                    }),
                );
                assert!(!clicked.is_error(), "custom action: {}", clicked.text());
                std::thread::sleep(Duration::from_millis(300));
                let after = snapshot_elements(driver, pid, wid);
                assert!(
                    after
                        .tree_text()
                        .contains(&format!("unlabeled_custom={count}")),
                    "{}",
                    after.tree_text()
                );
            }
        },
    );
}

#[test]
#[ignore]
fn harness_appkit_element_foreground_press_key_commits_edit() {
    run_case(
        native_foreground_case(
            "appkit",
            "press_key_commit",
            Targeting::Ax,
            DriverRoute::MacosCgEventHid,
        ),
        |pid, wid, driver| {
            let first = snapshot_elements(driver, pid, wid);
            let field = element_token_by_id(&first, "txt-input");
            let typed = driver.call(
                "type_text",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": field,
                    "text": "inline-cua",
                    "delivery_mode": "foreground"
                }),
            );
            assert!(!typed.is_error(), "type_text failed: {}", typed.text());
            assert_eq!(
                typed.structured()["committed"],
                serde_json::json!("unproven"),
                "type_text implied the app had taken the value: {}",
                typed.raw
            );

            let second = snapshot_elements(driver, pid, wid);
            assert!(
                second.tree_text().contains("inline-cua"),
                "transient edit value was not readable:\n{}",
                second.tree_text()
            );
            assert!(
                second.tree_text().contains("committed=none"),
                "fixture reported a commit before Return:\n{}",
                second.tree_text()
            );
            let field = element_token_by_id(&second, "txt-input");
            let commit = driver.call(
                "press_key",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": field,
                    "key": "return",
                    "delivery_mode": "foreground"
                }),
            );
            assert!(
                !commit.is_error(),
                "foreground element press_key failed: {}",
                commit.text()
            );
            assert_eq!(
                commit.action_route(),
                Some("global_input"),
                "foreground press_key used the wrong public route: {}",
                commit.raw
            );
            assert_eq!(
                commit.action_delivery_mode(),
                Some("foreground"),
                "foreground press_key reported the wrong delivery: {}",
                commit.raw
            );
            assert_eq!(
                commit.action_effect(),
                Some("unverifiable"),
                "press_key claimed more truth than the tool itself observed: {}",
                commit.raw
            );

            std::thread::sleep(Duration::from_millis(250));
            let post = snapshot_elements(driver, pid, wid);
            assert!(
                post.tree_text().contains("committed=inline-cua"),
                "Return did not commit the addressed edit:\n{}",
                post.tree_text()
            );
            Observation::delivered_with_fixture_state(Vec::new())
        },
    );
}

/// The fixture's accelerator fires only when control and shift are set on the
/// `k` keyDown itself, so a foreground chord that loses them leaves it at 0.
#[test]
#[ignore]
fn harness_appkit_foreground_press_key_chord_carries_its_modifiers() {
    run_case(
        native_foreground_case(
            "appkit",
            "press_key_chord",
            Targeting::Ax,
            DriverRoute::MacosCgEventHid,
        ),
        |pid, wid, driver| {
            let before = snapshot_elements(driver, pid, wid);
            assert!(
                before.tree_text().contains("accel_fired=0"),
                "fixture did not start with an unfired accelerator:\n{}",
                before.tree_text()
            );
            let chord = driver.call(
                "press_key",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "key": "k",
                    "modifiers": ["ctrl", "shift"],
                    "delivery_mode": "foreground"
                }),
            );
            assert!(
                !chord.is_error(),
                "foreground press_key chord failed: {}",
                chord.text()
            );
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            loop {
                let after = snapshot_elements(driver, pid, wid);
                if after.tree_text().contains("accel_fired=1") {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "ctrl+shift+k arrived without its modifiers:\n{}",
                    after.tree_text()
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            Observation::delivered_with_fixture_state(Vec::new())
        },
    );
}

#[test]
#[ignore]
fn harness_appkit_px_background_press_key_reports_honest_delivery_truth() {
    let case = native_background_case(
        "appkit",
        "press_key_command",
        Targeting::Px,
        DriverRoute::MacosCgEventPid,
    );
    let cell_id = case.cell_id.clone();
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_macos_daemon_proxy_named(&cell_id)
            .expect("start installed macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let oracle_dir = tempfile::tempdir().expect("create command oracle directory");
        let oracle_path = oracle_dir.path().join("child-process-output.txt");
        let harness = Harness::launch_with_command_oracle(Some(&oracle_path));
        let (wid, _) = driver
            .find_window(harness.pid as i64, "CuaTestHarness AppKit")
            .expect("AppKit main window not found");

        let (_, passed) = run_with_background_oracles(
            &mut driver,
            TargetWindow {
                pid: harness.pid,
                native_id: wid,
            },
            |driver| {
                let first = snapshot_elements(driver, harness.pid, wid);
                let field = element_token_by_id(&first, "txt-input");
                let set = driver.call(
                    "set_value",
                    serde_json::json!({
                        "pid": harness.pid as i64,
                        "window_id": wid,
                        "element_token": field,
                        "value": "printf cua-press-key"
                    }),
                );
                assert!(!set.is_error(), "set command failed: {}", set.text());

                let focused = snapshot_elements(driver, harness.pid, wid);
                let (x, y, width, height) = element_pixel_frame(&focused, "txt-input");
                let pressed = driver.call(
                    "press_key",
                    serde_json::json!({
                        "pid": harness.pid as i64,
                        "window_id": wid,
                        "x": x + width / 2.0,
                        "y": y + height / 2.0,
                        "key": "return",
                        "delivery_mode": "background"
                    }),
                );
                assert!(
                    !pressed.is_error(),
                    "background Return failed: {}",
                    pressed.text()
                );
                assert_eq!(pressed.action_route(), Some("synthetic_events"));
                assert_eq!(pressed.action_delivery_mode(), Some("background"));
                assert_eq!(pressed.action_effect(), Some("unverifiable"));
                assert!(
                    pressed.structured()["escalation"].is_null(),
                    "accepted post without a positive oracle must not claim delivery_failed: {}",
                    pressed.raw
                );

                let deadline = std::time::Instant::now() + Duration::from_secs(3);
                loop {
                    if std::fs::read_to_string(&oracle_path)
                        .is_ok_and(|value| value == "cua-press-key")
                    {
                        break;
                    }
                    assert!(
                        std::time::Instant::now() < deadline,
                        "background Return did not execute the controlled child process"
                    );
                    std::thread::sleep(Duration::from_millis(25));
                }

                let mut exited = Command::new("/usr/bin/true")
                    .spawn()
                    .expect("spawn posting-failure fixture");
                let exited_pid = exited.id();
                exited.wait().expect("wait for posting-failure fixture");
                let failed = driver.call(
                    "press_key",
                    serde_json::json!({
                        "pid": exited_pid,
                        // An explicit target bypasses the PID-only window resolver so
                        // this negative oracle reaches the posting preflight. Without
                        // one, the earlier and equally truthful result is
                        // window_not_found because /usr/bin/true owns no window.
                        "window_id": wid,
                        "key": "return",
                        "delivery_mode": "background"
                    }),
                );
                assert!(failed.is_error(), "dead-pid post unexpectedly succeeded");
                assert_eq!(failed.structured()["code"], "operation_failed");
                assert!(
                    failed.text().contains("is not available for event posting"),
                    "{}",
                    failed.raw
                );
            },
        )
        .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));

        Observation::delivered_with_fixture_state(passed)
    });
}

#[test]
#[ignore]
fn harness_appkit_modified_click_preserves_selection() {
    run_case(
        native_foreground_case(
            "appkit",
            "modified_click_selection",
            Targeting::Ax,
            DriverRoute::MacosCgEventHid,
        ),
        |pid, wid, driver| {
            let first = snapshot_elements(driver, pid, wid);
            let alpha = element_token_by_id(&first, "selection-alpha");
            let select_alpha = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": alpha
                }),
            );
            assert!(
                !select_alpha.is_error(),
                "select alpha failed: {}",
                select_alpha.text()
            );
            std::thread::sleep(Duration::from_millis(200));

            let second = snapshot_elements(driver, pid, wid);
            assert!(
                second.tree_text().contains("selection=alpha"),
                "alpha was not selected:\n{}",
                second.tree_text()
            );
            let beta = element_token_by_id(&second, "selection-beta");
            let refused_background = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": beta,
                    "modifier": ["cmd"]
                }),
            );
            assert!(
                refused_background.is_error(),
                "background modified click was not refused: {}",
                refused_background.text()
            );
            assert_eq!(
                refused_background.structured()["code"],
                "background_unavailable",
                "background modified click returned the wrong refusal: {}",
                refused_background.structured()
            );
            std::thread::sleep(Duration::from_millis(300));
            let after_refusal = snapshot_elements(driver, pid, wid);
            assert!(
                after_refusal.tree_text().contains("selection=alpha"),
                "refused modified click changed the prior selection:\n{}",
                after_refusal.tree_text()
            );

            let beta = element_token_by_id(&after_refusal, "selection-beta");
            let add_beta = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": beta,
                    "modifier": ["cmd"],
                    "delivery_mode": "foreground"
                }),
            );
            assert!(
                !add_beta.is_error(),
                "foreground modified click failed: {}",
                add_beta.text()
            );
            assert_eq!(
                add_beta.structured()["effect"],
                "confirmed",
                "modified click lacked settled selection proof: {}",
                add_beta.structured()
            );

            std::thread::sleep(Duration::from_millis(250));
            let post = snapshot_elements(driver, pid, wid);
            assert!(
                post.tree_text().contains("selection=alpha,beta"),
                "modified click replaced or lost the prior selection:\n{}",
                post.tree_text()
            );
            Observation::delivered_with_fixture_state(Vec::new())
        },
    );
}

/// type_text: synthesize a keystroke into the NSTextField (CGEvent
/// path, distinct from set_value's AX path). Verifies the keyboard
/// dispatch chain reaches a backgrounded Cocoa text input.
#[test]
#[ignore]
fn harness_appkit_type_text_background() {
    run_background_case(
        "type_text",
        DriverRoute::MacosAxValue,
        |pid, wid, driver| {
            let snap_pre = snapshot_elements(driver, pid, wid);
            assert!(
                !looks_empty(snap_pre.tree_text()),
                "required AppKit AX tree is empty"
            );
            let idx = element_index_by_id(snap_pre.tree_text(), "txt-input")
                .expect("txt-input element_index not found");

            // Address the field through type_text itself so this case covers
            // type_text's own focus step, not the click that focuses a field
            // (harness_appkit_click_on_a_text_role_focuses_it).
            let resp = driver.call(
                "type_text",
                serde_json::json!({
                    "pid": pid as i64, "window_id": wid, "element_token": snap_pre.element_token(idx),
                    "text": "kbd-cua", "delivery_mode": "background"
                }),
            );
            assert!(!resp.is_error(), "AppKit type_text failed: {}", resp.text());
            println!("type_text resp: {}", resp.text());
            std::thread::sleep(Duration::from_millis(250));

            let snap_post = snapshot_elements(driver, pid, wid);
            let post = snap_post.tree_text().to_owned();
            assert!(
                post.contains("kbd-cua"),
                "type_text keystroke did not land in the text field; snapshot:\n{post}"
            );
        },
    );
}

/// A text control advertises no `AXPress`, so a click used to dispatch one
/// anyway: the app answered `-25206` and nothing took focus (#3850). A click on
/// a text role means "put the caret here". The proof is that unaddressed text
/// typed next lands in the clicked field, and only there.
#[test]
#[ignore]
fn harness_appkit_click_on_a_text_role_focuses_it() {
    // The Note field is one of the opt-in task controls; an ordinary launch
    // has only the one text field this case moves focus away from.
    let state_dir = tempfile::tempdir().expect("create task state directory");
    let state_path = state_dir.path().join("task-state.json");
    run_case_with(
        native_background_case(
            "appkit",
            "click_text_focus",
            Targeting::Ax,
            DriverRoute::MacosAxValue,
        ),
        || Harness::launch_with_task_controls(&state_path),
        |pid, wid, driver| {
            let (_, passed) = run_with_background_oracles(
                driver,
                TargetWindow {
                    pid,
                    native_id: wid,
                },
                |driver| {
                    let click_and_type = |driver: &mut McpDriver, identifier: &str, text: &str| {
                        let snapshot = snapshot_elements(driver, pid, wid);
                        let clicked = driver.call(
                            "click",
                            serde_json::json!({
                                "pid": pid as i64,
                                "window_id": wid,
                                "element_token": element_token_by_id(&snapshot, identifier)
                            }),
                        );
                        assert!(
                            !clicked.is_error(),
                            "click {identifier} failed: {}",
                            clicked.text()
                        );
                        assert!(
                            !clicked.text().contains("does not advertise"),
                            "a text role still had an AXPress dispatched at it: {}",
                            clicked.text()
                        );
                        assert_eq!(
                            clicked.action_effect(),
                            Some("confirmed"),
                            "focusing {identifier} is confirmed by read-back: {}",
                            clicked.raw
                        );
                        let typed = driver.call(
                            "type_text",
                            serde_json::json!({
                                "pid": pid as i64,
                                "window_id": wid,
                                "text": text
                            }),
                        );
                        assert!(!typed.is_error(), "type_text failed: {}", typed.text());
                        std::thread::sleep(Duration::from_millis(250));
                    };
                    click_and_type(driver, "txt-note", "note-cua");
                    click_and_type(driver, "txt-input", "focus-cua");

                    let after = snapshot_elements(driver, pid, wid);
                    let field = |identifier: &str| {
                        after
                            .tree_text()
                            .lines()
                            .find(|line| has_id(line, identifier))
                            .unwrap_or_else(|| {
                                panic!("no {identifier} row:\n{}", after.tree_text())
                            })
                            .to_owned()
                    };
                    let (note, input) = (field("txt-note"), field("txt-input"));
                    assert!(
                        note.contains("note-cua")
                            && !note.contains("focus-cua")
                            && input.contains("focus-cua")
                            && !input.contains("note-cua"),
                        "each click did not move focus to its own field; note: {note}; \
                         input: {input}\n{}",
                        after.tree_text()
                    );
                },
            )
            .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
            Observation::delivered_with_fixture_state(passed)
        },
    );
}

/// Each pair makes the same assertion about the receiver. Only the background
/// case has to prove the sentinel kept focus and the pointer stayed put.
fn run_input_pair(
    action: &str,
    targeting: Targeting,
    delivery: Delivery,
    test: impl FnOnce(u32, u64, &mut McpDriver, &str),
) {
    let route = match (targeting, delivery) {
        (Targeting::Ax, _) => DriverRoute::MacosAxAction,
        (Targeting::Px, Delivery::Background) => DriverRoute::MacosCgEventPid,
        (Targeting::Px, Delivery::Foreground) => DriverRoute::MacosCgEventHid,
        _ => unreachable!("AppKit pointer input requires a native target and delivery mode"),
    };
    if delivery == Delivery::Background {
        run_background_case_targeting(action, targeting, route, |pid, wid, driver| {
            test(pid, wid, driver, "background")
        });
    } else {
        run_case(
            native_foreground_case("appkit", action, targeting, route),
            |pid, wid, driver| {
                test(pid, wid, driver, "foreground");
                Observation::delivered_with_fixture_state(Vec::new())
            },
        );
    }
}

fn scroll_tall_view(delivery: Delivery) {
    run_input_pair(
        "scroll",
        Targeting::Ax,
        delivery,
        |pid, wid, driver, mode| {
            let pre = snapshot_elements(driver, pid, wid);
            assert!(pre.tree_text().contains("scroll_offset=0"));
            let index = element_index_by_id(pre.tree_text(), "scroll-tall")
                .or_else(|| element_index_containing(pre.tree_text(), "SCROLL_TOP_MARKER_v1"))
                .unwrap_or_else(|| {
                    panic!("scroll-tall element_index not found:\n{}", pre.tree_text())
                });
            let response = driver.call(
                "scroll",
                serde_json::json!({
                    "pid": pid, "window_id": wid, "element_token": pre.element_token(index),
                    "direction": "down", "amount": 5, "delivery_mode": mode
                }),
            );
            assert!(
                !response.is_error(),
                "AppKit {mode} scroll failed: {}",
                response.raw
            );
            pointer::wait(driver, pid, wid, |tree| {
                tree.contains("scroll_offset=") && !tree.contains("scroll_offset=0")
            });
        },
    );
}

#[test]
#[ignore]
fn harness_appkit_scroll_foreground() {
    scroll_tall_view(Delivery::Foreground);
}

#[test]
#[ignore]
fn harness_appkit_scroll_background() {
    scroll_tall_view(Delivery::Background);
}

/// counter: click the increment button via element_index, verify the
/// counter label flips from 0 to 1.
#[test]
#[ignore]
fn harness_appkit_counter() {
    run_background_case(
        "left_click",
        DriverRoute::MacosAxAction,
        |pid, wid, driver| {
            let snap_pre = snapshot_elements(driver, pid, wid);
            assert!(
                !looks_empty(snap_pre.tree_text()),
                "required AppKit AX tree is empty"
            );
            let pre_text = snap_pre.tree_text().to_owned();
            assert!(
                pre_text.contains("counter=0"),
                "counter not 0 pre-click; snapshot:\n{pre_text}"
            );

            let idx = element_index_by_id(snap_pre.tree_text(), "btn-increment")
                .expect("btn-increment element_index not found");

            let click_resp = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": snap_pre.element_token(idx),
                    "action": "press",
                    "delivery_mode": "background"
                }),
            );
            assert!(
                !click_resp.is_error(),
                "AppKit counter click failed: {}",
                click_resp.text()
            );
            println!("click resp: {}", click_resp.text());

            // The button stays unchanged. Only its sibling label advances.
            assert_eq!(
                click_resp.action_effect(),
                Some("confirmed"),
                "{}",
                click_resp.raw
            );

            let snap_post = snapshot_elements(driver, pid, wid);
            let post_text = snap_post.tree_text().to_owned();
            assert!(
                post_text.contains("counter=1"),
                "counter did not advance to 1 after press; post snapshot:\n{post_text}"
            );

            // Reset writes the same label both times. The second write may
            // post a notification but does not change its value.
            let mut snapshot = snap_post;
            for expected in ["confirmed", "unverifiable"] {
                let reset = driver.call(
                    "click",
                    serde_json::json!({
                        "pid": pid,
                        "window_id": wid,
                        "element_token": element_token_by_id(&snapshot, "btn-reset"),
                        "delivery_mode": "background"
                    }),
                );
                assert_eq!(reset.action_effect(), Some(expected), "{}", reset.raw);
                snapshot = snapshot_elements(driver, pid, wid);
                assert!(snapshot.tree_text().contains("counter=0"));
            }
        },
    );
}

/// AppKit answers an accessibility press whose handler raises with an AX
/// error, as Finder's toolbar view switcher does after switching (#3835). A
/// checkbox that toggled before raising is reported as performed and
/// confirmed; one that changed nothing keeps the error.
#[test]
#[ignore]
fn harness_appkit_erroring_toggle_press_counts_only_when_its_value_moved() {
    let case = native_background_case(
        "appkit",
        "toggle_press_error",
        Targeting::Ax,
        DriverRoute::MacosAxAction,
    );
    let cell_id = case.cell_id.clone();
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_macos_daemon_proxy_named(&cell_id)
            .expect("start installed macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let harness = Harness::launch_with_erroring_toggles();
        let pid = harness.pid;
        let (wid, _) = driver
            .find_window(pid as i64, "CuaTestHarness AppKit")
            .expect("AppKit main window not found");

        let (_, passed) = run_with_background_oracles(
            &mut driver,
            TargetWindow {
                pid,
                native_id: wid,
            },
            |driver| {
                let press = |driver: &mut McpDriver, identifier: &str| {
                    let snapshot = snapshot_elements(driver, pid, wid);
                    driver.call(
                        "click",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": wid,
                            "element_token": element_token_by_id(&snapshot, identifier),
                            "action": "press",
                            "delivery_mode": "background"
                        }),
                    )
                };
                let state = |driver: &mut McpDriver| {
                    snapshot_elements(driver, pid, wid).tree_text().to_owned()
                };
                assert!(
                    state(driver).contains("acts_then_errors=false errors_only=false"),
                    "erroring toggles did not start off"
                );

                let acted = press(driver, "chk-acts-then-errors");
                assert!(
                    !acted.is_error(),
                    "a press whose value moved was reported as failed: {}",
                    acted.raw
                );
                assert_eq!(acted.action_effect(), Some("confirmed"), "{}", acted.raw);
                assert!(
                    acted.text().contains("although the app returned AX error"),
                    "result does not name the AX error: {}",
                    acted.raw
                );

                let refused = press(driver, "chk-errors-only");
                assert!(
                    refused.is_error(),
                    "a press that changed nothing was reported as performed: {}",
                    refused.raw
                );
                assert!(
                    refused
                        .text()
                        .contains("AXUIElementPerformAction(AXPress) returned"),
                    "{}",
                    refused.raw
                );

                std::thread::sleep(Duration::from_millis(200));
                let after = state(driver);
                assert!(
                    after.contains("acts_then_errors=true errors_only=false"),
                    "fixture state after the presses:\n{after}"
                );
            },
        )
        .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));

        Observation::delivered_with_fixture_state(passed)
    });
}

/// A disabled control is published with `enabled: false` and its frame, and a
/// press on its token is refused without changing it (#3949).
#[test]
#[ignore]
fn harness_appkit_disabled_control_is_published_and_its_press_refused() {
    let case = native_background_case(
        "appkit",
        "disabled_control_press",
        Targeting::Ax,
        DriverRoute::MacosAxAction,
    );
    let cell_id = case.cell_id.clone();
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_macos_daemon_proxy_named(&cell_id)
            .expect("start installed macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let harness = Harness::launch_with_disabled_control();
        let pid = harness.pid;
        let (wid, _) = driver
            .find_window(pid as i64, "CuaTestHarness AppKit")
            .expect("AppKit main window not found");

        let (_, passed) = run_with_background_oracles(
            &mut driver,
            TargetWindow {
                pid,
                native_id: wid,
            },
            |driver| {
                let snapshot = snapshot_elements(driver, pid, wid);
                assert!(
                    snapshot.tree_text().contains("disabled_checked=false"),
                    "disabled checkbox did not start off"
                );
                let index = element_index_by_id(snapshot.tree_text(), "chk-disabled")
                    .unwrap_or_else(|| {
                        panic!(
                            "the disabled checkbox has no element_index:\n{}",
                            snapshot.tree_text()
                        )
                    });
                let element = snapshot.structured()["elements"]
                    .as_array()
                    .and_then(|elements| {
                        elements
                            .iter()
                            .find(|element| element["element_index"].as_u64() == Some(index))
                    })
                    .cloned()
                    .expect("the disabled checkbox is missing from elements");
                assert_eq!(element["enabled"], false, "{element}");
                assert!(
                    element["frame"]["w"].as_f64().unwrap_or(0.0) > 0.0,
                    "the disabled checkbox has no frame: {element}"
                );

                let refused = driver.call(
                    "click",
                    serde_json::json!({
                        "pid": pid as i64,
                        "window_id": wid,
                        "element_token": element["element_token"],
                        "action": "press",
                        "delivery_mode": "background"
                    }),
                );
                assert!(
                    refused.is_error(),
                    "a press on a disabled control was reported as performed: {}",
                    refused.raw
                );
                assert_eq!(
                    refused.structured()["code"],
                    "element_disabled",
                    "{}",
                    refused.raw
                );

                // Every other token writer refuses the same control the same way.
                let token = &element["element_token"];
                let writers = [
                    ("set_value", serde_json::json!({ "value": "1" })),
                    ("click", serde_json::json!({"button":"right"})),
                    ("click", serde_json::json!({"count":2})),
                    ("click", serde_json::json!({ "button": "middle" })),
                    ("type_text", serde_json::json!({ "text": "x" })),
                ];
                for (tool, mut args) in writers {
                    args["pid"] = serde_json::json!(pid as i64);
                    args["window_id"] = serde_json::json!(wid);
                    args["element_token"] = token.clone();
                    let refused = driver.call(tool, args);
                    assert!(
                        refused.is_error() && refused.structured()["code"] == "element_disabled",
                        "{tool} on a disabled control was not refused as element_disabled: {}",
                        refused.raw
                    );
                    assert!(
                        refused.text().contains("AXEnabled=false"),
                        "{tool} refusal did not name the cause: {}",
                        refused.raw
                    );
                }

                std::thread::sleep(Duration::from_millis(200));
                let after = snapshot_elements(driver, pid, wid);
                assert!(
                    after.tree_text().contains("disabled_checked=false"),
                    "a refused action changed the disabled checkbox:\n{}",
                    after.tree_text()
                );
            },
        )
        .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));

        Observation::delivered_with_fixture_state(passed)
    });
}

/// A foreground call into a background app skips the early `AXEnabled` read so
/// activation can enable the control, and reads it again before input. A
/// control enabled only while its app is active reads `enabled: false` from
/// behind another app and is acted on; one that stays disabled is refused as
/// `element_disabled`, not clicked, double-clicked, middle-clicked or typed
/// into.
#[test]
#[ignore]
fn harness_appkit_foreground_from_the_background_rereads_enablement_after_activation() {
    let case = native_foreground_case(
        "appkit",
        "activation_enablement",
        Targeting::Ax,
        DriverRoute::MacosAxAction,
    );
    let cell_id = case.cell_id.clone();
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_macos_daemon_proxy_named(&cell_id)
            .expect("start installed macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let harness = Harness::launch_with_disabled_control();
        let pid = harness.pid;
        let (wid, _) = driver
            .find_window(pid as i64, "CuaTestHarness AppKit")
            .expect("AppKit main window not found");
        let target = TargetWindow {
            pid,
            native_id: wid,
        };
        let sentinel = ForegroundSentinel::launch(&mut driver);
        driver.start_behavior_recording();

        // (tool, target id, extra args, fixture label after delivery, or None
        // when the target stays disabled and the call must be refused)
        let calls = [
            (
                "click",
                "btn-active-only",
                serde_json::json!({}),
                Some("active_only=click"),
            ),
            (
                "click",
                "btn-active-only",
                serde_json::json!({"count":2}),
                Some("active_only=double_click"),
            ),
            (
                "click",
                "btn-active-only",
                serde_json::json!({ "button": "middle" }),
                Some("active_only=middle_click"),
            ),
            (
                "type_text",
                "txt-active-only",
                serde_json::json!({ "text": "ok" }),
                Some("active_only=text:ok"),
            ),
            (
                "click",
                "chk-disabled",
                serde_json::json!({"count":2}),
                None,
            ),
            (
                "click",
                "chk-disabled",
                serde_json::json!({ "button": "middle" }),
                None,
            ),
            (
                "type_text",
                "chk-disabled",
                serde_json::json!({ "text": "x" }),
                None,
            ),
        ];
        for (tool, id, mut args, delivered) in calls {
            // Each call starts with the harness behind another app, the case
            // in which the early read is skipped.
            sentinel
                .prepare_background_observation(&mut driver, target)
                .unwrap_or_else(|error| panic!("put the harness in the background: {error}"));
            let snapshot = snapshot_elements(&mut driver, pid, wid);
            let index = element_index_by_id(snapshot.tree_text(), id)
                .unwrap_or_else(|| panic!("{id} has no element_index:\n{}", snapshot.tree_text()));
            let element = snapshot.structured()["elements"]
                .as_array()
                .and_then(|elements| {
                    elements
                        .iter()
                        .find(|element| element["element_index"].as_u64() == Some(index))
                })
                .cloned()
                .unwrap_or_else(|| panic!("{id} is missing from elements"));
            assert_eq!(
                element["enabled"], false,
                "{id} is not disabled while its app is in the background: {element}"
            );
            let activations_before = activations(&snapshot);
            args["pid"] = serde_json::json!(pid as i64);
            args["window_id"] = serde_json::json!(wid);
            args["element_token"] = element["element_token"].clone();
            args["delivery_mode"] = serde_json::json!("foreground");
            let response = driver.call(tool, args);
            let Some(expected) = delivered else {
                assert!(
                    response.is_error() && response.structured()["code"] == "element_disabled",
                    "foreground {tool} on {id}, which stays disabled, was not refused as \
                     element_disabled: {}",
                    response.raw
                );
                // An early refusal returns the same code; the activation count
                // shows this one came from the read after activation.
                let deadline = Instant::now() + Duration::from_secs(3);
                loop {
                    let after = snapshot_elements(&mut driver, pid, wid);
                    if activations(&after) > activations_before {
                        break;
                    }
                    assert!(
                        Instant::now() < deadline,
                        "foreground {tool} on {id} was refused without activating the app:\n{}",
                        after.tree_text()
                    );
                    std::thread::sleep(Duration::from_millis(100));
                }
                continue;
            };
            assert!(
                !response.is_error(),
                "foreground {tool} on {id}, which activation enables, failed: {}",
                response.raw
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let after = snapshot_elements(&mut driver, pid, wid);
                if after.tree_text().contains(expected) {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "foreground {tool} on {id} did not record {expected}:\n{}",
                    after.tree_text()
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        }

        std::thread::sleep(Duration::from_millis(200));
        let after = snapshot_elements(&mut driver, pid, wid);
        assert!(
            after.tree_text().contains("disabled_checked=false"),
            "a refused foreground action changed the disabled checkbox:\n{}",
            after.tree_text()
        );
        Observation::delivered_with_fixture_state(Vec::new())
    });
}

/// The token of the first element in `snapshot` with `role` whose label or
/// value is exactly `text`.
fn element_token_by_role_text(snapshot: &ToolResponse, role: &str, text: &str) -> Option<String> {
    snapshot.structured()["elements"]
        .as_array()?
        .iter()
        .find(|element| {
            element["role"] == role && (element["label"] == text || element["value"] == text)
        })
        .and_then(|element| element["element_token"].as_str())
        .map(str::to_owned)
}

/// Press the fixture's Save… button and wait until the sheet's name field,
/// holding `harness-untitled`, is in the window's tree. Returns that snapshot
/// and the field's token.
fn open_save_sheet(
    driver: &mut McpDriver,
    pid: u32,
    wid: u64,
    delivery: Delivery,
) -> (ToolResponse, String) {
    let snapshot = snapshot_elements(driver, pid, wid);
    // AppKit often answers this press with -25204 or -25205 while the panel
    // loads, after opening it; the sheet appearing below is the evidence.
    driver.call(
        "click",
        serde_json::json!({
            "pid": pid as i64,
            "window_id": wid,
            "element_token": element_token_by_id(&snapshot, "btn-save-sheet"),
            "action": "press",
            "delivery_mode": "background"
        }),
    );
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = snapshot_elements(driver, pid, wid);
        let ready = !snapshot.is_error()
            && snapshot.structured()["degraded"] != true
            && (delivery == Delivery::Background
                || snapshot.tree_text().contains("save_sheet=key"));
        let field = ready
            .then(|| element_token_by_role_text(&snapshot, "AXTextField", "harness-untitled"))
            .flatten();
        if let Some(field) = field {
            assert!(
                snapshot.tree_text().contains("AXSheet"),
                "{}",
                snapshot.tree_text()
            );
            return (snapshot, field);
        }
        assert!(
            Instant::now() < deadline,
            "the Save sheet was not ready for {delivery:?} input: {}",
            snapshot.raw
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// The sheet's own CGWindowID: the pid's other on-screen window.
fn save_sheet_window_id(driver: &mut McpDriver, pid: u32, wid: u64) -> u64 {
    let windows = driver.call("list_windows", serde_json::json!({"pid": pid as i64}));
    windows.structured()["windows"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|window| window["is_on_screen"] == true)
        .filter_map(|window| window["window_id"].as_u64())
        .find(|id| *id != wid)
        .unwrap_or_else(|| panic!("the sheet has no window of its own: {}", windows.raw))
}

/// Wait until the fixture records `state` and the sheet is gone.
fn await_save_sheet_closed(driver: &mut McpDriver, pid: u32, wid: u64, state: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let after = snapshot_elements(driver, pid, wid);
        if after.tree_text().contains(state) && !after.tree_text().contains("AXSheet") {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "the panel did not end with {state}:\n{}",
            after.tree_text()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Wait until the button labelled `label` is published enabled and return its
/// token from that fresh snapshot. NSSavePanel re-validates the name after the
/// field's value changes and reports its Save button `AXEnabled=false` until
/// that settles, so a token read right after typing the name can name a button
/// that is still disabled; the driver refuses to press one (`element_disabled`).
fn await_enabled_button(driver: &mut McpDriver, pid: u32, wid: u64, label: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let snapshot = snapshot_elements(driver, pid, wid);
        let token = snapshot.structured()["elements"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|element| {
                element["role"] == "AXButton"
                    && element["label"] == label
                    && element["enabled"] != false
            })
            .and_then(|element| element["element_token"].as_str())
            .map(str::to_owned);
        if let Some(token) = token {
            return token;
        }
        assert!(
            Instant::now() < deadline,
            "the {label} button never reported enabled:\n{}",
            snapshot.tree_text()
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// An NSSavePanel shown as a sheet has its own CGWindowID, but its controls
/// are in the accessibility tree of the window it is attached to (#3351,
/// #4392). Its name field and Save button act by element token through that
/// window in the background, and a read of the sheet's own id walks the
/// sheet: its name field is there and the parent's controls are not.
#[test]
#[ignore]
fn harness_appkit_save_sheet_controls_act_through_their_window() {
    run_case_with(
        native_background_case(
            "appkit",
            "save_sheet",
            Targeting::Ax,
            DriverRoute::MacosAxAction,
        ),
        Harness::launch_with_save_sheet,
        |pid, wid, driver| {
            let (_, passed) = run_with_background_oracles(
                driver,
                TargetWindow {
                    pid,
                    native_id: wid,
                },
                |driver| {
                    let (_, name_field) = open_save_sheet(driver, pid, wid, Delivery::Background);
                    let named = driver.call(
                        "set_value",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": wid,
                            "element_token": name_field,
                            "value": "harness-sheet"
                        }),
                    );
                    assert!(
                        !named.is_error(),
                        "set the sheet's name field: {}",
                        named.raw
                    );
                    let snapshot = snapshot_elements(driver, pid, wid);
                    assert!(
                        element_token_by_role_text(&snapshot, "AXTextField", "harness-sheet")
                            .is_some(),
                        "the name field does not read back the new name:\n{}",
                        snapshot.tree_text()
                    );

                    let sheet_id = save_sheet_window_id(driver, pid, wid);
                    let own = snapshot_elements(driver, pid, sheet_id);
                    assert!(
                        !own.is_error()
                            && element_token_by_role_text(&own, "AXTextField", "harness-sheet")
                                .is_some()
                            && !own.tree_text().contains("btn-save-sheet"),
                        "a read of the sheet's own id does not hold only the sheet: {}",
                        own.raw
                    );

                    let save = await_enabled_button(driver, pid, wid, "Save");
                    let saved = driver.call(
                        "click",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": wid,
                            "element_token": save,
                            "action": "press",
                            "delivery_mode": "background"
                        }),
                    );
                    assert!(
                        !saved.is_error(),
                        "press the sheet's Save button: {}",
                        saved.raw
                    );
                    await_save_sheet_closed(
                        driver,
                        pid,
                        wid,
                        "save_sheet=saved name=harness-sheet",
                    );
                },
            )
            .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
            Observation::delivered_with_fixture_state(passed)
        },
    );
}

/// While a sheet attached to the window holds focus, a foreground key aimed
/// at the window reaches the sheet (#4392): Return saves under the default
/// name. A key aimed at the sheet's own id still works: Escape cancels.
#[test]
#[ignore]
fn harness_appkit_foreground_key_reaches_an_attached_sheet() {
    run_case_with(
        native_foreground_case(
            "appkit",
            "save_sheet_press_key",
            Targeting::Ax,
            DriverRoute::MacosCgEventHid,
        ),
        Harness::launch_with_save_sheet,
        |pid, wid, driver| {
            let press = |driver: &mut McpDriver, window_id: u64, key: &str| {
                let pressed = driver.call(
                    "press_key",
                    serde_json::json!({
                        "pid": pid as i64,
                        "window_id": window_id,
                        "key": key,
                        "delivery_mode": "foreground"
                    }),
                );
                assert!(
                    !pressed.is_error(),
                    "foreground {key} aimed at window {window_id} failed: {}",
                    pressed.raw
                );
            };
            open_save_sheet(driver, pid, wid, Delivery::Foreground);
            // A key panel can still be validating its default name. Send
            // Return only once, when the default action can accept it.
            await_enabled_button(driver, pid, wid, "Save");
            press(driver, wid, "return");
            await_save_sheet_closed(driver, pid, wid, "save_sheet=saved name=harness-untitled");

            open_save_sheet(driver, pid, wid, Delivery::Foreground);
            let sheet_id = save_sheet_window_id(driver, pid, wid);
            press(driver, sheet_id, "escape");
            await_save_sheet_closed(driver, pid, wid, "save_sheet=cancelled");
            Observation::delivered_with_fixture_state(Vec::new())
        },
    );
}

/// With a sheet open, the sheet is the app's focused window and its parent
/// stays main (#10054). A background menu command aimed at the sheet runs. A
/// menu shortcut aimed at the parent is refused and names the sheet. The
/// command uses `invoke_menu` because a shortcut aimed at a Save panel goes to
/// the panel, not to the app's menu.
#[test]
#[ignore]
fn harness_appkit_background_menu_command_runs_under_a_sheet() {
    run_case_with(
        native_background_case(
            "appkit",
            "save_sheet_menu",
            Targeting::Ax,
            DriverRoute::MacosAxAction,
        ),
        Harness::launch_with_save_sheet,
        |pid, wid, driver| {
            let (_, passed) = run_with_background_oracles(
                driver,
                TargetWindow {
                    pid,
                    native_id: wid,
                },
                |driver| {
                    open_save_sheet(driver, pid, wid, Delivery::Background);
                    let sheet_id = save_sheet_window_id(driver, pid, wid);

                    let refused = driver.call(
                        "press_key",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": wid,
                            "key": "j", "modifiers": ["ctrl", "cmd"],
                            "delivery_mode": "background"
                        }),
                    );
                    assert!(
                        refused.is_error()
                            && refused.structured()["code"] == "background_unavailable"
                            && refused.structured()["reason"] == "window_not_key"
                            && refused.text().contains(&format!("window {sheet_id}")),
                        "a shortcut aimed at the window under sheet {sheet_id}: {}",
                        refused.raw
                    );
                    let before = snapshot_elements(driver, pid, wid);
                    assert!(
                        before.tree_text().contains("menu_action=none"),
                        "the refused shortcut ran its command:\n{}",
                        before.tree_text()
                    );

                    let sent = driver.call(
                        "invoke_menu",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": sheet_id,
                            "path": ["Window", "Record Command"]
                        }),
                    );
                    assert!(
                        !sent.is_error(),
                        "a menu command aimed at the sheet: {}",
                        sent.raw
                    );
                    let deadline = Instant::now() + Duration::from_secs(5);
                    loop {
                        let after = snapshot_elements(driver, pid, wid);
                        if after
                            .tree_text()
                            .contains("menu_action=window_record_command")
                        {
                            break;
                        }
                        assert!(
                            Instant::now() < deadline,
                            "the menu command did not reach the fixture:\n{}",
                            after.tree_text()
                        );
                        std::thread::sleep(Duration::from_millis(100));
                    }
                },
            )
            .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
            Observation::delivered_with_fixture_state(passed)
        },
    );
}

/// Resolve the native AppKit button from a screenshot-space PX target, then
/// deliver through the background-safe AX hit-test bridge while another app
/// remains fully foreground.
#[test]
#[ignore]
fn harness_appkit_counter_px_background() {
    run_background_case_targeting(
        "left_click",
        Targeting::Px,
        DriverRoute::MacosAxAction,
        |pid, wid, driver| {
            let _observer = pointer::check_peers(driver, pid, wid, "background", |_, s| {
                element_pixel_frame(s, "btn-increment")
            });
            let refreshed = snapshot_elements(driver, pid, wid);
            let (x, y, width, height) = element_pixel_frame(&refreshed, "btn-increment");
            let response = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "x": x + width / 2.0,
                    "y": y + height / 2.0,
                    "delivery_mode": "background"
                }),
            );
            assert!(
                !response.is_error(),
                "AppKit PX background click failed: {}",
                response.text()
            );
            assert_eq!(
                response.action_effect(),
                Some("confirmed"),
                "{}",
                response.raw
            );
            assert!(
                snapshot_elements(driver, pid, wid)
                    .tree_text()
                    .contains("counter=1"),
                "AppKit PX background click did not advance counter"
            );
        },
    );
}

fn click_target(action: &str, delivery: Delivery, mut args: serde_json::Value) {
    use serde_json::json;
    run_input_pair(action, Targeting::Px, delivery, |pid, wid, driver, mode| {
        let pre = snapshot_elements(driver, pid, wid);
        let (x, y, w, h) = element_pixel_frame(&pre, "btn-clicktarget");
        args["pid"] = json!(pid);
        args["window_id"] = json!(wid);
        args["x"] = json!(x + w / 2.);
        args["y"] = json!(y + h / 2.);
        args["delivery_mode"] = json!(mode);
        let response = driver.call("click", args);
        assert!(
            !response.is_error(),
            "AppKit {mode} {action} failed: {}",
            response.raw
        );
        let expected = format!("last_action={action}");
        pointer::wait(driver, pid, wid, |tree| {
            tree.contains(&expected)
                && (action != "double_click"
                    || delivery != Delivery::Background
                    || tree.contains("clicks=2"))
        });
    });
}

#[test]
#[ignore]
fn harness_appkit_right_click_px_foreground() {
    click_target(
        "right_click",
        Delivery::Foreground,
        serde_json::json!({"button":"right"}),
    );
}

#[test]
#[ignore]
fn harness_appkit_right_click_px_background() {
    click_target(
        "right_click",
        Delivery::Background,
        serde_json::json!({"button":"right"}),
    );
}

#[test]
#[ignore]
fn harness_appkit_double_click_px_foreground() {
    click_target(
        "double_click",
        Delivery::Foreground,
        serde_json::json!({"count":2}),
    );
}

#[test]
#[ignore]
fn harness_appkit_double_click_px_background() {
    click_target(
        "double_click",
        Delivery::Background,
        serde_json::json!({"count":2}),
    );
}

/// Foreground input aimed at the window with a point beside it is refused
/// before the window comes forward or the pointer moves, and the app under that
/// point sees none of it.
#[test]
#[ignore]
fn harness_appkit_foreground_refuses_points_outside_the_window() {
    use serde_json::json;
    let mut case = native_foreground_case(
        "appkit",
        "point_outside_window",
        Targeting::Px,
        DriverRoute::MacosCgEventHid,
    );
    case.oracles.push(OracleKind::NoLeakedInput);
    run_case(case, |pid, wid, driver| {
        let directory = tempfile::tempdir().expect("create bystander journal directory");
        let journal = directory.path().join("pointer.jsonl");
        std::fs::write(&journal, "").expect("initialize bystander journal");
        let bystander = Harness::launch_with_oracles(None, Some(&journal));
        let (beside, _) = driver
            .find_window(bystander.pid as i64, "CuaTestHarness AppKit")
            .expect("find the bystander window");
        // The bystander shows to the right of the target.
        let (_, _, width, height) = pixels::window_bounds(&snapshot_elements(driver, pid, wid));
        for (pid, wid, x) in [(bystander.pid, beside, 180.0), (pid, wid, 20.0)] {
            let moved = driver.call(
                "set_window_frame",
                json!({
                    "pid": pid, "window_id": wid,
                    "x": x, "y": 40.0, "width": width, "height": height
                }),
            );
            assert!(!moved.is_error(), "set_window_frame: {}", moved.text());
        }
        let pre = snapshot_elements(driver, pid, wid);
        let size = |axis: &str| pre.structured()[axis].as_f64().expect("screenshot size");
        let y = size("screenshot_height") / 2.0;
        let inside = size("screenshot_width") / 2.0;
        let outside = (width + 60.0) * size("screenshot_width") / width;

        let observer = NativeObserver::new();
        let target = TargetWindow {
            pid,
            native_id: wid,
        };
        let before = observer.snapshot(target).expect("observe the desktop");
        for (tool, mut args) in [
            ("click", json!({"x": outside, "y": y})),
            ("click", json!({"x": outside, "y": y, "count": 2})),
            ("click", json!({"x": outside, "y": y, "button": "right"})),
            (
                "scroll",
                json!({"x": outside, "y": y, "direction": "down", "amount": 2}),
            ),
            (
                "drag",
                json!({"from_x": outside, "from_y": y, "to_x": inside, "to_y": y}),
            ),
            (
                "drag",
                json!({"from_x": inside, "from_y": y, "to_x": outside, "to_y": y}),
            ),
        ] {
            args["pid"] = json!(pid);
            args["window_id"] = json!(wid);
            args["delivery_mode"] = json!("foreground");
            let refused = driver.call(tool, args.clone());
            assert!(
                refused.is_error(),
                "{tool} {args} was sent: {}",
                refused.raw
            );
            let said = refused.structured();
            assert_eq!(said["code"], "invalid_arguments", "{tool} {args}: {said}");
            assert_eq!(said["reason"], "point_outside_window", "{tool}: {said}");
        }
        std::thread::sleep(Duration::from_millis(500));
        let after = observer.snapshot(target).expect("observe the desktop");
        assert_eq!(after.foreground, before.foreground, "the front app changed");
        assert_eq!(after.cursor_pos, before.cursor_pos, "the pointer moved");
        let leaked: Vec<String> = std::fs::read_to_string(&journal)
            .expect("read bystander journal")
            .lines()
            .filter(|line| !line.contains("\"ready\"") && !line.contains("\"moved\""))
            .map(str::to_owned)
            .collect();
        assert!(leaked.is_empty(), "the bystander got input: {leaked:?}");

        // The same window still takes a click at a point of its own.
        let (x, y, w, h) = element_pixel_frame(&pre, "btn-increment");
        let clicked = driver.call(
            "click",
            json!({
                "pid": pid, "window_id": wid, "x": x + w / 2.0, "y": y + h / 2.0,
                "delivery_mode": "foreground"
            }),
        );
        assert!(!clicked.is_error(), "click inside: {}", clicked.raw);
        pointer::wait(driver, pid, wid, |tree| tree.contains("counter=1"));
        Observation::delivered_with_fixture_state(vec![OracleKind::NoLeakedInput])
    });
}

fn drag_slider(delivery: Delivery) {
    run_input_pair(
        "slider_drag",
        Targeting::Px,
        delivery,
        |pid, wid, driver, mode| {
            let pre = snapshot_elements(driver, pid, wid);
            assert!(pre.tree_text().contains("slider_value=0"));
            let (x, y, w, h) = element_pixel_frame(&pre, "sld-value");
            let response = driver.call(
                "drag",
                serde_json::json!({
                    "pid": pid, "window_id": wid,
                    "from_x": x + w * 0.05, "from_y": y + h / 2.,
                    "to_x": x + w * 0.90, "to_y": y + h / 2.,
                    "duration_ms": 500, "steps": 30, "delivery_mode": mode
                }),
            );
            assert!(
                !response.is_error(),
                "AppKit {mode} drag failed: {}",
                response.raw
            );
            if delivery == Delivery::Background {
                assert_eq!(
                    response.action_delivery_mode(),
                    Some(mode),
                    "{}",
                    response.raw
                );
            }
            pointer::wait(driver, pid, wid, |tree| {
                pointer::slider_number(tree, "slider_value=")
                    .is_some_and(|value| (80..=100).contains(&value))
                    && pointer::slider_number(tree, "starts=") == Some(1)
            });
        },
    );
}

#[test]
#[ignore]
fn harness_appkit_slider_drag_px_foreground() {
    drag_slider(Delivery::Foreground);
}

#[test]
#[ignore]
fn harness_appkit_slider_drag_px_background() {
    drag_slider(Delivery::Background);
}

/// Run `action` on the AppKit fixture element `element_id` while the
/// foreground sentinel covers the fixture, and require a
/// `background_unavailable` refusal with `reason` that left `unchanged` in the
/// fixture and never raised the window, not even for a frame.
fn run_background_menu_refusal(
    action: &str,
    element_id: &str,
    unchanged: &str,
    reason: &str,
    call: impl FnOnce(&mut McpDriver, u32, u64, String) -> ToolResponse,
) {
    let case = native_background_case("appkit", action, Targeting::Ax, DriverRoute::MacosAxAction)
        .expecting_refusal(vec![RefusalCode::BackgroundUnavailable]);
    run_case(case, |pid, wid, driver| {
        let (refused, passed) = run_with_background_oracles(
            driver,
            TargetWindow {
                pid,
                native_id: wid,
            },
            |driver| {
                let pre = snapshot_elements(driver, pid, wid);
                assert!(
                    pre.tree_text().contains(unchanged),
                    "fixture is missing {unchanged}:\n{}",
                    pre.tree_text()
                );
                let refused = call(driver, pid, wid, element_token_by_id(&pre, element_id));
                std::thread::sleep(Duration::from_millis(250));
                assert!(
                    snapshot_elements(driver, pid, wid)
                        .tree_text()
                        .contains(unchanged),
                    "a refused menu action changed the fixture: {}",
                    refused.raw
                );
                refused
            },
        )
        .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
        assert!(
            refused.is_error(),
            "a menu in a covered background window was opened instead of refused: {}",
            refused.raw
        );
        assert_eq!(
            refused.structured()["code"],
            "background_unavailable",
            "{}",
            refused.raw
        );
        assert_eq!(refused.structured()["reason"], reason, "{}", refused.raw);
        let mut passed = passed;
        passed.push(OracleKind::FixtureState);
        Observation::refused(
            RefusalCode::BackgroundUnavailable,
            passed,
            refused.text(),
            Evidence::default(),
        )
    });
}

/// popup_select through set_value in the background. AppKit lists a popup's
/// items only while its menu is open, and opening the menu of an app that is
/// not frontmost raises its window over the user's window for a frame or two
/// before the driver can put it back. So set_value chooses the item by
/// type-select instead: it shows the app active to itself with AppKit's own
/// activation records, types the item's title into the closed popup and reads
/// the popup back. The menu never opens, so the window must never rise, even
/// transiently (the z-order oracle samples the window order while the action
/// runs), and the user's front window keeps focus. Refusals stay owned by the
/// popup click and context menu tests below.
#[test]
#[ignore]
fn harness_appkit_popup_set_value_background_never_raises_the_window() {
    popup_set_value_in_the_background("popup_set_value", false);
}

/// The same after a background press, which can leave the app counting itself
/// active with no key window (#9823).
#[test]
#[ignore]
fn harness_appkit_popup_set_value_background_after_a_press() {
    popup_set_value_in_the_background("popup_set_value_after_press", true);
}

fn popup_set_value_in_the_background(action: &str, press_first: bool) {
    run_case(
        native_background_case("appkit", action, Targeting::Ax, DriverRoute::MacosAxValue),
        |pid, wid, driver| {
            let (set, passed) = run_with_background_oracles(
                driver,
                TargetWindow {
                    pid,
                    native_id: wid,
                },
                |driver| {
                    let pre = snapshot_elements(driver, pid, wid);
                    assert!(
                        pre.tree_text().contains("popup_value=Choose a team"),
                        "popup fixture missing:\n{}",
                        pre.tree_text()
                    );
                    let pre = if press_first {
                        let press = driver.call(
                            "click",
                            serde_json::json!({
                                "pid": pid as i64,
                                "window_id": wid,
                                "element_token": element_token_by_id(&pre, "btn-increment")
                            }),
                        );
                        assert!(!press.is_error(), "press failed: {}", press.raw);
                        snapshot_elements(driver, pid, wid)
                    } else {
                        pre
                    };
                    let set = driver.call(
                        "set_value",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": wid,
                            "element_token": element_token_by_id(&pre, "pop-team"),
                            "value": "Finance"
                        }),
                    );
                    let deadline = Instant::now() + Duration::from_secs(2);
                    while !snapshot_elements(driver, pid, wid)
                        .tree_text()
                        .contains("popup_value=Finance")
                    {
                        assert!(
                            Instant::now() < deadline,
                            "popup set_value did not land: {}",
                            set.raw
                        );
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    set
                },
            )
            .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
            assert!(!set.is_error(), "popup set_value failed: {}", set.raw);
            assert!(
                set.text().contains("type-select"),
                "popup was set by opening its menu, not by type-select: {}",
                set.raw
            );
            Observation::delivered_with_fixture_state(passed)
        },
    );
}

/// popup_select through a background click: pressing the popup would open the
/// same menu, so it is refused the same way.
#[test]
#[ignore]
fn harness_appkit_popup_click_background_never_raises_the_window() {
    run_background_menu_refusal(
        "popup_click",
        "pop-team",
        "popup_value=Choose a team",
        "popup_menu_would_raise_window",
        |driver, pid, wid, token| {
            driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": token,
                    "delivery_mode": "background"
                }),
            )
        },
    );
}

/// The route the refusal names: with the user's agreement the window comes
/// forward (bring_to_front), and set_value then opens the menu, presses the
/// item and closes the menu.
#[test]
#[ignore]
fn harness_appkit_popup_set_value_after_bring_to_front() {
    run_case_with(
        native_foreground_case(
            "appkit",
            "popup_set_value_after_bring_to_front",
            Targeting::Ax,
            DriverRoute::MacosAxAction,
        ),
        || Harness::spawn(None, None, false, None, &[("CUA_APPKIT_POPUP_APPLY", "1")]).presented(),
        |pid, wid, driver| {
            use serde_json::json;

            let fronted = driver.call(
                "bring_to_front",
                serde_json::json!({ "pid": pid as i64, "window_id": wid }),
            );
            assert!(
                !fronted.is_error(),
                "bring_to_front failed: {}",
                fronted.text()
            );
            let snapshot = |driver: &mut McpDriver| {
                driver.call(
                    "get_window_state",
                    json!({
                        "pid": pid, "window_id": wid, "include_screenshot": false
                    }),
                )
            };
            let popup = |state: &ToolResponse| json!({"pid": pid, "window_id": wid, "element_token": element_token_by_id(state, "pop-team")});
            let open = |driver: &mut McpDriver, state: &ToolResponse| {
                let click = driver.call("click", popup(state));
                assert!(!click.is_error(), "open popup: {}", click.text());
                snapshot(driver)
            };

            // IR-02. No wait between the clicks. Apply records the choice and
            // resets the control to Low, so every trial needs a fresh commit.
            let mut state = snapshot(driver);
            for trial in 1..=10 {
                let menu = open(driver, &state);
                let medium = element_token_by_role_text(&menu, "AXMenuItem", "Medium")
                    .expect("the open popup lists Medium");
                let apply = element_token_by_id(&menu, "btn-apply-popup");
                let started = Instant::now();
                let batch = driver.call(
                    "run_steps",
                    json!({
                        "pid": pid, "window_id": wid,
                        "steps": [
                            {"tool": "click", "args": {"element_token": medium}},
                            {"tool": "click", "args": {"element_token": apply}}
                        ]
                    }),
                );
                eprintln!("IR-02 trial {trial} took {:?}", started.elapsed());
                assert!(!batch.is_error(), "{}", batch.text());
                state = snapshot(driver);
                assert!(
                    state
                        .tree_text()
                        .contains(&format!("applied_{trial}=Medium")),
                    "Apply overtook the selection on trial {trial}: {}",
                    state.tree_text()
                );
                assert!(
                    batch.structured()["steps"][0]["message"]
                        .as_str()
                        .is_some_and(|message| message.starts_with('✅')),
                    "unverified popup selection: {}",
                    batch.text()
                );
            }

            // A closed button and a button left open by a click share the
            // same guarantee when set_value returns.
            for (value, already_open) in [("High", false), ("Low", true)] {
                if already_open {
                    state = open(driver, &state);
                }
                let mut args = popup(&state);
                args["value"] = json!(value);
                let set = driver.call("set_value", args);
                assert!(!set.is_error(), "popup set_value failed: {}", set.text());
                state = snapshot(driver);
                assert!(
                    state.tree_text().contains(&format!("popup_value={value}")),
                    "popup did not commit {value}: {}",
                    set.text()
                );
            }
            Observation::delivered_with_fixture_state(Vec::new())
        },
    );
}

/// context_menu through right_click (AXShowMenu) in the background: the menu
/// would raise the covered window over the user's, so it is refused and the
/// window never rises.
#[test]
#[ignore]
fn harness_appkit_context_menu_background_never_raises_the_window() {
    run_background_menu_refusal(
        "context_menu",
        "btn-context",
        "menu_action=none",
        "context_menu_would_raise_window",
        |driver, pid, wid, token| {
            driver.call(
                "click",
                serde_json::json!({"button":"right",
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": token
                }),
            )
        },
    );
}

#[repr(C)]
#[derive(Clone, Copy)]
struct WarpPoint {
    x: f64,
    y: f64,
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWarpMouseCursorPosition(point: WarpPoint) -> i32;
}

/// Regression for trycua/cua#5476. With the real pointer parked outside the
/// target window, a window screenshot came back the size of the window but
/// with the window drawn smaller (about 96.5%) and pushed down by ~31 px, so
/// pixel targets read off it missed by ~37 px. The window must fill its own
/// screenshot edge to edge, whatever the pointer is doing.
#[test]
#[ignore]
fn harness_appkit_window_capture_ignores_pointer_outside_window() {
    run_case(
        native_readonly_case(
            "appkit",
            "window_capture_ignores_pointer_outside_window",
            Targeting::NotApplicable,
            DriverRoute::WindowState,
            vec![OracleKind::Pixels],
        ),
        |pid, wid, driver| {
            use base64::Engine as _;

            // Offset the window from the screen origin and leave room above
            // it. Keep its current size: the harness window is not resizable
            // (no settable AXSize), and set_window_frame only writes AXSize
            // when the size changes.
            let listed = driver.call("list_windows", serde_json::json!({ "pid": pid as i64 }));
            assert!(!listed.is_error(), "list_windows: {}", listed.text());
            let current = listed.structured()["windows"]
                .as_array()
                .and_then(|windows| {
                    windows
                        .iter()
                        .find(|w| w["window_id"].as_u64() == Some(wid))
                })
                .map(|w| w["bounds"].clone())
                .expect("AppKit harness window bounds");
            let width = current["width"].as_f64().expect("window width");
            let height = current["height"].as_f64().expect("window height");
            let (x, y) = (180.0, 260.0);
            let moved = driver.call(
                "set_window_frame",
                serde_json::json!({
                    "pid": pid as i64, "window_id": wid,
                    "x": x, "y": y, "width": width, "height": height
                }),
            );
            assert!(!moved.is_error(), "set_window_frame: {}", moved.text());

            // Park the real pointer just above the window, outside its frame
            // but close enough for ScreenCaptureKit to fold it into the
            // capture (a benchmark parked it 27 pt above a window's top edge).
            // SAFETY: plain CoreGraphics call with a by-value point.
            unsafe {
                CGWarpMouseCursorPosition(WarpPoint {
                    x: x + width / 2.0,
                    y: y - 24.0,
                })
            };
            std::thread::sleep(Duration::from_millis(300));

            let snapshot = snapshot_elements(driver, pid, wid);
            assert!(!snapshot.is_error(), "capture: {}", snapshot.text());
            let structured = snapshot.structured();
            assert_eq!(structured["screenshot_frame_valid"], true, "{structured}");
            let scale = structured["screenshot_scale"]
                .as_f64()
                .expect("screenshot scale");
            let bounds = &structured["window_bounds"];
            let data = snapshot.raw["result"]["content"]
                .as_array()
                .and_then(|parts| parts.iter().find(|part| part["type"] == "image"))
                .and_then(|part| part["data"].as_str())
                .expect("window screenshot image part");
            let png = base64::engine::general_purpose::STANDARD
                .decode(data)
                .expect("decode screenshot");
            let image = image::load_from_memory(&png)
                .expect("load screenshot")
                .to_rgba8();
            let (w, h) = image.dimensions();
            assert_eq!(
                (f64::from(w), f64::from(h)),
                (
                    (bounds["width"].as_f64().unwrap() * scale).round(),
                    (bounds["height"].as_f64().unwrap() * scale).round()
                ),
                "screenshot size must match the window bounds at the reported scale"
            );

            // The bug left a transparent band across the top and down the
            // right side of the image. Sample just inside each edge, away
            // from the rounded corners: every sample must be the window's own
            // opaque pixels.
            let inset = (4.0 * scale) as u32;
            let samples = [
                (w / 2, inset),         // top centre (title bar)
                (w / 4, inset),         // top, left of centre
                (3 * w / 4, inset),     // top, right of centre
                (w - 1 - inset, h / 2), // right edge
                (w - 1 - inset, h / 4), // right edge, upper
                (w / 2, h - 1 - inset), // bottom centre
            ];
            for (sx, sy) in samples {
                let alpha = image.get_pixel(sx, sy).0[3];
                assert_eq!(
                    alpha, 255,
                    "pixel ({sx},{sy}) of a {w}x{h} window screenshot is transparent: \
                     the window does not fill its own capture"
                );
            }
            Observation::delivered(vec![OracleKind::Pixels], Evidence::default())
        },
    );
}

fn frontmost_pid() -> u32 {
    let output = Command::new("osascript")
        .args([
            "-e",
            "tell application \"System Events\" to unix id of first process whose frontmost is true",
        ])
        .output()
        .expect("query frontmost process");
    assert!(
        output.status.success(),
        "frontmost oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .expect("frontmost pid")
}

/// Whether a menu window (WindowServer layer 101) of `pid` is still on screen
/// after up to 1 s, read from `list_windows`.
fn own_menu_window_on_screen(driver: &mut McpDriver, pid: u32) -> bool {
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        let response = driver.call(
            "list_windows",
            serde_json::json!({"pid": pid, "on_screen_only": true}),
        );
        assert!(!response.is_error(), "list_windows: {}", response.raw);
        let open = response.structured()["windows"]
            .as_array()
            .unwrap_or_else(|| panic!("list_windows returned no windows array: {}", response.raw))
            .iter()
            .any(|window| window["layer"].as_i64() == Some(101));
        if !open || Instant::now() >= deadline {
            return open;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[ignore]
fn harness_appkit_drag_path_px_foreground() {
    run_input_pair(
        "drag_path",
        Targeting::Px,
        Delivery::Foreground,
        |pid, wid, driver, _| {
            pointer::stroke(driver, pid, wid, |_, s| element_pixel_frame(s, "sld-value"));
        },
    );
}

#[test]
#[ignore]
fn harness_appkit_region_click_px_foreground() {
    run_input_pair(
        "region_click",
        Targeting::Px,
        Delivery::Foreground,
        |pid, wid, driver, _| {
            pointer::crop_click(
                driver,
                pid,
                wid,
                |_, s| element_pixel_frame(s, "btn-increment"),
                "counter=1",
            );
        },
    );
}
