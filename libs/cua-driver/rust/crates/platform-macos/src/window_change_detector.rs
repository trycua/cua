// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window receipts and focus protection for macOS. The authorized
//! window list supplies titles and identities. AX and NSWorkspace
//! notifications cover late changes after an immediate comparison.
//! Only full pacing waits for further events and a final deadline read.
//!
//! The wildcard guard can outlive a response. It retains no desktop
//! lane, window title or background reader. A caller-scoped cursor in
//! the registry selects a late event before the next action starts.

use std::collections::HashSet;
#[cfg(test)]
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cua_driver_core::{
    desktop_state::{desktop, Dispatch, Window},
    protocol::ToolResult,
    window_observation::{window_change_timeout, MacReport},
};

use crate::apps;
use crate::focus_steal;
use crate::windows::{self, WindowInfo};
use cua_driver_core::desktop_state::SuppressionLease;

/// One window that appeared between `snapshot()` and `detect()`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WindowEvent {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
}

impl From<&WindowInfo> for WindowEvent {
    fn from(w: &WindowInfo) -> Self {
        Self {
            window_id: w.window_id,
            pid: w.pid,
            app_name: w.app_name.clone(),
            title: w.title.clone(),
        }
    }
}

/// Choose the report at capture time. A deferred call never has a
/// baseline, even when its receipt is finished on another worker.
pub struct Snapshot {
    timeout: Duration,
    plan: MacReport,
    window_ids: HashSet<u32>,
    front_pid: Option<i32>,
    lease: Option<SuppressionLease>,
    /// A change from the same caller and process after the previous action
    /// had returned; reported on this action's result.
    earlier: Vec<WindowEvent>,
}

/// Result of `detect()` — what changed during the action window.
#[derive(Debug, Clone)]
pub struct Changes {
    pub new_windows: Vec<WindowEvent>,
    pub foreground_changed: bool,
    /// Open notices newer than the previous action’s final window read.
    pub earlier_new_windows: Vec<WindowEvent>,
    /// The previous action made another app frontmost after it returned.
    pub earlier_foreground_changed: bool,
    /// A synchronous window comparison ran. If false, an empty list
    /// conveys no information about what opened.
    pub polled: bool,
    /// The caller explicitly skipped the synchronous report.
    pub deferred: bool,
}

impl Changes {
    pub fn no_change() -> Self {
        Self {
            new_windows: Vec::new(),
            foreground_changed: false,
            earlier_new_windows: Vec::new(),
            earlier_foreground_changed: false,
            polled: true,
            deferred: false,
        }
    }

    pub fn not_polled() -> Self {
        Self {
            polled: false,
            ..Self::no_change()
        }
    }

    /// Only the event subscription and applicable suppression lease remain.
    pub fn deferred() -> Self {
        Self {
            deferred: true,
            ..Self::not_polled()
        }
    }

    /// Keep text and structured receipts in sync. A tool without an
    /// existing payload still returns text alone on a quiet desktop.
    pub(crate) fn result(
        &self,
        mut detail: String,
        mut structured: serde_json::Value,
    ) -> ToolResult {
        detail.push_str(&self.result_suffix());
        self.add_window_identity(&mut structured);
        let result = ToolResult::text(detail);
        if structured.is_null() {
            result
        } else {
            result.with_structured(structured)
        }
    }

    /// Keep a matching late event separate from this action's evidence.
    pub fn add_window_identity(&self, structured: &mut serde_json::Value) {
        for (key, windows) in [
            ("new_windows", &self.new_windows),
            ("earlier_new_windows", &self.earlier_new_windows),
        ] {
            if !windows.is_empty() {
                structured[key] = windows
                    .iter()
                    .map(|w| {
                        serde_json::json!({
                            "window_id": w.window_id,
                            "pid": w.pid,
                            "title": w.title,
                        })
                    })
                    .collect();
            }
        }
    }

    /// True when we found evidence that the action triggered a cross-app
    /// side-effect that required (or would have required) a foreground
    /// restore. Matches Swift's `Changes.needsRestore`.
    pub fn needs_restore(&self) -> bool {
        self.foreground_changed || !self.new_windows.is_empty()
    }

