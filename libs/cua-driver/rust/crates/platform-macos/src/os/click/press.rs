// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! An advertised press can change the control itself, or, for a native
//! button, a nearby display. Retain the actual handles across dispatch.

use super::element::Clicked;
use crate::{
    ax::{
        bindings::{
            ax_get_window_id, copy_children_limited, copy_element_attr, copy_string_attr, Ax,
        },
        web_effect::PageProbe,
    },
    element_effect::{supports_press, Action, State},
    events::AxWait,
};
use cua_driver_core::{
    action_record::{ActionEffect, EvidenceKind},
    desktop_state::Dispatch,
    os::DeliveryOutcome,
};
use std::time::{Duration, Instant};

// No tree walk. Only inspect one small set of native peers. Never enumerate
// a menu's children or use a web sibling as evidence.
const MAX_CHILDREN: usize = 12;
const MAX_LABELS: usize = 3;
pub(super) const BEFORE: Duration = Duration::from_millis(12);
const AFTER: Duration = Duration::from_millis(20);
/// An unrelated frame may change the page before Chromium publishes the
/// button's label. Allow the control one rendering turn independently.
const WEB_AFTER: Duration = Duration::from_millis(100);

pub(super) struct PressProbe {
    target: Ax,
    before: State<Ax>,
    web_pid: Option<i32>,
    displays: Vec<(Ax, State<Ax>)>,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Change {
    Control,
    Sibling,
}

impl Change {
    pub(super) fn confirm(self, sent: DeliveryOutcome) -> DeliveryOutcome {
        // Never include the contents of an AX attribute in a receipt.
        let detail = match self {
            Self::Control => "the pressed control's label, value or selection changed",
            Self::Sibling => "a sibling display's AXValue changed in the target window",
        };
        sent.verified(EvidenceKind::AccessibilityReadback, detail)
    }
}

impl PressProbe {
    pub(super) fn before(target: &Ax, wid: u32, web_pid: Option<i32>) -> Option<Self> {
        let until = Dispatch::current().limit(Instant::now() + BEFORE);
        let before = State::read(target, until)?;
        if !supports_press(&before.role)
            || before
                .window
                .read_until(until, |win| unsafe { ax_get_window_id(win) })?
                != wid
        {
            return None;
        }
        let displays = if web_pid.is_none() && before.role == "AXButton" {
            native_displays(target, &before.window, until).unwrap_or_default()
        } else {
            Vec::new()
        };
        (before.accepts_press() || !displays.is_empty()).then(|| Self {
            target: target.clone(),
            before,
            web_pid,
            displays,
        })
    }

    pub(super) fn role(&self) -> &str {
        &self.before.role
    }

    pub(super) fn value(&self) -> Option<&str> {
        self.before.value.as_deref()
    }

    fn changed(&self, until: Instant) -> Option<Change> {
        let now = State::read(&self.target, until)?;
        if self.before.changed(&now, Action::Press) {
            return Some(Change::Control);
        }
        // Loss or replacement of the button also disqualifies its old peers.
        if !self.before.same_scope(&now) {
            return None;
        }
        self.displays.iter().find_map(|(display, before)| {
            let now = State::read(display, until)?;
            before
                .changed(&now, Action::Display)
                .then_some(Change::Sibling)
        })
    }
}

fn native_displays(target: &Ax, window: &Ax, until: Instant) -> Option<Vec<(Ax, State<Ax>)>> {
    let parent = target.read_until(until, |el| unsafe { copy_element_attr(el, "AXParent") })?;
    let role = parent.read_until(until, |el| unsafe { copy_string_attr(el, "AXRole") })?;
    if !matches!(role.as_str(), "AXGroup" | "AXWindow" | "AXSheet") {
        return None;
    }
    let children = parent.read_until(until, |el| unsafe {
        Some(copy_children_limited(el, MAX_CHILDREN))
    })?;
    if !children.contains(target) {
        return None;
    }
    Some(
        children
            .into_iter()
            .filter_map(|peer| {
                if peer == *target
                    || peer.read_until(until, |el| unsafe { copy_string_attr(el, "AXRole") })?
                        != "AXStaticText"
                {
                    return None;
                }
                let state = State::read(&peer, until)?;
                (state.role == "AXStaticText" && state.window == *window && state.value.is_some())
                    .then_some((peer, state))
            })
            .take(MAX_LABELS)
            .collect(),
    )
}

impl Clicked {
    /// A page change can only rule out a suspected no-op. A covered Chromium
    /// window also flushes pending AX updates during the page read, so read
    /// the retained control again afterwards.
    pub(super) fn observe(
        mut self,
        probe: Option<PressProbe>,
        page: Option<PageProbe>,
        wait: &AxWait<'_>,
        pressed_at: Instant,
        allow_wait: bool,
    ) -> Self {
        if self.unadvertised || self.sent.record.effect == ActionEffect::Confirmed {
            return self;
        }
        if let Some(page) = page {
            if let Some(change) = probe
                .as_ref()
                .and_then(|p| p.changed(Dispatch::current().limit(Instant::now() + AFTER)))
            {
                self.sent = change.confirm(self.sent);
                return self;
            }
            self.page = page.settle(wait, pressed_at);
        }
        let Some(probe) = probe else { return self };
        let budget = if allow_wait && probe.web_pid.is_some() {
            WEB_AFTER.saturating_sub(pressed_at.elapsed())
        } else {
            AFTER
        };
        let change = wait.element_readback(
            budget.max(AFTER),
            allow_wait && !budget.is_zero(),
            |until, last| {
                // A large window may have no digest, or its animation may
                // have ended the page watch before a silent label update.
                // Ask covered Chromium to publish once at the final read.
                if let Some(pid) = probe.web_pid.filter(|_| last) {
                    unsafe {
                        crate::ax::enablement::flush_pending_web_updates_within(
                            pid,
                            *probe.before.window,
                            Some(until),
                        );
                    }
                }
                probe.changed(until)
            },
        );
        if let Some(change) = change {
            self.sent = change.confirm(self.sent);
        }
        self
    }
}
