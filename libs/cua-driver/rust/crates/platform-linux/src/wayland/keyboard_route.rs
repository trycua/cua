// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which route a Wayland keyboard call took, so a tool's reply names the
//! route that really sent the keys instead of assuming one.

use super::activation::{activate_window_for_input, kwin_bound};
use super::cua_compositor::{
    inject_focused_pid, inject_hotkey, inject_press_key, inject_type_text, is_inject_mode,
};
#[cfg(feature = "portal-input")]
use super::libei;
#[cfg(feature = "portal-input")]
use super::libei_input::{libei_hotkey, libei_press_key, libei_type_text};
use super::text_keys::{chord_keysym, key_to_keysym, partition_modifiers};
use super::{niri, text_keys, virtual_keyboard};
use crate::input::Request;
use crate::routes::{first_route, keyboard_routes, KeyboardRoute, Outcome};

/// A route Wayland keyboard input can go out on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyboardVia {
    /// niri's own keymap, over its IPC.
    Niri,
    /// The wlroots virtual keyboard (`zwp_virtual_keyboard_v1`), directly or
    /// through `wtype`.
    VirtualKeyboard,
    /// libei, through the RemoteDesktop portal or KWin's EIS.
    Libei,
    /// The nested cua-compositor's control socket.
    Compositor,
}

impl KeyboardVia {
    /// The route as a reply names it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Niri => "niri's keyboard",
            Self::VirtualKeyboard => "Wayland virtual-keyboard",
            Self::Libei => "libei",
            Self::Compositor => "cua-compositor",
        }
    }
}

