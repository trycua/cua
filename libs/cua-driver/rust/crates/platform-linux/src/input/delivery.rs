// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Why input can't be sent to a window that does not have the focus.
//!
//! X11 has routes that need no focus: AT-SPI, XSendEvent, and the agent's own
//! XInput2 master devices. Wayland has none to an arbitrary window: libei and
//! the virtual devices send to the compositor's input focus. Only a nested
//! cua-compositor and the Hyprland plugin address one window there.

use crate::wayland::agent_seat;
/// The shared per-call delivery mode; see [`cua_driver_core::delivery`].
pub use cua_driver_core::delivery::DeliveryMode;
use cua_driver_core::os_backend::{NoBackground, Refusal, Setup};

/// Why a background delivery can't be performed.
#[derive(Copy, Clone, Debug)]
pub enum BackgroundUnavailable {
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
                "the requested target has no focus-free input backend"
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

    /// The refusal of a background call that no route can carry.
    pub(crate) fn refusal(self) -> Refusal {
        self.refusal_with(Vec::new())
    }

    /// [`Self::refusal`] with what the host can set up to get a route.
    pub(crate) fn refusal_with(self, setup: Vec<Setup>) -> Refusal {
        let foreground = !self.retry_needs_agent_seat() || agent_seat::foreground_input_available();
        no_actuator(self.detail(), foreground, setup).into()
    }
}

/// Offers the foreground only when it can carry the retry.
pub(crate) fn no_actuator(
    detail: impl Into<String>,
    foreground_available: bool,
    setup: Vec<Setup>,
) -> NoBackground {
    NoBackground::NoActuator {
        detail: detail.into(),
        no_foreground: (!foreground_available).then(|| agent_seat::UNAVAILABLE_DETAIL.to_owned()),
        setup,
    }
}

#[test]
fn a_refusal_offers_no_foreground_retry_that_cannot_run() {
    use BackgroundUnavailable::*;
    for reason in [
        ChromiumInput,
        SyntheticPointerDropped,
        FocusedInputOnly,
        WebKitSyntheticInput,
        QtInactiveWindowShortcut,
        QtLineEditSetsText,
    ] {
        assert!(reason.retry_needs_agent_seat(), "{reason:?}");
        let said = |foreground| {
            let refusal = Refusal::from(no_actuator(reason.detail(), foreground, Vec::new()));
            assert_eq!(refusal.code().as_deref(), Some("background_unavailable"));
            refusal.to_string()
        };
        assert!(!said(false).contains("delivery_mode"), "{reason:?}");
        let offered = said(true);
        assert!(offered.contains("delivery_mode:\"foreground\""));
        assert!(!offered.contains("XTest") && offered.contains("element_token"));
    }
    // `invoke_menu` retries through AT-SPI, which needs no input plugin.
    assert!(!MenuOpenGrabsKeyboard.retry_needs_agent_seat());
}
