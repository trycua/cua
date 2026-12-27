// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a sent action showed of its effect, by the route it took.

use super::{
    element::{grab_focus, window_local_to_screen},
    reach::qt_shortcut_is_lost,
};
use crate::{
    atspi::TokenElement,
    input::{
        self, delivery::DeliveryMode, focus_guard::guarded, FocusAfter, ForegroundReport,
        KeyboardDeliveryReport, PointerEffect, PopupKeyboardGrab, Request,
    },
    toolkit::{is_gtk_process, synthetic_pointer_is_dropped},
};
use anyhow::Result;
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, EvidenceKind},
    desktop_state::Window,
    os_backend::{Caution, DeliveryOutcome, FocusGuardReport, Note},
};

/// Fold a foreground transaction's post-check into an outcome. A window of the
/// target process that appeared or closed confirms the effect wherever the
/// focus sits afterwards (the OK button of a dialog destroys the very window
/// that held the focus, and closing the last window of a process leaves the
/// focus to the window manager); a change among unattributed popups only
/// counts while the focus stayed in the process
/// (`ForegroundReport::window_change_confirms`). Otherwise, focus that left
/// the process is a suspected no-op and anything else stays unverifiable.
pub(crate) fn with_foreground_report(
    outcome: DeliveryOutcome,
    report: &ForegroundReport,
) -> DeliveryOutcome {
    let menu = report.menu_open.is_some();
    let outcome = outcome.noted(menu.then_some(Note::MenuKeepsFocus));
    let focus = report.focus_after.as_str();
    let change = report.window_change.as_deref();
    if let Some(change) = change.filter(|_| report.window_change_confirms()) {
        return outcome.verified(
            EvidenceKind::WindowChange,
            format!("focus_after={focus}; {change}"),
        );
    }
    if report.focus_after == FocusAfter::Elsewhere && !report.keyboard_grabbed {
        let now = "a window of another app".into();
        return outcome
            .effect(ActionEffect::SuspectedNoop)
            .note(Note::FocusElsewhere { now });
    }
    let sent = if report.keyboard_grabbed {
        "real input sent after a keyboard grab of unknown owner was observed, \
         so its delivery to the activated window is unproven"
    } else {
        "real input delivered to the activated window"
    };
    let change = match change {
        Some(change) if report.window_change_owned => {
            format!("{change}, not attributed to this input")
        }
        Some(change) => format!("{change}, not attributed to the target process"),
        None => "no window change observed".to_owned(),
    };
    outcome.evidence(
        EvidenceKind::NativeApiResult,
        format!("{sent} (focus_after={focus}); {change}"),
    )
}

#[cfg(test)]
mod foreground_evidence_tests {
    use super::*;

    fn check(
        focus_after: FocusAfter,
        window_change: Option<&str>,
        window_change_owned: bool,
        keyboard_grabbed: bool,
    ) -> DeliveryOutcome {
        with_foreground_report(
            DeliveryOutcome::sent(ActionTransport::LinuxXTest, ActualDelivery::Foreground),
            &ForegroundReport {
                already_active: true,
                focus_after,
                window_change: window_change.map(str::to_owned),
                window_change_owned,
                menu_open: None,
                keyboard_grabbed,
            },
        )
    }

