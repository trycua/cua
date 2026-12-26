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

use std::collections::{HashMap, HashSet};
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Mutex,
};
use std::time::{Duration, Instant};

use cua_driver_core::{
    desktop_state::{desktop, DesktopState, Dispatch, Window},
    protocol::ToolResult,
    window_observation::{window_change_timeout, MacReport},
};

use crate::apps;
use crate::key_focus_guard::KEY_FOCUS;
use crate::windows::{self, OnScreenWindows, WindowDescription, WindowInfo};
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

/// Safety TTL for cached popup-absence snapshots while `DesktopState` is
/// connected and neither `windows_epoch` nor `popup_generation` has changed.
pub(crate) const KNOWN_POPUPS_TTL: Duration = Duration::from_secs(60);

#[derive(Clone)]
struct KnownWindows {
    epoch: u64,
    windows_epoch: u64,
    ids: HashSet<u32>,
}

#[derive(Clone)]
struct KnownPopups {
    windows_epoch: u64,
    popup_generation: u64,
    watched_pid: Option<i32>,
    recorded_at: Instant,
    /// On-screen popup/auxiliary candidate window ids (`is_own_popup_candidate`)
    /// grouped by owning pid. A pid absent from this map had zero candidates on
    /// the last full on-screen scan.
    popup_windows_by_pid: HashMap<i32, Vec<u32>>,
}

/// Event-stream snapshot taken immediately before a full on-screen
/// `CGWindowListCopyWindowInfo` scan so [`finish_popup_scan`] rejects stale
/// results when any window, menu, popup, or observer transition raced the scan.
#[derive(Clone, Copy)]
pub(crate) struct PopupScanStamp {
    connected: bool,
    windows_epoch: u64,
    popup_generation: u64,
    watched_pid: Option<i32>,
}

#[derive(Default)]
struct KnownWindowsState {
    windows: Option<KnownWindows>,
    /// Stored separately from `windows` so incremental `Open`/`Modal`/`Close`
    /// replay in `ids_at` never advances the popup snapshot's `windows_epoch`.
    popups: Option<KnownPopups>,
}

/// Cached full-desktop layer-0 window-id set and per-pid popup-candidate
/// inventory, keyed by `windows_epoch`.
///
/// Quiet event-driven samples clone the layer-0 set without calling
/// WindowServer, while incremental `Open`/`Modal`/`Close` events advance it
/// from the desktop journal. When `needs_full_scan` fires (`Event::WindowList`,
/// `Event::Disconnected`, journal wrap, or a zero-id `Open`/`Modal`), the
/// detector diffs the live scan against this pre-action set instead of
/// silently returning `Changes::no_change()`.
///
/// The popup-candidate inventory lets pre-click own-popup checks skip
/// redundant full-session `CGWindowListCopyWindowInfo` scans only while the
/// native observer is connected to the target pid, no menu is open, neither
/// `windows_epoch` nor `popup_generation` changed since the last full
/// on-screen scan, and the pid had zero other popup/auxiliary windows.
#[derive(Default)]
pub(crate) struct KnownWindowsCache {
    state: Mutex<KnownWindowsState>,
    /// Lock-free generation bumped whenever an AX notification that may create
    /// or reveal a popup/menu/sheet (`AXWindowCreated`, `AXMenuOpened`,
    /// `AXSheetCreated`) fires — including passive popups suppressed from
    /// `Event::Open` — or when the cache is cleared.
    popup_generation: AtomicU64,
}

impl KnownWindowsCache {
    const fn new() -> Self {
        Self {
            state: Mutex::new(KnownWindowsState {
                windows: None,
                popups: None,
            }),
            popup_generation: AtomicU64::new(0),
        }
    }

    fn clear(&self) {
        self.popup_generation.fetch_add(1, Ordering::AcqRel);
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        guard.windows = None;
        guard.popups = None;
    }

    /// Lock-free invalidation of the cached popup-candidate inventory (safe to
    /// call from the `AXObserver` callback on the main thread without taking a
    /// mutex).
    pub(crate) fn invalidate_popups(&self) {
        self.popup_generation.fetch_add(1, Ordering::AcqRel);
    }

    pub(crate) fn begin_popup_scan_with(
        &self,
        state: &DesktopState,
        watched_pid: Option<i32>,
    ) -> PopupScanStamp {
        let popup_generation = self.popup_generation.load(Ordering::Acquire);
        let snap = state.snapshot();
        PopupScanStamp {
            connected: snap.connected,
            windows_epoch: snap.windows_epoch,
            popup_generation,
            watched_pid,
        }
    }

    pub(crate) fn finish_popup_scan_with(
        &self,
        state: &DesktopState,
        stamp: PopupScanStamp,
        watched_pid: Option<i32>,
        windows: &[WindowDescription],
        now: Instant,
    ) {
        if !stamp.connected || windows.is_empty() || watched_pid != stamp.watched_pid {
            return;
        }
        let snap = state.snapshot();
        let popup_generation = self.popup_generation.load(Ordering::Acquire);
        if !snap.connected
            || snap.windows_epoch != stamp.windows_epoch
            || popup_generation != stamp.popup_generation
        {
            return;
        }
        let mut popup_windows_by_pid: HashMap<i32, Vec<u32>> = HashMap::new();
        for window in windows {
            if windows::is_own_popup_candidate(window) {
                popup_windows_by_pid
                    .entry(window.pid)
                    .or_default()
                    .push(window.window_id);
            }
        }
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if guard.popups.as_ref().is_none_or(|prev| {
            prev.windows_epoch <= snap.windows_epoch && prev.popup_generation <= popup_generation
        }) {
            guard.popups = Some(KnownPopups {
                windows_epoch: snap.windows_epoch,
                popup_generation,
                watched_pid,
                recorded_at: now,
                popup_windows_by_pid,
            });
        }
    }

    /// Return `true` only when it is proven from a fresh, epoch-matched full
    /// on-screen scan that `pid` has zero popup/auxiliary windows other than
    /// `target_window_id`. Fails closed (`false`) on disconnect, observer pid
    /// mismatch, open menu, cold/expired cache, epoch/generation mismatch, or
    /// any known popup/auxiliary window for `pid`.
    pub(crate) fn has_no_own_popup_with(
        &self,
        state: &DesktopState,
        watched_pid: Option<i32>,
        (pid, target_window_id): (i32, u32),
        ttl: Duration,
        now: Instant,
    ) -> bool {
        let snap = state.snapshot();
        if !snap.connected || snap.menu.is_some() || watched_pid != Some(pid) {
            return false;
        }
        let popup_generation = self.popup_generation.load(Ordering::Acquire);
        let guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(entry) = guard.popups.as_ref() else {
            return false;
        };
        if entry.windows_epoch != snap.windows_epoch
            || entry.popup_generation != popup_generation
            || entry.watched_pid != Some(pid)
        {
            return false;
        }
        let age = now
            .checked_duration_since(entry.recorded_at)
            .unwrap_or(Duration::ZERO);
        if age >= ttl {
            return false;
        }
        entry
            .popup_windows_by_pid
            .get(&pid)
            .is_none_or(|ids| ids.iter().all(|&id| id == target_window_id))
    }

