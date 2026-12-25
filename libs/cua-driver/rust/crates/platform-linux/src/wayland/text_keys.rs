// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What typing text with key presses means on Wayland, shared by the libei and
//! virtual keyboards: which characters can be typed, what the
//! keys and modifiers of a chord are called, and how a string is refused.

use std::borrow::Cow;

use super::xkb::{xkb1, Keysym, Xkb1};
use anyhow::{anyhow, Result};

/// How every refused string's message ends.
pub(crate) const NOTHING_TYPED: &str = "nothing was typed";

/// A string that goes out whole or not at all, on every compositor.
pub(in crate::wayland) fn refused(detail: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("foreground_unavailable: {detail}; {NOTHING_TYPED}")
}

/// `text` with every line ending a line feed, so a Windows line ending is one
/// press of Return on every compositor.
pub(in crate::wayland) fn with_line_feeds(text: &str) -> Cow<'_, str> {
    if text.contains('\r') {
        Cow::Owned(text.replace("\r\n", "\n").replace('\r', "\n"))
    } else {
        Cow::Borrowed(text)
    }
}

/// The keysym that types `c`. A line feed and a tab are the Return and Tab
/// keys; any other control character is refused, so it never runs as a command
/// in the app (`\u{8}` would press Backspace).
pub(in crate::wayland) fn text_sym(xkb: &Xkb1, c: char) -> Result<Keysym> {
    match c {
        '\n' => Ok(Keysym::Return),
        '\t' => Ok(Keysym::Tab),
        c if c.is_control() => Err(refused(format!(
            "control character U+{:04X} cannot be typed",
            u32::from(c)
        ))),
        // SAFETY: xkb_utf32_to_keysym takes any value and reads nothing else.
        c => match Keysym::new(unsafe { (xkb.xkb_utf32_to_keysym)(u32::from(c)) }) {
            sym if sym.raw() == 0 => Err(refused(format!("U+{:04X} has no keysym", u32::from(c)))),
            sym => Ok(sym),
        },
    }
}

/// `text` as it goes out on a route that types by itself, such as `wtype`: refused
/// if any of it can't be typed, with line endings made line feeds.
pub(in crate::wayland) fn typable_text(text: &str) -> Result<Cow<'_, str>> {
    let xkb = xkb1()?;
    let text = with_line_feeds(text);
    for c in text.chars() {
        text_sym(xkb, c)?;
    }
    Ok(text)
}

/// A modifier a chord can hold, and what each keyboard route calls it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::wayland) enum Modifier {
    Ctrl,
    Shift,
    Alt,
    Logo,
}

impl Modifier {
    /// The modifier `key` names, in any case.
    pub(in crate::wayland) fn named(key: &str) -> Option<Self> {
        Some(match key.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => Self::Ctrl,
            "alt" => Self::Alt,
            "shift" => Self::Shift,
            "super" | "meta" | "cmd" | "command" | "win" | "windows" => Self::Logo,
            _ => return None,
        })
    }

    /// The name `wtype -M` and the nested compositor's control socket take.
    pub(in crate::wayland) fn name(self) -> &'static str {
        match self {
            Self::Ctrl => "ctrl",
            Self::Shift => "shift",
            Self::Alt => "alt",
            Self::Logo => "logo",
        }
    }

    /// Its left key's evdev code (`KEY_LEFTCTRL` and so on).
    pub(in crate::wayland) fn key(self) -> u32 {
        match self {
            Self::Ctrl => 29,
            Self::Shift => 42,
            Self::Alt => 56,
            Self::Logo => 125,
        }
    }

    /// Its keysym's name.
    fn keysym(self) -> &'static str {
        match self {
            Self::Ctrl => "Control_L",
            Self::Shift => "Shift_L",
            Self::Alt => "Alt_L",
            Self::Logo => "Super_L",
        }
    }

    /// Its bit in the standard evdev keymap, where the real modifiers are
    /// Shift, Lock, Control and Mod1 to Mod5.
    fn bit(self) -> u32 {
        match self {
            Self::Shift => 1,
            Self::Ctrl => 1 << 2,
            Self::Alt => 1 << 3,
            Self::Logo => 1 << 6,
        }
    }
}

/// Split a `keys` array into the modifiers it holds and its final key, the one
/// non-modifier in the list.
pub(in crate::wayland) fn partition_modifiers(
    keys: &[String],
) -> anyhow::Result<(Vec<Modifier>, String)> {
    let final_key = keys
        .iter()
        .rev()
        .find(|key| Modifier::named(key).is_none())
        .cloned()
        .ok_or_else(|| anyhow::anyhow!("hotkey requires at least one non-modifier key"))?;
    let modifiers = keys.iter().filter_map(|key| Modifier::named(key)).collect();
    Ok((modifiers, final_key))
}

