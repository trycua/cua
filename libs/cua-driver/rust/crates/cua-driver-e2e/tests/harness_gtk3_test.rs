// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Evidence-bearing native GTK3 harness catalog for Linux.
//!
//! GTK exposes accessibility through ATK -> AT-SPI. The Linux snapshot has no
//! AutomationId/AXIdentifier field, so actionable controls publish their
//! scenario id as their accessible name and this test addresses them by name.
//!
//! Requires a Linux desktop, AT-SPI, GTK3, PyGObject, and the fixture built by
//! `tests/fixtures/build/linux.sh`. The canonical lane runs this target with:
//!   cargo test -p cua-driver-e2e --test harness_gtk3_test -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "linux")]

use serde_json::json;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use cua_driver_testkit::e2e::{
    execute_case, native_background_case, native_foreground_case, native_readonly_case,
    recording_evidence, wayland_input_route, CaseSpec, Delivery, DisplayServer, DriverRoute,
    Evidence, Observation, OracleKind, RefusalCode, Targeting,
};
use cua_driver_testkit::observer::TargetWindow;
use cua_driver_testkit::sentinel::run_with_background_oracles;
use cua_driver_testkit::{ax, harness_app, spawn_in_job, Driver, McpDriver, ToolResponse};

#[path = "support/pixels.rs"]
mod pixels;
use pointer::snapshot;
#[path = "support/pointer.rs"]
mod pointer;

#[path = "harness_gtk3_test/x11_background.rs"]
mod x11_background;

fn harness_exe() -> std::path::PathBuf {
    if let Ok(path) = std::env::var("HARNESS_GTK3_EXE") {
        let path = std::path::PathBuf::from(path);
        if path.exists() {
            return path;
        }
    }
    harness_app("harness-gtk3", "CuaTestHarness.Gtk3")
}

fn launch(driver: &mut McpDriver) -> (u32, u64) {
    launch_with_env(driver, &[])
}

fn launch_with_env(driver: &mut McpDriver, env: &[(&str, &str)]) -> (u32, u64) {
    let exe = harness_exe();
    assert!(exe.exists(), "required GTK3 harness is missing: {exe:?}");
    let mut command = Command::new(&exe);
    command.stdout(Stdio::inherit()).stderr(Stdio::inherit());
    command.envs(env.iter().copied());
    driver
        .reaper()
        .spawn(&mut command)
        .unwrap_or_else(|error| panic!("launch GTK3 harness {exe:?}: {error}"));

    wait_for_harness(driver, None)
}

