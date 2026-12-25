// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

/// Return the Windows virtual-key code for an ASCII letter or digit.
///
/// Windows defines these codes as the corresponding uppercase ASCII value,
/// independent of the active keyboard layout.
pub(crate) fn ascii_alphanumeric_virtual_key_code(key: &str) -> Option<u16> {
    let [byte] = key.as_bytes() else {
        return None;
    };
    match byte {
        b'a'..=b'z' => Some((byte - b'a' + b'A') as u16),
        b'A'..=b'Z' | b'0'..=b'9' => Some(*byte as u16),
        _ => None,
    }
}

/// Return the physical Windows OEM virtual-key code for standard US-ANSI
/// punctuation used in modifier chords (`ctrl+/`, `ctrl+[`, `ctrl+]`,
/// `ctrl+-`, `ctrl+=`, `ctrl+;`, ``ctrl+` ``).
///
/// On non-Latin Windows layouts such as Russian (`ЙЦУКЕН`), keys like `[`,
/// `]`, `;`, `'`, and `` ` `` produce Cyrillic letters, so `VkKeyScanW`
/// returns `-1` (`Unknown key`), and `/` resolves to `Shift+VK_OEM_5` instead
/// of `VK_OEM_2`. Resolving these OEM virtual-key codes directly keeps
/// modifier chords working regardless of the daemon thread's active layout,
/// while unmodified single-character presses still flow through
/// `resolve_press` (`VkKeyScanExW` / Unicode text fallback).
pub(crate) fn ascii_oem_punctuation_virtual_key_code(key: &str) -> Option<u16> {
    let [byte] = key.as_bytes() else {
        return None;
    };
    match byte {
        b';' => Some(0xBA),  // VK_OEM_1
        b'=' => Some(0xBB),  // VK_OEM_PLUS
        b',' => Some(0xBC),  // VK_OEM_COMMA
        b'-' => Some(0xBD),  // VK_OEM_MINUS
        b'.' => Some(0xBE),  // VK_OEM_PERIOD
        b'/' => Some(0xBF),  // VK_OEM_2
        b'`' => Some(0xC0),  // VK_OEM_3
        b'[' => Some(0xDB),  // VK_OEM_4
        b'\\' => Some(0xDC), // VK_OEM_5
        b']' => Some(0xDD),  // VK_OEM_6
        b'\'' => Some(0xDE), // VK_OEM_7
        _ => None,
    }
}

/// The virtual key that types a character unshifted on the target's layout,
/// given that character's `VkKeyScanExW` result on that layout.
///
/// `None` means the key cannot be sent as a plain virtual key: the layout has
/// no key for the character (-1, whose shift byte is also set), it needs a
/// shift state, or it is only on the numpad, which types a navigation key
/// when NumLock is off.
pub(crate) fn unshifted_layout_key(vk_scan: i16) -> Option<u16> {
    let [vk, shift_state] = vk_scan.to_le_bytes();
    (shift_state == 0 && !(0x60..=0x6F).contains(&vk)).then_some(vk as u16)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unshifted_key_on_the_layout_is_sent_as_that_key() {
        // US: 'a' is VK_A, '/' is VK_OEM_2; F1 sits just past the numpad range.
        assert_eq!(unshifted_layout_key(0x0041), Some(0x41));
        assert_eq!(unshifted_layout_key(0x00BF), Some(0xBF));
        assert_eq!(unshifted_layout_key(0x0070), Some(0x70));
    }

    #[test]
    fn character_the_layout_cannot_type_unshifted_has_no_key() {
        // Thai Kedmanee has no key for 'a'.
        assert_eq!(unshifted_layout_key(-1), None);
        // AZERTY types '3' with Shift+VK_3; US types 'A' with Shift+VK_A.
        assert_eq!(unshifted_layout_key(0x0133), None);
        assert_eq!(unshifted_layout_key(0x0141), None);
        // Thai Kedmanee only has '3' on the numpad (VK_NUMPAD3); the whole
        // numpad range through VK_DIVIDE is excluded.
        assert_eq!(unshifted_layout_key(0x0063), None);
        assert_eq!(unshifted_layout_key(0x0060), None);
        assert_eq!(unshifted_layout_key(0x006F), None);
    }

    #[test]
    fn ignores_non_alphanumeric_or_multi_character_names() {
        for key in ["", " ", "/", "return", "é"] {
            assert_eq!(ascii_alphanumeric_virtual_key_code(key), None);
        }
    }

    #[test]
    fn maps_standard_oem_punctuation_independent_of_keyboard_layout() {
        // Keys that become Cyrillic letters or shifted symbols on Russian ЙЦУКЕН
        // must still resolve to their physical Windows OEM virtual-key codes for
        // modifier chords such as ctrl+/, ctrl+[, ctrl+], ctrl+-, ctrl+=.
        assert_eq!(ascii_oem_punctuation_virtual_key_code(";"), Some(0xBA));
        assert_eq!(ascii_oem_punctuation_virtual_key_code("="), Some(0xBB));
        assert_eq!(ascii_oem_punctuation_virtual_key_code(","), Some(0xBC));
        assert_eq!(ascii_oem_punctuation_virtual_key_code("-"), Some(0xBD));
        assert_eq!(ascii_oem_punctuation_virtual_key_code("."), Some(0xBE));
        assert_eq!(ascii_oem_punctuation_virtual_key_code("/"), Some(0xBF));
        assert_eq!(ascii_oem_punctuation_virtual_key_code("`"), Some(0xC0));
        assert_eq!(ascii_oem_punctuation_virtual_key_code("["), Some(0xDB));
        assert_eq!(ascii_oem_punctuation_virtual_key_code("\\"), Some(0xDC));
        assert_eq!(ascii_oem_punctuation_virtual_key_code("]"), Some(0xDD));
        assert_eq!(ascii_oem_punctuation_virtual_key_code("'"), Some(0xDE));
    }

    #[test]
    fn oem_punctuation_ignores_letters_names_and_non_ascii() {
        for key in ["", "a", "0", " ", "enter", "ж", "х"] {
            assert_eq!(ascii_oem_punctuation_virtual_key_code(key), None);
        }
    }
}
