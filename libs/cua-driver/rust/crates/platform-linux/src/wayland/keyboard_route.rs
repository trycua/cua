// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Which route a Wayland keyboard call took, so a tool's reply names the
//! route that really sent the keys instead of assuming one.

use super::*;
use crate::routes::{first_route, keyboard_routes};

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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_reply_only_names_a_route_that_sent_input() {
        assert_eq!(via(None), "");
        assert_eq!(via(Some(KeyboardVia::Libei)), " (via libei)");
        assert_eq!(via(Some(KeyboardVia::Niri)), " (via niri's keyboard)");
    }
}
