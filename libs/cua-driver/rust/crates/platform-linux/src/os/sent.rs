// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The X11 routes that reach a window behind the user's, and what each of them
//! showed of its effect.

use super::{
    element::{grab_focus, window_local_to_screen},
    reach::qt_shortcut_is_lost,
};
use crate::{
    atspi::{AtPointHit, TokenElement},
    input::{
        self,
        delivery::DeliveryMode,
        focus_guard::guarded,
        focus_report::{with_focus_guard, FocusGuardReport},
        KeyboardDeliveryReport, PointerEffect, Request, TypePacing,
    },
    toolkit::{is_gtk_process, synthetic_pointer_is_dropped},
};
use anyhow::Error;
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, EvidenceKind},
    desktop_state::Window,
    os_backend::{notes, DeliveryOutcome, Refusal},
};

pub(crate) fn behind(transport: ActionTransport) -> DeliveryOutcome {
    DeliveryOutcome::sent(transport, ActualDelivery::Background)
}

pub(crate) fn in_front(transport: ActionTransport) -> DeliveryOutcome {
    DeliveryOutcome::sent(transport, ActualDelivery::Foreground)
}

/// Pointer input to the whole desktop.
pub(crate) fn on_desktop() -> DeliveryOutcome {
    DeliveryOutcome::untargeted(if crate::wayland::is_wayland() {
        ActionTransport::LinuxWaylandVirtualPointer
    } else {
        ActionTransport::LinuxXTest
    })
}

/// Keys to whatever has the focus.
pub(crate) fn on_focused() -> DeliveryOutcome {
    DeliveryOutcome::untargeted(if crate::wayland::is_wayland() {
        ActionTransport::LinuxLibei
    } else {
        ActionTransport::LinuxXTest
    })
}

/// Written to the pty master of a terminal.
pub(crate) fn terminal(delivery: DeliveryMode) -> DeliveryOutcome {
    DeliveryOutcome::sent(ActionTransport::LinuxPty, delivery).note(notes::TERMINAL)
}

pub(crate) fn held(modifiers: &[String]) -> Vec<&str> {
    modifiers.iter().map(String::as_str).collect()
}