    #[test]
    fn foreground_report_becomes_evidence() {
        use ActionEffect::{Confirmed, SuspectedNoop, Unverifiable};
        use FocusAfter::{Elsewhere, SamePid, Target, Unknown};
        let dialog = Some("appeared: window 9 \"Brightness-Contrast\"");
        let closed = Some("closed: window 3 \"Format Cells\"");
        // A popup that names no pid is listed in the target's window set (a VCL
        // menu carries none), but it may be another client's: once the focus
        // left the target process its change is no confirmation.
        let popup = Some("appeared: popup window 7 (200x300 at 1,2)");
        for (focus_after, change, owned, grabbed, effect) in [
            (SamePid, dialog, true, false, Confirmed),
            (Unknown, closed, true, false, Confirmed),
            (SamePid, popup, false, false, Confirmed),
            (Target, None, false, false, Unverifiable),
            (Unknown, popup, false, false, Unverifiable),
            (Elsewhere, popup, false, false, SuspectedNoop),
            (Elsewhere, None, false, false, SuspectedNoop),
            // Keys sent after a grab of unknown owner was observed are
            // unproven: no delivery claim, and no window change confirms them,
            // not even one of the target's own, which may change on its own.
            (Target, popup, false, true, Unverifiable),
            (Target, popup, true, true, Unverifiable),
            // Focus that left the target does not hide the grab either.
            (Elsewhere, popup, false, true, Unverifiable),
        ] {
            let case = (focus_after.as_str(), change, owned, grabbed);
            let record = check(focus_after, change, owned, grabbed).record;
            assert_eq!(record.effect, effect, "{case:?}");
            let kinds: Vec<_> = record.evidence.iter().map(|item| item.kind).collect();
            match effect {
                Confirmed => assert_eq!(kinds, [EvidenceKind::WindowChange], "{case:?}"),
                SuspectedNoop => assert!(kinds.is_empty(), "{case:?}"),
                _ => {
                    assert_eq!(kinds, [EvidenceKind::NativeApiResult], "{case:?}");
                    let detail = &record.evidence[0].detail;
                    assert_eq!(detail.contains("unproven"), grabbed, "{detail}");
                    assert_eq!(detail.contains("delivered to"), !grabbed, "{detail}");
                }
            }
        }
    }
}

/// Say what the background focus guard saw move. What it put back is no news.
pub(crate) fn with_focus_guard(
    outcome: DeliveryOutcome,
    report: Option<&FocusGuardReport>,
) -> DeliveryOutcome {
    let Some(report) = report else {
        return outcome;
    };
    let outcome = match report.evidence() {
        Some(change) => outcome.evidence(EvidenceKind::WindowChange, change),
        None => outcome,
    };
    let lost = (report.outcome() == Some("not_restored")).then(|| {
        let moved = report.changes.join(", ");
        format!("the app moved the focus ({moved}), and it could not be given back")
    });
    let held = report
        .grab_held_by
        .map(|pid| format!("an open popup of pid {pid} holds the user's keyboard until it closes"));
    let cautions = lost.or(held).map(Caution::Cleanup).map(Note::Caution);
    outcome
        .noted(report.closed_window.map(|_| Note::ClosedWindow))
        .noted(report.same_app_window.clone().map(Note::OpenedWindow))
        .noted(cautions)
}

/// How the keys of one X11 call travelled.
pub(crate) enum KeyRoute {
    /// Activated the window and injected via XTest.
    Foreground(ForegroundReport),
    /// Real key events through the session's XI2 virtual master keyboard.
    Mpx(Box<KeyboardDeliveryReport>),
    /// Legacy synthetic XSendEvent (core-only toolkits, Tk, xterm).
    Synthetic,
    /// Written to the terminal's pty master.
    Terminal,
}

impl KeyRoute {
    pub(crate) fn outcome(&self, delivery: DeliveryMode) -> DeliveryOutcome {
        match self {
            Self::Foreground(report) => {
                let mode = ActualDelivery::Foreground;
                let sent = DeliveryOutcome::sent(ActionTransport::LinuxXTest, mode);
                with_foreground_report(sent, report)
            }
            Self::Mpx(report) => keyboard_outcome(report, delivery),
            Self::Synthetic => DeliveryOutcome::sent(ActionTransport::LinuxXSendEvent, delivery),
            Self::Terminal => {
                DeliveryOutcome::sent(ActionTransport::LinuxPty, delivery).note(Note::Terminal)
            }
        }
    }
}

