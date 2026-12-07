// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Integration test against the CuaTestHarness.WinUI3 .NET 8 app.
//!
//! Pair-companion to harness_wpf_test.rs but exercises WinUI3 + DComp
//! rendering paths. The two tests share scenario IDs (counter, text_body,
//! exit) so any AutomationId regression that affects both UI frameworks
//! shows up in both suites.
//!
//! WinUI3-specific surfaces under test:
//! - CommandBarFlyout: popup hosted in same HWND, rendered via XAML Islands /
//!   DComp. Tests UIA descent into the flyout subtree.
//! - XAML Popup: Popup primitive (NOT a separate HWND). Regression guard that
//!   the agent doesn't lose track of in-window flyouts.
//!
//! Run via:
//!   ..\tests\runners\windows-sandbox\run-tests-in-sandbox.ps1 harness_winui3
//! or locally:
//!   cargo test --test harness_winui3_test -- --ignored --nocapture

#![cfg(target_os = "windows")]

use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cua_driver_testkit::ax::element_index_by_id;
use cua_driver_testkit::e2e::{
    execute_case, native_background_case, native_foreground_case, native_readonly_case,
    recording_evidence, DriverRoute, Evidence, Observation, OracleKind, Targeting,
};
use cua_driver_testkit::observer::TargetWindow;
use cua_driver_testkit::sentinel::run_with_background_oracles;
use cua_driver_testkit::{harness_app, spawn_in_job, Driver, McpDriver, ToolResponse};

#[path = "support/foreground_text_oracle.rs"]
mod foreground_text_oracle;
use foreground_text_oracle::{ascii_escape, normalize_line_endings, stable_text};

/// Resolve the WinUI3 harness exe — the `HARNESS_WINUI3_EXE` override wins (if it
/// points at an existing file), else the built path under `test-apps/`.
fn harness_winui3_exe() -> PathBuf {
    if let Ok(p) = std::env::var("HARNESS_WINUI3_EXE") {
        let pb = PathBuf::from(p);
        if pb.exists() {
            return pb;
        }
    }
    harness_app("harness-winui3", "CuaTestHarness.WinUI3.exe")
}

/// Launch the WinUI3 harness through the driver's reaper (kill-on-close Job
/// Object) and return its pid. Returns `None` (skip) if the harness isn't built.
fn launch_winui3(driver: &mut McpDriver) -> Option<u32> {
    launch_winui3_with_state_file(driver, None)
}

fn launch_winui3_with_state_file(
    driver: &mut McpDriver,
    state_path: Option<&std::path::Path>,
) -> Option<u32> {
    let exe = harness_winui3_exe();
    if !exe.exists() {
        eprintln!("WinUI3 harness exe not found at {exe:?} — run tests/fixtures/build/windows.ps1");
        return None;
    }
    let mut command = Command::new(&exe);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    if let Some(path) = state_path {
        command.env("CUA_E2E_FIXTURE_STATE_PATH", path);
    }
    let child = spawn_in_job(&mut command).ok()?;
    let pid = child.id();
    driver.reaper().push(child);
    Some(pid)
}

fn wait_for_winui3_ready(driver: &mut McpDriver, pid: u32, window_id: u64) {
    let deadline = Instant::now() + Duration::from_secs(20);
    loop {
        let state = driver.call(
            "get_window_state",
            serde_json::json!({"pid": pid as i64, "window_id": window_id}),
        );
        let last_state = state.text();
        if !state.is_error()
            && last_state.contains("HARNESS_TEXT_MARKER_v1")
            && last_state.contains("id=chk-agreed")
        {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "WinUI3 UIA tree did not become ready: {last_state}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn run_case(
    case: cua_driver_testkit::e2e::CaseSpec,
    test: impl FnOnce(u32, u64, &mut McpDriver) -> Observation,
) {
    let cell_id = case.cell_id.clone();
    let delivery = case.delivery;
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_named(&cell_id)
            .expect("required source-built Windows driver did not start");
        *evidence = recording_evidence(driver.recording_dir());
        let pid = launch_winui3(&mut driver).expect("required WinUI3 harness did not launch");
        let (wid, _) = driver
            .find_window(pid as i64, "CuaTestHarness WinUI3")
            .expect("WinUI3 main window not found");
        wait_for_winui3_ready(&mut driver, pid, wid);
        if delivery != cua_driver_testkit::e2e::Delivery::Background {
            driver.start_behavior_recording();
        }
        test(pid, wid, &mut driver)
    });
}

