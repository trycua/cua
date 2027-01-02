// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Harness integration test for the **desktop-scope** modality (#1968 / #2019).
//!
//! Desktop-scope is cua-driver's *foreground*, vision-only, **screen-absolute**
//! loop (the "Computer-Use 1.0" mode), the complement to the default per-window
//! background model that `harness_bg_modality_test` / `e2e_windows_bg_input_test`
//! cover. This test exercises the Windows Phase-1 actuator end-to-end against a
//! real harness app:
//!
//!   1. `get_desktop_state` returns a
//!      full-display capture with true `screen_width/height` (no downscale).
//!   2. A **window-less** screen-absolute `click` / `scroll` (no pid/window_id)
//!      lands via `WindowFromPoint` while in desktop scope.
//!
//! A separate session observes the WPF fixture.
//!
//! All tests are `#[ignore]` (need a real desktop session). Run explicitly:
//!   cargo test -p cua-driver-e2e --test desktop_scope_windows_test -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "windows")]

#[path = "support/desktop.rs"]
mod desktop;
use desktop::{launch, marker_value, snapshot, start_session};
const TITLE: &str = "CuaTestHarness";

use std::time::{Duration, Instant};

use cua_driver_testkit::ax;
use cua_driver_testkit::e2e::{
    execute_case, recording_evidence, CaseSpec, Delivery, DriverRoute, Evidence, Observation,
    OracleKind, Scope, Targeting,
};
use cua_driver_testkit::{harness_app, DaemonDriver, Driver};

/// WPF harness app (built by `tests/fixtures/build/windows.ps1`). Path mirrors
/// `shared/scenarios.json`'s `wpf.exe_relative_path`.
fn harness_exe() -> std::path::PathBuf {
    harness_app("harness-wpf", "CuaTestHarness.Wpf.exe")
}

fn element_center(state: &cua_driver_testkit::ToolResponse, id: &str) -> (i64, i64) {
    let index = ax::element_index_by_id(state.tree_text(), id)
        .unwrap_or_else(|| panic!("missing WPF element {id:?}: {}", state.tree_text()));
    let frame = &state.element(index)["frame"];
    (
        (frame["x"].as_f64().expect("frame x") + frame["w"].as_f64().expect("frame w") / 2.0)
            as i64,
        (frame["y"].as_f64().expect("frame y") + frame["h"].as_f64().expect("frame h") / 2.0)
            as i64,
    )
}

fn run_desktop_fixture_case(
    action: &str,
    route: DriverRoute,
    test: impl FnOnce(u32, u64, &str, &str, &mut DaemonDriver),
) {
    let cell_id = format!("windows-wpf-desktop-{action}-px-foreground").replace('_', "-");
    let case = CaseSpec::delivered(
        cell_id.clone(),
        "wpf",
        "wpf",
        action,
        Targeting::Px,
        Delivery::Foreground,
        Scope::Desktop,
        route,
        vec![OracleKind::FixtureState],
    );
    execute_case(case, |evidence| {
        let mut driver = DaemonDriver::spawn_named(&cell_id)
            .expect("required source-built driver did not start");
        *evidence = recording_evidence(driver.recording_dir());
        let window_session = format!("{cell_id}-window");
        let desktop_session = format!("{cell_id}-desktop");
        start_session(&mut driver, &window_session);
        start_session(&mut driver, &desktop_session);
        let (pid, wid) = launch(&mut driver);
        let posture = driver.call(
            "bring_to_front",
            serde_json::json!({"session": window_session, "pid": pid as i64, "window_id": wid}),
        );
        assert!(
            !posture.is_error(),
            "could not foreground WPF fixture: {}",
            posture.text()
        );
        std::thread::sleep(Duration::from_millis(300));
        driver.start_behavior_recording();
        test(pid, wid, &window_session, &desktop_session, &mut driver);
        Observation::delivered_with_fixture_state(Vec::new())
    });
}

// ── tests ─────────────────────────────────────────────────────────────────────

/// `get_desktop_state` in desktop scope returns a full-display capture with
/// real screen dimensions (the Session-0 `handle is invalid` case is only the
/// service-session wall; this needs a real interactive desktop).
#[test]
#[ignore]
fn desktop_scope_capture_returns_screen_dims() {
    let case = CaseSpec::delivered(
        "windows-desktop-state-px-not-applicable",
        "desktop",
        "win32",
        "get_desktop_state",
        Targeting::Px,
        Delivery::NotApplicable,
        Scope::Desktop,
        DriverRoute::WindowState,
        vec![OracleKind::Pixels],
    );
    execute_case(case, |evidence| {
        let mut driver = DaemonDriver::spawn_named("windows-desktop-state-px-not-applicable")
            .expect("required source-built driver did not start");
        *evidence = recording_evidence(driver.recording_dir());
        let session = "windows-desktop-state-px-not-applicable-desktop";
        start_session(&mut driver, session);
        driver.start_behavior_recording();
        let response = driver.call("get_desktop_state", serde_json::json!({"session": session}));
        assert!(
            !response.is_error(),
            "get_desktop_state errored: {}",
            response.text()
        );
        let width = response.structured()["screen_width"].as_u64().unwrap_or(0);
        let height = response.structured()["screen_height"].as_u64().unwrap_or(0);
        assert!(
            width > 0 && height > 0,
            "get_desktop_state returned no screen size"
        );
        Observation::delivered(vec![OracleKind::Pixels], Evidence::default())
    });
}

