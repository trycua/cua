// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An application-owned classic menu, in a different process from the driver.
#![cfg(target_os = "windows")]

use cua_driver_testkit::e2e::{
    execute_case, native_background_case, recording_evidence, CaseSpec, DriverRoute, Evidence,
    Observation, OracleKind, RefusalCode, Targeting,
};
use cua_driver_testkit::{Driver, McpDriver};
use serde_json::json;
use std::{cell::RefCell, sync::mpsc, thread};
use windows::core::w;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;

thread_local! {
    static EVENTS: RefCell<Vec<(u32, usize, isize)>> = const { RefCell::new(Vec::new()) };
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    match msg {
        // Until the app refreshes it, a stale menu can show either state.
        WM_INITMENUPOPUP => {
            let popup = HMENU(wp.0 as *mut _);
            let _ = EnableMenuItem(popup, 43, MF_BYCOMMAND | MF_GRAYED);
            let _ = EnableMenuItem(popup, 50, MF_BYCOMMAND | MF_ENABLED);
        }
        WM_COMMAND
        | WM_MENUCOMMAND
        | WM_ENTERMENULOOP
        | WM_ACTIVATE
        | WM_SETFOCUS
        | WM_KEYDOWN..=WM_KEYLAST => {
            EVENTS.with_borrow_mut(|events| events.push((msg, wp.0, lp.0)));
        }
        WM_WINDOWPOSCHANGED if !(*(lp.0 as *const WINDOWPOS)).flags.contains(SWP_NOZORDER) => {
            EVENTS.with_borrow_mut(|events| events.push((msg, 0, 0)));
        }
        _ => {}
    }
    DefWindowProcW(hwnd, msg, wp, lp)
}

fn menu_window(ready: mpsc::Sender<u64>) -> Vec<(u32, usize, isize)> {
    unsafe {
        let class = WNDCLASSW {
            lpfnWndProc: Some(window_proc),
            hInstance: GetModuleHandleW(None).unwrap().into(),
            lpszClassName: w!("CuaMenuHotkeyFixture"),
            ..Default::default()
        };
        static REGISTER: std::sync::Once = std::sync::Once::new();
        REGISTER.call_once(|| assert_ne!(RegisterClassW(&class), 0));
        let bar = CreateMenu().unwrap();
        let file = CreatePopupMenu().unwrap();
        AppendMenuW(file, MF_STRING, 42, w!("&Save\tCtrl+S")).unwrap();
        AppendMenuW(file, MF_STRING, 43, w!("Stale\tCtrl+T")).unwrap();
        AppendMenuW(file, MF_GRAYED, 44, w!("Disabled\tCtrl+D")).unwrap();
        AppendMenuW(file, MF_STRING, 45, w!("First\tCtrl+F")).unwrap();
        AppendMenuW(file, MF_STRING, 46, w!("Second\tCtrl+F")).unwrap();
        AppendMenuW(file, MF_STRING, 47, w!("Reused ID\tCtrl+R")).unwrap();
        AppendMenuW(file, MF_STRING, 47, w!("Other command")).unwrap();
        AppendMenuW(file, MF_STRING, 48, w!("Print (Ctrl+P)")).unwrap();
        AppendMenuW(file, MF_GRAYED, 50, w!("Late\tCtrl+L")).unwrap();
        AppendMenuW(file, MF_SEPARATOR, 0, None).unwrap();
        AppendMenuW(bar, MF_POPUP, file.0 as usize, w!("&File")).unwrap();
        let disabled = CreatePopupMenu().unwrap();
        AppendMenuW(disabled, MF_STRING, 49, w!("Child\tCtrl+B")).unwrap();
        AppendMenuW(
            bar,
            MF_POPUP | MF_GRAYED,
            disabled.0 as usize,
            w!("Blocked"),
        )
        .unwrap();
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            class.lpszClassName,
            w!("Background shortcut fixture"),
            WS_OVERLAPPEDWINDOW,
            -32000,
            -32000,
            300,
            200,
            None,
            Some(bar),
            Some(class.hInstance),
            None,
        )
        .unwrap();
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        EVENTS.with_borrow_mut(Vec::clear);
        ready.send(hwnd.0 as u64).unwrap();

        // A posted marker follows all input queued during the calls.
        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).0 > 0 && msg.message != WM_APP {
            DispatchMessageW(&msg);
        }
        let events = EVENTS.take();
        DestroyWindow(hwnd).unwrap();
        events
    }
}