fn run_background_case(
    action: &str,
    route: DriverRoute,
    test: impl FnOnce(u32, u64, &mut McpDriver),
) {
    run_case(
        native_background_case("winui3", action, Targeting::Ax, route),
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

fn window_bounds(driver: &mut McpDriver, pid: u32, wid: u64) -> (f64, f64, f64, f64) {
    let response = driver.call("list_windows", serde_json::json!({ "pid": pid as i64 }));
    let window = response.structured()["windows"]
        .as_array()
        .and_then(|windows| {
            windows
                .iter()
                .find(|window| window["window_id"].as_u64() == Some(wid))
        })
        .unwrap_or_else(|| {
            panic!(
                "WinUI3 window {wid} is missing from list_windows: {}",
                response.text()
            )
        });
    let bounds = &window["bounds"];
    let field = |name: &str| {
        bounds[name]
            .as_f64()
            .unwrap_or_else(|| panic!("WinUI3 window bounds need {name}: {bounds}"))
    };
    (field("x"), field("y"), field("width"), field("height"))
}

/// The live frame of `target_id` in window-local screenshot pixels, resolved
/// from the UIA snapshot so fixture layout and DPI scaling cannot move a
/// coordinate action onto another control.
fn pixel_frame(
    state: &ToolResponse,
    target_id: &str,
    window: (f64, f64, f64, f64),
) -> (f64, f64, f64, f64) {
    let target_index = element_index_by_id(state.text(), target_id)
        .unwrap_or_else(|| panic!("missing PX target {target_id:?}: {}", state.text()));
    let target = state.structured()["elements"]
        .as_array()
        .expect("PX targeting requires structured elements")
        .iter()
        .find(|element| element["element_index"].as_u64() == Some(target_index))
        .and_then(|element| element["frame"].as_object())
        .unwrap_or_else(|| panic!("element [{target_index}] has no structured frame"))
        .clone();
    let (window_x, window_y, window_w, window_h) = window;
    let target_w = target["w"].as_f64().unwrap_or(0.0);
    let target_h = target["h"].as_f64().unwrap_or(0.0);
    assert!(
        target_w > 0.0 && target_h > 0.0 && window_w > 0.0 && window_h > 0.0,
        "WinUI3 PX target and window need positive geometry: target={target:?}, window={window:?}"
    );
    let screenshot = |axis: &str| {
        state.structured()[axis].as_f64().unwrap_or_else(|| {
            panic!(
                "PX targeting requires {axis}; screenshot_error: {}",
                state.structured()["screenshot_error"]
            )
        })
    };
    let (screenshot_w, screenshot_h) = (
        screenshot("screenshot_width"),
        screenshot("screenshot_height"),
    );
    let scale_x = screenshot_w / window_w;
    let scale_y = screenshot_h / window_h;
    let x = (target["x"].as_f64().unwrap_or(0.0) - window_x) * scale_x;
    let y = (target["y"].as_f64().unwrap_or(0.0) - window_y) * scale_y;
    let (width, height) = (target_w * scale_x, target_h * scale_y);
    assert!(
        x >= 0.0 && x + width <= screenshot_w && y >= 0.0 && y + height <= screenshot_h,
        "WinUI3 PX target frame ({x:.1}, {y:.1}, {width:.1}, {height:.1}) is outside the capture ({screenshot_w:.1}x{screenshot_h:.1})"
    );
    (x, y, width, height)
}

#[test]
#[ignore]
fn harness_winui3_smoke() {
    run_case(
        native_readonly_case(
            "winui3",
            "ax_tree",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        ),
        |pid, wid, driver| {
            println!("WinUI3 harness pid={pid}");
            let snap = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            assert!(
                !snap.is_error(),
                "WinUI3 AX snapshot failed: {}",
                snap.text()
            );
            let text = snap.text();
            for aid in [
                "btn-increment",
                "btn-reset",
                "btn-open-flyout",
                "btn-open-popup",
                "btn-exit",
            ] {
                assert!(
                    text.contains(&format!("id={aid}")),
                    "missing AutomationId {aid} in WinUI3 UIA snapshot"
                );
            }
            assert!(
                text.contains("HARNESS_TEXT_MARKER_v1"),
                "WinUI3 text_body marker not in snapshot"
            );
            assert!(
                text.contains("counter=0"),
                "WinUI3 initial counter label not in snapshot"
            );
            Observation::delivered(vec![OracleKind::AxState], Evidence::default())
        },
    );
}

#[test]
#[ignore]
fn harness_winui3_verify_state() {
    run_case(
        native_readonly_case(
            "winui3",
            "verify_state",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        ),
        |pid, wid, driver| {
            let verified = driver.call(
                "verify_state",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "expect": [
                        {"window": {"exists": true}},
                        {"element": {
                            "selector": {"label_contains": "Increment"},
                            "exists": true,
                            "enabled": true
                        }},
                        {"element": {
                            "selector": {"label_contains": "I agree"},
                            "exists": true,
                            "selected": false
                        }}
                    ],
                    "timeout_ms": 10_000,
                    "stable_samples": 2,
                    "include_screenshot": true
                }),
            );
            assert!(
                !verified.is_error(),
                "WinUI3 verify_state failed: {}",
                verified.text()
            );
            assert_eq!(
                verified.structured()["status"],
                "satisfied",
                "verify_state outcome: {}",
                verified.structured()
            );
            assert_eq!(
                verified.structured()["stable"],
                true,
                "verify_state outcome: {}",
                verified.structured()
            );
            assert!(
                verified.structured()["samples"].as_u64().unwrap_or(0) >= 2,
                "verify_state did not enforce consecutive stable samples: {}",
                verified.structured()
            );
            assert!(
                verified.raw["result"]["content"]
                    .as_array()
                    .is_some_and(|content| content.iter().any(|item| {
                        item["type"] == "image" && item["mimeType"] == "image/png"
                    })),
                "verify_state did not return final visual evidence"
            );
            Observation::delivered(vec![OracleKind::AxState], Evidence::default())
        },
    );
}

