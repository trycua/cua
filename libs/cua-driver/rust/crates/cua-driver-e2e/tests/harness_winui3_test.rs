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
use cua_driver_testkit::{harness_app, spawn_in_job, Driver, McpDriver};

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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode":"ax"}),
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
            serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode":"ax"}),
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
            serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode":"ax"}),
        );
        assert!(
            post.text().contains("mirror=winui3-typed"),
            "WinUI3 TextBox mirror did not advance. Snapshot excerpt: {}",
            post.text().chars().take(600).collect::<String>()
        );
    });
}

fn wait_cursor_state(driver: &mut McpDriver, expected_glide_ms: u64) {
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
        let glide_ms = structured["motion"]["glide_duration_ms"]
            .as_f64()
            .unwrap_or(-1.0);
        if enabled && (glide_ms - expected_glide_ms as f64).abs() < 0.5 {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "cursor state did not converge (enabled={enabled}, glide_duration_ms={glide_ms}, expected={expected_glide_ms}): {structured}"
        );
        std::thread::sleep(Duration::from_millis(15));
    }
}

fn set_cursor_motion(driver: &mut McpDriver, glide_ms: u64) {
    let resp = driver.call(
        "set_agent_cursor_motion",
        serde_json::json!({
            "glide_duration_ms": glide_ms,
            "idle_hide_ms": 0
        }),
    );
    assert!(
        !resp.is_error(),
        "set_agent_cursor_motion({glide_ms}) failed: {}",
        resp.text()
    );
    wait_cursor_state(driver, glide_ms);
}

#[test]
#[ignore]
fn harness_winui3_type_text_waits_for_single_cursor_glide() {
    const SHORT_GLIDE_MS: u64 = 100;
    const LONG_GLIDE_MS: u64 = 1100;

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
        set_cursor_motion(&mut driver, SHORT_GLIDE_MS);
        // Seed the cursor on-screen once so subsequent fixed-duration glides sleep.
        let seed = driver.call("move_cursor", serde_json::json!({"x": 120.0, "y": 120.0}));
        assert!(!seed.is_error(), "seed move_cursor failed: {}", seed.text());

        let (_, passed) = run_with_background_oracles(
            &mut driver,
            TargetWindow {
                pid,
                native_id: wid,
            },
            |driver| {
                let clear_and_type = |driver: &mut McpDriver, glide_ms: u64, expected: &str| -> i64 {
                    set_cursor_motion(driver, SHORT_GLIDE_MS);
                    let snap = driver.call(
                        "get_window_state",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": wid,
                            "capture_mode": "ax"
                        }),
                    );
                    assert!(!snap.is_error(), "snapshot failed: {}", snap.text());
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

                    set_cursor_motion(driver, glide_ms);
                    let snap = driver.call(
                        "get_window_state",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": wid,
                            "capture_mode": "ax"
                        }),
                    );
                    assert!(!snap.is_error(), "snapshot failed: {}", snap.text());
                    let idx = element_index_by_id(snap.text(), "txt-input")
                        .expect("txt-input not in WinUI3 snapshot");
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
                    let elapsed_ms = started.elapsed().as_millis() as i64;
                    assert!(
                        !resp.is_error(),
                        "WinUI3 type_text(glide={glide_ms}ms) failed: {}",
                        resp.text()
                    );
                    assert_eq!(stable_text(&state_path, "txt-input"), expected);
                    elapsed_ms
                };

                // Warm up WinUI3 UIA ValuePattern before timing paired glides.
                let _ = clear_and_type(driver, SHORT_GLIDE_MS, "warmup");

                let pair_orders = [
                    (SHORT_GLIDE_MS, LONG_GLIDE_MS),
                    (LONG_GLIDE_MS, SHORT_GLIDE_MS),
                    (SHORT_GLIDE_MS, LONG_GLIDE_MS),
                ];
                let mut deltas_ms = Vec::with_capacity(pair_orders.len());
                for (pair_idx, (first_ms, second_ms)) in pair_orders.into_iter().enumerate() {
                    let mut short_elapsed_ms = None;
                    let mut long_elapsed_ms = None;
                    for glide_ms in [first_ms, second_ms] {
                        let expected = format!("glide-{pair_idx}-{glide_ms}");
                        let elapsed_ms = clear_and_type(driver, glide_ms, &expected);
                        if glide_ms == SHORT_GLIDE_MS {
                            short_elapsed_ms = Some(elapsed_ms);
                        } else {
                            long_elapsed_ms = Some(elapsed_ms);
                        }
                    }
                    deltas_ms.push(long_elapsed_ms.unwrap() - short_elapsed_ms.unwrap());
                }
                deltas_ms.sort_unstable();
                let median_delta_ms = deltas_ms[deltas_ms.len() / 2];
                eprintln!(
                    "harness_winui3_type_text_waits_for_single_cursor_glide: deltas_ms={deltas_ms:?} median={median_delta_ms}ms"
                );
                assert!(
                    (500..1500).contains(&median_delta_ms),
                    "expected single fixed-duration glide delta near 1000ms (got median {median_delta_ms}ms from {deltas_ms:?})"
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
            serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode":"ax"}),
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
                "pid": pid as i64, "window_id": wid, "capture_mode": "ax"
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode":"ax"}),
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode":"ax"}),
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode": "ax"}),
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode": "ax"}),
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode": "ax"}),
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode": "ax"}),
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode": "ax"}),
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode": "ax"}),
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode": "ax"}),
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode": "ax"}),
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
                serde_json::json!({"pid": pid as i64, "window_id": wid, "capture_mode": "ax"}),
            );
            assert!(
                post.text().contains("color=orange"),
                "WinUI3 combo didn't switch to orange via ExpandCollapse + SelectionItem.Select."
            );
            println!("✅ harness_winui3_combo_select: color=orange via UIA Expand + Select");
        },
    );
}
