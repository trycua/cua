// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What an action did to the user's focus on Linux, where toolkits can take
//! it on their own, and what that says about the action.

use super::{FocusAfter, ForegroundReport};
use cua_driver_core::{
    action_record::{ActionEffect, EvidenceKind},
    os_backend::{notes, DeliveryOutcome},
};

/// A window of the target application that appeared or took the focus.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SameAppWindow {
    pub window: u64,
    pub title: String,
    /// It received the desktop focus (else it was merely mapped).
    pub focused: bool,
}

/// Outcome of the post-action check and restore.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FocusGuardReport {
    /// The core focus, active window or stacking top moved after the action.
    pub changed: bool,
    /// They were moved back (verified stable) before the tool returned.
    pub restored: bool,
    /// The user selected the current foreground during delivery.
    pub user_selection: bool,
    /// Human-readable list of what moved (`focus 0x..->0x..`, ...).
    pub changes: Vec<String>,
    /// A new override-redirect popup (menu, combo list) appeared, so its
    /// toolkit now holds a keyboard grab that cannot be released without
    /// closing it; the pid that owns it (falls back to the action's target).
    pub grab_held_by: Option<u32>,
    /// The target application opened (and possibly focused) one of its own
    /// windows; the guard left it alone.
    pub same_app_window: Option<SameAppWindow>,
    /// The window that held the focus before the action no longer exists
    /// (the action closed a dialog); there is nothing to restore to, the
    /// focus went to `same_app_window` / wherever the WM put it.
    pub closed_window: Option<u64>,
    /// The action opened a dialog transient for the window that held the
    /// focus (`WM_TRANSIENT_FOR`), and the dialog took the focus: that window
    /// is blocked by the dialog, so the focus was left on it. The dialog is
    /// `same_app_window`.
    pub modal_for: Option<u64>,
}

impl FocusGuardReport {
    /// What became of the focus, once something moved.
    pub fn outcome(&self) -> Option<&'static str> {
        let own_focused = self.same_app_window.as_ref().is_some_and(|w| w.focused);
        let outcomes = [
            (self.user_selection, "user_selection"),
            (self.closed_window.is_some(), "window_closed"),
            (self.modal_for.is_some(), "modal_dialog"),
            (own_focused, "same_app_dialog"),
            (self.restored, "restored"),
            (self.grab_held_by.is_some(), "grab_held"),
            (true, "not_restored"),
        ];
        let known = outcomes.iter().find(|(holds, _)| *holds)?;
        self.changed.then_some(known.1)
    }

    /// The window change to publish as evidence when the target application
    /// mapped or focused one of its own windows, or closed the one holding
    /// the focus.
    pub fn evidence(&self) -> Option<String> {
        let own = self.same_app_window.as_ref();
        Some(match (self.closed_window, self.modal_for) {
            (Some(closed), _) => format!(
                "window {closed}, which held the focus, was closed by the action{}",
                own.map_or_else(String::new, |w| format!("; the focus moved to {w}"))
            ),
            (None, Some(parent)) => format!(
                "the action opened dialog {} over window {parent}, which held the focus; \
                 the dialog now holds it",
                own?
            ),
            (None, None) if own?.focused => {
                format!("the application opened and focused its own window {}", own?)
            }
            (None, None) => format!("the application opened its own window {}", own?),
        })
    }

    /// Whether the handback held. The previous window may have closed or yielded
    /// to a dialog, menu or user selection. Only an unexplained transfer of
    /// focus is a failure.
    pub fn verify(&self) -> anyhow::Result<()> {
        let explained = self.restored
            || self.user_selection
            || self.closed_window.is_some()
            || self.modal_for.is_some()
            || self.grab_held_by.is_some();
        anyhow::ensure!(
            !self.changed || explained,
            "not_restored ({})",
            self.changes.join(", ")
        );
        Ok(())
    }
}

impl std::fmt::Display for SameAppWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} \"{}\"", self.window, self.title)
    }
}

