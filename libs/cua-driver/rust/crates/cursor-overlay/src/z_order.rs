// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Cross-platform contract for keeping the agent-cursor overlay at z+1 of
//! the application under test.
//!
//! Each platform crate owns a concrete [`ZOrderEnforcer`] that holds the
//! overlay's native window handle and is driven by the platform's existing
//! tick cadence (Win32 `WM_TIMER`, macOS render frame, X11 render thread).
//! `reassert` is the single named seam where a future OS-event-driven
//! observer (`SetWinEventHook(EVENT_OBJECT_REORDER)`, AppKit
//! `NSWindowDidChangeOcclusionState`, X11 `SubstructureNotifyMask`) can
//! replace the polling implementation without touching the render loops.
//!
//! ## Contract
//!
//! - `target = Some(wid)` — the overlay must sit **one stacking position
//!   above** the native window identified by `wid` (HWND root on Windows,
//!   `CGWindowID` on macOS, X11 XID on Linux). If a third window is
//!   currently above the target, the overlay must appear **below** it so
//!   the user's foreground keeps rendering on top of the synthetic cursor.
//!   A popup the target's own app opened above it (context menu, dropdown)
//!   is part of the application under test, not a third window: the overlay
//!   sits one position above that popup instead, entering the always-on-top
//!   band only while the popup itself is there. Windows implements this today.
//!
//! - `target = None` — the overlay must reliably sit at the top of the
//!   **non-topmost** band. It must never remain persistently promoted into the
//!   OS "always-on-top" band. A platform may use a non-activating transient
//!   transition through that band when required to defeat a foreground lock,
//!   provided the operation ends in the ordinary band.
//!
//! - `wid` no longer maps to a live on-screen window (the action closed or
//!   hid it): keep the overlay's current stacking for this tick, because the
//!   `None` behaviour would lift the cursor above the user's foreground
//!   windows. Do not error; the next tick may have a new target.
//!   Platform limitation: only macOS does this today. Windows and X11 still
//!   fall back to the `None` behaviour for a destroyed target, so on those
//!   platforms a closed target raises the overlay to the top of the normal
//!   band on each reassertion until an action names a new target. They treat
//!   a hidden but still existing target as live and keep pinning above it.
//!
//! - Implementations must be cheap and idempotent. `reassert` is called
//!   on every render tick; doing redundant work is acceptable, but
//!   side effects (focus changes, activations, animations) are not.

use std::time::{Duration, Instant};

/// The slot a renderer last put its overlay in, and when. Restacking is not a
/// pixel change, so a renderer asks on frames that paint nothing too.
#[derive(Debug, Default)]
pub struct PinSlot {
    target: Option<u64>,
    asserted: Option<Instant>,
}

impl PinSlot {
    /// Whether to put the overlay above `target` now: at once when it is a new
    /// target or `now_needed`, otherwise once `period` has passed since the last
    /// time, if the overlay may have left its slot.
    pub fn due(
        &mut self,
        target: Option<u64>,
        now: Instant,
        period: Duration,
        now_needed: bool,
        may_have_left: impl FnOnce() -> bool,
    ) -> bool {
        let moved = std::mem::replace(&mut self.target, target) != target;
        let late = self.asserted.is_none_or(|at| now >= at + period);
        let due = moved || now_needed || (late && may_have_left());
        if due {
            self.asserted = Some(now);
        }
        due
    }

    /// When a renderer that parks has to ask again.
    pub fn next(&self, now: Instant, period: Duration) -> Instant {
        self.asserted.map_or(now, |at| at + period)
    }
}

/// Keeps the overlay window at z+1 of `target`.
///
/// See the [module-level docs](self) for the full behavioural contract.
///
/// The trait is deliberately not `Send + 'static` — each platform's
/// enforcer is owned by exactly one thread (the overlay render thread)
/// and can borrow platform handles (e.g. the X11 `Connection`) that
/// aren't easily made `'static`. Cross-thread setup is handled by each
/// platform's own static / `OnceLock`.
pub trait ZOrderEnforcer {
    /// Re-pin the overlay so it sits just above `target` (or at the top
    /// of the non-topmost band when `target` is `None`).
    ///
    /// Called from the platform render thread on every tick.
    fn reassert(&self, target: Option<u64>);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_target_is_followed_at_once_and_a_kept_one_once_per_period() {
        let (start, period) = (Instant::now(), Duration::from_millis(80));
        let at = |ms| start + Duration::from_millis(ms);
        let mut slot = PinSlot::default();
        assert_eq!(slot.next(start, period), start);
        assert!(!slot.due(None, at(0), period, false, || false));
        assert!(slot.due(Some(7), at(0), period, false, || false));
        assert_eq!(slot.next(start, period), at(80));
        for (target, ms, needed, left, due) in [
            (Some(7), 40, false, true, false),
            (Some(7), 80, false, false, false),
            (Some(7), 90, false, true, true),
            (Some(7), 100, false, true, false),
            (Some(7), 101, true, false, true),
            (Some(9), 102, false, false, true),
            (None, 103, false, false, true),
        ] {
            assert_eq!(
                slot.due(target, at(ms), period, needed, || left),
                due,
                "{target:?} at {ms} ms"
            );
        }
    }
}
