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
use cua_driver_core::os_backend::{Refusal, RefusalCode};
use std::borrow::Cow;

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
    /// The reason a client tells it apart by, and the cause in words.
    fn why(self) -> (&'static str, &'static str) {
        match self {
            Self::MenuOpenGrabsKeyboard => (
                "menu_open_grabs_keyboard",
                "this menu lists its items only while open, and an open menu takes the keyboard \
                 and pointer from the user",
            ),
            Self::ChromiumInput => (
                "chromium_drops_synthetic_input",
                "Chromium drops synthetic input to a window without the focus; only the \
                 accessibility action of a control under a left click reaches it",
            ),
            Self::SyntheticPointerDropped => (
                "synthetic_pointer_dropped",
                "this app discards synthetic pointer events, and this X server can't add the \
                 agent's own pointer",
            ),
            Self::FocusedInputOnly => (
                "focused_input_only",
                "the target has no input route that works without the focus",
            ),
            Self::WebKitSyntheticInput => (
                "webkit_drops_synthetic_input",
                "WebKitGTK rejects synthetic pointer events, and this session can't add the \
                 agent's own pointer",
            ),
            Self::QtInactiveWindowShortcut => (
                "qt_inactive_window_shortcut",
                "Qt runs a shortcut in an inactive window only from the agent's own keyboard, \
                 which needs a writable /dev/uinput; invoke_menu runs a menu command without it",
            ),
            Self::QtLineEditSetsText => (
                "qt_line_edit_sets_text",
                "Qt applies an accessibility write as setText, which skips the field's validator \
                 and input mask",
            ),
        }
    }

    /// The refusal of a background call that no route can carry.
    pub(crate) fn refusal(self) -> Refusal {
        let (reason, detail) = self.why();
        // `invoke_menu` drives AT-SPI, which needs no input plugin.
        let by_menu = matches!(self, Self::MenuOpenGrabsKeyboard);
        let foreground = by_menu || agent_seat::foreground_input_available();
        no_background_route(reason, detail, foreground)
    }
}

/// Offers the foreground only when it can carry the retry.
pub(crate) fn no_background_route(
    reason: &'static str,
    detail: impl Into<Cow<'static, str>>,
    foreground_available: bool,
) -> Refusal {
    let refusal = if foreground_available {
        Refusal::background(detail)
    } else {
        Refusal::new(RefusalCode::BackgroundUnavailable, detail)
    };
    refusal.reason(reason)
}

#[test]
fn a_refusal_offers_no_foreground_retry_that_cannot_run() {
    let said = |foreground| {
        let (reason, detail) = BackgroundUnavailable::ChromiumInput.why();
        let refusal = no_background_route(reason, detail, foreground);
        assert_eq!(refusal.code(), "background_unavailable");
        refusal.to_string()
    };
    assert!(!said(false).contains("delivery_mode"));
    assert!(said(true).contains("delivery_mode:\"foreground\""));
}