/// One physical key of a chord going down or up, and the modifiers held after
/// it as a mask of the standard evdev keymap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ChordKey {
    pub(super) code: u32,
    pub(super) pressed: bool,
    pub(super) held: u32,
}

/// A chord as balanced key transitions: each modifier down once, the key down
/// and up, and the modifiers up in reverse. A modifier that is also the final
/// key is pressed only as that key.
pub(super) fn chord(modifiers: &[Modifier], code: u32) -> Vec<ChordKey> {
    let mut held: Vec<Modifier> = Vec::with_capacity(modifiers.len());
    for modifier in modifiers {
        if !held.contains(modifier) && modifier.key() != code {
            held.push(*modifier);
        }
    }
    let mask = |held: &[Modifier]| held.iter().fold(0, |mask, held| mask | held.bit());
    let transition = |code, pressed, held| ChordKey {
        code,
        pressed,
        held,
    };
    let down = (0..held.len()).map(|at| transition(held[at].key(), true, mask(&held[..=at])));
    let up = (0..held.len())
        .rev()
        .map(|at| transition(held[at].key(), false, mask(&held[..at])));
    let all = mask(&held);
    down.chain([transition(code, true, all), transition(code, false, all)])
        .chain(up)
        .collect()
}

/// Map cua key names to X keysym names that `wtype -k` understands. Unknown
/// values pass through (single characters and valid keysym names work as-is).
pub(super) fn key_to_keysym(key: &str) -> String {
    if let Some(modifier) = Modifier::named(key) {
        return modifier.keysym().to_owned();
    }
    match key.to_lowercase().as_str() {
        "enter" | "return" => "Return",
        "tab" => "Tab",
        "esc" | "escape" => "Escape",
        "space" => "space",
        "backspace" => "BackSpace",
        "delete" | "del" => "Delete",
        "up" => "Up",
        "down" => "Down",
        "left" => "Left",
        "right" => "Right",
        "home" => "Home",
        "end" => "End",
        "pageup" | "page_up" => "Prior",
        "pagedown" | "page_down" => "Next",
        _ => return key.to_string(),
    }
    .to_string()
}

