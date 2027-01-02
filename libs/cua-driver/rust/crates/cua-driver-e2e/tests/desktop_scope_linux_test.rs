// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Linux **desktop-scope** (vision/foreground) modality through the SAME
//! cua-driver interface as Windows/macOS: a strict desktop session plus a
//! window-less screen-absolute `click` (no `pid`/`window_id`/`list_windows`).
//! The Linux actuator warps the pointer and injects a real button press via the
//! XTest extension — the peer of the Windows `WindowFromPoint` + macOS
//! global-HID desktop click. (XTest delivering to the under-pointer window is
//! why the *background* paths use `XSendEvent`; for desktop scope that delivery
//! is exactly what we want.)
//!
//! Grounds the click on the GTK3 harness increment button's screen-absolute
//! `frame` (AT-SPI Component extents). A second session observes the counter.
//!
//! #[ignore] (needs an X11/Xwayland display + AT-SPI + the GTK3 harness). Run:
//!   cargo test -p cua-driver-e2e --test desktop_scope_linux_test -- --ignored --nocapture --test-threads=1

#![cfg(target_os = "linux")]

#[path = "support/desktop.rs"]
mod desktop;
use desktop::{launch, marker_value, snapshot, start_session};
const TITLE: &str = "CuaTestHarness GTK3";

use std::time::{Duration, Instant};

use cua_driver_testkit::e2e::{
    execute_case, recording_evidence, wayland_input_route, CaseSpec, Delivery, DriverRoute,
    Evidence, Observation, OracleKind, RefusalCode, Scope, Targeting,
};
use cua_driver_testkit::{harness_app, DaemonDriver, Driver};

fn harness_exe() -> std::path::PathBuf {
    std::env::var("HARNESS_GTK3_EXE")
        .map(std::path::PathBuf::from)
        .ok()
        .filter(|p| p.exists())
        .unwrap_or_else(|| harness_app("harness-gtk3", "CuaTestHarness.Gtk3"))
}

fn element_center_containing(
    snap: &cua_driver_testkit::ToolResponse,
    marker: &str,
) -> Option<(i64, i64)> {
    desktop::center(snap, |e| e.to_string().contains(marker))
}

fn desktop_input_route() -> DriverRoute {
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        wayland_input_route()
    } else {
        DriverRoute::LinuxXTest
    }
}

/// niri does not report where tiled windows are, so it takes desktop-scope
/// points only as pixels of the latest `get_desktop_state` screenshot.
fn desktop_screenshot_on_niri(driver: &mut DaemonDriver, session: &str) {
    if !(platform_linux::wayland::is_wayland() && platform_linux::wayland::niri::is_session()) {
        return;
    }
    let r = driver.call(
        "get_desktop_state",
        serde_json::json!({ "session": session }),
    );
    assert!(!r.is_error(), "get_desktop_state failed: {}", r.text());
}

// ── tests ───────────────────────────────────────────────────────────────────────

