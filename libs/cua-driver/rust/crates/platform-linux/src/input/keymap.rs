// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Key names, modifiers and borrowed keycodes.

use super::*;

pub(super) const CLICK_DELAY_MS: u64 = 35;

/// How long a virtual pointer holds a click's button down.
pub(super) const VIRTUAL_PRESS_HOLD: Duration = Duration::from_millis(12);

/// How long a key stays down before its release when text is typed with
/// `delay_ms` between keys (see [`cua_driver_core::pacing`]). Batched keys go
/// back to back.
pub(crate) fn key_hold(delay_ms: u64) -> Duration {
    if cua_driver_core::pacing::is_batched(delay_ms) {
        Duration::ZERO
    } else {
        Duration::from_millis(KEY_DELAY_MS)
    }
}

pub(super) fn modifier_codes<'a>(
    req: Request<'a>,
    conn: &'a RustConnection,
    mapping: &mut GetKeyboardMappingReply,
    modifiers: &[&str],
    guards: &mut Vec<RemappedKeycode<'a>>,
) -> Result<Vec<u8>> {
    modifiers
        .iter()
        .map(|name| {
            let (code, guard) =
                keycode_for_keysym(req, conn, mapping, key_name_to_keysym(name)?, name)?;
            guards.extend(guard);
            Ok(code)
        })
        .collect()
}

/// Find the keycode that emits `keysym`, plus whether Shift must be held (the
/// keysym sits in the shifted column of the keyboard map). Prefers the
/// unshifted column when a keysym appears in both. Keysym for ASCII / Latin-1
/// is just the codepoint.
pub(super) fn char_to_keycode_shift(
    mapping: &GetKeyboardMappingReply,
    keysym: u32,
) -> Option<(u8, bool)> {
    x11_text_plan::lookup_keycode_shift(mapping.keysyms_per_keycode, &mapping.keysyms, keysym)
}

/// Map a human key name (e.g. "Return", "F5", "a") to its X11 keysym. Pure name
/// resolution — no server interaction — split out from keycode lookup so the
/// keysym can be remapped onto a spare keycode when the keymap lacks it.
/// Resolve a key name in the shared X keysym vocabulary, or error on an
/// unknown name. Exposed crate-wide so input-adjacent paths (e.g. the
/// press_key terminal short-circuit gate) can test key identity against
/// this canonical mapping instead of a local string comparison.
pub(crate) fn key_name_to_keysym(key: &str) -> Result<u32> {
    // Common X11 keysym names.
    let keysym: u32 = match key.to_lowercase().as_str() {
        "return" | "enter" => 0xFF0D,
        "tab" => 0xFF09,
        "escape" | "esc" => 0xFF1B,
        "space" | " " => 0x0020,
        "backspace" => 0xFF08,
        "delete" | "del" => 0xFFFF,
        "insert" | "ins" => 0xFF63,
        "home" => 0xFF50,
        "end" => 0xFF57,
        "pageup" | "pgup" | "page_up" => 0xFF55,
        "pagedown" | "pgdn" | "page_down" => 0xFF56,
        "up" => 0xFF52,
        "down" => 0xFF54,
        "left" => 0xFF51,
        "right" => 0xFF53,
        "f1" => 0xFFBE,
        "f2" => 0xFFBF,
        "f3" => 0xFFC0,
        "f4" => 0xFFC1,
        "f5" => 0xFFC2,
        "f6" => 0xFFC3,
        "f7" => 0xFFC4,
        "f8" => 0xFFC5,
        "f9" => 0xFFC6,
        "f10" => 0xFFC7,
        "f11" => 0xFFC8,
        "f12" => 0xFFC9,
        "shift" => 0xFFE1,
        "ctrl" | "control" => 0xFFE3,
        "alt" => 0xFFE9,
        "super" | "meta" | "win" | "cmd" => 0xFFEB,
        "capslock" => 0xFFE5,
        "numlock" => 0xFF7F,
        // Common X keysym names for punctuation. The single-char branch below
        // already resolves the literal glyph ("+", "=", "*", "/"), but callers
        // that speak the X keysym-name vocabulary may pass the spelled-out name.
        // For the ASCII range the keysym value equals the codepoint.
        "plus" => 0x2B,
        "minus" | "dash" => 0x2D,
        "equal" | "equals" => 0x3D,
        "asterisk" | "star" => 0x2A,
        "slash" => 0x2F,
        "backslash" => 0x5C,
        "period" | "dot" => 0x2E,
        "comma" => 0x2C,
        "semicolon" => 0x3B,
        "colon" => 0x3A,
        "underscore" => 0x5F,
        "parenleft" => 0x28,
        "parenright" => 0x29,
        s if s.len() == 1 => s.chars().next().unwrap() as u32,
        _ => anyhow::bail!("Unknown key: {key}"),
    };
    Ok(keysym)
}

