// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The part of libxkbcommon that typing uses, declared here and nowhere else,
//! and which key and modifiers of a compositor's keymap type a symbol.
//!
//! The `xkbcommon` crate also wraps libxkbcommon 1.0 functions. A linker such
//! as mold keeps an import from every object it links, also when the code
//! that uses the import is dropped, so with that crate the binary could need
//! libxkbcommon 1.0 to load at all. This module imports only functions that
//! libxkbcommon 0.5 and 0.6 have. [`ffi`] declares the two 1.0 functions
//! typing needs only for a type check: [`xkb1`] looks them up at run
//! time.

use std::ffi::CString;
use std::ops::RangeInclusive;
use std::sync::OnceLock;

use super::text_keys::refused;
use anyhow::{anyhow, Result};

pub(crate) use xkeysym::KeyCode as Keycode;
pub(crate) use xkeysym::Keysym;

pub(crate) type ContextFlags = u32;
pub(crate) type KeymapFormat = u32;
pub(crate) type KeymapCompileFlags = u32;
pub(crate) type StateComponent = u32;
pub(crate) type ModIndex = u32;
pub(crate) type ModMask = u32;
pub(crate) type LayoutIndex = u32;
pub(crate) type LevelIndex = u32;

const CONTEXT_NO_DEFAULT_INCLUDES: ContextFlags = 1 << 0;
const CONTEXT_NO_ENVIRONMENT_NAMES: ContextFlags = 1 << 1;
const KEYMAP_FORMAT_TEXT_V1: KeymapFormat = 1;
const KEYMAP_COMPILE_NO_FLAGS: KeymapCompileFlags = 0;
pub(crate) const STATE_MODS_DEPRESSED: StateComponent = 1 << 0;
pub(crate) const STATE_MODS_LATCHED: StateComponent = 1 << 1;
pub(crate) const STATE_MODS_LOCKED: StateComponent = 1 << 2;
pub(crate) const STATE_LAYOUT_EFFECTIVE: StateComponent = 1 << 7;

pub(crate) const MOD_NAME_CTRL: &str = "Control";
pub(crate) const MOD_NAME_ALT: &str = "Mod1";
pub(crate) const MOD_NAME_LOGO: &str = "Mod4";

/// Which way a key moves (`enum xkb_key_direction`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u32)]
pub(crate) enum KeyDirection {
    Down = 1,
}

pub(crate) mod ffi {
    use std::ffi::{c_char, c_int};

    #[repr(C)]
    pub(crate) struct xkb_context {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub(crate) struct xkb_keymap {
        _private: [u8; 0],
    }
    #[repr(C)]
    pub(crate) struct xkb_state {
        _private: [u8; 0],
    }

