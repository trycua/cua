// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Where background `type_text` that names no field posts its characters in a
//! window that holds no keyboard focus.
//!
//! Characters posted to a top-level frame are silently dropped unless the
//! frame itself handles text input. If the window does not host web content
//! and contains exactly one visible, enabled, writable native text control,
//! the text goes directly to that control. Otherwise the call is refused
//! instead of reporting dropped characters as sent.

use cua_driver_core::os_backend::{Refusal, RefusalCode};

/// Why nothing in the window takes the characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UntargetedTextRefusal {
    NoTextControl,
    MultipleControls(usize),
    FocusedElsewhereOnThread,
    ChromiumHostUnfocused,
}

impl From<UntargetedTextRefusal> for Refusal {
    fn from(why: UntargetedTextRefusal) -> Self {
        let (reason, detail) = match why {
            UntargetedTextRefusal::NoTextControl => (
                "unfocused_no_text_control",
                "the window has no keyboard focus and no writable text control".to_owned(),
            ),
            UntargetedTextRefusal::MultipleControls(count) => (
                "unfocused_multiple_text_controls",
                format!("the window has no keyboard focus and {count} writable text controls"),
            ),
            UntargetedTextRefusal::FocusedElsewhereOnThread => (
                "focus_on_other_window",
                "another window of the app has the keyboard focus".to_owned(),
            ),
            UntargetedTextRefusal::ChromiumHostUnfocused => (
                "unfocused_chromium_host",
                "the window hosts web content and has no keyboard focus".to_owned(),
            ),
        };
        Self::new(RefusalCode::BackgroundUnavailable, detail).reason(reason)
    }
}

/// Observation of a target window's UI-thread focus state and usable native
/// text controls for untargeted background `type_text`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UnfocusedTextProbe {
    /// Focus could not be queried reliably (an invalid window, a destroyed
    /// child or a failed query). Keep the existing route so the normal path
    /// handles or errors on it.
    Unknown,
    /// The target frame itself or one of its descendant windows holds keyboard
    /// focus on its UI thread.
    FocusedInWindow,
    /// Neither the target frame nor any descendant holds focus, while another
    /// window on one of the frame's UI threads (a sibling window, owned
    /// dialog, or popup menu) currently holds keyboard focus.
    FocusedElsewhereOnThread,
    /// No UI thread of the frame or its descendants holds focus, and the frame
    /// itself is a visible, enabled, writable text control belonging to the
    /// target process.
    FrameIsTextControl,
    /// No UI thread holds focus, and exactly one descendant is a usable text
    /// control belonging to the target process.
    SoleControl(u64),
    /// No UI thread holds focus, and two or more descendants are usable text
    /// controls belonging to the target process.
    MultipleControls(usize),
    /// No UI thread holds focus, the frame is not a usable text control, and
    /// zero descendants are usable text controls belonging to the target
    /// process.
    NoControl,
}

/// Chosen dispatch path for background `type_text`'s posted characters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum UntargetedTextRoute {
    /// Keep the existing frame route and focused-element read-back.
    UseFrame,
    /// Post directly to this unfocused text control (the sole usable
    /// descendant, or the frame itself when it is a usable text control) and
    /// skip pid-scoped focused-element read-back so another window's focus is
    /// never read as this control's value.
    DirectUnfocusedControl(u64),
    /// Refuse with `background_unavailable` before posting any message.
    Refuse(UntargetedTextRefusal),
}

