// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows launch behavior against the repo-local Electron harness, and
//! opening a folder from File Explorer's address bar.

#![cfg(target_os = "windows")]

use std::collections::HashSet;
use std::process::{Command, Stdio};
use std::time::Duration;

use cua_driver_testkit::ax::element_index_containing;
use cua_driver_testkit::e2e::{
    execute_case, recording_evidence, CaseSpec, Delivery, DriverRoute, Evidence, Observation,
    OracleKind, RefusalCode, Scope, Targeting,
};
use cua_driver_testkit::sentinel::ForegroundSentinel;
use cua_driver_testkit::{harness_app, spawn_in_job, DaemonDriver, Driver, FixtureJournal};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    IsIconic, IsWindowVisible, PostMessageW, ShowWindow, SW_MINIMIZE, WM_CLOSE,
};

#[path = "support/native_windows.rs"]
mod native_windows;
use native_windows::native_windows;

#[test]
#[ignore]
fn minimized_window_is_listed_and_bring_to_front_restores_it() {
    let cell_id = "windows-electron-minimized-window-restore";
    let case = CaseSpec::delivered(
        cell_id,
        "electron",
        "chromium",
        "minimized_window_restore",
        Targeting::NotApplicable,
        Delivery::Foreground,
        Scope::Window,
        DriverRoute::Composite,
        vec![OracleKind::FixtureState, OracleKind::Protocol],
    );
    execute_case(case, |evidence| {
        let executable = harness_app("harness-electron", "CuaTestHarness.Electron.exe");
        assert!(
            executable.exists(),
            "required Electron launch harness is missing: {}",
            executable.display()
        );
        let mut driver =
            DaemonDriver::spawn_named(cell_id).expect("required source-built driver did not start");
        *evidence = recording_evidence(driver.recording_dir());
        let journal = FixtureJournal::start();
        let mut command = Command::new(&executable);
        command
            .env("CUA_E2E_FIXTURE_JOURNAL_URL", journal.url())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let app = spawn_in_job(&mut command).expect("Electron harness did not start");
        let pid = app.id();
        driver.reaper().push(app);

        // Electron shows the window again after loading the page. Its initial
        // title and visibility alone can race that show and undo our minimize.
        wait_until(Duration::from_secs(10), "Electron fixture ready", || {
            journal.contains("WEB_HARNESS_MARKER_v1")
        });
        let window_id = wait_for_electron_window(pid);
        let hwnd = HWND(window_id as *mut _);
        unsafe {
            let _ = ShowWindow(hwnd, SW_MINIMIZE);
        }
        wait_until(Duration::from_secs(2), "Electron window minimized", || {
            unsafe { IsIconic(hwnd) }.as_bool()
        });
        driver.start_behavior_recording();

        let listed = driver.call("list_windows", serde_json::json!({"pid": pid as i64}));
        let window = listed.structured()["windows"]
            .as_array()
            .and_then(|windows| {
                windows
                    .iter()
                    .find(|window| window["window_id"].as_u64() == Some(window_id))
            })
            .expect("minimized target window missing from list_windows");
        assert_eq!(window["minimized"].as_bool(), Some(true));
        assert_eq!(window["is_on_screen"].as_bool(), Some(false));

        let on_screen = driver.call(
            "list_windows",
            serde_json::json!({"pid": pid as i64, "on_screen_only": true}),
        );
        assert!(
            on_screen.structured()["windows"]
                .as_array()
                .is_some_and(|windows| windows
                    .iter()
                    .all(|window| { window["window_id"].as_u64() != Some(window_id) })),
            "on_screen_only retained minimized target"
        );

        let restored = driver.call(
            "bring_to_front",
            serde_json::json!({"pid": pid as i64, "window_id": window_id}),
        );
        assert!(!restored.is_error(), "restore failed: {}", restored.text());
        assert_eq!(restored.structured()["unminimized"].as_bool(), Some(true));
        wait_until(Duration::from_secs(2), "Electron window restored", || {
            !unsafe { IsIconic(hwnd) }.as_bool()
        });

        let listed = driver.call("list_windows", serde_json::json!({"pid": pid as i64}));
        let window = listed.structured()["windows"]
            .as_array()
            .and_then(|windows| {
                windows
                    .iter()
                    .find(|window| window["window_id"].as_u64() == Some(window_id))
            })
            .expect("restored target window missing from list_windows");
        assert_eq!(window["minimized"].as_bool(), Some(false));
        assert_eq!(window["is_on_screen"].as_bool(), Some(true));
        Observation::delivered(
            vec![OracleKind::FixtureState, OracleKind::Protocol],
            Evidence::default(),
        )
    });
}

