// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Window receipts and focus protection for macOS. The authorized
//! window list supplies titles and identities. AX and NSWorkspace
//! notifications wake the comparison, with one final read at the
//! deadline for apps that coalesce or omit a notification.
//!
//! The wildcard guard can outlive a response. It retains no desktop
//! lane, window title or background reader. A caller-scoped cursor in
//! the registry selects a late event before the next action starts.

use std::collections::HashSet;
#[cfg(test)]
use std::sync::atomic::Ordering;
#[cfg(test)]
use std::sync::Mutex;
use std::time::{Duration, Instant};

use cua_driver_core::{
    desktop_state::{desktop, Dispatch, Window},
    window_observation::WindowObservationBounds,
};

use crate::apps;
use crate::focus_arbiter;
use crate::focus_steal::{self, SuppressionLease};
use crate::windows::{self, WindowInfo};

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

/// State captured immediately before the action fires.
///
/// Holds:
/// - `window_ids` — the set of visible layer-0 window IDs at snapshot
///   time. `detect()` diffs against this.
/// - `front_pid` — the OS frontmost pid at snapshot time. `detect()`
///   reports whether a *different* pid became frontmost. The wildcard
///   suppressor in `focus_steal` will normally restore the original
///   front before `detect()`'s poll loop observes the change, so this
///   field is best-effort.
/// - `_lease` — the wildcard suppression lease. Dropping the snapshot
///   ends suppression. Held inside `Option` so `detect()` can take it
///   and drop early.
pub struct Snapshot {
    window_ids: HashSet<u32>,
    front_pid: Option<i32>,
    _lease: Option<SuppressionLease>,
    /// A change from the same caller and process after the previous action
    /// had returned; reported on this action's result.
    earlier: Vec<WindowEvent>,
}

/// Result of `detect()` — what changed during the action window.
#[derive(Debug, Clone)]
pub struct Changes {
    pub new_windows: Vec<WindowEvent>,
    pub foreground_changed: bool,
    /// Windows the previous action opened after its result had returned.
    pub earlier_new_windows: Vec<WindowEvent>,
    /// The previous action made another app frontmost after it returned.
    pub earlier_foreground_changed: bool,
    /// Whether the post-action window poll ran. `false` when the host bound
    /// skipped it or the poll task was lost: an empty `new_windows` then means
    /// nothing was watched, not that nothing opened.
    pub polled: bool,
    /// The caller passed `post_action_wait: "none"`: the result did not wait
    /// for a change, and the watch runs detached (see
    /// [`cua_driver_core::post_action_wait`]). The result says so instead of
    /// reporting "no change".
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

    /// The result returned without waiting for a change; the watch went on
    /// detached.
    pub fn deferred() -> Self {
        Self {
            deferred: true,
            ..Self::not_polled()
        }
    }