/// A keycode we have *temporarily* rebound to host a keysym that is absent from
/// the current X keyboard map (sparse/headless keymaps such as a minimal
/// Xwayland). On drop it reinstates the keycode's original keysyms so the
/// server's mapping is left exactly as we found it. The remap goes through
/// `XChangeKeyboardMapping` on a spare keycode.
pub(crate) struct RemappedKeycode<'a> {
    pub(super) req: Request<'a>,
    pub(super) conn: &'a RustConnection,
    pub(super) keycode: u8,
    pub(super) keysyms_per_keycode: u8,
    pub(super) original_keysyms: Vec<u32>,
    pub(super) restored: bool,
}

pub(super) fn write_keymap_runs(
    conn: &RustConnection,
    runs: &[x11_text_plan::KeymapRun],
) -> Result<()> {
    for run in runs {
        conn.change_keyboard_mapping(
            run.keycode_count,
            run.first_keycode,
            run.keysyms_per_keycode,
            &run.keysyms,
        )?;
    }
    Ok(())
}

pub(super) fn restore_keymap_runs(
    req: Request<'_>,
    conn: &RustConnection,
    runs: Vec<x11_text_plan::KeymapRun>,
) {
    if runs.is_empty() {
        return;
    }
    let restored = write_keymap_runs(conn, &runs)
        .and_then(|()| conn.get_input_focus().map_err(anyhow::Error::from))
        .and_then(|cookie| cookie.reply().map_err(anyhow::Error::from));
    if restored.is_ok() {
        return;
    }
    let Some(action) = req.abandoned() else {
        return;
    };
    let restore = move |conn: &RustConnection| write_keymap_runs(conn, &runs);
    if let Err(error) = send_abandoned(action, restore) {
        tracing::warn!("restoring borrowed keycodes after an abandoned call failed: {error:#}");
    }
}

impl Drop for RemappedKeycode<'_> {
    fn drop(&mut self) {
        if self.restored {
            return;
        }
        let original = std::mem::take(&mut self.original_keysyms);
        let runs = x11_text_plan::group_restore_runs(vec![(
            self.keycode,
            self.keysyms_per_keycode,
            original,
        )]);
        restore_keymap_runs(self.req, self.conn, runs);
    }
}

/// The spare keycodes one text has borrowed and when it last sent a key on
/// one. They stay bound until [`SPARE_KEYCODE_IDLE`] after that key:
/// `restore` waits out the rest of it and restores them in contiguous runs,
/// and so does dropping this.
pub(crate) struct BorrowedKeycodes<'a> {
    pub(super) guards: Vec<RemappedKeycode<'a>>,
    pub(super) last_key: Option<Instant>,
}

impl<'a> BorrowedKeycodes<'a> {
    pub(super) fn new(guards: Vec<RemappedKeycode<'a>>) -> Self {
        Self {
            guards,
            last_key: None,
        }
    }

    pub(super) fn push(&mut self, guard: RemappedKeycode<'a>) {
        self.guards.push(guard);
    }

    pub(super) fn extend(&mut self, guards: Vec<RemappedKeycode<'a>>) {
        self.guards.extend(guards);
    }

    pub(super) fn is_empty(&self) -> bool {
        self.guards.is_empty()
    }

    pub(super) fn contains(&self, keycode: u8) -> bool {
        self.guards.iter().any(|guard| guard.keycode == keycode)
    }

    /// A key on `keycode` was just sent.
    pub(super) fn mark_sent(&mut self, keycode: u8) {
        if self.contains(keycode) {
            self.last_key = Some(Instant::now());
        }
    }

    pub(super) fn idle_left(&self) -> Duration {
        self.last_key.map_or(Duration::ZERO, |at| {
            SPARE_KEYCODE_IDLE.saturating_sub(at.elapsed())
        })
    }

