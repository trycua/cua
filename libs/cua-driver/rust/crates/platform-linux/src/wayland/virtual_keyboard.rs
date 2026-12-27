// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stable physical-key injection for wlroots virtual-keyboard compositors.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsFd, FromRawFd};

use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::Connection;

use super::connection::{client_state, ignore_events, Client, Global, Globals};
use super::text_keys::{chord, key_to_evdev, Modifier};

use self::protocol::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use self::protocol::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;

pub(super) mod protocol {
    use wayland_client;
    use wayland_client::protocol::*;

    pub mod __interfaces {
        use wayland_client::protocol::__interfaces::*;
        wayland_scanner::generate_interfaces!("protocol/virtual-keyboard-unstable-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_client_code!("protocol/virtual-keyboard-unstable-v1.xml");
}

const XKB_KEYMAP: &str = r#"xkb_keymap {
 xkb_keycodes { include "evdev+aliases(qwerty)" };
 xkb_types { include "complete" };
 xkb_compatibility { include "complete" };
 xkb_symbols { include "pc+us+inet(evdev)" };
 xkb_geometry { include "pc(pc105)" };
};
"#;

pub(super) const KEY_RELEASED: u32 = 0;
pub(super) const KEY_PRESSED: u32 = 1;

#[derive(Default)]
struct State {
    seats: super::primary_seat::Seats<WlSeat>,
    manager: Option<ZwpVirtualKeyboardManagerV1>,
}

impl Globals for State {
    fn global(&mut self, global: Global<'_, Self>) {
        global.bind_to(&mut self.manager, 1);
        if let Some(seat) = global.bind(7) {
            self.seats.add(seat);
        }
    }
}

client_state!(State, seats);
ignore_events!(State: ZwpVirtualKeyboardManagerV1, ZwpVirtualKeyboardV1);

pub(super) fn hotkey(
    req: crate::input::Request<'_>,
    modifiers: &[Modifier],
    key: &str,
) -> anyhow::Result<()> {
    let code = key_to_evdev(key)
        .ok_or_else(|| anyhow::anyhow!("no evdev keycode mapping for key '{key}'"))?;
    let mut client = Client::open(Connection::connect_to_env()?, State::default(), None)?;
    client.roundtrip(None)?;

    let seat = client
        .state
        .seats
        .selected()
        .ok_or_else(|| anyhow::anyhow!("compositor exposes no wl_seat"))?;
    let manager =
        client.state.manager.clone().ok_or_else(|| {
            anyhow::anyhow!("compositor exposes no zwp_virtual_keyboard_manager_v1")
        })?;
    let keyboard = manager.create_virtual_keyboard(&seat, &client.qh(), ());
    let keymap = keymap_file(XKB_KEYMAP)?;
    keyboard.keymap(1, keymap.as_fd(), XKB_KEYMAP.len() as u32 + 1);
    client.roundtrip(None)?;

    // A harmless Shift tap absorbs the first-event loss seen on fresh
    // headless wlroots seats without changing the requested chord.
    send_key(req, &keyboard, &mut client, 42, KEY_PRESSED)?;
    send_key(req, &keyboard, &mut client, 42, KEY_RELEASED)?;
    for transition in chord(modifiers, code) {
        send_key(
            req,
            &keyboard,
            &mut client,
            transition.code,
            if transition.pressed {
                KEY_PRESSED
            } else {
                KEY_RELEASED
            },
        )?;
        keyboard.modifiers(transition.held, 0, 0, 0);
        client.roundtrip(None)?;
    }
    keyboard.destroy();
    client.roundtrip(None)?;
    Ok(())
}

fn send_key(
    req: crate::input::Request<'_>,
    keyboard: &ZwpVirtualKeyboardV1,
    client: &mut Client<State>,
    keycode: u32,
    key_state: u32,
) -> anyhow::Result<()> {
    req.admit(|| keyboard.key(super::pointer::event_time_ms(), keycode, key_state))?;
    client.roundtrip(None)?;
    req.pause(std::time::Duration::from_millis(4));
    Ok(())
}

/// `map` in a NUL-terminated file that can be sent to the compositor.
pub(super) fn keymap_file(map: &str) -> anyhow::Result<File> {
    // SAFETY: memfd_create with a valid C string; the fd is owned below.
    let fd = unsafe { libc::memfd_create(c"cua-driver-keymap".as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    // SAFETY: fd is a freshly created, owned memfd.
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(map.as_bytes())?;
    file.write_all(&[0])?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}
