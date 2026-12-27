// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Shared delivery-mode logic for cua-driver Linux input tools.
//!
//! Mirrors macOS `tools::DeliveryMode` and Windows `input::delivery`: each
//! input tool accepts an optional `delivery_mode` field with exactly two modes
//! — the agent-selected rung of the best-effort-background ladder, passed per
//! call (never a stored setting):
//!
//! - `background` (DEFAULT) — inject without activating/raising the target.
//!   - **X11**: XTEST / XSendEvent / XInput2 MPX master-pointer no-focus-steal
//!     path (see `input::mod`). Lands on a backgrounded window without stealing
//!     focus — the direct analogue of macOS CGEvent / Windows PostMessage.
//!   - **Wayland**: libei via xdg-desktop-portal (`wayland::libei`). Wayland's
//!     security model has NO arbitrary per-window background targeting — libei
//!     injects to the compositor's input focus, so "background" cannot aim at a
//!     specific non-focused window the way X11/macOS/Windows can (this is a
//!     platform constraint, reported honestly, like macOS pixel input being
//!     driver-unverifiable). When no libei backend is available
//!     (`PORTAL_INPUT_ENABLED == false`) the tool returns a structured
//!     `background_unavailable` error so the caller can escalate to foreground.
//!
//! - `foreground` — activate the target first, inject, then restore the prior
//!   active window.
//!   - **X11**: EWMH `_NET_ACTIVE_WINDOW` client message (the `wmctrl -a`
//!     equivalent) raise + activate.
//!   - **Wayland**: compositor-specific activate where supported; else the
//!     libei-to-focus path with an honest note.
//!   The agent's explicit last resort; a brief focus swap unless the target was
//!   already active. Matches the macOS / Windows `foreground` rung.

use crate::wayland::agent_seat;
/// The shared per-call delivery mode; see [`cua_driver_core::delivery`].
pub use cua_driver_core::delivery::DeliveryMode;
use cua_driver_core::os_backend::Refusal;

/// Reason a `background` delivery cannot be performed on Wayland.
#[derive(Copy, Clone, Debug)]
pub enum BackgroundUnavailable {
    /// No libei backend (built without `portal-input`, or the portal session
    /// was denied / unavailable). Input has no actuator at all.
    NoLibeiBackend,
    /// The menu's items only exist once the menu is open, and opening a
    /// toolkit menu grabs the user's keyboard and pointer for as long as it
    /// stays open: the user's keystrokes would land in the menu instead of in
    /// their own window (trycua/cua#7371).
    MenuOpenGrabsKeyboard,
    /// X11/Chromium does not accept synthetic pointer or keyboard input
    /// addressed to an unfocused window without briefly moving focus, which
    /// background delivery forbids.
    ChromiumInput,
    /// An XInput2 toolkit (GTK, Qt, LibreOffice VCL) discards synthetic
    /// XSendEvent pointer input, and this X server has no real
    /// target-addressed pointer backend (Xvfb / Xtigervnc cannot hot-add the
    /// agent's uinput pointer), so a wheel or button event would be lost
    /// (trycua/cua#7369).
    SyntheticPointerDropped,
    /// The remaining backend can only inject into the globally focused widget.
    FocusedInputOnly,
    /// WebKitGTK rejects synthetic XSendEvent input and no real target-addressed
    /// pointer backend is available in this session.
    WebKitSyntheticInput,
    /// Qt runs a shortcut in an inactive window only for the agent's own XI2
    /// master keyboard, which this host cannot add; a synthetic chord arrives
    /// and fires nothing (trycua/cua#7370).
    QtInactiveWindowShortcut,
    /// Qt applies an accessibility write to a single-line field as `setText`,
    /// which skips its validator and input mask, and background keys reach
    /// only the field that holds the window's focus (trycua/cua#7327).
    QtLineEditSetsText,
}

impl BackgroundUnavailable {
    /// Whether the foreground retry goes through the compositor's input
    /// plugin. `invoke_menu` drives AT-SPI instead.
    fn retry_needs_agent_seat(self) -> bool {
        !matches!(self, Self::MenuOpenGrabsKeyboard)
    }

    fn detail(self) -> &'static str {
        match self {
            Self::NoLibeiBackend => {
                "no libei input backend on this Wayland compositor (built without \
                 portal-input, or the xdg-desktop-portal RemoteDesktop session was \
                 unavailable/denied): synthetic input has no actuator"
            }
            Self::MenuOpenGrabsKeyboard => {
                "this menu only publishes its items once it is open, and an open menu takes the \
                 keyboard and pointer from the user until it closes, so their typing would be lost"
            }
            Self::ChromiumInput => {
                "Chromium/Electron drops synthetic pointer and keyboard events sent to \
                 a window that does not have the input focus. In the background only \
                 accessibility actions reach it: a left click on a button, link or \
                 other control, by element_token or at its pixel"
            }
            Self::SyntheticPointerDropped => {
                "this app reads pointer and wheel input only from real input devices and discards \
                 synthetic events, and this display server cannot add the agent's own pointer \
                 device, so the event would be lost"
            }
            Self::FocusedInputOnly => {
                "the requested target has no focus-free input backend; the remaining input route can only deliver to the globally focused widget"
            }
            Self::WebKitSyntheticInput => {
                "WebKitGTK rejects synthetic XSendEvent input and this session has no real target-addressed pointer backend"
            }
            Self::QtInactiveWindowShortcut => {
                "Qt runs a keyboard shortcut sent to a window that is not active only when it \
                 comes from the agent's own keyboard device, and this display server cannot add \
                 one (it needs a writable /dev/uinput, which Xvfb and Xtigervnc never offer); \
                 the synthetic chord would arrive and trigger nothing. For a command that is in \
                 a menu, invoke_menu runs it in the background"
            }
            Self::QtLineEditSetsText => {
                "Qt applies an accessibility write to a single-line field as setText, which \
                 skips the field's validator and input mask, and background keys reach only the \
                 field that holds the window's focus; nothing was typed"
            }
        }
    }
}

