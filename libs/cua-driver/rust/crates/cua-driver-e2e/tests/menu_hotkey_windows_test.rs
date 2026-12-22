// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An application-owned classic menu, in a different process from the driver.
#![cfg(target_os = "windows")]

use cua_driver_testkit::e2e::{
    execute_case, native_background_case, recording_evidence, DriverRoute, Observation, Targeting,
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
        assert_ne!(RegisterClassW(&class), 0);
        let bar = CreateMenu().unwrap();
        let file = CreatePopupMenu().unwrap();
        AppendMenuW(file, MF_STRING, 42, w!("&Save\tCtrl+S")).unwrap();
        AppendMenuW(bar, MF_POPUP, file.0 as usize, w!("&File")).unwrap();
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

#[test]
#[ignore = "requires a Windows desktop and a built driver"]
fn background_hotkey_posts_only_the_matching_menu_command() {
    let case = native_background_case(
        "win32",
        "menu_hotkey",
        Targeting::NotApplicable,
        DriverRoute::PostMessage,
    );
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
        let response = driver.call(
            "hotkey",
            json!({
                "pid": std::process::id(), "window_id": window_id,
                "keys": ["ctrl", "s"], "delivery_mode": "background"
            }),
        );
        unsafe { PostMessageW(Some(hwnd), WM_APP, WPARAM(0), LPARAM(0)) }.unwrap();
        let events = fixture.join().unwrap();
        assert!(
            !response.is_error(),
            "{}: {:?}",
            response.text(),
            response.structured()
        );
        assert_eq!(response.action_route(), Some("synthetic_events"));
        assert_eq!(response.action_delivery_mode(), Some("background"));
        assert_eq!(response.action_effect(), Some("unverifiable"));
        assert_eq!(events, [(WM_COMMAND, 42, 0)]);
        assert_eq!(unsafe { GetForegroundWindow() }, foreground);
        assert_eq!(cursor(), point);
        Observation::delivered_with_fixture_state(oracles)
    });
}