    /// Add opened-window identity to an action's structured result:
    /// `new_windows` for windows this action opened (the Linux result's
    /// shape) and `earlier_new_windows` for those the previous action's
    /// detached tail saw. Empty lists are omitted.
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
    /// Format mirrors Swift `WindowChangeDetector.Changes.resultSuffix`
    /// **verbatim** so MCP callers that key off the suffix wording
    /// don't need a per-binary special case.
    pub fn result_suffix(&self) -> String {
        let mut suffix = String::new();
        if !self.earlier_new_windows.is_empty() {
            suffix.push_str(&format!(
                "\n\n🪟 After the previous action returned, it opened new window(s): {}.",
                window_summaries(&self.earlier_new_windows)
            ));
        } else if self.earlier_foreground_changed {
            suffix.push_str(
                "\n\n🔀 After the previous action returned, a different app became frontmost.",
            );
        }
        // run_steps keeps only the first line of a receipt. Keep the
        // previous watch's note on that line, including for a live step.
        if !suffix.is_empty() && cua_driver_core::step_pacing::in_batch() {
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
     returned without waiting. A new window or foreground change seen afterwards is reported \
     on the next action's result.";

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

/// Default observation deadline. New windows triggered by a click
/// typically appear within ~200ms on macOS; 1.0s gives the wildcard
/// suppressor time to fire and settle.
const DEFAULT_TIMEOUT: Duration = Duration::from_millis(1000);

/// Default inter-poll interval.
const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(25);

/// The report is capped separately from the native guard. The batch
/// cap must still cover an AppKit menu posted on a later run-loop turn.
const REPORT_WINDOW: Duration = Duration::from_millis(95);

#[cfg(test)]
fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Resolve the post-action observation bounds from raw host values against
/// the macOS defaults. Pure; `cua_driver_core::window_observation` owns the
/// parsing and clamping rules shared with the Linux adapter.
#[cfg(test)]
fn observation_bounds_from(
    timeout_raw: Option<&str>,
    poll_raw: Option<&str>,
) -> WindowObservationBounds {
    WindowObservationBounds::from_raw(
        timeout_raw,
        poll_raw,
        DEFAULT_TIMEOUT,
        DEFAULT_POLL_INTERVAL,
    )
}

/// Post-action observation bounds chosen by the embedding host through
/// `CUA_DRIVER_WINDOW_CHANGE_TIMEOUT_MS` / `CUA_DRIVER_WINDOW_CHANGE_POLL_MS`
/// on the daemon environment; `DEFAULT_TIMEOUT` / `DEFAULT_POLL_INTERVAL`
/// when unset or unparsable.
pub(crate) fn host_observation_bounds() -> WindowObservationBounds {
    WindowObservationBounds::from_env(DEFAULT_TIMEOUT, DEFAULT_POLL_INTERVAL)
}

/// Public API. Mirrors Swift `enum WindowChangeDetector` — no state of
/// its own; all state lives inside the returned `Snapshot`.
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
        // A new action supersedes the previous action's detached observation.
        focus_arbiter::end_detached();
        Self::from_visible(
            &host_windows(),
            Dispatch::current().previous_open(),
            prior_front,
            suppress_focus,
            allowed_pid,
        )
    }

    fn from_visible(
        windows: &[WindowInfo],
        previous: Option<Window>,
        prior_front: Option<i32>,
        suppress_focus: bool,
        allowed_pid: Option<i32>,
    ) -> Snapshot {
        let ids = windows.iter().map(|w| w.window_id).collect();
        let mut snapshot = Self::capture_from(ids, prior_front, suppress_focus, allowed_pid);
        if let Some(prev) = previous {
            snapshot.earlier = windows
                .iter()
                .filter(|w| {
                    w.pid as u32 == prev.pid
                        && u64::from(w.window_id) == prev.id
                        && !is_daemon_window(w)
                })
                .map(WindowEvent::from)
                .collect();
        }
        snapshot
    }

    /// `capture` over an already-read window set.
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
        let lease = prior_front
            .filter(|_| suppress_focus)
            .map(|restore_to| match allowed_pid {
                Some(pid) => focus_steal::begin_suppression_allowing(
                    pid,
                    restore_to,
                    "WindowChangeDetector.snapshot_allowing_activation",
                ),
                None => focus_steal::begin_suppression(
                    None, // wildcard
                    restore_to,
                    "WindowChangeDetector.snapshot",
                ),
            });

        Snapshot {
            window_ids,
            front_pid: prior_front,
            _lease: lease,
            earlier: Vec::new(),
        }
    }
}

impl Snapshot {
    /// Frontmost pid at snapshot time, if any.
    pub fn front_pid(&self) -> Option<i32> {
        self.front_pid
    }

    /// Return an observation of new windows and foreground changes.
    pub fn detect(self) -> Changes {
        self.detect_bounded(host_observation_bounds())
    }

    /// `detect()` with explicit bounds. A zero timeout drops the snapshot
    /// (and its wildcard suppression lease) immediately without reading
    /// the window list again.
    pub(crate) fn detect_bounded(self, bounds: WindowObservationBounds) -> Changes {
        self.detect_bounded_with(bounds, observe_host)
    }

