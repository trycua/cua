// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a background action did to the user's focus on Linux, where toolkits
//! can take it on their own, and how a client reads it.

use serde_json::json;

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

    pub fn to_json(&self) -> serde_json::Value {
        let mut v = json!({
            "focus_changed": self.changed,
            "focus_restored": self.restored,
        });
        if let Some(outcome) = self.outcome() {
            v["focus_outcome"] = json!(outcome);
        }
        if !self.changes.is_empty() {
            v["focus_changes"] = json!(self.changes);
        }
        if let Some(pid) = self.grab_held_by {
            v["grab_held_by"] = json!(pid);
        }
        if let Some(closed) = self.closed_window {
            v["focus_window_closed"] = json!(closed);
        }
        if let Some(parent) = self.modal_for {
            v["focus_modal_for"] = json!(parent);
        }
        if let Some(window) = &self.same_app_window {
            v["app_window_opened"] = json!({
                "window_id": window.window,
                "title": window.title,
                "focused": window.focused,
            });
        }
        v
    }

    /// Publish the report beside the facts of a call or refusal.
    pub fn add_to(&self, fields: &mut serde_json::Value) {
        for (key, value) in self.to_json().as_object().into_iter().flatten() {
            fields[key] = value.clone();
        }
        if let Some(detail) = self.evidence() {
            fields["evidence"] = json!([{"kind": "window_change", "detail": detail}]);
        }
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

    /// One sentence for the tool's text content; empty when nothing moved.
    pub fn summary(&self) -> String {
        let changes = self.changes.join(", ");
        let own = self.same_app_window.as_ref().map(|w| w.to_string());
        let window = own.as_deref().unwrap_or("another window");
        let mut s = match self.outcome() {
            Some("user_selection") => " User input changed focus. The selection was left in \
                 place (focus_outcome=user_selection)."
                .to_owned(),
            Some("window_closed") => format!(
                " The window that held the focus ({}) was closed by this action \
                 (focus_outcome=window_closed); the focus moved to {window}.",
                self.closed_window.unwrap_or(0)
            ),
            Some("modal_dialog") => format!(
                " The action opened dialog {window} over the window that held the focus ({}), \
                 and the dialog now holds the focus (focus_outcome=modal_dialog, left in place).",
                self.modal_for.unwrap_or(0)
            ),
            Some("same_app_dialog") => format!(
                " The application opened its own window {window} and it now holds the focus \
                 (focus_outcome=same_app_dialog, left in place); pid-only type_text/press_key \
                 go to that window."
            ),
            Some("grab_held") => format!(
                " The application moved the desktop focus ({changes}) and its open popup holds \
                 the keyboard grab, so it was left in place (focus_outcome=grab_held)."
            ),
            Some("restored") => format!(
                " The application moved the desktop focus ({changes}); it was restored to the \
                 previous window (focus_outcome=restored)."
            ),
            Some(_) => format!(
                " The application moved the desktop focus ({changes}); restoring it did not \
                 hold (focus_outcome=not_restored)."
            ),
            None if own.is_some() => format!(" The application opened its own window {window}."),
            None => String::new(),
        };
        if let Some(pid) = self.grab_held_by {
            s.push_str(&format!(
                " A popup menu is open, so pid {pid} holds a keyboard grab until it closes."
            ));
        }
        s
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
            ..Default::default()
        };
        let json = report.to_json();
        assert_eq!(json["focus_changed"], true);
        assert_eq!(json["focus_restored"], true);
        assert_eq!(json["focus_outcome"], "restored");
        assert_eq!(json["grab_held_by"], 42);
        assert_eq!(json["focus_changes"][0], "focus 0x1->0x2");
        assert!(report.evidence().is_none());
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
            ..Default::default()
        };
        let json = report.to_json();
        assert_eq!(json["focus_outcome"], "same_app_dialog");
        assert_eq!(json["app_window_opened"]["window_id"], 2);
        assert_eq!(json["app_window_opened"]["focused"], true);
        let evidence = report.evidence().expect("window_change evidence");
        assert!(evidence.contains("Brightness-Contrast"));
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
        assert!(report.evidence().is_some());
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
        let evidence = report.evidence().unwrap();
        assert!(evidence.contains("closed"));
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
        let evidence = report.evidence().unwrap();
        assert!(evidence.contains("Confirm"));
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
            moved.verify().unwrap_err().to_string(),
            "not_restored (active 0x1->0x2)"
        );
        let modal = FocusGuardReport {
            modal_for: Some(1),
            ..moved.clone()
        };
        assert!(modal.verify().is_ok());
        let restored = FocusGuardReport {
            restored: true,
            ..moved
        };
        assert!(restored.verify().is_ok());
    }
}
