// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether a background press changed the web page it landed on.
//!
//! An AX press on web content returns success whatever the page does with it:
//! Chromium and WebKit turn it into a click event and report nothing back.
//! The page can ignore that click. A control that checks
//! `document.hasFocus()` sees an unfocused document while the browser is in
//! the background, so the press does nothing, and only
//! `delivery_mode:"foreground"` gets through (#4243).
//!
//! [`PageProbe`] reads the accessibility subtree of the browser window before
//! the press and again for a short settle window after it. The whole window is
//! read, not only the page, so a press that opens a tab or a download bubble
//! counts as a change. A window that reads the same for the whole settle
//! window is the evidence for a suspected no-op. Anything the probe cannot
//! read completely is `Unknown`, never a no-op.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use crate::events::AxWait;
use cua_driver_core::desktop_state::Dispatch;

use super::batch::{NodeAttr, NodeAttributes, PAGE_ATTRS};
use super::bindings::Ax;
use super::menu_reads::{children_read_for, is_native_menu_subtree_root, may_read_children};

/// How long after the press the page may take to show its change. A press the
/// page handled showed up in the tree within about 100 ms on Chrome.
pub(crate) const SETTLE: Duration = Duration::from_millis(500);
/// A window bigger than this reads as `Unknown`: no no-op claim on a window
/// the probe did not read whole.
const MAX_NODES: usize = 4_000;
/// Time budget for one read of the window.
const READ_BUDGET: Duration = Duration::from_millis(250);
const MESSAGING_TIMEOUT_SECONDS: f32 = 0.25;

/// What the page did after the press.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PageChange {
    Changed,
    Unchanged,
    /// The page could not be read completely, before or after.
    Unknown,
}

/// The window of a web element, read just before a press.
pub(crate) struct PageProbe {
    pid: i32,
    window: Ax,
    before: u64,
}

impl PageProbe {
    /// Reuse the web window found by the sheet guard. A text press only
    /// moves focus, which the digest deliberately excludes.
    pub(crate) fn before_press(pid: i32, role: &str, window: Ax) -> Option<Self> {
        if matches!(
            role,
            "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
        ) {
            return None;
        }
        let before = unsafe { read_window(pid, &window)? };
        Some(Self {
            pid,
            window,
            before,
        })
    }

    /// Watch the window until it changes or `SETTLE` after `pressed_at` runs
    /// out.
    pub(crate) fn settle(&self, wait: &AxWait<'_>, pressed_at: Instant) -> PageChange {
        let settle = pressed_at + SETTLE;
        let until = Dispatch::current().limit(settle);
        let outcome = watch(
            wait,
            self.before,
            until.saturating_duration_since(Instant::now()),
            || unsafe { read_window(self.pid, &self.window) },
        );
        if outcome == PageChange::Unchanged && until < settle {
            PageChange::Unknown
        } else {
            outcome
        }
    }
}

/// Read until the page differs from `before` or `limit` runs out.
/// A read that fails makes the outcome `Unknown`.
fn watch(
    wait: &AxWait<'_>,
    before: u64,
    limit: Duration,
    mut read: impl FnMut() -> Option<u64>,
) -> PageChange {
    wait.readback(limit, |_| match read() {
        None => Some(PageChange::Unknown),
        Some(now) => (now != before).then_some(PageChange::Changed),
    })
    .unwrap_or(PageChange::Unchanged)
}

/// The state of one node the digest covers. Focus is left out: the press
/// itself can move it without the page doing anything. Labels and geometry
/// are read only inside the page, plus the window title: the browser's own
/// chrome rewrites labels on its own (a tab's memory figure). Values are read
/// everywhere, so a navigation shows as soon as the address bar changes, and a
/// new tab or a download bubble shows as a structural change.
#[derive(Hash)]
struct NodeFacts {
    role: Option<String>,
    subrole: Option<String>,
    value: Option<String>,
    enabled: Option<bool>,
    selected: Option<bool>,
    children: usize,
    text: Option<NodeText>,
}

#[derive(Hash)]
struct NodeText {
    title: Option<String>,
    description: Option<String>,
    frame: Option<[u64; 4]>,
}

/// The attributes the digest reads on a browser chrome node.
const CHROME_ATTRS: [NodeAttr; 6] = [
    NodeAttr::Role,
    NodeAttr::Subrole,
    NodeAttr::Value,
    NodeAttr::Enabled,
    NodeAttr::Selected,
    NodeAttr::Children,
];

