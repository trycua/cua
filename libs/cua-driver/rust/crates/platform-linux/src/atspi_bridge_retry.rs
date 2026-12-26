// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Retry decisions for Linux AT-SPI cold-bridge discovery, un-gated so the
//! unit tests run on every host.

use std::time::Duration;

pub(crate) const COLD_BRIDGE_MAX_ATTEMPTS: usize = 4;
pub(crate) const COLD_BRIDGE_RETRY_BACKOFF: Duration = Duration::from_millis(150);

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
        assert!(!should_mark_bridge_warm(3, false, false, true, false));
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