#[test]
#[ignore]
fn harness_winui3_type_text() {
    run_background_case("type_text", DriverRoute::UiaValue, |pid, wid, driver| {
        let snap = driver.call(
            "get_window_state",
            serde_json::json!({"pid": pid as i64, "window_id": wid}),
        );
        let idx = element_index_by_id(snap.text(), "txt-input")
            .expect("txt-input not in WinUI3 snapshot");
        let resp = driver.call(
            "type_text",
            serde_json::json!({
                "pid": pid as i64, "window_id": wid, "element_token": snap.element_token(idx),
                "text": "winui3-typed", "delivery_mode": "background"
            }),
        );
        assert!(!resp.is_error(), "WinUI3 type_text failed: {}", resp.text());
        std::thread::sleep(Duration::from_millis(500));
        let post = driver.call(
            "get_window_state",
            serde_json::json!({"pid": pid as i64, "window_id": wid}),
        );
        assert!(
            post.text().contains("mirror=winui3-typed"),
            "WinUI3 TextBox mirror did not advance. Snapshot excerpt: {}",
            post.text().chars().take(600).collect::<String>()
        );
    });
}

fn cursor_position(driver: &mut McpDriver) -> Option<(f64, f64)> {
    let state = driver.call("get_agent_cursor_state", serde_json::json!({}));
    assert!(
        !state.is_error(),
        "get_agent_cursor_state failed: {}",
        state.text()
    );
    let pos = &state.structured()["position"];
    Some((pos["x"].as_f64()?, pos["y"].as_f64()?))
}

