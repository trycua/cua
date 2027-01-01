// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure X11 keyboard-mapping lookup, spare-keycode batch planning, contiguous
//! `ChangeKeyboardMapping` run grouping, and non-ASCII pacing rules.
//!
//! Kept outside `#[cfg(target_os = "linux")]` so every unit test compiles and
//! runs on every host.

use anyhow::{anyhow, bail, Result};
use cua_driver_core::pacing::DEFAULT_KEY_GAP;
use std::collections::{HashMap, HashSet};
use std::time::Duration;

/// First valid X11 keycode (X reserves 0..=7; keycode 8 is evdev `KEY_RESERVED`
/// and is never borrowed as a spare).
pub(crate) const MIN_KEYCODE: u8 = 8;

/// The key a new virtual keyboard taps to warm up: evdev `KEY_UNKNOWN`,
/// `NoSymbol` in every evdev keymap, so it types nothing anywhere. No text
/// borrows it ([`is_spare_keycode`]), so it stays that way.
pub(crate) const WARM_UP_X_KEYCODE: u8 = 248;

/// Unicode keysyms are the codepoint with this bit set (X11 keysym encoding).
const UNICODE_KEYSYM_BASE: u32 = 0x0100_0000;

/// Minimum time to wait after a batched `ChangeKeyboardMapping` before sending
/// the first key of that batch. `_NET_WM_PING` only proves the target client's
/// primary X11 connection dispatched past `MappingNotify`; Chromium/Electron
/// translates `hardware_keycode` inside `InputMethodContextImplGtk` on GTK's
/// separate `GdkDisplay` connection, `ibus-x11` and `gnome-shell` are separate
/// X11 clients, and clients without `_NET_WM_PING` return immediately.
pub(crate) const SPARE_KEYCODE_BIND_SETTLE: Duration = Duration::from_millis(50);

/// How long borrowed keycodes stay bound after the last key on them. X11 has no
/// signal that a client has translated a key event: Xlib, GTK and Qt look keys
/// up in their own copy of the keymap, and a server round trip or a
/// `_NET_WM_PING` answer does not prove the lookup happened. A client that
/// looks a key up later than this after it was sent reads `NoSymbol`
/// (pinned by `spare_keycode_restore_tests`).
pub(crate) const SPARE_KEYCODE_IDLE: Duration = Duration::from_millis(150);

/// Minimum quiet gap at a transition between plain in-map ASCII keys and
/// non-ASCII (or borrowed-keycode) keys. Under GTK3/IBus + Chromium's
/// `InputMethodAuraLinux`, back-to-back ASCII keys processed asynchronously by
/// the IME can be overtaken by a non-ASCII commit (e.g. `Größe` -> `Görße`).
/// Flushing and waiting out this gap at each boundary lets in-flight events
/// finish in order without slowing down pure-ASCII or single-script strings.
pub(crate) const NON_ASCII_BOUNDARY_SETTLE: Duration = Duration::from_millis(100);

/// Upper bound on distinct windows synced with `_NET_WM_PING` after one remap
/// batch when focus changes while waiting for a reply.
pub(crate) const MAX_BIND_SYNC_WINDOWS: usize = 4;

/// A single keycode to bind to `keysym` across every column, plus the original
/// column values captured for exact restoration.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct SpareBinding {
    pub keycode: u8,
    pub keysym: u32,
    pub original_keysyms: Vec<u32>,
}

/// One contiguous slice of keycodes ready for a single X11
/// `ChangeKeyboardMapping(keycode_count, first_keycode, keysyms_per_keycode, &keysyms)`
/// request. Every keycode in `first_keycode..first_keycode + keycode_count` is
/// explicitly owned by the batch; unallocated keycodes between non-contiguous
/// spares are never included.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct KeymapRun {
    pub first_keycode: u8,
    pub keycode_count: u8,
    pub keysyms_per_keycode: u8,
    pub keysyms: Vec<u32>,
}

/// One resolved character inside a planned batch, in original text order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PlannedKey {
    pub keycode: u8,
    pub needs_shift: bool,
    pub borrowed: bool,
    /// True when the character is non-ASCII or uses a borrowed keycode.
    pub extended: bool,
    /// True when this key crosses between plain in-map ASCII and extended
    /// (`extended` differs from the immediately preceding key in the batch).
    pub flush_before: bool,
}

/// One batch of characters that can be typed under a single stable set of
/// spare-keycode bindings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PlannedBatch {
    pub keys: Vec<PlannedKey>,
    pub bindings: Vec<SpareBinding>,
    /// True if any character in the batch is non-ASCII or uses a borrowed
    /// keycode, in which case every key in the batch is uniformly paced.
    pub has_extended: bool,
}

