// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS **desktop-scope** (vision/foreground) modality, exercised through the
//! SAME cua-driver interface as the Windows `desktop_scope_windows_test`:
//! a window-less screen-absolute `click` with `scope=desktop`
//! (no `pid`, no `window_id`, no `list_windows`). The macOS actuator resolves
//! the frontmost on-screen window under the point (the `WindowFromPoint` peer,
//! via `CGWindowList`) and clicks it through the proven window-local pixel path,
//! falling back to a cursor-warp + HID post when no window owns the pixel — the
//! deliberate foreground complement to the background no-foreground contract.
//!
//! The test grounds the click on a real control: it reads the increment
//! button's screen-absolute `frame` from a window-scope AX snapshot (the way an
//! agent would locate it by vision in `get_desktop_state`), clicks those screen
//! pixels window-less, and asserts the harness counter advanced.
//!
//! #[ignore] (needs a real desktop session + TCC Accessibility + the AppKit
//! harness). Run:
//!   cargo test -p cua-driver-e2e --test desktop_scope_macos_test -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "macos")]

#[path = "support/desktop.rs"]
mod desktop;
use desktop::{launch, marker_value, snapshot, start_session};
const TITLE: &str = "CuaTestHarness AppKit";

use std::time::{Duration, Instant};

use cua_driver_testkit::e2e::{
    execute_case, recording_evidence, CaseSpec, Delivery, DriverRoute, Observation, OracleKind,
    Scope, Targeting,
};
use cua_driver_testkit::{harness_app, DaemonDriver, Driver};

fn harness_exe() -> std::path::PathBuf {
    std::env::var("HARNESS_APPKIT_APP")
        .map(std::path::PathBuf::from)
        .ok()
        .filter(|p| p.exists())
        .unwrap_or_else(|| harness_app("harness-appkit", "CuaTestHarness.AppKit.app"))
        .join("Contents/MacOS/CuaTestHarness.AppKit")
}

/// The AppKit fixture exposes the scroll document as one tall AXTextArea.
/// Its geometric center may be below the visible NSScrollView viewport (and
/// under the Dock on compact CI displays), so target a point near its visible
/// top edge instead of the document's off-screen center.
fn visible_scroll_point(snap: &serde_json::Value, marker: &str) -> Option<(i64, i64)> {
    let element = snap["elements"].as_array()?.iter().find(|element| {
        element["label"]
            .as_str()
            .map(|candidate| candidate.contains(marker))
            .unwrap_or(false)
    })?;
    let frame = &element["frame"];
    Some((
        (frame["x"].as_f64()? + frame["w"].as_f64()? / 2.0) as i64,
        (frame["y"].as_f64()? + frame["h"].as_f64()?.min(60.0) / 2.0) as i64,
    ))
}

fn capture_desktop_point(
    driver: &mut DaemonDriver,
    session: &str,
    x_pt: i64,
    y_pt: i64,
) -> (f64, f64) {
    let shot = driver.call(
        "get_desktop_state",
        serde_json::json!({ "session": session }),
    );
    assert!(
        !shot.is_error(),
        "get_desktop_state failed: {}",
        shot.text()
    );
    let structured = shot.structured();
    let shot_w = structured["screenshot_width"]
        .as_f64()
        .expect("get_desktop_state missing screenshot_width");
    let shot_h = structured["screenshot_height"]
        .as_f64()
        .expect("get_desktop_state missing screenshot_height");
    let screen_w = structured["screen_width"]
        .as_f64()
        .expect("get_desktop_state missing screen_width");
    let screen_h = structured["screen_height"]
        .as_f64()
        .expect("get_desktop_state missing screen_height");
    assert!(screen_w > 0.0 && screen_h > 0.0, "invalid screen size");
    (
        x_pt as f64 * (shot_w / screen_w),
        y_pt as f64 * (shot_h / screen_h),
    )
}

/// Bring the harness process to the foreground. Desktop scope is the
/// *foreground* modality — a screen-absolute click lands on whatever is visually
/// frontmost at the point — so the test puts the harness there first (it stands
/// in for "the app the user is looking at"). A binary launched directly from the
/// test process is not activated by LaunchServices, unlike Linux's GTK3 harness
/// which grabs focus on map.
fn activate_pid(pid: u32) {
    let _ = std::process::Command::new("osascript")
        .arg("-e")
        .arg(format!(
            "tell application \"System Events\" to set frontmost of \
             (first process whose unix id is {pid}) to true"
        ))
        .output();
    std::thread::sleep(Duration::from_millis(500));
}