fn wait_for_calm_cursor_config(driver: &mut McpDriver) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = driver.call("get_agent_cursor_state", serde_json::json!({}));
        assert!(
            !state.is_error(),
            "get_agent_cursor_state failed: {}",
            state.text()
        );
        let structured = state.structured();
        let enabled = structured["enabled"].as_bool().unwrap_or(false);
        let reduced_motion = structured["theme"]["reduced_motion"].as_str().unwrap_or("");
        let timing = structured["motion"]["timing"].as_str().unwrap_or("");
        let glide_ms = structured["motion"]["glide_duration_ms"]
            .as_f64()
            .unwrap_or(-1.0);
        if enabled && reduced_motion == "off" && timing == "calm" && glide_ms.abs() < 0.5 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "cursor config did not converge (enabled={enabled}, reduced_motion={reduced_motion}, timing={timing}, glide_duration_ms={glide_ms}): {structured}"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn wait_for_cursor_near(
    driver: &mut McpDriver,
    target: (f64, f64),
    timeout: Duration,
) -> (f64, f64) {
    let deadline = Instant::now() + timeout;
    let mut last = None;
    loop {
        if let Some(pos) = cursor_position(driver) {
            last = Some(pos);
            if (pos.0 - target.0).hypot(pos.1 - target.1) <= 4.0 {
                return pos;
            }
        }
        assert!(
            Instant::now() < deadline,
            "cursor did not reach ({:.1}, {:.1}) within {:?} (last={last:?})",
            target.0,
            target.1,
            timeout
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn wait_for_cursor_settled(driver: &mut McpDriver, timeout: Duration) -> (f64, f64) {
    let deadline = Instant::now() + timeout;
    let mut prev: Option<(f64, f64)> = None;
    let mut stable_count = 0u32;
    loop {
        if let Some(pos) = cursor_position(driver) {
            if prev.is_some_and(|p| (pos.0 - p.0).hypot(pos.1 - p.1) <= 1.0) {
                stable_count += 1;
                if stable_count >= 3 {
                    return pos;
                }
            } else {
                stable_count = 0;
            }
            prev = Some(pos);
        }
        assert!(
            Instant::now() < deadline,
            "cursor position did not settle within {timeout:?} (last={prev:?})"
        );
        std::thread::sleep(Duration::from_millis(60));
    }
}

#[test]
#[ignore]
fn harness_winui3_type_text_preserves_isolated_cursor_glide() {
    // `calm` timing enforces a 750 ms glide floor when not compressed by rapid
    // consecutive `MoveTo` commands (`CADENCE_RESET_SECS` = 1.5 s, floor = 60 ms).
    const CADENCE_RESET_WAIT: Duration = Duration::from_millis(1800);
    const TRIALS: usize = 3;

    let mut case =
        native_background_case("winui3", "type_text", Targeting::Ax, DriverRoute::UiaValue);
    case.cell_id.push_str("-single-cursor-glide");
    let cell_id = case.cell_id.clone();

    execute_case(case, |evidence| {
        let state_dir = tempfile::tempdir().expect("create isolated WinUI3 state directory");
        let state_path = state_dir.path().join("fixture-state.json");
        let mut driver = McpDriver::spawn_named_with_overlay(&cell_id)
            .expect("required source-built Windows driver with cursor overlay did not start");
        *evidence = recording_evidence(driver.recording_dir());

        let pid = launch_winui3_with_state_file(&mut driver, Some(&state_path))
            .expect("required WinUI3 harness did not launch");
        let (wid, _) = driver
            .find_window(pid as i64, "CuaTestHarness WinUI3")
            .expect("WinUI3 main window not found");
        wait_for_winui3_ready(&mut driver, pid, wid);

        let enable = driver.call(
            "set_agent_cursor_enabled",
            serde_json::json!({"enabled": true}),
        );
        assert!(
            !enable.is_error(),
            "set_agent_cursor_enabled failed: {}",
            enable.text()
        );
        let theme = driver.call(
            "set_agent_cursor_theme",
            serde_json::json!({
                "theme_id": "cua.default",
                "reduced_motion": "off"
            }),
        );
        assert!(
            !theme.is_error(),
            "set_agent_cursor_theme failed: {}",
            theme.text()
        );
        let motion = driver.call(
            "set_agent_cursor_motion",
            serde_json::json!({
                "timing": "calm",
                "glide_duration_ms": 0,
                "idle_hide_ms": 0
            }),
        );
        assert!(
            !motion.is_error(),
            "set_agent_cursor_motion failed: {}",
            motion.text()
        );
        wait_for_calm_cursor_config(&mut driver);

        let (_, passed) = run_with_background_oracles(
            &mut driver,
            TargetWindow {
                pid,
                native_id: wid,
            },
            |driver| {
                // Warm up UIA ValuePattern and discover the exact element target
                // hotspot once the initial glide lands on `txt-input`.
                let snap = driver.call(
                    "get_window_state",
                    serde_json::json!({"pid": pid as i64, "window_id": wid}),
                );
                assert!(!snap.is_error(), "warmup snapshot failed: {}", snap.text());
                let idx = element_index_by_id(snap.text(), "txt-input")
                    .expect("txt-input not in WinUI3 snapshot");
                let warmup = driver.call(
                    "type_text",
                    serde_json::json!({
                        "pid": pid as i64,
                        "window_id": wid,
                        "element_token": snap.element_token(idx),
                        "text": "warmup",
                        "delivery_mode": "background"
                    }),
                );
                assert!(
                    !warmup.is_error(),
                    "warmup type_text failed: {}",
                    warmup.text()
                );
                let target = wait_for_cursor_settled(driver, Duration::from_secs(4));
                let screen = driver.call("get_screen_size", serde_json::json!({}));
                assert!(!screen.is_error(), "get_screen_size failed: {}", screen.text());
                let screen_w = screen.structured()["width"].as_f64().unwrap_or(1280.0);
                let left_x = target.0 - 320.0;
                let right_x = target.0 + 320.0;
                let start_x = if left_x >= 40.0 {
                    left_x
                } else if right_x <= screen_w - 40.0 {
                    right_x
                } else if target.0 >= screen_w * 0.5 {
                    40.0
                } else {
                    (screen_w - 40.0).max(40.0)
                };
                let start = (start_x, target.1);
                assert!(
                    (start.0 - target.0).abs() >= 120.0,
                    "screen too narrow to stage a visible glide (screen_w={screen_w}, target={target:?}, start={start:?})"
                );

                let mut arrivals_ms = Vec::with_capacity(TRIALS);
                let mut in_flight_spans_ms = Vec::with_capacity(TRIALS);
                let mut in_flight_counts = Vec::with_capacity(TRIALS);
                let mut qualifying_trials = 0usize;

                for trial in 0..TRIALS {
                    let snap = driver.call(
                        "get_window_state",
                        serde_json::json!({"pid": pid as i64, "window_id": wid}),
                    );
                    assert!(!snap.is_error(), "clear snapshot failed: {}", snap.text());
                    let idx = element_index_by_id(snap.text(), "txt-input")
                        .expect("txt-input not in WinUI3 snapshot");
                    let clear = driver.call(
                        "set_value",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": wid,
                            "element_token": snap.element_token(idx),
                            "value": ""
                        }),
                    );
                    assert!(
                        !clear.is_error(),
                        "clear txt-input failed: {}",
                        clear.text()
                    );

                    let move_away = driver.call(
                        "move_cursor",
                        serde_json::json!({"x": start.0, "y": start.1}),
                    );
                    assert!(
                        !move_away.is_error(),
                        "move_cursor to start failed: {}",
                        move_away.text()
                    );
                    wait_for_cursor_near(driver, start, Duration::from_secs(4));
                    std::thread::sleep(CADENCE_RESET_WAIT);

                    let snap = driver.call(
                        "get_window_state",
                        serde_json::json!({"pid": pid as i64, "window_id": wid}),
                    );
                    assert!(!snap.is_error(), "trial snapshot failed: {}", snap.text());
                    let idx = element_index_by_id(snap.text(), "txt-input")
                        .expect("txt-input not in WinUI3 snapshot");
                    let expected = format!("glide-{trial}");

                    let started = Instant::now();
                    let resp = driver.call(
                        "type_text",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": wid,
                            "element_token": snap.element_token(idx),
                            "text": expected,
                            "delivery_mode": "background"
                        }),
                    );
                    assert!(
                        !resp.is_error(),
                        "WinUI3 type_text trial {trial} failed: {}",
                        resp.text()
                    );

                    let deadline = Instant::now() + Duration::from_secs(3);
                    let mut last_pos: Option<(f64, f64)> = None;
                    let mut first_in_flight_ms: Option<i64> = None;
                    let mut last_in_flight_ms: Option<i64> = None;
                    let mut in_flight_samples = 0usize;
                    let arrival_ms = loop {
                        if let Some(pos) = cursor_position(driver) {
                            last_pos = Some(pos);
                            let elapsed_ms = started.elapsed().as_millis() as i64;
                            let dist_from_start = (pos.0 - start.0).hypot(pos.1 - start.1);
                            let dist_from_target = (pos.0 - target.0).hypot(pos.1 - target.1);
                            if dist_from_start > 20.0 && dist_from_target > 20.0 {
                                first_in_flight_ms.get_or_insert(elapsed_ms);
                                last_in_flight_ms = Some(elapsed_ms);
                                in_flight_samples += 1;
                            }
                            if dist_from_target <= 4.0 {
                                break elapsed_ms;
                            }
                        }
                        assert!(
                            Instant::now() < deadline,
                            "cursor did not reach target {target:?} within 3s (last={last_pos:?}, dist={:?})",
                            last_pos.map(|p| (p.0 - target.0).hypot(p.1 - target.1))
                        );
                        std::thread::sleep(Duration::from_millis(15));
                    };
                    assert_eq!(stable_text(&state_path, "txt-input"), expected);
                    let in_flight_span_ms = match (first_in_flight_ms, last_in_flight_ms) {
                        (Some(first), Some(last)) => last - first,
                        _ => 0,
                    };
                    if (450..=2500).contains(&arrival_ms)
                        && in_flight_span_ms >= 250
                        && in_flight_samples >= 5
                    {
                        qualifying_trials += 1;
                    }
                    arrivals_ms.push(arrival_ms);
                    in_flight_spans_ms.push(in_flight_span_ms);
                    in_flight_counts.push(in_flight_samples);
                }

                eprintln!(
                    "harness_winui3_type_text_preserves_isolated_cursor_glide: qualifying={qualifying_trials}/{TRIALS} arrivals_ms={arrivals_ms:?} in_flight_spans_ms={in_flight_spans_ms:?} in_flight_counts={in_flight_counts:?}"
                );
                assert!(
                    qualifying_trials >= 2,
                    "expected at least 2/{TRIALS} trials with smooth uncompressed calm glide (arrival 450..=2500ms, in_flight_span>=250ms, in_flight_samples>=5; got qualifying={qualifying_trials}, arrivals_ms={arrivals_ms:?}, in_flight_spans_ms={in_flight_spans_ms:?}, in_flight_counts={in_flight_counts:?})"
                );
            },
        )
        .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
        Observation::delivered_with_fixture_state(passed)
    });
}