/// Keysym for a typed character: Latin-1 keysyms are the codepoint, everything
/// above is the Unicode keysym; `\n` and `\t` become Return and Tab.
pub(crate) fn keysym_for_char(ch: char) -> u32 {
    match ch {
        '\n' | '\r' => 0xff0d,
        '\t' => 0xff09,
        c if (c as u32) < 0x100 => c as u32,
        c => UNICODE_KEYSYM_BASE | c as u32,
    }
}

/// Refuse `text` if it holds a control character other than a line ending or a
/// tab, as the Wayland routes do. No keysym types one: U+0000 would even become
/// `NoSymbol`, which matches the first unused key and types nothing.
fn refuse_control_characters(text: &str) -> Result<()> {
    let untypable = |c: &char| c.is_control() && !matches!(c, '\n' | '\r' | '\t');
    match text.chars().find(untypable) {
        Some(c) => bail!(
            "typed 0 of {} characters: control character U+{:04X} cannot be typed",
            text.chars().count(),
            u32::from(c)
        ),
        None => Ok(()),
    }
}

/// Whether a text may borrow `keycode`: every keysym slot is NoSymbol (0) —
/// completely unused — so borrowing it cannot clobber a real key. Keycode 8 is
/// evdev `KEY_RESERVED`, which a virtual keyboard cannot send, and
/// [`WARM_UP_X_KEYCODE`] is tapped by virtual-keyboard warm-up, so neither is
/// ever borrowed.
pub(crate) fn is_spare_keycode(keycode: usize, keysyms: &[u32]) -> bool {
    keycode > usize::from(MIN_KEYCODE)
        && keycode != usize::from(WARM_UP_X_KEYCODE)
        && keysyms.iter().all(|&s| s == 0)
}

/// Find the keycode that emits `keysym` in column 0 (unshifted) or column 1
/// (Shift). Higher columns (AltGr / secondary groups) are deliberately ignored
/// because key-event typing only drives Shift; a keysym living only in column
/// 2+ must borrow a spare keycode rather than emit its column-0 base glyph.
pub(crate) fn lookup_keycode_shift(per: u8, keysyms: &[u32], keysym: u32) -> Option<(u8, bool)> {
    let per = usize::from(per);
    if per == 0 {
        return None;
    }
    for (i, syms) in keysyms.chunks_exact(per).enumerate() {
        let keycode = u8::try_from(usize::from(MIN_KEYCODE) + i).ok()?;
        if syms.first() == Some(&keysym) {
            return Some((keycode, false));
        }
        if per > 1 && syms.get(1) == Some(&keysym) {
            return Some((keycode, true));
        }
    }
    None
}

/// All borrowable spare keycodes in ascending order.
pub(crate) fn available_spare_keycodes(per: u8, keysyms: &[u32]) -> Vec<u8> {
    let per = usize::from(per);
    if per == 0 {
        return Vec::new();
    }
    keysyms
        .chunks_exact(per)
        .enumerate()
        .filter_map(|(i, syms)| {
            let keycode = usize::from(MIN_KEYCODE) + i;
            if is_spare_keycode(keycode, syms) {
                u8::try_from(keycode).ok()
            } else {
                None
            }
        })
        .collect()
}

/// Count distinct keysyms in `text` missing from columns 0 and 1.
pub(crate) fn missing_keysym_count(text: &str, per: u8, keysyms: &[u32]) -> usize {
    text.chars()
        .map(keysym_for_char)
        .filter(|&keysym| lookup_keycode_shift(per, keysyms, keysym).is_none())
        .collect::<HashSet<_>>()
        .len()
}

/// Choose `needed` distinct spare keycodes from sorted ascending `spares`,
/// minimizing the number of contiguous `ChangeKeyboardMapping` runs (and
/// preferring higher keycodes on ties).
///
/// When at least one contiguous run has length `>= needed`, the highest such
/// run is chosen and its top `needed` keycodes are returned (high-to-low),
/// guaranteeing a single `ChangeKeyboardMapping` / `MappingNotify` on both bind
/// and restore. Otherwise contiguous runs are taken largest-first (tie-breaking
/// by highest end keycode), keeping the run count minimal without ever touching
/// non-spare keycodes in between.
pub(crate) fn select_spare_keycodes(spares: &[u8], needed: usize) -> Vec<u8> {
    if needed == 0 || spares.is_empty() {
        return Vec::new();
    }
    let mut runs: Vec<(usize, usize)> = Vec::new();
    let mut start = 0;
    for i in 1..=spares.len() {
        if i == spares.len() || spares[i] != spares[i - 1].saturating_add(1) {
            runs.push((start, i));
            start = i;
        }
    }
    if let Some(&(_, e)) = runs.iter().rev().find(|&&(s, e)| e - s >= needed) {
        return spares[e - needed..e].iter().copied().rev().collect();
    }
    runs.sort_by(|&(s1, e1), &(s2, e2)| {
        (e2 - s2)
            .cmp(&(e1 - s1))
            .then_with(|| spares[e2 - 1].cmp(&spares[e1 - 1]))
    });
    let mut chosen = Vec::with_capacity(needed.min(spares.len()));
    for (s, e) in runs {
        let remaining = needed - chosen.len();
        if remaining == 0 {
            break;
        }
        let take = remaining.min(e - s);
        chosen.extend(spares[e - take..e].iter().copied().rev());
    }
    chosen
}

