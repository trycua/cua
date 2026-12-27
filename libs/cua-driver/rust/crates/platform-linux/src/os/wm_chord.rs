// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Chords that the window manager acts on, not the app.

use super::{reach::is_modifier, sent::behind};
use crate::{
    input::{
        delivery::DeliveryMode,
        focus_report::{opened, SameAppWindow},
    },
    x11::WindowInfo,
};
use cua_driver_core::{
    action_record::{ActionTransport, EvidenceKind},
    desktop_state::spawn_blocking,
    os_backend::{notes, DeliveryOutcome, Refusal},
};
use std::time::Duration;

/// A chord the window manager, not the application, acts on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WmChord {
    /// Alt+F4: close the target window (`_NET_CLOSE_WINDOW`).
    CloseWindow,
    /// Super+*, Alt+Tab, Ctrl+Alt+*, Alt+F7/F8/F10/space/Escape: a WM binding
    /// with no window-addressed equivalent.
    Unavailable,
}

/// mutter's key bindings are passive grabs on the core keyboard. A chord from
/// the session's virtual master keyboard (background delivery) reaches the
/// client window, never the WM, so `alt+F4` / `super+a` / `alt+tab` silently
/// do nothing. Recognise them so the tool can act (close the window through
/// EWMH) or refuse with a typed reason instead of reporting `unverifiable`.
fn wm_chord_kind(key: &str, modifiers: &[String]) -> Option<WmChord> {
    let mods: Vec<String> = modifiers
        .iter()
        .map(|m| m.trim().to_ascii_lowercase())
        .collect();
    let has = |names: &[&str]| mods.iter().any(|m| names.contains(&m.as_str()));
    let alt = has(&["alt", "alt_l", "alt_r", "option"]);
    let ctrl = has(&["ctrl", "control", "ctrl_l", "ctrl_r"]);
    let shift = has(&["shift", "shift_l", "shift_r"]);
    let super_ = has(&[
        "super", "super_l", "super_r", "meta", "win", "cmd", "command", "hyper",
    ]);
    let key_lower = key.trim().to_ascii_lowercase();
    let wm_key = matches!(
        key_lower.as_str(),
        "f5" | "f7" | "f8" | "f10" | "space" | "escape" | "esc"
    );
    match key_lower.as_str() {
        _ if super_ || (alt && ctrl) => Some(WmChord::Unavailable),
        "f4" if alt => Some(WmChord::CloseWindow),
        "tab" if alt => Some(WmChord::Unavailable),
        _ if alt && !shift && wm_key => Some(WmChord::Unavailable),
        _ => None,
    }
}

/// Whether a background chord asks the window manager to close the window
/// ([`close_window`]). Its other chords are refused.
pub(crate) fn closes_window(
    key: &str,
    modifiers: &[String],
    delivery: DeliveryMode,
) -> Result<bool, Refusal> {
    if delivery.is_foreground() || crate::wayland::is_wayland() || crate::wayland::is_inject_mode()
    {
        return Ok(false);
    }
    match wm_chord_kind(key, modifiers) {
        None => Ok(false),
        Some(WmChord::CloseWindow) => Ok(true),
        Some(WmChord::Unavailable) => {
            let detail =
                "the window manager handles this chord, and it hears only the user's keyboard";
            Err(Refusal::background(detail).reason("wm_chord_unavailable"))
        }
    }
}

