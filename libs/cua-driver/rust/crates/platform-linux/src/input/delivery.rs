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

/// The shared per-call delivery mode; see [`cua_driver_core::delivery`].
pub use cua_driver_core::delivery::DeliveryMode;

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
    fn code(self) -> &'static str {
        "background_unavailable"
    }

    /// Whether a foreground retry for `self` depends on the compositor's
    /// agent-seat input plugin (when the compositor serves the session).
    /// `MenuOpenGrabsKeyboard` comes from `invoke_menu`, which drives AT-SPI
    /// directly instead of the input plugin.
    fn uses_agent_seat_foreground(self) -> bool {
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

/// Build the structured `background_unavailable` error returned when a
/// `delivery_mode:"background"` injection has no usable backend. Mirrors the
/// Windows silent-drop error so callers branch on `code` identically.
///
/// Omits the foreground retry recommendation and `escalation` when the
/// session's foreground input route is itself unavailable (for example,
/// Hyprland without its input plugin).
pub fn background_unavailable_error(
    reason: BackgroundUnavailable,
) -> cua_driver_core::protocol::ToolResult {
    let foreground_available = !reason.uses_agent_seat_foreground()
        || crate::wayland::agent_seat::foreground_input_available();
    background_unavailable_error_for(reason, foreground_available)
}

/// Pure builder behind [`background_unavailable_error`]. When
/// `foreground_available` is `false`, the refusal omits the `foreground`
/// escalation and retry text so callers do not attempt an unavailable
/// foreground route.
pub(crate) fn background_unavailable_error_for(
    reason: BackgroundUnavailable,
    foreground_available: bool,
) -> cua_driver_core::protocol::ToolResult {
    if foreground_available {
        let detail = reason.detail();
        return cua_driver_core::delivery::background_unavailable_result(
            format!(
                "Background delivery is not available: {detail}. Act on the element by its \
                 element_token from get_window_state if it has one. Retry this action with \
                 delivery_mode:\"foreground\" otherwise; Cua Driver will activate the target \
                 window, confirm it holds the input focus, and deliver real input to it."
            ),
            reason.code(),
            "background input is unavailable on this surface; retry this \
             action with delivery_mode:\"foreground\".",
            serde_json::json!({ "detail": detail }),
        );
    }
    let unavailable = crate::wayland::agent_seat::UNAVAILABLE_DETAIL;
    let detail = match reason {
        BackgroundUnavailable::FocusedInputOnly => format!(
            "the requested target has no focus-free input backend, and foreground delivery \
             is also unavailable ({unavailable})"
        ),
        _ => format!(
            "{}; foreground delivery is also unavailable ({unavailable})",
            reason.detail()
        ),
    };
    let suggestion = format!(
        "Act on the element by its element_token from get_window_state if it has one; \
         foreground delivery is also unavailable ({unavailable})."
    );
    cua_driver_core::delivery::background_unavailable_result_without_escalation(
        format!(
            "Background delivery is not available: {detail}. Act on the element by its \
             element_token from get_window_state if it has one. Foreground delivery cannot \
             run in this session until that input backend is available."
        ),
        reason.code(),
        serde_json::json!({ "detail": detail }),
        &suggestion,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn result_text(result: &cua_driver_core::protocol::ToolResult) -> String {
        result
            .content
            .iter()
            .filter_map(|content| match content {
                cua_driver_core::protocol::Content::Text { text, .. } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn focused_input_refusal_does_not_claim_an_x11_backend() {
        let result =
            background_unavailable_error_for(BackgroundUnavailable::FocusedInputOnly, true);
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(result.is_error, Some(true));
        assert_eq!(structured["escalation"]["recommended"], "foreground");
        assert_eq!(
            structured["suggestion"],
            cua_driver_core::delivery::FOREGROUND_RETRY_SUGGESTION
        );
        let detail = structured["detail"].as_str().unwrap();
        assert!(detail.contains("globally focused widget"));
        assert!(!detail.contains("XTest"));
        assert!(!detail.contains("X11"));
        let text = result_text(&result);
        assert!(!text.contains("XTest"));
        assert!(!text.contains("X11"));
        assert!(text.contains("delivery_mode:\"foreground\""));
    }

    #[test]
    fn focused_input_refusal_omits_foreground_escalation_when_foreground_is_unavailable() {
        let unavailable = crate::wayland::agent_seat::UNAVAILABLE_DETAIL;
        let result =
            background_unavailable_error_for(BackgroundUnavailable::FocusedInputOnly, false);
        assert_eq!(result.is_error, Some(true));
        let structured = result.structured_content.as_ref().unwrap();
        assert_eq!(structured["code"], "background_unavailable");
        assert_eq!(structured["effect"], "refused");
        assert!(structured.get("escalation").is_none(), "{structured}");

        let detail = structured["detail"].as_str().unwrap();
        assert!(detail.contains(unavailable), "{detail}");
        assert!(!detail.contains("remaining input route"), "{detail}");
        assert!(!detail.contains("XTest"), "{detail}");
        assert!(!detail.contains("X11"), "{detail}");

        let suggestion = structured["suggestion"].as_str().unwrap();
        assert!(suggestion.contains(unavailable), "{suggestion}");
        assert!(!suggestion.contains("delivery_mode"), "{suggestion}");
        assert!(!suggestion.contains("Retry"), "{suggestion}");

        let text = result_text(&result);
        assert!(text.contains(unavailable), "{text}");
        assert!(text.contains("element_token"), "{text}");
        assert!(!text.contains("delivery_mode"), "{text}");
        assert!(!text.contains("Retry"), "{text}");
        assert!(!text.contains("XTest"), "{text}");
        assert!(!text.contains("X11"), "{text}");
    }

    #[test]
    fn toolkit_refusals_omit_foreground_escalation_when_foreground_is_unavailable() {
        let unavailable = crate::wayland::agent_seat::UNAVAILABLE_DETAIL;
        for reason in [
            BackgroundUnavailable::NoLibeiBackend,
            BackgroundUnavailable::ChromiumInput,
            BackgroundUnavailable::SyntheticPointerDropped,
            BackgroundUnavailable::WebKitSyntheticInput,
            BackgroundUnavailable::QtInactiveWindowShortcut,
            BackgroundUnavailable::QtLineEditSetsText,
        ] {
            let result = background_unavailable_error_for(reason, false);
            assert_eq!(result.is_error, Some(true), "{reason:?}");
            let structured = result.structured_content.as_ref().unwrap();
            assert_eq!(structured["code"], "background_unavailable", "{reason:?}");
            assert_eq!(structured["effect"], "refused", "{reason:?}");
            assert!(
                structured.get("escalation").is_none(),
                "{reason:?}: {structured}"
            );
            let detail = structured["detail"].as_str().unwrap();
            assert!(detail.contains(reason.detail()), "{reason:?}: {detail}");
            assert!(detail.contains(unavailable), "{reason:?}: {detail}");
            let suggestion = structured["suggestion"].as_str().unwrap();
            assert!(
                !suggestion.contains("delivery_mode"),
                "{reason:?}: {suggestion}"
            );
            assert!(!suggestion.contains("Retry"), "{reason:?}: {suggestion}");
            let text = result_text(&result);
            assert!(!text.contains("delivery_mode"), "{reason:?}: {text}");
            assert!(!text.contains("Retry"), "{reason:?}: {text}");
        }
    }

    #[test]
    fn only_non_menu_refusals_depend_on_agent_seat_foreground() {
        assert!(!BackgroundUnavailable::MenuOpenGrabsKeyboard.uses_agent_seat_foreground());
        for reason in [
            BackgroundUnavailable::NoLibeiBackend,
            BackgroundUnavailable::ChromiumInput,
            BackgroundUnavailable::SyntheticPointerDropped,
            BackgroundUnavailable::FocusedInputOnly,
            BackgroundUnavailable::WebKitSyntheticInput,
            BackgroundUnavailable::QtInactiveWindowShortcut,
            BackgroundUnavailable::QtLineEditSetsText,
        ] {
            assert!(reason.uses_agent_seat_foreground(), "{reason:?}");
        }
    }

    #[test]
    fn delivery_mode_schema_advertises_two_modes() {
        let s = cua_driver_core::os_backend::Operation::Click
            .definition(cua_driver_contract::Platform::Linux)
            .input_schema["properties"]["delivery_mode"]
            .clone();
        let en: Vec<&str> = s["enum"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|v| v.as_str())
            .collect();
        assert_eq!(en, vec!["background", "foreground"]);
        assert_eq!(s["default"], "background");
        let description = s["description"]
            .as_str()
            .expect("delivery_mode description");
        assert!(!description.contains("bring_to_front"));
    }
}
