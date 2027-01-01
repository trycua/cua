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

/// The virtual key that types an ASCII punctuation character on the US layout.
///
/// Other layouts move these characters: UK types `'` with VK_OEM_3. Chords
/// send this key only when the target's layout is no guide; see
/// [`punctuation_chord_virtual_key_code`].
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

/// The virtual key to press for a chord with an ASCII punctuation character,
/// given its US key, its `VkKeyScanExW` result on the target's layout, and the
/// same result for 'a'.
///
/// A layout that does not type 'a' unshifted is non-Latin, and apps read its
/// chords by US key: Russian types '.' with VK_OEM_2, which they take as
/// ctrl+/.
pub(crate) fn punctuation_chord_virtual_key_code(
    us_vk: u16,
    vk_scan: i16,
    a_scan: impl FnOnce() -> i16,
) -> u16 {
    match unshifted_layout_key(vk_scan) {
        Some(vk) if vk != us_vk && unshifted_layout_key(a_scan()).is_some() => vk,
        _ => us_vk,
    }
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
    fn maps_ascii_punctuation_to_us_virtual_keys() {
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

    #[test]
    fn punctuation_chord_uses_the_us_key_on_a_non_latin_layout() {
        // Russian has no '[', types '.' with VK_OEM_2 and '/' with
        // Shift+VK_OEM_5, and has no 'a'.
        assert_eq!(punctuation_chord_virtual_key_code(0xDB, -1, || -1), 0xDB);
        assert_eq!(
            punctuation_chord_virtual_key_code(0xBE, 0x00BF, || -1),
            0xBE
        );
        assert_eq!(
            punctuation_chord_virtual_key_code(0xBF, 0x01DC, || -1),
            0xBF
        );
    }

    #[test]
    fn punctuation_chord_follows_a_latin_layout() {
        // UK "'" and '`', then AZERTY ';'.
        for (us_vk, vk_scan, vk) in [
            (0xDE, 0x00C0, 0xC0),
            (0xC0, 0x00DF, 0xDF),
            (0xBA, 0x00BE, 0xBE),
        ] {
            assert_eq!(
                punctuation_chord_virtual_key_code(us_vk, vk_scan, || 0x0041),
                vk
            );
        }
    }

    #[test]
    fn punctuation_chord_uses_the_us_key_when_the_layout_needs_shift() {
        // German '/' is Shift+7 and '=' is Shift+0.
        assert_eq!(
            punctuation_chord_virtual_key_code(0xBF, 0x0137, || 0x0041),
            0xBF
        );
        assert_eq!(
            punctuation_chord_virtual_key_code(0xBB, 0x0130, || 0x0041),
            0xBB
        );
    }

    #[test]
    fn punctuation_chord_on_its_us_key_does_not_look_up_the_letter() {
        assert_eq!(
            punctuation_chord_virtual_key_code(0xBF, 0x00BF, || panic!("looked up 'a'")),
            0xBF
        );
    }
}