    pub(super) fn restore(&mut self) {
        if self.guards.is_empty() {
            self.last_key = None;
            return;
        }
        let idle = self.idle_left();
        if !idle.is_zero() {
            sleep(idle);
        }
        let req = self.guards[0].req;
        let conn = self.guards[0].conn;
        let entries: Vec<(u8, u8, Vec<u32>)> = self
            .guards
            .drain(..)
            .filter_map(|mut guard| {
                if guard.restored {
                    return None;
                }
                guard.restored = true;
                let original = std::mem::take(&mut guard.original_keysyms);
                Some((guard.keycode, guard.keysyms_per_keycode, original))
            })
            .collect();
        self.last_key = None;
        let runs = x11_text_plan::group_restore_runs(entries);
        restore_keymap_runs(req, conn, runs);
    }
}

impl Drop for BorrowedKeycodes<'_> {
    fn drop(&mut self) {
        self.restore();
    }
}

/// Whether a text may borrow `keycode`: every keysym slot is NoSymbol (0) — i.e.
/// completely unused — so borrowing it cannot clobber a real key. Keycode 8 is
/// evdev KEY_RESERVED, which a virtual keyboard cannot send, and the virtual
/// keyboard's warm-up taps its own keycode, so neither is ever borrowed.
pub(super) fn is_spare_keycode(keycode: usize, keysyms: &[u32]) -> bool {
    x11_text_plan::is_spare_keycode(keycode, keysyms)
}

/// Reserve a fully unused keycode for `keysym`, calling `bind` before updating
/// the local mapping. Returns the keycode and the value produced by `bind`.
pub(super) fn reserve_spare_keycode<G>(
    mapping: &mut GetKeyboardMappingReply,
    keysym: u32,
    mut bind: impl FnMut(u8, u8, &[u32], &[u32]) -> Result<G>,
) -> Result<(u8, G)> {
    let per = mapping.keysyms_per_keycode as usize;
    if per == 0 {
        bail!("empty keyboard mapping; cannot remap keysym 0x{keysym:X}");
    }

    // Scan high-to-low: high keycodes are far likelier to be free than the
    // low, populated ones.
    let spare = mapping
        .keysyms
        .chunks(per)
        .enumerate()
        .rev()
        .find(|&(i, syms)| is_spare_keycode(8 + i, syms))
        .map(|(i, _)| (8 + i) as u8)
        .ok_or_else(|| anyhow!("no spare keycode available to remap keysym 0x{keysym:X}"))?;

    // Snapshot the original keysyms (all NoSymbol, but capture them so restore is
    // exact regardless), then bind the requested keysym across every column of
    // the borrowed keycode so it resolves irrespective of modifier state/group.
    let idx = (spare as usize - 8) * per;
    let original_keysyms = mapping.keysyms[idx..idx + per].to_vec();
    let new_keysyms = vec![keysym; per];
    let guard = bind(spare, per as u8, &original_keysyms, &new_keysyms)?;
    mapping.keysyms[idx..idx + per].copy_from_slice(&new_keysyms);
    Ok((spare, guard))
}

/// Resolve `keysym` to a keycode usable in a synthetic key event. First scans
/// the existing keyboard mapping; if no keycode emits the keysym (common on
/// sparse headless keymaps like a minimal Xwayland) it borrows a spare keycode
/// and remaps it, returning a guard that restores the original mapping on drop.
/// The guard is `None` when the keysym was already present (no cleanup needed).
pub(super) fn keycode_for_keysym<'a>(
    req: Request<'a>,
    conn: &'a RustConnection,
    mapping: &mut GetKeyboardMappingReply,
    keysym: u32,
    key: &str,
) -> Result<(u8, Option<RemappedKeycode<'a>>)> {
    let per = mapping.keysyms_per_keycode as usize;
    if per > 0 {
        for (i, syms) in mapping.keysyms.chunks(per).enumerate() {
            if syms.contains(&keysym) {
                return Ok(((8 + i) as u8, None));
            }
        }
    }

    // Not in the map — fall back to remapping a spare keycode.
    let (keycode, guard) = reserve_spare_keycode(mapping, keysym, |spare, per, original, new| {
        let cookie = conn.change_keyboard_mapping(1, spare, per, new)?;
        let guard = RemappedKeycode {
            req,
            conn,
            keycode: spare,
            keysyms_per_keycode: per,
            original_keysyms: original.to_vec(),
            restored: false,
        };
        cookie.check()?;
        Ok(guard)
    })
    .with_context(|| {
        format!("Keysym 0x{keysym:X} not in keyboard map for key '{key}' and no spare keycode could be remapped")
    })?;
    Ok((keycode, Some(guard)))
}