/// Decide where background `type_text` posts its characters.
///
/// Calls that already name an element (`element_token`) or point (`x,y`) keep
/// the existing route without probing. Windows hosting Chromium/WebView
/// content are never routed to a lone native edit beside the page (such as an
/// address bar), and are refused when nothing in the window holds focus so
/// text is not silently dropped on the outer host frame.
pub(crate) fn decide_untargeted_text_route(
    targeted: bool,
    frame: u64,
    hosts_chromium: impl FnOnce() -> bool,
    probe: impl FnOnce() -> UnfocusedTextProbe,
) -> UntargetedTextRoute {
    if targeted {
        return UntargetedTextRoute::UseFrame;
    }
    match probe() {
        UnfocusedTextProbe::Unknown | UnfocusedTextProbe::FocusedInWindow => {
            UntargetedTextRoute::UseFrame
        }
        UnfocusedTextProbe::FocusedElsewhereOnThread => {
            UntargetedTextRoute::Refuse(UntargetedTextRefusal::FocusedElsewhereOnThread)
        }
        UnfocusedTextProbe::FrameIsTextControl => {
            UntargetedTextRoute::DirectUnfocusedControl(frame)
        }
        other => {
            if hosts_chromium() {
                return UntargetedTextRoute::Refuse(UntargetedTextRefusal::ChromiumHostUnfocused);
            }
            match other {
                UnfocusedTextProbe::SoleControl(control) => {
                    UntargetedTextRoute::DirectUnfocusedControl(control)
                }
                UnfocusedTextProbe::MultipleControls(count) => {
                    UntargetedTextRoute::Refuse(UntargetedTextRefusal::MultipleControls(count))
                }
                UnfocusedTextProbe::NoControl => {
                    UntargetedTextRoute::Refuse(UntargetedTextRefusal::NoTextControl)
                }
                UnfocusedTextProbe::Unknown
                | UnfocusedTextProbe::FocusedInWindow
                | UnfocusedTextProbe::FocusedElsewhereOnThread
                | UnfocusedTextProbe::FrameIsTextControl => unreachable!(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FRAME: u64 = 0x100;
    const EDIT: u64 = 0x200;

    #[test]
    fn targeted_calls_keep_existing_route_without_probing() {
        let route = decide_untargeted_text_route(
            true,
            FRAME,
            || panic!("targeted call must not check chromium host"),
            || panic!("targeted call must not probe focus"),
        );
        assert_eq!(route, UntargetedTextRoute::UseFrame);
    }

    #[test]
    fn focused_or_unreadable_windows_keep_existing_route() {
        for probe in [
            UnfocusedTextProbe::FocusedInWindow,
            UnfocusedTextProbe::Unknown,
        ] {
            let route = decide_untargeted_text_route(
                false,
                FRAME,
                || panic!("must not inspect chromium host when probe is {probe:?}"),
                || probe,
            );
            assert_eq!(route, UntargetedTextRoute::UseFrame, "{probe:?}");
        }
    }

    #[test]
    fn unfocused_sole_editor_and_frame_editor_route_directly() {
        assert_eq!(
            decide_untargeted_text_route(
                false,
                FRAME,
                || false,
                || UnfocusedTextProbe::SoleControl(EDIT),
            ),
            UntargetedTextRoute::DirectUnfocusedControl(EDIT)
        );
        assert_eq!(
            decide_untargeted_text_route(
                false,
                FRAME,
                || panic!("a usable text-control frame does not check chromium"),
                || UnfocusedTextProbe::FrameIsTextControl,
            ),
            UntargetedTextRoute::DirectUnfocusedControl(FRAME)
        );
    }

    #[test]
    fn unfocused_window_without_sole_editor_refuses_with_specific_reason() {
        assert_eq!(
            decide_untargeted_text_route(false, FRAME, || false, || UnfocusedTextProbe::NoControl,),
            UntargetedTextRoute::Refuse(UntargetedTextRefusal::NoTextControl)
        );
        assert_eq!(
            decide_untargeted_text_route(
                false,
                FRAME,
                || false,
                || UnfocusedTextProbe::MultipleControls(2),
            ),
            UntargetedTextRoute::Refuse(UntargetedTextRefusal::MultipleControls(2))
        );
        assert_eq!(
            decide_untargeted_text_route(
                false,
                FRAME,
                || panic!("focus elsewhere refuses without checking chromium"),
                || UnfocusedTextProbe::FocusedElsewhereOnThread,
            ),
            UntargetedTextRoute::Refuse(UntargetedTextRefusal::FocusedElsewhereOnThread)
        );
    }

    #[test]
    fn unfocused_chromium_host_refuses_instead_of_picking_native_edit_or_dropping() {
        for probe in [
            UnfocusedTextProbe::SoleControl(EDIT),
            UnfocusedTextProbe::MultipleControls(2),
            UnfocusedTextProbe::NoControl,
        ] {
            assert_eq!(
                decide_untargeted_text_route(false, FRAME, || true, || probe),
                UntargetedTextRoute::Refuse(UntargetedTextRefusal::ChromiumHostUnfocused),
                "{probe:?}"
            );
        }
    }
}