/// One digest of the subtree under `window`, or `None` when the read did not
/// cover every node within the budget.
unsafe fn read_window(pid: i32, window: &Ax) -> Option<u64> {
    super::responsiveness::install_default_messaging_timeout();
    // A hidden or covered Chromium window holds back its page changes until it
    // is asked something; ask first so the read sees the page as it is now.
    super::enablement::flush_pending_web_updates(pid, **window);
    let started = Instant::now();
    let mut hasher = DefaultHasher::new();
    // (node, parent_in_page, parent_in_native_menu)
    let mut stack = vec![(window.clone(), false, false)];
    let mut visited = 0usize;
    while let Some((node, parent_in_page, parent_in_native_menu)) = stack.pop() {
        visited += 1;
        if visited > MAX_NODES || started.elapsed() > READ_BUDGET {
            return None;
        }
        let attrs = NodeAttributes::for_page(
            &node,
            children_read_for(parent_in_native_menu),
            MESSAGING_TIMEOUT_SECONDS,
        )?;
        let role = attrs.string(NodeAttr::Role);
        // Compute in_page BEFORE the menu-read decision: ARIA menuitem
        // elements inside web content must always have their children read.
        let in_page = parent_in_page || role.as_deref() == Some("AXWebArea");
        // Sticky: once inside a native menu, stay there even through
        // intermediate AXGroup/AXScrollArea wrappers.
        let in_native_menu = !in_page
            && (parent_in_native_menu || role.as_deref().is_some_and(is_native_menu_subtree_root));
        let is_window = visited == 1;
        let digested: &[NodeAttr] = if in_page { &PAGE_ATTRS } else { &CHROME_ATTRS };
        if digested.iter().any(|&attr| attrs.read_failed(attr))
            || (is_window && attrs.read_failed(NodeAttr::Title))
        {
            return None;
        }
        let title = if is_window || in_page {
            attrs.string(NodeAttr::Title)
        } else {
            None
        };
        if is_window {
            title.hash(&mut hasher);
        }
        let selected = attrs.bool(NodeAttr::Selected);
        // In web content, always read children (ARIA menus are safe).
        let reads_children = in_page
            || may_read_children(
                role.as_deref().unwrap_or_default(),
                selected,
                attrs.screen_rect().is_some(),
            );

        let children = if reads_children {
            attrs.children_of().ok()?
        } else {
            Vec::new()
        };
        NodeFacts {
            subrole: attrs.string(NodeAttr::Subrole),
            value: attrs
                .stringish(NodeAttr::Value)
                .map(|value| value.state_value),
            enabled: attrs.bool(NodeAttr::Enabled),
            selected,
            children: children.len(),
            text: in_page.then(|| NodeText {
                title,
                description: attrs.string(NodeAttr::Description),
                frame: attrs.screen_rect().map(|rect| rect.map(f64::to_bits)),
            }),
            role,
        }
        .hash(&mut hasher);
        drop(attrs);
        for child in children.into_iter().rev() {
            stack.push((child, in_page, in_native_menu));
        }
    }
    Some(hasher.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Scripted reads, then the page as it was.
    fn run(limit: Duration, reads: &[Option<u64>]) -> (PageChange, usize) {
        let signals = crate::events::AxSignals::new();
        let wait = signals.arm(42, &[crate::events::AxSignal::ValueChanged]);
        let mut count = 0;
        let outcome = watch(&wait, 7, limit, || {
            count += 1;
            if count < reads.len() {
                signals.notify(42, crate::events::AxSignal::ValueChanged);
            }
            reads.get(count - 1).copied().unwrap_or(Some(7))
        });
        (outcome, count)
    }

    #[test]
    fn a_page_that_never_changes_is_unchanged_after_the_settle_window() {
        assert_eq!(run(Duration::ZERO, &[]), (PageChange::Unchanged, 1));
        let (outcome, reads) = run(Duration::from_millis(30), &[]);
        assert_eq!(outcome, PageChange::Unchanged);
        assert_eq!(
            reads, 2,
            "only the initial and final reads without a notice"
        );
    }

    #[test]
    fn a_change_ends_the_watch_at_once() {
        assert_eq!(run(SETTLE, &[Some(7), Some(9)]), (PageChange::Changed, 2));
    }

    #[test]
    fn a_failed_read_is_unknown_never_a_noop() {
        assert_eq!(run(SETTLE, &[Some(7), None]), (PageChange::Unknown, 2));
    }

    #[test]
    fn the_digest_covers_the_state_a_handled_press_changes() {
        fn digest(facts: NodeFacts) -> u64 {
            let mut hasher = DefaultHasher::new();
            facts.hash(&mut hasher);
            hasher.finish()
        }
        let field = |subrole: &str, value: &str| NodeFacts {
            role: Some("AXTextField".into()),
            subrole: Some(subrole.into()),
            value: Some(value.into()),
            enabled: Some(true),
            selected: Some(false),
            children: 0,
            text: Some(NodeText {
                title: None,
                description: Some("Password".into()),
                frame: Some([1.0f64, 2.0, 3.0, 4.0].map(f64::to_bits)),
            }),
        };
        let masked = digest(field("AXSecureTextField", "••••"));
        assert_eq!(masked, digest(field("AXSecureTextField", "••••")));
        assert_ne!(masked, digest(field("AXSecureTextField", "•••••")));
        // A show/hide toggle swaps the secure field for a plain one.
        assert_ne!(masked, digest(field("", "••••")));

        // Browser chrome: a relabelled tab is the same node, a new tab is not.
        let tabs = |children: usize| NodeFacts {
            role: Some("AXTabGroup".into()),
            subrole: None,
            value: None,
            enabled: Some(true),
            selected: None,
            children,
            text: None,
        };
        assert_eq!(digest(tabs(2)), digest(tabs(2)));
        assert_ne!(digest(tabs(2)), digest(tabs(3)));
        // A navigation shows in the address bar before the new page loads.
        let omnibox = |url: &str| NodeFacts {
            role: Some("AXTextField".into()),
            subrole: None,
            value: Some(url.into()),
            enabled: Some(true),
            selected: None,
            children: 0,
            text: None,
        };
        assert_ne!(digest(omnibox("a.test/")), digest(omnibox("a.test/next")));
    }
}