    /// One-liner summary to append to a tool result, or empty string
    /// when nothing interesting happened.
    ///
    /// Current changes keep the Swift receipt format. A late notice
    /// names its time relative to the previous action, without claiming
    /// that either action opened the window.
    pub fn result_suffix(&self) -> String {
        let mut suffix = String::new();
        if !self.earlier_new_windows.is_empty() {
            suffix.push_str(&format!(
                "\n\n🪟 New window(s) observed since the previous action: {}.",
                window_summaries(&self.earlier_new_windows)
            ));
        } else if self.earlier_foreground_changed {
            suffix.push_str(
                "\n\n🔀 After the previous action returned, a different app became frontmost.",
            );
        }
        // run_steps keeps only the first line of a receipt. Keep the
        // previous watch's note on that line, including for a live step.
        if !suffix.is_empty() && cua_driver_core::pacing::in_batch() {
            suffix = format!(" {}", suffix.trim_start());
        }
        if self.deferred {
            suffix.push_str(DEFERRED_NOTE);
            return suffix;
        }
        if !self.needs_restore() {
            return suffix;
        }

        if !self.new_windows.is_empty() {
            suffix.push_str(&format!(
                "\n\n🪟 Action opened new window(s): {}.",
                window_summaries(&self.new_windows)
            ));
        } else {
            suffix.push_str("\n\n🔀 Action caused a different app to become frontmost.");
        }
        suffix
    }
}

/// Result suffix for an action whose caller skipped the window-change wait.
pub(crate) const DEFERRED_NOTE: &str =
    "\n\n⏭️ Window changes not observed: post_action_wait \"none\" \
     returned without waiting. A later window change may be reported on the same caller's \
     next action for that process.";

/// `App ("Title", …); Other` for a result suffix, grouped by app name.
fn window_summaries(windows: &[WindowEvent]) -> String {
    let mut by_app: std::collections::BTreeMap<&str, Vec<&str>> = std::collections::BTreeMap::new();
    for w in windows {
        by_app.entry(&w.app_name).or_default().push(&w.title);
    }
    by_app
        .into_iter()
        .map(|(app, titles)| {
            let titles: Vec<String> = titles
                .into_iter()
                .filter(|t| !t.is_empty())
                .map(|t| format!("\"{t}\""))
                .collect();
            if titles.is_empty() {
                app.to_string()
            } else {
                format!("{app} ({})", titles.join(", "))
            }
        })
        .collect::<Vec<_>>()
        .join("; ")
}

/// Returns true when a window belongs to this cua-driver process, including
/// transient UI such as the agent cursor overlay. Those windows are internal
/// implementation details rather than action-triggered application windows.
fn is_daemon_window(window: &WindowInfo) -> bool {
    window.pid == std::process::id() as i32
}

#[cfg(test)]
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(test)]
use cua_driver_core::window_observation::timeout_from;

pub struct WindowChangeDetector;

impl WindowChangeDetector {
    /// Capture the current window set + frontmost pid and arm the
    /// wildcard focus-steal suppressor. Call immediately before
    /// dispatching the action.
    ///
    /// `prior_front` is the frontmost pid the **caller** already
    /// observed — typically captured one line earlier via
    /// `apps::frontmost_pid()` for the surrounding `focus_guard`
    /// lease. We use the caller's value (not a fresh re-read) so the
    /// wildcard suppressor's `restore_to` matches what the focus-guard
    /// lease saw; a race where another app became frontmost between
    /// the caller's read and this method would otherwise leave the
    /// two leases targeting different pids.
    ///
    /// Returns `Snapshot`. Drop ends suppression (via the held
    /// `SuppressionLease`); call `Snapshot::detect()` to consume the
    /// snapshot and get a `Changes` summary.
    ///
    /// Safe to call from any thread — `CGWindowListCopyWindowInfo` is
    /// documented as thread-safe.
    pub fn snapshot(prior_front: Option<i32>) -> Snapshot {
        Self::capture(prior_front, true, None)
    }

