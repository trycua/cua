// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Integration test against the CuaTestHarness.SwiftUI Swift app.
//!
//! macOS equivalent of `harness_winui3_test.rs` — SwiftUI plays the same
//! role on macOS that WinUI3 plays on Windows: the modern declarative
//! UI hosting pattern with retained-mode AX exposed via a different
//! backend than the older AppKit one.
//!
//! Scenarios (see scenarios.json `swiftui` section):
//!   - counter   : SwiftUI Button increments State<Int>
//!   - text_body : Text with HARNESS_TEXT_MARKER_v1
//!   - text_input: TextField with mirror Text
//!   - popover   : .popover() — SwiftUI analogue of WinUI3 CommandBarFlyout
//!   - menu_button: Menu (AXMenuButton) whose items appear after the press
//!   - form_labels: grouped Form Toggle named only by AXTitleUIElement
//!
//! Run locally (after `libs/cua-driver/tests/fixtures/build/macos.sh`):
//!   cargo test --test harness_swiftui_test -- --ignored --nocapture

#![cfg(target_os = "macos")]

use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

// The shipped thresholds: how long the user must be idle, and how long a call
// waits for that before it returns `user_busy`.
use cua_driver_core::user_activity::{IDLE_THRESHOLD, WAIT_BOUND};
use cua_driver_testkit::ax::{element_index_by_id, has_id, looks_empty};
use cua_driver_testkit::e2e::{
    execute_case, native_background_case, native_foreground_case, native_readonly_case,
    recording_evidence, DriverRoute, Evidence, Observation, OracleKind, Targeting,
};
use cua_driver_testkit::observer::TargetWindow;
use cua_driver_testkit::sentinel::{
    last_hid_key_at, run_with_background_oracles, run_with_background_oracles_allowing_raise,
    run_with_user_activity,
};
use cua_driver_testkit::{harness_app, Driver, McpDriver, SimulatedUser, ToolResponse};

fn harness_exe() -> PathBuf {
    if let Ok(p) = std::env::var("HARNESS_SWIFTUI_APP") {
        let pb = PathBuf::from(p).join("Contents/MacOS/CuaTestHarness.SwiftUI");
        if pb.exists() {
            return pb;
        }
    }
    harness_app(
        "harness-swiftui",
        "CuaTestHarness.SwiftUI.app/Contents/MacOS/CuaTestHarness.SwiftUI",
    )
}

struct Harness {
    _app: Child,
    pid: u32,
}

impl Harness {
    fn launch() -> Self {
        let exe = harness_exe();
        assert!(exe.exists(), "required SwiftUI harness is missing: {exe:?}");
        let app = Command::new(&exe)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap_or_else(|error| panic!("launch SwiftUI harness {exe:?}: {error}"));
        let pid = app.id();
        std::thread::sleep(Duration::from_millis(900));
        Self { _app: app, pid }
    }
}

impl Drop for Harness {
    fn drop(&mut self) {
        let _ = self._app.kill();
        let _ = self._app.wait();
        std::thread::sleep(Duration::from_millis(200));
    }
}

fn snapshot_elements(driver: &mut McpDriver, pid: u32, window_id: u64) -> ToolResponse {
    driver.call(
        "get_window_state",
        serde_json::json!({
            "pid": pid as i64,
            "window_id": window_id,
            "capture_mode": "ax"
        }),
    )
}

fn run_case(
    case: cua_driver_testkit::e2e::CaseSpec,
    test: impl FnOnce(u32, u64, &mut McpDriver) -> Observation,
) {
    let cell_id = case.cell_id.clone();
    let delivery = case.delivery;
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_macos_daemon_proxy_named(&cell_id)
            .expect("start installed macOS daemon proxy");
        *evidence = recording_evidence(driver.recording_dir());
        let harness = Harness::launch();
        let (wid, _) = driver
            .find_window(harness.pid as i64, "CuaTestHarness SwiftUI")
            .expect("SwiftUI main window not found");
        if delivery != cua_driver_testkit::e2e::Delivery::Background {
            driver.start_behavior_recording();
        }
        test(harness.pid, wid, &mut driver)
    });
}

