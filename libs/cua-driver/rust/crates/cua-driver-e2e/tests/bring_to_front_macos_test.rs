// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Exact-window certification for macOS `bring_to_front`, and for `click`
//! `verify_hit` (#6031), which fronts the same exact window before its hit
//! test.
//!
//! The assertions deliberately do not consume cua-driver's `list_windows` or
//! internal verifier. System Events independently reports the frontmost process
//! and AX focused window, while a direct CoreGraphics query provides the
//! WindowServer front-to-back order.
//!
//! Run with:
//! `cargo test -p cua-driver-e2e --test bring_to_front_macos_test -- --ignored --nocapture --test-threads=1`

#![cfg(target_os = "macos")]

use std::collections::HashMap;
use std::ffi::c_void;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use core_foundation::{
    array::{CFArray, CFArrayRef},
    base::{CFGetTypeID, CFTypeRef, TCFType},
    boolean::CFBoolean,
    dictionary::CFDictionary,
    number::CFNumber,
    string::CFString,
};
use cua_driver_testkit::{harness_app, Driver, McpDriver};

const MAIN_TITLE: &str = "CuaTestHarness AppKit";
const SECONDARY_TITLE: &str = "CuaTestHarness AppKit Secondary";
const OCCLUDER_TITLE: &str = "CuaTestHarness SwiftUI";
const FLOATING_TITLE: &str = "CuaTestHarness AppKit Floating";
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
}

#[derive(Debug, Clone)]
struct OracleWindow {
    id: u32,
    pid: u32,
    layer: i32,
}

struct Fixture {
    pid: u32,
    report: tempfile::NamedTempFile,
}

struct Occluder {
    pid: u32,
}

fn harness_exe() -> std::path::PathBuf {
    std::env::var("HARNESS_APPKIT_APP")
        .map(std::path::PathBuf::from)
        .ok()
        .filter(|path| path.exists())
        .unwrap_or_else(|| harness_app("harness-appkit", "CuaTestHarness.AppKit.app"))
        .join("Contents/MacOS/CuaTestHarness.AppKit")
}

fn occluder_exe() -> std::path::PathBuf {
    std::env::var("HARNESS_SWIFTUI_APP")
        .map(std::path::PathBuf::from)
        .ok()
        .filter(|path| path.exists())
        .unwrap_or_else(|| harness_app("harness-swiftui", "CuaTestHarness.SwiftUI.app"))
        .join("Contents/MacOS/CuaTestHarness.SwiftUI")
}

fn launch(driver: &mut McpDriver, mode: Option<&str>) -> Fixture {
    launch_with_env(driver, mode, &[])
}

fn launch_with_env(driver: &mut McpDriver, mode: Option<&str>, env: &[(&str, &str)]) -> Fixture {
    let exe = harness_exe();
    assert!(exe.exists(), "required AppKit harness missing at {exe:?}");
    let report = tempfile::NamedTempFile::new().expect("create AppKit window report");
    let mut command = Command::new(exe);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    command.env("CUA_HARNESS_WINDOW_REPORT", report.path());
    if let Some(mode) = mode {
        command.env("CUA_HARNESS_BRING_TO_FRONT_MODE", mode);
    }
    command.envs(env.iter().copied());
    let child = cua_driver_testkit::spawn_in_job(&mut command).expect("launch AppKit harness");
    let pid = child.id();
    driver.reaper().push(child);
    Fixture { pid, report }
}

fn launch_occluder(driver: &mut McpDriver) -> Occluder {
    let exe = occluder_exe();
    assert!(
        exe.exists(),
        "required distinct-bundle SwiftUI occluder missing at {exe:?}"
    );
    let mut command = Command::new(exe);
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let child = cua_driver_testkit::spawn_in_job(&mut command)
        .expect("launch SwiftUI occluder in the test job");
    let pid = child.id();
    driver.reaper().push(child);
    Occluder { pid }
}