pub(super) fn modifiers_to_state(modifiers: &[&str]) -> KeyButMask {
    let mut state = 0u16;
    for m in modifiers {
        match m.to_lowercase().as_str() {
            "shift" => state |= u16::from(KeyButMask::SHIFT),
            "ctrl" | "control" => state |= u16::from(KeyButMask::CONTROL),
            "alt" | "mod1" => state |= u16::from(KeyButMask::MOD1),
            "super" | "mod4" | "win" | "meta" => state |= u16::from(KeyButMask::MOD4),
            _ => {}
        }
    }
    KeyButMask::from(state)
}

#[cfg(test)]
mod key_name_alias_tests {
    use super::{
        char_to_keycode_shift, key_name_to_keysym, reserve_spare_keycode, x11_text_plan,
        GetKeyboardMappingReply,
    };

    #[test]
    fn text_batches_types_more_distinct_unmapped_characters_than_spares() {
        use std::cell::RefCell;
        struct Restore<'a>(Vec<u8>, &'a RefCell<Vec<(&'static str, u8)>>);
        impl Drop for Restore<'_> {
            fn drop(&mut self) {
                for &keycode in &self.0 {
                    self.1.borrow_mut().push(("restore", keycode));
                }
            }
        }
        let mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec!['a' as u32, 'A' as u32, 0, 0, 0, 0],
        };
        let text = "a你好你世a世";
        let batches =
            x11_text_plan::plan_text_batches(text, mapping.keysyms_per_keycode, &mapping.keysyms)
                .unwrap();
        let log = RefCell::new(Vec::new());
        x11_text_plan::run_planned_batches(
            batches,
            text.chars().count(),
            |bindings| {
                let mut keycodes = Vec::with_capacity(bindings.len());
                for binding in bindings {
                    log.borrow_mut().push(("remap", binding.keycode));
                    keycodes.push(binding.keycode);
                }
                Ok(Restore(keycodes, &log))
            },
            |_| Ok(()),
            |key, _| {
                log.borrow_mut().push(("send", key.keycode));
                Ok(())
            },
            |_| true,
        )
        .unwrap();
        assert_eq!(
            log.into_inner(),
            [
                ("remap", 10),
                ("remap", 9),
                ("send", 8),
                ("send", 10),
                ("send", 9),
                ("send", 10),
                ("restore", 10),
                ("restore", 9),
                ("remap", 10),
                ("send", 10),
                ("send", 8),
                ("send", 10),
                ("restore", 10),
            ]
        );
    }

    #[test]
    fn spare_keycodes_skip_keycode_8() {
        let mut mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec![0, 0, 0, 0, 'a' as u32, 'A' as u32],
        };
        let mut reserve = || reserve_spare_keycode(&mut mapping, 0x100_4f60, |_, _, _, _| Ok(()));
        assert_eq!(reserve().unwrap().0, 9);
        assert_eq!(
            reserve().unwrap_err().to_string(),
            "no spare keycode available to remap keysym 0x1004F60"
        );
    }

    #[test]
    fn the_virtual_keyboard_warm_up_keycode_is_never_borrowed() {
        let mut keysyms = vec![0; (255 - 8 + 1) * 2];
        let free = |keycode: usize| (keycode - 8) * 2;
        keysyms[free(255)..free(255) + 2].copy_from_slice(&['a' as u32, 'A' as u32]);
        keysyms[..free(247)].fill('b' as u32);
        keysyms[free(249)..free(255)].fill('b' as u32);
        let mut mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms,
        };
        let mut reserve = || reserve_spare_keycode(&mut mapping, 0x100_4f60, |_, _, _, _| Ok(()));
        assert_eq!(reserve().unwrap().0, 247);
        assert!(reserve().is_err());
    }

    #[test]
    fn text_batches_do_not_count_keycode_8_as_spare() {
        let mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec![0, 0, 0, 0, 'a' as u32, 'A' as u32],
        };
        let text = "你好";
        let batches =
            x11_text_plan::plan_text_batches(text, mapping.keysyms_per_keycode, &mapping.keysyms)
                .unwrap();
        let mut events = Vec::new();
        x11_text_plan::run_planned_batches(
            batches,
            text.chars().count(),
            |_| Ok(()),
            |()| Ok(()),
            |key, _| {
                events.push(key.keycode);
                Ok(())
            },
            |()| true,
        )
        .unwrap();
        assert_eq!(events, [9, 9]);
    }

    #[test]
    fn text_batches_reports_progress_when_a_later_batch_fails() {
        let mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec!['a' as u32, 'A' as u32, 0, 0],
        };
        let text = "你a好";
        let batches =
            x11_text_plan::plan_text_batches(text, mapping.keysyms_per_keycode, &mapping.keysyms)
                .unwrap();
        let mut events = Vec::new();
        let mut batch_idx = 0usize;
        let error = x11_text_plan::run_planned_batches(
            batches,
            text.chars().count(),
            |_| {
                let current = batch_idx;
                batch_idx += 1;
                if current == 0 {
                    Ok(())
                } else {
                    anyhow::bail!("keymap changed")
                }
            },
            |()| Ok(()),
            |key, _| {
                events.push(key.keycode);
                Ok(())
            },
            |()| true,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "typed 2 of 3 characters: keymap changed");
        assert_eq!(events, [9, 8]);
    }

    #[test]
    fn text_batches_stop_before_rebinding_keycodes_the_client_has_not_read() {
        let mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: 2,
            sequence: 0,
            keysyms: vec!['a' as u32, 'A' as u32, 0, 0],
        };
        for (text, result) in [
            ("你", Ok(vec![9])),
            ("你好", Err("typed 1 of 2 characters: the client has not confirmed reading the keys on the spare keycodes the next characters need")),
        ] {
            let batches = x11_text_plan::plan_text_batches(
                text,
                mapping.keysyms_per_keycode,
                &mapping.keysyms,
            )
            .unwrap();
            let mut events = Vec::new();
            let typed = x11_text_plan::run_planned_batches(
                batches,
                text.chars().count(),
                |_| Ok(()),
                |()| Ok(()),
                |key, _| {
                    events.push(key.keycode);
                    Ok(())
                },
                |()| false,
            )
            .map(|()| events)
            .map_err(|error| error.to_string());
            assert_eq!(typed, result.map_err(String::from), "{text}");
        }
    }

    #[test]
    fn shifted_column_glyphs_need_shift_and_base_glyphs_do_not() {
        let per = 2usize;
        let mut keysyms = vec![0u32; (248 - 8 + 1) * per];
        let mut set = |keycode: usize, syms: [u32; 2]| {
            let idx = (keycode - 8) * per;
            keysyms[idx..idx + per].copy_from_slice(&syms);
        };
        set(43, [0x68, 0x48]);
        set(11, [0x32, 0x40]);
        let mapping = GetKeyboardMappingReply {
            keysyms_per_keycode: per as u8,
            sequence: 0,
            keysyms,
        };
        for (ch, keycode, needs_shift) in [
            ('H', 43, true),
            ('@', 11, true),
            ('h', 43, false),
            ('2', 11, false),
        ] {
            assert_eq!(
                char_to_keycode_shift(&mapping, ch as u32),
                Some((keycode, needs_shift)),
                "{ch:?}"
            );
        }
    }

    #[test]
    fn common_key_name_aliases_resolve_to_the_expected_keysym() {
        // Page_Up / Page_Down: the underscore form is the literal X11 keysym
        // name and a common cross-platform prompt spelling; only the
        // no-underscore "pageup"/"pgup" aliases existed before.
        assert_eq!(key_name_to_keysym("Page_Up").unwrap(), 0xFF55);
        assert_eq!(key_name_to_keysym("page_up").unwrap(), 0xFF55);
        assert_eq!(
            key_name_to_keysym("Page_Up").unwrap(),
            key_name_to_keysym("pageup").unwrap()
        );
        assert_eq!(key_name_to_keysym("Page_Down").unwrap(), 0xFF56);
        assert_eq!(
            key_name_to_keysym("Page_Down").unwrap(),
            key_name_to_keysym("pgdn").unwrap()
        );
        // "cmd": common cross-platform prompt name for the Super/Meta/Windows
        // key; must alias to the same keysym as "super"/"meta"/"win".
        assert_eq!(key_name_to_keysym("cmd").unwrap(), 0xFFEB);
        assert_eq!(
            key_name_to_keysym("cmd").unwrap(),
            key_name_to_keysym("super").unwrap()
        );
    }
}

#[cfg(test)]
#[test]
fn only_paced_keys_are_held() {
    assert_eq!(key_hold(0), Duration::ZERO);
    assert_eq!(key_hold(30), Duration::from_millis(KEY_DELAY_MS));
}