/// Group `bindings` into contiguous ascending `ChangeKeyboardMapping` runs that
/// write each borrowed keycode's `keysym` across every column.
pub(crate) fn group_bind_runs(per: u8, bindings: &[SpareBinding]) -> Vec<KeymapRun> {
    let per_usize = usize::from(per);
    let entries = bindings
        .iter()
        .map(|binding| (binding.keycode, per, vec![binding.keysym; per_usize]))
        .collect();
    group_restore_runs(entries)
}

/// Group `(keycode, keysyms_per_keycode, keysyms)` rows into contiguous
/// ascending `ChangeKeyboardMapping` runs.
pub(crate) fn group_restore_runs(mut entries: Vec<(u8, u8, Vec<u32>)>) -> Vec<KeymapRun> {
    entries.retain(|(_, per, _)| *per > 0);
    if entries.is_empty() {
        return Vec::new();
    }
    entries.sort_by_key(|(keycode, _, _)| *keycode);
    let mut runs = Vec::new();
    let mut iter = entries.into_iter();
    let (first_kc, first_per, first_syms) = iter.next().expect("non-empty entries");
    let mut current = KeymapRun {
        first_keycode: first_kc,
        keycode_count: 1,
        keysyms_per_keycode: first_per,
        keysyms: first_syms,
    };
    let mut last_kc = first_kc;

    for (keycode, per, syms) in iter {
        if u16::from(keycode) == u16::from(last_kc) + 1
            && per == current.keysyms_per_keycode
            && current.keycode_count < u8::MAX
        {
            last_kc = keycode;
            current.keycode_count += 1;
            current.keysyms.extend_from_slice(&syms);
        } else {
            runs.push(current);
            current = KeymapRun {
                first_keycode: keycode,
                keycode_count: 1,
                keysyms_per_keycode: per,
                keysyms: syms,
            };
            last_kc = keycode;
        }
    }
    runs.push(current);
    runs
}

/// Split `text` into the smallest sequence of [`PlannedBatch`]es that fits
/// within the available spare keycodes of `(per, keysyms)`.
///
/// Fails before emitting any batch if `text` contains a character missing from
/// columns 0 and 1 while no spare keycode exists (or `per == 0`), or a control
/// character that no key types.
pub(crate) fn plan_text_batches(text: &str, per: u8, keysyms: &[u32]) -> Result<Vec<PlannedBatch>> {
    refuse_control_characters(text)?;
    let total = text.chars().count();
    let per_usize = usize::from(per);
    let spares = available_spare_keycodes(per, keysyms);
    let mut rest = text.chars().peekable();
    let mut batches = Vec::new();
    let mut typed = 0usize;

    enum ResolvedKey {
        Mapped(u8, bool),
        Pending(usize),
    }

    while rest.peek().is_some() {
        let mut pending_keysyms: Vec<u32> = Vec::new();
        let mut pending_index: HashMap<u32, usize> = HashMap::new();
        let mut raw: Vec<(char, ResolvedKey)> = Vec::new();

        while let Some(&ch) = rest.peek() {
            let keysym = keysym_for_char(ch);
            if let Some((kc, shift)) = lookup_keycode_shift(per, keysyms, keysym) {
                raw.push((ch, ResolvedKey::Mapped(kc, shift)));
                rest.next();
            } else if let Some(&slot) = pending_index.get(&keysym) {
                raw.push((ch, ResolvedKey::Pending(slot)));
                rest.next();
            } else if per_usize == 0 {
                bail!(
                    "typed {typed} of {total} characters: empty keyboard mapping; cannot remap keysym 0x{keysym:X}"
                );
            } else if spares.is_empty() {
                bail!(
                    "typed {typed} of {total} characters: no spare keycode available to remap keysym 0x{keysym:X}"
                );
            } else if pending_keysyms.len() == spares.len() {
                break;
            } else {
                let slot = pending_keysyms.len();
                pending_keysyms.push(keysym);
                pending_index.insert(keysym, slot);
                raw.push((ch, ResolvedKey::Pending(slot)));
                rest.next();
            }
        }

        let chosen = select_spare_keycodes(&spares, pending_keysyms.len());
        let bindings: Vec<SpareBinding> = pending_keysyms
            .iter()
            .zip(chosen.iter())
            .map(|(&keysym, &keycode)| {
                let idx = usize::from(keycode - MIN_KEYCODE) * per_usize;
                SpareBinding {
                    keycode,
                    keysym,
                    original_keysyms: keysyms[idx..idx + per_usize].to_vec(),
                }
            })
            .collect();

        let mut keys = Vec::with_capacity(raw.len());
        let mut prev_extended: Option<bool> = None;
        let mut has_extended = false;
        for (ch, resolved) in raw {
            let (keycode, needs_shift, borrowed) = match resolved {
                ResolvedKey::Mapped(kc, shift) => (kc, shift, false),
                ResolvedKey::Pending(slot) => (chosen[slot], false, true),
            };
            let extended = borrowed || !ch.is_ascii();
            has_extended |= extended;
            let flush_before = prev_extended.is_some_and(|prev| prev != extended);
            prev_extended = Some(extended);
            keys.push(PlannedKey {
                keycode,
                needs_shift,
                borrowed,
                extended,
                flush_before,
            });
        }
        typed += keys.len();
        batches.push(PlannedBatch {
            keys,
            bindings,
            has_extended,
        });
    }

    Ok(batches)
}