    /// Capture the same before-state without arming reactive focus suppression.
    /// Foreground delivery owns its temporary activation and restoration, so a
    /// wildcard lease would race the target while the action is settling.
    pub fn snapshot_without_suppression(prior_front: Option<i32>) -> Snapshot {
        Self::capture(prior_front, false, None)
    }

    /// Capture the before-state and suppress cross-app activations while
    /// allowing one intentional target activation.
    ///
    /// The raw background pixel-click path needs this middle ground:
    /// focus-without-raise makes `allowed_pid` AppKit-active so its event queue
    /// accepts the click, but a link or hand-off that activates a different app
    /// must still restore the user's original foreground.
    pub fn snapshot_allowing_activation(prior_front: Option<i32>, allowed_pid: i32) -> Snapshot {
        Self::capture(prior_front, true, Some(allowed_pid))
    }

    fn capture(
        prior_front: Option<i32>,
        suppress_focus: bool,
        allowed_pid: Option<i32>,
    ) -> Snapshot {
        if cua_driver_core::desktop_state::DesktopMode::foreground() {
            let mut snapshot = Self::capture_from(HashSet::new(), None, false, None);
            if matches!(snapshot.plan, MacReport::Wait(_)) {
                snapshot.baseline(&host_windows(), None);
            }
            return snapshot;
        }
        // A new action supersedes the previous action's suppression lease.
        desktop().end_detached();
        let mut snapshot =
            Self::capture_from(HashSet::new(), prior_front, suppress_focus, allowed_pid);
        let previous = Dispatch::current().previous_open();
        if previous.is_some() || matches!(snapshot.plan, MacReport::Sample | MacReport::Wait(_)) {
            snapshot.baseline(&host_windows(), previous);
        }
        snapshot
    }

    fn capture_from(
        window_ids: HashSet<u32>,
        prior_front: Option<i32>,
        suppress_focus: bool,
        allowed_pid: Option<i32>,
    ) -> Snapshot {
        // Arm wildcard suppression — covers snapshot → detect window.
        // restore_to = caller-captured frontmost; target = wildcard
        // (any other pid). If there's no frontmost (rare — screensaver,
        // login window), we skip the lease; foreground-change tracking
        // still runs.
        let lease = prior_front.filter(|_| suppress_focus).and_then(|prior| {
            focus_steal::suppress(
                None,
                allowed_pid,
                prior,
                "window observation",
                cua_driver_core::desktop_state::UndoWatch::arm(),
                None,
            )
        });

        let timeout = window_change_timeout();
        Snapshot {
            timeout,
            plan: Dispatch::current().macos_report(timeout),
            window_ids,
            front_pid: prior_front,
            lease,
            earlier: Vec::new(),
        }
    }
}

impl Snapshot {
    fn baseline(&mut self, windows: &[WindowInfo], previous: Option<Window>) {
        if matches!(self.plan, MacReport::Sample | MacReport::Wait(_)) {
            self.window_ids.extend(windows.iter().map(|w| w.window_id));
        }
        if let Some(prev) = previous {
            self.earlier = windows
                .iter()
                .filter(|w| {
                    w.pid as u32 == prev.pid
                        && u64::from(w.window_id) == prev.id
                        && !is_daemon_window(w)
                })
                .map(WindowEvent::from)
                .collect();
        }
    }

    /// Frontmost pid at snapshot time, if any.
    pub fn front_pid(&self) -> Option<i32> {
        self.front_pid
    }

    pub fn detect(self) -> Changes {
        let (timeout, plan) = (self.timeout, self.plan);
        self.report(timeout, plan, observe_host)
    }

    #[cfg(test)]
    fn detect_bounded_with(
        self,
        timeout: Duration,
        observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
    ) -> Changes {
        self.report(timeout, Dispatch::current().macos_report(timeout), observe)
    }

    /// Keep WindowServer reads off the executor. A deferred report has no
    /// native work and can hand the lease over on this task.
    pub async fn detect_async(self) -> Changes {
        match self.plan {
            MacReport::Disabled | MacReport::Deferred => self.detect(),
            _ => cua_driver_core::desktop_state::spawn_blocking(move || self.detect())
                .await
                .unwrap_or_else(|_| Changes::not_polled()),
        }
    }