/// What the agent's own keyboard showed. A dialog the last key closed, or a
/// window it opened, is the effect: the lost virtual focus is no failure then.
fn keyboard_outcome(report: &KeyboardDeliveryReport, delivery: DeliveryMode) -> DeliveryOutcome {
    let guard = report.focus_guard.as_ref();
    let changed =
        guard.is_some_and(|guard| guard.closed_window.is_some() || guard.same_app_window.is_some());
    let effect = if changed && report.delivery_confirmed {
        ActionEffect::Confirmed
    } else if report.virtual_focus_held && report.delivery_confirmed {
        ActionEffect::Unverifiable
    } else {
        ActionEffect::SuspectedNoop
    };
    let sent = DeliveryOutcome::sent(report.transport(), delivery).effect(effect);
    with_focus_guard(sent, guard)
}

/// Background key delivery that honours a keyboard grab held by the target's
/// own popup (a Qt combo list / completer, a GTK or VCL menu): the X server
/// drops core key events from any other master keyboard to a client that
/// holds an active keyboard grab, so the virtual master keyboard route would
/// be silently lost; the core keyboard (XTest) reaches the grab holder, which
/// is the target itself, without any focus change.
pub(crate) fn background_virtual_key(
    req: Request<'_>,
    cursor_id: &str,
    pid: u32,
    xid: u64,
    key: &str,
    modifiers: &[&str],
) -> Result<KeyboardDeliveryReport> {
    if let Some(popup) = input::popup_of_pid(pid) {
        match input::send_popup_keyboard_key(req, popup.window, key, modifiers) {
            Err(error) if error.is::<input::PopupOwnerGone>() => {}
            delivered => return delivered,
        }
        return input::send_keys_under_popup_grab(pid, popup, || {
            input::send_key_xtest(req, key, modifiers)
        });
    }
    input::send_virtual_keyboard_key(req, cursor_id, xid, key, modifiers)
}

/// Text counterpart of [`background_virtual_key`].
pub(crate) fn background_virtual_text(
    req: Request<'_>,
    cursor_id: &str,
    pid: u32,
    xid: u64,
    text: &str,
    pacing: input::TypePacing,
) -> Result<KeyboardDeliveryReport> {
    if let Some(popup) = input::popup_of_pid(pid) {
        match input::send_popup_keyboard_text_paced(req, popup.window, text, pacing) {
            Err(error) if error.is::<input::PopupOwnerGone>() => {}
            delivered => return delivered,
        }
        return input::send_keys_under_popup_grab(pid, popup, || {
            input::send_type_text_xtest_paced(req, text, pacing)
        });
    }
    input::send_virtual_keyboard_text_paced(req, cursor_id, xid, text, pacing)
}

pub(crate) fn is_popup_keyboard_grab(error: &anyhow::Error) -> bool {
    error.is::<PopupKeyboardGrab>()
}

/// Deliver a background key/chord: prefer the focus-free real-input route
/// (MPX virtual master keyboard) when the host supports it, otherwise the
/// legacy synthetic XSendEvent. A uinput permission failure is surfaced as is
/// (the tool turns it into the refusal + hint); any other MPX failure falls
/// back to XSendEvent for the toolkits that still accept it, and is reported
/// as an error for the ones known to drop it.
pub(crate) fn background_key_route(
    req: Request<'_>,
    cursor_id: &str,
    Window { pid, id: xid }: Window,
    px_target: Option<(i32, i32)>,
    key: &str,
    modifiers: &[&str],
    element: Option<&TokenElement>,
) -> Result<KeyRoute> {
    if input::real_keyboard_input_available() {
        // The element GrabFocus and the delivery run under one focus guard:
        // GTK can raise/activate the toplevel for either, and the guard
        // restores the user's focus and reports it (see `focus_guard`).
        let delivered = guarded(req, Some(pid), || {
            grab_focus_for_background(req, element)?;
            background_virtual_key(req, cursor_id, pid, xid, key, modifiers)
        });
        match delivered {
            Ok((mut report, guard)) => {
                report.focus_guard = guard;
                return Ok(KeyRoute::Mpx(Box::new(report)));
            }
            Err(error) if input::is_uinput_unavailable(&error) => return Err(error),
            Err(error) if is_popup_keyboard_grab(&error) => return Err(error),
            Err(error)
                if error.is::<GrabFocusFailed>()
                    || is_gtk_process(pid)
                    || synthetic_pointer_is_dropped(pid) =>
            {
                return Err(error.context("virtual master keyboard delivery failed"));
            }
            Err(error) if qt_shortcut_is_lost(pid, xid, &owned_modifiers(modifiers)) => {
                return Err(error.context(
                    "virtual master keyboard delivery failed, and Qt drops a synthetic \
                     shortcut sent to a window that is not active",
                ));
            }
            Err(error) => tracing::warn!("MPX keyboard fell back to XSendEvent: {error}"),
        }
    }
    if let Some(element) = element {
        grab_focus(req, element)?;
    }
    match px_target {
        Some((x, y)) => input::send_key_at(req, xid, x, y, key, modifiers),
        None => input::send_key(req, xid, key, modifiers),
    }
    .map(|()| KeyRoute::Synthetic)
}