fn wait_for_harness(driver: &mut McpDriver, expected_pid: Option<u32>) -> (u32, u64) {
    let deadline = Instant::now() + Duration::from_secs(12);
    while Instant::now() < deadline {
        let response = driver.call("list_windows", serde_json::json!({}));
        if let Some(windows) = response.structured()["windows"].as_array() {
            for window in windows {
                if window["title"]
                    .as_str()
                    .unwrap_or("")
                    .contains("CuaTestHarness GTK3")
                {
                    let pid = window["pid"].as_u64().unwrap_or(0) as u32;
                    let window_id = window["window_id"].as_u64().unwrap_or(0);
                    if pid != 0 && window_id != 0 && expected_pid.is_none_or(|p| p == pid) {
                        if expected_pid.is_none() {
                            driver.reaper().track_pid(pid);
                        }
                        std::thread::sleep(Duration::from_millis(500));
                        return (pid, window_id);
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(400));
    }
    panic!("required GTK3 harness window never appeared");
}

fn element_index(state: &ToolResponse, name: &str) -> u64 {
    ax::element_index_containing(state.tree_text(), name).unwrap_or_else(|| {
        panic!(
            "{name:?} not found in GTK3 AT-SPI tree:\n{}",
            state.tree_text()
        )
    })
}

fn element_token(state: &ToolResponse, name: &str) -> String {
    state.element_token(element_index(state, name)).to_owned()
}

fn element_rect(
    driver: &mut McpDriver,
    pid: u32,
    wid: u64,
    state: &ToolResponse,
    name: &str,
) -> pixels::Rect {
    pixels::project(
        state,
        element_index(state, name),
        pixels::window_bounds(driver, pid, wid),
    )
}

fn wait_for_state(driver: &mut McpDriver, pid: u32, window_id: u64, expected: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut last = String::new();
    while Instant::now() < deadline {
        last = snapshot(driver, pid, window_id).tree_text().to_owned();
        if last.contains(expected) {
            return last;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let relevant = last
        .lines()
        .filter(|line| line.contains('=') || line.contains("MARKER"))
        .collect::<Vec<_>>()
        .join(" / ");
    panic!("fixture state never contained {expected:?}; final state: {relevant}");
}

fn state_number(text: &str, key: &str) -> Option<u64> {
    let start = text.find(key)? + key.len();
    let digits = text[start..]
        .chars()
        .take_while(char::is_ascii_digit)
        .collect::<String>();
    digits.parse().ok()
}

fn wait_for_positive_state(driver: &mut McpDriver, pid: u32, window_id: u64, key: &str) -> String {
    let deadline = Instant::now() + Duration::from_secs(4);
    let mut last = String::new();
    while Instant::now() < deadline {
        last = snapshot(driver, pid, window_id).tree_text().to_owned();
        if state_number(&last, key).is_some_and(|value| value > 0) {
            return last;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("fixture state {key:?} never became positive; final tree:\n{last}");
}

fn assert_popover_marker(driver: &mut McpDriver, pid: u32, main_window_id: u64) {
    let deadline = Instant::now() + Duration::from_secs(4);
    while Instant::now() < deadline {
        if snapshot(driver, pid, main_window_id)
            .tree_text()
            .contains("POPOVER_MARKER_v1")
        {
            return;
        }
        let windows = driver.call("list_windows", serde_json::json!({}));
        if let Some(windows) = windows.structured()["windows"].as_array() {
            for window in windows {
                let window_id = window["window_id"].as_u64().unwrap_or(0);
                if window["pid"].as_u64() == Some(pid as u64)
                    && window_id != 0
                    && window_id != main_window_id
                    && snapshot(driver, pid, window_id)
                        .tree_text()
                        .contains("POPOVER_MARKER_v1")
                {
                    return;
                }
            }
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    panic!("GTK3 popover opened but POPOVER_MARKER_v1 was not exposed");
}

fn run_case(case: CaseSpec, test: impl FnOnce(u32, u64, &mut McpDriver) -> Observation) {
    let cell_id = case.cell_id.clone();
    let delivery = case.delivery;
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_named(&cell_id).expect("start source-built Linux driver");
        *evidence = recording_evidence(driver.recording_dir());
        let (pid, window_id) = launch(&mut driver);
        if delivery != Delivery::Background {
            driver.start_behavior_recording();
        }
        test(pid, window_id, &mut driver)
    });
}

#[test]
#[ignore]
fn harness_gtk3_rejects_exited_target_and_recovers_with_fresh_app() {
    let case: CaseSpec = native_readonly_case(
        "gtk3",
        "stale_target_recovery",
        Targeting::Ax,
        DriverRoute::AxRead,
        vec![OracleKind::AxState],
    );
    let cell_id = case.cell_id.clone();
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_named(&cell_id).expect("start source-built Linux driver");
        *evidence = recording_evidence(driver.recording_dir());
        // Standard mode only allows kill_app on a process this runtime
        // launched. A child of the test runner has no such provenance.
        let launched = driver.call("launch_app", serde_json::json!({ "name": harness_exe() }));
        assert!(
            !launched.is_error(),
            "launch_app failed: {}",
            launched.text()
        );
        let pid = launched.structured()["pid"]
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|pid| *pid > 1)
            .expect("GTK3 launcher PID");
        driver.reaper().track_pid(pid);
        let (stale_pid, stale_window_id) = wait_for_harness(&mut driver, Some(pid));
        assert!(
            !snapshot(&mut driver, stale_pid, stale_window_id).is_error(),
            "initial GTK3 snapshot failed"
        );

        let killed = driver.call("kill_app", serde_json::json!({ "pid": stale_pid as i64 }));
        assert!(!killed.is_error(), "kill_app failed: {}", killed.text());
        // kill_app reports success only after the same process exited, not
        // when the signal was merely accepted (#2661).
        assert_eq!(
            killed.structured()["terminated"],
            true,
            "kill_app did not confirm termination: {}",
            killed.text()
        );
        assert_eq!(killed.structured()["effect"], "confirmed");

        let exit_deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < exit_deadline {
            let windows = driver.call(
                "list_windows",
                serde_json::json!({ "pid": stale_pid as i64 }),
            );
            let still_listed = windows.structured()["windows"]
                .as_array()
                .is_some_and(|windows| !windows.is_empty());
            if !still_listed {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }

        let started = Instant::now();
        let stale = driver.call(
            "get_window_state",
            serde_json::json!({
                "pid": stale_pid as i64,
                "window_id": stale_window_id,
                "include_screenshot": false
            }),
        );
        assert!(
            stale.is_error(),
            "exited target unexpectedly snapshot: {}",
            stale.text()
        );
        assert_eq!(
            stale.structured()["code"],
            "window_not_found",
            "unexpected stale-target error: {}",
            stale.text()
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "stale target did not fail fast: {:?}",
            started.elapsed()
        );

        let (fresh_pid, fresh_window_id) = launch(&mut driver);
        driver.start_behavior_recording();
        let fresh = snapshot(&mut driver, fresh_pid, fresh_window_id);
        assert!(
            !fresh.is_error(),
            "fresh GTK3 snapshot failed: {}",
            fresh.text()
        );
        assert!(
            fresh.tree_text().contains("btn-increment"),
            "fresh GTK3 accessibility tree did not recover:\n{}",
            fresh.tree_text()
        );
        Observation::delivered(vec![OracleKind::AxState], Evidence::default())
    });
}

#[test]
#[ignore]
fn harness_gtk3_query_projects_structured_elements() {
    run_case(
        native_readonly_case(
            "gtk3",
            "query_projection",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        ),
        |pid, window_id, driver| {
            let response = driver.call(
                "get_window_state",
                serde_json::json!({
                    "pid": pid,
                    "window_id": window_id,
                    "query": "btn-increment",
                    "include_screenshot": false
                }),
            );
            assert!(
                !response.is_error(),
                "query snapshot failed: {}",
                response.text()
            );
            let total = response.structured()["total_element_count"]
                .as_u64()
                .expect("total_element_count");
            let returned = response.structured()["returned_element_count"]
                .as_u64()
                .expect("returned_element_count");
            let elements = response.structured()["elements"]
                .as_array()
                .expect("projected elements");
            assert_eq!(returned as usize, elements.len());
            assert!(
                returned < total,
                "query did not compact {returned}/{total} elements"
            );
            let _ = element_token(&response, "btn-increment");
            Observation::delivered(vec![OracleKind::AxState], Evidence::default())
        },
    );
}

#[test]
#[ignore]
fn harness_gtk3_modified_click_preserves_selection() {
    let wayland_refusal = DisplayServer::current() == DisplayServer::Wayland;
    let case = if wayland_refusal {
        native_background_case(
            "gtk3",
            "modified_click_selection",
            Targeting::Ax,
            wayland_input_route(),
        )
        .expecting_refusal(vec![RefusalCode::BackgroundUnavailable])
    } else {
        native_foreground_case(
            "gtk3",
            "modified_click_selection",
            Targeting::Ax,
            DriverRoute::LinuxXTest,
        )
    };
    run_case(case, |pid, window_id, driver| {
        let first = snapshot(driver, pid, window_id);
        if wayland_refusal {
            let beta = element_token(&first, "selection-beta");
            let (add_beta, mut passed) = run_with_background_oracles(
                driver,
                TargetWindow {
                    pid,
                    native_id: window_id,
                },
                |driver| {
                    driver.call(
                        "click",
                        serde_json::json!({
                            "pid": pid as i64,
                            "window_id": window_id,
                            "element_token": beta,
                            "delivery_mode": "background",
                            "modifier": ["ctrl"]
                        }),
                    )
                },
            )
            .unwrap_or_else(|error| panic!("Wayland background contract failed: {error}"));
            assert!(
                add_beta.is_error(),
                "native Wayland unexpectedly accepted a modified pointer click: {}",
                add_beta.text()
            );
            assert_eq!(
                add_beta.structured()["reason"],
                "modified_pointer_unavailable",
                "native Wayland returned the wrong refusal: {}",
                add_beta.text()
            );
            std::thread::sleep(Duration::from_millis(250));
            let post = snapshot(driver, pid, window_id);
            assert!(
                post.tree_text().contains("selection=none"),
                "refused modified click mutated the selection:\n{}",
                post.tree_text()
            );
            passed.push(OracleKind::FixtureState);
            return Observation::refused(
                RefusalCode::BackgroundUnavailable,
                passed,
                "native Wayland cannot pair virtual-pointer delivery with modifier state",
                Evidence::default(),
            );
        }

        let alpha = element_token(&first, "selection-alpha");
        let select_alpha = driver.call(
            "click",
            serde_json::json!({
                "pid": pid as i64,
                "window_id": window_id,
                "element_token": alpha,
                "delivery_mode": "foreground"
            }),
        );
        assert!(
            !select_alpha.is_error(),
            "select alpha failed: {}",
            select_alpha.text()
        );
        wait_for_state(driver, pid, window_id, "selection=alpha");

        let second = snapshot(driver, pid, window_id);
        let beta = element_token(&second, "selection-beta");
        let add_beta = driver.call(
            "click",
            serde_json::json!({
                "pid": pid as i64,
                "window_id": window_id,
                "element_token": beta,
                "delivery_mode": "foreground",
                "modifier": ["ctrl"]
            }),
        );
        assert!(
            !add_beta.is_error(),
            "modified click failed: {}",
            add_beta.text()
        );
        wait_for_state(driver, pid, window_id, "selection=alpha,beta");
        Observation::delivered_with_fixture_state(Vec::new())
    });
}

#[test]
#[ignore]
fn harness_gtk3_stale_element_token_fails_closed() {
    run_case(
        native_readonly_case(
            "gtk3",
            "stale_element_token",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        ),
        |pid, window_id, driver| {
            let first = snapshot(driver, pid, window_id);
            let token = element_token(&first, "btn-increment");
            let _newer = snapshot(driver, pid, window_id);
            let refused = driver.call(
                "click",
                serde_json::json!({"pid": pid, "element_token": token}),
            );
            assert!(
                refused.is_error(),
                "stale token was accepted: {}",
                refused.text()
            );
            assert_eq!(
                refused.structured()["refusal"]["code"].as_str(),
                Some("stale_element_token")
            );
            assert!(snapshot(driver, pid, window_id)
                .tree_text()
                .contains("counter=0"));
            Observation::delivered(vec![OracleKind::AxState], Evidence::default())
        },
    );
}

/// A disabled control is indexed and published with `enabled: false` and a
/// frame, and every token writer refuses it as `element_disabled` without
/// changing it, as on macOS.
#[test]
#[ignore]
fn harness_gtk3_disabled_control_is_published_and_its_writers_refused() {
    let case = native_readonly_case(
        "gtk3",
        "disabled_control_refused",
        Targeting::Ax,
        DriverRoute::AxRead,
        vec![OracleKind::AxState],
    );
    let cell_id = case.cell_id.clone();
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_named(&cell_id).expect("start source-built Linux driver");
        *evidence = recording_evidence(driver.recording_dir());
        let (pid, window_id) = launch_with_env(&mut driver, &[("CUA_GTK3_DISABLED_CONTROL", "1")]);
        driver.start_behavior_recording();
        let state = snapshot(&mut driver, pid, window_id);
        assert!(
            state.tree_text().contains("disabled_checked=False"),
            "disabled checkbox did not start unchecked:\n{}",
            state.tree_text()
        );
        let index = element_index(&state, "chk-disabled");
        let row = state
            .tree_text()
            .lines()
            .find(|line| line.contains("chk-disabled"))
            .unwrap_or_default();
        assert!(
            row.contains("enabled=false"),
            "the disabled checkbox row does not say so: {row}"
        );
        let element = state.structured()["elements"]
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

        let token = &element["element_token"];
        let writers = [
            ("click", serde_json::json!({})),
            ("click", serde_json::json!({ "button": "middle" })),
            ("set_value", serde_json::json!({ "value": "1" })),
            ("type_text", serde_json::json!({ "text": "x" })),
            // Background pointer gestures on an app that discards synthetic
            // input are refused before the target is read, so these ask for
            // the delivery that would otherwise reach it.
            (
                "click",
                serde_json::json!({"button":"right",  "delivery_mode": "foreground" }),
            ),
            (
                "click",
                serde_json::json!({"count":2,  "delivery_mode": "foreground" }),
            ),
        ];
        for (tool, mut args) in writers {
            args["pid"] = serde_json::json!(pid);
            args["window_id"] = serde_json::json!(window_id);
            args["element_token"] = token.clone();
            let refused = driver.call(tool, args);
            assert!(
                refused.is_error() && refused.structured()["code"] == "element_disabled",
                "{tool} on a disabled control was not refused as element_disabled: {}",
                refused.raw
            );
        }

        std::thread::sleep(Duration::from_millis(200));
        let after = snapshot(&mut driver, pid, window_id);
        assert!(
            after.tree_text().contains("disabled_checked=False"),
            "a refused action changed the disabled checkbox:\n{}",
            after.tree_text()
        );
        Observation::delivered(vec![OracleKind::AxState], Evidence::default())
    });
}

/// A `GtkOverlay` banner drawn over a button: a foreground element click on the
/// banner presses the banner, and on X11 a click on the covered button is
/// refused with the banner named instead of pressing the banner by accident.
#[test]
#[ignore]
fn harness_gtk3_foreground_click_respects_overlay_stacking() {
    run_case(
        native_foreground_case(
            "gtk3",
            "overlay_stacking",
            Targeting::Ax,
            DriverRoute::LinuxXTest,
        ),
        |pid, window_id, driver| {
            let first = snapshot(driver, pid, window_id);
            if DisplayServer::current() == DisplayServer::X11 {
                let covered = element_token(&first, "btn-overlay-covered");
                let refused = driver.call(
                    "click",
                    serde_json::json!({
                        "pid": pid as i64,
                        "window_id": window_id,
                        "element_token": covered,
                        "delivery_mode": "foreground"
                    }),
                );
                assert!(
                    refused.is_error(),
                    "a press on the covered button was sent: {}",
                    refused.text()
                );
                assert_eq!(
                    refused.structured()["reason"].as_str(),
                    Some("point_owned_by_another_element"),
                    "{}",
                    refused.text()
                );
                assert!(
                    refused.text().contains("btn-overlay-banner")
                        && refused.structured()["effect"] == "refused"
                        && refused.structured().get("escalation").is_none()
                        && !refused.text().contains("by pixel"),
                    "the refusal must identify the obstruction without suggesting a bypass: {}",
                    refused.text()
                );
                std::thread::sleep(Duration::from_millis(250));
                assert!(
                    snapshot(driver, pid, window_id)
                        .tree_text()
                        .contains("overlay_action=none"),
                    "the refused click still pressed something"
                );
            }
            let second = snapshot(driver, pid, window_id);
            let banner = element_token(&second, "btn-overlay-banner");
            let pressed = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": window_id,
                    "element_token": banner,
                    "delivery_mode": "foreground"
                }),
            );
            assert!(
                !pressed.is_error(),
                "banner click failed: {}",
                pressed.text()
            );
            wait_for_state(driver, pid, window_id, "overlay_action=banner");
            Observation::delivered_with_fixture_state(Vec::new())
        },
    );
}

