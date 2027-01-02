// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Text input on niri through a virtual keyboard that carries niri's own
//! keymap, so every character goes out on the key the user's layout has it
//! on. A tool like `wtype` instead numbers the n-th distinct character of a
//! call as evdev code n, and Chromium and Electron take the DOM `code` from
//! the evdev code: a punctuation mark on code 1 (Escape) is dropped, one on
//! code 14 (Backspace) deletes the character before it, and one on code 28
//! (Enter) can submit a form.
//!
//! Characters the active layout lacks go on spare keys of an extended copy
//! of the keymap: keys without symbols that Chromium knows, then F13 to F24.
//! niri sends a virtual keyboard's keymap to every client with the device's
//! next key, so clients read each key with the map it was sent in; the
//! compositor's map is uploaded again before the device goes away.
//!
//! Before each key, niri is asked which window has keyboard focus; typing
//! stops when it is no longer the window that had it when typing started. A
//! locked niri reports no focused window, so this also stops at the lock
//! screen. Every round trip and the whole call have a deadline, and held
//! keys are released before returning: destroying the device releases
//! nothing in niri.
//!
//! Text outside the Basic Multilingual Plane, such as most emoji, goes out
//! as its Unicode keysym like any other character, as `wtype` sends it.
//! Chromium cuts a keysym's character to 16 bits, so it types a wrong
//! character there whatever the input route.

use std::collections::HashMap;
use std::fs::File;
use std::ops::RangeInclusive;
use std::os::fd::{AsFd, OwnedFd};
use std::os::unix::fs::FileExt;
use std::time::{Duration, Instant};

use crate::wayland::connection::{client_state, ignore_events, Client, Global, Globals};
use crate::wayland::xkb;
use anyhow::{anyhow, bail, Context, Result};
use cua_driver_core::desktop_state::foreground::CLEANUP_CAP;
use wayland_client::protocol::{wl_keyboard, wl_seat};
use wayland_client::{Connection, Dispatch, QueueHandle, WEnum};

use super::super::text_keys::{
    chromium_receives, evdev_in, find_key, level_mods, modifier_chords, modifier_keys,
    modifier_order, refused, text_sym, typing_modifiers, with_line_feeds, xkb1, Modifier, Xkb1,
    CHROMIUM_CODES,
};
use super::super::virtual_keyboard::protocol::zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1;
use super::super::virtual_keyboard::protocol::zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1;
use super::super::virtual_keyboard::{keymap_file, KEY_PRESSED, KEY_RELEASED};

/// The whole call's budget: setup, then this much per key.
const CALL_BASE: Duration = Duration::from_secs(3);
const PER_KEY: Duration = Duration::from_millis(100);

/// How long a call that sends `keys` keys gives itself, from when its
/// keyboard session begins. Past it, the call stops and says how far it got.
pub fn call_budget(keys: usize) -> Duration {
    CALL_BASE + PER_KEY * u32::try_from(keys).unwrap_or(u32::MAX)
}
const MAX_KEYMAP: u32 = 1024 * 1024;

// ── Planning ─────────────────────────────────────────────────────────────────

/// One key: its evdev code, the layout and modifiers it is sent in, and the
/// modifier keys held around it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Key {
    code: u32,
    modifiers: u32,
    group: u32,
    /// Evdev keys in press order, one slot per real XKB modifier.
    modifier_codes: [u32; 8],
    modifier_count: u8,
}

impl Key {
    fn new(code: u32, modifiers: u32, group: u32, order: &[u32]) -> Self {
        let mut modifier_codes = [0; 8];
        modifier_codes[..order.len()].copy_from_slice(order);
        Self {
            code,
            modifiers,
            group,
            modifier_codes,
            modifier_count: order.len() as u8,
        }
    }

    fn modifier_codes(&self) -> &[u32] {
        &self.modifier_codes[..usize::from(self.modifier_count)]
    }
}

/// Consecutive keys typed with one keymap: niri's own when `extended` is
/// `None`, otherwise that copy with missing symbols on spare keys.
#[derive(Debug)]
struct Part {
    keys: Vec<Key>,
    extended: Option<String>,
}

/// The highest keycode Xwayland clients can receive.
const MAX_X11_KEYCODE: u32 = 255;

/// F13 to F24: Chromium knows them, keymaps give them symbols, and few
/// keyboards have them, so a keymap may borrow them once its keys without
/// symbols run out.
const BORROWABLE: RangeInclusive<u32> = 183..=194;

/// `text`'s keys in layout `group` of `map`, cut into parts whose symbols
/// the layout lacks fit on the keymap's spare keys.
fn plan_text(xkb: &Xkb1, map: &str, group: u32, text: &str) -> Result<Vec<Part>> {
    let text = with_line_feeds(text);
    let text: &str = &text;
    let keymap = compile(map)?;
    if group >= keymap.num_layouts() {
        return Err(refused(format!(
            "niri's active layout {group} is absent from its keymap"
        )));
    }
    let spare = spare_keys(&keymap).len();
    let mut base = TextKeys::new(xkb, &keymap, group);
    split(&mut base, text, spare)?
        .into_iter()
        .map(|(part, missing)| {
            if missing.is_empty() {
                return Ok(Part {
                    keys: characters(&mut base, part)?,
                    extended: None,
                });
            }
            let (extended, serialized) = extend(xkb, map, &keymap, &missing)?;
            Ok(Part {
                keys: characters(&mut TextKeys::new(xkb, &extended, group), part)?,
                extended: Some(serialized),
            })
        })
        .collect()
}

/// A symbol's reachability and the available modifier keys are specific to
/// one layout of one keymap. An extended map gets its own cache.
struct TextKeys<'a> {
    xkb: &'a Xkb1,
    map: &'a xkb::Keymap,
    group: u32,
    plain: xkb::State,
    known: HashMap<xkb::Keysym, Option<Key>>,
    chords: Option<Vec<Vec<u32>>>,
}

impl<'a> TextKeys<'a> {
    fn new(xkb: &'a Xkb1, map: &'a xkb::Keymap, group: u32) -> Self {
        let mut plain = xkb::State::new(map);
        plain.update_mask(0, 0, 0, 0, 0, group);
        Self {
            xkb,
            map,
            group,
            plain,
            known: HashMap::new(),
            chords: None,
        }
    }

    fn find(&mut self, sym: xkb::Keysym) -> Option<Key> {
        *self.known.entry(sym).or_insert_with(|| {
            let (map, group) = (self.map, self.group);
            let (code, (order, depressed)) = find_key(self.xkb, map, group, sym, |code, mask| {
                if mask == 0 {
                    return (self.plain.key_get_one_sym(code) == sym)
                        .then_some((0, (Vec::new(), 0)));
                }
                let chords = self
                    .chords
                    .get_or_insert_with(|| modifier_chords(map, group));
                let (order, depressed) = typing_modifiers(map, group, 0, chords, code, sym)?;
                Some((order.len() as u32, (order, depressed)))
            })?;
            Some(Key::new(code, depressed, group, &order))
        })
    }
}

fn characters(keys: &mut TextKeys<'_>, text: &str) -> Result<Vec<Key>> {
    text.chars()
        .map(|c| {
            keys.find(text_sym(keys.xkb, c)?)
                .ok_or_else(|| refused(format!("U+{:04X} is absent from the keymap", u32::from(c))))
        })
        .collect()
}

/// `text` cut at character boundaries into parts, each with the distinct
/// symbols the layout lacks, in order of use, at most `spare` of them.
fn split<'t>(
    keys: &mut TextKeys<'_>,
    text: &'t str,
    spare: usize,
) -> Result<Vec<(&'t str, Vec<xkb::Keysym>)>> {
    let mut parts = Vec::new();
    let (mut rest, mut start) = (text, 0);
    let mut missing = Vec::new();
    for (at, c) in text.char_indices() {
        let sym = text_sym(keys.xkb, c)?;
        let present = keys
            .find(sym)
            .is_some_and(|key| chromium_receives(key.code));
        if present || missing.contains(&sym) {
            continue;
        }
        if spare == 0 {
            return Err(refused(format!(
                "U+{:04X} is absent from the active layout and niri's keymap has no spare key",
                u32::from(c)
            )));
        }
        if missing.len() == spare {
            let (part, after) = rest.split_at(at - start);
            parts.push((part, std::mem::take(&mut missing)));
            (rest, start) = (after, at);
        }
        missing.push(sym);
    }
    parts.push((rest, missing));
    Ok(parts)
}