#[test]
#[ignore]
fn harness_winui3_type_text_foreground_single_line_application_state() {
    const TEXT: &str = "FOREGROUND-SINGLE-19 \u{4e2d}\u{6587} 12345 \u{1f642}";

    let mut case = native_foreground_case(
        "winui3",
        "type_text",
        Targeting::Ax,
        DriverRoute::WindowsSendInput,
    );
    case.cell_id.push_str("-single-line-state");
    let cell_id = case.cell_id.clone();

    execute_case(case, |evidence| {
        let state_dir = tempfile::tempdir().expect("create isolated WinUI3 state directory");
        let state_path = state_dir.path().join("fixture-state.json");
        let mut driver = McpDriver::spawn_named(&cell_id)
            .expect("required source-built Windows driver did not start");
        *evidence = recording_evidence(driver.recording_dir());

        let pid = launch_winui3_with_state_file(&mut driver, Some(&state_path))
            .expect("required WinUI3 harness did not launch");
        let (wid, _) = driver
            .find_window(pid as i64, "CuaTestHarness WinUI3")
            .expect("WinUI3 main window not found");
        wait_for_winui3_ready(&mut driver, pid, wid);
        assert_eq!(stable_text(&state_path, "txt-input"), "");

        let snap = driver.call(
            "get_window_state",
            serde_json::json!({"pid": pid as i64, "window_id": wid}),
        );
        let idx = element_index_by_id(snap.text(), "txt-input")
            .expect("txt-input not in WinUI3 snapshot");
        driver.start_behavior_recording();
        let response = driver.call(
            "type_text",
            serde_json::json!({
                "pid": pid as i64,
                "window_id": wid,
                "element_token": snap.element_token(idx),
                "text": TEXT,
                "delivery_mode": "foreground"
            }),
        );
        assert!(
            !response.is_error(),
            "foreground type_text failed: {}",
            response.text()
        );
        assert_eq!(response.structured()["route"], "global_input");
        assert_eq!(stable_text(&state_path, "txt-input"), TEXT);
        assert_eq!(stable_text(&state_path, "txt-multiline-input"), "");

        drop(driver);
        Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
    });
}