#[test]
#[ignore]
fn harness_gtk3_invoke_menu_live_path() {
    run_case(
        native_foreground_case(
            "gtk3",
            "invoke_menu",
            Targeting::Ax,
            DriverRoute::LinuxAtSpiAction,
        ),
        |pid, window_id, driver| {
            let refused = driver.call(
                "invoke_menu",
                serde_json::json!({
                    "pid": pid,
                    "window_id": window_id,
                    "path": ["Window", "Arrange", "Missing"],
                    "delivery_mode": "foreground"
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
                    .is_some_and(|message| message.contains("path segment 2 was not found")),
                "{}",
                refused.raw
            );
            assert!(snapshot(driver, pid, window_id)
                .tree_text()
                .contains("menu_action=none"));

            let invoked = driver.call(
                "invoke_menu",
                serde_json::json!({
                    "pid": pid,
                    "window_id": window_id,
                    "path": ["Window", "Arrange", "Left"],
                    "delivery_mode": "foreground"
                }),
            );
            assert!(
                !invoked.is_error(),
                "invoke_menu failed: {}",
                invoked.text()
            );
            assert_eq!(invoked.action_effect(), Some("unverifiable"));
            wait_for_state(driver, pid, window_id, "menu_action=window_arrange_left");
            Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
        },
    );
}

/// Send `tool` while another client's drag holds the slider and the desktop
/// lane, and require that its effect lands only after the drag releases
/// (#6638). The fixture records an effect that arrives while its slider
/// button is still held.
fn assert_waits_for_desktop_lane(
    pid: u32,
    window_id: u64,
    driver: &mut McpDriver,
    tool: &str,
    args: impl FnOnce(&ToolResponse) -> serde_json::Value,
    expected: &str,
) -> Observation {
    let mut peer = driver
        .spawn_peer_unrecorded()
        .expect("start a second client on the same daemon");
    // Screenshot pixels are bound to the client that captured them.
    let peer_state = snapshot(&mut peer, pid, window_id);
    let (x, y, width, height) = element_rect(&mut peer, pid, window_id, &peer_state, "sld-value");
    let (drag, response) = std::thread::scope(|scope| {
        let drag = scope.spawn(move || {
            peer.call(
                "drag",
                serde_json::json!({
                    "pid": pid as i64, "window_id": window_id,
                    "from_x": x + width * 0.05, "from_y": y + height / 2.0,
                    "to_x": x + width * 0.90, "to_y": y + height / 2.0,
                    "duration_ms": 6000, "steps": 120, "delivery_mode": "foreground"
                }),
            )
        });
        // The slider marker and text token are both in the accessibility tree.
        // Waiting for compositor pixels here can outlast the drag (#7897).
        let (state, slider) = loop {
            let state = driver.call(
                "get_window_state",
                serde_json::json!({
                    "pid": pid, "window_id": window_id, "include_screenshot": false
                }),
            );
            assert!(!state.is_error(), "slider read failed: {}", state.text());
            if let Some(slider) =
                state_number(state.tree_text(), "slider_value=").filter(|value| *value > 0)
            {
                break (state, slider);
            }
            assert!(
                !drag.is_finished(),
                "the peer's drag never moved the slider"
            );
            std::thread::sleep(Duration::from_millis(50));
        };
        // Over half of the drag (3 s) is left, so the call reaches the
        // daemon while the drag holds the lane unless this thread stalls.
        assert!(
            slider < 45 && !drag.is_finished(),
            "too little of the drag was left to send {tool} under it (slider_value={slider})"
        );
        let response = driver.call(tool, args(&state));
        (drag.join().expect("drag thread"), response)
    });
    assert!(!drag.is_error(), "peer drag failed: {}", drag.text());
    assert!(!response.is_error(), "{tool} failed: {}", response.text());
    let state = wait_for_state(driver, pid, window_id, expected);
    // Without exactly one observed press and release the marker below could
    // not see an overlap.
    assert!(
        state.contains("slider_presses=1 slider_releases=1 "),
        "the fixture did not observe the drag's press and release: {state}"
    );
    assert!(
        state.contains("effect_during_drag=none"),
        "{tool} took effect while the drag held the slider: it ran beside the drag instead of waiting for the desktop lane"
    );
    assert!(
        state_number(&state, "slider_value=").is_some_and(|value| value >= 80),
        "the drag did not reach its end: {state}"
    );
    Observation::delivered_with_fixture_state(Vec::new())
}

#[test]
#[ignore]
fn harness_gtk3_invoke_menu_waits_for_desktop_lane() {
    run_case(
        native_foreground_case(
            "gtk3",
            "invoke_menu_desktop_lane",
            Targeting::Ax,
            DriverRoute::LinuxAtSpiAction,
        ),
        |pid, window_id, driver| {
            assert_waits_for_desktop_lane(
                pid,
                window_id,
                driver,
                "invoke_menu",
                |_| {
                    serde_json::json!({
                        "pid": pid, "window_id": window_id,
                        "path": ["Window", "Arrange", "Left"]
                    })
                },
                "menu_action=window_arrange_left",
            )
        },
    );
}

#[test]
#[ignore]
fn harness_gtk3_type_text_waits_for_desktop_lane() {
    run_case(
        native_foreground_case(
            "gtk3",
            "type_text_desktop_lane",
            Targeting::Ax,
            DriverRoute::LinuxAtSpiValue,
        ),
        |pid, window_id, driver| {
            assert_waits_for_desktop_lane(
                pid,
                window_id,
                driver,
                "type_text",
                |state| {
                    serde_json::json!({
                        "pid": pid, "window_id": window_id,
                        "element_token": element_token(state, "txt-input"),
                        "text": "lane-chars", "delivery_mode": "foreground"
                    })
                },
                "mirror=lane-chars",
            )
        },
    );
}

#[derive(Clone, Copy, Debug)]
enum Operation {
    AxClick {
        target: &'static str,
        expected: &'static str,
    },
    AxTypeText {
        target: &'static str,
        text: &'static str,
        expected: &'static str,
    },
    AxSetValue {
        target: &'static str,
        value: &'static str,
        expected: &'static str,
    },
    PxClick {
        target: &'static str,
        button: &'static str,
        count: u8,
        expected: &'static str,
    },
    PxTypeText {
        target: &'static str,
        text: &'static str,
        expected: &'static str,
    },
    PressKey {
        key: &'static str,
        expected: &'static str,
    },
    Hotkey {
        expected: &'static str,
    },
    Scroll {
        target: &'static str,
        pixel: bool,
        state_key: &'static str,
    },
    Drag {
        target: &'static str,
        state_key: &'static str,
    },
    Popover {
        target: &'static str,
        expected: &'static str,
    },
}

#[derive(Clone, Copy, Debug)]
struct CatalogRow {
    action: &'static str,
    targeting: Targeting,
    delivery: Delivery,
    route: DriverRoute,
    operation: Operation,
}

fn assert_refusal_without_mutation(
    response: &ToolResponse,
    expected: RefusalCode,
    before: &str,
    pid: u32,
    window_id: u64,
    driver: &mut McpDriver,
) {
    assert!(response.is_error(), "expected {expected:?} refusal");
    assert_eq!(
        response.structured()["code"]
            .as_str()
            .and_then(RefusalCode::from_driver_code),
        Some(expected),
        "unexpected refusal: {}",
        response.text()
    );
    std::thread::sleep(Duration::from_millis(200));
    assert_eq!(
        snapshot(driver, pid, window_id).tree_text(),
        before,
        "refused GTK3 action mutated fixture state"
    );
}

fn invoke_operation(
    row: CatalogRow,
    pid: u32,
    window_id: u64,
    driver: &mut McpDriver,
    refusal: Option<RefusalCode>,
) -> bool {
    let expect_refusal = refusal.is_some();
    let mode = match row.delivery {
        Delivery::Background => "background",
        Delivery::Foreground => "foreground",
        Delivery::NotApplicable => unreachable!("catalog operations require delivery"),
    };
    let resize_probe = !expect_refusal
        && matches!(
            row.operation,
            Operation::PxClick {
                button: "left",
                count: 1,
                ..
            }
        );
    let _observer = if let Operation::PxClick { target, .. } = row.operation {
        resize_probe.then(|| {
            pointer::check_peers(driver, pid, window_id, mode, |d, s| {
                element_rect(d, pid, window_id, s, target)
            })
        })
    } else {
        None
    };
    let pre = snapshot(driver, pid, window_id);
    assert!(
        !ax::looks_empty(pre.tree_text()),
        "required GTK3 AT-SPI tree is empty"
    );

    // Keep the addressing and fixture checks common to all catalog rows.
    let token = |name: &str| pre.element_token(element_index(&pre, name));
    let mut rect = |target: &str| {
        // A native Wayland refusal needs no compositor-attested screenshot.
        // An occluded X11 drag still has to address the actual covered slider.
        if refusal == Some(RefusalCode::BackgroundUnavailable) {
            (0., 0., 1., 1.)
        } else {
            element_rect(driver, pid, window_id, &pre, target)
        }
    };
    let mut args = json!({"pid":pid,"window_id":window_id,"delivery_mode":mode});
    let (tool, expected) = match row.operation {
        Operation::AxClick { target, expected } | Operation::Popover { target, expected } => {
            args["element_token"] = json!(token(target));
            ("click", expected)
        }
        Operation::AxTypeText {
            target,
            text,
            expected,
        } => {
            args["element_token"] = json!(token(target));
            args["text"] = json!(text);
            ("type_text", expected)
        }
        Operation::AxSetValue {
            target,
            value,
            expected,
        } => {
            args.as_object_mut().unwrap().remove("delivery_mode");
            args["element_token"] = json!(token(target));
            args["value"] = json!(value);
            ("set_value", expected)
        }
        Operation::PxClick {
            target,
            button,
            count,
            expected,
        } => {
            let (x, y, w, h) = rect(target);
            args["x"] = json!(x + w / 2.);
            args["y"] = json!(y + h / 2.);
            args["button"] = json!(button);
            args["count"] = json!(count);
            ("click", expected)
        }
        Operation::PxTypeText {
            target,
            text,
            expected,
        } => {
            let (x, y, w, h) = rect(target);
            args["x"] = json!(x + w / 2.);
            args["y"] = json!(y + h / 2.);
            args["text"] = json!(text);
            ("type_text", expected)
        }
        Operation::PressKey { key, expected } => {
            args["key"] = json!(key);
            ("press_key", expected)
        }
        Operation::Hotkey { expected } => {
            args["key"] = json!("k");
            args["modifiers"] = json!(["ctrl", "shift"]);
            ("press_key", expected)
        }
        Operation::Scroll {
            target,
            pixel,
            state_key,
        } => {
            if pixel {
                let (x, y, w, h) = rect(target);
                args["x"] = json!(x + w / 2.);
                args["y"] = json!(y + h / 2.);
            } else {
                args["element_token"] = json!(token(target));
            }
            args["direction"] = json!("down");
            args["amount"] = json!(6);
            ("scroll", state_key)
        }
        Operation::Drag { target, state_key } => {
            let (x, y, w, h) = rect(target);
            args["from_x"] = json!(x + w * 0.05);
            args["from_y"] = json!(y + h / 2.);
            args["to_x"] = json!(x + w * 0.90);
            args["to_y"] = json!(y + h / 2.);
            args["duration_ms"] = json!(500);
            args["steps"] = json!(30);
            ("drag", state_key)
        }
    };
    let response = driver.call(tool, args);
    if let Some(code) = refusal {
        assert_refusal_without_mutation(&response, code, pre.tree_text(), pid, window_id, driver);
        return true;
    }
    assert!(
        !response.is_error(),
        "GTK3 {row:?} failed: {}",
        response.raw
    );
    if matches!(
        row.operation,
        Operation::Scroll { pixel: false, .. } | Operation::Popover { .. }
    ) && row.delivery == Delivery::Foreground
        && platform_linux::wayland::is_wayland()
        && platform_linux::wayland::hyprland::is_session()
    {
        assert_eq!(
            response.action_route(),
            Some("accessibility"),
            "GTK3 {tool} must use its semantic action: {}",
            response.raw
        );
    }
    match row.operation {
        Operation::Scroll { .. } | Operation::Drag { .. } => {
            wait_for_positive_state(driver, pid, window_id, expected);
        }
        _ => {
            wait_for_state(driver, pid, window_id, expected);
        }
    }
    match row.operation {
        Operation::Popover { .. } => assert_popover_marker(driver, pid, window_id),
        Operation::AxSetValue { target, value, .. } if row.action == "set_value" => {
            // Editable text has a distinct structured value alongside its label.
            let post = snapshot(driver, pid, window_id);
            let element = post.element(element_index(&post, target));
            assert_eq!(element["label"].as_str(), Some(target), "label: {element}");
            assert_eq!(element["value"].as_str(), Some(value), "value: {element}");
        }
        _ => {}
    }
    false
}

/// Hyprland's agent seats (the Cua plugin's isolated input) take background
/// pointer and key input for any native Wayland client that binds them, the
/// GTK3 fixture included.
fn hyprland_agent_seats() -> bool {
    DisplayServer::current() == DisplayServer::Wayland
        && platform_linux::wayland::hyprland_input::enabled()
}

fn row_expects_refusal(row: CatalogRow) -> bool {
    if row.delivery != Delivery::Background || hyprland_agent_seats() {
        return false;
    }
    // X11 promotes a plain left click on an accessible GTK control to the
    // focus-free AT-SPI action bridge. Native Wayland still exercises the
    // typed refusal because compositor-attested pixel geometry is unavailable.
    if DisplayServer::current() == DisplayServer::X11
        && matches!(
            row.operation,
            Operation::PxClick {
                button: "left",
                count: 1,
                ..
            }
        )
    {
        return false;
    }
    let inject_mode = std::env::var_os("CUA_INJECT_SOCKET").is_some();
    if !inject_mode
        && matches!(
            row.operation,
            Operation::PressKey { .. } | Operation::Hotkey { .. }
        )
    {
        return true;
    }
    let focus_bound_pointer = matches!(
        row.operation,
        Operation::PxClick { .. } | Operation::Scroll { pixel: true, .. } | Operation::Drag { .. }
    );
    if DisplayServer::current() == DisplayServer::X11
        && (focus_bound_pointer || matches!(row.operation, Operation::PxTypeText { .. }))
        && !platform_linux::input::real_pointer_input_available()
    {
        return true;
    }
    DisplayServer::current() == DisplayServer::Wayland
        && !inject_mode
        && (focus_bound_pointer || matches!(row.operation, Operation::PxTypeText { .. }))
}

fn run_catalog_row(row: CatalogRow) {
    // The sentinel covers the entire slider. With a private drag device
    // the actual press point, rather than missing input support, vetoes it.
    let xi_drag = row.delivery == Delivery::Background
        && matches!(row.operation, Operation::Drag { .. })
        && platform_linux::input::gtk3_drag_available();
    let refusal = if xi_drag {
        Some(RefusalCode::TargetOccluded)
    } else {
        row_expects_refusal(row).then_some(RefusalCode::BackgroundUnavailable)
    };
    let route = if xi_drag {
        DriverRoute::LinuxXTest
    } else if DisplayServer::current() == DisplayServer::Wayland
        && (row.targeting == Targeting::Px
            || matches!(
                row.operation,
                Operation::PressKey { .. } | Operation::Hotkey { .. }
            ))
    {
        if matches!(
            row.operation,
            Operation::PxClick {
                button: "left",
                count: 1,
                ..
            }
        ) && row.delivery == Delivery::Background
        {
            DriverRoute::LinuxAtSpiAction
        } else if row.delivery == Delivery::Background && hyprland_agent_seats() {
            DriverRoute::LinuxHyprlandIsolatedInput
        } else {
            wayland_input_route()
        }
    } else {
        row.route
    };
    let case = match row.delivery {
        Delivery::Background => native_background_case("gtk3", row.action, row.targeting, route),
        Delivery::Foreground => native_foreground_case("gtk3", row.action, row.targeting, route),
        Delivery::NotApplicable => unreachable!("catalog operations require delivery"),
    };
    let case = if let Some(code) = refusal {
        case.expecting_refusal(vec![code])
    } else {
        case
    };
    run_case(case, |pid, window_id, driver| match row.delivery {
        Delivery::Background => {
            let mut refused = false;
            let (_, passed) = run_with_background_oracles(
                driver,
                TargetWindow {
                    pid,
                    native_id: window_id,
                },
                |driver| {
                    refused = invoke_operation(row, pid, window_id, driver, refusal);
                },
            )
            .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
            if refused {
                let mut passed = passed;
                passed.push(OracleKind::FixtureState);
                Observation::refused(
                    refusal.expect("exact refusal was checked"),
                    passed,
                    "GTK3 background input was refused without mutation",
                    Evidence::default(),
                )
            } else {
                Observation::delivered_with_fixture_state(passed)
            }
        }
        Delivery::Foreground => {
            assert!(!invoke_operation(row, pid, window_id, driver, None));
            Observation::delivered_with_fixture_state(Vec::new())
        }
        Delivery::NotApplicable => unreachable!(),
    });
}

/// A pid-only read picks the window `list_windows` reports for that pid, on
/// every session type.
#[test]
#[ignore]
fn harness_gtk3_ax_tree_by_pid() {
    run_case(
        native_readonly_case(
            "gtk3",
            "ax_tree_by_pid",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        ),
        |pid, _window_id, driver| {
            let state = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "include_screenshot": false}),
            );
            assert!(!state.is_error(), "pid-only read failed: {}", state.text());
            assert!(
                state.tree_text().contains("btn-increment"),
                "pid-only read missed the window: {}",
                state.tree_text()
            );
            Observation::delivered(vec![OracleKind::AxState], Evidence::default())
        },
    );
}