fn run_foreground_case(action: &str, test: impl FnOnce(u32, u64, &mut McpDriver)) {
    run_case(
        native_foreground_case("swiftui", action, Targeting::Ax, DriverRoute::MacosAxAction),
        |pid, wid, driver| {
            test(pid, wid, driver);
            Observation::delivered_with_fixture_state(Vec::new())
        },
    );
}

fn run_background_case(
    action: &str,
    route: DriverRoute,
    test: impl FnOnce(u32, u64, &mut McpDriver),
) {
    run_case(
        native_background_case("swiftui", action, Targeting::Ax, route),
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
fn harness_swiftui_smoke() {
    run_case(
        native_readonly_case(
            "swiftui",
            "ax_tree",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        ),
        |pid, wid, driver| {
            let snap = snapshot_elements(driver, pid, wid);
            assert!(
                !looks_empty(snap.tree_text()),
                "required SwiftUI AX tree is empty"
            );
            let text = snap.tree_text();
            println!("snapshot:\n{text}");

            // SwiftUI Text views render as AXStaticText leaves and don't propagate
            // accessibilityIdentifier into the AX tree's identifier slot (same
            // quirk as AppKit's NSTextField label mode + WPF's TextBlock). Assert
            // on text content for labels, AX-id only for actionable controls.
            for aid in [
                "btn-increment",
                "btn-reset",
                "txt-input",
                "btn-open-popover",
                "btn-exit",
            ] {
                assert!(
                    has_id(snap.tree_text(), aid),
                    "missing AX identifier {aid} in SwiftUI snapshot"
                );
            }

            assert!(
                text.contains("HARNESS_TEXT_MARKER_v1"),
                "text_body marker not in SwiftUI snapshot"
            );
            Observation::delivered(vec![OracleKind::AxState], Evidence::default())
        },
    );
}

#[test]
#[ignore]
fn harness_swiftui_verify_state() {
    run_case(
        native_readonly_case(
            "swiftui",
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
                "SwiftUI verify_state failed: {}",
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

/// A grouped Form Toggle names its checkbox only through AXTitleUIElement
/// (#6697): the row, `elements[].label`, `query` and a run_steps name lookup
/// all read that label.
#[test]
#[ignore]
fn harness_swiftui_form_toggle_label() {
    run_case(
        native_readonly_case(
            "swiftui",
            "form_toggle_label",
            Targeting::Ax,
            DriverRoute::AxRead,
            vec![OracleKind::AxState],
        ),
        |pid, wid, driver| {
            let snap = driver.call(
                "get_window_state",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "query": "Launch at login",
                    "tree_format": "both",
                    "include_screenshot": false,
                    "timeout_ms": 10_000,
                    "max_elements": 1_000
                }),
            );
            assert!(
                snap.tree_text().contains("AXCheckBox \"Launch at login\""),
                "form toggle row is unlabelled:\n{}",
                snap.tree_text()
            );
            let labelled = snap.structured()["elements"]
                .as_array()
                .into_iter()
                .flatten()
                .any(|e| e["role"] == "AXCheckBox" && e["label"] == "Launch at login");
            assert!(
                labelled,
                "no AXCheckBox element labelled \"Launch at login\": {}",
                snap.structured()["elements"]
            );

            let found = driver.call(
                "run_steps",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "steps": [{"wait_for": {"role": "checkbox", "name": "Launch at login"}}]
                }),
            );
            assert!(
                !found.is_error(),
                "run_steps could not find the form toggle by name: {}",
                found.text()
            );
            Observation::delivered(vec![OracleKind::AxState], Evidence::default())
        },
    );
}

#[test]
#[ignore]
fn harness_swiftui_counter_background() {
    run_background_case(
        "left_click",
        DriverRoute::MacosAxAction,
        |pid, wid, driver| {
            let pre = snapshot_elements(driver, pid, wid);
            assert!(pre.tree_text().contains("counter=0"));
            let index = element_index_by_id(pre.tree_text(), "btn-increment")
                .expect("btn-increment element_index not found");
            let response = driver.call(
                "click",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": pre.element_token(index),
                    "action": "press",
                    "delivery_mode": "background"
                }),
            );
            assert!(
                !response.is_error(),
                "SwiftUI counter click failed: {}",
                response.text()
            );
            std::thread::sleep(Duration::from_millis(200));
            assert!(
                snapshot_elements(driver, pid, wid)
                    .tree_text()
                    .contains("counter=1"),
                "SwiftUI background AX click did not advance counter"
            );
        },
    );
}