    fn ids_at(
        &self,
        state: &DesktopState,
        start_epoch: u64,
        start_windows_epoch: u64,
    ) -> Option<HashSet<u32>> {
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.windows.as_mut()?;
        if entry.windows_epoch == start_windows_epoch {
            if start_epoch > entry.epoch {
                entry.epoch = start_epoch;
            }
            return Some(entry.ids.clone());
        }
        if entry.windows_epoch > start_windows_epoch {
            return None;
        }
        let Some((snap, events)) = state.window_lifecycle_since(entry.epoch) else {
            guard.windows = None;
            guard.popups = None;
            return None;
        };
        if snap.windows_epoch != start_windows_epoch {
            if snap.windows_epoch < start_windows_epoch {
                guard.windows = None;
                guard.popups = None;
            }
            return None;
        }
        for (window, opened) in events {
            if let Ok(id) = u32::try_from(window.id) {
                if opened {
                    entry.ids.insert(id);
                } else {
                    entry.ids.remove(&id);
                }
            }
        }
        entry.epoch = snap.epoch;
        entry.windows_epoch = snap.windows_epoch;
        Some(entry.ids.clone())
    }

    fn record_if_unchanged(
        &self,
        state: &DesktopState,
        expected_windows_epoch: u64,
        ids: &HashSet<u32>,
    ) {
        let snap = state.snapshot();
        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if !snap.connected {
            guard.windows = None;
            guard.popups = None;
            return;
        }
        if snap.windows_epoch == expected_windows_epoch
            && guard
                .windows
                .as_ref()
                .is_none_or(|prev| prev.windows_epoch <= snap.windows_epoch)
        {
            guard.windows = Some(KnownWindows {
                epoch: snap.epoch,
                windows_epoch: snap.windows_epoch,
                ids: ids.clone(),
            });
        }
    }
}

pub(crate) fn shared_known_windows_cache() -> &'static KnownWindowsCache {
    static CACHE: KnownWindowsCache = KnownWindowsCache::new();
    &CACHE
}

fn known_windows_cache() -> &'static KnownWindowsCache {
    shared_known_windows_cache()
}

/// Drop the cached pre-action layer-0 window-id set and popup inventory (for
/// example when the AX observer switches to a different target process).
pub(crate) fn invalidate_known_windows() {
    known_windows_cache().clear();
}

/// Invalidate the cached popup-candidate inventory without taking a mutex.
pub(crate) fn invalidate_known_popups() {
    known_windows_cache().invalidate_popups();
}

/// Capture an event-stream stamp immediately before `on_screen_descriptions()`.
pub(crate) fn begin_popup_scan() -> PopupScanStamp {
    known_windows_cache().begin_popup_scan_with(desktop(), crate::events::watched_pid())
}

/// Record popup candidates from a freshly captured full on-screen window list
/// if no window, menu, popup, or observer transition raced the scan.
pub(crate) fn finish_popup_scan(stamp: PopupScanStamp, windows: &[WindowDescription]) {
    known_windows_cache().finish_popup_scan_with(
        desktop(),
        stamp,
        crate::events::watched_pid(),
        windows,
        Instant::now(),
    );
}

/// Whether the process-wide event-guarded popup cache proves `pid` has zero
/// popup/auxiliary windows other than `target_window_id`.
pub(crate) fn known_no_own_popup(pid: i32, target_window_id: u32) -> bool {
    known_windows_cache().has_no_own_popup_with(
        desktop(),
        crate::events::watched_pid(),
        (pid, target_window_id),
        KNOWN_POPUPS_TTL,
        Instant::now(),
    )
}

/// Choose the report at capture time. A deferred call never has a
/// baseline, even when its receipt is finished on another worker.
pub struct Snapshot {
    timeout: Duration,
    plan: MacReport,
    window_ids: HashSet<u32>,
    /// Pre-action known layer-0 window ids copied from `KnownWindowsCache`
    /// when `event_driven` is true and no fresh per-action `on_screen` list
    /// was captured (`has_baseline == false`).
    known_window_ids: Option<HashSet<u32>>,
    /// True when `window_ids` was populated from a full pre-action on-screen
    /// list (either already cached or captured for a non-event-driven report).
    has_baseline: bool,
    /// True when a connected native AX/NSWorkspace observer covers this
    /// background `MacReport::Sample` snapshot, so a quiet action skips both
    /// full `CGWindowListCopyWindowInfo` scans and falls back to targeted
    /// lookups only when structural or focus epochs advance.
    event_driven: bool,
    start_epoch: u64,
    start_windows_epoch: u64,
    start_focus_epoch: u64,
    front_pid: Option<i32>,
    lease: Option<SuppressionLease>,
    /// A change from the same caller and process after the previous action
    /// had returned; reported on this action's result.
    earlier: Vec<WindowEvent>,
}