/// In desktop scope, a window-less screen-absolute click (no pid/window_id)
/// lands on the increment button — its counter advances.
#[test]
#[ignore]
fn desktop_scope_windowless_click_lands_on_control() {
    let cell_id = "linux-gtk3-desktop-left-click-px-foreground";
    let case = CaseSpec::delivered(
        cell_id,
        "gtk3",
        "gtk3",
        "left_click",
        Targeting::Px,
        Delivery::Foreground,
        Scope::Desktop,
        desktop_input_route(),
        vec![OracleKind::FixtureState],
    );
    execute_case(case, |evidence| {
        let mut driver =
            DaemonDriver::spawn_named(cell_id).expect("start source-built Linux driver");
        *evidence = recording_evidence(driver.recording_dir());
        let window_session = format!("{cell_id}-window");
        let desktop_session = format!("{cell_id}-desktop");
        start_session(&mut driver, &window_session);
        start_session(&mut driver, &desktop_session);
        let (pid, wid) = launch(&mut driver);

        let (cx, cy, pre) = desktop::increment(&mut driver, &window_session, pid, wid);
        let posture = driver.call(
            "bring_to_front",
            serde_json::json!({"session": window_session, "pid": pid as i64, "window_id": wid}),
        );
        assert!(
            !posture.is_error(),
            "could not foreground GTK3 fixture: {}",
            posture.text()
        );
        std::thread::sleep(Duration::from_millis(300));
        desktop_screenshot_on_niri(&mut driver, &desktop_session);
        driver.start_behavior_recording();

        // Retry the window-less desktop click until the counter advances. A
        // freshly-mapped harness window may not yet be raised under the pointer on
        // the first click (X11 window-raise timing differs across WMs — XFCE/Openbox
        // lag GNOME), so the screen-absolute XTest click can miss the first attempt.
        // Re-issuing the SAME click is safe: extra landed clicks only increment the
        // counter further, and `post > pre` still holds. We assert the click was
        // *dispatched as desktop scope* on the first attempt, and that it eventually
        // *lands* within the budget.
        let (post, first_text) = {
            let mut post = pre;
            let mut first_text = String::new();
            for attempt in 0..12 {
                let clicked = driver.call(
                    "click",
                    serde_json::json!({
                        "session": desktop_session, "scope": "desktop", "x": cx, "y": cy
                    }),
                );
                if attempt == 0 {
                    first_text = clicked.text().to_string();
                    assert!(
                        !clicked.is_error(),
                        "desktop-scope click errored: {}",
                        clicked.text()
                    );
                }
                std::thread::sleep(Duration::from_millis(500));
                post = desktop::counter(&snapshot(&mut driver, &window_session, pid, wid))
                    .unwrap_or(pre);
                if post > pre {
                    break;
                }
            }
            (post, first_text)
        };

        assert!(
            first_text.contains("on the desktop"),
            "click not reported as desktop-scope: {first_text}"
        );
        assert!(
            post > pre,
            "counter did not advance after window-less desktop clicks: pre={pre} post={post} \
         (the harness window never became clickable at ({cx},{cy}) within the retry budget)"
        );
        desktop::click_crop(&mut driver, &window_session, &desktop_session, pid, wid);
        Observation::delivered_with_fixture_state(Vec::new())
    });
}

#[test]
#[ignore]
fn desktop_scope_windowless_scroll_lands_on_control() {
    let cell_id = "linux-gtk3-desktop-scroll-px-foreground";
    let case = CaseSpec::delivered(
        cell_id,
        "gtk3",
        "gtk3",
        "scroll",
        Targeting::Px,
        Delivery::Foreground,
        Scope::Desktop,
        desktop_input_route(),
        vec![OracleKind::FixtureState],
    );
    execute_case(case, |evidence| {
        let mut driver =
            DaemonDriver::spawn_named(cell_id).expect("start source-built Linux driver");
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
            "could not foreground GTK3 fixture: {}",
            posture.text()
        );

        let mut snap = snapshot(&mut driver, &window_session, pid, wid);
        let deadline = Instant::now() + Duration::from_secs(8);
        let (x, y) = loop {
            if let Some(center) = element_center_containing(&snap, "scroll-tall-viewport") {
                break center;
            }
            assert!(
                Instant::now() < deadline,
                "visible GTK3 scroll target was not exposed in the AT-SPI tree"
            );
            std::thread::sleep(Duration::from_millis(300));
            snap = snapshot(&mut driver, &window_session, pid, wid);
        };
        // The fixture's outer scroller keeps every control reachable on a short
        // window. At niri's 1.5 scale smoke the window is 520 logical px tall
        // and the target lies below it, so scroll the outer scroller first.
        let mut target = (x, y);
        desktop_screenshot_on_niri(&mut driver, &desktop_session);
        for _ in 0..6 {
            let Some(bounds) = snap
                .structured()
                .get("window_bounds")
                .filter(|b| b.is_object())
            else {
                break;
            };
            let (bx, by, bw, bh) = (
                bounds["x"].as_i64().unwrap_or(0),
                bounds["y"].as_i64().unwrap_or(0),
                bounds["width"].as_i64().unwrap_or(0),
                bounds["height"].as_i64().unwrap_or(0),
            );
            if target.1 < by + bh - 16 {
                break;
            }
            // The root box's 12 px border at the right edge holds no control
            // that takes the wheel, so the outer scroller gets it.
            let outer = driver.call(
                "scroll",
                serde_json::json!({
                    "session": desktop_session, "scope": "desktop",
                    "x": bx + bw - 6, "y": by + bh / 2,
                    "direction": "down", "by": "line", "amount": 5
                }),
            );
            assert!(
                !outer.is_error(),
                "could not scroll the GTK3 scroll target into view: {}",
                outer.text()
            );
            std::thread::sleep(Duration::from_millis(300));
            snap = snapshot(&mut driver, &window_session, pid, wid);
            target = element_center_containing(&snap, "scroll-tall-viewport")
                .expect("GTK3 scroll target left the AT-SPI tree");
        }
        let (x, y) = target;
        let before = marker_value(&snap, "scroll_offset=").unwrap_or(0);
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
            "desktop scroll reported success but GTK3 scroll_offset did not change: \
             {before} -> {after}; response={}; raw={}",
            response.text(),
            response.raw
        );
        Observation::delivered_with_fixture_state(Vec::new())
    });
}