/// Plan `text` into a single [`PlannedBatch`] (used by the virtual keyboard
/// route, which delivers one call under one stable set of bindings). Fails
/// with `typed 0 of N characters: the text needs K spare keycodes` if the text
/// does not fit.
pub(crate) fn plan_single_batch(text: &str, per: u8, keysyms: &[u32]) -> Result<PlannedBatch> {
    // Before the count below, which would blame missing spare keycodes.
    refuse_control_characters(text)?;
    let total = text.chars().count();
    let needed = missing_keysym_count(text, per, keysyms);
    let spares = available_spare_keycodes(per, keysyms).len();
    let mut batches = plan_text_batches(text, per, keysyms).map_err(|error| {
        anyhow!("typed 0 of {total} characters: the text needs {needed} spare keycodes: {error:#}")
    })?;
    if batches.len() > 1 {
        bail!(
            "typed 0 of {total} characters: the text needs {needed} spare keycodes (only {spares} available)"
        );
    }
    Ok(batches.pop().unwrap_or(PlannedBatch {
        keys: Vec::new(),
        bindings: Vec::new(),
        has_extended: false,
    }))
}

/// Execute `batches` in order: bind each batch's spare keycodes, wait until the
/// client has observed them (when non-empty), send every key in original text
/// order, and finish (sync + restore) before advancing. Stops before rebinding
/// when `finish` reports `false` and another batch remains.
pub(crate) fn run_planned_batches<G, Bind, Ready, SendKey, Finish>(
    batches: Vec<PlannedBatch>,
    total_chars: usize,
    mut bind: Bind,
    mut ready: Ready,
    mut send: SendKey,
    mut finish: Finish,
) -> Result<()>
where
    Bind: FnMut(&[SpareBinding]) -> Result<G>,
    Ready: FnMut(&G) -> Result<()>,
    SendKey: FnMut(PlannedKey, bool) -> Result<()>,
    Finish: FnMut(G) -> bool,
{
    let mut typed = 0usize;
    let batch_count = batches.len();
    for (index, batch) in batches.into_iter().enumerate() {
        let guard = bind(&batch.bindings)
            .map_err(|error| anyhow!("typed {typed} of {total_chars} characters: {error:#}"))?;
        if !batch.bindings.is_empty() {
            ready(&guard)
                .map_err(|error| anyhow!("typed {typed} of {total_chars} characters: {error:#}"))?;
        }
        for key in batch.keys {
            send(key, batch.has_extended)?;
            typed += 1;
        }
        let confirmed = finish(guard);
        if !confirmed && index + 1 < batch_count {
            bail!(
                "typed {typed} of {total_chars} characters: the client has not confirmed reading the keys on the spare keycodes the next characters need"
            );
        }
    }
    Ok(())
}

/// Effective inter-key delay in milliseconds for a batch. When the batch
/// contains any non-ASCII or borrowed-keycode character, every key in the batch
/// (including adjacent ASCII keys) is paced to at least [`DEFAULT_KEY_GAP`].
pub(crate) fn effective_delay_ms(requested_delay_ms: u64, has_extended: bool) -> u64 {
    if has_extended {
        requested_delay_ms.max(DEFAULT_KEY_GAP.as_millis() as u64)
    } else {
        requested_delay_ms
    }
}

/// Extra pause needed before a key with `flush_before == true`, given the gap
/// already waited after the preceding key's release.
pub(crate) fn boundary_pause(already_waited_gap: Duration) -> Duration {
    NON_ASCII_BOUNDARY_SETTLE.saturating_sub(already_waited_gap)
}