// scope is a per-call param on `click` now (was a config setting) — passed
// directly on each click below, no set_config step.

// ── tests ───────────────────────────────────────────────────────────────────────

/// In desktop scope, a window-less screen-absolute click (no pid/window_id)
/// lands on a real control: the increment button's counter advances.
#[test]
#[ignore]
fn desktop_scope_windowless_click_lands_on_control() {
    let cell_id = "macos-appkit-desktop-left-click-px-foreground";
    let case = CaseSpec::delivered(
        cell_id,
        "appkit",
        "appkit",
        "left_click",
        Targeting::Px,
        Delivery::Foreground,
        Scope::Desktop,
        DriverRoute::MacosCgEventHid,
        vec![OracleKind::FixtureState],
    );
    execute_case(case, |evidence| {
        let mut driver = DaemonDriver::spawn_macos_daemon_proxy_named(cell_id)
            .expect("start installed macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let window_session = format!("{cell_id}-window");
        let desktop_session = format!("{cell_id}-desktop");
        start_session(&mut driver, &window_session);
        start_session(&mut driver, &desktop_session);
        let (pid, wid) = launch(&mut driver);

        let (cx, cy, pre) = desktop::increment(&mut driver, &window_session, pid, wid);

        // Desktop scope clicks the frontmost window at the point — put the harness there.
        activate_pid(pid);
        driver.start_behavior_recording();

        // Window-less screen-absolute click — no pid, no window_id; scope per-call.
        let clicked = driver.call(
            "click",
            serde_json::json!({ "session": desktop_session, "x": cx, "y": cy, "scope": "desktop" }),
        );
        assert!(
            !clicked.is_error(),
            "desktop-scope click errored: {}",
            clicked.text()
        );
        assert!(
            clicked.text().contains("on the desktop"),
            "click not reported as desktop-scope: {}",
            clicked.text()
        );
        println!("[desktop-mac] {}", clicked.text());

        std::thread::sleep(Duration::from_millis(600));
        let post =
            desktop::counter(&snapshot(&mut driver, &window_session, pid, wid)).unwrap_or(pre);
        assert!(
            post > pre,
            "desktop click did not advance AppKit counter at ({cx},{cy}): {pre} -> {post}"
        );
        desktop::click_crop(&mut driver, &window_session, &desktop_session, pid, wid);
        Observation::delivered_with_fixture_state(Vec::new())
    });
}

/// A desktop wheel must move the AppKit scroll view, not merely report that a
/// CGEvent was posted.
#[test]
#[ignore]
fn desktop_scope_windowless_scroll_lands_on_control() {
    let cell_id = "macos-appkit-desktop-scroll-px-foreground";
    let case = CaseSpec::delivered(
        cell_id,
        "appkit",
        "appkit",
        "scroll",
        Targeting::Px,
        Delivery::Foreground,
        Scope::Desktop,
        DriverRoute::MacosCgEventHid,
        vec![OracleKind::FixtureState],
    );
    execute_case(case, |evidence| {
        let mut driver = DaemonDriver::spawn_macos_daemon_proxy_named(cell_id)
            .expect("start installed macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let window_session = format!("{cell_id}-window");
        let desktop_session = format!("{cell_id}-desktop");
        start_session(&mut driver, &window_session);
        start_session(&mut driver, &desktop_session);
        let (pid, wid) = launch(&mut driver);

        let mut snap = snapshot(&mut driver, &window_session, pid, wid);
        let deadline = Instant::now() + Duration::from_secs(8);
        let (x, y) = loop {
            if let Some(center) = visible_scroll_point(snap.structured(), "SCROLL_TOP_MARKER_v1") {
                break center;
            }
            assert!(
                Instant::now() < deadline,
                "visible AppKit scroll target was not exposed in the AX tree"
            );
            std::thread::sleep(Duration::from_millis(300));
            snap = snapshot(&mut driver, &window_session, pid, wid);
        };
        let before = marker_value(&snap, "scroll_offset=").unwrap_or(0);

        activate_pid(pid);
        let (x, y) = capture_desktop_point(&mut driver, &desktop_session, x, y);
        driver.start_behavior_recording();
        let response = driver.call(
            "scroll",
            serde_json::json!({
                "session": desktop_session, "scope": "desktop", "x": x, "y": y,
                "direction": "down", "by": "line", "amount": 5
            }),
        );
        assert!(
            !response.is_error(),
            "desktop scroll failed: {}; raw={}",
            response.text(),
            response.raw
        );

        let deadline = Instant::now() + Duration::from_secs(3);
        let after = loop {
            let state = snapshot(&mut driver, &window_session, pid, wid);
            let offset = marker_value(&state, "scroll_offset=").unwrap_or(before);
            if offset > before || Instant::now() >= deadline {
                break offset;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        assert!(
            after > before,
            "desktop scroll reported success but AppKit scroll_offset did not change: \
             {before} -> {after}; response={}; raw={}",
            response.text(),
            response.raw
        );
        Observation::delivered_with_fixture_state(Vec::new())
    });
}

/// A desktop chord must reach the foreground app and release every modifier.
/// The immediate ordinary click catches macOS control-click leakage; the exact
/// unmodified F5 binding catches any remaining Ctrl/Shift state.
#[test]
#[ignore]
fn desktop_scope_hotkey_releases_modifiers() {
    let cell_id = "macos-appkit-desktop-hotkey-px-foreground";
    let case = CaseSpec::delivered(
        cell_id,
        "appkit",
        "appkit",
        "hotkey",
        Targeting::Px,
        Delivery::Foreground,
        Scope::Desktop,
        DriverRoute::MacosCgEventHid,
        vec![OracleKind::FixtureState],
    );
    execute_case(case, |evidence| {
        let mut driver = DaemonDriver::spawn_macos_daemon_proxy_named(cell_id)
            .expect("start installed macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let window_session = format!("{cell_id}-window");
        let desktop_session = format!("{cell_id}-desktop");
        start_session(&mut driver, &window_session);
        start_session(&mut driver, &desktop_session);
        let (pid, wid) = launch(&mut driver);

        let mut snap = snapshot(&mut driver, &window_session, pid, wid);
        let deadline = Instant::now() + Duration::from_secs(8);
        let (click_x, click_y) = loop {
            if let Some(center) = desktop::center(&snap, |e| {
                e["label"]
                    .as_str()
                    .is_some_and(|s| s.contains("Click target"))
            }) {
                break center;
            }
            assert!(
                Instant::now() < deadline,
                "AppKit click target was not exposed in the AX tree"
            );
            std::thread::sleep(Duration::from_millis(300));
            snap = snapshot(&mut driver, &window_session, pid, wid);
        };

        activate_pid(pid);
        driver.start_behavior_recording();
        let hotkey = driver.call(
            "press_key",
            serde_json::json!({
                "session": desktop_session, "scope": "desktop",
                "key": "k", "modifiers": ["ctrl", "shift"]
            }),
        );
        assert!(
            !hotkey.is_error(),
            "desktop hotkey failed: {}",
            hotkey.text()
        );

        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            snap = snapshot(&mut driver, &window_session, pid, wid);
            if marker_value(&snap, "accel_fired=").unwrap_or(0) >= 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "AppKit did not observe ctrl+shift+k: {}",
                hotkey.text()
            );
            std::thread::sleep(Duration::from_millis(100));
        }

        let click = driver.call(
            "click",
            serde_json::json!({
                "session": desktop_session, "scope": "desktop",
                "x": click_x, "y": click_y
            }),
        );
        assert!(
            !click.is_error(),
            "post-hotkey click failed: {}",
            click.text()
        );
        std::thread::sleep(Duration::from_millis(300));
        snap = snapshot(&mut driver, &window_session, pid, wid);
        let tree = snap.tree_text();
        assert!(
            tree.contains("last_action=click") && !tree.contains("last_action=right_click"),
            "desktop hotkey leaked modifiers into the next ordinary click: {tree}"
        );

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
            snap = snapshot(&mut driver, &window_session, pid, wid);
            if marker_value(&snap, "accel_fired=").unwrap_or(0) >= 2 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "plain F5 did not match after hotkey; modifier state may still be latched"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        Observation::delivered_with_fixture_state(Vec::new())
    });
}