/// Fold what the foreground guard saw into an outcome that nothing judged
/// yet. A window of the target process that appeared or closed confirms the
/// effect wherever the focus sits afterwards (the OK button of a dialog
/// destroys the very window that held the focus). A change among unattributed
/// popups only counts while the focus stayed in the process. Otherwise, focus
/// that left the process is a suspected no-op.
pub(crate) fn with_foreground_report(
    outcome: DeliveryOutcome,
    report: &ForegroundReport,
) -> DeliveryOutcome {
    let menu = report.menu_open.is_some();
    let outcome = outcome.noted(menu.then_some(notes::MENU_KEEPS_FOCUS));
    if outcome.record.effect != ActionEffect::Unverifiable {
        return outcome;
    }
    let focus = report.focus_after.as_str();
    let change = report.window_change.as_deref();
    if let Some(change) = change.filter(|_| report.window_change_confirms()) {
        let seen = format!("focus_after={focus}; {change}");
        return outcome.verified(EvidenceKind::WindowChange, seen);
    }
    if report.focus_after == FocusAfter::Elsewhere && !report.keyboard_grabbed {
        return outcome
            .effect(ActionEffect::SuspectedNoop)
            .note("A window of another app has the focus now.");
    }
    let sent = if report.keyboard_grabbed {
        "sent after a keyboard grab of unknown owner, so its delivery is unproven"
    } else {
        "delivered to the activated window"
    };
    let change = match change {
        Some(change) => format!("{change}, not attributed to this input"),
        None => "no window change observed".to_owned(),
    };
    let seen = format!("real input {sent} (focus_after={focus}); {change}");
    outcome.evidence(EvidenceKind::NativeApiResult, seen)
}

/// Keep the record of `sent` whatever the foreground guard saw; its notes still
/// apply. For a menu command: the menus on the way to it are windows that open
/// and close too, so a window change says nothing about the command.
pub(crate) fn as_sent(sent: &DeliveryOutcome) -> impl FnOnce(DeliveryOutcome) -> DeliveryOutcome {
    let record = sent.record.clone();
    move |judged| DeliveryOutcome { record, ..judged }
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
    moves(report).fold(outcome, DeliveryOutcome::note)
}

/// What the caller must know of the windows and the focus that moved, as whole
/// sentences.
pub(crate) fn moves(report: &FocusGuardReport) -> impl Iterator<Item = String> {
    let lost = (report.outcome() == Some("not_restored")).then(|| {
        let moved = report.changes.join(", ");
        format!("The app moved the focus ({moved}), and it could not be given back.")
    });
    let held = report.grab_held_by.map(|pid| {
        format!("An open popup of pid {pid} holds the user's keyboard until it closes.")
    });
    let closed = report
        .closed_window
        .map(|_| "The window that had the focus closed.".to_owned());
    let opened = report.same_app_window.as_ref().map(opened);
    closed.into_iter().chain(opened).chain(lost.or(held))
}

