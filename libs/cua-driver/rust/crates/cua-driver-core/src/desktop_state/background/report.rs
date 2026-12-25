// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a background action's focus guard found and did, in the one shape
//! every tool result reports it.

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
    /// Milliseconds spent watching and restoring after delivery.
    pub elapsed_ms: u64,
}

impl FocusGuardReport {
    /// `window_closed` / `modal_dialog` / `same_app_dialog` / `restored` /
    /// `grab_held` / `not_restored` once something moved.
    pub fn outcome(&self) -> Option<&'static str> {
        if !self.changed {
            return None;
        }
        Some(if self.user_selection {
            "user_selection"
        } else if self.closed_window.is_some() {
            "window_closed"
        } else if self.modal_for.is_some() {
            "modal_dialog"
        } else if self.same_app_window.as_ref().is_some_and(|w| w.focused) {
            "same_app_dialog"
        } else if self.restored {
            "restored"
        } else if self.grab_held_by.is_some() {
            "grab_held"
        } else {
            "not_restored"
        })
    }

    pub fn to_json(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "focus_changed": self.changed,
            "focus_restored": self.restored,
        });
        if let Some(outcome) = self.outcome() {
            v["focus_outcome"] = serde_json::json!(outcome);
        }
        if !self.changes.is_empty() {
            v["focus_changes"] = serde_json::json!(self.changes);
        }
        if let Some(pid) = self.grab_held_by {
            v["grab_held_by"] = serde_json::json!(pid);
        }
        if let Some(closed) = self.closed_window {
            v["focus_window_closed"] = serde_json::json!(closed);
        }
        if let Some(parent) = self.modal_for {
            v["focus_modal_for"] = serde_json::json!(parent);
        }
        if let Some(window) = &self.same_app_window {
            v["app_window_opened"] = serde_json::json!({
                "window_id": window.window,
                "title": window.title,
                "focused": window.focused,
            });
        }
        v
    }

    /// A `window_change` evidence item when the target application mapped or
    /// focused one of its own windows, or closed the one holding the focus:
    /// the public action contract keeps `evidence[]`, while the flat guard
    /// fields are reduced away.
    pub fn evidence_item(&self) -> Option<serde_json::Value> {
        if let Some(closed) = self.closed_window {
            return Some(serde_json::json!({
                "kind": "window_change",
                "detail": format!(
                    "window {closed}, which held the focus, was closed by the action{}",
                    self.same_app_window
                        .as_ref()
                        .map(|w| format!("; the focus moved to {} \"{}\"", w.window, w.title))
                        .unwrap_or_default()
                ),
            }));
        }
        let window = self.same_app_window.as_ref()?;
        if let Some(parent) = self.modal_for {
            return Some(serde_json::json!({
                "kind": "window_change",
                "detail": format!(
                    "the action opened dialog {} \"{}\" over window {parent}, \
                     which held the focus; the dialog now holds it",
                    window.window, window.title
                ),
            }));
        }
        Some(serde_json::json!({
            "kind": "window_change",
            "detail": format!(
                "the application {} its own window {} \"{}\"",
                if window.focused { "opened and focused" } else { "opened" },
                window.window,
                window.title
            ),
        }))
    }

    /// One sentence for the tool's text content; empty when nothing moved.
    pub fn summary(&self) -> String {
        let mut s = String::new();
        match (&self.same_app_window, self.changed) {
            _ if self.user_selection => s.push_str(
                " User input changed focus. The selection was left in place (focus_outcome=user_selection)."
            ),
            _ if self.closed_window.is_some() => s.push_str(&format!(
                " The window that held the focus ({}) was closed by this action \
                 (focus_outcome=window_closed); the focus moved to {}.",
                self.closed_window.unwrap_or(0),
                self.same_app_window
                    .as_ref()
                    .map(|w| format!("{} \"{}\"", w.window, w.title))
                    .unwrap_or_else(|| "another window".to_owned())
            )),
            (Some(window), _) if self.modal_for.is_some() => s.push_str(&format!(
                " The action opened dialog {} \"{}\" over the window that held the \
                 focus ({}), and the dialog now holds the focus \
                 (focus_outcome=modal_dialog, left in place).",
                window.window,
                window.title,
                self.modal_for.unwrap_or(0)
            )),
            (Some(window), _) if window.focused => s.push_str(&format!(
                " The application opened its own window {} \"{}\" and it now holds the \
                 focus (focus_outcome=same_app_dialog, left in place); pid-only \
                 type_text/press_key go to that window.",
                window.window, window.title
            )),
            (Some(window), false) => s.push_str(&format!(
                " The application opened its own window {} \"{}\".",
                window.window, window.title
            )),
            (_, true) if self.grab_held_by.is_some() && !self.restored => s.push_str(&format!(
                " The application moved the desktop focus ({}) and its open popup holds \
                 the keyboard grab, so it was left in place (focus_outcome=grab_held).",
                self.changes.join(", ")
            )),
            (_, true) => s.push_str(&format!(
                " The application moved the desktop focus ({}); {}.",
                self.changes.join(", "),
                if self.restored {
                    "it was restored to the previous window (focus_outcome=restored)"
                } else {
                    "restoring it did not hold (focus_outcome=not_restored)"
                }
            )),
            _ => {}
        }
        if let Some(pid) = self.grab_held_by {
            s.push_str(&format!(
                " A popup menu is open, so pid {pid} holds a keyboard grab until it closes."
            ));
        }
        s
    }
}