    /// `detect_bounded` over an explicit observer of the current layer-0
    /// windows and frontmost pid.
    fn detect_bounded_with(
        self,
        bounds: WindowObservationBounds,
        observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>) + Send + 'static,
    ) -> Changes {
        let plan = Dispatch::current().plan(bounds, REPORT_WINDOW);
        self.detect_bounded_reporting(plan.bounds, plan.report, observe)
    }

    /// [`detect_bounded_with`](Self::detect_bounded_with) with an explicit
    /// report window: how long the result waits for a change before the rest
    /// of the deadline runs detached.
    fn detect_bounded_reporting(
        self,
        bounds: WindowObservationBounds,
        report_window: Duration,
        observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>) + Send + 'static,
    ) -> Changes {
        self.detect_bounded_until(bounds, report_window, observe, || false)
    }

    /// [`detect_bounded_reporting`](Self::detect_bounded_reporting) that also
    /// ends the report window when the action's own effect has settled.
    ///
    /// `settled` lets the action end the report window early: once it returns
    /// true with no window or foreground change seen, the result returns and
    /// the rest of the deadline runs detached exactly as after a quiet report
    /// window. It never extends the wait, and it is not consulted by the
    /// detached tail, so the focus-steal lease's lifetime is unchanged.
    fn detect_bounded_until(
        mut self,
        bounds: WindowObservationBounds,
        report_window: Duration,
        observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>) + Send + 'static,
        mut settled: impl FnMut() -> bool,
    ) -> Changes {
        let started = Instant::now();
        let until = started + bounds.timeout;
        let mut result = if bounds.skips_observation() {
            Changes::not_polled()
        } else if report_window.is_zero() {
            Changes::deferred()
        } else {
            let mut observe = observe;
            let mut changes = None;
            desktop().confirm((started + report_window).min(until), || {
                changes = self.observe_once(&mut observe);
                changes.is_some() || settled()
            });
            changes.unwrap_or_else(Changes::no_change)
        };
        if !result.needs_restore() && Instant::now() < until {
            focus_arbiter::detach(self._lease.take(), until);
        }
        result.earlier_new_windows = self.earlier;
        result
    }

    /// Keep WindowServer reads off the async executor.
    pub async fn detect_async(self) -> Changes {
        self.detect_async_until(|| false).await
    }

    /// [`detect_async`](Self::detect_async) whose result returns as soon as
    /// `settled` reports the action's own effect complete, instead of waiting
    /// out the report window. A window or foreground change seen first is
    /// still reported, and the detached remainder (and its lease) runs to the
    /// same deadline. `settled` runs on the blocking poll thread.
    pub async fn detect_async_until(
        self,
        settled: impl FnMut() -> bool + Send + 'static,
    ) -> Changes {
        let plan = Dispatch::current().plan(host_observation_bounds(), REPORT_WINDOW);
        // Move the Snapshot (and its embedded lease) onto the blocking
        // thread; the lease's Drop runs there when detect_with returns.
        cua_driver_core::desktop_state::spawn_blocking(move || {
            self.detect_bounded_until(plan.bounds, plan.report, observe_host, settled)
        })
        .await
        .unwrap_or_else(|_| Changes::not_polled())
    }

    /// One observation against the snapshot: the change it shows, if any.
    fn observe_once(
        &self,
        observe: &mut impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
    ) -> Option<Changes> {
        let (current, current_front) = observe();
        // Keep the live detector and the pure regression tests on the same
        // diff path so daemon-window filtering cannot drift between them.
        let (new_windows, _closed) = Self::diff(&self.window_ids, &current);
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

    // ── Internal helpers — also used by unit tests so the diff logic can be
    // exercised without driving the live window enumerator. ──────────────

    /// Pure-function diff: given the snapshot's window-id set + a
    /// list of currently-visible windows, return the (opened, closed)
    /// classification. Opened windows owned by this daemon are excluded so
    /// transient UI such as the cursor overlay is not reported as an action
    /// side effect.
    pub(crate) fn diff(
        snapshot_ids: &HashSet<u32>,
        current: &[WindowInfo],
    ) -> (Vec<WindowEvent>, Vec<u32>) {
        let current_ids: HashSet<u32> = current.iter().map(|w| w.window_id).collect();
        let opened: Vec<WindowEvent> = current
            .iter()
            .filter(|w| !snapshot_ids.contains(&w.window_id))
            .filter(|w| !is_daemon_window(w))
            .map(WindowEvent::from)
            .collect();
        let closed: Vec<u32> = snapshot_ids
            .iter()
            .copied()
            .filter(|id| !current_ids.contains(id))
            .collect();
        (opened, closed)
    }
}

