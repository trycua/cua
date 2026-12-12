// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! #7930. Run with CUA_DRIVER_RS_REMOVE_MPX_MASTERS=1 on a disposable
//! display without Qt clients. Hover also works on Xvfb.

#![cfg(target_os = "linux")]

use platform_linux::input::{
    send_virtual_keyboard_text_paced, send_virtual_pointer_click, send_virtual_pointer_hover,
    TypePacing, VirtualPointerClick, VirtualPointerHover,
};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{self, ConnectionExt as _};
use x11rb::protocol::xproto::{ConnectionExt as _, CreateWindowAux, EventMask, WindowClass};
use x11rb::rust_connection::RustConnection;

// The master list is display-wide. Keep the other fixture off the display
// until the post-action snapshot has been checked.
static DISPLAY_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn fixture() -> (RustConnection, u64) {
    assert_eq!(
        std::env::var("CUA_DRIVER_RS_REMOVE_MPX_MASTERS").as_deref(),
        Ok("1")
    );
    let (conn, screen) = x11rb::connect(None).unwrap();
    conn.xinput_xi_query_version(2, 3).unwrap().reply().unwrap();
    let window = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        conn.setup().roots[screen].root,
        0,
        0,
        200,
        100,
        0,
        WindowClass::INPUT_OUTPUT,
        0,
        &CreateWindowAux::new()
            .override_redirect(1)
            .event_mask(EventMask::KEY_PRESS | EventMask::BUTTON_PRESS),
    )
    .unwrap();
    conn.map_window(window).unwrap().check().unwrap();
    (conn, u64::from(window))
}

// Older Chromium picks the last master keyboard, even when the action
// targeted a different application. Check the ordered list before end_session.
fn masters(conn: &RustConnection) -> Vec<(u16, Vec<u8>)> {
    conn.xinput_xi_query_device(xinput::Device::ALL_MASTER)
        .unwrap()
        .reply()
        .unwrap()
        .infos
        .into_iter()
        .map(|device| (device.deviceid, device.name))
        .collect()
}

#[test]
#[ignore = "requires a disposable X11 display with MPX removal enabled"]
fn hover_releases_its_master_keyboard_before_returning() {
    let _display = DISPLAY_LOCK.lock().unwrap();
    let (conn, target_window) = fixture();
    let before = masters(&conn);
    let hover = VirtualPointerHover {
        target_window,
        x: 50,
        y: 50,
        dwell_ms: 50,
    };
    let result = send_virtual_pointer_hover("hover", &hover).unwrap();
    assert!(result.hover_device_id.is_some());
    assert_eq!(masters(&conn), before);
}

#[test]
#[ignore = "requires disposable Xorg with MPX removal enabled and writable uinput"]
fn keyboard_and_click_release_their_pair_between_actions() {
    let _display = DISPLAY_LOCK.lock().unwrap();
    let (conn, target_window) = fixture();
    let before = masters(&conn);
    let session = "chrome";
    send_virtual_keyboard_text_paced(session, target_window, "a", TypePacing::default()).unwrap();
    assert_eq!(masters(&conn), before);
    send_virtual_pointer_click(
        session,
        &VirtualPointerClick {
            target_window,
            x: 50,
            y: 50,
            button: 1,
            count: 1,
        },
    )
    .unwrap();
    assert_eq!(masters(&conn), before);
}