/// Put each of `syms` on a spare key of `map` and prove every other key, the
/// layouts and the modifiers unchanged. Returns the extended keymap compiled
/// and the exact text that was proven.
fn extend(
    xkb: &Xkb1,
    map: &str,
    keymap: &xkb::Keymap,
    syms: &[xkb::Keysym],
) -> Result<(xkb::Keymap, String)> {
    let spare = spare_keys(keymap);
    if syms.len() > spare.len() {
        return Err(refused("more missing symbols than spare keys"));
    }
    let entries: String = spare
        .iter()
        .zip(syms)
        .map(|((_, name), &sym)| {
            format!(
                "replace key <{name}> {{ [ {} ] }};\n",
                xkb::keysym_get_name(sym)
            )
        })
        .collect();
    let end = symbols_end(map).ok_or_else(|| refused("niri's keymap has an unexpected layout"))?;
    let (head, tail) = map.split_at(end);
    let text = format!("{head}{entries}{tail}");
    let extended = compile(&text)?;
    let used: Vec<xkb::Keycode> = spare
        .iter()
        .take(syms.len())
        .map(|(code, _)| *code)
        .collect();
    if !unchanged(xkb, keymap, &extended, &used) {
        return Err(refused(
            "extending niri's keymap would change existing keys",
        ));
    }
    Ok((extended, text))
}

/// The keys up to `MAX_X11_KEYCODE` a keymap may put missing symbols on, in
/// order: those without symbols that Chromium knows, then the borrowable
/// ones the keymap has. Only a keymap with neither uses keys without symbols
/// that Chromium does not know.
fn spare_keys(keymap: &xkb::Keymap) -> Vec<(xkb::Keycode, String)> {
    let first = keymap.min_keycode().raw().max(9);
    let last = keymap.max_keycode().raw().min(MAX_X11_KEYCODE);
    let (empty, defined): (Vec<_>, Vec<_>) = (first..=last)
        .map(xkb::Keycode::new)
        .filter_map(|code| Some((code, keymap.key_get_name(code)?.to_owned())))
        .partition(|(code, _)| keymap.num_layouts_for_key(*code) == 0);
    let (known, unknown): (Vec<_>, Vec<_>) = empty
        .into_iter()
        .partition(|(code, _)| evdev_in(*code, &CHROMIUM_CODES));
    let chromium: Vec<_> = known
        .into_iter()
        .chain(
            defined
                .into_iter()
                .filter(|(code, _)| evdev_in(*code, &[BORROWABLE])),
        )
        .collect();
    if chromium.is_empty() {
        unknown
    } else {
        chromium
    }
}

/// Where the symbols section closes: the last `};` before the keymap's own.
fn symbols_end(map: &str) -> Option<usize> {
    let keymap_end = map.rfind("};")?;
    let end = map.get(..keymap_end)?.rfind("};")?;
    let symbols = map.find("xkb_symbols")?;
    let after = map.get(symbols..end)?;
    let other = ["xkb_keycodes", "xkb_types", "xkb_compat", "xkb_geometry"];
    (!other.iter().any(|section| after.contains(section))).then_some(end)
}

/// Every key but `added` is the same in both keymaps, and each of `added`
/// had no symbols or is borrowable, and now types only its one symbol.
fn unchanged(
    xkb: &Xkb1,
    original: &xkb::Keymap,
    extended: &xkb::Keymap,
    added: &[xkb::Keycode],
) -> bool {
    let mods = |map: &xkb::Keymap| -> Vec<String> {
        (0..map.num_mods())
            .map(|index| map.mod_get_name(index).to_owned())
            .collect()
    };
    original.num_layouts() == extended.num_layouts()
        && mods(original) == mods(extended)
        && (original.min_keycode().raw()..=original.max_keycode().raw())
            .map(xkb::Keycode::new)
            .filter(|code| !added.contains(code))
            .all(|code| same_key(xkb, original, extended, code))
        && added.iter().all(|&code| {
            (original.num_layouts_for_key(code) == 0 || evdev_in(code, &[BORROWABLE]))
                && inert(extended, code)
        })
}

fn same_key(
    xkb: &Xkb1,
    original: &xkb::Keymap,
    extended: &xkb::Keymap,
    code: xkb::Keycode,
) -> bool {
    let layouts = original.num_layouts_for_key(code);
    layouts == extended.num_layouts_for_key(code)
        && (0..layouts).all(|layout| {
            let levels = original.num_levels_for_key(code, layout);
            levels == extended.num_levels_for_key(code, layout)
                && (0..levels).all(|level| {
                    original.key_get_syms_by_level(code, layout, level)
                        == extended.key_get_syms_by_level(code, layout, level)
                        && level_mods(xkb, original, code, layout, level)
                            == level_mods(xkb, extended, code, layout, level)
                })
        })
}

/// An added key has one symbol, in one layout and level, and changes no
/// modifier or layout.
fn inert(map: &xkb::Keymap, code: xkb::Keycode) -> bool {
    let mut state = xkb::State::new(map);
    state.update_key(code, xkb::KeyDirection::Down);
    map.num_layouts_for_key(code) == 1
        && map.num_levels_for_key(code, 0) == 1
        && map.key_get_syms_by_level(code, 0, 0).len() == 1
        && state.serialize_mods(xkb::STATE_MODS_EFFECTIVE) == 0
        && state.serialize_layout(xkb::STATE_LAYOUT_EFFECTIVE) == 0
}

fn compile(map: &str) -> Result<xkb::Keymap> {
    xkb::Keymap::compile(map)
        .ok_or_else(|| refused("niri supplied a keymap libxkbcommon cannot compile"))
}

/// Named keys can use the virtual keyboard's mask even if the layout has
/// no physical key that depresses one of the required modifiers.
fn chord_key(xkb: &Xkb1, map: &xkb::Keymap, group: u32, sym: xkb::Keysym) -> Option<Key> {
    let mut state = xkb::State::new(map);
    let (code, modifiers) = find_key(xkb, map, group, sym, |code, modifiers| {
        state.update_mask(modifiers, 0, 0, 0, 0, group);
        (state.key_get_one_sym(code) == sym).then_some((modifiers.count_ones(), modifiers))
    })?;
    Some(Key::new(code, modifiers, group, &[]))
}

/// Hold the keys that supply the requested bits without adding any others.
/// The full mask still goes out, including bits with no usable physical key.
fn chord_modifiers(map: &xkb::Keymap, key: &mut Key) {
    if key.modifiers == 0 {
        return;
    }
    let mut covered = 0_u32;
    let mut expected = 0;
    let mut count = 0;
    for (code, held) in modifier_keys(map, key.group, 0) {
        if held & !key.modifiers != 0 || held & !covered == 0 {
            continue;
        }
        // Cover the bits before excluding the final key. Ctrl+Control_L
        // presses Control_L once and must not substitute Control_R.
        covered |= held;
        if code != key.code {
            key.modifier_codes[count] = code;
            count += 1;
            expected |= held;
        }
        if covered == key.modifiers || count == key.modifier_codes.len() {
            break;
        }
    }
    let order = &mut key.modifier_codes[..count];
    let valid = match order.len() {
        0 => false,
        // `modifier_keys` already proved a single key depresses `expected` cleanly.
        1 => true,
        _ => modifier_order(map, key.group, 0, order, |_, held| held == expected).is_some(),
    };
    if valid {
        key.modifier_count = count as u8;
    }
}

/// The key `name` (an X keysym name, exact or else in any case) with
/// `modifiers` held: in the active layout `group`, or else in the first other
/// layout that has it, so `ctrl+c` still copies while a layout without Latin
/// letters is active.
fn plan_key(xkb: &Xkb1, map: &str, group: u32, modifiers: &[Modifier], name: &str) -> Result<Key> {
    let keymap = compile(map)?;
    let sym = [xkb::KEYSYM_NO_FLAGS, xkb::KEYSYM_CASE_INSENSITIVE]
        .into_iter()
        .map(|flags| xkb::keysym_from_name(name, flags))
        .find(|sym| sym.raw() != 0)
        .ok_or_else(|| refused(format!("{name:?} is not a key name")))?;
    let mut key = chord_key(xkb, &keymap, group, sym)
        .or_else(|| {
            (0..keymap.num_layouts())
                .filter(|&other| other != group)
                .find_map(|other| chord_key(xkb, &keymap, other, sym))
        })
        .ok_or_else(|| refused(format!("key {name:?} is in no layout of niri's keymap")))?;
    for modifier in modifiers {
        let name = modifier.in_keymap();
        key.modifiers |= 1_u32
            .checked_shl(keymap.mod_get_index(name))
            .ok_or_else(|| refused(format!("niri's keymap has no {name} modifier")))?;
    }
    chord_modifiers(&keymap, &mut key);
    Ok(key)
}