/// Route one key, chord or text run. The backend that sent it travels
/// with the result, including when wtype falls through to libei.
#[derive(Clone, Copy)]
pub(super) enum Keyboard<'a> {
    Text(&'a str),
    Key(&'a str),
    Chord(&'a [String]),
}

impl Keyboard<'_> {
    pub(super) fn send(self, req: Request<'_>, window: Option<u64>) -> anyhow::Result<KeyboardVia> {
        kwin_bound(req, window, |req| {
            if let Some(id) = window {
                activate_window_for_input(req, id)?;
            }
            first_route(
                "keyboard",
                keyboard_routes(crate::desktop::desktop()),
                |route| self.try_route(req, route, window),
            )
        })
    }

    fn try_route(
        self,
        req: Request<'_>,
        route: KeyboardRoute,
        window: Option<u64>,
    ) -> Outcome<KeyboardVia> {
        use KeyboardRoute::*;
        match route {
            Injected if window.is_none() && is_inject_mode() => inject_focused_pid(req)
                .and_then(|pid| match self {
                    Self::Text(text) => inject_type_text(req, pid, text),
                    Self::Key(key) => inject_press_key(req, pid, key),
                    Self::Chord(keys) => inject_hotkey(req, pid, keys),
                })
                .map(|()| KeyboardVia::Compositor)
                .into(),
            Niri if niri::is_session() => {
                let target = window.or_else(|| req.target.map(|target| target.id));
                match self {
                    Self::Text(text) => niri::keyboard::type_text(req, target, text),
                    Self::Key(key) => niri::keyboard::press(req, target, &[], &key_to_keysym(key)),
                    Self::Chord(keys) => partition_modifiers(keys).and_then(|(mods, key)| {
                        niri::keyboard::press(req, target, &mods, &chord_keysym(&key))
                    }),
                }
                .map(|()| KeyboardVia::Niri)
                .into()
            }
            VirtualKeyboard if req.gate.is_none() => {
                if let Self::Chord(keys) = self {
                    let (mods, key) = match partition_modifiers(keys) {
                        Ok(chord) => chord,
                        Err(error) => return Outcome::Refused(error),
                    };
                    if virtual_keyboard::hotkey(req, &mods, &key).is_ok() {
                        return Outcome::Done(KeyboardVia::VirtualKeyboard);
                    }
                }
                Outcome::NotApplicable
            }
            Wtype => self.wtype(req, window).into(),
            _ => Outcome::NotApplicable,
        }
    }

    /// KWin's gate only sees libei events. Re-confirm the target after
    /// portal readiness, which can take long enough for focus to change.
    fn wtype(self, req: Request<'_>, window: Option<u64>) -> anyhow::Result<KeyboardVia> {
        let result = if req.gate.is_some() {
            Err(std::io::Error::other("KWin input goes through libei"))
        } else {
            let mut cmd = std::process::Command::new("wtype");
            match self {
                Self::Text(text) => cmd.args(["-k", "Shift_L", "--", text]),
                Self::Key(key) => cmd.args(["-k", "Shift_L", "-k", &key_to_keysym(key)]),
                Self::Chord(keys) => {
                    let (mods, key) = partition_modifiers(keys)?;
                    cmd.args(wtype_hotkey_args(&mods, &key_to_keysym(&key)))
                }
            }
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
            let child = req.admit(|| cmd.spawn())?;
            child.and_then(|child| child.wait_with_output())
        };
        let error = match result {
            Ok(out) if out.status.success() => return Ok(KeyboardVia::VirtualKeyboard),
            Ok(out) => anyhow::anyhow!("wtype failed: {}", String::from_utf8_lossy(&out.stderr)),
            Err(e) => anyhow::anyhow!("wtype unavailable: {e}"),
        };
        #[cfg(feature = "portal-input")]
        {
            tracing::info!(%error, "trying libei for keyboard input");
            libei::wait_keyboard_ready()?;
            if let Some(id) = window {
                activate_window_for_input(req, id)?;
            }
            match self {
                Self::Text(text) => libei_type_text(req, text)?,
                Self::Key(key) => libei_press_key(req, key)?,
                Self::Chord(keys) => {
                    let (mods, key) = partition_modifiers(keys)?;
                    libei_hotkey(req, &mods, &key)?;
                }
            }
            Ok(KeyboardVia::Libei)
        }
        #[cfg(not(feature = "portal-input"))]
        {
            let _ = window;
            Err(error)
        }
    }
}

/// The reply suffix for keys sent on `route`, e.g. `" (via libei)"`.
pub fn via(route: Option<KeyboardVia>) -> String {
    route.map_or_else(String::new, |route| format!(" (via {})", route.label()))
}

/// Type into an already verified surface. Validate and normalize the
/// entire string before emitting anything, even for per-character pacing.
pub fn type_text_focused(req: Request<'_>, text: &str) -> anyhow::Result<Option<KeyboardVia>> {
    type_text_focused_paced(req, text, std::time::Duration::ZERO)
}

pub fn type_text_focused_paced(
    req: Request<'_>,
    text: &str,
    gap: std::time::Duration,
) -> anyhow::Result<Option<KeyboardVia>> {
    let text = text_keys::typable_text(text)?;
    if text.is_empty() {
        return Ok(None);
    }
    if gap.is_zero() {
        return Keyboard::Text(&text).send(req, None).map(Some);
    }
    let total = text.chars().count();
    let mut route = None;
    let mut buf = [0u8; 4];
    for (done, ch) in text.chars().enumerate() {
        route = Some(
            match Keyboard::Text(ch.encode_utf8(&mut buf)).send(req, None) {
                Err(error) if done > 0 => return Err(stopped_after(done, total, &error)),
                result => result?,
            },
        );
        req.pause(gap);
    }
    Ok(route)
}

fn stopped_after(done: usize, total: usize, error: &anyhow::Error) -> anyhow::Error {
    let detail = format!("{error:#}");
    let detail = detail
        .strip_suffix(text_keys::NOTHING_TYPED)
        .map_or(detail.as_str(), |rest| rest.trim_end_matches("; "));
    anyhow::anyhow!("type_text stopped after {done} of {total} characters: {detail}")
}

pub fn press_key_focused(req: Request<'_>, key: &str) -> anyhow::Result<KeyboardVia> {
    Keyboard::Key(key).send(req, None)
}

pub fn hotkey(req: Request<'_>, window_id: u64, keys: &[String]) -> anyhow::Result<()> {
    Keyboard::Chord(keys).send(req, Some(window_id)).map(drop)
}

pub fn hotkey_focused(req: Request<'_>, keys: &[String]) -> anyhow::Result<KeyboardVia> {
    Keyboard::Chord(keys).send(req, None)
}

pub(super) fn wtype_hotkey_args(mods: &[String], keysym: &str) -> Vec<String> {
    // Keep the same harmless first-event primer used by `press_key`. A fresh
    // virtual-keyboard object on headless seats can drop its first event. Give
    // wlroots one event cycle after the primer and modifier transitions;
    // otherwise Chromium can miss a coalesced shortcut even though wtype exits
    // successfully.
    let mut args: Vec<String> = vec!["-k".into(), "Shift_L".into(), "-s".into(), "30".into()];
    for m in mods {
        args.push("-M".into());
        args.push(m.clone());
    }
    args.push("-s".into());
    args.push("20".into());
    args.push("-k".into());
    args.push(keysym.to_owned());
    args.push("-s".into());
    args.push("20".into());
    // Release modifiers in reverse press order.
    for m in mods.iter().rev() {
        args.push("-m".into());
        args.push(m.clone());
    }
    args
}

/// The time the input route may spend between the parts of `text`, at most.
pub(crate) fn text_pacing(text: &str) -> std::time::Duration {
    #[cfg(feature = "portal-input")]
    {
        libei::text_pacing(text)
    }
    #[cfg(not(feature = "portal-input"))]
    {
        let _ = text;
        std::time::Duration::ZERO
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reply_only_names_a_route_that_sent_input() {
        assert_eq!(via(None), "");
        assert_eq!(via(Some(KeyboardVia::Libei)), " (via libei)");
        assert_eq!(via(Some(KeyboardVia::Niri)), " (via niri's keyboard)");
    }

    /// Paced text is refused whole, as unpaced text is, so a retry can't type
    /// its start twice.
    #[test]
    fn paced_text_with_a_late_control_character_types_nothing() {
        let error = super::type_text_focused_paced(
            crate::input::Request::default(),
            "abc\u{8}",
            std::time::Duration::ZERO,
        )
        .unwrap_err()
        .to_string();
        assert_eq!(
            error,
            "foreground_unavailable: control character U+0008 cannot be typed; nothing was typed"
        );
    }

    #[test]
    fn a_refusal_after_some_text_went_out_does_not_say_nothing_was_typed() {
        let refusal = super::text_keys::refused("no keyboard for a line break");
        assert_eq!(
            super::stopped_after(1, 2, &refusal).to_string(),
            "type_text stopped after 1 of 2 characters: foreground_unavailable: no keyboard for a line break"
        );
    }

    #[test]
    #[ignore = "requires a focused native Wayland surface and wtype"]
    fn standalone_modifiers_reach_wayland_keyboard() {
        for key in ["meta", "ctrl", "alt", "shift"] {
            press_key_focused(crate::input::Request::default(), key)
                .unwrap_or_else(|error| panic!("{key}: {error}"));
            press_key_focused(crate::input::Request::default(), "escape")
                .expect("input remains usable after a modifier tap");
        }
    }

    #[test]
    fn wtype_hotkey_keeps_primer_chord_and_releases_in_order() {
        let args = wtype_hotkey_args(&["ctrl".into(), "shift".into()], "7");
        assert_eq!(
            args,
            [
                "-k", "Shift_L", "-s", "30", "-M", "ctrl", "-M", "shift", "-s", "20", "-k", "7",
                "-s", "20", "-m", "shift", "-m", "ctrl",
            ]
        );
    }
}