#[test]
#[ignore]
fn launch_app_minimized_preserves_foreground() {
    let case = CaseSpec::delivered(
        "windows-electron-launch-app-background",
        "electron",
        "chromium",
        "launch_app",
        Targeting::NotApplicable,
        Delivery::Background,
        Scope::Window,
        DriverRoute::WindowsShellExecute,
        vec![
            OracleKind::FixtureState,
            OracleKind::Focus,
            OracleKind::ZOrder,
            OracleKind::Cursor,
            OracleKind::NoLeakedInput,
        ],
    )
    .expecting_refusal(vec![RefusalCode::BackgroundUnavailable]);
    execute_case(case, |evidence| {
        let executable = harness_app("harness-electron", "CuaTestHarness.Electron.exe");
        assert!(
            executable.exists(),
            "required Electron launch harness is missing: {}",
            executable.display()
        );
        let mut driver = DaemonDriver::spawn_named("windows-electron-launch-app-background")
            .expect("required source-built driver did not start");
        *evidence = recording_evidence(driver.recording_dir());
        let sentinel = ForegroundSentinel::launch(&mut driver);
        let before = window_ids();
        driver.start_behavior_recording();

        let (response, mut passed) = sentinel
            .observe_desktop(|| {
                driver.call(
                    "launch_app",
                    serde_json::json!({
                        "path": executable.to_string_lossy(),
                        "start_minimized": true
                    }),
                )
            })
            .unwrap_or_else(|error| panic!("minimized launch disturbed the desktop: {error}"));
        assert_required_background_oracles(&passed);
        assert!(
            response.is_error(),
            "minimized launch unexpectedly proceeded"
        );
        assert_eq!(
            response.structured()["code"].as_str(),
            Some("background_unavailable"),
            "minimized launch returned the wrong refusal: {}",
            response.text()
        );
        std::thread::sleep(Duration::from_millis(500));
        assert!(
            window_ids().is_subset(&before),
            "refused minimized launch created a new desktop window"
        );
        passed.push(OracleKind::FixtureState);
        Observation::refused(
            RefusalCode::BackgroundUnavailable,
            passed,
            response.text(),
            Evidence::default(),
        )
    });
}