#[test]
#[ignore]
fn harness_winui3_type_text_multiline_application_state() {
    const TEXT: &str = concat!(
        "\n",
        "CUA-MULTILINE-START\n",
        "ASCII-LF-A-31\nASCII-LF-B-47\n",
        "ASCII-CRLF-A-52\r\nASCII-CRLF-B-68\n",
        "ASCII-CR-A-13\rASCII-CR-B-24\n",
        "\u{8f66}\u{6b21} G7391\r\n",
        "\u{4e2d}\u{6587} 12345\n",
        "EMPTY-A-17\n\n\nEMPTY-B-29\n",
        "EMOJI-A \u{1f642} 123\r\n",
        "EMOJI-B \u{1f680} 456\n",
        "CUA-MULTILINE-END\n"
    );

    let mut case = native_foreground_case(
        "winui3",
        "type_text",
        Targeting::Ax,
        DriverRoute::WindowsSendInput,
    );
    case.cell_id.push_str("-multiline");
    let cell_id = case.cell_id.clone();

    execute_case(case, |evidence| {
        let state_dir = tempfile::tempdir().expect("create isolated WinUI3 state directory");
        let state_path = state_dir.path().join("fixture-state.json");
        let mut driver = McpDriver::spawn_named(&cell_id)
            .expect("required source-built Windows driver did not start");
        *evidence = recording_evidence(driver.recording_dir());

        let pid = launch_winui3_with_state_file(&mut driver, Some(&state_path))
            .expect("required WinUI3 harness did not launch");
        let (wid, _) = driver
            .find_window(pid as i64, "CuaTestHarness WinUI3")
            .expect("WinUI3 main window not found");
        wait_for_winui3_ready(&mut driver, pid, wid);
        assert_eq!(
            stable_text(&state_path, "txt-multiline-input"),
            "",
            "multiline fixture must start blank"
        );

        let snap = driver.call(
            "get_window_state",
            serde_json::json!({
                "pid": pid as i64, "window_id": wid
            }),
        );
        let idx = element_index_by_id(snap.text(), "txt-multiline-input")
            .expect("txt-multiline-input not in WinUI3 snapshot");
        driver.start_behavior_recording();
        let response = driver.call(
            "type_text",
            serde_json::json!({
                "pid": pid as i64,
                "window_id": wid,
                "element_token": snap.element_token(idx),
                "text": TEXT,
                "delivery_mode": "foreground"
            }),
        );
        assert!(
            !response.is_error(),
            "WinUI3 foreground multiline type_text failed: {}",
            response.text()
        );
        assert_eq!(
            response.structured()["route"],
            "global_input",
            "foreground multiline input must use SendInput: {}",
            response.structured()
        );

        let actual = stable_text(&state_path, "txt-multiline-input");
        assert_eq!(
            normalize_line_endings(&actual),
            normalize_line_endings(TEXT),
            "WinUI3 app-owned multiline state differs; actual={} expected={}",
            ascii_escape(&actual),
            ascii_escape(TEXT)
        );
        assert_eq!(
            stable_text(&state_path, "txt-input"),
            "",
            "foreground multiline input leaked to the single-line sibling"
        );

        drop(driver);
        Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
    });
}