fn should_use_event_driven_sample(
    foreground_mode: bool,
    plan: MacReport,
    observer_connected: bool,
) -> bool {
    !foreground_mode && plan == MacReport::Sample && observer_connected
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
            deferred: false,
        }
    }

    /// Only the event subscription and applicable suppression lease remain.
    pub fn deferred() -> Self {
        Self {
            deferred: true,
            ..Self::no_change()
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

/// Returns true when `pid` belongs to this cua-driver process, including
/// transient UI such as the agent cursor overlay. Those windows are internal
/// implementation details rather than action-triggered application windows.
fn is_daemon_pid(pid: i32) -> bool {
    pid == std::process::id() as i32
}

fn is_daemon_window(window: &WindowInfo) -> bool {
    is_daemon_pid(window.pid)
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
    /// `apps::frontmost_pid()` for the surrounding `KEY_FOCUS`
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

    /// Like [`Self::snapshot`], reusing or lazily populating a request-scoped
    /// pre-action on-screen snapshot instead of repeating `CGWindowListCopyWindowInfo`.
    pub(crate) fn snapshot_with_windows(
        prior_front: Option<i32>,
        windows: &mut OnScreenWindows,
    ) -> Snapshot {
        Self::capture_with(prior_front, true, None, Some(windows))
    }

    /// Capture the same before-state without arming reactive focus suppression.
    /// Foreground delivery owns its temporary activation and restoration, so a
    /// wildcard lease would race the target while the action is settling.
    pub fn snapshot_without_suppression(prior_front: Option<i32>) -> Snapshot {
        Self::capture(prior_front, false, None)
    }

    /// Like [`Self::snapshot_without_suppression`], reusing or lazily
    /// populating `windows`.
    pub(crate) fn snapshot_without_suppression_with_windows(
        prior_front: Option<i32>,
        windows: &mut OnScreenWindows,
    ) -> Snapshot {
        Self::capture_with(prior_front, false, None, Some(windows))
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

    /// Like [`Self::snapshot_allowing_activation`], reusing or lazily
    /// populating `windows`.
    pub(crate) fn snapshot_allowing_activation_with_windows(
        prior_front: Option<i32>,
        allowed_pid: i32,
        windows: &mut OnScreenWindows,
    ) -> Snapshot {
        Self::capture_with(prior_front, true, Some(allowed_pid), Some(windows))
    }

    fn capture(
        prior_front: Option<i32>,
        suppress_focus: bool,
        allowed_pid: Option<i32>,
    ) -> Snapshot {
        Self::capture_with(prior_front, suppress_focus, allowed_pid, None)
    }

    fn capture_with(
        prior_front: Option<i32>,
        suppress_focus: bool,
        allowed_pid: Option<i32>,
        windows: Option<&mut OnScreenWindows>,
    ) -> Snapshot {
        let mut owned = OnScreenWindows::default();
        let cache = windows.unwrap_or(&mut owned);
        let foreground_mode = cua_driver_core::desktop_state::DesktopMode::foreground();
        let (mut snapshot, previous) = if foreground_mode {
            (Self::capture_from(HashSet::new(), None, false, None), None)
        } else {
            // A new action supersedes the previous action's suppression lease.
            desktop().end_detached();
            (
                Self::capture_from(HashSet::new(), prior_front, suppress_focus, allowed_pid),
                Dispatch::current().previous_open(),
            )
        };
        let state_snap = desktop().snapshot();
        snapshot.event_driven =
            should_use_event_driven_sample(foreground_mode, snapshot.plan, state_snap.connected);
        snapshot.start_epoch = state_snap.epoch;
        snapshot.start_windows_epoch = state_snap.windows_epoch;
        snapshot.start_focus_epoch = state_snap.focus_epoch;
        snapshot.populate_baseline_with(
            (desktop(), Some(known_windows_cache())),
            foreground_mode,
            previous,
            cache,
            || {
                let stamp = begin_popup_scan();
                let list = windows::on_screen_descriptions();
                finish_popup_scan(stamp, &list);
                list
            },
            windows::describe_window,
        );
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
            KEY_FOCUS.suppress(
                None,
                allowed_pid,
                prior,
                "window observation",
                cua_driver_core::desktop_state::UndoWatch::arm(),
            )
        });

        let timeout = window_change_timeout();
        let has_baseline = !window_ids.is_empty();
        Snapshot {
            timeout,
            plan: Dispatch::current().macos_report(timeout),
            window_ids,
            known_window_ids: None,
            has_baseline,
            event_driven: false,
            start_epoch: 0,
            start_windows_epoch: 0,
            start_focus_epoch: 0,
            front_pid: prior_front,
            lease,
            earlier: Vec::new(),
        }
    }
}

impl Snapshot {
    #[cfg(test)]
    fn populate_baseline(
        &mut self,
        foreground_mode: bool,
        previous: Option<Window>,
        windows: &mut OnScreenWindows,
        capture: impl FnOnce() -> Vec<WindowDescription>,
    ) {
        self.populate_baseline_with(
            (desktop(), None),
            foreground_mode,
            previous,
            windows,
            capture,
            |_| None,
        );
    }

    fn populate_baseline_with(
        &mut self,
        (state, known_cache): (&DesktopState, Option<&KnownWindowsCache>),
        foreground_mode: bool,
        previous: Option<Window>,
        windows: &mut OnScreenWindows,
        capture: impl FnOnce() -> Vec<WindowDescription>,
        describe: impl FnOnce(u32) -> Option<WindowDescription>,
    ) {
        if self.event_driven {
            if let Some(existing) = windows.as_deref() {
                self.baseline_descriptions(existing, previous);
                if let Some(cache) = known_cache {
                    cache.record_if_unchanged(state, self.start_windows_epoch, &self.window_ids);
                }
                return;
            }
            if let Some(known) = known_cache
                .and_then(|cache| cache.ids_at(state, self.start_epoch, self.start_windows_epoch))
            {
                self.known_window_ids = Some(known);
                if let Some(prev) = previous {
                    if let Ok(id) = u32::try_from(prev.id) {
                        if let Some(w) = describe(id).filter(|w| {
                            w.layer == 0 && w.pid as u32 == prev.pid && !is_daemon_pid(w.pid)
                        }) {
                            self.earlier.push(WindowEvent {
                                window_id: w.window_id,
                                pid: w.pid,
                                app_name: w.app_name,
                                title: w.title,
                            });
                        }
                    }
                }
                return;
            }
            // Cache is cold or invalidated (e.g. first action after connect, or
            // after an untracked WindowList/Disconnected/wrap between actions):
            // capture once so any `needs_full_scan` transition can diff cleanly.
            self.baseline_descriptions(windows.get_or_capture_with(capture), previous);
            if let Some(cache) = known_cache {
                cache.record_if_unchanged(state, self.start_windows_epoch, &self.window_ids);
            }
            return;
        }
        let needs_baseline = if foreground_mode {
            matches!(self.plan, MacReport::Wait(_))
        } else {
            previous.is_some() || matches!(self.plan, MacReport::Sample | MacReport::Wait(_))
        };
        if needs_baseline {
            self.baseline_descriptions(windows.get_or_capture_with(capture), previous);
            if let Some(cache) = known_cache.filter(|_| !foreground_mode && self.has_baseline) {
                cache.record_if_unchanged(state, self.start_windows_epoch, &self.window_ids);
            }
        }
    }

    fn baseline_descriptions(&mut self, windows: &[WindowDescription], previous: Option<Window>) {
        let layer0 = || windows.iter().filter(|w| w.layer == 0);
        if matches!(self.plan, MacReport::Sample | MacReport::Wait(_)) {
            self.window_ids.extend(layer0().map(|w| w.window_id));
            self.has_baseline = true;
        }
        if let Some(prev) = previous {
            self.earlier = layer0()
                .filter(|w| {
                    w.pid as u32 == prev.pid
                        && u64::from(w.window_id) == prev.id
                        && !is_daemon_pid(w.pid)
                })
                .map(|w| WindowEvent {
                    window_id: w.window_id,
                    pid: w.pid,
                    app_name: w.app_name.clone(),
                    title: w.title.clone(),
                })
                .collect();
        }
    }

    #[cfg(test)]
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

    pub fn detect(self) -> Changes {
        let (timeout, plan) = (self.timeout, self.plan);
        self.report_with(
            (desktop(), Some(known_windows_cache())),
            timeout,
            plan,
            observe_host,
            apps::frontmost_pid_fresh,
            windows::describe_window,
        )
    }

    #[cfg(test)]
    fn detect_bounded_with(
        self,
        timeout: Duration,
        observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
    ) -> Changes {
        self.report(timeout, Dispatch::current().macos_report(timeout), observe)
    }

    #[cfg(test)]
    fn report(
        self,
        timeout: Duration,
        report: MacReport,
        observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
    ) -> Changes {
        self.report_with(
            (desktop(), None),
            timeout,
            report,
            observe,
            apps::frontmost_pid_fresh,
            windows::describe_window,
        )
    }

    /// Snapshot `DesktopState` once and finalize inline without calling
    /// WindowServer or AppKit when this event-driven sample is still quiet.
    /// Returns `None` if an event may have occurred so the caller moves `self`
    /// onto a blocking worker without a TOCTOU window between the check and
    /// `detect()`.
    fn try_detect_quiet(&mut self) -> Option<Changes> {
        self.try_detect_quiet_with(desktop())
    }

    fn try_detect_quiet_with(&mut self, state: &DesktopState) -> Option<Changes> {
        if !self.event_driven || self.plan != MacReport::Sample {
            return None;
        }
        let now = state.snapshot();
        if !now.connected
            || now.windows_epoch != self.start_windows_epoch
            || now.focus_epoch != self.start_focus_epoch
        {
            return None;
        }
        let until = Instant::now() + self.timeout;
        // Seal at the pre-action epoch so any event that raced this quiet
        // check is surfaced on the caller's next action.
        Some(self.finalize(state, self.start_epoch, until, Changes::no_change()))
    }

    fn finalize(
        &mut self,
        state: &DesktopState,
        mut epoch: u64,
        until: Instant,
        mut result: Changes,
    ) -> Changes {
        // Keep the event boundary from *before* a quiet read. If the read
        // reported a change, it must not appear again on the next receipt.
        if result.needs_restore() {
            epoch = state.snapshot().epoch;
        }
        let until = Dispatch::current().seal_window_report(epoch, until);
        if !cua_driver_core::desktop_state::DesktopMode::foreground()
            && !result.needs_restore()
            && Instant::now() < until
        {
            state.detach(self.lease.take(), until);
        }
        result.earlier_new_windows = std::mem::take(&mut self.earlier);
        result
    }

    /// Keep WindowServer reads off the executor. A deferred report or an
    /// unchanged event-driven sample has no native work and finishes inline
    /// from a single snapshot.
    pub async fn detect_async(mut self) -> Changes {
        match self.plan {
            MacReport::Disabled | MacReport::Deferred => self.detect(),
            MacReport::Sample => {
                if let Some(changes) = self.try_detect_quiet() {
                    return changes;
                }
                cua_driver_core::desktop_state::spawn_blocking(move || self.detect())
                    .await
                    .unwrap_or_else(|_| Changes::no_change())
            }
            MacReport::Wait(_) => {
                cua_driver_core::desktop_state::spawn_blocking(move || self.detect())
                    .await
                    .unwrap_or_else(|_| Changes::no_change())
            }
        }
    }

    fn report_with(
        mut self,
        (state, known_cache): (&DesktopState, Option<&KnownWindowsCache>),
        timeout: Duration,
        report: MacReport,
        mut observe: impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
        mut frontmost: impl FnMut() -> Option<i32>,
        mut describe: impl FnMut(u32) -> Option<WindowDescription>,
    ) -> Changes {
        if report == MacReport::Disabled && self.earlier.is_empty() && self.lease.is_none() {
            return Changes::no_change();
        }
        let started = Instant::now();
        let until = started + timeout;
        let now_snap = state.snapshot();
        let mut epoch = now_snap.epoch;
        let known_ctx = known_cache.map(|cache| (state, cache, now_snap.windows_epoch));
        let result = match report {
            MacReport::Disabled => Changes::no_change(),
            MacReport::Deferred => Changes::deferred(),
            MacReport::Sample if self.event_driven => {
                let structure_changed =
                    !now_snap.connected || now_snap.windows_epoch != self.start_windows_epoch;
                let focus_changed = now_snap.focus_epoch != self.start_focus_epoch;
                if !structure_changed && !focus_changed {
                    // Seal at the pre-action epoch so any event that raced this
                    // quiet check is surfaced on the caller's next action.
                    epoch = self.start_epoch;
                    Changes::no_change()
                } else if structure_changed && self.has_baseline {
                    self.observe_against(&self.window_ids, known_ctx, &mut observe)
                        .unwrap_or_else(Changes::no_change)
                } else {
                    let mut new_windows = Vec::new();
                    let mut scanned = None;
                    if structure_changed {
                        let (opened, needs_full_scan) = state.window_events_since(self.start_epoch);
                        if needs_full_scan || !now_snap.connected {
                            let baseline =
                                self.known_window_ids.as_ref().unwrap_or(&self.window_ids);
                            scanned = Some(
                                self.observe_against(baseline, known_ctx, &mut observe)
                                    .unwrap_or_else(Changes::no_change),
                            );
                        } else {
                            let mut seen = HashSet::new();
                            for window in opened {
                                let Ok(window_id) = u32::try_from(window.id) else {
                                    continue;
                                };
                                if !seen.insert(window_id)
                                    || self
                                        .known_window_ids
                                        .as_ref()
                                        .is_some_and(|known| known.contains(&window_id))
                                {
                                    continue;
                                }
                                if let Some(info) = describe(window_id).filter(|w| {
                                    w.layer == 0
                                        && w.pid as u32 == window.pid
                                        && !is_daemon_pid(w.pid)
                                }) {
                                    new_windows.push(WindowEvent {
                                        window_id: info.window_id,
                                        pid: info.pid,
                                        app_name: info.app_name,
                                        title: info.title,
                                    });
                                }
                            }
                        }
                    }
                    if let Some(changes) = scanned {
                        changes
                    } else {
                        let foreground_changed = if focus_changed || !now_snap.connected {
                            let current_front = frontmost();
                            matches!((self.front_pid, current_front), (Some(orig), Some(cur)) if orig != cur)
                        } else {
                            false
                        };
                        if !new_windows.is_empty() || foreground_changed {
                            Changes {
                                new_windows,
                                foreground_changed,
                                ..Changes::no_change()
                            }
                        } else {
                            Changes::no_change()
                        }
                    }
                }
            }
            MacReport::Sample => self
                .observe_once(&mut observe)
                .unwrap_or_else(Changes::no_change),
            MacReport::Wait(budget) => {
                let mut changes = None;
                state.confirm((started + budget).min(until), || {
                    epoch = state.snapshot().epoch;
                    changes = self.observe_once(&mut observe);
                    changes.is_some()
                });
                changes.unwrap_or_else(Changes::no_change)
            }
        };
        self.finalize(state, epoch, until, result)
    }

    /// One observation against the snapshot: the change it shows, if any.
    fn observe_once(
        &self,
        observe: &mut impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
    ) -> Option<Changes> {
        self.observe_against(&self.window_ids, None, observe)
    }

    fn observe_against(
        &self,
        baseline: &HashSet<u32>,
        known_ctx: Option<(&DesktopState, &KnownWindowsCache, u64)>,
        observe: &mut impl FnMut() -> (Vec<WindowInfo>, Option<i32>),
    ) -> Option<Changes> {
        let (current, current_front) = observe();
        if let Some((state, cache, expected_windows_epoch)) = known_ctx {
            let ids: HashSet<u32> = current
                .iter()
                .filter(|w| w.layer == 0)
                .map(|w| w.window_id)
                .collect();
            cache.record_if_unchanged(state, expected_windows_epoch, &ids);
        }
        let new_windows = Self::opened(baseline, &current);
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

/// Filter raw on-screen window descriptions to layer-0 entries without
/// building z-index maps or sorting.
fn layer0_host_windows(descriptions: Vec<WindowDescription>) -> Vec<WindowInfo> {
    descriptions
        .into_iter()
        .filter(|w| w.layer == 0)
        .map(|w| WindowInfo {
            window_id: w.window_id,
            pid: w.pid,
            app_name: w.app_name,
            title: w.title,
            bounds: w.bounds,
            layer: w.layer,
            z_index: None,
            is_on_screen: w.is_on_screen,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
            kind: Default::default(),
        })
        .collect()
}

/// The host's visible layer-0 windows.
fn host_windows() -> Vec<WindowInfo> {
    layer0_host_windows(windows::on_screen_descriptions())
}

/// Sample visible layer-0 windows and the frontmost pid.
fn observe_host() -> (Vec<WindowInfo>, Option<i32>) {
    (host_windows(), apps::frontmost_pid_fresh())
}

// ── Tests ────────────────────────────────────────────────────────────────────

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
            kind: Default::default(),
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

        for empty in [Changes::no_change(), Changes::deferred()] {
            let mut structured = serde_json::json!({});
            empty.add_window_identity(&mut structured);
            assert_eq!(structured, serde_json::json!({}));
        }
    }

    #[test]
    fn changes_result_suffix_single_new_window_with_title() {
        let c = Changes {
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
        assert!(!changes.needs_restore());
        assert_eq!(changes.result_suffix(), "");
    }

    #[test]
    fn a_poll_that_times_out_reports_nothing() {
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
        assert_eq!(snap.front_pid, bogus_prior);

        let snap_none = WindowChangeDetector::capture_from(HashSet::new(), None, true, None);
        assert_eq!(snap_none.front_pid, None);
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
                assert!(!changes.needs_restore());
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
        assert!(changes.deferred);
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
        assert!(changes.deferred);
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
            assert!(!changes.needs_restore());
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

    fn desc(
        window_id: u32,
        pid: i32,
        layer: i32,
        app_name: &str,
        title: &str,
    ) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: app_name.to_owned(),
            title: title.to_owned(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    fn snapshot_with_plan(plan: MacReport, prior_front: Option<i32>) -> Snapshot {
        Snapshot {
            plan,
            ..WindowChangeDetector::capture_from(HashSet::new(), prior_front, false, None)
        }
    }

    #[test]
    fn pre_click_baseline_reuses_shared_snapshot_and_skips_when_unneeded() {
        let daemon_pid = std::process::id() as i32;
        let sample_windows = || {
            vec![
                desc(1, 7, 0, "App", "Main"),
                desc(2, 7, 0, "App", "Save"),
                desc(3, 7, 101, "App", "Menu"),
                desc(4, daemon_pid, 0, "Cua Driver", ""),
            ]
        };

        // Disabled and Deferred without a pending late notice skip capture.
        let mut cache = OnScreenWindows::default();
        for plan in [MacReport::Disabled, MacReport::Deferred] {
            let mut snap = snapshot_with_plan(plan, Some(7));
            snap.populate_baseline(false, None, &mut cache, || {
                panic!("plan {plan:?} with no previous notice must not capture")
            });
            assert!(snap.window_ids.is_empty());
            assert!(cache.as_deref().is_none());
        }

        // Foreground mode skips capture unless Wait is requested.
        let mut snap = snapshot_with_plan(MacReport::Sample, Some(7));
        snap.populate_baseline(true, Some(Window { pid: 7, id: 2 }), &mut cache, || {
            panic!("foreground Sample must not capture")
        });
        assert!(cache.as_deref().is_none());

        // First Sample baseline captures once and filters to layer-0 entries.
        let mut captures = 0usize;
        let mut snap = snapshot_with_plan(MacReport::Sample, Some(7));
        snap.populate_baseline(false, Some(Window { pid: 7, id: 2 }), &mut cache, || {
            captures += 1;
            sample_windows()
        });
        assert_eq!(captures, 1);
        assert!(snap.window_ids.contains(&1));
        assert!(snap.window_ids.contains(&2));
        assert!(
            !snap.window_ids.contains(&3),
            "non-layer-0 must be excluded"
        );
        assert_eq!(snap.earlier.len(), 1);
        assert_eq!(snap.earlier[0].window_id, 2);

        // Subsequent snapshot reusing the same cache performs zero captures.
        let mut second = snapshot_with_plan(MacReport::Wait(Duration::from_millis(50)), Some(7));
        second.populate_baseline(false, Some(Window { pid: 7, id: 3 }), &mut cache, || {
            panic!("must reuse populated OnScreenWindows")
        });
        assert!(second.window_ids.contains(&1));
        assert!(second.window_ids.contains(&2));
        assert!(second.earlier.is_empty(), "non-layer-0 previous is ignored");

        // Daemon window as previous open notice is excluded.
        let mut third = snapshot_with_plan(MacReport::Deferred, Some(7));
        third.populate_baseline(
            false,
            Some(Window {
                pid: daemon_pid as u32,
                id: 4,
            }),
            &mut cache,
            || panic!("must reuse populated OnScreenWindows"),
        );
        assert!(third.earlier.is_empty());
        assert!(third.window_ids.is_empty());
        assert_eq!(captures, 1);
    }

    #[test]
    fn post_click_detect_reads_fresh_snapshot_for_opened_closed_resized_and_moved() {
        let _serial = lock(&TAIL_TEST_LOCK);
        desktop().end_detached();
        let daemon_pid = std::process::id() as i32;

        let make_seeded = || {
            let mut cache = OnScreenWindows::default();
            let mut captures = 0usize;
            let mut snap = snapshot_with_plan(MacReport::Sample, Some(7));
            snap.populate_baseline(false, None, &mut cache, || {
                captures += 1;
                vec![
                    desc(1, 7, 0, "App", "Main"),
                    desc(2, 7, 0, "App", "Secondary"),
                ]
            });
            assert_eq!(captures, 1);
            snap
        };

        // Closed window + resized/moved existing window + daemon window: no false opens.
        let mut moved_resized = win(1, 7, "App", "Main");
        moved_resized.bounds = WindowBounds {
            x: 120.0,
            y: 80.0,
            width: 900.0,
            height: 700.0,
        };
        let mut post_reads = 0usize;
        let unchanged = make_seeded().report(Duration::from_secs(1), MacReport::Sample, || {
            post_reads += 1;
            (
                vec![moved_resized.clone(), win(99, daemon_pid, "Cua Driver", "")],
                Some(7),
            )
        });
        assert_eq!(post_reads, 1, "post-click detect must take a fresh read");
        assert!(unchanged.new_windows.is_empty());
        assert!(!unchanged.foreground_changed);
        desktop().end_detached();

        // Closing window 2 while opening replacement window 3 + changing frontmost.
        let mut post_reads = 0usize;
        let opened = make_seeded().report(Duration::from_secs(1), MacReport::Sample, || {
            post_reads += 1;
            (
                vec![moved_resized.clone(), win(3, 8, "Other", "Dialog")],
                Some(8),
            )
        });
        assert_eq!(post_reads, 1);
        assert!(opened.foreground_changed);
        assert_eq!(opened.new_windows.len(), 1);
        assert_eq!(opened.new_windows[0].window_id, 3);
        assert_eq!(opened.new_windows[0].app_name, "Other");
        assert_eq!(opened.new_windows[0].title, "Dialog");
        desktop().end_detached();
    }

    #[test]
    fn layer0_host_windows_matches_layer0_filter_without_z_index() {
        let mut off_screen = desc(5, 9, 0, "Hidden", "Off");
        off_screen.is_on_screen = false;
        let filtered = layer0_host_windows(vec![
            desc(1, 7, 101, "App", "Menu"),
            desc(2, 7, 0, "App", "Main"),
            desc(3, 8, -1, "Desktop", "Wallpaper"),
            desc(4, 8, 25, "Status", "Bar"),
            off_screen,
            desc(6, 9, 0, "Editor", "Doc"),
        ]);
        let ids: Vec<u32> = filtered.iter().map(|w| w.window_id).collect();
        assert_eq!(ids, vec![2, 5, 6]);
        assert_eq!(filtered[0].pid, 7);
        assert_eq!(filtered[0].app_name, "App");
        assert_eq!(filtered[0].title, "Main");
        assert_eq!(filtered[0].layer, 0);
        assert!(filtered[0].z_index.is_none());
        assert!(filtered[0].current_space_id.is_none());
        assert!(filtered[0].on_current_space.is_none());
        assert!(filtered[0].space_ids.is_none());
        assert!(!filtered[1].is_on_screen);
        assert_eq!(filtered[2].title, "Doc");
    }

    #[test]
    fn event_driven_sample_skips_full_scans_unless_structure_or_focus_changes() {
        use cua_driver_core::desktop_state::Event;

        assert!(should_use_event_driven_sample(
            false,
            MacReport::Sample,
            true
        ));
        assert!(!should_use_event_driven_sample(
            true,
            MacReport::Sample,
            true
        ));
        assert!(!should_use_event_driven_sample(
            false,
            MacReport::Sample,
            false
        ));
        assert!(!should_use_event_driven_sample(
            false,
            MacReport::Wait(Duration::from_millis(50)),
            true
        ));

        let state = DesktopState::default();
        state.publish(Event::Connected);
        let base = state.snapshot();

        let make_snap = |has_baseline: bool| {
            let mut s = snapshot_with_plan(MacReport::Sample, Some(7));
            s.event_driven = true;
            s.has_baseline = has_baseline;
            if has_baseline {
                s.window_ids.insert(1);
            }
            s.start_epoch = base.epoch;
            s.start_windows_epoch = base.windows_epoch;
            s.start_focus_epoch = base.focus_epoch;
            s
        };

        // Cold epoch cache captures once to establish the pre-action set;
        // subsequent baselines without a cached on-screen list reuse it with
        // zero full scans and resolve `previous` via targeted `describe`.
        let known_cache = KnownWindowsCache::default();
        let mut cold_cache = OnScreenWindows::default();
        let mut cold = make_snap(false);
        let mut cold_captures = 0usize;
        cold.populate_baseline_with(
            (&state, Some(&known_cache)),
            false,
            None,
            &mut cold_cache,
            || {
                cold_captures += 1;
                vec![desc(1, 7, 0, "Safari", "Main")]
            },
            |_| panic!("cold capture resolves previous from full scan"),
        );
        assert_eq!(cold_captures, 1);
        assert!(cold.has_baseline);

        let mut cache = OnScreenWindows::default();
        let mut s = make_snap(false);
        let mut described = 0usize;
        s.populate_baseline_with(
            (&state, Some(&known_cache)),
            false,
            Some(Window { pid: 7, id: 2 }),
            &mut cache,
            || panic!("warm event-driven baseline must not scan all on-screen windows"),
            |id| {
                described += 1;
                Some(desc(id, 7, 0, "Safari", "Save"))
            },
        );
        assert_eq!(described, 1);
        assert!(!s.has_baseline);
        assert_eq!(s.known_window_ids, Some(HashSet::from([1])));
        assert_eq!(s.earlier.len(), 1);
        assert_eq!(s.earlier[0].window_id, 2);
        assert!(cache.as_deref().is_none());

        // Quiet action performs zero full scans, zero frontmost reads, zero describes.
        let quiet = make_snap(false).report_with(
            (&state, Some(&known_cache)),
            Duration::from_secs(1),
            MacReport::Sample,
            || panic!("quiet event-driven sample must not scan all windows"),
            || panic!("quiet event-driven sample must not read frontmost"),
            |_| panic!("quiet event-driven sample must not describe windows"),
        );
        assert!(!quiet.needs_restore());
        assert!(quiet.new_windows.is_empty());

        // Focus-only event checks frontmost without scanning all windows.
        state.publish(Event::Focus(Window { pid: 8, id: 0 }));
        let mut front_reads = 0usize;
        let focus_only = make_snap(false).report_with(
            (&state, Some(&known_cache)),
            Duration::from_secs(1),
            MacReport::Sample,
            || panic!("focus-only change must not scan all windows"),
            || {
                front_reads += 1;
                Some(8)
            },
            |_| panic!("focus-only change must not describe windows"),
        );
        assert_eq!(front_reads, 1);
        assert!(focus_only.foreground_changed);
        assert!(focus_only.new_windows.is_empty());

        // Close-only structural event produces no false new windows.
        let before_close = state.snapshot();
        state.publish(Event::Close(Window { pid: 7, id: 1 }));
        let mut close_snap = make_snap(false);
        close_snap.start_epoch = before_close.epoch;
        close_snap.start_windows_epoch = before_close.windows_epoch;
        close_snap.start_focus_epoch = before_close.focus_epoch;
        let closed = close_snap.report_with(
            (&state, Some(&known_cache)),
            Duration::from_secs(1),
            MacReport::Sample,
            || panic!("close-only without baseline must not scan all windows"),
            || panic!("close-only must not read frontmost"),
            |_| panic!("close-only must not describe windows"),
        );
        assert!(!closed.needs_restore());

        // Open event without baseline uses targeted describe_window and filters daemon PIDs.
        let before_open = state.snapshot();
        let daemon_pid = std::process::id() as i32;
        state.publish(Event::Open(Window {
            pid: daemon_pid as u32,
            id: 50,
        }));
        state.publish(Event::Open(Window { pid: 7, id: 51 }));
        let mut open_snap = make_snap(false);
        open_snap.start_epoch = before_open.epoch;
        open_snap.start_windows_epoch = before_open.windows_epoch;
        open_snap.start_focus_epoch = before_open.focus_epoch;
        let mut describe_ids = Vec::new();
        let opened = open_snap.report_with(
            (&state, Some(&known_cache)),
            Duration::from_secs(1),
            MacReport::Sample,
            || panic!("open event without baseline must use targeted describe"),
            || panic!("open event without focus change must not read frontmost"),
            |id| {
                describe_ids.push(id);
                if id == 50 {
                    Some(desc(50, daemon_pid, 0, "Cua Driver", ""))
                } else {
                    Some(desc(51, 7, 0, "Safari", "Downloads"))
                }
            },
        );
        assert_eq!(describe_ids, vec![50, 51]);
        assert_eq!(opened.new_windows.len(), 1);
        assert_eq!(opened.new_windows[0].window_id, 51);
        assert!(!opened.foreground_changed);

        // Open event with baseline runs `observe` and diffs accurately.
        let mut observed = 0usize;
        let mut with_base = make_snap(true);
        with_base.start_epoch = before_open.epoch;
        with_base.start_windows_epoch = before_open.windows_epoch;
        with_base.start_focus_epoch = before_open.focus_epoch;
        let diffed = with_base.report_with(
            (&state, Some(&known_cache)),
            Duration::from_secs(1),
            MacReport::Sample,
            || {
                observed += 1;
                (
                    vec![
                        win(1, 7, "Safari", "Main"),
                        win(51, 7, "Safari", "Downloads"),
                    ],
                    Some(7),
                )
            },
            || Some(7),
            |_| None,
        );
        assert_eq!(observed, 1);
        assert_eq!(diffed.new_windows.len(), 1);
        assert_eq!(diffed.new_windows[0].window_id, 51);
    }

    #[test]
    fn event_driven_sample_without_baseline_scans_on_window_list_disconnected_and_zero_id_modal() {
        use cua_driver_core::desktop_state::Event;

        let daemon_pid = std::process::id() as i32;
        let state = DesktopState::default();
        state.publish(Event::Connected);
        let known_cache = KnownWindowsCache::default();

        let seed = state.snapshot();
        known_cache.record_if_unchanged(&state, seed.windows_epoch, &HashSet::from([1, 99]));

        let make_warm_snap = |snap_state: cua_driver_core::desktop_state::DesktopSnapshot| {
            let mut s = snapshot_with_plan(MacReport::Sample, Some(7));
            s.event_driven = true;
            s.start_epoch = snap_state.epoch;
            s.start_windows_epoch = snap_state.windows_epoch;
            s.start_focus_epoch = snap_state.focus_epoch;
            let mut on_screen = OnScreenWindows::default();
            s.populate_baseline_with(
                (&state, Some(&known_cache)),
                false,
                None,
                &mut on_screen,
                || panic!("warm known-windows cache must not scan"),
                |_| panic!("no previous open to describe"),
            );
            assert!(!s.has_baseline);
            s
        };

        // 1. AXSheetCreated -> Event::WindowList with has_baseline == false.
        let s_sheet = make_warm_snap(state.snapshot());
        state.publish(Event::WindowList);
        let mut sheet_scans = 0usize;
        let sheet_changes = s_sheet.report_with(
            (&state, Some(&known_cache)),
            Duration::from_secs(1),
            MacReport::Sample,
            || {
                sheet_scans += 1;
                (
                    vec![
                        win(1, 7, "App", "Main"),
                        win(2, 7, "App", "Sheet"),
                        win(99, 8, "Other", "Existing"),
                        win(500, daemon_pid, "Cua Driver", ""),
                    ],
                    Some(7),
                )
            },
            || panic!("observe() already returns frontmost"),
            |_| panic!("needs_full_scan must diff via observe()"),
        );
        assert_eq!(sheet_scans, 1);
        assert_eq!(sheet_changes.new_windows.len(), 1);
        assert_eq!(sheet_changes.new_windows[0].window_id, 2);
        assert!(!sheet_changes.foreground_changed);

        // 2. Zero-id Modal with has_baseline == false (also verifies known_cache
        //    was refreshed to {1, 2, 99} by the WindowList scan above).
        let s_modal = make_warm_snap(state.snapshot());
        state.publish(Event::Modal(Window { pid: 7, id: 0 }));
        let mut modal_scans = 0usize;
        let modal_changes = s_modal.report_with(
            (&state, Some(&known_cache)),
            Duration::from_secs(1),
            MacReport::Sample,
            || {
                modal_scans += 1;
                (
                    vec![
                        win(1, 7, "App", "Main"),
                        win(2, 7, "App", "Sheet"),
                        win(3, 7, "App", "Confirm"),
                        win(99, 8, "Other", "Existing"),
                    ],
                    Some(7),
                )
            },
            || panic!("observe() already returns frontmost"),
            |_| panic!("zero-id modal must diff via observe()"),
        );
        assert_eq!(modal_scans, 1);
        assert_eq!(modal_changes.new_windows.len(), 1);
        assert_eq!(modal_changes.new_windows[0].window_id, 3);

        // 3. Incremental Open/Close between actions updates known_cache without scanning.
        state.publish(Event::Open(Window { pid: 7, id: 4 }));
        state.publish(Event::Close(Window { pid: 7, id: 3 }));
        let s_disc = make_warm_snap(state.snapshot());
        assert_eq!(s_disc.known_window_ids, Some(HashSet::from([1, 2, 4, 99])));

        // 4. Event::Disconnected with has_baseline == false reports new windows
        //    and foreground change, and clears the cached window-id set.
        state.publish(Event::Disconnected);
        let mut disc_scans = 0usize;
        let disc_changes = s_disc.report_with(
            (&state, Some(&known_cache)),
            Duration::from_secs(1),
            MacReport::Sample,
            || {
                disc_scans += 1;
                (
                    vec![
                        win(1, 7, "App", "Main"),
                        win(2, 7, "App", "Sheet"),
                        win(4, 7, "App", "Doc"),
                        win(5, 8, "Other", "Popup"),
                        win(99, 8, "Other", "Existing"),
                    ],
                    Some(8),
                )
            },
            || panic!("observe() already returns frontmost"),
            |_| panic!("Disconnected must diff via observe()"),
        );
        assert_eq!(disc_scans, 1);
        assert_eq!(disc_changes.new_windows.len(), 1);
        assert_eq!(disc_changes.new_windows[0].window_id, 5);
        assert!(disc_changes.foreground_changed);
        state.publish(Event::Connected);
        let reconnected = state.snapshot();
        assert!(known_cache
            .ids_at(&state, reconnected.epoch, reconnected.windows_epoch)
            .is_none());
    }

    #[test]
    fn try_detect_quiet_finishes_inline_only_when_epochs_and_connection_are_unchanged() {
        use cua_driver_core::desktop_state::Event;

        let state = DesktopState::default();
        state.publish(Event::Connected);
        let base = state.snapshot();

        let make = || {
            let mut s = snapshot_with_plan(MacReport::Sample, Some(7));
            s.event_driven = true;
            s.timeout = Duration::ZERO;
            s.start_epoch = base.epoch;
            s.start_windows_epoch = base.windows_epoch;
            s.start_focus_epoch = base.focus_epoch;
            s.earlier.push(WindowEvent {
                window_id: 9,
                pid: 7,
                app_name: "App".into(),
                title: "Earlier".into(),
            });
            s
        };

        // Quiet: completes inline and preserves `earlier`.
        let mut quiet = make();
        let changes = quiet.try_detect_quiet_with(&state).expect("quiet inline");
        assert!(!changes.needs_restore());
        assert_eq!(changes.earlier_new_windows.len(), 1);
        assert_eq!(changes.earlier_new_windows[0].window_id, 9);

        // Focus change: returns None without consuming `earlier`, so the caller
        // can hand `self` to `spawn_blocking(move || self.detect())`.
        let mut dirty_focus = make();
        state.publish(Event::Focus(Window { pid: 8, id: 0 }));
        assert!(dirty_focus.try_detect_quiet_with(&state).is_none());
        assert_eq!(dirty_focus.earlier.len(), 1);

        // Window change: returns None without consuming `earlier`.
        let before_win = state.snapshot();
        let mut dirty_win = make();
        dirty_win.start_epoch = before_win.epoch;
        dirty_win.start_windows_epoch = before_win.windows_epoch;
        dirty_win.start_focus_epoch = before_win.focus_epoch;
        state.publish(Event::Open(Window { pid: 7, id: 12 }));
        assert!(dirty_win.try_detect_quiet_with(&state).is_none());
        assert_eq!(dirty_win.earlier.len(), 1);

        // Disconnected: returns None without consuming `earlier`.
        let before_disc = state.snapshot();
        let mut dirty_disc = make();
        dirty_disc.start_epoch = before_disc.epoch;
        dirty_disc.start_windows_epoch = before_disc.windows_epoch;
        dirty_disc.start_focus_epoch = before_disc.focus_epoch;
        state.publish(Event::Disconnected);
        assert!(dirty_disc.try_detect_quiet_with(&state).is_none());
        assert_eq!(dirty_disc.earlier.len(), 1);
    }

    #[test]
    fn incremental_known_windows_replay_does_not_keep_popup_cache_fresh() {
        use cua_driver_core::desktop_state::Event;

        let state = DesktopState::default();
        state.publish(Event::Connected);
        let cache = KnownWindowsCache::default();
        let t0 = Instant::now();

        let seed = state.snapshot();
        cache.record_if_unchanged(&state, seed.windows_epoch, &HashSet::from([10]));
        let stamp = cache.begin_popup_scan_with(&state, Some(42));
        cache.finish_popup_scan_with(
            &state,
            stamp,
            Some(42),
            &[desc(10, 42, 0, "App", "Main")],
            t0,
        );
        assert!(cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));

        // An incremental window open advances `windows_epoch`. Replaying it via
        // `ids_at` updates `KnownWindows` without marking `KnownPopups` fresh.
        state.publish(Event::Open(Window { pid: 42, id: 11 }));
        let after = state.snapshot();
        assert_eq!(
            cache.ids_at(&state, after.epoch, after.windows_epoch),
            Some(HashSet::from([10, 11]))
        );
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));
    }

    #[test]
    fn known_popups_cache_fails_closed_on_changes_disconnect_and_racing_scan() {
        use cua_driver_core::desktop_state::Event;

        let state = DesktopState::default();
        let cache = KnownWindowsCache::default();
        let t0 = Instant::now();
        let main = desc(10, 42, 0, "App", "Main");
        let untitled = desc(10, 42, 0, "App", "");
        let popup = desc(20, 42, 101, "App", "Menu");

        // Cold or disconnected fails closed and refuses to record.
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));
        let disc_stamp = cache.begin_popup_scan_with(&state, Some(42));
        cache.finish_popup_scan_with(
            &state,
            disc_stamp,
            Some(42),
            std::slice::from_ref(&main),
            t0,
        );
        state.publish(Event::Connected);
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));

        // Empty scan (e.g. null CGWindowListCopyWindowInfo) is never cached.
        let empty_stamp = cache.begin_popup_scan_with(&state, Some(42));
        cache.finish_popup_scan_with(&state, empty_stamp, Some(42), &[], t0);
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));

        // Connected scan with only the titled target hits for that pid.
        let stamp = cache.begin_popup_scan_with(&state, Some(42));
        cache.finish_popup_scan_with(&state, stamp, Some(42), std::slice::from_ref(&main), t0);
        assert!(cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));
        // Wrong or missing watched pid fails closed.
        assert!(!cache.has_no_own_popup_with(&state, Some(99), (42, 10), KNOWN_POPUPS_TTL, t0));
        assert!(!cache.has_no_own_popup_with(&state, None, (42, 10), KNOWN_POPUPS_TTL, t0));
        // Expiry fails closed.
        assert!(!cache.has_no_own_popup_with(
            &state,
            Some(42),
            (42, 10),
            KNOWN_POPUPS_TTL,
            t0 + KNOWN_POPUPS_TTL,
        ));

        // Lock-free popup invalidation (e.g. passive AXWindowCreated) fails closed.
        cache.invalidate_popups();
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));

        // Racing invalidation during a scan prevents caching the stale snapshot.
        let racing = cache.begin_popup_scan_with(&state, Some(42));
        cache.invalidate_popups();
        cache.finish_popup_scan_with(&state, racing, Some(42), std::slice::from_ref(&main), t0);
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));

        // Menu open bumps windows_epoch and sets `menu`; both fail closed.
        let stamp = cache.begin_popup_scan_with(&state, Some(42));
        cache.finish_popup_scan_with(&state, stamp, Some(42), std::slice::from_ref(&main), t0);
        assert!(cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));
        state.publish(Event::Menu(Window { pid: 42, id: 10 }, true));
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));
        // Even a fresh scan while `menu` is still open fails closed until menu closes.
        let menu_stamp = cache.begin_popup_scan_with(&state, Some(42));
        cache.finish_popup_scan_with(
            &state,
            menu_stamp,
            Some(42),
            std::slice::from_ref(&main),
            t0,
        );
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));
        state.publish(Event::Menu(Window { pid: 42, id: 10 }, false));
        assert!(cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));

        // Recording a popup candidate for pid fails closed even when epoch matches.
        let stamp = cache.begin_popup_scan_with(&state, Some(42));
        cache.finish_popup_scan_with(&state, stamp, Some(42), &[popup, main], t0);
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));

        // An untitled target window is not treated as a popup over itself, but
        // still fails closed when clicking a different window of the same pid.
        let stamp = cache.begin_popup_scan_with(&state, Some(42));
        cache.finish_popup_scan_with(&state, stamp, Some(42), &[untitled], t0);
        assert!(cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 11), KNOWN_POPUPS_TTL, t0));

        // Event::WindowList (AXSheetCreated) and Disconnect/Reconnect fail closed.
        state.publish(Event::WindowList);
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));
        let stamp = cache.begin_popup_scan_with(&state, Some(42));
        cache.finish_popup_scan_with(
            &state,
            stamp,
            Some(42),
            &[desc(10, 42, 0, "App", "Main")],
            t0,
        );
        state.publish(Event::Disconnected);
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));
        state.publish(Event::Connected);
        assert!(!cache.has_no_own_popup_with(&state, Some(42), (42, 10), KNOWN_POPUPS_TTL, t0));
    }
}