/// The previous window may have closed or yielded to a dialog, menu or
/// user selection. Only an unexplained transfer of focus is a failure.
pub(super) fn unrestored_reason(report: Option<&FocusGuardReport>) -> Option<String> {
    match report {
        None => Some("the display could not be opened".to_owned()),
        Some(r)
            if r.changed
                && !r.restored
                && !r.user_selection
                && r.closed_window.is_none()
                && r.modal_for.is_none()
                && r.grab_held_by.is_none() =>
        {
            Some(format!("not_restored ({})", r.changes.join(", ")))
        }
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn report_json_and_summary_name_what_moved() {
        let report = FocusGuardReport {
            changed: true,
            restored: true,
            changes: vec!["focus 0x1->0x2".into()],
            grab_held_by: Some(42),
            elapsed_ms: 7,
            ..Default::default()
        };
        let json = report.to_json();
        assert_eq!(json["focus_changed"], true);
        assert_eq!(json["focus_restored"], true);
        assert_eq!(json["focus_outcome"], "restored");
        assert_eq!(json["grab_held_by"], 42);
        assert_eq!(json["focus_changes"][0], "focus 0x1->0x2");
        assert!(report.evidence_item().is_none());
        let summary = report.summary();
        assert!(summary.contains("restored"), "{summary}");
        assert!(summary.contains("pid 42"), "{summary}");
    }

    #[test]
    fn quiet_report_is_silent() {
        let report = FocusGuardReport::default();
        assert_eq!(report.summary(), "");
        let json = report.to_json();
        assert_eq!(json["focus_changed"], false);
        assert!(json.get("focus_outcome").is_none());
        assert!(json.get("grab_held_by").is_none());
        assert!(json.get("focus_changes").is_none());
    }

    #[test]
    fn same_app_dialog_is_reported_not_restored() {
        let report = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            same_app_window: Some(SameAppWindow {
                window: 2,
                title: "Brightness-Contrast".into(),
                focused: true,
            }),
            elapsed_ms: 3,
            ..Default::default()
        };
        let json = report.to_json();
        assert_eq!(json["focus_outcome"], "same_app_dialog");
        assert_eq!(json["app_window_opened"]["window_id"], 2);
        assert_eq!(json["app_window_opened"]["focused"], true);
        let evidence = report.evidence_item().expect("window_change evidence");
        assert_eq!(evidence["kind"], "window_change");
        assert!(evidence["detail"]
            .as_str()
            .unwrap()
            .contains("Brightness-Contrast"));
        let summary = report.summary();
        assert!(summary.contains("same_app_dialog"), "{summary}");
        assert!(summary.contains("Brightness-Contrast"), "{summary}");
        assert!(!summary.contains("restored"), "{summary}");
    }

    #[test]
    fn mapped_but_unfocused_own_window_is_mentioned_without_a_focus_outcome() {
        let report = FocusGuardReport {
            same_app_window: Some(SameAppWindow {
                window: 9,
                title: "Format Cells".into(),
                focused: false,
            }),
            ..FocusGuardReport::default()
        };
        assert!(report.outcome().is_none());
        assert!(report.summary().contains("Format Cells"));
        assert!(report.evidence_item().is_some());
    }

    #[test]
    fn a_closed_focus_holder_is_window_closed_evidence_not_a_failed_restore() {
        let report = FocusGuardReport {
            changed: true,
            restored: false,
            changes: vec!["focus 0x2->0x1".into()],
            closed_window: Some(2),
            same_app_window: Some(SameAppWindow {
                window: 1,
                title: "GNU Image Manipulation Program".into(),
                focused: true,
            }),
            ..FocusGuardReport::default()
        };
        assert_eq!(report.outcome(), Some("window_closed"));
        assert_eq!(report.to_json()["focus_outcome"], "window_closed");
        assert_eq!(report.to_json()["focus_window_closed"], 2);
        let evidence = report.evidence_item().unwrap();
        assert!(evidence["detail"].as_str().unwrap().contains("closed"));
        assert!(report.summary().contains("window_closed"));
        assert!(!report.summary().contains("not_restored"));
    }

    #[test]
    fn a_modal_over_the_prior_window_is_modal_dialog_not_a_failed_restore() {
        let report = FocusGuardReport {
            changed: true,
            restored: false,
            changes: vec!["active 0x1->0x2".into()],
            modal_for: Some(1),
            same_app_window: Some(SameAppWindow {
                window: 2,
                title: "Confirm".into(),
                focused: true,
            }),
            ..FocusGuardReport::default()
        };
        assert_eq!(report.outcome(), Some("modal_dialog"));
        let json = report.to_json();
        assert_eq!(json["focus_outcome"], "modal_dialog");
        assert_eq!(json["focus_modal_for"], 1);
        let evidence = report.evidence_item().unwrap();
        assert!(evidence["detail"].as_str().unwrap().contains("Confirm"));
        let summary = report.summary();
        assert!(summary.contains("modal_dialog"), "{summary}");
        assert!(!summary.contains("not_restored"), "{summary}");
    }

    #[test]
    fn a_popup_grab_is_reported_instead_of_a_failed_restore() {
        let report = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            grab_held_by: Some(77),
            elapsed_ms: 40,
            ..Default::default()
        };
        assert_eq!(report.outcome(), Some("grab_held"));
        assert_eq!(report.to_json()["focus_outcome"], "grab_held");
        let summary = report.summary();
        assert!(summary.contains("focus_outcome=grab_held"), "{summary}");
        assert!(
            summary.contains("pid 77 holds a keyboard grab"),
            "{summary}"
        );
    }

    #[test]
    fn a_dialog_opened_over_the_prior_window_is_not_a_failed_restore() {
        let moved = FocusGuardReport {
            changed: true,
            changes: vec!["active 0x1->0x2".into()],
            ..FocusGuardReport::default()
        };
        assert_eq!(
            unrestored_reason(Some(&moved)).as_deref(),
            Some("not_restored (active 0x1->0x2)")
        );
        let modal = FocusGuardReport {
            modal_for: Some(1),
            ..moved.clone()
        };
        assert_eq!(unrestored_reason(Some(&modal)), None);
        let restored = FocusGuardReport {
            restored: true,
            ..moved
        };
        assert_eq!(unrestored_reason(Some(&restored)), None);
        assert!(unrestored_reason(None).is_some());
    }
}