fn owned_modifiers(modifiers: &[&str]) -> Vec<String> {
    modifiers.iter().map(|key| key.to_string()).collect()
}

/// `GrabFocus` for the background keyboard routes failed. It is not a delivery
/// failure worth a synthetic-event fallback.
#[derive(Debug, thiserror::Error)]
#[error("grab_focus_failed: {0:#}")]
struct GrabFocusFailed(anyhow::Error);

fn grab_focus_for_background(req: Request<'_>, element: Option<&TokenElement>) -> Result<()> {
    element.map_or(Ok(()), |element| {
        grab_focus(req, element).map_err(|error| GrabFocusFailed(error).into())
    })
}

/// How a background pointer action was delivered on X11, with the cheap
/// post-checks the real-pointer route can make.
#[derive(Debug)]
pub(crate) enum PointerRoute {
    /// Real button events from the session's MPX virtual master pointer.
    Mpx(PointerEffect),
    /// A background pixel click resolved to an accessible under the point and
    /// fired its action (or selected it through its container).
    Atspi(crate::atspi::AtPointHit),
    /// Target-addressed synthetic `XSendEvent` (core-only toolkits).
    Synthetic,
}

impl PointerRoute {
    fn transport(&self) -> ActionTransport {
        match self {
            Self::Mpx(_) => ActionTransport::LinuxX11MpxUinput,
            Self::Atspi(_) => ActionTransport::LinuxAtSpiAction,
            Self::Synthetic => ActionTransport::LinuxXSendEvent,
        }
    }

    /// What the route delivered, with the evidence its cheap post-checks
    /// found.
    pub(crate) fn outcome(&self, mode: impl Into<ActualDelivery>) -> DeliveryOutcome {
        use EvidenceKind::{ScreenshotComparison, WindowChange};
        let mut outcome = DeliveryOutcome::sent(self.transport(), mode);
        let effect = match self {
            Self::Synthetic => return outcome,
            // The read-back of the container's selection state is real
            // accessibility evidence; a fired action is only a native call
            // whose effect the caller still confirms.
            Self::Atspi(hit) if hit.selection_verified => {
                return outcome.verified(EvidenceKind::AccessibilityReadback, hit.describe())
            }
            Self::Atspi(hit) => {
                return outcome.evidence(EvidenceKind::NativeApiResult, hit.describe())
            }
            Self::Mpx(effect) => effect,
        };
        // A popup (menu, popover, combo list) appearing is a window change
        // the public contract accepts for `effect: confirmed`; a
        // screen-region change is recorded but, per the contract, cannot
        // promote the effect on its own — the text still reports it.
        if effect.popups_appeared > 0 {
            outcome = outcome.evidence(
                WindowChange,
                format!(
                    "{} appeared after the press at ({}, {}); get_window_state(pid, \
                        window_id=<popup window_id>) lists its items",
                    popup_list(&effect.popups),
                    effect.x,
                    effect.y
                ),
            );
        }
        let popup = effect.popups.last().map(input::PopupWindow::describe);
        outcome = outcome.noted(popup.map(Note::Appeared));
        let landed_pct = PointerEffect::LANDED_THRESHOLD_PCT;
        if let Some(pct) = effect.region_diff_pct.filter(|pct| *pct >= landed_pct) {
            outcome = outcome.evidence(
                ScreenshotComparison,
                format!(
                    "{pct:.2}% of the screen region around ({}, {}) changed",
                    effect.x, effect.y
                ),
            );
        }
        // The background focus guard ran around the press train: report
        // what the application moved and whether it was restored. An own
        // window it opened is a window change the contract publishes.
        outcome = with_focus_guard(outcome, effect.focus_guard.as_ref());
        let foreign = effect.foreign_window.as_ref().filter(|f| f.changed());
        if let Some(foreign) = foreign {
            outcome = outcome.evidence(WindowChange, foreign.describe());
        }
        if let Some(cover) = &effect.retargeted_to {
            outcome = outcome.evidence(
                WindowChange,
                format!(
                    "the point was under the application's own window {} \"{}\"; the press went to it",
                    cover.window, cover.title
                ),
            );
        }
        if effect.landed() || foreign.is_some() {
            outcome = outcome.effect(ActionEffect::Confirmed);
        }
        outcome
    }
}

