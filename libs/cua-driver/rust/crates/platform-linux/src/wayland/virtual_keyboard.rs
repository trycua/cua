// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stable physical-key injection for wlroots virtual-keyboard compositors.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsFd, FromRawFd};

use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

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

impl Dispatch<wl_registry::WlRegistry, ()> for State {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            if interface == WlSeat::interface().name {
                state.seats.add(registry.bind(name, version.min(7), qh, ()));
            } else if interface == ZwpVirtualKeyboardManagerV1::interface().name {
                state.manager = Some(registry.bind(name, version.min(1), qh, ()));
            }
        }
    }
}

impl Dispatch<WlSeat, ()> for State {
    fn event(
        state: &mut Self,
        seat: &WlSeat,
        event: <WlSeat as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wayland_client::protocol::wl_seat::Event::Name { name } = event {
            state.seats.name(seat, name);
        }
    }
}

wayland_client::delegate_noop!(State: ignore ZwpVirtualKeyboardManagerV1);

wayland_client::delegate_noop!(State: ignore ZwpVirtualKeyboardV1);

pub(super) fn hotkey(
    req: crate::input::Request<'_>,
    modifiers: &[Modifier],
    key: &str,
) -> anyhow::Result<()> {
    let code = key_to_evdev(key)
        .ok_or_else(|| anyhow::anyhow!("no evdev keycode mapping for key '{key}'"))?;
    let conn = Connection::connect_to_env()?;
    let mut queue = conn.new_event_queue::<State>();
    let qh = queue.handle();
    conn.display().get_registry(&qh, ());
    let mut state = State::default();
    queue.roundtrip(&mut state)?;
    queue.roundtrip(&mut state)?;

    let seat = state
        .seats
        .selected()
        .ok_or_else(|| anyhow::anyhow!("compositor exposes no wl_seat"))?;
    let manager = state
        .manager
        .clone()
        .ok_or_else(|| anyhow::anyhow!("compositor exposes no zwp_virtual_keyboard_manager_v1"))?;
    let keyboard = manager.create_virtual_keyboard(&seat, &qh, ());
    let keymap = keymap_file(XKB_KEYMAP)?;
    keyboard.keymap(1, keymap.as_fd(), XKB_KEYMAP.len() as u32 + 1);
    queue.roundtrip(&mut state)?;

    // A harmless Shift tap absorbs the first-event loss seen on fresh
    // headless wlroots seats without changing the requested chord.
    send_key(req, &keyboard, &mut queue, &mut state, 42, KEY_PRESSED)?;
    send_key(req, &keyboard, &mut queue, &mut state, 42, KEY_RELEASED)?;
    for transition in chord(modifiers, code) {
        send_key(
            req,
            &keyboard,
            &mut queue,
            &mut state,
            transition.code,
            if transition.pressed {
                KEY_PRESSED
            } else {
                KEY_RELEASED
            },
        )?;
        keyboard.modifiers(transition.held, 0, 0, 0);
        queue.roundtrip(&mut state)?;
    }
    keyboard.destroy();
    queue.roundtrip(&mut state)?;
    Ok(())
}

fn send_key(
    req: crate::input::Request<'_>,
    keyboard: &ZwpVirtualKeyboardV1,
    queue: &mut wayland_client::EventQueue<State>,
    state: &mut State,
    keycode: u32,
    key_state: u32,
) -> anyhow::Result<()> {
    req.admit(|| keyboard.key(super::pointer::event_time_ms(), keycode, key_state))?;
    queue.roundtrip(state)?;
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