// ── Typing ───────────────────────────────────────────────────────────────────

/// Type `text` into the niri window that has keyboard focus now, which must
/// be `expected` when the caller activated one, stopping if focus leaves it.
/// A stop after some characters went out reports how many, without the
/// `foreground_unavailable` code that means nothing happened.
pub(in crate::wayland) fn type_text(
    req: crate::input::Request<'_>,
    expected: Option<u64>,
    text: &str,
) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let (total, sent, typed, finished) =
        run_session(req, expected, text.chars().count(), |xkb, map, group| {
            plan_text(xkb, map, group, text)
        })?;
    outcome(sent, total, typed, finished)
}

/// Press the key `name` (an X keysym name) with `modifiers` held, into the niri window that has keyboard
/// focus, which must be `expected` when the caller activated one. The
/// modifiers are held through the keyboard's modifier state.
pub(in crate::wayland) fn press(
    req: crate::input::Request<'_>,
    expected: Option<u64>,
    modifiers: &[Modifier],
    name: &str,
) -> Result<()> {
    let (_, sent, typed, finished) = run_session(req, expected, 1, |xkb, map, group| {
        Ok(vec![Part {
            keys: vec![plan_key(xkb, map, group, modifiers, name)?],
            extended: None,
        }])
    })?;
    match (typed, finished) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(error), _) if sent.underway => Err(anyhow!("the key may have gone out: {error:#}")),
        (Err(error), _) => Err(error),
        (Ok(()), Err(error)) => Err(error.context("pressed the key, but could not finish")),
    }
}

/// How long before its tool call's deadline a session stops: time for the
/// keyboard's cleanup and the focus restore after it, so the call returns
/// the keyboard's report of how far it got rather than a bare timeout.
const REPORT_MARGIN: Duration = Duration::from_secs(2);

/// When a session sending `keys` keys from `now` stops, given the deadline
/// of the tool call it serves.
fn session_deadline(now: Instant, keys: usize, call: Option<Instant>) -> Instant {
    let own = now + call_budget(keys);
    call.map_or(own, |call| {
        own.min(call.checked_sub(REPORT_MARGIN).unwrap_or(call))
    })
}

/// One call's keyboard session: bind a keyboard to the window with keyboard
/// focus, send the keys `plan` makes from niri's keymap and active layout,
/// then always finish in the layout active by then: the user may have
/// switched layouts, or focus moved to a window with its own, during the
/// call. Returns the planned key count, how far the send got, its result
/// and the finish's.
fn run_session(
    req: crate::input::Request<'_>,
    expected: Option<u64>,
    keys: usize,
    plan: impl FnOnce(&Xkb1, &str, u32) -> Result<Vec<Part>>,
) -> Result<(usize, Sent, Result<()>, Result<()>)> {
    // Refuse before asking niri anything or binding a keyboard.
    let xkb = xkb1()?;
    let deadline = session_deadline(
        Instant::now(),
        keys,
        req.action.map(|action| action.deadline()),
    );
    let focused = super::keyboard_focus().map_err(super::input_unavailable)?;
    let target = admitted_target(expected, focused)?;
    let group = super::keyboard_layout().map_err(super::input_unavailable)?;
    let mut keyboard =
        Keyboard::bind(req, deadline).map_err(|error| refused(format!("{error:#}")))?;
    let parts = plan(xkb, &keyboard.base.text, group)?;
    let total = parts.iter().map(|part| part.keys.len()).sum();
    let mut sent = Sent::default();
    let typed = type_parts(&mut keyboard, &parts, group, deadline, &mut sent, |sent| {
        let observed = super::keyboard_focus().map_err(super::input_unavailable)?;
        if observed == Some(target) {
            return Ok(());
        }
        Err(focus_moved(target, observed, sent))
    });
    let finished = keyboard.finish(closing_group(super::keyboard_layout(), group));
    Ok((total, sent, typed, finished))
}

/// The layout group a call leaves the keyboard in: niri's active one at the
/// end, or the one it started in when niri cannot say.
fn closing_group(current: Result<u32>, start: u32) -> u32 {
    current.unwrap_or(start)
}

/// The window a call types into: the one with keyboard focus, which must be
/// `expected` when the caller activated a window, since another window may
/// have taken focus after the activation was confirmed.
fn admitted_target(expected: Option<u64>, focused: Option<u64>) -> Result<u64> {
    match (expected, focused) {
        (Some(expected), Some(focused)) if expected == focused => Ok(expected),
        (_, None) => Err(anyhow!(
            "foreground_unavailable: no niri window has keyboard focus (the screen may be \
             locked, or the overview, a layer-shell surface or a niri dialog has it); nothing \
             was typed"
        )),
        (Some(expected), Some(focused)) => Err(anyhow!(
            "foreground_unavailable: niri keyboard focus is on window {focused}, not window \
             {expected}; nothing was typed"
        )),
        (None, Some(focused)) => Ok(focused),
    }
}

/// Focus left `target` for `focused`. niri can move focus between its answer
/// and the next key, so once keys went out the last one may have reached the
/// window that has focus now; niri offers no check that is atomic with a key.
fn focus_moved(target: u64, focused: Option<u64>, sent: usize) -> anyhow::Error {
    let now = focused.map_or_else(|| "no window".to_owned(), |id| format!("window {id}"));
    if sent == 0 {
        return anyhow!(
            "foreground_unavailable: niri keyboard focus moved from window {target} to {now}"
        );
    }
    anyhow!(
        "foreground_unavailable: niri keyboard focus moved from window {target} to {now}; \
         the last key sent may have reached {now}"
    )
}

/// How far a call got: the keys niri confirmed, and whether one more was
/// sent but not confirmed, so may have gone out.
#[derive(Clone, Copy, Debug, Default)]
struct Sent {
    done: usize,
    underway: bool,
}

/// A stop before any key keeps its refusal; a stop after some keys went out,
/// or with one that may have, says how many, without the
/// `foreground_unavailable` code that would report no effect, as a partial
/// scroll does.
fn outcome(sent: Sent, total: usize, typed: Result<()>, finished: Result<()>) -> Result<()> {
    let done = sent.done;
    let typed = typed.map_err(|error| match done {
        _ if sent.underway => anyhow!(
            "type_text stopped after {done} of {total} characters, and character {} may have \
             gone out: {error:#}",
            done + 1
        ),
        0 => error,
        _ => anyhow!("type_text stopped after {done} of {total} characters: {error:#}"),
    });
    match (typed, finished) {
        (typed, Ok(())) => typed,
        (Ok(()), Err(error)) => Err(error.context(format!(
            "typed all {total} characters, but could not put niri's keymap back"
        ))),
        (Err(typed), Err(error)) => Err(anyhow!(
            "{typed:#}; also could not put niri's keymap back: {error:#}"
        )),
    }
}

/// Low-level key and modifier sink: the virtual keyboard, or a recorder in tests.
trait KeySink {
    fn key(&mut self, code: u32, state: u32);
    fn modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32);
}

struct DeviceSink<'a> {
    device: &'a ZwpVirtualKeyboardV1,
    time_ms: u32,
}

impl KeySink for DeviceSink<'_> {
    fn key(&mut self, code: u32, state: u32) {
        self.device.key(self.time_ms, code, state);
    }

    fn modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
        self.device.modifiers(depressed, latched, locked, group);
    }
}

/// Send `key` and its modifier keys to `sink`, tracking every key pressed in
/// `pressed` for cleanup on failure. `current_group` tracks the layout the
/// virtual keyboard last sent; `None` means a fresh device or keymap upload.
fn emit_stroke(
    sink: &mut impl KeySink,
    pressed: &mut Vec<u32>,
    current_group: &mut Option<u32>,
    key: Key,
    group: u32,
) {
    let modifiers = key.modifier_codes();
    pressed.extend_from_slice(modifiers);
    pressed.push(key.code);
    // Fresh virtual keyboards and keymap uploads leave Smithay on group 0,
    // which matches the client only when the active layout is already 0.
    // Right Alt, for example, can mean Compose or Alt in group 0 and AltGr in group 1.
    let known_group = (*current_group).or_else(|| (group == 0).then_some(0));
    if !modifiers.is_empty() && known_group != Some(key.group) {
        sink.modifiers(0, 0, 0, key.group);
    }
    // Press the keys first so their transitions can't cancel the mask.
    // The mask also supplies modifiers with no usable physical key.
    for &code in modifiers {
        sink.key(code, KEY_PRESSED);
    }
    sink.modifiers(key.modifiers, 0, 0, key.group);
    sink.key(key.code, KEY_PRESSED);
    sink.key(key.code, KEY_RELEASED);
    for &code in modifiers.iter().rev() {
        sink.key(code, KEY_RELEASED);
    }
    sink.modifiers(0, 0, 0, group);
    *current_group = Some(group);
}