#[test]
#[ignore]
fn harness_winui3_xaml_popup_open() {
    run_background_case(
        "xaml_popup_open",
        DriverRoute::UiaExpandCollapse,
        |pid, wid, driver| {
            let snap = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            let idx = element_index_by_id(snap.text(), "btn-open-popup").expect("btn-open-popup");
            let response = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64, "window_id": wid, "element_token": snap.element_token(idx),
                    "delivery_mode": "background"
                }),
            );
            assert!(
                !response.is_error(),
                "open popup failed: {}",
                response.text()
            );
            std::thread::sleep(Duration::from_millis(500));
            let post = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            assert!(
                post.text().contains("XAML_POPUP_MARKER_v1"),
                "XAML popup body did not appear in tree after click. Excerpt: {}",
                post.text().chars().take(600).collect::<String>()
            );
        },
    );
}

/// Regression guard for the click → TogglePattern dispatch fix.
/// cua-driver `click` now tries Invoke → Toggle → SelectionItem →
/// ExpandCollapse before falling through to PostMessage, so WinUI3
/// CheckBox toggles correctly via UIA without needing delivery_mode:foreground.
#[test]
#[ignore]
fn harness_winui3_checkbox_toggle() {
    run_background_case(
        "checkbox_toggle",
        DriverRoute::UiaToggle,
        |pid, wid, driver| {
            let snap = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            let idx = element_index_by_id(snap.text(), "chk-agreed").expect("chk-agreed");
            let response = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64, "window_id": wid, "element_token": snap.element_token(idx),
                    "delivery_mode": "background"
                }),
            );
            assert!(
                !response.is_error(),
                "checkbox toggle failed: {}",
                response.text()
            );
            std::thread::sleep(Duration::from_millis(400));
            let post = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            assert!(
                post.text().contains("agreed=True"),
                "WinUI3 CheckBox didn't toggle: TogglePattern dispatch may have regressed."
            );
            println!("✅ harness_winui3_checkbox_toggle: agreed=True via UIA Toggle");
        },
    );
}

/// Regression guard for SelectionItem.Select dispatch on RadioButton.
#[test]
#[ignore]
fn harness_winui3_radio_select() {
    run_background_case(
        "radio_select",
        DriverRoute::UiaSelection,
        |pid, wid, driver| {
            let snap = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            let idx = element_index_by_id(snap.text(), "rdo-high").expect("rdo-high");
            let response = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64, "window_id": wid, "element_token": snap.element_token(idx),
                    "delivery_mode": "background"
                }),
            );
            assert!(
                !response.is_error(),
                "radio select failed: {}",
                response.text()
            );
            std::thread::sleep(Duration::from_millis(400));
            let post = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            assert!(
                post.text().contains("prio=High"),
                "WinUI3 radio didn't select High via SelectionItem.Select."
            );
            println!("✅ harness_winui3_radio_select: prio=High via UIA SelectionItem");
        },
    );
}

/// Documents cua-driver gap: WinUI3 Slider implements
/// `RangeValuePattern`, not `ValuePattern`. cua-driver's `set_value` tool
/// queries `ValuePatternId` specifically (tools/set_value.rs), so it silently
/// fails on RangeValuePattern-only elements. Real fix: cua-driver should
/// try RangeValuePattern.SetValue (coercing the string to a double) when
/// ValuePattern isn't found.
/// Regression guard for Slider element enumeration + RangeValuePattern
/// set_value. cua-driver's UIA cache now pre-fetches RangeValuePattern,
/// and `detect_cached_actions` reports `set_value` when present — so
/// Slider parents get an `[N]` flat-tree index. The `set_value` tool
/// already falls back to RangeValuePattern, so writing the value works
/// end-to-end against a WinUI3 Slider.
#[test]
#[ignore]
fn harness_winui3_slider_set_value() {
    run_background_case(
        "slider_set_value",
        DriverRoute::UiaRangeValue,
        |pid, wid, driver| {
            let snap = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            let idx = element_index_by_id(snap.text(), "sld-value")
            .expect("sld-value should now be in the UIA flat tree after RangeValuePattern detection fix");
            let resp = driver.call(
                "set_value",
                serde_json::json!({
                    "pid": pid as i64, "window_id": wid, "element_token": snap.element_token(idx),
                    "value": "42"
                }),
            );
            println!("set_value sld-value=42: {}", resp.text());
            assert!(!resp.is_error(), "slider set_value failed: {}", resp.text());
            std::thread::sleep(Duration::from_millis(400));
            let post = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            let text = post.text();
            let advanced = text
                .lines()
                .any(|l| l.contains("slider_value=") && !l.contains("slider_value=0\""));
            assert!(
                advanced,
                "WinUI3 Slider didn't move via RangeValuePattern.SetValue. Lines: {}",
                text.lines()
                    .filter(|l| l.contains("slider_value"))
                    .collect::<Vec<_>>()
                    .join(" / ")
            );
            println!("✅ harness_winui3_slider_set_value: value moved via UIA RangeValuePattern.SetValue");
        },
    );
}