    #[link(name = "xkbcommon")]
    extern "C" {
        pub(crate) fn xkb_context_new(flags: u32) -> *mut xkb_context;
        pub(crate) fn xkb_context_unref(context: *mut xkb_context);
        pub(crate) fn xkb_keymap_new_from_buffer(
            context: *mut xkb_context,
            buffer: *const c_char,
            length: usize,
            format: u32,
            flags: u32,
        ) -> *mut xkb_keymap;
        pub(crate) fn xkb_keymap_ref(keymap: *mut xkb_keymap) -> *mut xkb_keymap;
        pub(crate) fn xkb_keymap_unref(keymap: *mut xkb_keymap);
        pub(crate) fn xkb_keymap_min_keycode(keymap: *mut xkb_keymap) -> u32;
        pub(crate) fn xkb_keymap_max_keycode(keymap: *mut xkb_keymap) -> u32;
        pub(crate) fn xkb_keymap_mod_get_index(keymap: *mut xkb_keymap, name: *const c_char)
            -> u32;
        pub(crate) fn xkb_keymap_num_levels_for_key(
            keymap: *mut xkb_keymap,
            key: u32,
            layout: u32,
        ) -> u32;
        pub(crate) fn xkb_keymap_key_get_syms_by_level(
            keymap: *mut xkb_keymap,
            key: u32,
            layout: u32,
            level: u32,
            syms_out: *mut *const u32,
        ) -> c_int;
        pub(crate) fn xkb_state_new(keymap: *mut xkb_keymap) -> *mut xkb_state;
        pub(crate) fn xkb_state_unref(state: *mut xkb_state);
        pub(crate) fn xkb_state_update_key(state: *mut xkb_state, key: u32, direction: u32) -> u32;
        pub(crate) fn xkb_state_update_mask(
            state: *mut xkb_state,
            depressed_mods: u32,
            latched_mods: u32,
            locked_mods: u32,
            depressed_layout: u32,
            latched_layout: u32,
            locked_layout: u32,
        ) -> u32;
        pub(crate) fn xkb_state_key_get_one_sym(state: *mut xkb_state, key: u32) -> u32;
        pub(crate) fn xkb_state_serialize_mods(state: *mut xkb_state, components: u32) -> u32;
        pub(crate) fn xkb_state_serialize_layout(state: *mut xkb_state, components: u32) -> u32;

        // libxkbcommon 1.0. Only [`xkb1`] names these, to check the
        // type of the pointers it looks up; nothing calls them through here.
        pub(crate) fn xkb_utf32_to_keysym(ucs: u32) -> u32;
        pub(crate) fn xkb_keymap_key_get_mods_for_level(
            keymap: *mut xkb_keymap,
            key: u32,
            layout: u32,
            level: u32,
            masks_out: *mut u32,
            masks_size: usize,
        ) -> usize;
    }
}

/// A libxkbcommon context.
struct Context {
    ptr: *mut ffi::xkb_context,
}

impl Context {
    fn new(flags: ContextFlags) -> Context {
        // SAFETY: any flags are allowed; an unknown flag gives NULL.
        Context {
            ptr: unsafe { ffi::xkb_context_new(flags) },
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        // SAFETY: the pointer came from `xkb_context_new`; NULL is a no-op.
        unsafe { ffi::xkb_context_unref(self.ptr) }
    }
}

/// A compiled keymap. libxkbcommon counts its references without atomics, so
/// it stays on one thread: no `Send` or `Sync`.
pub(crate) struct Keymap {
    ptr: *mut ffi::xkb_keymap,
}

impl Clone for Keymap {
    fn clone(&self) -> Self {
        // SAFETY: `ptr` is a live keymap.
        Keymap {
            ptr: unsafe { ffi::xkb_keymap_ref(self.ptr) },
        }
    }
}

impl Drop for Keymap {
    fn drop(&mut self) {
        // SAFETY: this value holds one reference to the keymap.
        unsafe { ffi::xkb_keymap_unref(self.ptr) }
    }
}

impl Keymap {
    /// Compile the keymap a compositor sent, or `None` when `text` is not
    /// one. Neither the environment nor the system's xkb files change it.
    pub(crate) fn compile(text: &str) -> Option<Keymap> {
        Self::compile_as(KEYMAP_FORMAT_TEXT_V1, text)
    }

    fn compile_as(format: KeymapFormat, text: &str) -> Option<Keymap> {
        let context = Context::new(CONTEXT_NO_DEFAULT_INCLUDES | CONTEXT_NO_ENVIRONMENT_NAMES);
        if context.ptr.is_null() {
            return None;
        }
        // SAFETY: the context is live, and the buffer and its length come
        // from one `str`.
        let ptr = unsafe {
            ffi::xkb_keymap_new_from_buffer(
                context.ptr,
                text.as_ptr().cast(),
                text.len(),
                format,
                KEYMAP_COMPILE_NO_FLAGS,
            )
        };
        (!ptr.is_null()).then_some(Keymap { ptr })
    }

    pub(crate) fn min_keycode(&self) -> Keycode {
        // SAFETY: `ptr` is a live keymap.
        Keycode::new(unsafe { ffi::xkb_keymap_min_keycode(self.ptr) })
    }

    pub(crate) fn max_keycode(&self) -> Keycode {
        // SAFETY: `ptr` is a live keymap.
        Keycode::new(unsafe { ffi::xkb_keymap_max_keycode(self.ptr) })
    }

    /// The modifier's index, or `XKB_MOD_INVALID` (`u32::MAX`).
    pub(crate) fn mod_get_index(&self, name: &str) -> ModIndex {
        let Ok(name) = CString::new(name) else {
            return u32::MAX;
        };
        // SAFETY: `ptr` is a live keymap and `name` a NUL-terminated string.
        unsafe { ffi::xkb_keymap_mod_get_index(self.ptr, name.as_ptr()) }
    }

    pub(crate) fn num_levels_for_key(&self, key: Keycode, layout: LayoutIndex) -> LevelIndex {
        // SAFETY: `ptr` is a live keymap.
        unsafe { ffi::xkb_keymap_num_levels_for_key(self.ptr, key.raw(), layout) }
    }