/// What goes out on a keyboard.
#[derive(Clone, Copy)]
pub(crate) enum Keystrokes<'a> {
    Chord(&'a str, &'a [&'a str]),
    Text(&'a str, TypePacing),
}

impl Keystrokes<'_> {
    /// To whatever has the focus.
    pub(crate) fn by_xtest(self, req: Request<'_>) -> anyhow::Result<()> {
        match self {
            Self::Chord(key, modifiers) => input::send_key_xtest(req, key, modifiers),
            Self::Text(text, pacing) => input::send_type_text_xtest_paced(req, text, pacing),
        }
    }

    /// From the session's own XI2 master keyboard to a window without the
    /// user's focus. A popup of the target (a Qt combo list / completer, a GTK
    /// or VCL menu) may hold a keyboard grab: the X server then drops core key
    /// events from any other master keyboard, so the keys would be silently
    /// lost; the core keyboard (XTest) reaches the grab holder, which is the
    /// target itself, without any focus change.
    pub(crate) fn to_window_behind(
        self,
        req: Request<'_>,
        cursor_id: &str,
        Window { pid, id: xid }: Window,
    ) -> anyhow::Result<KeyboardDeliveryReport> {
        if let Some(popup) = input::popup_of_pid(pid) {
            let window = popup.window;
            let delivered = match self {
                Self::Chord(key, held) => input::send_popup_keyboard_key(req, window, key, held),
                Self::Text(text, pacing) => {
                    input::send_popup_keyboard_text_paced(req, window, text, pacing)
                }
            };
            match delivered {
                Err(error) if error.is::<input::PopupOwnerGone>() => {}
                delivered => return delivered,
            }
            return input::send_keys_under_popup_grab(pid, popup, || self.by_xtest(req));
        }
        match self {
            Self::Chord(key, held) => {
                input::send_virtual_keyboard_key(req, cursor_id, xid, key, held)
            }
            Self::Text(text, pacing) => {
                input::send_virtual_keyboard_text_paced(req, cursor_id, xid, text, pacing)
            }
        }
    }
}

/// What the agent's own keyboard showed. A dialog the last key closed, or a
/// window it opened, is the effect: the lost virtual focus is no failure then.
pub(crate) fn keyboard_outcome(
    report: &KeyboardDeliveryReport,
    guard: Option<&FocusGuardReport>,
) -> DeliveryOutcome {
    let changed =
        guard.is_some_and(|guard| guard.closed_window.is_some() || guard.same_app_window.is_some());
    let effect = if changed && report.delivery_confirmed {
        ActionEffect::Confirmed
    } else if report.virtual_focus_held && report.delivery_confirmed {
        ActionEffect::Unverifiable
    } else {
        ActionEffect::SuspectedNoop
    };
    with_focus_guard(behind(report.transport()).effect(effect), guard)
}

/// What the agent's own keyboard made of a text of `chars` characters. A
/// window that opened or closed says nothing of the text itself, and text with
/// skipped characters is not the text the caller asked for.
pub(crate) fn typed(
    report: &KeyboardDeliveryReport,
    guard: Option<&FocusGuardReport>,
    chars: usize,
) -> Result<DeliveryOutcome, Refusal> {
    let landed = report.virtual_focus_held && report.delivery_confirmed;
    let sent = keyboard_outcome(report, guard).effect(if landed {
        ActionEffect::Unverifiable
    } else {
        ActionEffect::SuspectedNoop
    });
    if report.skipped_characters.is_empty() {
        return Ok(sent);
    }
    let skipped: String = report.skipped_characters.iter().collect();
    let left = report.skipped_characters.len();
    let detail = format!("{left} of {chars} characters can't be typed here: {skipped:?}");
    Err(sent.lost(detail).reason("type_text_incomplete"))
}

#[cfg(test)]
#[test]
fn text_with_skipped_characters_is_an_error() {
    let typed_with = |skipped_characters: Vec<char>| {
        let report = KeyboardDeliveryReport {
            virtual_focus_held: true,
            delivery_confirmed: true,
            skipped_characters,
            grab_popup: None,
        };
        typed(&report, None, 2)
    };
    assert!(typed_with(Vec::new()).is_ok());
    let refusal = typed_with(vec!['約']).unwrap_err();
    let fault = refusal.fault().unwrap();
    assert_eq!(fault.reason, Some("type_text_incomplete"));
    assert!(fault.detail.contains('約') && fault.sent.is_some());
}

/// Deliver a background key/chord: prefer the focus-free real-input route
/// (MPX virtual master keyboard) when the host supports it, otherwise the
/// legacy synthetic XSendEvent. A uinput permission failure is surfaced as is;
/// any other MPX failure falls back to XSendEvent for the toolkits that still
/// accept it, and is reported as an error for the ones known to drop it.
pub(crate) fn background_key(
    req: Request<'_>,
    cursor_id: &str,
    window: Window,
    point: Option<(i32, i32)>,
    key: &str,
    modifiers: &[String],
    element: Option<&TokenElement>,
) -> anyhow::Result<DeliveryOutcome> {
    let Window { pid, id: xid } = window;
    let held = held(modifiers);
    let focus = || element.map_or(Ok(()), |element| grab_focus(req, element));
    if input::real_keyboard_input_available() {
        // The element GrabFocus and the delivery run under one focus guard:
        // GTK can raise/activate the toplevel for either, and the guard
        // restores the user's focus and reports it (see `focus_guard`).
        let mut focused = false;
        let delivered = guarded(req, Some(pid), || {
            focus()?;
            focused = true;
            Keystrokes::Chord(key, &held).to_window_behind(req, cursor_id, window)
        });
        let error = match delivered {
            Ok((report, guard)) => return Ok(keyboard_outcome(&report, guard.as_ref())),
            Err(error) => error,
        };
        if input::is_uinput_unavailable(&error) || error.is::<input::PopupKeyboardGrab>() {
            return Err(error);
        }
        let dropped = is_gtk_process(pid)
            || synthetic_pointer_is_dropped(pid)
            || qt_shortcut_is_lost(pid, xid, modifiers);
        if !focused || dropped {
            return Err(error.context("the agent's own keyboard failed"));
        }
        tracing::warn!("MPX keyboard fell back to XSendEvent: {error}");
    }
    focus()?;
    match point {
        Some((x, y)) => input::send_key_at(req, xid, x, y, key, &held),
        None => input::send_key(req, xid, key, &held),
    }
    .map(|()| behind(ActionTransport::LinuxXSendEvent))
}

/// What the accessible under a background pixel click did, by its own action
/// or by the selection of its container.
pub(crate) fn hit_outcome(hit: &AtPointHit) -> DeliveryOutcome {
    let sent = behind(ActionTransport::LinuxAtSpiAction);
    // The read-back of the container's selection state is real accessibility
    // evidence; a fired action is only a native call whose effect the caller
    // still confirms.
    if hit.selection_verified {
        sent.verified(EvidenceKind::AccessibilityReadback, hit.describe())
    } else {
        sent.evidence(EvidenceKind::NativeApiResult, hit.describe())
    }
}

/// What the agent's own pointer did, with the evidence of its cheap
/// post-checks.
pub(crate) fn pointer_outcome(effect: &PointerEffect) -> DeliveryOutcome {
    use EvidenceKind::{ScreenshotComparison, WindowChange};
    let mut outcome = behind(ActionTransport::LinuxX11MpxUinput);
    let at = (effect.x, effect.y);
    // A popup (menu, popover, combo list) appearing is a window change the
    // public contract accepts for `effect: confirmed`; a screen-region change
    // is recorded but, per the contract, cannot promote the effect on its own.
    if !effect.popups.is_empty() {
        let popups: Vec<_> = effect.popups.iter().map(|popup| popup.describe()).collect();
        let shown = popups.join(", ");
        outcome = outcome
            .evidence(
                WindowChange,
                format!("{shown} appeared after the press at {at:?}"),
            )
            .note(format!(
                "It opened {shown}; read it with get_window_state on that window."
            ));
    }
    let landed_pct = PointerEffect::LANDED_THRESHOLD_PCT;
    if let Some(pct) = effect.region_diff_pct.filter(|pct| *pct >= landed_pct) {
        let changed = format!("{pct:.2}% of the screen region around {at:?} changed");
        outcome = outcome.evidence(ScreenshotComparison, changed);
    }
    let foreign = effect.foreign_window.as_ref().filter(|f| f.changed());
    if let Some(foreign) = foreign {
        outcome = outcome.evidence(WindowChange, foreign.describe());
    }
    if let Some(cover) = &effect.retargeted_to {
        let (window, title) = (cover.window, &cover.title);
        let went = format!("the press went to the app's own window {window} \"{title}\" there");
        outcome = outcome.evidence(WindowChange, went);
    }
    if effect.landed() || foreign.is_some() {
        outcome = outcome.effect(ActionEffect::Confirmed);
    }
    outcome
}

/// The focus-free real-pointer route existed but the press did not go
/// through, on a toolkit that would silently drop the synthetic fallback.
#[derive(Debug, thiserror::Error)]
#[error("the agent's own pointer failed ({0})")]
pub(crate) struct BackgroundPointerFailed(pub(crate) String);

/// X11 no-focus-steal pixel click. On a real Xorg host the MPX uinput pointer
/// lands a *true* button event on XInput2 toolkits (GTK3/4, VCL, Qt,
/// Chromium) that silently drop synthetic `XSendEvent` pointers — so right /
/// middle / double clicks actually register. It refuses (typed
/// [`crate::input::TargetOccluded`]) when another toplevel covers the point.
/// On Xvfb / Xtigervnc / unsupported servers (`real_pointer_input_available()`
/// returns false) it falls back to the legacy `XSendEvent` path so headless
/// tests and core-only toolkits keep working; when the MPX attempt itself
/// fails, the fallback is only taken for toolkits that accept synthetic
/// events, otherwise a typed [`BackgroundPointerFailed`] is returned. `lx`,`ly`
/// are window-local; screen-absolute coords for the warp are derived here.
/// Blocking — call inside spawn_blocking.
pub(crate) fn background_click(
    req: Request<'_>,
    cursor_id: &str,
    xid: u64,
    (lx, ly): (i32, i32),
    button: u8,
    count: usize,
) -> anyhow::Result<DeliveryOutcome> {
    let screen = input::real_pointer_input_available()
        .then(|| window_local_to_screen(xid, lx as f64, ly as f64).ok())
        .flatten();
    if let Some((sx, sy)) = screen {
        let click = input::VirtualPointerClick {
            target_window: xid,
            x: sx.round() as i32,
            y: sy.round() as i32,
            button,
            count,
        };
        let error: Error = match input::send_virtual_pointer_click(req, cursor_id, &click) {
            Ok(effect) => return Ok(pointer_outcome(&effect)),
            Err(error) => error,
        };
        if input::is_uinput_unavailable(&error)
            || error.is::<input::TargetOccluded>()
            || error.is::<input::PointOutsideWindow>()
        {
            return Err(error);
        }
        // The synthetic fallback is a silent no-op on GTK/VCL/Qt.
        if crate::x11::window_pid(xid).is_some_and(synthetic_pointer_is_dropped) {
            return Err(BackgroundPointerFailed(format!("{error:#}")).into());
        }
        tracing::warn!("MPX click fell back to XSendEvent: {error:#}");
    }
    input::send_click(req, xid, lx, ly, count, button)
        .map(|()| behind(ActionTransport::LinuxXSendEvent))
}
