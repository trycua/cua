// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What typing text with key presses means on Wayland, shared by the libei and
//! niri keyboards: which characters can be typed, which keys apps receive, the
//! key and modifiers that type a symbol, and how a string is refused.

use std::borrow::Cow;
use std::ops::RangeInclusive;
use std::sync::OnceLock;

use super::xkb;
use super::xkb::ffi as xkb_ffi;
use anyhow::{anyhow, Result};

/// An evdev code is its xkb keycode minus this.
pub(in crate::wayland) const EVDEV_OFFSET: u32 = 8;

/// The evdev codes up to the highest keycode X11 clients can receive (255) that
/// Chromium gives a DOM `code` (the rows of
/// `ui/events/keycodes/dom/dom_code_data.inc` with an evdev code and a code
/// string). Chromium and Electron drop a key without one.
pub(in crate::wayland) const CHROMIUM_CODES: [RangeInclusive<u32>; 22] = [
    1..=83,
    85..=94,
    96..=100,
    102..=111,
    113..=117,
    119..=129,
    131..=138,
    140..=140,
    142..=144,
    155..=156,
    158..=159,
    161..=161,
    163..=168,
    171..=173,
    179..=180,
    183..=194,
    201..=201,
    207..=208,
    217..=217,
    224..=225,
    227..=227,
    231..=233,
];

pub(in crate::wayland) fn evdev_in(code: xkb::Keycode, ranges: &[RangeInclusive<u32>]) -> bool {
    code.raw()
        .checked_sub(EVDEV_OFFSET)
        .is_some_and(|evdev| ranges.iter().any(|range| range.contains(&evdev)))
}

/// Whether Chromium receives evdev `code`, which X11 apps then do too. A symbol
/// a layout has only on other keys, such as US's `EuroSign` on `<I443>` (evdev
/// 435), cannot reach every app.
pub(in crate::wayland) fn chromium_receives(code: u32) -> bool {
    CHROMIUM_CODES.iter().any(|range| range.contains(&code))
}

/// Whether evdev `code` is on the main typing block: the row keys, the space
/// bar, the 102nd key and the two extra keys of JIS and ABNT layouts.
pub(in crate::wayland) fn is_typing_key(code: u32) -> bool {
    matches!(code, 1..=53 | 57 | 86 | 89 | 124)
}

/// How every refused string's message ends.
pub(crate) const NOTHING_TYPED: &str = "nothing was typed";

/// A string that goes out whole or not at all, on every compositor.
pub(in crate::wayland) fn refused(detail: impl std::fmt::Display) -> anyhow::Error {
    anyhow!("foreground_unavailable: {detail}; {NOTHING_TYPED}")
}

super::dynamic_library::entry_points! { Xkb1, xkb_ffi, {
    xkb_utf32_to_keysym: fn(u32) -> u32;
    xkb_keymap_key_get_mods_for_level: fn(*mut xkb_ffi::xkb_keymap, u32, u32, u32, *mut u32, usize) -> usize;
}}

/// libxkbcommon 1.0's two functions typing needs. Importing them would stop
/// cua-driver and the SDK library from loading at all with an older
/// libxkbcommon, such as Ubuntu 20.04's 0.10, so they are looked up at run time
/// and typing refuses without them.
pub(in crate::wayland) fn xkb1() -> Result<&'static Xkb1> {
    // The process already links libxkbcommon.so.0, and opening it again returns
    // that library, also when the SDK library was loaded RTLD_LOCAL. Its symbols
    // cannot change, so a failure is cached as well.
    static LOADED: OnceLock<Result<Xkb1>> = OnceLock::new();
    LOADED
        .get_or_init(|| load_xkb1("libxkbcommon.so.0"))
        .as_ref()
        .map_err(|error| anyhow!("{error}"))
}