/// The focus-free real-pointer route existed but the press did not go
/// through, on a toolkit that would silently drop the synthetic fallback.
#[derive(Debug, thiserror::Error)]
#[error("the agent's own pointer failed ({0})")]
pub(crate) struct BackgroundPointerFailed(pub(crate) String);

/// `popup window A "x" (..), popup window B (..)` for evidence text.
fn popup_list(popups: &[input::PopupWindow]) -> String {
    if popups.is_empty() {
        return "a popup window".to_owned();
    }
    popups
        .iter()
        .map(input::PopupWindow::describe)
        .collect::<Vec<_>>()
        .join(", ")
}

/// Keep the worker through the entire route, including an XSendEvent
/// fallback. A nested action such as set_value already holds this guard.
pub(crate) fn x11_background_click(
    req: Request<'_>,
    pid: u32,
    body: impl FnOnce() -> Result<PointerRoute>,
) -> Result<PointerRoute> {
    let (mut route, guard) = guarded(req, Some(pid), body)?;
    if let PointerRoute::Mpx(effect) = &mut route {
        effect.focus_guard = guard;
    }
    Ok(route)
}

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
pub(crate) fn x11_pixel_click_no_focus_steal(
    req: Request<'_>,
    cursor_id: &str,
    xid: u64,
    (lx, ly): (i32, i32),
    button: u8,
    count: usize,
) -> Result<PointerRoute> {
    if input::real_pointer_input_available() {
        if let Ok((sx, sy)) = window_local_to_screen(xid, lx as f64, ly as f64) {
            match input::send_virtual_pointer_click(
                req,
                cursor_id,
                &input::VirtualPointerClick {
                    target_window: xid,
                    x: sx.round() as i32,
                    y: sy.round() as i32,
                    button,
                    count,
                },
            ) {
                Ok(effect) => return Ok(PointerRoute::Mpx(effect)),
                Err(error) if input::is_uinput_unavailable(&error) => return Err(error),
                Err(error)
                    if error.downcast_ref::<input::TargetOccluded>().is_some()
                        || error.downcast_ref::<input::PointOutsideWindow>().is_some() =>
                {
                    return Err(error)
                }
                // The synthetic fallback is a silent no-op on GTK/VCL/Qt:
                // report the real-input failure instead of a click that
                // changed nothing.
                Err(error)
                    if crate::x11::window_pid(xid).is_some_and(synthetic_pointer_is_dropped) =>
                {
                    tracing::warn!("MPX click failed on a toolkit that drops synthetic pointer events: {error:#}");
                    return Err(BackgroundPointerFailed(format!("{error:#}")).into());
                }
                Err(e) => tracing::warn!("MPX click fell back to XSendEvent: {e:#}"),
            }
        }
    }
    input::send_click(req, xid, lx, ly, count, button).map(|()| PointerRoute::Synthetic)
}
