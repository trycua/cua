// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The longer budget a window's first accessibility walk gets, and which
//! windows have had it. An application can build its tree only once it is
//! asked, so a first read that shares the warm default runs out before the
//! tree exists. Adapters say which process a window belongs to and whether it
//! is Chromium.

use super::CHROMIUM_COLD_START_TIMEOUT_MS;
use crate::walk_defaults::WalkDefaults;
use std::collections::HashMap;

/// First-read budget (ms) of a window that is not Chromium when neither a
/// per-call `timeout_ms` nor a saved `get_window_state.timeout_ms` is set
/// (#4375).
pub const COLD_START_TIMEOUT_MS: u64 = 2_000;

/// Upper bound on the windows kept in [`ColdStartTracker`] so a long-lived
/// daemon never grows the map without bound.
const MAX_TRACKED_WINDOWS: usize = 1_024;

/// Bounded per-runtime tracker of `(pid, window_id)` pairs that have already
/// completed a semantic snapshot for their current process lifetime.
///
/// Each entry also holds the process instance, such as its kernel start time,
/// so an exited-and-reused PID, even one with the same `window_id`, is cold
/// again rather than inheriting a stale warm mark.
#[derive(Debug)]
pub struct ColdStartTracker {
    /// `(pid, window_id) -> (process_instance_id, insertion_seq)`.
    warm: HashMap<(u32, u64), (u64, u64)>,
    next_seq: u64,
    capacity: usize,
}

impl Default for ColdStartTracker {
    fn default() -> Self {
        Self::new()
    }
}

impl ColdStartTracker {
    pub fn new() -> Self {
        Self::with_capacity(MAX_TRACKED_WINDOWS)
    }

    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            warm: HashMap::new(),
            next_seq: 0,
            capacity,
        }
    }

    /// Whether `(pid, window_id)` is warm for `instance_id`. An unreadable
    /// `instance_id` (`None`) fails safe as cold. A mismatched `instance_id`
    /// indicates PID reuse and evicts every stale entry recorded for `pid`.
    pub fn is_warm(&mut self, pid: u32, window_id: u64, instance_id: Option<u64>) -> bool {
        let Some(instance_id) = instance_id else {
            return false;
        };
        match self.warm.get(&(pid, window_id)).copied() {
            Some((recorded, _)) if recorded == instance_id => true,
            Some(_) => {
                self.warm.retain(|&(entry_pid, _), &mut (recorded, _)| {
                    entry_pid != pid || recorded == instance_id
                });
                false
            }
            None => false,
        }
    }

    /// Record `(pid, window_id)` as warm for `instance_id`, clearing any stale
    /// entries for an earlier process that held `pid`. An unreadable
    /// `instance_id` (`None`) is never cached.
    pub fn mark_warm(&mut self, pid: u32, window_id: u64, instance_id: Option<u64>) {
        let Some(instance_id) = instance_id else {
            return;
        };
        if self.capacity == 0 {
            return;
        }
        self.warm.retain(|&(entry_pid, _), &mut (recorded, _)| {
            entry_pid != pid || recorded == instance_id
        });
        let key = (pid, window_id);
        if !self.warm.contains_key(&key) && self.warm.len() >= self.capacity {
            if let Some(oldest) = self
                .warm
                .iter()
                .min_by_key(|(_, &(_, seq))| seq)
                .map(|(&entry_key, _)| entry_key)
            {
                self.warm.remove(&oldest);
            }
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.warm.insert(key, (instance_id, seq));
    }
}

/// First-read budget (ms) for a cold window when no explicit or saved
/// `timeout_ms` applies.
pub fn cold_start_budget_ms(is_chromium: bool) -> u64 {
    if is_chromium {
        CHROMIUM_COLD_START_TIMEOUT_MS
    } else {
        COLD_START_TIMEOUT_MS
    }
}

