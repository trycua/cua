// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! On Xvfb a non-core master keyboard in PointerRoot mode delivers to
//! the app under its paired pointer. The real keyboard keeps its focus.
//! Only for the exact window of a live dispatch on a disposable display.

use super::{action, with_pointer, Pointer};
use crate::atspi::native::{private_field, ObjectRef};
use crate::input::{char_to_keycode_shift, key_name_to_keysym, type_text_with_preflight};
use anyhow::{ensure, Context, Result};
use x11rb::connection::Connection;
use x11rb::protocol::xinput::{ConnectionExt as _, DeviceType, GrabOwner};
use x11rb::protocol::xproto::{
    ConnectionExt as _, GetKeyboardMappingReply, GrabMode, GrabStatus, InputFocus, KEY_PRESS_EVENT,
    KEY_RELEASE_EVENT,
};
use x11rb::protocol::xtest::ConnectionExt as _;

pub(crate) enum Keys {
    Text(String),
    Chord(String, Vec<String>),
}

#[derive(Clone, Copy)]
struct Stroke {
    modifier: Option<u8>,
    key: u8,
}

impl Keys {
    // Map the entire request before sending the first key. No global
    // keymap changes, lock toggles or clipboard writes on this route.
    fn plan(&self, map: &GetKeyboardMappingReply) -> Result<Vec<Stroke>> {
        let key = |name: &str| {
            char_to_keycode_shift(map, key_name_to_keysym(name)?)
                .filter(|(_, shifted)| !shifted)
                .map(|(code, _)| code)
                .context("key unavailable on private keyboard")
        };
        match self {
            Self::Chord(name, mods) => {
                let modifier = match mods.as_slice() {
                    [] => None,
                    [m] if m.eq_ignore_ascii_case("ctrl") || m.eq_ignore_ascii_case("control") => {
                        Some(key(m)?)
                    }
                    _ => anyhow::bail!("unsupported private keyboard modifiers"),
                };
                Ok(vec![Stroke {
                    key: key(name)?,
                    modifier,
                }])
            }
            Self::Text(text) => {
                ensure!(!text.is_empty(), "empty private text");
                let mut strokes = Vec::new();
                type_text_with_preflight::<()>(
                    text,
                    map,
                    |_, _| anyhow::bail!("private keyboard cannot remap keys"),
                    |code, shifted| {
                        strokes.push(Stroke {
                            key: code,
                            modifier: if shifted { Some(key("shift")?) } else { None },
                        });
                        Ok(())
                    },
                )?;
                Ok(strokes)
            }
        }
    }

    pub(crate) fn send(self, pid: u32, xid: u64) -> Result<()> {
        self.deliver(pid, xid, None)
    }

    pub(crate) fn replace(pid: u32, xid: u64, target: &ObjectRef, text: String) -> Result<()> {
        ensure!(
            !text.chars().any(char::is_control),
            "field replacement requires single-line text"
        );
        let keys = if text.is_empty() {
            Self::Chord("backspace".into(), vec![])
        } else {
            Self::Text(text)
        };
        keys.deliver(pid, xid, Some(target))
    }

    fn deliver(self, pid: u32, xid: u64, target: Option<&ObjectRef>) -> Result<()> {
        crate::input::focus_guard::edit(pid, || {
            with_pointer(pid, xid, |p| {
                let c = p.conn;
                action::fence(c.stream())?;
                let map = c.get_keyboard_mapping(8, 248)?.reply()?;
                let strokes = self.plan(&map)?;
                ensure!(
                    p.keyboard > 3 && p.keyboard != p.device,
                    "refusing core keyboard"
                );
                let pair = c.xinput_xi_query_device(p.keyboard)?.reply()?;
                ensure!(
                    matches!(pair.infos.as_slice(), [kb] if kb.enabled && kb.type_ == DeviceType::MASTER_KEYBOARD && kb.attachment == p.device),
                    "private keyboard is not paired"
                );
                let at = p.exposed_point()?;
                p.move_to(at.0, at.1, false)?;
                if let Some(target) = target {
                    let select = Self::Chord("a".into(), vec!["ctrl".into()]).plan(&map)?;
                    private_field::prepare(target, false)?;
                    p.stroke(at, select[0])?;
                    private_field::prepare(target, true)?;
                }
                for (n, stroke) in strokes.iter().enumerate() {
                    // Let the app and stop channel drain long pastes.
                    // Never sleep with the server grabbed or a key held.
                    if n > 0 && n % 16 == 0 {
                        crate::interaction::pause(std::time::Duration::from_millis(12));
                    }
                    p.stroke(at, *stroke).with_context(|| {
                        format!("private keyboard stopped at key {} of {}. Check for partial input before retrying", n+1, strokes.len())
                    })?;
                }
                Ok(())
            })
        })
    }
}

impl Pointer<'_> {
    // The pointer routes keys to a window. It never clicks or selects a
    // field. Only use a point that actually belongs to this window.
    fn exposed_point(&self) -> Result<(i32, i32)> {
        let (w, h) = (i32::from(self.size.0), i32::from(self.size.1));
        for y in [h / 2, 8, h - 9] {
            for x in [w / 2, 8, w - 9] {
                if (0..w).contains(&x) && (0..h).contains(&y) && self.exposed(x, y, false)? {
                    return Ok((x, y));
                }
            }
        }
        anyhow::bail!("no verified exposed point for private keyboard")
    }

    fn stroke(&self, at: (i32, i32), stroke: Stroke) -> Result<()> {
        let c = self.conn;
        let _guard = self.at(at)?;
        let focus = c.xinput_xi_get_focus(self.keyboard)?.reply()?.focus;
        ensure!(
            focus == u32::from(InputFocus::POINTER_ROOT),
            "private keyboard focus changed"
        );
        let grab = c
            .xinput_xi_grab_device(
                self.root,
                x11rb::CURRENT_TIME,
                x11rb::NONE,
                self.keyboard,
                GrabMode::ASYNC,
                GrabMode::ASYNC,
                GrabOwner::NO_OWNER,
                &[],
            )?
            .reply()?;
        ensure!(
            grab.status == GrabStatus::SUCCESS,
            "private keyboard is grabbed"
        );
        c.xinput_xi_ungrab_device(x11rb::CURRENT_TIME, self.keyboard)?
            .check()?;
        // Admit a balanced press/release together. Never leave a modifier
        // held just because cancellation raced a text block.
        let pending = action::admit(|| {
            [
                stroke.modifier,
                Some(stroke.key),
                Some(stroke.key),
                stroke.modifier,
            ]
            .into_iter()
            .enumerate()
            .filter_map(|(i, k)| {
                k.map(|code| {
                    let event = if i < 2 {
                        KEY_PRESS_EVENT
                    } else {
                        KEY_RELEASE_EVENT
                    };
                    c.xtest_fake_input(event, code, 0, self.root, 0, 0, 0)
                })
            })
            .collect::<Vec<_>>()
        })?;
        c.flush()?;
        for request in pending {
            request?.check()?;
        }
        Ok(())
    }
}
