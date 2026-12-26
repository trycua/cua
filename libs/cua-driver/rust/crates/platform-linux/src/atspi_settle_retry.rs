// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Pure budget and retry decisions for Linux AT-SPI cold-bridge discovery and
//! woken Chromium `DocumentWeb` settling.
//!
//! Kept un-gated so unit tests verify the budget arithmetic and process-scoped
//! retry transitions on every host.

use std::time::Duration;

/// Longest wait for a woken Chromium tree to publish its page. A tab without
/// content (`about:blank` or chrome-only dialog) never does, and costs this
/// once per window. Sized so a default 1 000 ms walk still fits the full
/// settle window inside `within_half_budget` after initial D-Bus app/frame
/// resolution (~20-200 ms) without racing the outer half-budget timeout.
pub(crate) const CHROMIUM_TREE_SETTLE: Duration = Duration::from_millis(350);
pub(crate) const CHROMIUM_TREE_POLL: Duration = Duration::from_millis(25);

pub(crate) const COLD_BRIDGE_MAX_ATTEMPTS: usize = 4;
pub(crate) const COLD_BRIDGE_RETRY_BACKOFF: Duration = Duration::from_millis(150);

/// Compute `(window, full_window)` for `settle_woken_chromium_tree` given the
/// walk's remaining budget and per-call D-Bus cap.
///
/// The caller awaits `OnceCell::get_or_try_init` inside `within_half_budget`,
/// which applies an outer `tokio::time::timeout` of
/// `remaining.min(call_timeout) / 2`. Leaving one poll interval of headroom
/// lets the owner task finish its final probe and store `Ok(())` in the
/// `OnceCell` instead of being cancelled at the same instant by the outer
/// timeout. When `full_window` is false (a short caller budget), an unpopulated
/// document returns `Err` so a later full-budget walk still retries the settle.
pub(crate) fn chromium_settle_window(
    remaining: Duration,
    call_timeout: Duration,
) -> (Duration, bool) {
    let outer_half = remaining.min(call_timeout) / 2;
    let available = outer_half.saturating_sub(CHROMIUM_TREE_POLL);
    let window = CHROMIUM_TREE_SETTLE.min(available);
    let full_window = window >= CHROMIUM_TREE_SETTLE;
    (window, full_window)
}

/// Number of `walk_tree_bounded_within` attempts for a target `(pid, xid)`.
///
/// Freshly launched Qt6/GTK processes register their AT-SPI tree lazily and get
/// [`COLD_BRIDGE_MAX_ATTEMPTS`] attempts; once a live process instance has
/// either published children or exhausted the full cold-bridge retry window,
/// subsequent reads run a single pass without repeating 450 ms of backoff.
pub(crate) fn cold_bridge_max_attempts(is_bridge_warm: bool) -> usize {
    if is_bridge_warm {
        1
    } else {
        COLD_BRIDGE_MAX_ATTEMPTS
    }
}

/// Whether `(pid, xid)` should transition to warm in the AT-SPI cold-bridge
/// retry tracker after an attempt completes.
pub(crate) fn should_mark_bridge_warm(
    attempt: usize,
    settled_non_root: bool,
    truncated: bool,
    native_failed: bool,
    kwin_unmatched: bool,
) -> bool {
    if truncated || native_failed || kwin_unmatched {
        return false;
    }
    settled_non_root || attempt + 1 >= COLD_BRIDGE_MAX_ATTEMPTS
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::walk_budget::cold_start::ColdStartTracker;

    const CALL_TIMEOUT: Duration = Duration::from_secs(3);

    #[test]
    fn default_1000ms_walk_after_dbus_setup_still_latches_full_chromium_settle() {
        // After 10-200 ms of app lookup, frame resolution, and wake_once on a
        // default 1 000 ms walk, remaining budget is 800-990 ms. The settle
        // window must reach CHROMIUM_TREE_SETTLE while finishing strictly inside
        // within_half_budget (remaining / 2) so OnceCell latches Ok(()).
        for setup_ms in [0_u64, 15, 50, 120, 200] {
            let remaining = Duration::from_millis(1_000 - setup_ms);
            let outer_half = remaining.min(CALL_TIMEOUT) / 2;
            let (window, full_window) = chromium_settle_window(remaining, CALL_TIMEOUT);
            assert!(
                full_window,
                "setup_ms={setup_ms} must still grant a full settle window"
            );
            assert_eq!(window, CHROMIUM_TREE_SETTLE);
            assert!(
                window + CHROMIUM_TREE_POLL <= outer_half,
                "settle window {window:?} must leave headroom inside outer timeout {outer_half:?}"
            );
        }
    }

    #[test]
    fn short_walk_budget_cuts_settle_short_and_preserves_retry() {
        let remaining = Duration::from_millis(300);
        let (window, full_window) = chromium_settle_window(remaining, CALL_TIMEOUT);
        assert!(!full_window);
        assert_eq!(window, Duration::from_millis(125));
    }

    #[test]
    fn cold_bridge_retry_runs_once_per_process_window_and_resets_on_pid_reuse() {
        let mut tracker = ColdStartTracker::new();
        let (pid, xid, instance_a, instance_b) = (4242, 0x200_0001, Some(91_001), Some(91_002));

        // First read of a root-only window (e.g. xfdesktop) or non-AT-SPI X11
        // window runs all 4 cold-bridge attempts, then marks warm on attempt 3.
        assert_eq!(
            cold_bridge_max_attempts(tracker.is_warm(pid, xid, instance_a)),
            COLD_BRIDGE_MAX_ATTEMPTS
        );
        for attempt in 0..(COLD_BRIDGE_MAX_ATTEMPTS - 1) {
            assert!(!should_mark_bridge_warm(
                attempt, false, false, false, false
            ));
        }
        assert!(should_mark_bridge_warm(
            COLD_BRIDGE_MAX_ATTEMPTS - 1,
            false,
            false,
            false,
            false
        ));
        tracker.mark_warm(pid, xid, instance_a);

        // Subsequent reads of the same live (pid, xid) skip the 450 ms retry loop.
        assert_eq!(
            cold_bridge_max_attempts(tracker.is_warm(pid, xid, instance_a)),
            1
        );

        // Another window of the same process still gets its own cold retry.
        assert_eq!(
            cold_bridge_max_attempts(tracker.is_warm(pid, xid + 1, instance_a)),
            COLD_BRIDGE_MAX_ATTEMPTS
        );

        // Truncated, D-Bus-failed, or KWin-unmatched walks never mark warm.
        assert!(!should_mark_bridge_warm(3, true, true, false, false));
        assert!(!should_mark_bridge_warm(3, true, false, true, false));
        assert!(!should_mark_bridge_warm(3, false, false, false, true));

        // Early non-root settlement marks warm immediately without needing 4 attempts.
        assert!(should_mark_bridge_warm(0, true, false, false, false));

        // PID reuse resets tracking to cold.
        assert_eq!(
            cold_bridge_max_attempts(tracker.is_warm(pid, xid, instance_b)),
            COLD_BRIDGE_MAX_ATTEMPTS
        );
    }
}