    pub(crate) fn key_get_syms_by_level(
        &self,
        key: Keycode,
        layout: LayoutIndex,
        level: LevelIndex,
    ) -> &[Keysym] {
        let mut syms: *const u32 = std::ptr::null();
        // SAFETY: `ptr` is a live keymap and `syms` a valid out pointer.
        let len = unsafe {
            ffi::xkb_keymap_key_get_syms_by_level(self.ptr, key.raw(), layout, level, &mut syms)
        };
        let Ok(len) = usize::try_from(len) else {
            return &[];
        };
        if syms.is_null() || len == 0 {
            return &[];
        }
        // SAFETY: the keymap owns `len` keysyms at `syms` for as long as it
        // lives, and `Keysym` is a `repr(transparent)` `u32`.
        unsafe { std::slice::from_raw_parts(syms.cast::<Keysym>(), len) }
    }

    /// The raw pointer, for libxkbcommon functions looked up at run time.
    pub(crate) fn as_ptr(&self) -> *mut ffi::xkb_keymap {
        self.ptr
    }
}

/// Keyboard state on one keymap.
pub(crate) struct State {
    ptr: *mut ffi::xkb_state,
}

impl State {
    pub(crate) fn new(keymap: &Keymap) -> State {
        // SAFETY: `keymap.ptr` is a live keymap; the state takes its own
        // reference.
        let ptr = unsafe { ffi::xkb_state_new(keymap.ptr) };
        if ptr.is_null() {
            // libxkbcommon returns NULL only when it cannot allocate.
            std::alloc::handle_alloc_error(std::alloc::Layout::new::<usize>());
        }
        State { ptr }
    }

    pub(crate) fn update_key(&mut self, key: Keycode, direction: KeyDirection) -> StateComponent {
        // SAFETY: `ptr` is a live state.
        unsafe { ffi::xkb_state_update_key(self.ptr, key.raw(), direction as u32) }
    }

    pub(crate) fn update_mask(
        &mut self,
        depressed_mods: ModMask,
        latched_mods: ModMask,
        locked_mods: ModMask,
        depressed_layout: LayoutIndex,
        latched_layout: LayoutIndex,
        locked_layout: LayoutIndex,
    ) -> StateComponent {
        // SAFETY: `ptr` is a live state.
        unsafe {
            ffi::xkb_state_update_mask(
                self.ptr,
                depressed_mods,
                latched_mods,
                locked_mods,
                depressed_layout,
                latched_layout,
                locked_layout,
            )
        }
    }

    pub(crate) fn key_get_one_sym(&self, key: Keycode) -> Keysym {
        // SAFETY: `ptr` is a live state.
        Keysym::new(unsafe { ffi::xkb_state_key_get_one_sym(self.ptr, key.raw()) })
    }

    pub(crate) fn serialize_mods(&self, components: StateComponent) -> ModMask {
        // SAFETY: `ptr` is a live state.
        unsafe { ffi::xkb_state_serialize_mods(self.ptr, components) }
    }