#[test]
#[ignore]
fn harness_swiftui_set_value_background() {
    run_background_case(
        "set_value",
        DriverRoute::MacosAxValue,
        |pid, wid, driver| {
            let pre = snapshot_elements(driver, pid, wid);
            let index = element_index_by_id(pre.tree_text(), "txt-input")
                .expect("txt-input element_index not found");
            let response = driver.call(
                "set_value",
                serde_json::json!({
                    "pid": pid as i64,
                    "window_id": wid,
                    "element_token": pre.element_token(index),
                    "value": "swiftui-cua"
                }),
            );
            assert!(
                !response.is_error(),
                "SwiftUI set_value failed: {}",
                response.text()
            );
            std::thread::sleep(Duration::from_millis(200));
            assert!(
                snapshot_elements(driver, pid, wid)
                    .tree_text()
                    .contains("swiftui-cua"),
                "SwiftUI background AX value did not reach the field"
            );
        },
    );
}

/// The longest a background press on a SwiftUI `Menu` may leave its window above
/// the user's window. Opening a menu in an app that is not frontmost makes
/// WindowServer order the menu's window group to the front; the key-focus guard
/// puts the user's window back on its next 20 ms order poll
/// (`ORDER_POLL` in `key_focus_guard.rs`), so the raise is a frame or two. 100 ms
/// is that poll plus the restore and this sampler's own period, and far below a
/// raise that is never put back, which still fails the z-order oracle. Only this
/// AXMenuButton cell tolerates a raise at all; every other cell tolerates none.
/// The measured duration of each run is printed as `[testkit] z-order: ...`.
const MENU_RAISE_ALLOWANCE: Duration = Duration::from_millis(100);

fn press_menu_button(
    driver: &mut McpDriver,
    pid: u32,
    wid: u64,
    token: &str,
    background: bool,
) -> ToolResponse {
    let mut args = serde_json::json!({
        "pid": pid as i64,
        "window_id": wid,
        "element_token": token,
        "action": "press",
    });
    if background {
        args["delivery_mode"] = serde_json::json!("background");
    }
    driver.call("click", args)
}

fn menu_create_token(driver: &mut McpDriver, pid: u32, wid: u64) -> String {
    let pre = snapshot_elements(driver, pid, wid);
    assert!(
        !pre.tree_text().contains("New Item"),
        "menu item present before the menu opened"
    );
    let index = element_index_by_id(pre.tree_text(), "menu-create")
        .expect("menu-create element_index not found");
    pre.element_token(index).to_owned()
}

fn assert_menu_opened(driver: &mut McpDriver, pid: u32, wid: u64, response: &ToolResponse) {
    assert!(
        !response.is_error(),
        "SwiftUI menu button press failed: {}",
        response.text()
    );
    assert_eq!(
        response.structured()["effect"],
        "confirmed",
        "menu press did not observe its menu: {}",
        response.text()
    );
    assert!(
        snapshot_elements(driver, pid, wid)
            .tree_text()
            .contains("New Item"),
        "SwiftUI menu items absent from the snapshot taken right after the press"
    );
}

/// #6082: a background press on a SwiftUI `Menu` (AXMenuButton) while the
/// foreground sentinel covers the fixture opens its menu (a menu button has no
/// `set_value` route, so refusing it would leave the agent unable to use it),
/// and returns once the menu is in the AX tree, so a snapshot taken right after
/// it finds the items without a caller-side sleep. The menu's window group
/// rises over the sentinel for a frame before the key-focus guard puts it back:
/// the z-order oracle allows that for [`MENU_RAISE_ALLOWANCE`] and no longer,
/// the focus oracle requires the sentinel to end with key focus, and no input
/// may reach the sentinel. The user being idle here, the press is not deferred.
#[test]
#[ignore]
fn harness_swiftui_menu_button_background() {
    run_case(
        native_background_case(
            "swiftui",
            "menu_open",
            Targeting::Ax,
            DriverRoute::MacosAxAction,
        ),
        |pid, wid, driver| {
            let (_, passed) = run_with_background_oracles_allowing_raise(
                driver,
                TargetWindow {
                    pid,
                    native_id: wid,
                },
                MENU_RAISE_ALLOWANCE,
                |driver| {
                    let token = menu_create_token(driver, pid, wid);
                    let response = press_menu_button(driver, pid, wid, &token, true);
                    assert_menu_opened(driver, pid, wid, &response);
                },
            )
            .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
            Observation::delivered_with_fixture_state(passed)
        },
    );
}