/// Release any keys left tracked in `pressed` in reverse press order.
fn release_pressed(sink: &mut impl KeySink, pressed: &mut Vec<u32>) {
    for code in std::mem::take(pressed).into_iter().rev() {
        sink.key(code, KEY_RELEASED);
    }
}

/// What sends keys: the virtual keyboard, or a recorder in tests.
trait Strokes {
    fn upload(&mut self, map: &str) -> Result<()>;
    /// Send `key` in its layout, then return to the active layout `group`.
    fn stroke(&mut self, key: Key, group: u32, deadline: Instant) -> Result<()>;
}

/// Send each key of `parts`, uploading a part's extended keymap before its
/// first key, once `still_focused` (told how many keys went out) admits the
/// key and the deadline has not passed. `sent` counts the keys that went out.
fn type_parts(
    keyboard: &mut impl Strokes,
    parts: &[Part],
    group: u32,
    deadline: Instant,
    sent: &mut Sent,
    mut still_focused: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    for part in parts {
        for (index, key) in part.keys.iter().enumerate() {
            if Instant::now() >= deadline {
                bail!("foreground_unavailable: niri text input ran out of time");
            }
            still_focused(sent.done)?;
            if let (0, Some(map)) = (index, &part.extended) {
                keyboard.upload(map)?;
            }
            sent.underway = true;
            keyboard.stroke(*key, group, deadline)?;
            sent.underway = false;
            sent.done += 1;
        }
    }
    Ok(())
}

/// A keymap niri sent: the file to upload it again from, and its text.
struct Keymap {
    file: File,
    size: u32,
    text: String,
}

#[derive(Default)]
struct State {
    seats: super::super::primary_seat::Seats<wl_seat::WlSeat>,
    manager: Option<ZwpVirtualKeyboardManagerV1>,
    keymap: Option<Keymap>,
    error: Option<String>,
}

/// A virtual keyboard on the attested niri, holding niri's keymap.
struct Keyboard<'a> {
    req: crate::input::Request<'a>,
    client: Client<State>,
    device: ZwpVirtualKeyboardV1,
    /// The compositor's keymap, uploaded when the device was made.
    base: Keymap,
    /// Whether the device holds an extended keymap.
    extended: bool,
    /// Layout group the virtual keyboard last sent, or `None` after bind/upload.
    current_group: Option<u32>,
    pressed: Vec<u32>,
}

impl<'a> Keyboard<'a> {
    fn bind(req: crate::input::Request<'a>, deadline: Instant) -> Result<Self> {
        let socket = super::attested_wayland_socket()?;
        let connection =
            Connection::from_socket(socket).context("connect to niri's Wayland display")?;
        let deadline = Some(deadline);
        let mut client = Client::open(connection, State::default(), deadline)?;
        // The seats' names.
        client.roundtrip(deadline)?;
        let handle = client.qh();
        let seat = client
            .state
            .seats
            .selected()
            .context("niri exposes no wl_seat")?;
        let manager = client
            .state
            .manager
            .clone()
            .context("niri exposes no zwp_virtual_keyboard_manager_v1")?;
        let wl_keyboard = seat.get_keyboard(&handle, ());
        client.roundtrip(deadline)?;
        wl_keyboard.release();
        if let Some(error) = client.state.error.take() {
            bail!("{error}");
        }
        let base = client
            .state
            .keymap
            .take()
            .context("niri sent no keyboard keymap")?;
        let device = manager.create_virtual_keyboard(&seat, &handle, ());
        device.keymap(1, base.file.as_fd(), base.size);
        Ok(Self {
            req,
            client,
            device,
            base,
            extended: false,
            current_group: None,
            pressed: Vec::new(),
        })
    }

    /// Release anything a failed stroke may have left held, put niri's own
    /// keymap back for clients if the device sent another one, and destroy
    /// the device. Runs on its own short deadline, after the call's.
    fn finish(mut self, group: u32) -> Result<()> {
        let deadline = Instant::now() + CLEANUP_CAP;
        let mut sink = DeviceSink {
            device: &self.device,
            time_ms: super::super::pointer::event_time_ms(),
        };
        release_pressed(&mut sink, &mut self.pressed);
        if self.extended {
            self.device
                .keymap(1, self.base.file.as_fd(), self.base.size);
        }
        sink.modifiers(0, 0, 0, group);
        let restored = self.client.roundtrip(Some(deadline));
        self.device.destroy();
        let flushed = self.client.queue.flush().context("flush to niri");
        restored.and(flushed)
    }
}

impl Strokes for Keyboard<'_> {
    /// Upload `map` for the following keys. niri sends it to clients with
    /// the next key.
    fn upload(&mut self, map: &str) -> Result<()> {
        let file = keymap_file(map)?;
        let size = u32::try_from(map.len() + 1)
            .ok()
            .filter(|size| *size <= MAX_KEYMAP)
            .context("the extended keymap is too large")?;
        self.device.keymap(1, file.as_fd(), size);
        self.extended = true;
        self.current_group = None;
        Ok(())
    }

    fn stroke(&mut self, key: Key, group: u32, deadline: Instant) -> Result<()> {
        // Nothing goes out once the tool call is over (see
        // `crate::input::action`).
        let (device, queue, pressed, current_group) = (
            &self.device,
            &self.client.queue,
            &mut self.pressed,
            &mut self.current_group,
        );
        self.req
            .admit(|| {
                let mut sink = DeviceSink {
                    device,
                    time_ms: super::super::pointer::event_time_ms(),
                };
                emit_stroke(&mut sink, pressed, current_group, key, group);
                queue.flush()
            })?
            .context("flush to niri")?;
        self.client.roundtrip(Some(deadline))?;
        self.pressed.clear();
        Ok(())
    }
}