/// The advice for a pid with no window stays, and `NO_AT_BRIDGE=1` is named only
/// on Wayland, the one place it can keep a real window out of the lists.
#[test]
#[ignore]
fn harness_gtk3_no_windows_names_the_bridge_only_on_wayland() {
    run_case(
        native_readonly_case(
            "gtk3",
            "no_windows_error",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        ),
        |_pid, _window_id, driver| {
            let windowless = spawn_in_job(Command::new("sleep").arg("30").env("NO_AT_BRIDGE", "1"))
                .expect("spawn a windowless process");
            let pid = windowless.id();
            driver.reaper().push(windowless);
            let state = driver.call(
                "get_window_state",
                serde_json::json!({"pid": pid as i64, "include_screenshot": false}),
            );
            assert!(state.is_error(), "expected an error: {}", state.text());
            assert_eq!(state.structured()["code"], "window_not_found");

            let listed = driver.call("list_windows", serde_json::json!({"pid": pid as i64}));
            let refused = driver.call(
                "press_key",
                serde_json::json!({"pid": pid as i64, "key": "a"}),
            );
            assert_eq!(refused.structured()["code"], "window_not_found");
            for response in [&state, &listed, &refused] {
                assert_eq!(
                    response.text().contains("atspi_bridge_disabled"),
                    DisplayServer::current() == DisplayServer::Wayland,
                    "{}",
                    response.text()
                );
            }
            Observation::delivered(vec![OracleKind::AxState], Evidence::default())
        },
    );
}

