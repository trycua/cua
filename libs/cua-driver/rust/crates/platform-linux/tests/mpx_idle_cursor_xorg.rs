// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A pooled master pair is parked in the bottom-right corner when its session
//! ends (trycua/cua#7358). Its cursor must not stay drawn there as a second
//! cursor, and the next session to take the pair must get its cursor back.
//!
//! A window with its own cursor covers the corner, as a desktop, panel or
//! fullscreen app does on a real session, so a blank cursor on the root alone
//! would not hide it. It sits inside a frame, as under a window manager, so
//! the parked cursor is hidden on more than one window.
//!
//! Needs a real Xorg with libinput hotplug and a writable `/dev/uinput`; Xvfb
//! has neither:
//!
//! `DISPLAY=:0 cargo test -p platform-linux --test mpx_idle_cursor_xorg -- --ignored --nocapture`

#![cfg(target_os = "linux")]

use platform_linux::input::{forget_master_pointer, send_virtual_keyboard_text_paced, TypePacing};
use x11rb::connection::Connection;
use x11rb::protocol::xfixes::ConnectionExt as _;
use x11rb::protocol::xinput::{self, ConnectionExt as _, DeviceType};
use x11rb::protocol::xproto::{self, ConnectionExt as _};
use x11rb::rust_connection::RustConnection;

const SESSION: &str = "mpx-idle-cursor";
/// `XC_crosshair` in the core cursor font.
const CROSSHAIR: u16 = 34;

fn cua_master_pointers(conn: &RustConnection) -> Vec<u16> {
    conn.xinput_xi_query_device(xinput::Device::ALL_MASTER)
        .unwrap()
        .reply()
        .unwrap()
        .infos
        .into_iter()
        .filter(|info| info.type_ == DeviceType::MASTER_POINTER && info.name.starts_with(b"CUA "))
        .map(|info| info.deviceid)
        .collect()
}

fn device_property(conn: &RustConnection, device: u16, name: &[u8]) -> Option<Vec<u32>> {
    let atom = conn.intern_atom(true, name).unwrap().reply().unwrap().atom;
    if atom == 0 {
        return None;
    }
    let reply = conn
        .xinput_xi_get_property(device, false, atom, u32::from(xproto::AtomEnum::ANY), 0, 64)
        .unwrap()
        .reply()
        .unwrap();
    (reply.type_ != 0).then(|| match reply.items {
        xinput::XIGetPropertyItems::Data8(bytes) => bytes.into_iter().map(u32::from).collect(),
        xinput::XIGetPropertyItems::Data32(items) => items,
        xinput::XIGetPropertyItems::Data16(items) => items.into_iter().map(u32::from).collect(),
        _ => Vec::new(),
    })
}

fn held(conn: &RustConnection, device: u16) -> bool {
    device_property(conn, device, b"_CUA_MPX_HOLDER").is_some_and(|mark| !mark.is_empty())
}

/// Position and opaque pixel count of the cursor X currently shows for
/// master pointer `device`. XFixes reports the requesting client's
/// ClientPointer, so a fresh connection is pointed at the device first.
fn shown_cursor(device: u16) -> ((i16, i16), usize) {
    let (conn, _) = x11rb::connect(None).unwrap();
    conn.xfixes_query_version(4, 0).unwrap().reply().unwrap();
    conn.xinput_xi_query_version(2, 3).unwrap().reply().unwrap();
    conn.xinput_xi_set_client_pointer(x11rb::NONE, device)
        .unwrap();
    let image = conn.xfixes_get_cursor_image().unwrap().reply().unwrap();
    let opaque = image
        .cursor_image
        .iter()
        .filter(|pixel| *pixel >> 24 != 0)
        .count();
    ((image.x, image.y), opaque)
}

fn window(conn: &RustConnection, parent: u32, (x, y): (i16, i16), cursor: u32) -> u32 {
    let window = conn.generate_id().unwrap();
    conn.create_window(
        x11rb::COPY_DEPTH_FROM_PARENT,
        window,
        parent,
        x,
        y,
        64,
        64,
        0,
        xproto::WindowClass::INPUT_OUTPUT,
        0,
        &xproto::CreateWindowAux::new()
            .override_redirect(1)
            .cursor(cursor)
            .event_mask(xproto::EventMask::KEY_PRESS),
    )
    .unwrap();
    conn.map_window(window).unwrap();
    conn.get_input_focus().unwrap().reply().unwrap();
    window
}

#[test]
#[ignore = "requires a real Xorg with libinput hotplug and a writable /dev/uinput"]
fn a_released_pair_hides_its_parked_cursor_and_the_next_session_shows_it() {
    let (conn, screen) = x11rb::connect(None).unwrap();
    let screen = &conn.setup().roots[screen];
    let (root, width, height) = (
        screen.root,
        screen.width_in_pixels as i16,
        screen.height_in_pixels as i16,
    );
    conn.xinput_xi_query_version(2, 3).unwrap().reply().unwrap();
    conn.xfixes_query_version(4, 0).unwrap().reply().unwrap();

    let font = conn.generate_id().unwrap();
    conn.open_font(font, b"cursor").unwrap();
    let crosshair = conn.generate_id().unwrap();
    conn.create_glyph_cursor(
        crosshair,
        font,
        font,
        CROSSHAIR,
        CROSSHAIR + 1,
        0,
        0,
        0,
        0xffff,
        0xffff,
        0xffff,
    )
    .unwrap();
    let frame = window(&conn, root, (width - 64, height - 64), x11rb::NONE);
    let corner_window = window(&conn, frame, (0, 0), crosshair);
    let target = window(&conn, root, (0, 0), x11rb::NONE);
    let corner = (width - 1, height - 1);

    send_virtual_keyboard_text_paced(SESSION, u64::from(target), "a", TypePacing::default())
        .unwrap();
    let ours: Vec<u16> = cua_master_pointers(&conn)
        .into_iter()
        .filter(|&device| held(&conn, device))
        .collect();
    forget_master_pointer(SESSION);
    let pair = ours
        .into_iter()
        .find(|&device| !held(&conn, device))
        .expect("the session's master pair is freed when it ends");

    let (position, opaque) = shown_cursor(pair);
    assert_eq!(position, corner, "the freed pair is parked in the corner");
    assert_eq!(opaque, 0, "the parked cursor of free pair {pair} is drawn");
    // Every window under the corner, outermost first, and never the root.
    assert_eq!(
        device_property(&conn, pair, b"_CUA_MPX_HIDDEN_ON").unwrap_or_default(),
        vec![frame, corner_window]
    );

    // The next session takes the same pair and gets its cursor back: still
    // parked over the corner window, it shows that window's cursor.
    send_virtual_keyboard_text_paced(SESSION, u64::from(target), "a", TypePacing::default())
        .unwrap();
    assert!(
        held(&conn, pair),
        "the next session did not reuse pair {pair}"
    );
    assert_eq!(
        device_property(&conn, pair, b"_CUA_MPX_HIDDEN_ON").unwrap_or_default(),
        Vec::<u32>::new()
    );
    let (position, opaque) = shown_cursor(pair);
    assert_eq!(position, corner);
    assert!(opaque > 0, "a session's cursor is still hidden");

    forget_master_pointer(SESSION);
    assert_eq!(shown_cursor(pair).1, 0, "hidden again on release");

    conn.destroy_window(frame).unwrap();
    conn.destroy_window(target).unwrap();
    conn.free_cursor(crosshair).unwrap();
    conn.close_font(font).unwrap();
    conn.get_input_focus().unwrap().reply().unwrap();
}