/// Alt+F4 in background mode: ask the WM to close the window
/// (`_NET_CLOSE_WINDOW` -> `WM_DELETE_WINDOW`) and watch it go.
pub(crate) async fn close_window(pid: u32, xid: u64) -> Result<DeliveryOutcome, Refusal> {
    let windows = move || spawn_blocking(move || crate::x11::list_windows(Some(pid)));
    let before: Vec<WindowInfo> = windows().await.unwrap_or_default();
    spawn_blocking(move || crate::x11::close_window(xid, pid))
        .await
        .map_err(Refusal::task)?
        .map_err(|error| Refusal::failed(format!("{error:#}")).reason("close_window_failed"))?;
    let ms = Duration::from_millis;
    let closed = cua_driver_core::pacing::poll_after(ms(2000), ms(20), || async move {
        let viewable = spawn_blocking(move || crate::x11::window_is_viewable(xid)).await;
        matches!(viewable, Ok(false))
    })
    .await;
    let after = windows().await.unwrap_or_default();
    let dialog = after
        .into_iter()
        .find(|window| window.is_on_screen && before.iter().all(|old| old.xid != window.xid));
    // The close request is an XSendEvent client message to the root. A window
    // it opened instead is most likely a save or confirm dialog.
    let sent = behind(ActionTransport::LinuxXSendEvent);
    let sent = if closed {
        let change = format!("window {xid} of pid {pid} closed after _NET_CLOSE_WINDOW");
        sent.verified(EvidenceKind::WindowChange, change)
    } else if let Some(window) = &dialog {
        let change = format!("window {} opened after the close request", window.xid);
        sent.evidence(EvidenceKind::WindowChange, change)
    } else {
        sent.note(notes::NOTHING_CHANGED)
    };
    Ok(sent.noted(dialog.map(|window| {
        opened(&SameAppWindow {
            window: window.xid,
            title: window.title,
            focused: false,
        })
    })))
}

/// `press_key` accepts `"alt+F4"` / `"ctrl+shift+t"` style keys: everything
/// before the last `+` is a modifier. A bare `"+"` stays the plus key.
pub(crate) fn split_key_combo(key: &str) -> (Vec<String>, String) {
    if key.len() <= 1 || !key.contains('+') {
        return (Vec::new(), key.to_owned());
    }
    let mut parts: Vec<&str> = key.split('+').collect();
    let last = parts.pop().unwrap_or("");
    let last = if last.is_empty() { "+" } else { last };
    let modifiers: Vec<String> = parts
        .into_iter()
        .filter(|part| !part.is_empty())
        .map(str::to_owned)
        .collect();
    if !modifiers.is_empty() && modifiers.iter().all(|m| is_modifier(m)) {
        (modifiers, last.to_owned())
    } else {
        (Vec::new(), key.to_owned())
    }
}

#[cfg(test)]
mod background_keyboard_route_tests {
    use super::{split_key_combo, wm_chord_kind, WmChord};

    #[test]
    fn key_combos_split_into_modifiers_and_key() {
        for (combo, held, key) in [
            ("alt+F4", &["alt"][..], "F4"),
            ("ctrl+shift+t", &["ctrl", "shift"], "t"),
            ("+", &[], "+"),
            ("ctrl++", &["ctrl"], "+"),
            ("Return", &[], "Return"),
            // Not a modifier prefix: left untouched for the keysym resolver.
            ("a+b", &[], "a+b"),
        ] {
            let held: Vec<_> = held.iter().map(|key| key.to_string()).collect();
            assert_eq!(split_key_combo(combo), (held, key.to_owned()));
        }
    }

    #[test]
    fn wm_chords_are_recognised() {
        use WmChord::{CloseWindow, Unavailable};
        for (key, held, expected) in [
            ("F4", &["alt"][..], Some(CloseWindow)),
            ("f4", &["Alt_L"], Some(CloseWindow)),
            ("Tab", &["alt"], Some(Unavailable)),
            ("Tab", &["alt", "shift"], Some(Unavailable)),
            ("a", &["super"], Some(Unavailable)),
            ("t", &["ctrl", "alt"], Some(Unavailable)),
            ("F4", &["ctrl", "alt"], Some(Unavailable)),
            // Application chords stay with the application.
            ("c", &["ctrl"], None),
            ("F4", &["ctrl"], None),
            ("f", &["alt"], None),
            ("F4", &[], None),
            ("s", &["ctrl", "shift"], None),
        ] {
            let held: Vec<_> = held.iter().map(|key| key.to_string()).collect();
            assert_eq!(wm_chord_kind(key, &held), expected, "{held:?}+{key}");
        }
    }
}