#[test]
#[ignore]
fn harness_gtk3_ax_tree() {
    run_case(
        native_readonly_case(
            "gtk3",
            "ax_tree",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        ),
        |pid, window_id, driver| {
            let state = snapshot(driver, pid, window_id);
            let text = state.tree_text();
            assert!(!ax::looks_empty(text), "required GTK3 AT-SPI tree is empty");
            for name in [
                "btn-increment",
                "txt-input",
                "btn-clicktarget",
                "sld-value",
                "chk-agree",
                "scroll-tall",
                "btn-open-popover",
                "btn-exit",
            ] {
                assert!(text.contains(name), "missing GTK3 control named {name:?}");
            }
            for state in [
                "HARNESS_TEXT_MARKER_v1",
                "counter=0",
                "mirror=",
                "last_action=none",
                "last_key=none",
                "last_hotkey=none",
                "slider_value=0",
                "agreed=False",
                "scroll_offset=0",
                "popover_open=False",
            ] {
                assert!(text.contains(state), "missing GTK3 fixture state {state:?}");
            }
            Observation::delivered(vec![OracleKind::AxState], Evidence::default())
        },
    );
}

// Every invocation begins with its Rust test name so the ignored-test
// inventory can enumerate both routes without running a GUI.
type Scenario = (&'static str, Targeting, Operation);

macro_rules! catalog_test {
    ($name:ident, $scenario:ident, $delivery:ident, $route:ident) => {
        #[test]
        #[ignore]
        fn $name() {
            let (action, targeting, operation) = $scenario;
            run_catalog_row(CatalogRow {
                action,
                targeting,
                operation,
                delivery: Delivery::$delivery,
                route: DriverRoute::$route,
            });
        }
    };
}

const LEFT_CLICK_AX: Scenario = (
    "left_click",
    Targeting::Ax,
    Operation::AxClick {
        target: "btn-increment",
        expected: "counter=1",
    },
);
catalog_test!(
    harness_gtk3_left_click_ax_background,
    LEFT_CLICK_AX,
    Background,
    LinuxAtSpiAction
);
catalog_test!(
    harness_gtk3_left_click_ax_foreground,
    LEFT_CLICK_AX,
    Foreground,
    LinuxAtSpiAction
);

const LEFT_CLICK_PX: Scenario = (
    "left_click",
    Targeting::Px,
    Operation::PxClick {
        target: "btn-clicktarget",
        button: "left",
        count: 1,
        expected: "last_action=click  clicks=1",
    },
);
catalog_test!(
    harness_gtk3_left_click_px_background,
    LEFT_CLICK_PX,
    Background,
    LinuxAtSpiAction
);
catalog_test!(
    harness_gtk3_left_click_px_foreground,
    LEFT_CLICK_PX,
    Foreground,
    LinuxXTest
);

const RIGHT_CLICK_PX: Scenario = (
    "right_click",
    Targeting::Px,
    Operation::PxClick {
        target: "btn-clicktarget",
        button: "right",
        count: 1,
        expected: "last_action=right_click  clicks=0",
    },
);
catalog_test!(
    harness_gtk3_right_click_px_background,
    RIGHT_CLICK_PX,
    Background,
    LinuxXSendEvent
);
catalog_test!(
    harness_gtk3_right_click_px_foreground,
    RIGHT_CLICK_PX,
    Foreground,
    LinuxXTest
);

const DOUBLE_CLICK_PX: Scenario = (
    "double_click",
    Targeting::Px,
    Operation::PxClick {
        target: "btn-clicktarget",
        button: "left",
        count: 2,
        expected: "last_action=double_click  clicks=2",
    },
);
catalog_test!(
    harness_gtk3_double_click_px_background,
    DOUBLE_CLICK_PX,
    Background,
    LinuxXSendEvent
);
catalog_test!(
    harness_gtk3_double_click_px_foreground,
    DOUBLE_CLICK_PX,
    Foreground,
    LinuxXTest
);

const TYPE_TEXT_AX: Scenario = (
    "type_text",
    Targeting::Ax,
    Operation::AxTypeText {
        target: "txt-input",
        text: "ax-typed",
        expected: "mirror=ax-typed",
    },
);
catalog_test!(
    harness_gtk3_type_text_ax_background,
    TYPE_TEXT_AX,
    Background,
    LinuxAtSpiValue
);

// An incorrect byte length passed to InsertText would truncate this value.
const TYPE_TEXT_AX_UNICODE: Scenario = (
    "type_text",
    Targeting::Ax,
    Operation::AxTypeText {
        target: "txt-input",
        text: "ax-ñ🙂-typed",
        expected: "mirror=ax-ñ🙂-typed",
    },
);
catalog_test!(
    harness_gtk3_type_text_ax_foreground,
    TYPE_TEXT_AX_UNICODE,
    Foreground,
    LinuxAtSpiValue
);

const TYPE_TEXT_PX: Scenario = (
    "type_text",
    Targeting::Px,
    Operation::PxTypeText {
        target: "txt-input",
        text: "px-typed",
        expected: "mirror=px-typed",
    },
);
catalog_test!(
    harness_gtk3_type_text_px_background,
    TYPE_TEXT_PX,
    Background,
    LinuxXSendEvent
);
catalog_test!(
    harness_gtk3_type_text_px_foreground,
    TYPE_TEXT_PX,
    Foreground,
    LinuxXTest
);

const SET_VALUE_AX: Scenario = (
    "set_value",
    Targeting::Ax,
    Operation::AxSetValue {
        target: "txt-input",
        value: "set-value",
        expected: "mirror=set-value",
    },
);
catalog_test!(
    harness_gtk3_set_value_ax_background,
    SET_VALUE_AX,
    Background,
    LinuxAtSpiValue
);
catalog_test!(
    harness_gtk3_set_value_ax_foreground,
    SET_VALUE_AX,
    Foreground,
    LinuxAtSpiValue
);

const CHECKBOX_TOGGLE_AX: Scenario = (
    "checkbox_toggle",
    Targeting::Ax,
    Operation::AxClick {
        target: "chk-agree",
        expected: "agreed=True",
    },
);
catalog_test!(
    harness_gtk3_check_ax_background,
    CHECKBOX_TOGGLE_AX,
    Background,
    LinuxAtSpiAction
);
catalog_test!(
    harness_gtk3_check_ax_foreground,
    CHECKBOX_TOGGLE_AX,
    Foreground,
    LinuxAtSpiAction
);

const SLIDER_SET_VALUE_AX: Scenario = (
    "slider_set_value",
    Targeting::Ax,
    Operation::AxSetValue {
        target: "sld-value",
        value: "64",
        expected: "slider_value=64",
    },
);
catalog_test!(
    harness_gtk3_slider_set_value_ax_background,
    SLIDER_SET_VALUE_AX,
    Background,
    LinuxAtSpiValue
);
catalog_test!(
    harness_gtk3_slider_set_value_ax_foreground,
    SLIDER_SET_VALUE_AX,
    Foreground,
    LinuxAtSpiValue
);

const PRESS_KEY_PX: Scenario = (
    "press_key",
    Targeting::Px,
    Operation::PressKey {
        key: "f5",
        expected: "last_key=f5  key_presses=1",
    },
);
catalog_test!(
    harness_gtk3_press_key_px_background,
    PRESS_KEY_PX,
    Background,
    LinuxXSendEvent
);
catalog_test!(
    harness_gtk3_press_key_px_foreground,
    PRESS_KEY_PX,
    Foreground,
    LinuxXTest
);

const HOTKEY_PX: Scenario = (
    "hotkey",
    Targeting::Px,
    Operation::Hotkey {
        expected: "last_hotkey=ctrl+shift+k  hotkeys=1",
    },
);
catalog_test!(
    harness_gtk3_hotkey_px_background,
    HOTKEY_PX,
    Background,
    LinuxXSendEvent
);
catalog_test!(
    harness_gtk3_hotkey_px_foreground,
    HOTKEY_PX,
    Foreground,
    LinuxXTest
);

const SCROLL_AX: Scenario = (
    "scroll",
    Targeting::Ax,
    Operation::Scroll {
        target: "scroll-tall-vertical",
        pixel: false,
        state_key: "scroll_offset=",
    },
);
catalog_test!(
    harness_gtk3_scroll_ax_background,
    SCROLL_AX,
    Background,
    LinuxAtSpiAction
);
catalog_test!(
    harness_gtk3_scroll_ax_foreground,
    SCROLL_AX,
    Foreground,
    LinuxAtSpiAction
);

const SCROLL_PX: Scenario = (
    "scroll",
    Targeting::Px,
    Operation::Scroll {
        target: "scroll-tall-viewport",
        pixel: true,
        state_key: "scroll_offset=",
    },
);
catalog_test!(
    harness_gtk3_scroll_px_background,
    SCROLL_PX,
    Background,
    LinuxXSendEvent
);
catalog_test!(
    harness_gtk3_scroll_px_foreground,
    SCROLL_PX,
    Foreground,
    LinuxXTest
);

const DRAG_PX: Scenario = (
    "drag",
    Targeting::Px,
    Operation::Drag {
        target: "sld-value",
        state_key: "slider_value=",
    },
);
catalog_test!(
    harness_gtk3_drag_px_background,
    DRAG_PX,
    Background,
    LinuxXSendEvent
);
catalog_test!(
    harness_gtk3_drag_px_foreground,
    DRAG_PX,
    Foreground,
    LinuxXTest
);

const CHILD_WINDOW_AX: Scenario = (
    "child_window",
    Targeting::Ax,
    Operation::Popover {
        target: "btn-open-popover",
        expected: "popover_open=True",
    },
);
catalog_test!(
    harness_gtk3_child_window_ax_background,
    CHILD_WINDOW_AX,
    Background,
    LinuxAtSpiAction
);
catalog_test!(
    harness_gtk3_child_window_ax_foreground,
    CHILD_WINDOW_AX,
    Foreground,
    LinuxAtSpiAction
);

#[test]
#[ignore]
fn harness_gtk3_drag_path_px_foreground() {
    run_pointer_case("drag_path", |pid, wid, driver| {
        pointer::stroke(driver, pid, wid, |d, s| {
            element_rect(d, pid, wid, s, "sld-value")
        });
    });
}

#[test]
#[ignore]
fn harness_gtk3_region_click_px_foreground() {
    run_pointer_case("region_click", |pid, wid, driver| {
        pointer::crop_click(
            driver,
            pid,
            wid,
            |d, s| element_rect(d, pid, wid, s, "btn-increment"),
            "counter=1",
        );
    });
}

fn run_pointer_case(action: &str, run: impl FnOnce(u32, u64, &mut McpDriver)) {
    let route = if DisplayServer::current() == DisplayServer::Wayland {
        wayland_input_route()
    } else {
        DriverRoute::LinuxXTest
    };
    run_case(
        native_foreground_case("gtk3", action, Targeting::Px, route),
        |pid, wid, driver| {
            run(pid, wid, driver);
            Observation::delivered_with_fixture_state(Vec::new())
        },
    );
}