/// The cell for a test that plays the user: it sends real key input to the
/// foreground window, so only the native desktop is judged (focus and z-order).
fn user_activity_case(action: &str) -> cua_driver_testkit::e2e::CaseSpec {
    let mut case =
        native_background_case("swiftui", action, Targeting::Ax, DriverRoute::MacosAxAction);
    case.oracles = vec![
        OracleKind::FixtureState,
        OracleKind::Focus,
        OracleKind::ZOrder,
    ];
    case
}

/// A real key press at the HID layer, sent to whatever is frontmost (the
/// sentinel) by the simulated user: a second instance of the installed app, not
/// the daemon under test. The driver's user gate does not count events its own
/// process posted as the user's, so a user played through the daemon under test
/// would be invisible to it. The test process cannot post input itself (only the
/// installed app is granted that), so the second instance's desktop-scope route
/// posts at the HID tap in its own process. Returns the thread that sends it
/// and, once the press is in the HID system state, when it happened (read back
/// from that state, so no assertion depends on the call's latency).
fn user_presses_a_key(user: &SimulatedUser) -> (std::thread::JoinHandle<()>, std::time::Instant) {
    // Unrecorded: the user's keyboard is not a trajectory the report should expect.
    let mut keyboard = user.hands();
    let keyboard = std::thread::spawn(move || {
        let key = keyboard.call(
            "press_key",
            serde_json::json!({ "scope": "desktop", "key": "a" }),
        );
        assert!(
            !key.is_error(),
            "the user's key press failed: {}",
            key.text()
        );
    });
    let waiting_since = std::time::Instant::now();
    loop {
        if let Some(at) = last_hid_key_at().filter(|at| at.elapsed() < Duration::from_millis(100)) {
            return (keyboard, at);
        }
        assert!(
            waiting_since.elapsed() < Duration::from_secs(10),
            "the simulated user's key press never reached the HID system state"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The user-activity guard, idle case: the user pressed a key just before the
/// agent presses a menu button in the background. The press must not raise
/// anything over the user while their input is fresh. It waits for them to be
/// idle for [`IDLE_THRESHOLD`] and then opens the menu. Nothing starts to rise
/// before the threshold has passed since the key press, and the call does not
/// return before it either (the second assertion needs no window sampling and
/// is what fails when the guard is removed).
#[test]
#[ignore]
fn harness_swiftui_menu_button_waits_for_the_user_to_go_idle() {
    run_case(
        user_activity_case("menu_open_after_user_input"),
        |pid, wid, driver| {
            let target = TargetWindow {
                pid,
                native_id: wid,
            };
            let slack = Duration::from_millis(30);
            // The user's hardware is not the daemon under test (see `user_presses_a_key`).
            let user = SimulatedUser::start();
            let (typed_at, passed, raises) =
                run_with_user_activity(driver, target, MENU_RAISE_ALLOWANCE, |driver, _user| {
                    let token = menu_create_token(driver, pid, wid);
                    let (keyboard, typed_at) = user_presses_a_key(&user);
                    assert!(
                        typed_at.elapsed() < Duration::from_millis(400),
                        "the premise failed: the press began {:?} after the user's key, not while \
                         their input was fresh",
                        typed_at.elapsed()
                    );
                    let response = press_menu_button(driver, pid, wid, &token, true);
                    let returned = std::time::Instant::now();
                    keyboard.join().expect("the user's keyboard thread");
                    assert_menu_opened(driver, pid, wid, &response);
                    assert!(
                        returned.duration_since(typed_at) + slack >= IDLE_THRESHOLD,
                        "the press returned {:?} after the user's key, inside the {:?} the user \
                         needs to be idle: {}",
                        returned.duration_since(typed_at),
                        IDLE_THRESHOLD,
                        response.raw
                    );
                    typed_at
                })
                .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
            for raise in &raises {
                assert!(
                    raise.began + slack >= typed_at + IDLE_THRESHOLD,
                    "the window rose over the user {:?} after their key press, inside the \
                     {IDLE_THRESHOLD:?} idle threshold",
                    raise.began.duration_since(typed_at)
                );
            }
            Observation::delivered_with_fixture_state(passed)
        },
    );
}

/// The user-activity guard, busy case: the user keeps typing for longer than
/// the driver waits. Nothing may rise over their window while they type. The
/// installed daemon serializes physical input calls, so here the press queues
/// behind the typing call and reaches the guard once the user has stopped; the
/// two outcomes are then a press that is deferred until the user has been idle
/// and succeeds, or the exact retryable `user_busy`, and both are checked. The
/// `user_busy` result itself is owned by the `user_activity` unit tests and the
/// no-model gesture control (it cannot be produced here without a user who
/// types without holding the daemon's input lane).
#[test]
#[ignore]
fn harness_swiftui_menu_button_never_rises_while_the_user_types() {
    run_case(
        user_activity_case("menu_open_while_typing"),
        |pid, wid, driver| {
            use std::sync::atomic::{AtomicBool, Ordering};
            use std::sync::{Arc, Mutex};
            let target = TargetWindow {
                pid,
                native_id: wid,
            };
            let slack = Duration::from_millis(30);
            // The user's hardware is not the daemon under test (see `user_presses_a_key`).
            let user = SimulatedUser::start();
            // Longer than the press can wait (the bound) plus the idle threshold, with room
            // for the typing to start late.
            let typing_for = WAIT_BOUND + IDLE_THRESHOLD + Duration::from_secs(5);
            let (last_key, passed, raises) =
                run_with_user_activity(driver, target, MENU_RAISE_ALLOWANCE, |driver, _user| {
                    let token = menu_create_token(driver, pid, wid);
                    let typing = Arc::new(AtomicBool::new(false));
                    let last_key = Arc::new(Mutex::new(std::time::Instant::now()));
                    // One desktop-scope type_text with a paced key every 200 ms
                    // (its maximum delay) for longer than the driver waits: a
                    // user typing steadily, with no gap near the idle threshold.
                    let text = "x".repeat((typing_for.as_millis() / 200) as usize);
                    let mut keyboard = user.hands();
                    let typist = {
                        let (typing, last_key) = (Arc::clone(&typing), Arc::clone(&last_key));
                        std::thread::spawn(move || {
                            typing.store(true, Ordering::Release);
                            let typed = keyboard.call(
                                "type_text",
                                serde_json::json!({
                                    "scope": "desktop",
                                    "text": text,
                                    "delay_ms": 200
                                }),
                            );
                            assert!(
                                !typed.is_error(),
                                "the user's typing failed: {}",
                                typed.text()
                            );
                            *last_key.lock().unwrap() = last_hid_key_at()
                                .expect("typing did not reach the HID system state");
                        })
                    };
                    while !typing.load(Ordering::Acquire) {
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    // The typing starts after the proxy call's own latency: wait
                    // until the HID system state shows keys arriving, so the
                    // press is made against a user who is already typing. (A
                    // press made before the first key finds an idle user and
                    // goes ahead, as it should.)
                    let waiting_since = std::time::Instant::now();
                    while !last_hid_key_at()
                        .is_some_and(|last| last.elapsed() < Duration::from_millis(300))
                    {
                        assert!(
                            waiting_since.elapsed() < Duration::from_secs(10),
                            "the simulated user's typing never reached the HID system state"
                        );
                        std::thread::sleep(Duration::from_millis(20));
                    }
                    let asked = std::time::Instant::now();
                    let first = press_menu_button(driver, pid, wid, &token, true);
                    let answered = asked.elapsed();
                    if first.is_error() {
                        let data = first.structured();
                        assert_eq!(data["code"], "user_busy", "{}", first.raw);
                        assert_eq!(data["retryable"], true, "{}", first.raw);
                        assert!(
                            !snapshot_elements(driver, pid, wid)
                                .tree_text()
                                .contains("New Item"),
                            "a user_busy press opened the menu anyway: {}",
                            first.raw
                        );
                        typist.join().expect("typist thread");
                        // The user has stopped; the same press now goes through. The
                        // check above read the window again, which retired the old
                        // token, so the retry takes a fresh one.
                        std::thread::sleep(IDLE_THRESHOLD + Duration::from_millis(100));
                        let token = menu_create_token(driver, pid, wid);
                        let retry = press_menu_button(driver, pid, wid, &token, true);
                        assert_menu_opened(driver, pid, wid, &retry);
                    } else {
                        eprintln!(
                            "[testkit] the press returned after {answered:?}, {:?} after the last key",
                            last_hid_key_at().map(|at| at.elapsed())
                        );
                        assert_menu_opened(driver, pid, wid, &first);
                        typist.join().expect("typist thread");
                    }
                    let last = *last_key.lock().unwrap();
                    last
                })
                .unwrap_or_else(|error| panic!("background desktop contract failed: {error}"));
            // Nothing rose while the user was typing: every raise began after
            // their last key press plus the idle threshold.
            for raise in &raises {
                assert!(
                    raise.began + slack >= last_key + IDLE_THRESHOLD,
                    "the window rose over the user while they were still typing (last key \
                     {:?} before the raise)",
                    raise.began.duration_since(last_key)
                );
            }
            Observation::delivered_with_fixture_state(passed)
        },
    );
}

/// Popover activation: click the trigger and verify fixture-owned state changes.
/// Transient-window AX discovery is observed separately so it cannot hide a
/// correctly delivered action.
#[test]
#[ignore]
fn harness_swiftui_popover_foreground() {
    run_foreground_case("popover_open", |pid, wid, driver| {
        let snap_pre = snapshot_elements(driver, pid, wid);
        assert!(
            !looks_empty(snap_pre.tree_text()),
            "required SwiftUI AX tree is empty"
        );
        // Verify popover body is NOT yet in the tree.
        let pre_text = snap_pre.tree_text().to_owned();
        assert!(
            !pre_text.contains("POPOVER_MARKER_v1"),
            "popover body unexpectedly present BEFORE open"
        );
        assert!(
            pre_text.contains("popover_open=false"),
            "popover state was not false before open"
        );

        let trigger_idx = element_index_by_id(snap_pre.tree_text(), "btn-open-popover")
            .expect("popover trigger not found");
        let click = driver.call(
            "click",
            serde_json::json!({
                "pid": pid as i64,
                "window_id": wid,
                "element_token": snap_pre.element_token(trigger_idx),
                "action": "press",
                "delivery_mode": "foreground"
            }),
        );
        assert!(
            !click.is_error(),
            "SwiftUI popover click failed: {}",
            click.text()
        );
        println!("popover trigger click: {}", click.text());

        // First prove the button action reached SwiftUI's state independently
        // of whether AX can enumerate the transient panel.
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut state_open = false;
        let mut found_marker = false;
        while !state_open && std::time::Instant::now() < deadline {
            let owner = snapshot_elements(driver, pid, wid);
            state_open = owner.tree_text().contains("popover_open=true");
            found_marker = owner.tree_text().contains("POPOVER_MARKER_v1");
            let resp = driver.call("list_windows", serde_json::json!({ "pid": pid as i64 }));
            if let Some(wins) = resp.structured()["windows"].as_array() {
                for w in wins {
                    if let Some(other_wid) = w["window_id"].as_u64() {
                        if other_wid == wid {
                            continue;
                        }
                        let s = snapshot_elements(driver, pid, other_wid);
                        if s.tree_text().contains("POPOVER_MARKER_v1") {
                            found_marker = true;
                            break;
                        }
                    }
                }
            }
            if !state_open {
                std::thread::sleep(Duration::from_millis(100));
            }
        }
        assert!(state_open, "popover trigger did not change fixture state");
        if !found_marker {
            eprintln!(
                "SwiftUI popover opened, but its transient panel remains absent from targeted AX enumeration"
            );
        }
    });
}