#[test]
#[ignore]
fn desktop_scope_hotkey_releases_modifiers() {
    let cell_id = "linux-gtk3-desktop-hotkey-px-foreground";
    let case = CaseSpec::delivered(
        cell_id,
        "gtk3",
        "gtk3",
        "hotkey",
        Targeting::Px,
        Delivery::Foreground,
        Scope::Desktop,
        desktop_input_route(),
        vec![OracleKind::FixtureState],
    );
    execute_case(case, |evidence| {
        let mut driver =
            DaemonDriver::spawn_named(cell_id).expect("start source-built Linux driver");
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
            "could not foreground GTK3 fixture: {}",
            posture.text()
        );
        std::thread::sleep(Duration::from_millis(300));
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
            let state = snapshot(&mut driver, &window_session, pid, wid);
            if marker_value(&state, "hotkeys=").unwrap_or(0) >= 1 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "GTK3 did not observe ctrl+shift+k: {}",
                hotkey.text()
            );
            std::thread::sleep(Duration::from_millis(100));
        }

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
            let state = snapshot(&mut driver, &window_session, pid, wid);
            if marker_value(&state, "key_presses=").unwrap_or(0) >= 1 {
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

/// Route for a modified desktop drag. X11 holds the modifier through XTest.
/// The nested cua-compositor lane reaches desktop drags as a wlroots session
/// does, through the Wayland desktop pointer: its socket has no drag command,
/// and its pointer commands carry no modifier state (its only modifier mask is
/// transient inside a hotkey).
fn desktop_drag_route(native_wayland: bool) -> DriverRoute {
    if native_wayland {
        match wayland_input_route() {
            DriverRoute::LinuxCuaCompositorInject => DriverRoute::LinuxWaylandVirtualPointer,
            route => route,
        }
    } else {
        DriverRoute::LinuxXTest
    }
}

/// X11 holds the modifier for the whole desktop drag and releases it after.
/// Native Wayland pointer routes cannot carry keyboard modifier state, so the
/// driver must refuse with the reason `modified_pointer_unavailable` before dispatch: the
/// fixture under the gesture sees no press, drag, or click, and a following
/// plain key still arrives unmodified.
#[test]
#[ignore]
fn desktop_scope_drag_holds_and_releases_modifier() {
    let cell_id = "linux-gtk3-desktop-drag-modifier-px-foreground";
    let native_wayland = platform_linux::wayland::is_wayland();
    let case = CaseSpec::delivered(
        cell_id,
        "gtk3",
        "gtk3",
        "drag",
        Targeting::Px,
        Delivery::Foreground,
        Scope::Desktop,
        desktop_drag_route(native_wayland),
        vec![OracleKind::FixtureState],
    );
    let case = if native_wayland {
        case.expecting_refusal(vec![RefusalCode::ForegroundUnavailable])
    } else {
        case
    };
    execute_case(case, |evidence| {
        let mut driver =
            DaemonDriver::spawn_named(cell_id).expect("start source-built Linux driver");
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
            "could not foreground GTK3 fixture: {}",
            posture.text()
        );
        std::thread::sleep(Duration::from_millis(300));

        let snap = snapshot(&mut driver, &window_session, pid, wid);
        let (x, y) = element_center_containing(&snap, "btn-clicktarget")
            .expect("GTK3 drag target frame not found");
        let before_keys = marker_value(&snap, "key_presses=").unwrap_or(0);
        let before_drags = marker_value(&snap, "drag_events=").unwrap_or(0);
        let before_clicks = marker_value(&snap, "clicks=").unwrap_or(0);
        driver.start_behavior_recording();
        let drag = driver.call(
            "drag",
            serde_json::json!({
                "session": desktop_session, "scope": "desktop",
                "from_x": x - 20, "from_y": y, "to_x": x + 20, "to_y": y,
                "duration_ms": 250, "steps": 8, "modifier": ["ctrl"]
            }),
        );

        let refusal = if native_wayland {
            assert!(
                drag.is_error(),
                "native Wayland accepted a modified desktop drag it cannot hold: {}",
                drag.text()
            );
            let code = drag.structured()["code"]
                .as_str()
                .and_then(RefusalCode::from_driver_code);
            assert_eq!(
                code,
                Some(RefusalCode::ForegroundUnavailable),
                "native Wayland returned the wrong refusal: {}; raw={}",
                drag.text(),
                drag.raw
            );
            assert_eq!(drag.structured()["reason"], "modified_pointer_unavailable");
            assert_eq!(drag.structured()["effect"], "refused");
            std::thread::sleep(Duration::from_millis(250));
            let after = snapshot(&mut driver, &window_session, pid, wid);
            assert_eq!(
                (
                    marker_value(&after, "drag_events=").unwrap_or(before_drags),
                    marker_value(&after, "clicks=").unwrap_or(before_clicks),
                    after.tree_text().contains("drag_modifier=none"),
                ),
                (before_drags, before_clicks, true),
                "refused modified drag reached the GTK3 fixture"
            );
            code
        } else {
            assert!(
                !drag.is_error(),
                "modified desktop drag failed: {}",
                drag.text()
            );
            let deadline = Instant::now() + Duration::from_secs(3);
            loop {
                let state = snapshot(&mut driver, &window_session, pid, wid);
                if state.tree_text().contains("drag_modifier=ctrl") {
                    break;
                }
                assert!(
                    Instant::now() < deadline,
                    "GTK3 did not observe ctrl during drag: {}",
                    drag.text()
                );
                std::thread::sleep(Duration::from_millis(100));
            }
            None
        };

        // Delivered or refused, no modifier may be left latched.
        let plain_key = driver.call(
            "press_key",
            serde_json::json!({"session": desktop_session, "scope": "desktop", "key": "f5"}),
        );
        assert!(
            !plain_key.is_error(),
            "post-drag plain F5 failed: {}",
            plain_key.text()
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let state = snapshot(&mut driver, &window_session, pid, wid);
            if marker_value(&state, "key_presses=").unwrap_or(before_keys) > before_keys {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "plain F5 did not match after modified drag; modifier may be latched"
            );
            std::thread::sleep(Duration::from_millis(100));
        }
        match refusal {
            Some(code) => Observation::refused(
                code,
                vec![OracleKind::FixtureState],
                "native Wayland refused the modified desktop drag before dispatch",
                Evidence::default(),
            ),
            None => Observation::delivered_with_fixture_state(Vec::new()),
        }
    });
}