/// Map cua key names to Linux evdev keycodes for the libei `press_key` path
/// (libei emulates raw evdev, not X keysyms). Mirrors [`key_to_keysym`] but
/// emits `linux/input-event-codes.h` values. Returns `None` for keys with no
/// known mapping so the caller can fail loudly.
pub(super) fn key_to_evdev(key: &str) -> Option<u32> {
    if let Some(modifier) = Modifier::named(key) {
        return Some(modifier.key());
    }
    let code = match key.to_lowercase().as_str() {
        "enter" | "return" => 28,        // KEY_ENTER
        "tab" => 15,                     // KEY_TAB
        "esc" | "escape" => 1,           // KEY_ESC
        "space" => 57,                   // KEY_SPACE
        "backspace" => 14,               // KEY_BACKSPACE
        "delete" | "del" => 111,         // KEY_DELETE
        "up" => 103,                     // KEY_UP
        "down" => 108,                   // KEY_DOWN
        "left" => 105,                   // KEY_LEFT
        "right" => 106,                  // KEY_RIGHT
        "home" => 102,                   // KEY_HOME
        "end" => 107,                    // KEY_END
        "pageup" | "page_up" => 104,     // KEY_PAGEUP
        "pagedown" | "page_down" => 109, // KEY_PAGEDOWN
        // Raw evdev shortcuts need physical punctuation keys too (e.g. Ctrl+,).
        // Shifted symbols require an explicit Shift modifier; mapping them to
        // an unshifted key here would silently emit a different shortcut.
        "-" | "minus" | "dash" => 12,            // KEY_MINUS
        "=" | "equal" | "equals" => 13,          // KEY_EQUAL
        "[" | "bracketleft" => 26,               // KEY_LEFTBRACE
        "]" | "bracketright" => 27,              // KEY_RIGHTBRACE
        ";" | "semicolon" => 39,                 // KEY_SEMICOLON
        "'" | "apostrophe" | "quoteright" => 40, // KEY_APOSTROPHE
        "`" | "grave" | "quoteleft" => 41,       // KEY_GRAVE
        "\\" | "backslash" => 43,                // KEY_BACKSLASH
        "," | "comma" => 51,                     // KEY_COMMA
        "." | "period" | "dot" => 52,            // KEY_DOT
        "/" | "slash" => 53,                     // KEY_SLASH
        // Letters a-z. evdev codes follow the QWERTY scancode layout, not the
        // alphabet, so each is listed explicitly (linux/input-event-codes.h).
        "a" => 30, // KEY_A
        "b" => 48, // KEY_B
        "c" => 46, // KEY_C
        "d" => 32, // KEY_D
        "e" => 18, // KEY_E
        "f" => 33, // KEY_F
        "g" => 34, // KEY_G
        "h" => 35, // KEY_H
        "i" => 23, // KEY_I
        "j" => 36, // KEY_J
        "k" => 37, // KEY_K
        "l" => 38, // KEY_L
        "m" => 50, // KEY_M
        "n" => 49, // KEY_N
        "o" => 24, // KEY_O
        "p" => 25, // KEY_P
        "q" => 16, // KEY_Q
        "r" => 19, // KEY_R
        "s" => 31, // KEY_S
        "t" => 20, // KEY_T
        "u" => 22, // KEY_U
        "v" => 47, // KEY_V
        "w" => 17, // KEY_W
        "x" => 45, // KEY_X
        "y" => 21, // KEY_Y
        "z" => 44, // KEY_Z
        // Digits. KEY_1=2 .. KEY_9=10, KEY_0=11 (input-event-codes.h).
        "1" => 2,  // KEY_1
        "2" => 3,  // KEY_2
        "3" => 4,  // KEY_3
        "4" => 5,  // KEY_4
        "5" => 6,  // KEY_5
        "6" => 7,  // KEY_6
        "7" => 8,  // KEY_7
        "8" => 9,  // KEY_8
        "9" => 10, // KEY_9
        "0" => 11, // KEY_0
        // Function keys. KEY_F1=59 .. KEY_F10=68, then KEY_F11=87, KEY_F12=88.
        "f1" => 59,
        "f2" => 60,
        "f3" => 61,
        "f4" => 62,
        "f5" => 63,
        "f6" => 64,
        "f7" => 65,
        "f8" => 66,
        "f9" => 67,
        "f10" => 68,
        "f11" => 87,
        "f12" => 88,
        _ => return None,
    };
    Some(code)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn chord_uses_physical_digit7_and_balanced_modifiers() {
        let transitions = chord(
            &[Modifier::Ctrl, Modifier::Shift],
            key_to_evdev("7").unwrap(),
        );
        let expected = [
            (29, true, 4),
            (42, true, 5),
            (8, true, 5),
            (8, false, 5),
            (42, false, 4),
            (29, false, 0),
        ]
        .map(|(code, pressed, held)| ChordKey {
            code,
            pressed,
            held,
        });
        assert_eq!(transitions, expected);
    }

    #[test]
    fn punctuation_shortcuts_preserve_modifiers_without_implicit_shift() {
        for (keys, expected_mods, physical_key) in [
            (
                vec!["Ctrl", ","],
                vec![Modifier::Ctrl],
                evdev::Key::KEY_COMMA,
            ),
            (
                vec!["Ctrl", "Comma"],
                vec![Modifier::Ctrl],
                evdev::Key::KEY_COMMA,
            ),
            (
                vec!["Ctrl", "/"],
                vec![Modifier::Ctrl],
                evdev::Key::KEY_SLASH,
            ),
            (
                vec!["Ctrl", "Shift", "/"],
                vec![Modifier::Ctrl, Modifier::Shift],
                evdev::Key::KEY_SLASH,
            ),
        ] {
            let keys = keys.into_iter().map(String::from).collect::<Vec<_>>();
            let (mods, key) = partition_modifiers(&keys).unwrap();
            assert_eq!(mods, expected_mods);
            assert_eq!(key_to_evdev(&key), Some(u32::from(physical_key.code())));
        }

        for shifted in ["?", ":", "+"] {
            assert_eq!(key_to_evdev(shifted), None);
        }
    }

    #[test]
    fn standalone_modifiers_map_to_native_keyboard_keys() {
        for (aliases, keysym, evdev) in [
            (&["ctrl", "control"][..], "Control_L", 29),
            (&["alt"][..], "Alt_L", 56),
            (&["shift"][..], "Shift_L", 42),
            (
                &["super", "meta", "cmd", "command", "win", "windows"][..],
                "Super_L",
                125,
            ),
        ] {
            for alias in aliases {
                for key in [alias.to_string(), alias.to_uppercase()] {
                    assert_eq!(key_to_keysym(&key), keysym, "wtype key {key}");
                    assert_eq!(key_to_evdev(&key), Some(evdev), "libei key {key}");
                }
            }
        }
        assert_eq!(key_to_keysym("Super_R"), "Super_R");
    }
}
