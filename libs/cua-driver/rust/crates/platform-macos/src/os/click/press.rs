// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native presses can update a display beside the button. The existing
//! process AXObserver wakes a bounded readback. A notice, a focus change
//! or a successful AXPress is never evidence by itself.

use super::element::{state_value, toggle_press_shows};
use crate::{
    ax::bindings::{
        ax_get_window_id, copy_children_limited, copy_element_attr, copy_string_attr, Ax,
    },
    events::AxWait,
};
use cua_driver_core::{action_record::EvidenceKind, desktop_state::Dispatch, os::DeliveryOutcome};
use std::time::{Duration, Instant};

// No tree walk. Inspect one small set of peers, and only read values from
// static text or the addressed toggle. Never enumerate a menu's children.
const MAX_CHILDREN: usize = 12;
const MAX_LABELS: usize = 3;
const BEFORE: Duration = Duration::from_millis(12);
const AFTER: Duration = Duration::from_millis(20);

pub(super) struct PressProbe {
    window: Ax,
    role: String,
    values: Vec<(Ax, String)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Change {
    Toggle,
    Sibling,
}

impl Change {
    pub(super) fn confirm(self, sent: DeliveryOutcome) -> DeliveryOutcome {
        // The contents of a neighbouring label are not part of a receipt.
        let detail = match self {
            Self::Toggle => "the pressed control's AXValue changed",
            Self::Sibling => "a sibling display's AXValue changed in the target window",
        };
        sent.verified(EvidenceKind::AccessibilityReadback, detail)
    }
}

fn role_of(element: &Ax, until: Instant) -> Option<String> {
    element.read_until(until, |el| unsafe { copy_string_attr(el, "AXRole") })
}

fn window_of(element: &Ax, until: Instant) -> Option<Ax> {
    element.read_until(until, |el| unsafe { copy_element_attr(el, "AXWindow") })
}

impl PressProbe {
    pub(super) fn supports(role: &str) -> bool {
        matches!(
            role,
            "AXButton" | "AXCheckBox" | "AXRadioButton" | "AXSwitch"
        )
    }

    /// Called only for an advertised native AXPress. Retain exact handles
    /// across the action, so reordering or replacing a label cannot count.
    pub(super) fn before(target: &Ax, wid: u32) -> Option<Self> {
        let until = Dispatch::current().limit(Instant::now() + BEFORE);
        let role = role_of(target, until)?;
        if !Self::supports(&role) {
            return None;
        }
        let window = window_of(target, until)?;
        if window.read_until(until, |win| unsafe { ax_get_window_id(win) })? != wid {
            return None;
        }
        let values = if role == "AXButton" {
            let parent =
                target.read_until(until, |el| unsafe { copy_element_attr(el, "AXParent") })?;
            if !matches!(
                role_of(&parent, until)?.as_str(),
                "AXGroup" | "AXWindow" | "AXSheet"
            ) {
                return None;
            }
            let children = parent.read_until(until, |el| unsafe {
                Some(copy_children_limited(el, MAX_CHILDREN))
            })?;
            if !children.contains(target) {
                return None;
            }
            children
                .into_iter()
                .filter_map(|peer| {
                    if peer == *target
                        || role_of(&peer, until)? != "AXStaticText"
                        || window_of(&peer, until)? != window
                    {
                        return None;
                    }
                    let value = peer.read_until(until, state_value)?;
                    Some((peer, value))
                })
                .take(MAX_LABELS)
                .collect()
        } else {
            vec![(target.clone(), target.read_until(until, state_value)?)]
        };
        (!values.is_empty()).then_some(Self {
            window,
            role,
            values,
        })
    }

    pub(super) fn after(self, wait: &AxWait<'_>, allow_wait: bool) -> Option<Change> {
        let until = Dispatch::current().limit(Instant::now() + AFTER);
        // Live plans and explicit post_action_wait:"none" defer the
        // structural report. Still take a synchronous readback, without
        // parking or waiting for any future notification.
        let cap = if allow_wait {
            until.saturating_duration_since(Instant::now())
        } else {
            Duration::ZERO
        };
        wait.until(cap, |_| {
            self.values.iter().find_map(|(control, before)| {
                let now = control.read_until(until, state_value)?;
                if &now == before {
                    return None;
                }
                changed(
                    &self.role,
                    before,
                    &now,
                    window_of(control, until)? == self.window,
                    &role_of(control, until)?,
                )
            })
        })
    }
}

fn changed(
    target_role: &str,
    before: &str,
    now: &str,
    same_window: bool,
    observed_role: &str,
) -> Option<Change> {
    if !same_window || before == now {
        return None;
    }
    match (target_role, observed_role) {
        ("AXButton", "AXStaticText") => Some(Change::Sibling),
        ("AXCheckBox" | "AXRadioButton" | "AXSwitch", role)
            if role == target_role && toggle_press_shows(role, before, now) =>
        {
            Some(Change::Toggle)
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{AxSignal, AxSignals};

    #[test]
    fn a_notice_needs_a_different_value_on_the_same_kind_of_control_in_this_window() {
        let signals = AxSignals::new();
        let wait = signals.arm(42, &[AxSignal::ValueChanged]);
        signals.notify(42, AxSignal::ValueChanged);
        let display = |value, same, role| changed("AXButton", "0", value, same, role);
        assert_eq!(
            wait.until(Duration::ZERO, |_| display("0", true, "AXStaticText")),
            None
        );
        assert_eq!(display("1", false, "AXStaticText"), None);
        assert_eq!(display("1", true, "AXTextField"), None);
        assert_eq!(display("1", true, "AXStaticText"), Some(Change::Sibling));
        assert_eq!(
            changed("AXRadioButton", "1", "0", true, "AXRadioButton"),
            None
        );
        assert_eq!(
            changed("AXCheckBox", "1", "0", true, "AXCheckBox"),
            Some(Change::Toggle)
        );
    }
}