pub(crate) fn opened(window: &SameAppWindow) -> String {
    let SameAppWindow { window, title, .. } = window;
    format!("The app opened window {window} \"{title}\"; call get_window_state on it to read it.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::action_record::{ActionTransport, ActualDelivery};

    fn sent() -> DeliveryOutcome {
        DeliveryOutcome::sent(ActionTransport::LinuxXTest, ActualDelivery::Foreground)
    }

    fn check(
        focus_after: FocusAfter,
        window_change: Option<&str>,
        window_change_owned: bool,
        keyboard_grabbed: bool,
    ) -> ForegroundReport {
        ForegroundReport {
            already_active: true,
            focus_after,
            window_change: window_change.map(str::to_owned),
            window_change_owned,
            menu_open: None,
            keyboard_grabbed,
        }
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
            let report = check(focus_after, change, owned, grabbed);
            let record = with_foreground_report(sent(), &report).record;
            assert_eq!(record.effect, effect, "{case:?}");
            let kinds: Vec<_> = record.evidence.iter().map(|item| item.kind).collect();
            match effect {
                Confirmed => assert_eq!(kinds, [EvidenceKind::WindowChange], "{case:?}"),
                SuspectedNoop => assert!(kinds.is_empty(), "{case:?}"),
                _ => {
                    assert_eq!(kinds, [EvidenceKind::NativeApiResult], "{case:?}");
                    let detail = &record.evidence[0].detail;
                    assert_eq!(detail.contains("unproven"), grabbed, "{detail}");
                }
            }
        }
    }

    #[test]
    fn a_step_that_judged_its_own_effect_is_not_overruled() {
        let elsewhere = check(FocusAfter::Elsewhere, None, false, false);
        let read = sent().verified(EvidenceKind::AccessibilityReadback, "it shows the value");
        let kept = with_foreground_report(read, &elsewhere);
        assert_eq!(kept.record.effect, ActionEffect::Confirmed);
        assert!(kept.notes.is_empty());
    }

    /// The menus that open on the way to a menu command prove nothing about it.
    /// The window an element's own action opens does prove that action.
    #[test]
    fn a_window_change_confirms_an_element_action_but_no_menu_command() {
        let sent = DeliveryOutcome::sent(
            ActionTransport::LinuxAtSpiAction,
            ActualDelivery::Foreground,
        );
        let popup = Some("appeared: popup window 7 (200x300 at 1,2)");
        let menu_open = ForegroundReport {
            menu_open: Some(42),
            ..check(FocusAfter::SamePid, popup, true, false)
        };
        let element = with_foreground_report(sent.clone(), &menu_open);
        assert_eq!(element.record.effect, ActionEffect::Confirmed);

        let sent = sent.evidence(EvidenceKind::NativeApiResult, "AT-SPI accepted it");
        let elsewhere = check(FocusAfter::Elsewhere, None, false, false);
        for report in [&menu_open, &elsewhere] {
            let judged = with_foreground_report(sent.clone(), report);
            assert_ne!(judged.record.effect, ActionEffect::Unverifiable);
            let command = as_sent(&sent)(judged);
            assert_eq!(command.record.effect, ActionEffect::Unverifiable);
            assert_eq!(command.record.evidence.len(), 1);
            assert_eq!(command.record.evidence[0].detail, "AT-SPI accepted it");
            let kept = command
                .notes
                .iter()
                .any(|note| note == notes::MENU_KEEPS_FOCUS);
            assert_eq!(kept, report.menu_open.is_some());
        }
    }

    #[test]
    fn a_focus_that_moved_for_a_reason_is_not_a_failed_restore() {
        let moved = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            ..Default::default()
        };
        let dialog = SameAppWindow {
            window: 2,
            title: "Confirm".into(),
            focused: true,
        };
        let closed = FocusGuardReport {
            closed_window: Some(1),
            same_app_window: Some(dialog.clone()),
            ..moved.clone()
        };
        let modal = FocusGuardReport {
            modal_for: Some(1),
            same_app_window: Some(dialog.clone()),
            ..moved.clone()
        };
        let own = FocusGuardReport {
            same_app_window: Some(dialog.clone()),
            ..moved.clone()
        };
        let grabbed = FocusGuardReport {
            grab_held_by: Some(77),
            ..moved.clone()
        };
        let restored = FocusGuardReport {
            restored: true,
            ..moved.clone()
        };
        for (report, outcome, evidence) in [
            (&closed, "window_closed", Some("was closed by the action")),
            (&modal, "modal_dialog", Some("opened dialog 2 \"Confirm\"")),
            (&own, "same_app_dialog", Some("opened and focused its own")),
            (&grabbed, "grab_held", None),
            (&restored, "restored", None),
            (&moved, "not_restored", None),
        ] {
            assert_eq!(report.outcome(), Some(outcome));
            let said = report.evidence();
            assert_eq!(said.is_some(), evidence.is_some(), "{outcome}");
            assert!(said.is_none_or(|said| said.contains(evidence.unwrap())));
            let noted = with_focus_guard(sent(), Some(report)).notes.concat();
            let fails = noted.contains("could not be given back");
            assert_eq!(fails, outcome == "not_restored", "{noted}");
        }
        assert_eq!(
            moved.verify().unwrap_err().to_string(),
            "not_restored (active 0x1->0x2)"
        );
        assert!(modal.verify().is_ok() && restored.verify().is_ok());

        // Mapped without the focus: said, but the focus did not move.
        let mapped = FocusGuardReport {
            same_app_window: Some(SameAppWindow {
                focused: false,
                ..dialog
            }),
            ..Default::default()
        };
        assert!(mapped.outcome().is_none() && mapped.evidence().is_some());
        let quiet = with_focus_guard(sent(), Some(&FocusGuardReport::default()));
        assert!(quiet.notes.is_empty() && quiet.record.evidence.is_empty());
    }
}