    fn report(
        mut self,
        timeout: Duration,
        report: MacReport,
        mut observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
    ) -> Changes {
        if report == MacReport::Disabled && self.earlier.is_empty() && self.lease.is_none() {
            return Changes::not_polled();
        }
        let started = Instant::now();
        let until = started + timeout;
        let mut epoch = desktop().snapshot().epoch;
        let mut result = match report {
            MacReport::Disabled => Changes::not_polled(),
            MacReport::Deferred => Changes::deferred(),
            MacReport::Sample => self
                .observe_once(&mut observe)
                .unwrap_or_else(Changes::no_change),
            MacReport::Wait(budget) => {
                let mut changes = None;
                desktop().confirm((started + budget).min(until), || {
                    epoch = desktop().snapshot().epoch;
                    changes = self.observe_once(&mut observe);
                    changes.is_some()
                });
                changes.unwrap_or_else(Changes::no_change)
            }
        };
        // Keep the event boundary from *before* a quiet read. If the read
        // reported a change, it must not appear again on the next receipt.
        if result.needs_restore() {
            epoch = desktop().snapshot().epoch;
        }
        let until = Dispatch::current().seal_window_report(epoch, until);
        if !cua_driver_core::desktop_state::DesktopMode::foreground()
            && !result.needs_restore()
            && Instant::now() < until
        {
            desktop().detach(self.lease.take(), until);
        }
        result.earlier_new_windows = self.earlier;
        result
    }

    /// One observation against the snapshot: the change it shows, if any.
    fn observe_once(
        &self,
        observe: &mut impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
    ) -> Option<Changes> {
        let (current, current_front) = observe();
        let new_windows = Self::opened(&self.window_ids, &current);
        let foreground_changed = match (self.front_pid, current_front) {
            (Some(orig), Some(cur)) => orig != cur,
            _ => false,
        };
        (!new_windows.is_empty() || foreground_changed).then(|| Changes {
            new_windows,
            foreground_changed,
            ..Changes::no_change()
        })
    }

    /// Exclude transient UI such as our cursor overlay.
    fn opened(snapshot_ids: &HashSet<u32>, current: &[WindowInfo]) -> Vec<WindowEvent> {
        current
            .iter()
            .filter(|w| !snapshot_ids.contains(&w.window_id) && !is_daemon_window(w))
            .map(WindowEvent::from)
            .collect()
    }
}

/// The host's visible layer-0 windows.
fn host_windows() -> Vec<WindowInfo> {
    windows::visible_windows_without_spaces()
}

/// Sample visible layer-0 windows and the frontmost pid.
fn observe_host() -> (Vec<WindowInfo>, Option<i32>) {
    (host_windows(), apps::frontmost_pid())
}

// ── Tests ────────────────────────────────────────────────────────────────────

