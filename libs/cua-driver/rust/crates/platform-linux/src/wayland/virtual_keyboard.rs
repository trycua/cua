// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Stable physical-key injection for wlroots virtual-keyboard compositors.

use std::ffi::CString;
use std::fs::File;
use std::io::{Seek, SeekFrom, Write};
use std::os::fd::{AsFd, FromRawFd};

use wayland_client::protocol::{wl_registry, wl_seat::WlSeat};
use wayland_client::{Connection, Dispatch, Proxy, QueueHandle};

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

const KEY_RELEASED: u32 = 0;
const KEY_PRESSED: u32 = 1;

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

impl Dispatch<ZwpVirtualKeyboardManagerV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardManagerV1,
        _: <ZwpVirtualKeyboardManagerV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ZwpVirtualKeyboardV1, ()> for State {
    fn event(
        _: &mut Self,
        _: &ZwpVirtualKeyboardV1,
        _: <ZwpVirtualKeyboardV1 as Proxy>::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
    }
}

// Printable-keycode strategy adapted from wtype (MIT), by Tijs Zwinkels:
// https://github.com/atx/wtype/commit/82bca82b2b27e3d044c7cd5c22a471c8c60df72e
// Printable evdev positions only: Chromium can apply a control key's physical
// meaning even when a virtual keymap assigns it a printable keysym (#9301).
const TEXT_CODES: [u32; 48] = [
    2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 16, 17, 18, 19, 20, 21, 22, 23, 24, 25, 26, 27, 30, 31,
    32, 33, 34, 35, 36, 37, 38, 39, 40, 41, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 57,
];

fn text_keymap(chars: &[char]) -> String {
    use std::fmt::Write as _;
    let mut map =
        String::from("xkb_keymap { xkb_keycodes { minimum = 8; maximum = 255; <PRIM> = 50;");
    for (i, code) in TEXT_CODES.iter().take(chars.len()).enumerate() {
        write!(map, " <T{i}> = {};", code + 8).unwrap();
    }
    map.push_str(" }; xkb_types { include \"complete\" }; xkb_compatibility { include \"complete\" }; xkb_symbols { key <PRIM> { [ Shift_L ] }; modifier_map Shift { <PRIM> };");
    for (i, ch) in chars.iter().enumerate() {
        let symbol = match ch {
            '\n' => "Return".to_owned(),
            '\t' => "Tab".to_owned(),
            c => format!("U{:04X}", u32::from(*c)),
        };
        write!(map, " key <T{i}> {{ [ {symbol} ] }};").unwrap();
    }
    map.push_str(" }; };");
    map
}

/// Why [`type_text`] did not deliver its text.
pub(super) enum TextError {
    /// Nothing was sent, so another route may type the text.
    Unavailable(anyhow::Error),
    /// Input may have started, so no route may replay it.
    Refused(anyhow::Error),
}

/// Literal text on printable physical keys, in one virtual-keyboard lifetime.
/// Each keymap is bounded; it changes only between completed key pairs.
pub(super) fn type_text(text: &str, gap: std::time::Duration) -> Result<(), TextError> {
    // KWin's bound input filter observes only libei, never virtual keyboards.
    if super::kwin_gate::armed() {
        return Err(TextError::Unavailable(anyhow::anyhow!(
            "KWin input goes through libei"
        )));
    }
    let text = super::text_keys::typable_text(text).map_err(TextError::Refused)?;
    let chars: Vec<char> = text.chars().collect();
    let Some(first) = chars.chunks(TEXT_CODES.len()).next() else {
        return Ok(());
    };
    let mut started = false;
    let result = with_keyboard(&text_keymap(first), |keyboard, queue, state| {
        started = true;
        // Match the wlroots first-event settle used by wtype_hotkey_args:
        // the compositor round trip does not acknowledge Chromium's own
        // keyboard/focus handoff. Prime once per keyboard, not per keymap.
        send_key(keyboard, queue, state, 42, KEY_PRESSED)?;
        send_key(keyboard, queue, state, 42, KEY_RELEASED)?;
        crate::interaction::pause(std::time::Duration::from_millis(30));
        for (part, chars) in chars.chunks(TEXT_CODES.len()).enumerate() {
            if part > 0 {
                let map = text_keymap(chars);
                let file = keymap_file(&map)?;
                keyboard.keymap(1, file.as_fd(), map.len() as u32 + 1);
                queue.roundtrip(state)?;
            }
            for code in TEXT_CODES.iter().take(chars.len()) {
                send_key(keyboard, queue, state, *code, KEY_PRESSED)?;
                send_key(keyboard, queue, state, *code, KEY_RELEASED)?;
                crate::interaction::pause(gap);
            }
        }
        Ok(())
    });
    result.map_err(|error| {
        if started {
            TextError::Refused(
                error.context("text input may be partial; read the field before retrying"),
            )
        } else {
            TextError::Unavailable(error)
        }
    })
}

pub(super) fn hotkey(modifiers: &[String], key: &str) -> anyhow::Result<()> {
    let transitions = hotkey_transitions(modifiers, key)?;
    with_keyboard(XKB_KEYMAP, |keyboard, queue, state| {
        send_key(keyboard, queue, state, 42, KEY_PRESSED)?;
        send_key(keyboard, queue, state, 42, KEY_RELEASED)?;
        for transition in transitions {
            send_key(
                keyboard,
                queue,
                state,
                transition.keycode,
                if transition.pressed {
                    KEY_PRESSED
                } else {
                    KEY_RELEASED
                },
            )?;
            keyboard.modifiers(transition.modifier_mask, 0, 0, 0);
            queue.roundtrip(state)?;
        }
        Ok(())
    })
}