/// Regression guard for ExpandCollapse.Expand + SelectionItem.Select on
/// WinUI3 ComboBox.
#[test]
#[ignore]
fn harness_winui3_combo_select() {
    run_background_case(
        "combo_select",
        DriverRoute::Composite,
        |pid, wid, driver| {
            let snap = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            let combo_idx = element_index_by_id(snap.text(), "cbo-color").expect("cbo-color");
            // Expand the dropdown via ExpandCollapse.
            let expand = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64, "window_id": wid, "element_token": snap.element_token(combo_idx),
                    "delivery_mode": "background"
                }),
            );
            assert!(!expand.is_error(), "combo expand failed: {}", expand.text());
            std::thread::sleep(Duration::from_millis(400));
            // Re-snapshot — items materialize after expand.
            let snap2 = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            let item_idx = element_index_by_id(snap2.text(), "cbo-item-orange")
                .expect("cbo-item-orange after expand");
            // Select the item via SelectionItem.Select.
            let select = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64, "window_id": wid, "element_token": snap2.element_token(item_idx),
                    "delivery_mode": "background"
                }),
            );
            assert!(!select.is_error(), "combo select failed: {}", select.text());
            std::thread::sleep(Duration::from_millis(400));
            let post = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "window_id": wid}),
            );
            assert!(
                post.text().contains("color=orange"),
                "WinUI3 combo didn't switch to orange via ExpandCollapse + SelectionItem.Select."
            );
            println!("✅ harness_winui3_combo_select: color=orange via UIA Expand + Select");
        },
    );
}

/// Owner test for SendInput drag delivery into WinUI 3 content. The drag must
/// reach the XAML pointer stack as a press, intermediate moves, and a
/// release, so a selectable TextBlock ends with a non-empty selection read
/// from the app's own state. A drag whose moves are positioned with
/// SetCursorPos arrives as a press and release with no motion, and selects
/// nothing. Background delivery is refused before any input with the drag's
/// own event kind.
#[test]
#[ignore]
fn harness_winui3_text_drag_select() {
    const TEXT: &str =
        "SELECTABLE_TEXT_MARKER_v1 alpha bravo charlie delta echo foxtrot golf hotel";

    let case = native_foreground_case(
        "winui3",
        "drag_select",
        Targeting::Px,
        DriverRoute::WindowsSendInput,
    );
    let cell_id = case.cell_id.clone();

    execute_case(case, |evidence| {
        let state_dir = tempfile::tempdir().expect("create isolated WinUI3 state directory");
        let state_path = state_dir.path().join("fixture-state.json");
        let mut driver = McpDriver::spawn_named(&cell_id)
            .expect("required source-built Windows driver did not start");
        *evidence = recording_evidence(driver.recording_dir());

        let pid = launch_winui3_with_state_file(&mut driver, Some(&state_path))
            .expect("required WinUI3 harness did not launch");
        let (wid, _) = driver
            .find_window(pid as i64, "CuaTestHarness WinUI3")
            .expect("WinUI3 main window not found");
        wait_for_winui3_ready(&mut driver, pid, wid);
        assert_eq!(stable_text(&state_path, "txt-selectable-selection"), "");

        // The default capture carries the screenshot the pixel coordinates
        // are measured in; an `ax` read of a WinUI3 window has none.
        let snap = driver.call(
            "get_window_state",
            serde_json::json!({"pid": pid as i64, "window_id": wid}),
        );
        let bounds = window_bounds(&mut driver, pid, wid);
        let (x, y, width, height) = pixel_frame(&snap, "txt-selectable", bounds);
        let drag = |delivery: &str| {
            serde_json::json!({
                "pid": pid as i64,
                "window_id": wid,
                "from_x": x + width * 0.02,
                "from_y": y + height / 2.0,
                "to_x": x + width * 0.98,
                "to_y": y + height / 2.0,
                "duration_ms": 500,
                "steps": 20,
                "delivery_mode": delivery
            })
        };

        let refused = driver.call("drag", drag("background"));
        assert_eq!(
            refused.structured()["code"],
            "background_unavailable",
            "WinUI3 background drag was not refused: {}",
            refused.text()
        );
        assert_eq!(
            refused.structured()["event_kind"],
            "mouse_move",
            "WinUI3 background drag refusal names the wrong event kind: {}",
            refused.structured()
        );
        assert_eq!(
            stable_text(&state_path, "txt-selectable-selection"),
            "",
            "refused background drag changed the selection"
        );

        driver.start_behavior_recording();
        let response = driver.call("drag", drag("foreground"));
        assert!(
            !response.is_error(),
            "WinUI3 foreground drag failed: {}",
            response.text()
        );

        let selected = stable_text(&state_path, "txt-selectable-selection");
        assert!(
            !selected.is_empty()
                && TEXT.contains(selected.as_str())
                && selected.contains("MARKER_v1")
                && selected.contains("golf"),
            "WinUI3 TextBlock drag selected {:?}; expected most of {TEXT:?}",
            ascii_escape(&selected)
        );

        drop(driver);
        Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
    });
}