/// Exercise the same policy as the adapter, without WindowServer access.
#[cfg(test)]
pub(crate) fn observe_quiet_window_list() {
    let snap = WindowChangeDetector::capture_from(HashSet::new(), Some(7), false, None);
    let _ = snap.detect_bounded_with(Duration::from_secs(1), || (Vec::new(), Some(7)));
    desktop().end_detached();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::WindowBounds;

    fn win(window_id: u32, pid: i32, app_name: &str, title: &str) -> WindowInfo {
        WindowInfo {
            window_id,
            pid,
            app_name: app_name.to_owned(),
            title: title.to_owned(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            layer: 0,
            z_index: Some(0),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
        }
    }

    /// Regression for trycua/cua#1592 Bug 2.
    #[test]
    fn diff_excludes_new_windows_owned_by_the_daemon() {
        let snap: HashSet<u32> = [1].into_iter().collect();
        let daemon_pid = std::process::id() as i32;
        let cur = vec![
            win(1, daemon_pid + 1, "Safari", "Home"),
            win(2, daemon_pid, "Cua Driver", ""),
            win(3, daemon_pid + 2, "Mail", "Inbox"),
        ];

        let opened = Snapshot::opened(&snap, &cur);

        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].window_id, 3);
        assert_eq!(opened[0].app_name, "Mail");
    }

    #[test]
    fn receipt_enriches_late_windows_without_inventing_delivery_evidence() {
        use serde_json::{json, Value};
        let mut changes = Changes::no_change();
        assert!(changes
            .result("sent".into(), Value::Null)
            .structured_content
            .is_none());
        changes
            .earlier_new_windows
            .push(WindowEvent::from(&win(9, 7, "App", "Save")));
        let result = changes.result("sent".into(), Value::Null);
        let structured = result.structured_content.unwrap();
        assert_eq!(
            structured,
            json!({"earlier_new_windows": [{"window_id":9,"pid":7,"title":"Save"}]})
        );
        let result = changes.result("sent".into(), json!({"verified":false}));
        assert_eq!(result.structured_content.unwrap()["verified"], false);
    }

    #[test]
    fn changes_result_suffix_no_change_is_empty() {
        let c = Changes::no_change();
        assert_eq!(c.result_suffix(), "");
        assert!(!c.needs_restore());
    }

    #[test]
    fn window_identity_keeps_earlier_and_current_windows_apart() {
        let changes = Changes {
            earlier_new_windows: vec![WindowEvent {
                window_id: 101,
                pid: 1001,
                app_name: "Earlier".into(),
                title: "Detached tail".into(),
            }],
            new_windows: vec![WindowEvent {
                window_id: 202,
                pid: 1002,
                app_name: "Immediate".into(),
                title: "Immediate window".into(),
            }],
            ..Changes::no_change()
        };
        let mut structured = serde_json::json!({ "effect": "unverifiable" });
        changes.add_window_identity(&mut structured);
        assert_eq!(
            structured,
            serde_json::json!({
                "effect": "unverifiable",
                "new_windows": [
                    {"window_id": 202, "pid": 1002, "title": "Immediate window"}
                ],
                "earlier_new_windows": [
                    {"window_id": 101, "pid": 1001, "title": "Detached tail"}
                ]
            })
        );

        let earlier_only = Changes {
            new_windows: Vec::new(),
            ..changes
        };
        let mut structured = serde_json::json!({});
        earlier_only.add_window_identity(&mut structured);
        assert!(structured.get("new_windows").is_none());
        assert_eq!(structured["earlier_new_windows"][0]["window_id"], 101);

        for empty in [
            Changes::no_change(),
            Changes::not_polled(),
            Changes::deferred(),
        ] {
            let mut structured = serde_json::json!({});
            empty.add_window_identity(&mut structured);
            assert_eq!(structured, serde_json::json!({}));
        }
    }

    #[test]
    fn changes_result_suffix_single_new_window_with_title() {
        let c = Changes {
            polled: true,
            new_windows: vec![WindowEvent {
                window_id: 99,
                pid: 100,
                app_name: "Chrome".into(),
                title: "New Tab".into(),
            }],
            foreground_changed: false,
            ..Changes::no_change()
        };
        assert!(c.needs_restore());
        assert_eq!(
            c.result_suffix(),
            "\n\n🪟 Action opened new window(s): Chrome (\"New Tab\")."
        );
    }

    #[test]
    fn changes_result_suffix_groups_windows_by_app() {
        let c = Changes {
            polled: true,
            new_windows: vec![
                WindowEvent {
                    window_id: 1,
                    pid: 100,
                    app_name: "Chrome".into(),
                    title: "Tab A".into(),
                },
                WindowEvent {
                    window_id: 2,
                    pid: 100,
                    app_name: "Chrome".into(),
                    title: "Tab B".into(),
                },
                WindowEvent {
                    window_id: 3,
                    pid: 101,
                    app_name: "Mail".into(),
                    title: "".into(),
                },
            ],
            foreground_changed: true,
            ..Changes::no_change()
        };
        let suffix = c.result_suffix();
        // BTreeMap sort order is alphabetical by app name → Chrome before Mail.
        assert_eq!(
            suffix,
            "\n\n🪟 Action opened new window(s): Chrome (\"Tab A\", \"Tab B\"); Mail."
        );
    }

    #[test]
    fn changes_result_suffix_foreground_change_only() {
        let c = Changes {
            polled: true,
            new_windows: vec![],
            foreground_changed: true,
            ..Changes::no_change()
        };
        assert!(c.needs_restore());
        assert_eq!(
            c.result_suffix(),
            "\n\n🔀 Action caused a different app to become frontmost."
        );
    }

    #[test]
    fn changes_result_suffix_empty_title_is_dropped() {
        let c = Changes {
            polled: true,
            new_windows: vec![WindowEvent {
                window_id: 1,
                pid: 100,
                app_name: "Finder".into(),
                title: "".into(),
            }],
            foreground_changed: false,
            ..Changes::no_change()
        };
        // No title → just the app name, no parentheses.
        assert_eq!(
            c.result_suffix(),
            "\n\n🪟 Action opened new window(s): Finder."
        );
    }

    #[test]
    fn host_bounds_unset_keep_macos_defaults() {
        let b = timeout_from(None);
        assert_eq!(b, Duration::from_millis(1000));
        assert!(!b.is_zero());
    }

    #[test]
    fn host_bounds_valid_values_are_honored() {
        let b = timeout_from(Some("200"));
        assert_eq!(b, Duration::from_millis(200));
    }

    #[test]
    fn host_bounds_zero_timeout_skips_observation() {
        let b = timeout_from(Some("0"));
        assert!(b.is_zero());
    }

    #[test]
    fn host_bounds_invalid_values_keep_macos_defaults() {
        for raw in ["", "abc", "-5", "2.5", "99999999999999999999"] {
            let b = timeout_from(Some(raw));
            assert_eq!(b, Duration::from_millis(1000), "timeout for {raw:?}");
        }
    }

    #[test]
    fn host_bounds_too_large_values_are_clamped() {
        use cua_driver_core::window_observation::MAX_WINDOW_CHANGE_TIMEOUT;
        let b = timeout_from(Some("3600000"));
        assert_eq!(b, MAX_WINDOW_CHANGE_TIMEOUT);
    }

    /// A zero timeout returns immediately with no change instead of
    /// sleeping a poll interval, and never observes the host again.
    #[test]
    fn zero_timeout_detect_returns_without_polling() {
        let snap = WindowChangeDetector::capture_from(HashSet::new(), None, false, None);
        let started = Instant::now();
        let changes = snap.detect_bounded_with(timeout_from(Some("0")), || {
            panic!("a zero timeout must not observe the host")
        });
        assert!(started.elapsed() < Duration::from_millis(25));
        assert!(!changes.polled);
        assert!(!changes.needs_restore());
        assert_eq!(changes.result_suffix(), "");
    }

    /// The other half of the pair above: a poll that ran is `polled` whether
    /// or not anything opened before its deadline, so a skipped poll never
    /// reads as a quiet one.
    #[test]
    fn a_poll_that_ran_is_polled_even_when_it_times_out() {
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let mut observations = 0;
        let _serial = lock(&TAIL_TEST_LOCK);
        let changes = snap.report(
            timeout_from(Some("30")),
            MacReport::Wait(Duration::from_millis(30)),
            || {
                observations += 1;
                (vec![win(1, 7, "App", "Main")], Some(7))
            },
        );
        assert!(changes.polled);
        assert!(observations >= 2);
        assert!(changes.new_windows.is_empty());
        assert!(!changes.foreground_changed);
    }

    /// A poll reports a newly opened window and a foreground change as soon
    /// as it observes them.
    #[test]
    fn a_poll_reports_new_windows_and_foreground_changes() {
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes = snap.detect_bounded_with(timeout_from(Some("1000")), || {
            (
                vec![win(1, 7, "App", "Main"), win(2, 8, "Other", "Popup")],
                Some(8),
            )
        });
        assert!(changes.polled);
        assert!(changes.foreground_changed);
        assert_eq!(
            changes
                .new_windows
                .iter()
                .map(|w| w.window_id)
                .collect::<Vec<_>>(),
            vec![2]
        );
    }

    /// Regression: the snapshot must store the caller's captured front pid
    /// verbatim (rather than re-reading it inside the function and racing
    /// with concurrent activations).
    #[test]
    fn snapshot_stores_caller_prior_front() {
        // Use an obviously bogus pid so we'd notice if the impl silently
        // fell back to a live frontmost read.
        let bogus_prior = Some(424242_i32);
        let snap = WindowChangeDetector::capture_from(HashSet::new(), bogus_prior, false, None);
        assert_eq!(snap.front_pid(), bogus_prior);

        let snap_none = WindowChangeDetector::capture_from(HashSet::new(), None, true, None);
        assert_eq!(snap_none.front_pid(), None);
        assert!(snap_none.lease.is_none(), "no frontmost pid means no lease");
    }

    /// The tail state is process-wide; tests that touch it run one at a time.
    static TAIL_TEST_LOCK: Mutex<()> = Mutex::new(());

    #[tokio::test]
    async fn quiet_actions_compare_once_and_detach_without_waiting() {
        use cua_driver_core::pacing::{scope, StepPacing};
        for step in [StepPacing::Single, StepPacing::Batched] {
            scope(step, async {
                let _serial = lock(&TAIL_TEST_LOCK);
                desktop().end_detached();
                let mut reads = 0;
                let snap =
                    WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
                let changes = snap.detect_bounded_with(Duration::from_secs(3), || {
                    reads += 1;
                    (vec![win(1, 7, "App", "Main")], Some(7))
                });
                assert_eq!(reads, 1, "a quiet report must not wait for a second read");
                assert!(changes.polled && !changes.needs_restore());
                assert!(desktop().has_detached());
                desktop().end_detached();
            })
            .await;
        }
    }

    #[tokio::test]
    async fn a_live_observer_can_skip_both_comparisons() {
        let snap = cua_driver_core::window_observation::with_observer(async {
            WindowChangeDetector::capture_from(HashSet::new(), Some(7), false, None)
        })
        .await;
        // Finish outside the observer scope. A fresh dispatch would sample
        // every visible window against the intentionally empty baseline.
        let _serial = lock(&TAIL_TEST_LOCK);
        let changes = snap.detect();
        assert!(changes.deferred && !changes.polled);
        assert!(desktop().has_detached());
        desktop().end_detached();
    }

    #[test]
    fn an_opted_in_wait_wakes_on_a_native_notification() {
        let _serial = lock(&TAIL_TEST_LOCK);
        desktop().end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let mut reads = 0;
        let budget = Duration::from_secs(2);
        let started = Instant::now();
        let changes = snap.report(Duration::from_secs(3), MacReport::Wait(budget), || {
            reads += 1;
            let mut windows = vec![win(1, 7, "App", "Main")];
            if reads == 1 {
                desktop().publish(cua_driver_core::desktop_state::Event::Modal(Window {
                    pid: 7,
                    id: 2,
                }));
            } else {
                windows.push(win(2, 7, "App", "Sheet"));
            }
            (windows, Some(7))
        });
        assert_eq!(changes.new_windows.len(), 1);
        assert!(started.elapsed() < budget);
        assert!(!desktop().has_detached());
    }

    /// `post_action_wait: "none"` (a zero report window) returns at once
    /// without observing, says so, and hands the whole deadline to the
    /// detached watch, which still records a late window.
    #[test]
    fn a_skipped_wait_returns_at_once_and_watches_detached() {
        let _serial = lock(&TAIL_TEST_LOCK);
        desktop().end_detached();
        let opened = cua_driver_core::desktop_state::Event::Open(Window { pid: 7, id: 2 });
        let epoch = desktop().snapshot().epoch;
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let started = Instant::now();
        let changes = snap.report(timeout_from(Some("2000")), MacReport::Deferred, || {
            panic!("a skipped wait must not read the window list")
        });
        let elapsed = started.elapsed();
        assert!(changes.deferred && !changes.polled);
        assert!(!changes.needs_restore());
        assert!(
            elapsed < Duration::from_millis(100),
            "returned after {elapsed:?}"
        );
        assert_eq!(changes.result_suffix(), DEFERRED_NOTE);
        assert!(desktop().has_detached());
        desktop().publish(opened);
        assert_eq!(
            desktop().change_since(epoch, Instant::now(), 7),
            Some(opened)
        );
        desktop().end_detached();
    }

    /// The desktop lane is held through the action and its report window,
    /// never through the detached supervision: once the action's call ends,
    /// the next desktop action is admitted while the first action's watch and
    /// focus-steal lease are still running (trycua/cua#4771).
    #[test]
    fn the_desktop_lane_is_free_while_the_detached_watch_runs() {
        use cua_driver_core::tool::DesktopCall;
        let _serial = lock(&TAIL_TEST_LOCK);
        desktop().end_detached();
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let call = DesktopCall::acquire().await.expect("desktop lane");
            let started = Instant::now();
            let changes = call
                .scope(async {
                    // Captured inside the action, as an adapter captures it.
                    let snap = WindowChangeDetector::capture_from(
                        HashSet::from([1]),
                        Some(7),
                        false,
                        None,
                    );
                    snap.detect_bounded_with(timeout_from(Some("10000")), || {
                        (vec![win(1, 7, "App", "Main")], Some(7))
                    })
                })
                .await;
            drop(call);
            assert!(changes.polled && !changes.needs_restore());
            assert!(desktop().has_detached(), "the remainder runs detached");
            let next = tokio::time::timeout(Duration::from_secs(5), DesktopCall::acquire())
                .await
                .expect("the next desktop action waited for the detached watch")
                .expect("desktop lane");
            assert!(
                desktop().has_detached(),
                "the next action was admitted only after the detached watch ended"
            );
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "admitted after {:?}",
                started.elapsed()
            );
            drop(next);
        });
        desktop().end_detached();
    }

    /// A deadline inside the report window behaves as before: no tail.
    #[test]
    fn a_short_deadline_leaves_no_detached_tail() {
        let _serial = lock(&TAIL_TEST_LOCK);
        desktop().end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes = snap.report(
            timeout_from(Some("40")),
            MacReport::Wait(Duration::from_millis(40)),
            || (vec![win(1, 7, "App", "Main")], Some(7)),
        );
        assert!(!changes.needs_restore());
        assert!(!desktop().has_detached());
    }

    /// A window that opens after the result returned is reported on the next
    /// action's result, then not again.
    #[test]
    fn a_late_window_is_reported_on_the_next_result() {
        let _serial = lock(&TAIL_TEST_LOCK);
        desktop().end_detached();
        use cua_driver_core::desktop_state::Event;
        let first = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None)
            .detect_bounded_with(timeout_from(Some("3000")), || {
                (vec![win(1, 7, "App", "Main")], Some(7))
            });
        assert!(!first.needs_restore());
        let epoch = desktop().snapshot().epoch;
        desktop().publish(Event::Open(Window { pid: 7, id: 2 }));
        let seen = desktop().change_since(epoch, Instant::now(), 7);
        let Some(Event::Open(window)) = seen else {
            panic!("missing late event")
        };
        let visible = vec![win(1, 7, "App", "Main"), win(2, 7, "App", "Save")];
        let mut next = WindowChangeDetector::capture_from(HashSet::new(), Some(7), false, None);
        next.baseline(&visible, Some(window));
        desktop().end_detached();
        let second = next.detect_bounded_with(timeout_from(Some("0")), || {
            panic!("a zero timeout must not observe the host")
        });
        assert_eq!(
            second.result_suffix(),
            "\n\n🪟 New window(s) observed since the previous action: App (\"Save\")."
        );
        assert!(!second.needs_restore());
        assert!(desktop()
            .change_since(desktop().snapshot().epoch, Instant::now(), 7)
            .is_none());
        let reused = Window { pid: 8, id: 2 };
        let mut next = WindowChangeDetector::capture_from(HashSet::new(), Some(7), false, None);
        next.baseline(&visible, Some(reused));
        assert!(next.earlier.is_empty());
    }

    /// The next action ends the previous tail before it acts, so a lingering
    /// wildcard lease cannot revert an activation the driver asked for.
    #[test]
    fn end_detached_stops_the_detached_observation() {
        let _serial = lock(&TAIL_TEST_LOCK);
        desktop().end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let _ = snap.detect_bounded_with(timeout_from(Some("3000")), || {
            (vec![win(1, 7, "App", "Main")], Some(7))
        });
        assert!(desktop().has_detached());
        desktop().end_detached();
        assert!(!desktop().has_detached());
    }
}