fn with_keyboard(
    map: &str,
    work: impl FnOnce(
        &ZwpVirtualKeyboardV1,
        &mut wayland_client::EventQueue<State>,
        &mut State,
    ) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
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
    let keymap = keymap_file(map)?;
    keyboard.keymap(1, keymap.as_fd(), map.len() as u32 + 1);
    queue.roundtrip(&mut state)?;

    let result = work(&keyboard, &mut queue, &mut state);
    keyboard.destroy();
    let cleanup = queue
        .roundtrip(&mut state)
        .map(|_| ())
        .map_err(anyhow::Error::from);
    result.and(cleanup)
}

fn send_key(
    keyboard: &ZwpVirtualKeyboardV1,
    queue: &mut wayland_client::EventQueue<State>,
    state: &mut State,
    keycode: u32,
    key_state: u32,
) -> anyhow::Result<()> {
    keyboard.key(super::event_time_ms(), keycode, key_state);
    queue.roundtrip(state)?;
    crate::interaction::pause(std::time::Duration::from_millis(4));
    Ok(())
}

fn keymap_file(map: &str) -> anyhow::Result<File> {
    let name = CString::new("cua-driver-keymap")?;
    let fd = unsafe { libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC) };
    if fd < 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    let mut file = unsafe { File::from_raw_fd(fd) };
    file.write_all(map.as_bytes())?;
    file.write_all(&[0])?;
    file.seek(SeekFrom::Start(0))?;
    Ok(file)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct KeyTransition {
    keycode: u32,
    pressed: bool,
    modifier_mask: u32,
}

fn hotkey_transitions(modifiers: &[String], key: &str) -> anyhow::Result<Vec<KeyTransition>> {
    let mut modifier_mask = 0;
    let mut modifier_keys = Vec::with_capacity(modifiers.len());
    for modifier in modifiers {
        let (keycode, mask) = match modifier.as_str() {
            "ctrl" => (29, 4),
            "shift" => (42, 1),
            "alt" => (56, 8),
            "logo" => (125, 64),
            other => anyhow::bail!("unsupported Wayland modifier '{other}'"),
        };
        modifier_keys.push((keycode, mask));
    }
    let keycode = super::key_to_evdev(key)
        .ok_or_else(|| anyhow::anyhow!("no evdev keycode mapping for key '{key}'"))?;
    let mut transitions = Vec::with_capacity(modifier_keys.len() * 2 + 2);
    for (modifier_key, mask) in &modifier_keys {
        modifier_mask |= mask;
        transitions.push(KeyTransition {
            keycode: *modifier_key,
            pressed: true,
            modifier_mask,
        });
    }
    transitions.push(KeyTransition {
        keycode,
        pressed: true,
        modifier_mask,
    });
    transitions.push(KeyTransition {
        keycode,
        pressed: false,
        modifier_mask,
    });
    for (modifier_key, mask) in modifier_keys.iter().rev() {
        modifier_mask &= !mask;
        transitions.push(KeyTransition {
            keycode: *modifier_key,
            pressed: false,
            modifier_mask,
        });
    }
    Ok(transitions)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn literal_keymaps_compile_and_keep_symbols_on_printable_positions() {
        use crate::wayland::xkb;
        let text: Vec<char> = "Alpha Desk! Az@#$ 123 user@example.com\n\té中"
            .chars()
            .collect();
        for chars in text.chunks(TEXT_CODES.len()) {
            let context = xkb::Context::new(0);
            let map = xkb::Keymap::new_from_string(
                &context,
                text_keymap(chars),
                xkb::KEYMAP_FORMAT_TEXT_V1,
                xkb::KEYMAP_COMPILE_NO_FLAGS,
            )
            .expect("literal keymap compiles");
            for (code, ch) in TEXT_CODES.iter().zip(chars) {
                assert!(![1, 14, 15, 28, 29, 42, 54, 56, 58].contains(code));
                let symbols = map.key_get_syms_by_level(xkb::Keycode::new(code + 8), 0, 0);
                let expected = match ch {
                    '\n' => 0xff0d,
                    '\t' => 0xff09,
                    c if u32::from(*c) <= 0xff => u32::from(*c),
                    c => 0x0100_0000 | u32::from(*c),
                };
                assert_eq!(
                    symbols.iter().map(|s| s.raw()).collect::<Vec<_>>(),
                    [expected]
                );
            }
        }
    }

    #[test]
    fn printable_positions_are_unique_and_each_map_is_bounded() {
        let mut codes = TEXT_CODES.to_vec();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), TEXT_CODES.len());
        let chars: Vec<char> = (0x20..0x120).filter_map(char::from_u32).collect();
        for part in chars.chunks(TEXT_CODES.len()) {
            assert!(text_keymap(part).len() < 8192);
        }
    }

    #[test]
    fn chord_uses_physical_digit7_and_balanced_modifiers() {
        assert_eq!(
            hotkey_transitions(&["ctrl".into(), "shift".into()], "7").unwrap(),
            [
                KeyTransition {
                    keycode: 29,
                    pressed: true,
                    modifier_mask: 4
                },
                KeyTransition {
                    keycode: 42,
                    pressed: true,
                    modifier_mask: 5
                },
                KeyTransition {
                    keycode: 8,
                    pressed: true,
                    modifier_mask: 5
                },
                KeyTransition {
                    keycode: 8,
                    pressed: false,
                    modifier_mask: 5
                },
                KeyTransition {
                    keycode: 42,
                    pressed: false,
                    modifier_mask: 4
                },
                KeyTransition {
                    keycode: 29,
                    pressed: false,
                    modifier_mask: 0
                },
            ]
        );
    }
}