/// #10897: Explorer loads the current path over a value written before its
/// address bar has the focus, so Enter used to stay on the first folder.
#[test]
#[ignore]
fn a_folder_set_in_the_explorer_address_bar_opens_on_enter() {
    let cell_id = "windows-explorer-address-bar-set-value";
    let case = CaseSpec::delivered(
        cell_id,
        "explorer",
        "xaml",
        "set_value",
        Targeting::Ax,
        Delivery::Foreground,
        Scope::Window,
        DriverRoute::UiaValue,
        vec![OracleKind::FixtureState],
    );
    execute_case(case, |evidence| {
        let root = tempfile::tempdir().expect("tempdir");
        let folders = ["cua10897-start", "cua10897-one", "cua10897-two"].map(|name| {
            let path = root.path().join(name);
            std::fs::create_dir(&path).expect("folder");
            (name, path)
        });
        let mut driver =
            DaemonDriver::spawn_named(cell_id).expect("required source-built driver did not start");
        *evidence = recording_evidence(driver.recording_dir());
        // The shell opens the window in a process of its own, so it is closed
        // by handle: killing its owner could take the desktop down.
        let (start, path) = &folders[0];
        let explorer = spawn_in_job(Command::new("explorer.exe").arg(path))
            .expect("explorer.exe did not start");
        driver.reaper().push(explorer);
        let shown = |name: &str| {
            native_windows().into_iter().find(|(_, id, title)| {
                title.starts_with(name) && unsafe { IsWindowVisible(HWND(*id as *mut _)) }.as_bool()
            })
        };
        wait_until(Duration::from_secs(20), "Explorer window", || {
            shown(start).is_some()
        });
        let (pid, window_id, _) = shown(start).expect("Explorer window");
        let _close = CloseWindow(window_id);
        driver.start_behavior_recording();

        for (name, path) in &folders[1..] {
            let target = serde_json::json!({"pid": pid as i64, "window_id": window_id});
            let deadline = std::time::Instant::now() + Duration::from_secs(20);
            let token = loop {
                let state = driver.call("get_window_state", target.clone());
                let text = state.text();
                let row = text.lines().find(|line| {
                    line.contains("Address Bar") && line.to_lowercase().contains("edit")
                });
                if let Some(row) = row.and_then(|row| element_index_containing(row, "Address Bar"))
                {
                    break state.element_token(row).to_owned();
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "no address bar in Explorer: {text}"
                );
                std::thread::sleep(Duration::from_millis(100));
            };
            let set = driver.call(
                "set_value",
                serde_json::json!({
                    "pid": pid as i64, "window_id": window_id, "element_token": token,
                    "value": path.to_string_lossy(), "delivery_mode": "foreground"
                }),
            );
            assert!(!set.is_error(), "set_value: {}", set.text());
            let enter = driver.call(
                "press_key",
                serde_json::json!({
                    "pid": pid as i64, "window_id": window_id, "key": "enter",
                    "delivery_mode": "foreground"
                }),
            );
            assert!(!enter.is_error(), "press_key: {}", enter.text());
            eprintln!("{name}: {}", set.text());
            wait_until(Duration::from_secs(5), name, || {
                shown(name).is_some_and(|(_, id, _)| id == window_id)
            });
        }
        Observation::delivered(vec![OracleKind::FixtureState], Evidence::default())
    });
}

struct CloseWindow(u64);

impl Drop for CloseWindow {
    fn drop(&mut self) {
        let window = Some(HWND(self.0 as *mut _));
        let _ = unsafe { PostMessageW(window, WM_CLOSE, WPARAM(0), LPARAM(0)) };
    }
}

fn wait_for_electron_window(pid: u32) -> u64 {
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        // The same process can create a titled IME helper before its browser window.
        if let Some((_, window_id, _)) = native_windows().into_iter().find(|(owner, id, title)| {
            *owner == pid
                && title.starts_with("CuaTestHarness Electron")
                && unsafe { IsWindowVisible(HWND(*id as *mut _)) }.as_bool()
        }) {
            return window_id;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for the visible Electron harness window for pid {pid}"
        );
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn wait_until(timeout: Duration, condition: &str, predicate: impl Fn() -> bool) {
    let deadline = std::time::Instant::now() + timeout;
    while !predicate() {
        assert!(
            std::time::Instant::now() < deadline,
            "timed out waiting for {condition} after {timeout:?}"
        );
        std::thread::sleep(Duration::from_millis(25));
    }
}

fn window_ids() -> HashSet<u64> {
    native_windows()
        .into_iter()
        .map(|(_, window_id, _)| window_id)
        .collect()
}

fn assert_required_background_oracles(passed: &[OracleKind]) {
    for required in [
        OracleKind::Focus,
        OracleKind::ZOrder,
        OracleKind::Cursor,
        OracleKind::NoLeakedInput,
    ] {
        assert!(
            passed.contains(&required),
            "minimized launch omitted required {required:?} oracle"
        );
    }
}
