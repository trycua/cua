// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stable physical-key injection for wlroots virtual-keyboard compositors.

use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsFd, FromRawFd};

use wayland_client::protocol::wl_seat::WlSeat;
use wayland_client::Connection;

use super::connection::{client_state, ignore_events, Client, Global, Globals};
use super::text_keys::{chord, key_to_evdev, us_key, with_line_feeds, Modifier};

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

/// A connected virtual keyboard with the US keymap uploaded and the first
/// event already absorbed.
fn open(req: crate::input::Request<'_>) -> anyhow::Result<(Client<State>, ZwpVirtualKeyboardV1)> {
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
    // headless wlroots seats without changing what comes after.
    send_key(req, &keyboard, &mut client, 42, KEY_PRESSED)?;
    send_key(req, &keyboard, &mut client, 42, KEY_RELEASED)?;
    Ok((client, keyboard))
}

fn send_transition(
    req: crate::input::Request<'_>,
    keyboard: &ZwpVirtualKeyboardV1,
    client: &mut Client<State>,
    transition: super::text_keys::ChordKey,
) -> anyhow::Result<()> {
    send_key(
        req,
        keyboard,
        client,
        transition.code,
        if transition.pressed {
            KEY_PRESSED
        } else {
            KEY_RELEASED
        },
    )?;
    keyboard.modifiers(transition.held, 0, 0, 0);
    client.roundtrip(None)?;
    Ok(())
}

pub(super) fn hotkey(
    req: crate::input::Request<'_>,
    modifiers: &[Modifier],
    key: &str,
) -> anyhow::Result<()> {
    let code = key_to_evdev(key)
        .ok_or_else(|| anyhow::anyhow!("no evdev keycode mapping for key '{key}'"))?;
    let (mut client, keyboard) = open(req)?;
    for transition in chord(modifiers, code) {
        send_transition(req, &keyboard, &mut client, transition)?;
    }
    keyboard.destroy();
    client.roundtrip(None)?;
    Ok(())
}

/// Keys for US-layout ASCII `text` on the driver's own keymap, or `None` when
/// a character is not on that keymap and another route must type the text.
pub(super) fn text_plan(text: &str) -> Option<Vec<(u32, bool)>> {
    let text = with_line_feeds(text);
    let mut plan = Vec::with_capacity(text.len());
    for byte in text.bytes() {
        plan.push(us_key(byte)?);
    }
    Some(plan)
}

/// Types ASCII `text` through the driver's own US keymap, with real evdev
/// codes. Returns `Ok(false)` when the text has a character this keymap lacks,
/// so the caller can use another route.
///
/// `wtype` builds a keymap of its own, numbering the n-th distinct character
/// of a call as evdev code n. Chromium and Electron take the key from that
/// code, so a punctuation mark can land on Backspace or Escape instead of
/// typing itself (trycua/cua#9301).
pub(super) fn type_text(req: crate::input::Request<'_>, text: &str) -> anyhow::Result<bool> {
    let Some(plan) = text_plan(text) else {
        return Ok(false);
    };
    let (mut client, keyboard) = open(req)?;
    for (code, shift) in plan {
        let modifiers: &[Modifier] = if shift { &[Modifier::Shift] } else { &[] };
        for transition in chord(modifiers, code) {
            send_transition(req, &keyboard, &mut client, transition)?;
        }
    }
    keyboard.destroy();
    client.roundtrip(None)?;
    Ok(true)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::text_keys::key_to_evdev;

    #[test]
    fn ascii_text_uses_the_real_us_keys() {
        let plan = text_plan("Az@#\n").unwrap();
        assert_eq!(
            plan,
            vec![
                (key_to_evdev("a").unwrap(), true),
                (key_to_evdev("z").unwrap(), false),
                (key_to_evdev("2").unwrap(), true),
                (key_to_evdev("3").unwrap(), true),
                (key_to_evdev("enter").unwrap(), false),
            ]
        );
    }

    #[test]
    fn windows_line_endings_type_one_return() {
        assert_eq!(text_plan("a\r\nb"), text_plan("a\nb"));
    }

    #[test]
    fn text_off_the_us_keymap_takes_another_route() {
        assert_eq!(text_plan("é"), None);
        assert_eq!(text_plan("a😀"), None);
        assert_eq!(text_plan(""), Some(vec![]));
    }
}