fn cursor() -> POINT {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.unwrap();
    point
}

fn menu_case(action: &str) -> CaseSpec {
    native_background_case(
        "win32",
        action,
        Targeting::NotApplicable,
        DriverRoute::PostMessage,
    )
}

fn run_menu_case(
    case: CaseSpec,
    expected: &[(u32, usize, isize)],
    check: impl FnOnce(&mut McpDriver, u64, Vec<OracleKind>) -> Observation,
) {
    let id = case.cell_id.clone();
    let oracles = case.oracles.clone();
    execute_case(case, |evidence| {
        let mut driver = McpDriver::spawn_named(&id).expect("start driver");
        *evidence = recording_evidence(driver.recording_dir());
        let (tx, rx) = mpsc::channel();
        let fixture = thread::spawn(move || menu_window(tx));
        let window_id = rx.recv().unwrap();
        let hwnd = HWND(window_id as *mut _);
        driver.start_behavior_recording();
        let foreground = unsafe { GetForegroundWindow() };
        assert_ne!(foreground, hwnd);
        let point = cursor();
        let observed = check(&mut driver, window_id, oracles);
        unsafe { PostMessageW(Some(hwnd), WM_APP, WPARAM(0), LPARAM(0)) }.unwrap();
        assert_eq!(fixture.join().unwrap(), expected);
        assert_eq!(unsafe { GetForegroundWindow() }, foreground);
        assert_eq!(cursor(), point);
        observed
    });
}

fn assert_posts_only(action: &str, key: &str, command: usize) {
    run_menu_case(
        menu_case(action),
        &[(WM_COMMAND, command, 0)],
        |driver, window_id, oracles| {
            let response = driver.call(
                "press_key",
                json!({
                    "pid": std::process::id(), "window_id": window_id,
                    "key": key, "modifiers": ["ctrl"], "delivery_mode": "background"
                }),
            );
            assert!(
                !response.is_error(),
                "{}: {:?}",
                response.text(),
                response.structured()
            );
            assert_eq!(response.action_route(), Some("synthetic_events"));
            assert_eq!(response.action_delivery_mode(), Some("background"));
            assert_eq!(response.action_effect(), Some("unverifiable"));
            Observation::delivered_with_fixture_state(oracles)
        },
    );
}

#[test]
#[ignore = "requires a Windows desktop and a built driver"]
fn background_hotkey_posts_only_the_matching_menu_command() {
    assert_posts_only("menu_hotkey", "s", 42);
}

#[test]
#[ignore = "requires a Windows desktop and a built driver"]
fn background_hotkey_posts_a_command_enabled_only_when_its_popup_initializes() {
    assert_posts_only("menu_hotkey_late_enabled", "l", 50);
}

#[test]
#[ignore = "requires a Windows desktop and a built driver"]
fn unavailable_menu_shortcuts_refuse_without_a_command_or_bare_key() {
    let case = menu_case("menu_hotkey_unavailable")
        .expecting_refusal(vec![RefusalCode::BackgroundUnavailable]);
    run_menu_case(case, &[], |driver, window_id, oracles| {
        // Ctrl+T comes first: a later refresh would gray it before its own call.
        for key in ["t", "d", "b", "f", "r", "p", "z"] {
            let response = driver.call(
                "press_key",
                json!({
                    "pid": std::process::id(), "window_id": window_id,
                    "key": key, "modifiers": ["ctrl"], "delivery_mode": "background"
                }),
            );
            assert!(response.is_error(), "Ctrl+{key}: {}", response.text());
            assert_eq!(response.structured()["code"], "background_unavailable");
            assert_eq!(response.structured()["event_kind"], "key_combo");
            assert_eq!(response.action_effect(), Some("refused"));
        }
        Observation::refused(
            RefusalCode::BackgroundUnavailable,
            oracles,
            "no unique enabled shortcut",
            Evidence::default(),
        )
    });
}