fn wait_for_ordinary_window(pid: u32) -> u32 {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        if let Some(window) = cg_windows()
            .into_iter()
            .find(|window| window.pid == pid && window.layer == 0)
        {
            return window.id;
        }
        assert!(
            Instant::now() < deadline,
            "ordinary window for pid {pid} did not appear"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_for_window_ids(fixture: &Fixture, names: &[&str]) -> HashMap<String, u32> {
    let deadline = Instant::now() + Duration::from_secs(12);
    loop {
        let report = std::fs::read_to_string(fixture.report.path()).unwrap_or_default();
        let ids: HashMap<String, u32> = report
            .lines()
            .filter_map(|line| line.split_once('='))
            .filter_map(|(name, id)| id.parse().ok().map(|id| (name.to_owned(), id)))
            .collect();
        let windows = cg_windows();
        if names.iter().all(|name| {
            ids.get(*name).is_some_and(|id| {
                windows
                    .iter()
                    .any(|window| window.pid == fixture.pid && window.id == *id)
            })
        }) {
            return ids;
        }
        assert!(
            Instant::now() < deadline,
            "windows {names:?} for pid {} did not appear; report={report:?}; observed={windows:?}",
            fixture.pid
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn cg_windows() -> Vec<OracleWindow> {
    // On-screen only | exclude desktop elements. CoreGraphics returns front to back.
    let raw = unsafe { CGWindowListCopyWindowInfo(1 | 16, 0) };
    assert!(!raw.is_null(), "CGWindowListCopyWindowInfo returned null");
    let array: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw) };
    let mut windows = Vec::new();
    for item in array.iter() {
        let item = *item;
        if unsafe { CFGetTypeID(item) } != CFDictionary::<*const c_void, *const c_void>::type_id() {
            continue;
        }
        let dictionary: CFDictionary<*const c_void, *const c_void> =
            unsafe { CFDictionary::wrap_under_get_rule(item as _) };
        let number = |key: &str| -> i64 {
            let key = CFString::new(key);
            dictionary
                .find(key.as_concrete_TypeRef() as *const c_void)
                .and_then(|value| unsafe {
                    let value = *value;
                    (CFGetTypeID(value) == CFNumber::type_id())
                        .then(|| CFNumber::wrap_under_get_rule(value as _).to_i64())
                        .flatten()
                })
                .unwrap_or_default()
        };
        let on_screen = {
            let key = CFString::new("kCGWindowIsOnscreen");
            dictionary
                .find(key.as_concrete_TypeRef() as *const c_void)
                .is_some_and(|value| unsafe {
                    let value = *value;
                    CFGetTypeID(value) == CFBoolean::type_id()
                        && bool::from(CFBoolean::wrap_under_get_rule(value as _))
                })
        };
        if on_screen {
            windows.push(OracleWindow {
                id: number("kCGWindowNumber") as u32,
                pid: number("kCGWindowOwnerPID") as u32,
                layer: number("kCGWindowLayer") as i32,
            });
        }
    }
    windows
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
        .expect("frontmost oracle pid")
}

fn focused_window_title(pid: u32) -> String {
    let script = format!(
        "tell application \"System Events\" to tell (first process whose unix id is {pid}) to get name of value of attribute \"AXFocusedWindow\""
    );
    let output = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .expect("query AX focused window");
    assert!(
        output.status.success(),
        "focused-window oracle failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

fn activate_and_raise(pid: u32, title: &str) {
    let script = format!(
        "tell application \"System Events\" to tell (first process whose unix id is {pid})\nset frontmost to true\nperform action \"AXRaise\" of window \"{title}\"\nend tell"
    );
    let output = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .expect("activate fixture window");
    assert!(
        output.status.success(),
        "fixture activation failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    std::thread::sleep(Duration::from_millis(250));
}

fn layer_zero_front() -> OracleWindow {
    cg_windows()
        .into_iter()
        .find(|window| window.layer == 0)
        .expect("at least one ordinary on-screen window")
}

#[test]
#[ignore]
fn exact_secondary_window_is_verified_and_prior_app_can_recover_focus() {
    let mut driver = McpDriver::spawn_macos_daemon_proxy_named("macos-bring-to-front-exact")
        .expect("start installed macOS daemon proxy");
    let target = launch(&mut driver, Some("two-windows"));
    let target_windows = wait_for_window_ids(&target, &["main", "secondary"]);
    let secondary = target_windows["secondary"];
    // Use a distinct bundle identity for the prior app. Raw-launching a second
    // copy of the AppKit fixture lets AX and WindowServer select that process's
    // window while NSWorkspace continues to report the other same-bundle
    // instance as frontmost, which is not representative app recovery.
    let occluder = launch_occluder(&mut driver);
    let occluder_main = wait_for_ordinary_window(occluder.pid);

    activate_and_raise(target.pid, MAIN_TITLE);
    activate_and_raise(occluder.pid, OCCLUDER_TITLE);
    assert_ne!(
        layer_zero_front().id,
        secondary,
        "precondition: secondary already frontmost"
    );

    let result = driver.call(
        "bring_to_front",
        serde_json::json!({"pid": target.pid, "window_id": secondary}),
    );
    assert!(
        !result.is_error(),
        "exact bring_to_front failed: {}; raw={}",
        result.text(),
        result.raw
    );
    assert_eq!(result.structured()["activated"], true);
    assert_eq!(result.structured()["process_activated"], true);
    assert_eq!(result.structured()["exact_window_effect"]["verified"], true);
    assert_eq!(
        frontmost_pid(),
        target.pid,
        "independent frontmost-process oracle"
    );
    assert_eq!(
        focused_window_title(target.pid),
        SECONDARY_TITLE,
        "independent AX key-window oracle"
    );
    assert_eq!(
        layer_zero_front().id,
        secondary,
        "independent CGWindow z-order oracle"
    );

    assert_ne!(focused_window_title(target.pid), MAIN_TITLE);

    let repeated = driver.call(
        "bring_to_front",
        serde_json::json!({"pid": target.pid, "window_id": secondary}),
    );
    assert!(
        !repeated.is_error(),
        "repeated exact bring_to_front failed: {}; raw={}",
        repeated.text(),
        repeated.raw
    );
    assert_eq!(repeated.structured()["path"], "already_front");
    assert_eq!(repeated.structured()["activated"], true);
    assert_eq!(layer_zero_front().id, secondary);

    let recovered = driver.call(
        "bring_to_front",
        serde_json::json!({"pid": occluder.pid, "window_id": occluder_main}),
    );
    assert!(
        !recovered.is_error(),
        "prior app recovery failed: {}",
        recovered.text()
    );
    assert_eq!(frontmost_pid(), occluder.pid);
    assert_eq!(layer_zero_front().id, occluder_main);
}

#[test]
#[ignore]
fn modal_sheet_never_yields_false_parent_success() {
    let mut driver = McpDriver::spawn_macos_daemon_proxy_named("macos-bring-to-front-sheet")
        .expect("start installed macOS daemon proxy");
    let target = launch(&mut driver, Some("sheet"));
    let windows = wait_for_window_ids(&target, &["main", "secondary", "sheet"]);
    // wait_for_window_ids has already seen the sheet in CoreGraphics, so the
    // refusal cannot come from a fixture that never presented one.
    let parent = windows["main"];
    let result = driver.call(
        "bring_to_front",
        serde_json::json!({"pid": target.pid, "window_id": parent}),
    );
    assert!(
        result.is_error(),
        "modal parent falsely reported success: {}",
        result.raw
    );
    assert_eq!(
        result.structured()["code"],
        "bring_to_front_exact_window_unverified",
        "{}",
        result.raw
    );
    assert_eq!(result.structured()["activated"], false);
    assert_ne!(focused_window_title(target.pid), MAIN_TITLE);
}

/// The sheet's text field value, read through System Events. `Err` carries
/// the oracle's error while the sheet is not readable yet.
fn sheet_field_value(pid: u32) -> Result<String, String> {
    let script = format!(
        "tell application \"System Events\" to tell (first process whose unix id is {pid}) to get value of text field 1 of sheet 1 of window \"{MAIN_TITLE}\""
    );
    let output = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .expect("query sheet field");
    if output.status.success() {
        Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
    } else {
        Err(String::from_utf8_lossy(&output.stderr).trim().to_owned())
    }
}

fn wait_for_sheet_field(pid: u32, expected: &str, context: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let value = sheet_field_value(pid);
        if value.as_deref() == Ok(expected) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "{context}: sheet field is {value:?}, expected {expected:?}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// Keys addressed to a sheet's own id and to its parent's id both reach the
/// sheet's focused field, and a snapshot of the sheet's id holds only the
/// sheet, while the parent's snapshot holds both (Finder's Go to Folder).
#[test]
#[ignore]
fn sheet_and_parent_ids_both_reach_the_sheet_and_the_sheet_snapshot_is_isolated() {
    let mut driver = McpDriver::spawn_macos_daemon_proxy_named("macos-sheet-input")
        .expect("start installed macOS daemon proxy");
    let target = launch(&mut driver, Some("sheet-input"));
    let windows = wait_for_window_ids(&target, &["main", "sheet"]);
    let (parent, sheet) = (windows["main"], windows["sheet"]);
    wait_for_sheet_field(target.pid, "", "sheet before input");

    let mut typed = String::new();
    for (window_id, text) in [(sheet, "sheet"), (parent, "parent")] {
        let result = driver.call(
            "type_text",
            serde_json::json!({
                "pid": target.pid, "window_id": window_id, "text": text,
                "delivery_mode": "background",
            }),
        );
        assert!(
            !result.is_error(),
            "keys to window {window_id}: {}",
            result.raw
        );
        typed.push_str(text);
        wait_for_sheet_field(target.pid, &typed, &format!("keys to window {window_id}"));
    }
    for window_id in [sheet, parent] {
        let result = driver.call(
            "press_key",
            serde_json::json!({"pid": target.pid, "window_id": window_id, "key": "delete"}),
        );
        assert!(
            !result.is_error(),
            "press_key to window {window_id}: {}",
            result.raw
        );
        typed.pop();
        wait_for_sheet_field(
            target.pid,
            &typed,
            &format!("press_key to window {window_id}"),
        );
    }

    let state = |window_id: u32, driver: &mut McpDriver| {
        let state = driver.call(
            "get_window_state",
            serde_json::json!({"pid": target.pid, "window_id": window_id, "tree_format": "both"}),
        );
        assert!(
            !state.is_error(),
            "get_window_state {window_id}: {}",
            state.raw
        );
        state.structured().clone()
    };
    let sheet_state = state(sheet, &mut driver);
    let sheet_tree = sheet_state["tree_markdown"]
        .as_str()
        .expect("tree_markdown");
    assert!(sheet_tree.contains("txt-sheet"), "{sheet_tree}");
    assert!(
        !sheet_tree.contains("btn-increment") && !sheet_tree.contains("AXMenuBar"),
        "sheet snapshot carries parent controls: {sheet_tree}"
    );
    let parent_state = state(parent, &mut driver);
    let parent_tree = parent_state["tree_markdown"]
        .as_str()
        .expect("tree_markdown");
    assert!(
        parent_tree.contains("btn-increment") && parent_tree.contains("txt-sheet"),
        "{parent_tree}"
    );

    // An element of the sheet's own snapshot passes the sheet-addressed
    // ancestry gate on real AX.
    let token = sheet_state["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| element["role"] == "AXTextField")
        .and_then(|element| element["element_token"].as_str())
        .unwrap_or_else(|| panic!("sheet field token: {sheet_state}"))
        .to_owned();
    let result = driver.call(
        "set_value",
        serde_json::json!({"element_token": token, "value": "token"}),
    );
    assert!(!result.is_error(), "set_value in the sheet: {}", result.raw);
    wait_for_sheet_field(target.pid, "token", "set_value in the sheet");
}

/// A native Open panel attached as a sheet, browsing a folder whose file
/// list alone outgrows a default read, still shows its Cancel and Open
/// buttons in a default read of either the sheet's own id or its parent's,
/// and Cancel pressed by token at the sheet's own id in the background
/// dismisses the panel (issue #3351).
#[test]
#[ignore]
fn open_panel_buttons_are_read_and_pressed_at_either_window_id() {
    let folder = tempfile::tempdir().expect("create Open panel folder");
    for n in 0..400 {
        std::fs::write(folder.path().join(format!("file-{n:03}.txt")), "")
            .expect("populate Open panel folder");
    }
    let folder_path = folder.path().to_str().expect("utf-8 temp path");
    let mut driver = McpDriver::spawn_macos_daemon_proxy_named("macos-open-panel")
        .expect("start installed macOS daemon proxy");
    let target = launch_with_env(
        &mut driver,
        Some("open-panel"),
        &[("CUA_HARNESS_OPEN_PANEL_DIR", folder_path)],
    );
    let windows = wait_for_window_ids(&target, &["main", "sheet"]);
    let (parent, sheet) = (windows["main"], windows["sheet"]);

    let button_token = |state: &serde_json::Value, title: &str| {
        state["elements"]
            .as_array()
            .expect("elements")
            .iter()
            .find(|element| element["role"] == "AXButton" && element["title"] == title)
            .and_then(|element| element["element_token"].as_str())
            .map(str::to_owned)
    };
    let mut sheet_cancel = None;
    for window_id in [parent, sheet] {
        // The panel fills its file list asynchronously; read until the list
        // is populated, so a read that stops early proves the budget is shared.
        let deadline = Instant::now() + Duration::from_secs(10);
        let state = loop {
            let result = driver.call(
                "get_window_state",
                serde_json::json!({
                    "pid": target.pid, "window_id": window_id,
                    "include_screenshot": false, "tree_format": "elements",
                }),
            );
            assert!(
                !result.is_error(),
                "get_window_state {window_id}: {}",
                result.raw
            );
            let state = result.structured().clone();
            if state["truncated"] == true || Instant::now() >= deadline {
                break state;
            }
            std::thread::sleep(Duration::from_millis(250));
        };
        assert_eq!(
            state["truncated"], true,
            "precondition: the panel's file list outgrows a default read of {window_id}"
        );
        for title in ["Cancel", "Open"] {
            assert!(
                button_token(&state, title).is_some(),
                "default read of window {window_id} has no {title} button: {state}"
            );
        }
        if window_id == sheet {
            sheet_cancel = button_token(&state, "Cancel");
        }
    }

    let result = driver.call(
        "click",
        serde_json::json!({
            "pid": target.pid, "window_id": sheet,
            "element_token": sheet_cancel.expect("sheet Cancel token"),
            "delivery_mode": "background",
        }),
    );
    assert!(!result.is_error(), "Cancel at the sheet id: {}", result.raw);
    let deadline = Instant::now() + Duration::from_secs(5);
    while cg_windows().iter().any(|window| window.id == sheet) {
        assert!(
            Instant::now() < deadline,
            "Open panel {sheet} still on screen after Cancel"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
#[ignore]
fn floating_panel_is_typed_nonordinary_without_focus_theft() {
    let mut driver = McpDriver::spawn_macos_daemon_proxy_named("macos-bring-to-front-floating")
        .expect("start installed macOS daemon proxy");
    let target = launch(&mut driver, Some("floating"));
    let windows = wait_for_window_ids(&target, &["main", "secondary", "floating"]);
    let floating_id = windows["floating"];
    let floating = cg_windows()
        .into_iter()
        .find(|window| window.pid == target.pid && window.id == floating_id)
        .expect("floating panel in CoreGraphics oracle");
    assert_ne!(
        floating.layer, 0,
        "fixture floating panel unexpectedly ordinary"
    );
    let occluder = launch(&mut driver, None);
    wait_for_window_ids(&occluder, &["main"]);
    activate_and_raise(occluder.pid, MAIN_TITLE);

    let result = driver.call(
        "bring_to_front",
        serde_json::json!({"pid": target.pid, "window_id": floating.id}),
    );
    assert!(
        result.is_error(),
        "floating panel falsely reported success: {}",
        result.raw
    );
    assert_eq!(
        result.structured()["code"],
        "bring_to_front_window_not_ordinary"
    );
    assert_eq!(result.structured()["request_accepted"], false);
    assert_eq!(
        frontmost_pid(),
        occluder.pid,
        "validation stole focus before refusing"
    );
}

/// Run one System Events script against `pid` and return its trimmed output.
fn system_events(pid: u32, body: &str) -> String {
    let script = format!(
        "tell application \"System Events\" to tell (first process whose unix id is {pid})\n{body}\nend tell"
    );
    let output = Command::new("osascript")
        .args(["-e", &script])
        .output()
        .expect("run System Events script");
    assert!(
        output.status.success(),
        "System Events script failed: {}\n{script}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8_lossy(&output.stdout).trim().to_owned()
}

/// The Increment button's screen rect `(x, y, w, h)` in top-left points, the
/// space AX hit tests and System Events window positions share.
fn increment_button_rect(pid: u32) -> (f64, f64, f64, f64) {
    let raw = system_events(
        pid,
        &format!(
            "repeat with e in (entire contents of window \"{MAIN_TITLE}\")\n\
             try\n\
             set found to false\n\
             try\n\
             if (value of attribute \"AXIdentifier\" of e) is \"btn-increment\" then set found to true\n\
             end try\n\
             if not found and role of e is \"AXButton\" and name of e is \"Increment\" then set found to true\n\
             if found then\n\
             set p to position of e\n\
             set s to size of e\n\
             return ((item 1 of p) as text) & \",\" & ((item 2 of p) as text) & \",\" & ((item 1 of s) as text) & \",\" & ((item 2 of s) as text)\n\
             end if\n\
             end try\n\
             end repeat"
        ),
    );
    let parts: Vec<f64> = raw
        .split(',')
        .filter_map(|part| part.trim().parse().ok())
        .collect();
    assert_eq!(parts.len(), 4, "Increment button rect: {raw:?}");
    (parts[0], parts[1], parts[2], parts[3])
}

fn move_window(pid: u32, title: &str, x: f64, y: f64) {
    system_events(
        pid,
        &format!(
            "set position of window \"{title}\" to {{{}, {}}}",
            x.round() as i64,
            y.round() as i64
        ),
    );
    std::thread::sleep(Duration::from_millis(250));
}

/// A fresh element_token for the main window's Increment button.
fn increment_token(driver: &mut McpDriver, pid: u32, window_id: u32) -> String {
    let state = driver.call(
        "get_window_state",
        serde_json::json!({"pid": pid, "window_id": window_id}),
    );
    assert!(!state.is_error(), "get_window_state: {}", state.raw);
    state.structured()["elements"]
        .as_array()
        .expect("elements")
        .iter()
        .find(|element| element["role"] == "AXButton" && element["title"] == "Increment")
        .and_then(|element| element["element_token"].as_str())
        .unwrap_or_else(|| panic!("Increment token: {}", state.raw))
        .to_owned()
}

/// Wait until the main window's counter label reads `counter=<expected>`.
fn wait_for_counter(driver: &mut McpDriver, pid: u32, window_id: u32, expected: u32) {
    let want = format!("counter={expected}");
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        let state = driver.call(
            "get_window_state",
            serde_json::json!({"pid": pid, "window_id": window_id}),
        );
        if !state.is_error() && state.structured().to_string().contains(&want) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "counter never read {want}: {}",
            state.raw
        );
        std::thread::sleep(Duration::from_millis(150));
    }
}

/// `click` `verify_hit` posts only where the hit test finds the element: a
/// same-app floating panel over the button's centre (it stays above its
/// parent once fronted) is refused with hit_mismatch and the button gets no
/// click; with the panel moved aside the button is clicked; and another
/// app's window over the button is not a refusal, because the window is
/// fronted before the hit test.
#[test]
#[ignore]
fn verify_hit_clicks_only_where_the_hit_test_finds_the_element() {
    let mut driver = McpDriver::spawn_macos_daemon_proxy_named("macos-click-verify-hit")
        .expect("start installed macOS daemon proxy");
    let target = launch(&mut driver, Some("floating"));
    let windows = wait_for_window_ids(&target, &["main", "floating"]);
    let main = windows["main"];
    activate_and_raise(target.pid, MAIN_TITLE);
    let (bx, by, bw, bh) = increment_button_rect(target.pid);
    let (cx, cy) = (bx + bw / 2.0, by + bh / 2.0);

    // Covered inside the app: the floating panel (320 x 140) over the centre.
    move_window(target.pid, FLOATING_TITLE, cx - 160.0, cy - 70.0);
    let token = increment_token(&mut driver, target.pid, main);
    let refused = driver.call(
        "click",
        serde_json::json!({"element_token": token, "verify_hit": true}),
    );
    assert!(
        refused.is_error(),
        "covered click was not refused: {}",
        refused.raw
    );
    assert_eq!(refused.structured()["status"], "refused", "{}", refused.raw);
    assert_eq!(
        refused.structured()["code"],
        "hit_mismatch",
        "{}",
        refused.raw
    );
    wait_for_counter(&mut driver, target.pid, main, 0);

    // Uncovered: the panel beside the button.
    activate_and_raise(target.pid, MAIN_TITLE);
    move_window(target.pid, FLOATING_TITLE, bx + bw + 60.0, cy - 70.0);
    let token = increment_token(&mut driver, target.pid, main);
    let clicked = driver.call(
        "click",
        serde_json::json!({"element_token": token, "verify_hit": true}),
    );
    assert!(
        !clicked.is_error(),
        "uncovered click refused: {}",
        clicked.raw
    );
    assert_eq!(clicked.structured()["verify_hit"], true, "{}", clicked.raw);
    wait_for_counter(&mut driver, target.pid, main, 1);

    // Another app's window over the button: fronted first, then clicked.
    let occluder = launch_occluder(&mut driver);
    wait_for_ordinary_window(occluder.pid);
    activate_and_raise(occluder.pid, OCCLUDER_TITLE);
    move_window(occluder.pid, OCCLUDER_TITLE, cx - 100.0, cy - 60.0);
    assert_eq!(
        frontmost_pid(),
        occluder.pid,
        "precondition: occluder in front"
    );
    let token = increment_token(&mut driver, target.pid, main);
    let clicked = driver.call(
        "click",
        serde_json::json!({"element_token": token, "verify_hit": true}),
    );
    assert!(
        !clicked.is_error(),
        "click behind another app was refused: {}",
        clicked.raw
    );
    wait_for_counter(&mut driver, target.pid, main, 2);
}