/// The host's visible layer-0 windows.
fn host_windows() -> Vec<WindowInfo> {
    windows::visible_windows_without_spaces()
}

/// One live observation for the poll loop: layer-0 windows and the frontmost pid.
fn observe_host() -> (Vec<WindowInfo>, Option<i32>) {
    (host_windows(), apps::frontmost_pid())
}

// ── Tests ────────────────────────────────────────────────────────────────────

/// Time-boxed observation of a window list that never changes, as for an
/// action that opens nothing. Support for the step-latency benchmark.
#[cfg(test)]
pub(crate) fn observe_quiet_window_list(bounds: WindowObservationBounds, report_window: Duration) {
    let snap = WindowChangeDetector::capture_from(HashSet::new(), Some(7), false, None);
    let _ = snap.detect_bounded_reporting(bounds, report_window, || (Vec::new(), Some(7)));
    focus_arbiter::end_detached();
}

/// The report window of a direct call. Support for the step-latency benchmark.
#[cfg(test)]
pub(crate) const DIRECT_REPORT_WINDOW: Duration = REPORT_WINDOW;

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

    /// Regression for trycua/cua#1592 Bug 2. This exercises the same `diff`
    /// path used by `detect_with`, rather than separately testing a predicate
    /// that production could accidentally stop applying.
    #[test]
    fn diff_excludes_new_windows_owned_by_the_daemon() {
        let snap: HashSet<u32> = [1].into_iter().collect();
        let daemon_pid = std::process::id() as i32;
        let cur = vec![
            win(1, daemon_pid + 1, "Safari", "Home"),
            win(2, daemon_pid, "Cua Driver", ""),
            win(3, daemon_pid + 2, "Mail", "Inbox"),
        ];

        let (opened, closed) = Snapshot::diff(&snap, &cur);

        assert_eq!(opened.len(), 1);
        assert_eq!(opened[0].window_id, 3);
        assert_eq!(opened[0].app_name, "Mail");
        assert!(closed.is_empty());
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
        let b = observation_bounds_from(None, None);
        assert_eq!(b.timeout, DEFAULT_TIMEOUT);
        assert_eq!(b.poll, DEFAULT_POLL_INTERVAL);
        assert!(!b.skips_observation());
    }

    #[test]
    fn host_bounds_valid_values_are_honored() {
        let b = observation_bounds_from(Some("200"), Some("20"));
        assert_eq!(b.timeout, Duration::from_millis(200));
        assert_eq!(b.poll, Duration::from_millis(20));
    }

    #[test]
    fn host_bounds_zero_timeout_skips_observation() {
        let b = observation_bounds_from(Some("0"), None);
        assert!(b.skips_observation());
        assert!(!b.poll.is_zero());
    }

    #[test]
    fn host_bounds_invalid_values_keep_macos_defaults() {
        for raw in ["", "abc", "-5", "2.5", "99999999999999999999"] {
            let b = observation_bounds_from(Some(raw), Some(raw));
            assert_eq!(b.timeout, DEFAULT_TIMEOUT, "timeout for {raw:?}");
            assert_eq!(b.poll, DEFAULT_POLL_INTERVAL, "poll for {raw:?}");
        }
    }

    #[test]
    fn host_bounds_too_large_values_are_clamped() {
        use cua_driver_core::window_observation::{
            MAX_WINDOW_CHANGE_POLL, MAX_WINDOW_CHANGE_TIMEOUT,
        };
        let b = observation_bounds_from(Some("3600000"), Some("60000"));
        assert_eq!(b.timeout, MAX_WINDOW_CHANGE_TIMEOUT);
        assert_eq!(b.poll, MAX_WINDOW_CHANGE_POLL);
    }

    /// A zero timeout returns immediately with no change instead of
    /// sleeping a poll interval, and never observes the host again.
    #[test]
    fn zero_timeout_detect_returns_without_polling() {
        let snap = WindowChangeDetector::capture_from(HashSet::new(), None, false, None);
        let started = Instant::now();
        let changes = snap.detect_bounded_with(observation_bounds_from(Some("0"), None), || {
            panic!("a zero timeout must not observe the host")
        });
        assert!(started.elapsed() < DEFAULT_POLL_INTERVAL);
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
        let observations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = observations.clone();
        let changes =
            snap.detect_bounded_with(observation_bounds_from(Some("30"), Some("10")), move || {
                counter.fetch_add(1, Ordering::SeqCst);
                (vec![win(1, 7, "App", "Main")], Some(7))
            });
        assert!(changes.polled);
        assert!(observations.load(Ordering::SeqCst) >= 1);
        assert!(changes.new_windows.is_empty());
        assert!(!changes.foreground_changed);
    }

    /// A poll reports a newly opened window and a foreground change as soon
    /// as it observes them.
    #[test]
    fn a_poll_reports_new_windows_and_foreground_changes() {
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes =
            snap.detect_bounded_with(observation_bounds_from(Some("1000"), Some("1")), || {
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
        assert!(
            snap_none._lease.is_none(),
            "no frontmost pid means no lease"
        );
    }

    /// The tail state is process-wide; tests that touch it run one at a time.
    static TAIL_TEST_LOCK: Mutex<()> = Mutex::new(());

    /// A quiet action returns after the report window, not the whole
    /// deadline, and the remainder keeps running detached.
    #[test]
    fn a_quiet_poll_returns_after_the_report_window_and_detaches_the_rest() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let started = Instant::now();
        let changes = snap
            .detect_bounded_with(observation_bounds_from(Some("3000"), Some("10")), || {
                (vec![win(1, 7, "App", "Main")], Some(7))
            });
        let elapsed = started.elapsed();
        assert!(changes.polled);
        assert!(!changes.needs_restore());
        assert!(elapsed >= REPORT_WINDOW, "returned after {elapsed:?}");
        assert!(
            elapsed < Duration::from_millis(1500),
            "returned after {elapsed:?}"
        );
        assert!(focus_arbiter::has_detached(), "the remainder runs detached");
        focus_arbiter::end_detached();
        assert!(!focus_arbiter::has_detached());
    }

    /// A step of a batch returns after the shorter batch report window, and
    /// the rest of the deadline still runs detached with the lease held.
    ///
    /// The upper bound is a wall-clock comparison, so a loaded runner can
    /// overshoot it once; a few attempts keep the test from flaking.
    #[test]
    fn a_batched_quiet_poll_returns_after_the_batch_report_window() {
        use cua_driver_core::step_pacing::BATCH_REPORT_WINDOW;
        let _serial = lock(&TAIL_TEST_LOCK);
        let mut elapsed = Duration::ZERO;
        for _ in 0..5 {
            focus_arbiter::end_detached();
            let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
            let started = Instant::now();
            let changes = snap.detect_bounded_reporting(
                observation_bounds_from(Some("3000"), Some("10")),
                BATCH_REPORT_WINDOW,
                || (vec![win(1, 7, "App", "Main")], Some(7)),
            );
            elapsed = started.elapsed();
            assert!(changes.polled);
            assert!(!changes.needs_restore());
            assert!(elapsed >= BATCH_REPORT_WINDOW, "returned after {elapsed:?}");
            assert!(focus_arbiter::has_detached(), "the remainder runs detached");
            if elapsed < REPORT_WINDOW {
                break;
            }
        }
        focus_arbiter::end_detached();
        assert!(
            elapsed < REPORT_WINDOW,
            "a batched step waited as long as a direct call: {elapsed:?}"
        );
    }

    /// An action whose own effect has settled returns before the report
    /// window ends, and the remainder still runs detached with its lease, so
    /// focus protection lasts as long as before (trycua/cua#4792).
    #[test]
    fn a_settled_action_returns_early_and_keeps_the_detached_watch() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let started = Instant::now();
        let event = std::thread::spawn(|| {
            std::thread::sleep(Duration::from_millis(35));
            desktop().publish(cua_driver_core::desktop_state::Event::Configure(Window {
                pid: 7,
                id: 1,
            }));
        });
        let changes = snap.detect_bounded_until(
            observation_bounds_from(Some("3000"), Some("10")),
            REPORT_WINDOW,
            || (vec![win(1, 7, "App", "Main")], Some(7)),
            move || started.elapsed() >= Duration::from_millis(30),
        );
        let elapsed = started.elapsed();
        event.join().unwrap();
        assert!(changes.polled && !changes.needs_restore());
        assert!(
            elapsed < REPORT_WINDOW,
            "a settled action waited out the report window: {elapsed:?}"
        );
        assert!(focus_arbiter::has_detached(), "the remainder runs detached");
        focus_arbiter::end_detached();
    }

    /// A window that opens before the action settles is still reported.
    #[test]
    fn a_window_seen_before_settling_is_still_reported() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes = snap.detect_bounded_until(
            observation_bounds_from(Some("3000"), Some("10")),
            REPORT_WINDOW,
            || {
                (
                    vec![win(1, 7, "App", "Main"), win(2, 7, "App", "Sheet")],
                    Some(7),
                )
            },
            || true,
        );
        assert_eq!(changes.new_windows.len(), 1);
        assert!(!focus_arbiter::has_detached());
    }

    /// The shorter window still reports a window that opens inside it.
    #[test]
    fn a_batched_poll_still_reports_a_window_that_opens_quickly() {
        use cua_driver_core::step_pacing::BATCH_REPORT_WINDOW;
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let started = Instant::now();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes = snap.detect_bounded_reporting(
            observation_bounds_from(Some("3000"), Some("10")),
            BATCH_REPORT_WINDOW,
            move || {
                if started.elapsed() > Duration::from_millis(40) {
                    (
                        vec![win(1, 7, "App", "Main"), win(2, 7, "App", "Menu")],
                        Some(7),
                    )
                } else {
                    (vec![win(1, 7, "App", "Main")], Some(7))
                }
            },
        );
        assert_eq!(changes.new_windows.len(), 1);
    }

    /// `post_action_wait: "none"` (a zero report window) returns at once
    /// without observing, says so, and hands the whole deadline to the
    /// detached watch, which still records a late window.
    #[test]
    fn a_skipped_wait_returns_at_once_and_watches_detached() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let opened = cua_driver_core::desktop_state::Event::Open(Window { pid: 7, id: 2 });
        let epoch = desktop().snapshot().epoch;
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let started = Instant::now();
        let changes = snap.detect_bounded_reporting(
            observation_bounds_from(Some("2000"), Some("10")),
            Duration::ZERO,
            || panic!("a skipped wait must not read the window list"),
        );
        let elapsed = started.elapsed();
        assert!(changes.deferred && !changes.polled);
        assert!(!changes.needs_restore());
        assert!(
            elapsed < Duration::from_millis(100),
            "returned after {elapsed:?}"
        );
        assert_eq!(changes.result_suffix(), DEFERRED_NOTE);
        assert!(focus_arbiter::has_detached());
        desktop().publish(opened);
        assert_eq!(
            desktop().change_since(epoch, Instant::now(), 7),
            Some(opened)
        );
        focus_arbiter::end_detached();
    }

    /// The desktop lane is held through the action and its report window,
    /// never through the detached supervision: once the action's call ends,
    /// the next desktop action is admitted while the first action's watch and
    /// focus-steal lease are still running (trycua/cua#4771).
    #[test]
    fn the_desktop_lane_is_free_while_the_detached_watch_runs() {
        use cua_driver_core::tool::DesktopCall;
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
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
                    snap.detect_bounded_with(
                        observation_bounds_from(Some("10000"), Some("10")),
                        || (vec![win(1, 7, "App", "Main")], Some(7)),
                    )
                })
                .await;
            drop(call);
            assert!(changes.polled && !changes.needs_restore());
            assert!(focus_arbiter::has_detached(), "the remainder runs detached");
            let next = tokio::time::timeout(Duration::from_secs(5), DesktopCall::acquire())
                .await
                .expect("the next desktop action waited for the detached watch")
                .expect("desktop lane");
            assert!(
                focus_arbiter::has_detached(),
                "the next action was admitted only after the detached watch ended"
            );
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "admitted after {:?}",
                started.elapsed()
            );
            drop(next);
        });
        focus_arbiter::end_detached();
    }

    /// A deadline inside the report window behaves as before: no tail.
    #[test]
    fn a_short_deadline_leaves_no_detached_tail() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let changes = snap
            .detect_bounded_with(observation_bounds_from(Some("40"), Some("10")), || {
                (vec![win(1, 7, "App", "Main")], Some(7))
            });
        assert!(!changes.needs_restore());
        assert!(!focus_arbiter::has_detached());
    }

    /// A window that opens after the result returned is reported on the next
    /// action's result, then not again.
    #[test]
    fn a_late_window_is_reported_on_the_next_result() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        use cua_driver_core::desktop_state::Event;
        let first = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None)
            .detect_bounded_with(observation_bounds_from(Some("3000"), Some("10")), || {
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
        let next = WindowChangeDetector::from_visible(&visible, Some(window), Some(7), false, None);
        focus_arbiter::end_detached();
        let second = next.detect_bounded_with(observation_bounds_from(Some("0"), None), || {
            panic!("a zero timeout must not observe the host")
        });
        assert_eq!(
            second.result_suffix(),
            "\n\n🪟 After the previous action returned, it opened new window(s): App (\"Save\")."
        );
        assert!(!second.needs_restore());
        assert!(desktop()
            .change_since(desktop().snapshot().epoch, Instant::now(), 7)
            .is_none());
        let reused = Window { pid: 8, id: 2 };
        assert!(
            WindowChangeDetector::from_visible(&visible, Some(reused), Some(7), false, None)
                .earlier
                .is_empty()
        );
    }

    /// The next action ends the previous tail before it acts, so a lingering
    /// wildcard lease cannot revert an activation the driver asked for.
    #[test]
    fn end_detached_stops_the_detached_observation() {
        let _serial = lock(&TAIL_TEST_LOCK);
        focus_arbiter::end_detached();
        let snap = WindowChangeDetector::capture_from(HashSet::from([1]), Some(7), false, None);
        let observations = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = observations.clone();
        let _ = snap.detect_bounded_with(
            observation_bounds_from(Some("3000"), Some("10")),
            move || {
                counter.fetch_add(1, Ordering::SeqCst);
                (vec![win(1, 7, "App", "Main")], Some(7))
            },
        );
        focus_arbiter::end_detached();
        std::thread::sleep(Duration::from_millis(40));
        let after_end = observations.load(Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(80));
        assert_eq!(observations.load(Ordering::SeqCst), after_end);
        assert!(!focus_arbiter::has_detached());
    }
}