/// Upper bound on the extra X11 settle time (beyond `foreground_budget`) needed
/// to type `text`: boundary settles between ASCII and non-ASCII runs plus one
/// remap bind/restore settle pair when any non-ASCII character is present.
pub(crate) fn x11_text_pacing(text: &str) -> Duration {
    let mut transitions = 0u32;
    let mut prev_non_ascii: Option<bool> = None;
    let mut has_non_ascii = false;
    for ch in text.chars() {
        let non_ascii = !ch.is_ascii();
        has_non_ascii |= non_ascii;
        if prev_non_ascii.is_some_and(|prev| prev != non_ascii) {
            transitions = transitions.saturating_add(1);
        }
        prev_non_ascii = Some(non_ascii);
    }
    if !has_non_ascii {
        return Duration::ZERO;
    }
    NON_ASCII_BOUNDARY_SETTLE
        .saturating_mul(transitions)
        .saturating_add(SPARE_KEYCODE_BIND_SETTLE)
        .saturating_add(SPARE_KEYCODE_IDLE)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    fn us_snippet_map(per: u8, occupied: &[(u8, &[u32])], fill_rest: bool) -> Vec<u32> {
        let per = usize::from(per);
        let default = if fill_rest { 0xffff } else { 0 };
        let mut syms = vec![default; (255 - usize::from(MIN_KEYCODE) + 1) * per];
        for &(keycode, row) in occupied {
            let idx = (usize::from(keycode) - usize::from(MIN_KEYCODE)) * per;
            syms[idx..idx + per].fill(0);
            for (col, &sym) in row.iter().enumerate() {
                syms[idx + col] = sym;
            }
        }
        syms
    }

    #[test]
    fn keysym_for_char_maps_ascii_latin1_unicode_and_control_chars() {
        assert_eq!(keysym_for_char('a'), 0x61);
        assert_eq!(keysym_for_char('ö'), 0xf6);
        assert_eq!(keysym_for_char('ß'), 0xdf);
        assert_eq!(keysym_for_char('€'), 0x0100_20ac);
        assert_eq!(keysym_for_char('\n'), 0xff0d);
        assert_eq!(keysym_for_char('\r'), 0xff0d);
        assert_eq!(keysym_for_char('\t'), 0xff09);
    }

    #[test]
    fn available_spares_skip_keycode_8_and_warm_up_keycode_248() {
        let mut syms = us_snippet_map(2, &[(8, &[0, 0]), (9, &[0, 0]), (248, &[0, 0])], true);
        let idx_247 = (247 - 8) * 2;
        syms[idx_247..idx_247 + 2].fill(0);
        assert_eq!(available_spare_keycodes(2, &syms), vec![9, 247]);
    }

    #[test]
    fn select_spare_keycodes_prefers_highest_contiguous_run_fitting_need() {
        // 253 and 255 are isolated; 245..=247 fits 2 in one contiguous run.
        assert_eq!(
            select_spare_keycodes(&[245, 246, 247, 253, 255], 2),
            vec![247, 246]
        );
        // When both 245..=247 and 253..=255 fit 2, pick the higher run.
        assert_eq!(
            select_spare_keycodes(&[245, 246, 247, 253, 254, 255], 2),
            vec![255, 254]
        );
        assert_eq!(select_spare_keycodes(&[9, 10], 2), vec![10, 9]);
        assert!(select_spare_keycodes(&[9, 10], 0).is_empty());
        assert!(select_spare_keycodes(&[], 2).is_empty());
    }

    #[test]
    fn select_spare_keycodes_minimizes_runs_when_spares_are_fragmented() {
        assert_eq!(
            select_spare_keycodes(&[245, 246, 253, 255], 3),
            vec![246, 245, 255]
        );
        assert_eq!(
            select_spare_keycodes(&[245, 246, 253, 254], 3),
            vec![254, 253, 246]
        );
    }

    #[test]
    fn group_bind_and_restore_runs_never_include_unborrowed_keycodes_between_spares() {
        let bindings = vec![
            SpareBinding {
                keycode: 255,
                keysym: 0xf6,
                original_keysyms: vec![0, 0],
            },
            SpareBinding {
                keycode: 254,
                keysym: 0xdf,
                original_keysyms: vec![0, 0],
            },
            SpareBinding {
                keycode: 247,
                keysym: 0x0100_4f60,
                original_keysyms: vec![0, 0],
            },
        ];
        let runs = group_bind_runs(2, &bindings);
        assert_eq!(
            runs,
            vec![
                KeymapRun {
                    first_keycode: 247,
                    keycode_count: 1,
                    keysyms_per_keycode: 2,
                    keysyms: vec![0x0100_4f60, 0x0100_4f60],
                },
                KeymapRun {
                    first_keycode: 254,
                    keycode_count: 2,
                    keysyms_per_keycode: 2,
                    keysyms: vec![0xdf, 0xdf, 0xf6, 0xf6],
                },
            ]
        );

        let restore = group_restore_runs(vec![
            (255, 2, vec![0, 0]),
            (254, 2, vec![0, 0]),
            (247, 2, vec![0, 0]),
        ]);
        assert_eq!(
            restore,
            vec![
                KeymapRun {
                    first_keycode: 247,
                    keycode_count: 1,
                    keysyms_per_keycode: 2,
                    keysyms: vec![0, 0],
                },
                KeymapRun {
                    first_keycode: 254,
                    keycode_count: 2,
                    keysyms_per_keycode: 2,
                    keysyms: vec![0, 0, 0, 0],
                },
            ]
        );
    }

    #[test]
    fn group_restore_runs_handles_u8_max_boundary_and_mixed_columns() {
        let entries: Vec<(u8, u8, Vec<u32>)> = (0u8..=255).map(|kc| (kc, 1, vec![0])).collect();
        let runs = group_restore_runs(entries);
        assert_eq!(runs.len(), 2);
        assert_eq!((runs[0].first_keycode, runs[0].keycode_count), (0, 255));
        assert_eq!((runs[1].first_keycode, runs[1].keycode_count), (255, 1));

        let mixed = group_restore_runs(vec![
            (10, 2, vec![0, 0]),
            (11, 4, vec![0, 0, 0, 0]),
            (12, 0, vec![]),
        ]);
        assert_eq!(mixed.len(), 2);
        assert_eq!(mixed[0].keysyms_per_keycode, 2);
        assert_eq!(mixed[1].keysyms_per_keycode, 4);
    }

    #[test]
    fn grosse_on_us_layout_borrows_two_contiguous_spares_in_one_run_and_marks_boundaries() {
        let syms = us_snippet_map(
            2,
            &[
                (42, &[b'g' as u32, b'G' as u32]),
                (27, &[b'r' as u32, b'R' as u32]),
                (26, &[b'e' as u32, b'E' as u32]),
                (246, &[0, 0]),
                (247, &[0, 0]),
                (253, &[0, 0]),
                (255, &[0, 0]),
            ],
            true,
        );
        let batches = plan_text_batches("Größe", 2, &syms).unwrap();
        assert_eq!(batches.len(), 1);
        let batch = &batches[0];
        assert!(batch.has_extended);
        assert_eq!(batch.bindings.len(), 2);
        // Contiguous 246..=247 wins over isolated 253 and 255.
        assert_eq!(batch.bindings[0].keycode, 247);
        assert_eq!(batch.bindings[0].keysym, 0xf6);
        assert_eq!(batch.bindings[1].keycode, 246);
        assert_eq!(batch.bindings[1].keysym, 0xdf);
        let runs = group_bind_runs(2, &batch.bindings);
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].first_keycode, runs[0].keycode_count), (246, 2));
        assert_eq!(
            batch.keys,
            vec![
                PlannedKey {
                    keycode: 42,
                    needs_shift: true,
                    borrowed: false,
                    extended: false,
                    flush_before: false,
                },
                PlannedKey {
                    keycode: 27,
                    needs_shift: false,
                    borrowed: false,
                    extended: false,
                    flush_before: false,
                },
                PlannedKey {
                    keycode: 247,
                    needs_shift: false,
                    borrowed: true,
                    extended: true,
                    flush_before: true,
                },
                PlannedKey {
                    keycode: 246,
                    needs_shift: false,
                    borrowed: true,
                    extended: true,
                    flush_before: false,
                },
                PlannedKey {
                    keycode: 26,
                    needs_shift: false,
                    borrowed: false,
                    extended: false,
                    flush_before: true,
                },
            ]
        );
    }

    #[test]
    fn grosse_on_native_layout_still_paces_and_marks_ascii_non_ascii_boundaries() {
        let syms = us_snippet_map(
            2,
            &[
                (42, &[b'g' as u32, b'G' as u32]),
                (27, &[b'r' as u32, b'R' as u32]),
                (47, &[0xf6, 0xd6]),
                (20, &[0xdf, 0x3f]),
                (26, &[b'e' as u32, b'E' as u32]),
            ],
            true,
        );
        let batches = plan_text_batches("Größe", 2, &syms).unwrap();
        assert_eq!(batches.len(), 1);
        let batch = &batches[0];
        assert!(batch.bindings.is_empty());
        assert!(batch.has_extended);
        let flushes: Vec<bool> = batch.keys.iter().map(|k| k.flush_before).collect();
        assert_eq!(flushes, vec![false, false, true, false, true]);
    }

    #[test]
    fn keysym_only_in_altgr_column_borrows_spare_instead_of_reusing_base_key() {
        // 'ö' (0xf6) is in column 2 (AltGr) of 'o' (keycode 32); typing cannot
        // press AltGr, so it must borrow spare keycode 200 rather than emit 'o'.
        let syms = us_snippet_map(
            4,
            &[
                (32, &[b'o' as u32, b'O' as u32, 0xf6, 0xd6]),
                (200, &[0, 0, 0, 0]),
            ],
            true,
        );
        assert_eq!(lookup_keycode_shift(4, &syms, 0xf6), None);
        assert_eq!(missing_keysym_count("oö", 4, &syms), 1);
        let batches = plan_text_batches("oö", 4, &syms).unwrap();
        assert_eq!(batches[0].keys[0].keycode, 32);
        assert!(!batches[0].keys[0].borrowed);
        assert_eq!(batches[0].keys[1].keycode, 200);
        assert!(batches[0].keys[1].borrowed);
        assert!(batches[0].keys[1].flush_before);
    }

    #[test]
    fn repeated_unmapped_characters_and_crlf_share_one_borrowed_keycode() {
        let syms = us_snippet_map(2, &[(200, &[0, 0]), (201, &[0, 0])], true);
        let batches = plan_text_batches("ö\r\nö", 2, &syms).unwrap();
        assert_eq!(batches.len(), 1);
        assert_eq!(batches[0].bindings.len(), 2);
        assert_eq!(batches[0].keys[0].keycode, batches[0].keys[3].keycode);
        assert_eq!(batches[0].keys[1].keycode, batches[0].keys[2].keycode);
    }

    #[test]
    fn pure_ascii_in_map_stays_unpaced_with_no_boundaries_or_extra_budget() {
        let syms = us_snippet_map(
            2,
            &[
                (38, &[b'a' as u32, b'A' as u32]),
                (52, &[b'z' as u32, b'Z' as u32]),
            ],
            true,
        );
        let batches = plan_text_batches("aAz", 2, &syms).unwrap();
        assert_eq!(batches.len(), 1);
        assert!(!batches[0].has_extended);
        assert!(batches[0].bindings.is_empty());
        assert!(batches[0].keys.iter().all(|k| !k.flush_before));
        assert_eq!(effective_delay_ms(0, false), 0);
        assert_eq!(
            effective_delay_ms(0, true),
            DEFAULT_KEY_GAP.as_millis() as u64
        );
        assert_eq!(effective_delay_ms(40, true), 40);
        assert_eq!(x11_text_pacing("aAz 123\n"), Duration::ZERO);
    }

    #[test]
    fn x11_text_pacing_scales_with_ascii_non_ascii_transitions() {
        assert_eq!(
            x11_text_pacing("Größe"),
            NON_ASCII_BOUNDARY_SETTLE * 2 + SPARE_KEYCODE_BIND_SETTLE + SPARE_KEYCODE_IDLE
        );
        assert_eq!(
            x11_text_pacing("中文测试"),
            SPARE_KEYCODE_BIND_SETTLE + SPARE_KEYCODE_IDLE
        );
        assert_eq!(
            boundary_pause(Duration::from_millis(10)),
            NON_ASCII_BOUNDARY_SETTLE - Duration::from_millis(10)
        );
        assert_eq!(
            boundary_pause(NON_ASCII_BOUNDARY_SETTLE + Duration::from_millis(20)),
            Duration::ZERO
        );
    }

    #[test]
    fn plan_single_batch_fails_with_exact_count_when_spares_short() {
        let syms = us_snippet_map(
            2,
            &[(38, &[b'a' as u32, b'A' as u32]), (200, &[0, 0])],
            true,
        );
        let err = plan_single_batch("aé€a", 2, &syms).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("typed 0 of 4 characters: the text needs 2 spare keycodes"),
            "{err:#}"
        );
        let no_spares = us_snippet_map(2, &[(38, &[b'a' as u32, b'A' as u32])], true);
        let err = plan_single_batch("aé", 2, &no_spares).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("typed 0 of 2 characters: the text needs 1 spare keycodes"),
            "{err:#}"
        );
        let empty = plan_single_batch("", 2, &no_spares).unwrap();
        assert!(empty.keys.is_empty());
        assert!(empty.bindings.is_empty());
    }

    #[test]
    fn plan_text_batches_errors_with_zero_spares_or_empty_mapping() {
        let no_spares = us_snippet_map(2, &[(38, &[b'a' as u32, b'A' as u32])], true);
        let err = plan_text_batches("a你", 2, &no_spares).unwrap_err();
        assert!(
            err.to_string()
                .contains("no spare keycode available to remap keysym 0x1004F60"),
            "{err:#}"
        );
        let err = plan_text_batches("a", 0, &[]).unwrap_err();
        assert!(
            err.to_string().contains("empty keyboard mapping"),
            "{err:#}"
        );
    }

    #[test]
    fn control_characters_are_refused_before_any_key_is_planned() {
        // Unused keys hold NoSymbol (0), which is also what U+0000 maps to.
        let syms = us_snippet_map(2, &[(38, &[b'a' as u32, b'A' as u32])], false);
        for (text, code) in [
            ("a\0a", "U+0000"),
            ("aa\u{8}", "U+0008"),
            ("\u{1b}aa", "U+001B"),
            ("a\u{7f}a", "U+007F"),
            ("a\u{85}a", "U+0085"),
        ] {
            let expected =
                format!("typed 0 of 3 characters: control character {code} cannot be typed");
            let batches = plan_text_batches(text, 2, &syms).unwrap_err();
            assert_eq!(batches.to_string(), expected, "{text:?}");
            let single = plan_single_batch(text, 2, &syms).unwrap_err();
            assert_eq!(single.to_string(), expected, "{text:?}");
        }
        // Line endings and tabs are the Return and Tab keys.
        let batch = plan_single_batch("a\n\r\ta", 2, &syms).unwrap();
        assert_eq!(batch.keys.len(), 5);
    }

    #[test]
    fn truncated_trailing_keysym_slice_does_not_panic() {
        // Keycode 8 = [a, A], keycode 9 = [0, 0], plus 1 stray u32 (< per=2).
        let syms = vec![b'a' as u32, b'A' as u32, 0, 0, 0];
        assert_eq!(available_spare_keycodes(2, &syms), vec![9]);
        let batches = plan_text_batches("aö", 2, &syms).unwrap();
        assert_eq!(batches[0].keys[1].keycode, 9);
    }

    #[test]
    fn run_planned_batches_binds_and_readies_before_sending_and_restores_on_success() {
        struct Guard<'a>(Vec<u8>, &'a RefCell<Vec<String>>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.1.borrow_mut().push(format!("restore:{:?}", self.0));
            }
        }
        let syms = vec![b'a' as u32, b'A' as u32, 0, 0, 0, 0]; // 8=a, 9=spare, 10=spare
        let batches = plan_text_batches("a你好你世a世", 2, &syms).unwrap();
        assert_eq!(batches.len(), 2);
        let log = RefCell::new(Vec::new());
        run_planned_batches(
            batches,
            "a你好你世a世".chars().count(),
            |bindings| {
                let kcs: Vec<u8> = bindings.iter().map(|b| b.keycode).collect();
                log.borrow_mut().push(format!("bind:{kcs:?}"));
                Ok(Guard(kcs, &log))
            },
            |guard| {
                log.borrow_mut().push(format!("ready:{:?}", guard.0));
                Ok(())
            },
            |key, has_extended| {
                assert!(has_extended);
                log.borrow_mut()
                    .push(format!("send:{}:flush={}", key.keycode, key.flush_before));
                Ok(())
            },
            |_guard| true,
        )
        .unwrap();
        assert_eq!(
            log.into_inner(),
            vec![
                "bind:[10, 9]",
                "ready:[10, 9]",
                "send:8:flush=false",
                "send:10:flush=true",
                "send:9:flush=false",
                "send:10:flush=false",
                "restore:[10, 9]",
                "bind:[10]",
                "ready:[10]",
                "send:10:flush=false",
                "send:8:flush=true",
                "send:10:flush=true",
                "restore:[10]",
            ]
        );
    }

    #[test]
    fn run_planned_batches_restores_guards_on_send_and_ready_errors() {
        struct Guard<'a>(&'a RefCell<usize>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                *self.0.borrow_mut() += 1;
            }
        }
        let syms = vec![b'a' as u32, b'A' as u32, 0, 0];

        let restored = RefCell::new(0);
        let batches = plan_text_batches("aö", 2, &syms).unwrap();
        let err = run_planned_batches(
            batches,
            2,
            |_| Ok(Guard(&restored)),
            |_| bail!("ping failed"),
            |_, _| panic!("must not send when ready fails"),
            |_| true,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "typed 0 of 2 characters: ping failed");
        assert_eq!(*restored.borrow(), 1);

        let restored = RefCell::new(0);
        let batches = plan_text_batches("aö", 2, &syms).unwrap();
        let err = run_planned_batches(
            batches,
            2,
            |_| Ok(Guard(&restored)),
            |_| Ok(()),
            |key, _| {
                if key.borrowed {
                    bail!("xtest failed");
                }
                Ok(())
            },
            |_| true,
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "xtest failed");
        assert_eq!(*restored.borrow(), 1);
    }

    #[test]
    fn run_planned_batches_stops_before_rebinding_when_client_unconfirmed() {
        let syms = vec![b'a' as u32, b'A' as u32, 0, 0];
        let batches = plan_text_batches("你好", 2, &syms).unwrap();
        let mut sent = Vec::new();
        let err = run_planned_batches(
            batches,
            2,
            |_| Ok(()),
            |()| Ok(()),
            |key, _| {
                sent.push(key.keycode);
                Ok(())
            },
            |()| false,
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "typed 1 of 2 characters: the client has not confirmed reading the keys on the spare keycodes the next characters need"
        );
        assert_eq!(sent, vec![9]);
    }
}