fn read_keymap(fd: OwnedFd, size: u32) -> Result<Keymap, String> {
    if size == 0 || size > MAX_KEYMAP {
        return Err(format!(
            "niri's keymap size {size} is outside 1..={MAX_KEYMAP}"
        ));
    }
    let file = File::from(fd);
    let mut bytes = vec![0; size as usize];
    file.read_exact_at(&mut bytes, 0)
        .map_err(|error| format!("read niri's keymap: {error}"))?;
    if bytes.pop() != Some(0) {
        return Err("niri's keymap lacks its NUL terminator".into());
    }
    let text = String::from_utf8(bytes).map_err(|error| format!("niri's keymap: {error}"))?;
    Ok(Keymap { file, size, text })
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

impl Dispatch<wl_keyboard::WlKeyboard, ()> for State {
    fn event(
        state: &mut Self,
        _: &wl_keyboard::WlKeyboard,
        event: wl_keyboard::Event,
        _: &(),
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        if let wl_keyboard::Event::Keymap { format, fd, size } = event {
            if format != WEnum::Value(wl_keyboard::KeymapFormat::XkbV1) {
                state.error = Some("niri sent a keymap that is not xkb v1".into());
                return;
            }
            match read_keymap(fd, size) {
                Ok(keymap) => state.keymap = Some(keymap),
                Err(error) => state.error = Some(error),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wayland::text_keys::EVDEV_OFFSET;

    /// niri 26.04's keymap for `layout "us,de"`, as its `wl_keyboard` sends it.
    const US_DE: &str = include_str!("../../../tests/fixtures/niri-us-de.xkb");

    /// Apply XKB options to the fixture without reading system XKB data.
    fn remap(symbols: &str) -> String {
        let (head, tail) = US_DE.split_at(symbols_end(US_DE).unwrap());
        format!("{head}{symbols}\n{tail}")
    }

    fn one_part(map: &str, group: u32, text: &str) -> Part {
        let [part] =
            <[Part; 1]>::try_from(plan_text(xkb1().unwrap(), map, group, text).unwrap()).unwrap();
        part
    }

    const COMPOSE_RALT: &str =
        "replace key <RALT> { [ Multi_key ], actions[Group1] = [ NoAction() ] };";

    // Evdev codes `wtype` gives the first, 14th and 28th distinct characters
    // of a call, which Chromium reads as Escape, Backspace and Enter.
    const ESC: u32 = 1;
    const BACKSPACE: u32 = 14;
    const ENTER: u32 = 28;

    fn codes(group: u32, text: &str) -> Vec<u32> {
        let parts = plan_text(xkb1().unwrap(), US_DE, group, text).unwrap();
        assert!(
            parts.iter().all(|part| part.extended.is_none()),
            "{text:?} is all in layout {group}"
        );
        parts
            .iter()
            .flat_map(|part| part.keys.iter().map(|key| key.code))
            .collect()
    }

    #[test]
    fn every_character_goes_out_on_its_own_key_in_the_layout() {
        // `wtype` would put `.` on code 14 (Backspace) here, deleting the m.
        let typed = codes(0, "abcdefghijklm.n");
        assert_eq!(
            typed,
            [30, 48, 46, 32, 18, 33, 34, 35, 23, 36, 37, 38, 50, 52, 49]
        );
        // A second call starting with a space: `wtype` puts it on code 1
        // (Escape), so Chromium drops it.
        let typed = codes(0, " a. b, c");
        assert_eq!(typed, [57, 30, 52, 57, 48, 51, 57, 46]);
        assert!(!typed.contains(&ESC) && !typed.contains(&BACKSPACE) && !typed.contains(&ENTER));
    }

    #[test]
    fn ascii_goes_out_on_the_main_typing_block_in_both_layouts() {
        // `us` also has `(` and `)` with no modifier on `KEY_KPLEFTPAREN` and
        // `KEY_KPRIGHTPAREN`, which terminals can read as commands.
        assert_eq!(codes(0, "()"), [10, 11]);
        assert_eq!(codes(1, "()"), [9, 10]);
        let ascii: String = (' '..='~').collect();
        // German has `^` and `` ` `` only as dead keys, so those go on spare keys.
        let german: String = ascii.chars().filter(|c| !"^`".contains(*c)).collect();
        for (group, text) in [(0, ascii.as_str()), (1, german.as_str())] {
            for code in codes(group, text) {
                assert!(
                    crate::wayland::text_keys::is_typing_key(code),
                    "layout {group} types ASCII on evdev {code}"
                );
            }
        }
    }

    #[test]
    fn text_uses_the_active_layout_and_its_shift_level() {
        let shift = plan_text(xkb1().unwrap(), US_DE, 0, "Z").unwrap()[0].keys[0].modifiers;
        assert_ne!(shift, 0);
        // German swaps Y and Z.
        assert_eq!(codes(0, "yz"), [21, 44]);
        assert_eq!(codes(1, "yz"), [44, 21]);
        assert_eq!(codes(1, "ä"), [40]);
    }

    #[test]
    fn plain_text_reuses_symbol_lookups_without_scanning_modifiers() {
        let map = compile(US_DE).unwrap();
        let mut keys = TextKeys::new(xkb1().unwrap(), &map, 0);
        let text = "abc abc";
        split(&mut keys, text, 0).unwrap();
        assert_eq!(keys.known.len(), 4);
        let typed = characters(&mut keys, text).unwrap();
        assert!(typed.iter().all(|key| key.modifier_codes().is_empty()));
        assert_eq!(keys.known.len(), 4);
        assert!(keys.chords.is_none());
        assert_eq!(keys.find(xkb::Keysym::A).unwrap().modifier_codes(), [42]);
        assert!(keys.chords.is_some());
    }

    #[test]
    fn german_text_uses_left_win_when_right_alt_is_compose() {
        // lv3:lwin_switch,compose:ralt
        let map = remap(&format!(
            "{COMPOSE_RALT}
             replace key <LWIN> {{ [ ISO_Level3_Shift ], actions[Group1] = [ SetMods(modifiers = Mod5) ] }};"
        ));
        for (text, index, code) in [("a@b.de", 1, 16), ("€", 0, 18)] {
            let part = one_part(&map, 1, text);
            assert!(part.extended.is_none());
            let key = part.keys[index];
            assert_eq!((key.code, key.modifiers), (code, 1 << 7));
            assert_eq!(key.modifier_codes(), [125]);
            assert!(part
                .keys
                .iter()
                .all(|key| !key.modifier_codes().contains(&100)));
        }
    }

    #[test]
    fn german_text_without_a_reachable_level_three_key_uses_a_plain_spare() {
        let map = remap(COMPOSE_RALT);
        let spare = spare_keys(&compile(&map).unwrap())[0].0;
        for (text, index, symbol) in [("a@b.de", 1, '@'), ("€", 0, '€')] {
            let part = one_part(&map, 1, text);
            let extended = compile(part.extended.as_deref().unwrap()).unwrap();
            let key = part.keys[index];
            assert_eq!(key.code + EVDEV_OFFSET, spare.raw());
            assert_eq!(key.modifiers, 0);
            assert!(part.keys.iter().all(|key| key.modifier_codes().is_empty()));
            let mut state = xkb::State::new(&extended);
            state.update_mask(0, 0, 0, 0, 0, key.group);
            assert_eq!(
                state.key_get_one_sym(spare),
                text_sym(xkb1().unwrap(), symbol).unwrap()
            );
        }
    }

    #[test]
    fn an_unknown_spare_still_works_when_there_are_no_chromium_spares() {
        let map = r#"xkb_keymap {
            xkb_keycodes { <AC01> = 38; <SPAR> = 92; };
            xkb_types { type "ONE_LEVEL" { modifiers = none; }; };
            xkb_compatibility {};
            xkb_symbols { key <AC01> { [ a ] }; };
        };"#;
        let part = one_part(map, 0, "a€");
        assert!(part.extended.is_some());
        assert_eq!(part.keys[1].code, 84);
        assert!(!chromium_receives(part.keys[1].code));
    }

    #[test]
    fn altgr_is_pressed_before_shift_when_shift_would_select_compose() {
        // lv3:ralt_switch_multikey
        let map = remap(
            "replace key <RALT> { [ ISO_Level3_Shift, Multi_key ],
                actions[Group1] = [ SetMods(modifiers = Mod5), NoAction() ] };",
        );
        let part = one_part(&map, 1, "¡");
        assert!(part.extended.is_none());
        let key = part.keys[0];
        assert_eq!((key.code, key.modifiers), (2, (1 << 7) | 1));
        assert_eq!(key.modifier_codes(), [100, 42]);
        assert_eq!(
            plan_key(xkb1().unwrap(), &map, 1, &[], "exclamdown").unwrap(),
            key
        );
    }

    #[test]
    fn line_feed_and_tab_are_the_return_and_tab_keys() {
        assert_eq!(codes(0, "a\nb\t"), [30, ENTER, 48, 15]);
    }

    #[test]
    fn a_windows_line_ending_is_one_return() {
        assert_eq!(codes(0, "a\r\nb\rc"), [30, ENTER, 48, ENTER, 46]);
    }

    #[test]
    fn a_control_character_refuses_before_anything_is_typed() {
        let error = plan_text(xkb1().unwrap(), US_DE, 0, "ok\u{7}").unwrap_err();
        assert_eq!(
            crate::input::foreground::error_code(&error),
            Some(crate::input::foreground::CODE_UNAVAILABLE)
        );
        assert!(error.to_string().ends_with("nothing was typed"), "{error}");
    }

    #[test]
    fn a_layout_niri_does_not_have_refuses() {
        assert!(plan_text(xkb1().unwrap(), US_DE, 2, "a").is_err());
    }

    #[test]
    fn a_symbol_the_layout_lacks_goes_on_a_spare_key_and_every_other_key_stays() {
        let original = compile(US_DE).unwrap();
        let [part] =
            <[Part; 1]>::try_from(plan_text(xkb1().unwrap(), US_DE, 0, "a→😀").unwrap()).unwrap();
        let extended = compile(part.extended.as_deref().unwrap()).unwrap();
        assert_eq!(part.keys[0].code, 30);
        let state = xkb::State::new(&extended);
        for (key, c) in part.keys.iter().zip("a→😀".chars()).skip(1) {
            let code = xkb::Keycode::new(key.code + 8);
            assert!(evdev_in(code, &CHROMIUM_CODES), "{c} on code {}", key.code);
            assert_eq!(
                state.key_get_one_sym(code),
                text_sym(xkb1().unwrap(), c).unwrap()
            );
        }
        let used: Vec<xkb::Keycode> = part.keys[1..]
            .iter()
            .map(|key| xkb::Keycode::new(key.code + 8))
            .collect();
        assert!(unchanged(xkb1().unwrap(), &original, &extended, &used));
    }

    #[test]
    fn a_symbol_only_on_a_key_chromium_drops_goes_on_a_spare_key() {
        // US has `EuroSign` only on <I443> (evdev 435): past Xwayland's last
        // keycode and without a DOM code, so Chromium dropped the €.
        let [part] =
            <[Part; 1]>::try_from(plan_text(xkb1().unwrap(), US_DE, 0, "a€").unwrap()).unwrap();
        assert!(part.extended.is_some());
        let euro = xkb::Keycode::new(part.keys[1].code + 8);
        assert!(
            chromium_receives(part.keys[1].code),
            "€ on code {}",
            part.keys[1].code
        );
        let extended = compile(part.extended.as_deref().unwrap()).unwrap();
        assert_eq!(
            xkb::State::new(&extended).key_get_one_sym(euro),
            text_sym(xkb1().unwrap(), '€').unwrap()
        );
        // German has it on AltGr+E, which every client receives.
        let [part] =
            <[Part; 1]>::try_from(plan_text(xkb1().unwrap(), US_DE, 1, "€").unwrap()).unwrap();
        assert!(part.extended.is_none());
        assert_eq!(part.keys[0].code, 18);
    }

    #[test]
    fn more_missing_symbols_than_spare_keys_take_several_keymaps_in_order() {
        let spare = spare_keys(&compile(US_DE).unwrap()).len();
        let text: String = (0..=spare as u32)
            .map(|i| char::from_u32(0x2190 + i).unwrap())
            .collect();
        let parts = plan_text(xkb1().unwrap(), US_DE, 0, &text).unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(
            parts.iter().map(|part| part.keys.len()).sum::<usize>(),
            spare + 1
        );
        assert!(parts.iter().all(|part| part.extended.is_some()));
    }

    fn ctrl() -> u32 {
        let keymap = compile(US_DE).unwrap();
        1 << keymap.mod_get_index(xkb::MOD_NAME_CTRL)
    }

    #[test]
    fn a_chord_goes_out_on_the_layouts_key_with_its_modifier() {
        let copy = plan_key(xkb1().unwrap(), US_DE, 0, &[Modifier::Ctrl], "c").unwrap();
        assert_eq!((copy.code, copy.modifiers, copy.group), (46, ctrl(), 0));
        // German has Z where US has Y.
        let undo = plan_key(xkb1().unwrap(), US_DE, 1, &[Modifier::Ctrl], "z").unwrap();
        assert_eq!((undo.code, undo.group), (21, 1));
        let enter = plan_key(xkb1().unwrap(), US_DE, 0, &[], "Return").unwrap();
        assert_eq!((enter.code, enter.modifiers), (ENTER, 0));
    }

    #[test]
    fn chords_hold_real_modifier_keys_not_only_a_mask() {
        for (modifier, expected) in [
            (Modifier::Ctrl, 29),  // KEY_LEFTCTRL
            (Modifier::Shift, 42), // KEY_LEFTSHIFT
            (Modifier::Alt, 56),   // KEY_LEFTALT
            (Modifier::Logo, 125), // KEY_LEFTMETA
        ] {
            let key = plan_key(xkb1().unwrap(), US_DE, 0, &[modifier], "c").unwrap();
            assert_eq!(key.modifier_codes(), [expected], "{modifier:?}");
        }
        let multi = plan_key(
            xkb1().unwrap(),
            US_DE,
            0,
            &[Modifier::Ctrl, Modifier::Shift],
            "c",
        )
        .unwrap();
        assert_eq!(multi.modifier_codes(), [29, 42]);
        // German types € with AltGr+E (Mod5 -> KEY_RIGHTALT).
        let euro = &plan_text(xkb1().unwrap(), US_DE, 1, "€").unwrap()[0].keys[0];
        assert_eq!(euro.modifier_codes(), [100]);
    }

    #[test]
    fn a_named_key_keeps_bits_with_no_physical_modifier() {
        let map = remap(COMPOSE_RALT);
        let euro = plan_key(xkb1().unwrap(), &map, 1, &[], "EuroSign").unwrap();
        assert_eq!((euro.code, euro.modifiers), (18, 1 << 7));
        assert!(euro.modifier_codes().is_empty());
        let ctrl_euro = plan_key(xkb1().unwrap(), &map, 1, &[Modifier::Ctrl], "EuroSign").unwrap();
        assert_eq!(ctrl_euro.modifiers, ctrl() | (1 << 7));
        assert_eq!(ctrl_euro.modifier_codes(), [29]);
    }

    #[test]
    fn control_follows_swapped_caps_lock_and_leaves_the_final_key_out() {
        // ctrl:swapcaps
        let map = remap(
            "replace key <LCTL> { [ Caps_Lock ], actions[Group1] = [ LockMods(modifiers = Lock) ] };
             replace key <CAPS> { [ Control_L ], actions[Group1] = [ SetMods(modifiers = Control) ] };",
        );
        let chord = |name| plan_key(xkb1().unwrap(), &map, 0, &[Modifier::Ctrl], name).unwrap();
        let copy = chord("c");
        assert_eq!(copy.modifier_codes(), [58]);
        let caps = chord("Caps_Lock");
        assert_eq!(caps.modifier_codes(), [58]);
        assert_eq!(caps.code, 29);
        let control = chord("Control_L");
        assert_eq!((control.code, control.modifiers), (58, ctrl()));
        assert!(control.modifier_codes().is_empty());
        assert_pressed_once(control);
    }

    #[test]
    fn control_uses_the_right_key_when_left_control_is_compose() {
        let map = remap("replace key <LCTL> { [ Multi_key ], actions[Group1] = [ NoAction() ] };");
        let copy = plan_key(xkb1().unwrap(), &map, 0, &[Modifier::Ctrl], "c").unwrap();
        assert_eq!(copy.modifier_codes(), [97]);
    }

    #[test]
    fn the_final_key_is_pressed_once_and_still_contributes_to_the_mask() {
        use Modifier::{Ctrl, Shift};
        for (modifiers, name, code, mask, order) in [
            (&[Ctrl][..], "Control_L", 29, ctrl(), &[][..]),
            (&[Shift][..], "Shift_L", 42, 1, &[][..]),
            (&[Ctrl, Shift][..], "Control_L", 29, ctrl() | 1, &[42][..]),
        ] {
            let key = plan_key(xkb1().unwrap(), US_DE, 0, modifiers, name).unwrap();
            assert_eq!((key.code, key.modifiers), (code, mask));
            assert_eq!(key.modifier_codes(), order);
            assert_pressed_once(key);
        }
    }

    #[test]
    fn a_chord_uses_only_the_mask_when_neither_press_order_works() {
        let map = remap(
            r#"replace key <LCTL> { type = "TWO_LEVEL", [ Control_L, Multi_key ],
                actions[Group1] = [ SetMods(modifiers = Control), NoAction() ] };
            replace key <LFSH> { type = "PC_CONTROL_LEVEL2", [ Shift_L, Multi_key ],
                actions[Group1] = [ SetMods(modifiers = Shift), NoAction() ] };"#,
        );
        let key = plan_key(
            xkb1().unwrap(),
            &map,
            0,
            &[Modifier::Ctrl, Modifier::Shift],
            "c",
        )
        .unwrap();
        assert_eq!(key.modifiers, ctrl() | 1);
        assert!(key.modifier_codes().is_empty());
    }

    #[test]
    fn a_sixth_modifier_is_available_to_shortcuts() {
        let map = r#"xkb_keymap {
            xkb_keycodes {
                <LCTL> = 37; <LFSH> = 50; <LALT> = 64; <CAPS> = 66;
                <RALT> = 108; <LWIN> = 133; <AB03> = 54;
            };
            xkb_types {
                type "ONE_LEVEL" { modifiers = none; };
                type "NEO" { modifiers = Shift+Mod3+Mod5; map[Shift+Mod3+Mod5] = Level2; };
            };
            xkb_compatibility {
                interpret Any+AnyOf(all) { action = SetMods(modifiers = modMapMods); };
            };
            xkb_symbols {
                key <AB03> { type = "NEO", [ c, EuroSign ] };
                key <LCTL> { [ Control_L ] };        modifier_map Control { <LCTL> };
                key <LFSH> { [ Shift_L ] };          modifier_map Shift { <LFSH> };
                key <LALT> { [ Alt_L ] };            modifier_map Mod1 { <LALT> };
                key <CAPS> { [ ISO_Level5_Shift ] }; modifier_map Mod3 { <CAPS> };
                key <RALT> { [ ISO_Level3_Shift ] }; modifier_map Mod5 { <RALT> };
                key <LWIN> { [ Super_L ] };          modifier_map Mod4 { <LWIN> };
            };
        };"#;
        let logo = plan_key(xkb1().unwrap(), map, 0, &[Modifier::Logo], "c").unwrap();
        assert_eq!(logo.modifier_codes(), [125]);
        let all = plan_key(
            xkb1().unwrap(),
            map,
            0,
            &[Modifier::Ctrl, Modifier::Alt, Modifier::Logo],
            "EuroSign",
        )
        .unwrap();
        assert_eq!(all.modifier_codes(), [29, 42, 56, 58, 100, 125]);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum WireEvent {
        Key(u32, u32),
        Modifiers(u32, u32),
    }

    #[derive(Default)]
    struct WireRecorder(Vec<WireEvent>);

    impl KeySink for WireRecorder {
        fn key(&mut self, code: u32, state: u32) {
            self.0.push(WireEvent::Key(code, state));
        }

        fn modifiers(&mut self, depressed: u32, latched: u32, locked: u32, group: u32) {
            assert_eq!((latched, locked), (0, 0));
            self.0.push(WireEvent::Modifiers(depressed, group));
        }
    }

    fn assert_pressed_once(key: Key) {
        let mut sink = WireRecorder::default();
        emit_stroke(&mut sink, &mut Vec::new(), &mut None, key, key.group);
        let transitions: Vec<_> = sink
            .0
            .into_iter()
            .filter_map(|event| match event {
                WireEvent::Key(code, state) if code == key.code => Some(state),
                _ => None,
            })
            .collect();
        assert_eq!(transitions, [KEY_PRESSED, KEY_RELEASED]);
    }

    #[test]
    fn stroke_presses_modifiers_before_mask_and_clears_back_to_active_group() {
        // `grave` is absent from German (group 1), so it goes out in US (group 0)
        // and must clear the mask back to active group 1 afterward.
        let key = plan_key(
            xkb1().unwrap(),
            US_DE,
            1,
            &[Modifier::Ctrl, Modifier::Shift],
            "grave",
        )
        .unwrap();
        assert_eq!(key.group, 0);
        let mut sink = WireRecorder::default();
        let mut pressed = Vec::new();
        let mut current_group = Some(1);
        emit_stroke(&mut sink, &mut pressed, &mut current_group, key, 1);
        assert_eq!(current_group, Some(1));
        assert_eq!(
            sink.0,
            [
                WireEvent::Modifiers(0, 0),
                WireEvent::Key(29, KEY_PRESSED),
                WireEvent::Key(42, KEY_PRESSED),
                WireEvent::Modifiers(key.modifiers, 0),
                WireEvent::Key(41, KEY_PRESSED),
                WireEvent::Key(41, KEY_RELEASED),
                WireEvent::Key(42, KEY_RELEASED),
                WireEvent::Key(29, KEY_RELEASED),
                WireEvent::Modifiers(0, 1),
            ]
        );
        assert_eq!(pressed, [29, 42, 41]);
    }

    #[test]
    fn a_non_zero_group_primes_layout_after_bind_or_upload_then_skips_redundant_switches() {
        let key = plan_key(xkb1().unwrap(), US_DE, 1, &[], "EuroSign").unwrap();
        let mut sink = WireRecorder::default();
        let mut current_group = None;
        // First stroke on a fresh device or after a keymap upload must select group 1
        // before pressing Right Alt (which is Alt_R/Compose in group 0).
        emit_stroke(&mut sink, &mut Vec::new(), &mut current_group, key, 1);
        assert_eq!(current_group, Some(1));
        assert_eq!(
            sink.0,
            [
                WireEvent::Modifiers(0, 1),
                WireEvent::Key(100, KEY_PRESSED),
                WireEvent::Modifiers(1 << 7, 1),
                WireEvent::Key(18, KEY_PRESSED),
                WireEvent::Key(18, KEY_RELEASED),
                WireEvent::Key(100, KEY_RELEASED),
                WireEvent::Modifiers(0, 1),
            ]
        );
        // Once the virtual keyboard is known to be in group 1, the next stroke
        // starts directly with the modifier key.
        sink.0.clear();
        emit_stroke(&mut sink, &mut Vec::new(), &mut current_group, key, 1);
        assert_eq!(
            sink.0,
            [
                WireEvent::Key(100, KEY_PRESSED),
                WireEvent::Modifiers(1 << 7, 1),
                WireEvent::Key(18, KEY_PRESSED),
                WireEvent::Key(18, KEY_RELEASED),
                WireEvent::Key(100, KEY_RELEASED),
                WireEvent::Modifiers(0, 1),
            ]
        );
    }

    #[test]
    fn a_group_zero_stroke_starts_with_the_modifier_key_even_when_fresh() {
        let key = plan_key(xkb1().unwrap(), US_DE, 0, &[Modifier::Ctrl], "c").unwrap();
        let mut sink = WireRecorder::default();
        let mut current_group = None;
        emit_stroke(&mut sink, &mut Vec::new(), &mut current_group, key, 0);
        assert_eq!(current_group, Some(0));
        assert_eq!(
            sink.0,
            [
                WireEvent::Key(29, KEY_PRESSED),
                WireEvent::Modifiers(ctrl(), 0),
                WireEvent::Key(46, KEY_PRESSED),
                WireEvent::Key(46, KEY_RELEASED),
                WireEvent::Key(29, KEY_RELEASED),
                WireEvent::Modifiers(0, 0),
            ]
        );
    }

    #[test]
    fn text_symbol_on_its_own_modifier_key_uses_alternate_modifier_or_spare_key() {
        // Without another Mod5 key in group 0, `<AC04>` (evdev 33) latching Mod5
        // and typing `f` on level 3 spills `f` onto a spare key instead of
        // pressing 33 twice.
        let solo = remap(
            r#"replace key <AC04> {
                type = "FOUR_LEVEL",
                symbols[Group1] = [ ISO_Level3_Latch, ISO_Level3_Latch, f, F ],
                actions[Group1] = [ LatchMods(modifiers = Mod5), LatchMods(modifiers = Mod5), NoAction(), NoAction() ]
            };"#,
        );
        let [part] =
            <[Part; 1]>::try_from(plan_text(xkb1().unwrap(), &solo, 0, "fo").unwrap()).unwrap();
        assert!(part.extended.is_some());
        let f_key = part.keys[0];
        assert!(f_key.modifier_codes().is_empty());
        assert_ne!(f_key.code, 33);
        assert_pressed_once(f_key);

        // With `<RALT>` (evdev 100) also depressing Mod5 in German (group 1),
        // like `de` with `lv3:9_switch_isolated`, `]` on `<AE09>` (evdev 10)
        // uses `<RALT>` (100) without duplicating key 10 or extending the map.
        let shared = remap(
            r#"replace key <AE09> {
                type = "FOUR_LEVEL",
                symbols[Group2] = [ ISO_Level3_Shift, parenright, bracketright, plusminus ],
                actions[Group2] = [ SetMods(modifiers = Mod5), NoAction(), NoAction(), NoAction() ]
            };"#,
        );
        let [part] =
            <[Part; 1]>::try_from(plan_text(xkb1().unwrap(), &shared, 1, "a]b").unwrap()).unwrap();
        assert!(part.extended.is_none());
        let bracket = part.keys[1];
        assert_eq!(bracket.code, 10);
        assert_eq!(bracket.modifier_codes(), [100]);
        assert_pressed_once(bracket);
    }

    #[test]
    fn failed_stroke_releases_tracked_modifiers_and_key_in_reverse_order() {
        let key = plan_key(
            xkb1().unwrap(),
            US_DE,
            0,
            &[Modifier::Ctrl, Modifier::Shift],
            "c",
        )
        .unwrap();
        let mut send = WireRecorder::default();
        let mut pressed = Vec::new();
        emit_stroke(&mut send, &mut pressed, &mut None, key, 0);
        // Simulate flush or roundtrip failing before `pressed.clear()`.
        let mut cleanup = WireRecorder::default();
        release_pressed(&mut cleanup, &mut pressed);
        assert!(pressed.is_empty());
        assert_eq!(
            cleanup.0,
            [
                WireEvent::Key(46, KEY_RELEASED),
                WireEvent::Key(42, KEY_RELEASED),
                WireEvent::Key(29, KEY_RELEASED),
            ]
        );
    }

    #[test]
    fn a_key_the_active_layout_lacks_goes_out_in_one_that_has_it() {
        // German has no plain `grave` keysym (only a dead key).
        let grave = plan_key(xkb1().unwrap(), US_DE, 1, &[], "grave").unwrap();
        assert_eq!((grave.code, grave.group), (41, 0));
        // Without a physical modifier there is no need for a separate
        // layout change before setting the mask.
        let mut sink = WireRecorder::default();
        emit_stroke(&mut sink, &mut Vec::new(), &mut None, grave, 1);
        assert_eq!(
            sink.0,
            [
                WireEvent::Modifiers(0, 0),
                WireEvent::Key(41, KEY_PRESSED),
                WireEvent::Key(41, KEY_RELEASED),
                WireEvent::Modifiers(0, 1),
            ]
        );
    }

    #[test]
    fn an_unknown_key_refuses() {
        let error = plan_key(xkb1().unwrap(), US_DE, 0, &[], "NoSuchKey").unwrap_err();
        assert_eq!(
            crate::input::foreground::error_code(&error),
            Some(crate::input::foreground::CODE_UNAVAILABLE),
            "{error}"
        );
    }

    #[derive(Default)]
    struct Recorder {
        events: Vec<String>,
        /// The stroke whose round trip fails, as when niri does not answer.
        fails: Option<usize>,
    }

    impl Strokes for Recorder {
        fn upload(&mut self, _: &str) -> Result<()> {
            self.events.push("keymap".into());
            Ok(())
        }
        fn stroke(&mut self, key: Key, _: u32, _: Instant) -> Result<()> {
            let index = self.events.len();
            self.events.push(key.code.to_string());
            anyhow::ensure!(
                self.fails != Some(index),
                "niri did not answer a Wayland round trip in time"
            );
            Ok(())
        }
    }

    fn later() -> Instant {
        Instant::now() + Duration::from_secs(60)
    }

    #[test]
    fn an_extended_keymap_goes_up_before_its_first_key() {
        let parts = plan_text(xkb1().unwrap(), US_DE, 0, "a→").unwrap();
        let mut recorder = Recorder::default();
        let mut sent = Sent::default();
        type_parts(&mut recorder, &parts, 0, later(), &mut sent, |_| Ok(())).unwrap();
        assert_eq!(recorder.events[0], "keymap");
        assert_eq!(recorder.events.len(), 3);
        assert_eq!(sent.done, 2);
    }

    #[test]
    fn typing_stops_when_focus_leaves_and_reports_the_partial_effect() {
        let parts = plan_text(xkb1().unwrap(), US_DE, 0, "hello").unwrap();
        let mut recorder = Recorder::default();
        let mut sent = Sent::default();
        let mut checks = 0;
        let typed = type_parts(&mut recorder, &parts, 0, later(), &mut sent, |_| {
            checks += 1;
            anyhow::ensure!(
                checks <= 2,
                "foreground_unavailable: niri keyboard focus moved from window 1 to window 2"
            );
            Ok(())
        });
        assert_eq!(recorder.events, ["35", "18"]);
        let stopped = outcome(sent, 5, typed, Ok(())).unwrap_err();
        assert_eq!(
            stopped.to_string(),
            "type_text stopped after 2 of 5 characters: foreground_unavailable: niri keyboard \
             focus moved from window 1 to window 2"
        );
        assert_eq!(crate::input::foreground::error_code(&stopped), None);

        // Focus gone before the first key: nothing went out.
        let mut sent = Sent::default();
        let typed = type_parts(&mut recorder, &parts, 0, later(), &mut sent, |_| {
            anyhow::bail!("foreground_unavailable: niri keyboard focus moved")
        });
        let refused = outcome(sent, 5, typed, Ok(())).unwrap_err();
        assert_eq!(
            crate::input::foreground::error_code(&refused),
            Some(crate::input::foreground::CODE_UNAVAILABLE)
        );
    }

    #[test]
    fn a_failed_keymap_restore_is_reported_with_the_typing_error() {
        let both = outcome(
            Sent {
                done: 2,
                underway: false,
            },
            5,
            Err(anyhow!("foreground_timeout: deadline passed")),
            Err(anyhow!("keymap upload failed")),
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            both,
            "type_text stopped after 2 of 5 characters: foreground_timeout: deadline passed; \
             also could not put niri's keymap back: keymap upload failed"
        );
    }

    #[test]
    fn a_focus_move_after_some_keys_says_the_last_may_have_reached_the_new_window() {
        let before = focus_moved(3, Some(4), 0).to_string();
        assert!(!before.contains("may have reached"), "{before}");
        let after = outcome(
            Sent {
                done: 7,
                underway: false,
            },
            400,
            Err(focus_moved(3, Some(4), 7)),
            Ok(()),
        )
        .unwrap_err();
        assert!(
            after
                .to_string()
                .ends_with("the last key sent may have reached window 4"),
            "{after}"
        );
    }

    #[test]
    fn a_window_scoped_call_types_only_into_the_window_it_activated() {
        assert_eq!(admitted_target(Some(5), Some(5)).unwrap(), 5);
        assert_eq!(admitted_target(None, Some(6)).unwrap(), 6);
        for (expected, focused) in [(Some(5), Some(6)), (Some(5), None), (None, None)] {
            let error = admitted_target(expected, focused).unwrap_err();
            assert_eq!(
                crate::input::foreground::error_code(&error),
                Some(crate::input::foreground::CODE_UNAVAILABLE),
                "{error}"
            );
            assert!(error.to_string().ends_with("nothing was typed"), "{error}");
        }
        assert_eq!(
            admitted_target(Some(5), Some(6)).unwrap_err().to_string(),
            "foreground_unavailable: niri keyboard focus is on window 6, not window 5; \
             nothing was typed"
        );
    }

    #[test]
    fn a_call_ends_in_the_layout_active_when_it_ends() {
        assert_eq!(closing_group(Ok(1), 0), 1);
        assert_eq!(closing_group(Err(anyhow!("niri did not answer")), 1), 1);
    }

    #[test]
    fn a_stroke_that_fails_after_sending_says_its_key_may_have_gone_out() {
        let parts = plan_text(xkb1().unwrap(), US_DE, 0, "hello").unwrap();
        for (fails, message) in [
            (
                2,
                "type_text stopped after 2 of 5 characters, and character 3 may have gone out: \
                 niri did not answer a Wayland round trip in time",
            ),
            (
                0,
                "type_text stopped after 0 of 5 characters, and character 1 may have gone out: \
                 niri did not answer a Wayland round trip in time",
            ),
        ] {
            let mut recorder = Recorder {
                fails: Some(fails),
                ..Recorder::default()
            };
            let mut sent = Sent::default();
            let typed = type_parts(&mut recorder, &parts, 0, later(), &mut sent, |_| Ok(()));
            let stopped = outcome(sent, 5, typed, Ok(())).unwrap_err();
            assert_eq!(stopped.to_string(), message);
            assert_eq!(crate::input::foreground::error_code(&stopped), None);
        }
    }

    #[test]
    fn typing_stops_and_cleans_up_before_its_call_times_out() {
        // A call that waited for another's focus transaction has less time
        // left than the keyboard's own budget. The keyboard must stop, put
        // niri's keymap back and say how far it got before the call's
        // timeout replaces that with a bare foreground_timeout.
        let now = Instant::now();
        let call = now + Duration::from_secs(5);
        assert!(session_deadline(now, 1_000, Some(call)) + CLEANUP_CAP < call);
        // With time to spare, the keyboard keeps its own budget.
        let far = now + Duration::from_secs(600);
        assert_eq!(session_deadline(now, 10, Some(far)), now + call_budget(10));
        assert_eq!(session_deadline(now, 10, None), now + call_budget(10));
    }

    #[test]
    fn typing_stops_at_the_deadline() {
        let parts = plan_text(xkb1().unwrap(), US_DE, 0, "hello").unwrap();
        let mut recorder = Recorder::default();
        let mut sent = Sent::default();
        let typed = type_parts(&mut recorder, &parts, 0, Instant::now(), &mut sent, |_| {
            Ok(())
        });
        assert!(recorder.events.is_empty());
        assert!(typed.unwrap_err().to_string().contains("ran out of time"));
    }
}