fn load_xkb1(soname: &str) -> Result<Xkb1> {
    // SAFETY: libxkbcommon has no load-time initialisers with preconditions.
    unsafe { Xkb1::open(soname) }.map_err(|_| {
        refused("typing needs libxkbcommon 1.0 or later (libxkbcommon0 on Debian and Ubuntu)")
    })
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
pub(in crate::wayland) fn text_sym(xkb: &Xkb1, c: char) -> Result<xkb::Keysym> {
    match c {
        '\n' => Ok(xkb::Keysym::Return),
        '\t' => Ok(xkb::Keysym::Tab),
        c if c.is_control() => Err(refused(format!(
            "control character U+{:04X} cannot be typed",
            u32::from(c)
        ))),
        // SAFETY: xkb_utf32_to_keysym takes any value and reads nothing else.
        c => match xkb::Keysym::new(unsafe { (xkb.xkb_utf32_to_keysym)(u32::from(c)) }) {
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

pub(in crate::wayland) fn level_mods(
    xkb: &Xkb1,
    map: &xkb::Keymap,
    code: xkb::Keycode,
    layout: u32,
    level: u32,
) -> Vec<u32> {
    let mut masks = [0_u32; 32];
    // SAFETY: `map` holds a live keymap, and `masks` has room for `masks.len()` masks.
    let count = unsafe {
        (xkb.xkb_keymap_key_get_mods_for_level)(
            map.as_ptr(),
            code.raw(),
            layout,
            level,
            masks.as_mut_ptr(),
            masks.len(),
        )
    };
    masks.iter().take(count).copied().collect()
}

/// The modifiers apps read as commands, whatever the key's symbol: Alt+`÷` is a
/// shortcut, not a typed `÷`.
fn command_modifiers(map: &xkb::Keymap) -> u32 {
    [xkb::MOD_NAME_CTRL, xkb::MOD_NAME_ALT, xkb::MOD_NAME_LOGO]
        .into_iter()
        .map(|name| 1_u32.checked_shl(map.mod_get_index(name)).unwrap_or(0))
        .fold(0, |mask, bit| mask | bit)
}

/// The key that types `sym` in layout `group`: one Chromium receives first, then
/// one on the main typing block, then the fewest modifiers, then the lowest
/// code. `us` also has `(` and `)` with no modifier on keypad keys, which
/// terminals can read as commands, and `$` on a media key that X11 apps drop.
///
/// `reach` is asked about each key and modifier mask the keymap offers for
/// `sym`. It proves that the mask really types `sym` on that keyboard, and
/// returns how many modifiers it takes and its own answer, which comes back with
/// the key's evdev code.
pub(in crate::wayland) fn find_key<T>(
    xkb: &Xkb1,
    map: &xkb::Keymap,
    group: u32,
    sym: xkb::Keysym,
    mut reach: impl FnMut(xkb::Keycode, u32) -> Option<(u32, T)>,
) -> Option<(u32, T)> {
    let commands = command_modifiers(map);
    let mut best: Option<((bool, bool, u32, u32), T)> = None;
    for raw in map.min_keycode().raw().max(EVDEV_OFFSET)..=map.max_keycode().raw() {
        let code = xkb::Keycode::new(raw);
        for level in 0..map.num_levels_for_key(code, group) {
            if map.key_get_syms_by_level(code, group, level) != [sym] {
                continue;
            }
            for mask in level_mods(xkb, map, code, group, level) {
                if mask & commands != 0 {
                    continue;
                }
                let Some((modifiers, answer)) = reach(code, mask) else {
                    continue;
                };
                let evdev = raw - EVDEV_OFFSET;
                let rank = (
                    !chromium_receives(evdev),
                    !is_typing_key(evdev),
                    modifiers,
                    evdev,
                );
                // Codes are visited in order. No later level or key can beat
                // an unmodified main key, so don't probe its other modifiers.
                if rank == (false, false, 0, evdev) {
                    return Some((evdev, answer));
                }
                if best.as_ref().is_none_or(|(known, _)| rank < *known) {
                    best = Some((rank, answer));
                }
            }
        }
    }
    best.map(|((_, _, _, evdev), answer)| (evdev, answer))
}

fn state_in_group(map: &xkb::Keymap, group: u32, locked: u32) -> xkb::State {
    let mut state = xkb::State::new(map);
    state.update_mask(0, 0, locked, 0, 0, group);
    state
}

/// Keycodes in `map` whose evdev code Chromium receives, in ascending order.
fn chromium_keycodes(map: &xkb::Keymap) -> impl Iterator<Item = xkb::Keycode> {
    let min = map.min_keycode().raw().saturating_sub(EVDEV_OFFSET);
    let max = map.max_keycode().raw().checked_sub(EVDEV_OFFSET);
    CHROMIUM_CODES.into_iter().flat_map(move |range| {
        let (start, end) = match max {
            Some(max) => ((*range.start()).max(min), (*range.end()).min(max)),
            None => (1, 0),
        };
        (start..=end).map(|evdev| xkb::Keycode::new(evdev + EVDEV_OFFSET))
    })
}

/// One evdev key per distinct mask it depresses in this layout, preferring
/// the main typing block. Ignore presses that change locks or layout, or
/// hold any of the excluded modifiers.
pub(in crate::wayland) fn modifier_keys(
    map: &xkb::Keymap,
    group: u32,
    exclude: u32,
) -> Vec<(u32, u32)> {
    modifier_keys_except(map, group, exclude, None)
}

fn modifier_keys_except(
    map: &xkb::Keymap,
    group: u32,
    exclude: u32,
    skip_evdev: Option<u32>,
) -> Vec<(u32, u32)> {
    let mut state = state_in_group(map, group, 0);
    let mut found = Vec::new();
    for code in chromium_keycodes(map) {
        let evdev = code.raw() - EVDEV_OFFSET;
        if skip_evdev == Some(evdev) {
            continue;
        }
        let changed = state.update_key(code, xkb::KeyDirection::Down);
        if changed == 0 {
            continue;
        }
        let held = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
        let sticky = state.serialize_mods(xkb::STATE_MODS_LATCHED)
            | state.serialize_mods(xkb::STATE_MODS_LOCKED);
        let layout = state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE);
        if sticky == 0 && layout == group {
            if held != 0 && held & exclude == 0 {
                found.push((evdev, held));
            }
            // LatchMods can leave a modifier latched only on release. Reuse
            // the state only when the next probe will start clean.
            state.update_key(code, xkb::KeyDirection::Up);
            if state.serialize_mods(
                xkb::STATE_MODS_DEPRESSED | xkb::STATE_MODS_LATCHED | xkb::STATE_MODS_LOCKED,
            ) == 0
                && state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE) == group
            {
                continue;
            }
        }
        state = state_in_group(map, group, 0);
    }
    found.sort_by_key(|&(evdev, _)| (!is_typing_key(evdev), evdev));
    let mut keys: Vec<(u32, u32)> = Vec::new();
    for (evdev, held) in found {
        if keys.iter().all(|&(_, other)| other != held) {
            keys.push((evdev, held));
        }
    }
    keys
}

/// Ways to hold typing modifiers, fewest keys first, including none. Leave
/// out modifiers apps read as commands and bound the number of subsets.
pub(in crate::wayland) fn modifier_chords(map: &xkb::Keymap, group: u32) -> Vec<Vec<u32>> {
    modifier_chords_except(map, group, None)
}

fn modifier_chords_except(map: &xkb::Keymap, group: u32, skip_evdev: Option<u32>) -> Vec<Vec<u32>> {
    const MOST_MODIFIER_KEYS: usize = 5;
    let mut keys = modifier_keys_except(map, group, command_modifiers(map), skip_evdev);
    keys.truncate(MOST_MODIFIER_KEYS);
    let mut chords: Vec<Vec<u32>> = (0..1_u32 << keys.len())
        .map(|subset| {
            keys.iter()
                .enumerate()
                .filter(|(index, _)| subset & (1 << index) != 0)
                .map(|(_, &(evdev, _))| evdev)
                .collect()
        })
        .collect();
    chords.sort_by_key(Vec::len);
    chords
}

/// Try both press orders, keeping the one that works and its depressed mask.
/// Shift held first can turn an AltGr key into Multi_key, for example.
pub(in crate::wayland) fn modifier_order(
    map: &xkb::Keymap,
    group: u32,
    locked: u32,
    keys: &mut [u32],
    accepts: impl Fn(&xkb::State, u32) -> bool,
) -> Option<u32> {
    let check = |order: &[u32]| {
        let mut state = state_in_group(map, group, locked);
        for &key in order {
            state.update_key(
                xkb::Keycode::new(key + EVDEV_OFFSET),
                xkb::KeyDirection::Down,
            );
        }
        let depressed = state.serialize_mods(xkb::STATE_MODS_DEPRESSED);
        (state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE) == group
            && state.serialize_mods(xkb::STATE_MODS_LATCHED) == 0
            && state.serialize_mods(xkb::STATE_MODS_LOCKED) == locked
            && accepts(&state, depressed))
        .then_some(depressed)
    };
    match check(keys) {
        None if keys.len() > 1 => {
            keys.reverse();
            check(keys)
        }
        result => result,
    }
}

/// The shortest chord that types `sym` on `code` with the given locks.
/// Rejects chords that hold `code` itself so one key never transitions twice,
/// and falls back to rediscovering modifier keys without `code` when a
/// preferred key collides with the target.
pub(in crate::wayland) fn typing_modifiers(
    map: &xkb::Keymap,
    group: u32,
    locked: u32,
    chords: &[Vec<u32>],
    code: xkb::Keycode,
    sym: xkb::Keysym,
) -> Option<(Vec<u32>, u32)> {
    let target = code.raw().checked_sub(EVDEV_OFFSET);
    let try_chords = |chords: &[Vec<u32>]| {
        let mut collided_len = None;
        let found = chords.iter().find_map(|chord| {
            if target.is_some_and(|evdev| chord.contains(&evdev)) {
                collided_len.get_or_insert(chord.len());
                return None;
            }
            let mut order = chord.clone();
            let depressed = modifier_order(map, group, locked, &mut order, |state, _| {
                state.key_get_one_sym(code) == sym
            })?;
            Some((order, depressed))
        });
        (found, collided_len)
    };
    let (found, collided_len) = try_chords(chords);
    if let Some(min_collided) = collided_len {
        if found
            .as_ref()
            .is_none_or(|(order, _)| order.len() > min_collided)
        {
            let alt = modifier_chords_except(map, group, target);
            if let (Some(better), _) = try_chords(&alt) {
                if found
                    .as_ref()
                    .is_none_or(|(order, _)| better.0.len() < order.len())
                {
                    return Some(better);
                }
            }
        }
    }
    found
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

    /// Its name in an XKB keymap.
    pub(in crate::wayland) fn in_keymap(self) -> &'static str {
        match self {
            Self::Ctrl => xkb::MOD_NAME_CTRL,
            Self::Shift => xkb::MOD_NAME_SHIFT,
            Self::Alt => xkb::MOD_NAME_ALT,
            Self::Logo => xkb::MOD_NAME_LOGO,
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

/// The keysym of a chord's final key. A letter names its key whatever its
/// case, as the virtual-keyboard chord route reads it: `ctrl+A` is `ctrl+a`,
/// and Shift is held only when asked for.
pub(super) fn chord_keysym(key: &str) -> String {
    match key.as_bytes() {
        [letter] if letter.is_ascii_alphabetic() => key.to_ascii_lowercase(),
        _ => key_to_keysym(key),
    }
}

/// Named keys: the names callers use, the X keysym, and the evdev code
/// (`linux/input-event-codes.h`).
const NAMED_KEYS: [(&[&str], &str, u32); 14] = [
    (&["enter", "return"], "Return", 28),
    (&["tab"], "Tab", 15),
    (&["esc", "escape"], "Escape", 1),
    (&["space"], "space", 57),
    (&["backspace"], "BackSpace", 14),
    (&["delete", "del"], "Delete", 111),
    (&["up"], "Up", 103),
    (&["down"], "Down", 108),
    (&["left"], "Left", 105),
    (&["right"], "Right", 106),
    (&["home"], "Home", 102),
    (&["end"], "End", 107),
    (&["pageup", "page_up"], "Prior", 104),
    (&["pagedown", "page_down"], "Next", 109),
];

/// The symbol keys of a US keyboard by row: the evdev code of the row's first
/// key, then what its consecutive keys type without and with Shift.
const US_ROWS: [(u32, &str, &str); 4] = [
    (2, "1234567890-=", "!@#$%^&*()_+"),
    (16, "qwertyuiop[]", "QWERTYUIOP{}"),
    (30, "asdfghjkl;'`", "ASDFGHJKL:\"~"),
    (43, "\\zxcvbnm,./", "|ZXCVBNM<>?"),
];

/// Names of unshifted US punctuation. Raw evdev shortcuts need physical
/// punctuation keys too (e.g. Ctrl+,).
const PUNCTUATION: [(&[&str], char); 11] = [
    (&["minus", "dash"], '-'),
    (&["equal", "equals"], '='),
    (&["bracketleft"], '['),
    (&["bracketright"], ']'),
    (&["semicolon"], ';'),
    (&["apostrophe", "quoteright"], '\''),
    (&["grave", "quoteleft"], '`'),
    (&["backslash"], '\\'),
    (&["comma"], ','),
    (&["period", "dot"], '.'),
    (&["slash"], '/'),
];

/// `KEY_F1` to `KEY_F12`, whose codes are not consecutive.
const FUNCTION_KEYS: [u32; 12] = [59, 60, 61, 62, 63, 64, 65, 66, 67, 68, 87, 88];

fn named_key(key: &str) -> Option<(&'static str, u32)> {
    let key = key.to_lowercase();
    NAMED_KEYS
        .iter()
        .find(|(names, ..)| names.contains(&key.as_str()))
        .map(|&(_, keysym, code)| (keysym, code))
}

/// Map cua key names to X keysym names that `wtype -k` understands. Unknown
/// values pass through (single characters and valid keysym names work as-is).
pub(super) fn key_to_keysym(key: &str) -> String {
    let named = Modifier::named(key).map(Modifier::keysym);
    let named = named.or_else(|| Some(named_key(key)?.0));
    named.unwrap_or(key).to_owned()
}

/// Map cua key names to Linux evdev keycodes for the libei `press_key` path
/// (libei emulates raw evdev, not X keysyms), as [`key_to_keysym`] maps them to
/// keysyms. Returns `None` for keys with no known mapping so the caller can
/// fail loudly. Shifted symbols require an explicit Shift modifier; mapping
/// them to an unshifted key here would silently emit a different shortcut.
pub(super) fn key_to_evdev(key: &str) -> Option<u32> {
    let modifier = Modifier::named(key).map(Modifier::key);
    if let Some(code) = modifier.or_else(|| Some(named_key(key)?.1)) {
        return Some(code);
    }
    let key = key.to_lowercase();
    if let Some(at) = (1..=FUNCTION_KEYS.len()).find(|at| key == format!("f{at}")) {
        return Some(FUNCTION_KEYS[at - 1]);
    }
    let punctuation = PUNCTUATION
        .iter()
        .find(|(names, _)| names.contains(&key.as_str()));
    let mut symbols = key.chars();
    let symbol = match (punctuation, symbols.next(), symbols.next()) {
        (Some(&(_, symbol)), ..) | (None, Some(symbol), None) => symbol,
        _ => return None,
    };
    us_symbol(symbol)
        .filter(|(_, shift)| !shift)
        .map(|(code, _)| code)
}

/// The US-layout key that types `symbol`, and whether Shift is held.
fn us_symbol(symbol: char) -> Option<(u32, bool)> {
    US_ROWS.iter().find_map(|&(first, plain, shifted)| {
        let at = |row: &str| row.find(symbol).map(|at| first + at as u32);
        let shifted = || at(shifted).map(|code| (code, true));
        at(plain).map(|code| (code, false)).or_else(shifted)
    })
}

/// The evdev code of the US-layout key that types ASCII `byte`, and whether
/// Shift is held. `None` for a character no US key types.
pub(super) fn us_key(byte: u8) -> Option<(u32, bool)> {
    match byte {
        b'\n' => key_to_evdev("enter").map(|code| (code, false)),
        b'\t' => key_to_evdev("tab").map(|code| (code, false)),
        b' ' => key_to_evdev("space").map(|code| (code, false)),
        _ => us_symbol(char::from(byte)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn typing_modifiers_excludes_chords_containing_the_target_key() {
        let map = xkb::Keymap::compile(
            r#"xkb_keymap {
                xkb_keycodes { <AC04> = 41; <RALT> = 108; };
                xkb_types {
                    type "ONE_LEVEL" { modifiers = none; };
                    type "THREE_LEVEL" {
                        modifiers = Shift+Mod5;
                        map[Shift] = Level2;
                        map[Mod5] = Level3;
                    };
                };
                xkb_compatibility {
                    interpret Any+AnyOf(all) { action = SetMods(modifiers = modMapMods); };
                };
                xkb_symbols {
                    key <AC04> {
                        type = "THREE_LEVEL",
                        [ ISO_Level3_Latch, ISO_Level3_Latch, f ],
                        actions[Group1] = [ LatchMods(modifiers = Mod5), LatchMods(modifiers = Mod5), NoAction() ]
                    };
                    key <RALT> { [ ISO_Level3_Shift ] };
                    modifier_map Mod5 { <RALT> };
                };
            };"#,
        )
        .unwrap();
        let f_code = xkb::Keycode::new(41);
        let mod5 = 1_u32 << map.mod_get_index("Mod5");
        // Generated chords pick <AC04> (33) over <RALT> (100) because 33 is on
        // the main typing block; typing_modifiers rediscovers <RALT> (100) on collision.
        let generated = modifier_chords(&map, 0);
        assert_eq!(generated, [vec![], vec![33]]);
        assert_eq!(
            typing_modifiers(&map, 0, 0, &generated, f_code, xkb::Keysym::f),
            Some((vec![100], mod5))
        );
    }

    #[test]
    fn a_modifier_that_latches_on_release_does_not_taint_the_next_probe() {
        let map = xkb::Keymap::compile(
            r#"xkb_keymap {
                xkb_keycodes { <LAT> = 36; <LCTL> = 37; <LFSH> = 50; };
                xkb_types { type "ONE_LEVEL" { modifiers = none; }; };
                xkb_compatibility {};
                xkb_symbols {
                    key <LAT>  { [ ISO_Level3_Latch ], actions[Group1] = [ LatchMods(modifiers = Mod5) ] };
                    key <LCTL> { [ Control_L ], actions[Group1] = [ SetMods(modifiers = Control) ] };
                    key <LFSH> { [ Shift_L ], actions[Group1] = [ SetMods(modifiers = Shift) ] };
                };
            };"#,
        )
        .unwrap();
        let bit = |name| 1_u32 << map.mod_get_index(name);
        let mut state = xkb::State::new(&map);
        state.update_key(xkb::Keycode::new(36), xkb::KeyDirection::Down);
        state.update_key(xkb::Keycode::new(36), xkb::KeyDirection::Up);
        assert_eq!(state.serialize_mods(xkb::STATE_MODS_LATCHED), bit("Mod5"));
        assert_eq!(
            modifier_keys(&map, 0, 0),
            [(28, bit("Mod5")), (29, bit("Control")), (42, bit("Shift"))]
        );
        assert_eq!(
            modifier_chords(&map, 0),
            [vec![], vec![28], vec![42], vec![28, 42]]
        );
    }

    #[test]
    fn a_missing_library_names_the_requirement() {
        assert_eq!(
            load_xkb1("libxkbcommon-cua-test-absent.so.0")
                .err()
                .expect("no such library")
                .to_string(),
            "foreground_unavailable: typing needs libxkbcommon 1.0 or later (libxkbcommon0 on \
             Debian and Ubuntu); nothing was typed"
        );
    }

    #[test]
    fn the_crate_does_not_require_libxkbcommon_1_0() {
        // Keep both typing paths live so dead-code elimination cannot hide a
        // load-time requirement in them.
        std::hint::black_box(text_sym as *const ());
        std::hint::black_box(level_mods as *const ());
        let exe = std::env::current_exe().unwrap();
        let output = std::process::Command::new("readelf")
            .arg("--version-info")
            .arg(&exe)
            .output()
            .expect("readelf (binutils) is needed to inspect the test binary");
        assert!(
            output.status.success(),
            "readelf failed for {}",
            exe.display()
        );
        let versions = String::from_utf8_lossy(&output.stdout);
        let xkb = versions
            .split("File: ")
            .find(|entry| entry.starts_with("libxkbcommon.so.0 "))
            .expect("the test binary links libxkbcommon");
        assert!(!xkb.contains("Name: V_1.0.0 "), "{xkb}");
    }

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
    fn a_chord_letter_names_its_key_in_either_case() {
        assert_eq!(super::chord_keysym("A"), "a");
        assert_eq!(super::chord_keysym("enter"), "Return");
        assert_eq!(super::chord_keysym("F5"), "F5");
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