/// In desktop scope, a window-less screen-absolute click + scroll succeed and
/// resolve a real window via WindowFromPoint (no pid/window_id supplied).
#[test]
#[ignore]
fn desktop_scope_windowless_click_lands_on_control() {
    run_desktop_fixture_case(
        "left_click",
        DriverRoute::WindowsSendInput,
        |pid, wid, window_session, desktop_session, driver| {
            let pre = snapshot(driver, window_session, pid, wid);
            let (x, y) = element_center(&pre, "border-click-target");
            let response = driver.call(
                "click",
                serde_json::json!({
                    "session": desktop_session, "scope": "desktop", "x": x, "y": y
                }),
            );
            assert!(
                !response.is_error(),
                "desktop click failed: {}",
                response.text()
            );
            std::thread::sleep(Duration::from_millis(400));
            let after = snapshot(driver, window_session, pid, wid);
            assert!(
                after.tree_text().contains("last_action=left_click"),
                "desktop click did not update the WPF click oracle: {}",
                after.tree_text()
            );
            desktop::click_crop(driver, window_session, desktop_session, pid, wid);
        },
    );
}

#[test]
#[ignore]
fn desktop_scope_windowless_scroll_lands_on_control() {
    run_desktop_fixture_case(
        "scroll",
        DriverRoute::WindowsSendInput,
        |pid, wid, window_session, desktop_session, driver| {
            let pre = snapshot(driver, window_session, pid, wid);
            // The fixture's outer ScrollViewer is visible while the nested
            // scroll-tall region begins below a 768px CI desktop. Wheel over a
            // visible child and verify the outer viewport moved by observing a
            // lower AX element's fresh screen coordinate.
            let (x, y) = element_center(&pre, "border-click-target");
            let (_, before_y) = element_center(&pre, "btn-increment");
            let response = driver.call(
                "scroll",
                serde_json::json!({
                    "session": desktop_session, "scope": "desktop", "x": x, "y": y,
                    "direction": "down", "amount": 5
                }),
            );
            assert!(
                !response.is_error(),
                "desktop scroll failed: {}",
                response.text()
            );
            std::thread::sleep(Duration::from_millis(500));
            let after = snapshot(driver, window_session, pid, wid);
            let (_, after_y) = element_center(&after, "btn-increment");
            assert!(
                after_y < before_y,
                "desktop scroll did not move the WPF outer viewport: before_y={before_y}, after_y={after_y}"
            );
        },
    );
}

#[test]
#[ignore]
fn desktop_scope_hotkey_releases_modifiers() {
    run_desktop_fixture_case(
        "hotkey",
        DriverRoute::WindowsSendInput,
        |pid, wid, window_session, desktop_session, driver| {
            let hotkey = driver.call(
                "press_key",
                serde_json::json!({
                    "session": desktop_session, "scope": "desktop",
                    "key": "h", "modifiers": ["ctrl", "shift"]
                }),
            );
            assert!(
                !hotkey.is_error(),
                "desktop hotkey failed: {}",
                hotkey.text()
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let state = snapshot(driver, window_session, pid, wid);
                if marker_value(&state, "accel_fired=").unwrap_or(0) >= 1 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "WPF did not observe ctrl+shift+h: {}",
                    hotkey.text()
                );
                std::thread::sleep(Duration::from_millis(100));
            }

            // WPF's F5 input binding has no modifiers. It increments the same
            // counter only when Ctrl/Shift were released after the chord.
            let plain_key = driver.call(
                "press_key",
                serde_json::json!({
                    "session": desktop_session, "scope": "desktop", "key": "f5"
                }),
            );
            assert!(
                !plain_key.is_error(),
                "post-hotkey plain F5 failed: {}",
                plain_key.text()
            );
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let state = snapshot(driver, window_session, pid, wid);
                if marker_value(&state, "accel_fired=").unwrap_or(0) >= 2 {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "plain F5 did not match after hotkey; modifier state may still be latched"
                );
                std::thread::sleep(Duration::from_millis(100));
            }
        },
    );
}