    pub(crate) fn serialize_layout(&self, components: StateComponent) -> LayoutIndex {
        // SAFETY: `ptr` is a live state.
        unsafe { ffi::xkb_state_serialize_layout(self.ptr, components) }
    }
}

impl Drop for State {
    fn drop(&mut self) {
        // SAFETY: this value holds the state's one reference.
        unsafe { ffi::xkb_state_unref(self.ptr) }
    }
}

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

super::dynamic_library::entry_points! { Xkb1, ffi, {
    xkb_utf32_to_keysym: fn(u32) -> u32;
    xkb_keymap_key_get_mods_for_level: fn(*mut ffi::xkb_keymap, u32, u32, u32, *mut u32, usize) -> usize;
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

pub(in crate::wayland) fn level_mods(
    xkb: &Xkb1,
    map: &Keymap,
    code: Keycode,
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
fn command_modifiers(map: &Keymap) -> u32 {
    [MOD_NAME_CTRL, MOD_NAME_ALT, MOD_NAME_LOGO]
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
    map: &Keymap,
    group: u32,
    sym: Keysym,
    mut reach: impl FnMut(Keycode, u32) -> Option<(u32, T)>,
) -> Option<(u32, T)> {
    let commands = command_modifiers(map);
    let mut best: Option<((bool, bool, u32, u32), T)> = None;
    for raw in map.min_keycode().raw().max(EVDEV_OFFSET)..=map.max_keycode().raw() {
        let code = Keycode::new(raw);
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
                if best.as_ref().is_none_or(|(known, _)| rank < *known) {
                    best = Some((rank, answer));
                }
            }
        }
    }
    best.map(|((_, _, _, evdev), answer)| (evdev, answer))
}

/// The ways to hold modifiers in layout `group` while typing, fewest keys first,
/// including none: combinations of keys every app receives whose press only sets
/// modifiers while it is down. A key that locks, latches or changes the layout is
/// left out, so typing never moves the user's keyboard state, and so are the
/// modifiers apps read as commands. Keys on the main typing block go first, and
/// each modifier takes one key.
pub(in crate::wayland) fn modifier_chords(map: &Keymap, group: u32) -> Vec<Vec<u32>> {
    /// More than any real layout has: Shift, AltGr and a level 5 key.
    const MOST_MODIFIER_KEYS: usize = 5;
    let commands = command_modifiers(map);
    let mut found: Vec<(u32, u32)> = (map.min_keycode().raw().max(EVDEV_OFFSET)
        ..=map.max_keycode().raw())
        .filter(|raw| chromium_receives(raw - EVDEV_OFFSET))
        .filter_map(|raw| {
            let mut state = State::new(map);
            state.update_mask(0, 0, 0, 0, 0, group);
            state.update_key(Keycode::new(raw), KeyDirection::Down);
            let held = state.serialize_mods(STATE_MODS_DEPRESSED);
            let sticky =
                state.serialize_mods(STATE_MODS_LATCHED) | state.serialize_mods(STATE_MODS_LOCKED);
            (held != 0
                && held & commands == 0
                && sticky == 0
                && state.serialize_layout(STATE_LAYOUT_EFFECTIVE) == group)
                .then_some((raw - EVDEV_OFFSET, held))
        })
        .collect();
    found.sort_by_key(|&(evdev, _)| (!is_typing_key(evdev), evdev));
    let mut keys: Vec<(u32, u32)> = Vec::new();
    for (evdev, held) in found {
        if keys.iter().all(|&(_, other)| other != held) {
            keys.push((evdev, held));
        }
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    // Self-contained, so the test reads no system XKB data.
    const KEYMAP: &str = r#"xkb_keymap {
        xkb_keycodes { minimum = 8; maximum = 255; <AC01> = 38; <LFSH> = 50; };
        xkb_types {
            type "ONE_LEVEL" { modifiers = none; level_name[Level1] = "Any"; };
            type "ALPHABETIC" {
                modifiers = Shift;
                map[Shift] = Level2;
                level_name[Level1] = "Base";
                level_name[Level2] = "Caps";
            };
        };
        xkb_compat { interpret Shift_L { action = SetMods(modifiers = Shift); }; };
        xkb_symbols {
            key <AC01> { type = "ALPHABETIC", [ a, A ] };
            key <LFSH> { [ Shift_L ] };
            modifier_map Shift { <LFSH> };
        };
    };"#;

    #[test]
    fn a_keymap_answers_what_typing_asks_of_it() {
        let map = Keymap::compile(KEYMAP).expect("the test keymap compiles");
        let a = Keycode::new(38);
        let shift = Keycode::new(50);
        assert_eq!((map.min_keycode().raw(), map.max_keycode().raw()), (38, 50));
        assert_eq!(map.num_levels_for_key(a, 0), 2);
        assert_eq!(map.key_get_syms_by_level(a, 0, 1), [Keysym::A]);
        assert_eq!(map.key_get_syms_by_level(Keycode::new(9), 0, 0), []);
        let shift_index = map.mod_get_index("Shift");
        assert_eq!(map.mod_get_index("Nonexistent"), u32::MAX);
        assert_eq!(map.mod_get_index("Shi\0ft"), u32::MAX);

        let mut state = State::new(&map.clone());
        assert_eq!(state.key_get_one_sym(a), Keysym::a);
        state.update_key(shift, KeyDirection::Down);
        assert_eq!(state.serialize_mods(STATE_MODS_DEPRESSED), 1 << shift_index);
        assert_eq!(state.key_get_one_sym(a), Keysym::A);
        state.update_mask(0, 0, 1 << shift_index, 0, 0, 0);
        assert_eq!(state.key_get_one_sym(a), Keysym::A);
        state.update_mask(0, 0, 0, 0, 0, 0);
        assert_eq!(state.serialize_mods(STATE_MODS_LOCKED), 0);
        assert_eq!(state.key_get_one_sym(a), Keysym::a);
        assert_eq!(state.serialize_layout(STATE_LAYOUT_EFFECTIVE), 0);
    }

    #[test]
    fn a_text_that_is_not_a_keymap_or_an_unknown_format_gives_none() {
        assert!(Keymap::compile("not a keymap").is_none());
        // libxkbcommon refuses a format it does not know.
        assert!(Keymap::compile_as(99, KEYMAP).is_none());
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
        std::hint::black_box(super::super::text_keys::text_sym as *const ());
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
}