/// The refusal of a `delivery_mode:"background"` call that no route can carry.
pub(crate) fn background_unavailable_error(reason: BackgroundUnavailable) -> Refusal {
    background_unavailable_error_for(
        reason,
        !reason.retry_needs_agent_seat() || agent_seat::foreground_input_available(),
    )
}

/// Offers the foreground only when it can carry the retry.
pub(crate) fn background_unavailable_error_for(
    reason: BackgroundUnavailable,
    foreground_available: bool,
) -> Refusal {
    let detail = reason.detail();
    if !foreground_available {
        let unavailable = agent_seat::UNAVAILABLE_DETAIL;
        let detail = match reason {
            BackgroundUnavailable::FocusedInputOnly => format!(
                "the requested target has no focus-free input backend, and foreground delivery \
                 is also unavailable ({unavailable})"
            ),
            _ => format!("{detail}; foreground delivery is also unavailable ({unavailable})"),
        };
        return Refusal::other(
            "background_unavailable",
            format!(
                "Background delivery is not available: {detail}. Act on the element by its \
                 element_token from get_window_state if it has one. Foreground delivery cannot \
                 run in this session until that input backend is available."
            ),
            serde_json::json!({
                "effect": "refused",
                "detail": detail,
                "suggestion": format!(
                    "Act on the element by its element_token from get_window_state if it has \
                     one; foreground delivery is also unavailable ({unavailable})."
                ),
            }),
        );
    }
    Refusal::background(
        "background_unavailable",
        format!(
            "Background delivery is not available: {detail}. Act on the element by its \
             element_token from get_window_state if it has one. Retry this action with \
             delivery_mode:\"foreground\" otherwise; Cua Driver will activate the target \
             window, confirm it holds the input focus, and deliver real input to it."
        ),
        "background input is unavailable on this surface; retry this \
         action with delivery_mode:\"foreground\".",
        serde_json::json!({ "detail": detail }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focused_input_refusal_does_not_claim_an_x11_backend() {
        let refusal =
            background_unavailable_error_for(BackgroundUnavailable::FocusedInputOnly, true);
        assert_eq!(refusal.code(), Some("background_unavailable"));
        let detail = refusal.fields()["detail"].as_str().unwrap();
        assert!(detail.contains("globally focused widget"));
        let text = refusal.to_string();
        for said in [detail, &text] {
            assert!(!said.contains("XTest") && !said.contains("X11"), "{said}");
        }
        assert!(text.contains("delivery_mode:\"foreground\""));
    }

    #[test]
    fn a_refusal_offers_no_foreground_retry_that_cannot_run() {
        let unavailable = agent_seat::UNAVAILABLE_DETAIL;
        for reason in [
            BackgroundUnavailable::NoLibeiBackend,
            BackgroundUnavailable::ChromiumInput,
            BackgroundUnavailable::SyntheticPointerDropped,
            BackgroundUnavailable::FocusedInputOnly,
            BackgroundUnavailable::WebKitSyntheticInput,
            BackgroundUnavailable::QtInactiveWindowShortcut,
            BackgroundUnavailable::QtLineEditSetsText,
        ] {
            assert!(reason.retry_needs_agent_seat(), "{reason:?}");
            let refusal = background_unavailable_error_for(reason, false);
            assert_eq!(refusal.code(), Some("background_unavailable"));
            let fields = refusal.fields();
            assert_eq!(fields["effect"], "refused", "{reason:?}");
            assert!(fields.get("escalation").is_none(), "{reason:?}: {fields}");
            let detail = fields["detail"].as_str().unwrap();
            let focused = matches!(reason, BackgroundUnavailable::FocusedInputOnly);
            assert_eq!(detail.contains(reason.detail()), !focused, "{detail}");
            let text = refusal.to_string();
            assert!(text.contains("element_token"), "{text}");
            for said in [detail, fields["suggestion"].as_str().unwrap(), &text] {
                assert!(said.contains(unavailable), "{reason:?}: {said}");
                for retry in ["delivery_mode", "Retry", "remaining input route"] {
                    assert!(!said.contains(retry), "{reason:?}: {said}");
                }
            }
        }
        assert!(!BackgroundUnavailable::MenuOpenGrabsKeyboard.retry_needs_agent_seat());
    }
}