/// Resolve the effective `timeout_ms` for a `get_window_state` walk.
///
/// Explicit per-call `timeout_ms` always wins (clamped to the shared bounds),
/// followed by a saved `get_window_state.timeout_ms`, followed by the cold
/// first-read budget (4000 ms for Chromium/Electron, 2000 ms otherwise), and
/// finally `TIMEOUT_MS_DEFAULT` (1000 ms) for warm walks.
pub fn resolve_walk_timeout_ms(
    defaults: WalkDefaults,
    requested: Option<u64>,
    is_cold: bool,
    is_chromium: bool,
) -> u64 {
    defaults.resolve_timeout(
        requested,
        is_cold.then(|| cold_start_budget_ms(is_chromium)),
    )
}

/// Whether a finished walk should transition `(pid, window_id)` from cold to
/// warm.
///
/// - Capture-only previews, observation-only reads, and unscoped/failed walks
///   (`!published_snapshot`) never consume the cold-start budget.
/// - Complete walks and node-budget/huge-container cuts mark the window warm.
/// - `app_lookup_timeout` and `app_unresponsive` leave the window cold so it
///   can be retried once the app finishes launching or answers again.
/// - A plain `timeout` marks the window warm only when the walk already had at
///   least `cold_budget_ms`: a short explicit `timeout_ms` (e.g. 200 ms) does
///   not consume a later default call's cold-start budget, while a genuinely
///   huge window that exhausts the full cold budget falls back to 1000 ms so
///   subsequent reads do not stall repeatedly.
pub fn should_mark_warm(
    published_snapshot: bool,
    truncated: bool,
    truncation_reason: Option<&str>,
    effective_timeout_ms: u64,
    cold_budget_ms: u64,
) -> bool {
    if !published_snapshot {
        return false;
    }
    if !truncated {
        return true;
    }
    match truncation_reason {
        Some("timeout") => effective_timeout_ms >= cold_budget_ms,
        Some("app_lookup_timeout" | "app_unresponsive") => false,
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool_schema::TIMEOUT_MS_DEFAULT;

    #[test]
    fn cold_chromium_first_walk_gets_extended_budget_and_warm_returns_to_default() {
        let defaults = WalkDefaults::default();
        let mut tracker = ColdStartTracker::new();
        let (pid, xid, instance) = (42, 7, Some(1001));

        let cold = !tracker.is_warm(pid, xid, instance);
        assert!(cold);
        assert_eq!(
            resolve_walk_timeout_ms(defaults, None, cold, true),
            CHROMIUM_COLD_START_TIMEOUT_MS
        );

        assert!(should_mark_warm(
            true,
            false,
            None,
            CHROMIUM_COLD_START_TIMEOUT_MS,
            CHROMIUM_COLD_START_TIMEOUT_MS
        ));
        tracker.mark_warm(pid, xid, instance);

        let warm = !tracker.is_warm(pid, xid, instance);
        assert!(!warm);
        assert_eq!(
            resolve_walk_timeout_ms(defaults, None, warm, true),
            TIMEOUT_MS_DEFAULT
        );

        // A second window in the same Chromium process is still cold until read.
        assert!(!tracker.is_warm(pid, xid + 1, instance));
        assert_eq!(
            resolve_walk_timeout_ms(defaults, None, true, true),
            CHROMIUM_COLD_START_TIMEOUT_MS
        );
    }

    #[test]
    fn non_chromium_keeps_general_first_read_and_warm_default_budgets() {
        let defaults = WalkDefaults::default();
        assert_eq!(
            resolve_walk_timeout_ms(defaults, None, true, false),
            COLD_START_TIMEOUT_MS
        );
        assert_eq!(
            resolve_walk_timeout_ms(defaults, None, false, false),
            TIMEOUT_MS_DEFAULT
        );
    }

    #[test]
    fn explicit_caller_budget_and_saved_default_are_always_honored() {
        let defaults = WalkDefaults::default();
        for (cold, chromium) in [(true, true), (true, false), (false, true), (false, false)] {
            assert_eq!(
                resolve_walk_timeout_ms(defaults, Some(250), cold, chromium),
                250
            );
            assert_eq!(
                resolve_walk_timeout_ms(defaults, Some(7_500), cold, chromium),
                7_500
            );
        }

        let saved = WalkDefaults {
            timeout_ms: Some(1_500),
            ..WalkDefaults::default()
        };
        assert_eq!(resolve_walk_timeout_ms(saved, None, true, true), 1_500);
        assert_eq!(resolve_walk_timeout_ms(saved, None, false, false), 1_500);
        assert_eq!(
            resolve_walk_timeout_ms(saved, Some(3_000), true, true),
            3_000
        );
    }

    #[test]
    fn process_exit_and_pid_reuse_reset_cold_start_tracking() {
        let mut tracker = ColdStartTracker::new();
        tracker.mark_warm(99, 1, Some(500));
        tracker.mark_warm(99, 2, Some(500));
        assert!(tracker.is_warm(99, 1, Some(500)));
        assert!(tracker.is_warm(99, 2, Some(500)));

        // Unreadable /proc start time (e.g. exited process) never reports warm
        // and never caches a stale entry.
        assert!(!tracker.is_warm(99, 1, None));
        tracker.mark_warm(100, 1, None);
        assert!(!tracker.is_warm(100, 1, Some(1)));

        // New process reusing pid 99 (and even window_id 1) starts cold again
        // and evicts every sibling window from the prior process lifetime.
        assert!(!tracker.is_warm(99, 1, Some(600)));
        assert!(!tracker.is_warm(99, 1, Some(500)));
        assert!(!tracker.is_warm(99, 2, Some(500)));

        // Marking a new window for the reused PID also evicts earlier instances.
        tracker.mark_warm(77, 10, Some(1));
        tracker.mark_warm(77, 11, Some(2));
        assert!(!tracker.is_warm(77, 10, Some(1)));
        assert!(tracker.is_warm(77, 11, Some(2)));
    }

    #[test]
    fn tracker_evicts_oldest_entry_at_capacity() {
        let mut tracker = ColdStartTracker::with_capacity(2);
        tracker.mark_warm(1, 1, Some(10));
        tracker.mark_warm(2, 1, Some(20));
        tracker.mark_warm(3, 1, Some(30));

        assert!(!tracker.is_warm(1, 1, Some(10)));
        assert!(tracker.is_warm(2, 1, Some(20)));
        assert!(tracker.is_warm(3, 1, Some(30)));
    }

    #[test]
    fn should_mark_warm_handles_previews_short_explicit_timeouts_and_full_cold_cuts() {
        let cold_cap = CHROMIUM_COLD_START_TIMEOUT_MS;
        // Capture-only / observation-only / unscoped walk never consumes grace.
        assert!(!should_mark_warm(false, false, None, cold_cap, cold_cap));
        // Complete walk consumes grace even under a small explicit timeout.
        assert!(should_mark_warm(true, false, None, 200, cold_cap));
        // Node-budget / huge-container cuts mean the app already answered fast.
        assert!(should_mark_warm(
            true,
            true,
            Some("node_budget"),
            200,
            cold_cap
        ));
        assert!(should_mark_warm(
            true,
            true,
            Some("huge_container"),
            200,
            cold_cap
        ));
        // A timeout under an explicit budget smaller than the cold cap keeps
        // the window cold for a later default call.
        assert!(!should_mark_warm(
            true,
            true,
            Some("timeout"),
            200,
            cold_cap
        ));
        assert!(!should_mark_warm(
            true,
            true,
            Some("timeout"),
            COLD_START_TIMEOUT_MS,
            cold_cap
        ));
        // Exhausting the full cold cap marks warm so huge apps do not stall
        // every subsequent read.
        assert!(should_mark_warm(
            true,
            true,
            Some("timeout"),
            cold_cap,
            cold_cap
        ));
        // Lookup timeout / unresponsive leave the window cold.
        assert!(!should_mark_warm(
            true,
            true,
            Some("app_lookup_timeout"),
            cold_cap,
            cold_cap
        ));
        assert!(!should_mark_warm(
            true,
            true,
            Some("app_unresponsive"),
            cold_cap,
            cold_cap
        ));
    }
}
