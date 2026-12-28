// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Moving the foreground. Adapters supply the native steps and reads. What an
//! observed fact means, how long it must hold and who may act meanwhile is
//! decided here.

use super::Dispatch;
use crate::lanes::DesktopLease;
use anyhow::{bail, Result};
use std::time::{Duration, Instant};

/// The one budget every cleanup gets once its action is over, even past
/// the action's deadline: held inputs are released first, then focus is
/// restored, all within this cap from the start of cleanup.
pub const CLEANUP_CAP: Duration = Duration::from_millis(500);
/// How long [`settled`] may take when the action allows it.
pub const SETTLE_CAP: Duration = Duration::from_secs(1);
/// The gap between two reads of a native fact that has no notification.
pub const POLL: Duration = Duration::from_millis(10);
const SETTLE_READS: usize = 5;
const SETTLE_INTERVAL: Duration = Duration::from_millis(30);

/// Read-only desktop operations share the loan's hard deadline. Native sends
/// also stop at their own action's deadline.
pub fn operation_deadline(cap: Duration) -> Instant {
    Dispatch::current().limit(Instant::now() + cap)
}

/// Registry workers already own the desktop lane. Standalone native calls
/// claim it here. A fresh focus check inside a running hold borrows
/// the outer lease and cannot release it on behalf of the caller. `wait`
/// pauses between two attempts, or refuses once its action is over.
pub fn hold(
    outer: Option<&DesktopLease>,
    mut wait: impl FnMut() -> Result<()>,
) -> Result<DesktopLease> {
    if let Some(lease) = outer {
        return Ok(lease.clone());
    }
    let dispatch = Dispatch::current();
    loop {
        if let Some(lease) = dispatch.try_lease() {
            return Ok(lease);
        }
        wait()?;
    }
}

/// Read `confirmed` back until it holds or `deadline` passes. The callback
/// receives the same absolute deadline for its own round trips. A window
/// system that accepts a request has not applied it: only the read-back says
/// it did.
pub fn confirm<E>(
    deadline: Instant,
    mut confirmed: impl FnMut(Instant) -> Result<bool, E>,
) -> Result<bool, E> {
    while Instant::now() < deadline {
        if confirmed(deadline)? {
            return Ok(Instant::now() < deadline);
        }
        std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
    Ok(false)
}

/// Read errors are inconclusive until the confirmation deadline. Only a
/// positive match of both PID and native window ID permits global input.
pub fn confirm_focus<T: PartialEq>(
    deadline: Instant,
    expected: T,
    read: impl Fn(Instant) -> Result<Option<T>>,
) -> bool {
    confirm(deadline, |deadline| {
        Ok::<_, ()>(read(deadline).is_ok_and(|seen| seen.as_ref() == Some(&expected)))
    })
    .unwrap_or(false)
}

/// Read `observe` until two consecutive reads agree on `key`, a few reads a
/// fixed interval apart. Callbacks receive `deadline` and must bound their
/// round trips by it; late results refuse with `unsettled`. Agreeing reads do
/// not prove an animation finished.
pub fn settled<T, K: PartialEq, E>(
    deadline: Instant,
    mut observe: impl FnMut(Instant) -> Result<T, E>,
    key: impl Fn(&T) -> K,
    unsettled: impl FnOnce() -> E,
) -> Result<T, E> {
    if Instant::now() >= deadline {
        return Err(unsettled());
    }
    let mut last = observe(deadline)?;
    for _ in 1..SETTLE_READS {
        if Instant::now() + SETTLE_INTERVAL > deadline {
            break;
        }
        std::thread::sleep(SETTLE_INTERVAL);
        if Instant::now() >= deadline {
            break;
        }
        let next = observe(deadline)?;
        if Instant::now() < deadline && key(&next) == key(&last) {
            return Ok(next);
        }
        last = next;
    }
    Err(unsettled())
}

/// Require an exact observed identity. A missing or mismatched one refuses;
/// focus or geometry cannot substitute for ownership.
pub fn identity<T: PartialEq>(expected: &T, observed: Option<&T>) -> Result<()> {
    if observed != Some(expected) {
        bail!("foreground_unavailable: the exact target identity was not observed");
    }
    Ok(())
}

/// The focus a restore leaves alone: focus that moved during the operation
/// to something that is neither the target nor the saved prior is the
/// user's newer choice. Returns that choice; `None` means restore.
pub fn newer_choice<T: PartialEq>(
    current: Option<T>,
    target: Option<T>,
    prior: Option<T>,
) -> Option<T> {
    current.filter(|current| Some(current) != target.as_ref() && Some(current) != prior.as_ref())
}

/// What an adapter observed about one point of window-coordinate input
/// against the target window's current geometry.
pub struct Point {
    /// The window still has the geometry the point was computed on. This is a
    /// snapshot check: it cannot see a move away and back between two reads.
    pub fresh: bool,
    /// The point lies on the window.
    pub on_window: bool,
    /// The output shows the window at the point.
    pub shown: bool,
    /// No other window may be above the window at the point.
    pub unobscured: bool,
}

/// Why a point of window-coordinate input is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Miss {
    Stale,
    OffWindow,
    Hidden,
    Obscured,
}

/// Whether a point reaches the target window: it must have been computed on
/// the window's current geometry, lie on the window, be shown, and not be
/// possibly covered by another window. The first fact that fails, in that
/// order, is the refusal.
pub fn reach(point: &Point) -> Result<(), Miss> {
    match point {
        Point { fresh: false, .. } => Err(Miss::Stale),
        Point {
            on_window: false, ..
        } => Err(Miss::OffWindow),
        Point { shown: false, .. } => Err(Miss::Hidden),
        Point {
            unobscured: false, ..
        } => Err(Miss::Obscured),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn in_a_second() -> Instant {
        Instant::now() + Duration::from_secs(1)
    }

    /// A lane of its own, so these tests do not wait on the process's.
    fn lane() -> Result<DesktopLease> {
        hold(None, || {
            std::thread::sleep(POLL);
            Ok(())
        })
    }

    #[test]
    fn confirm_reads_back_until_it_holds_and_never_starts_past_the_deadline() {
        let mut reads = 0;
        let deadline = in_a_second();
        let held = confirm(deadline, |received| {
            assert_eq!(received, deadline);
            reads += 1;
            Ok::<_, ()>(reads == 3)
        });
        assert_eq!((held, reads), (Ok(true), 3));
        let mut reads = 0;
        let expired = confirm(Instant::now(), |_| {
            reads += 1;
            Ok::<_, ()>(false)
        });
        assert_eq!((expired, reads), (Ok(false), 0));
        assert_eq!(
            confirm(in_a_second(), |_| Err::<bool, _>("unknown")),
            Err("unknown")
        );
    }

    #[test]
    fn a_late_focus_read_back_does_not_confirm_delivery() {
        let deadline = Instant::now() + Duration::from_millis(10);
        assert_eq!(
            confirm(deadline, |received| {
                assert_eq!(received, deadline);
                std::thread::sleep(Duration::from_millis(20));
                Ok::<_, ()>(true)
            }),
            Ok(false)
        );
    }

    #[test]
    fn only_the_exact_window_confirms_focus_and_a_failed_read_is_asked_again() {
        let reads = std::cell::Cell::new(0);
        assert!(confirm_focus(in_a_second(), (7, 1), |_| {
            reads.set(reads.get() + 1);
            match reads.get() {
                1 => bail!("busy"),
                2 => Ok(Some((7, 2))),
                3 => Ok(None),
                _ => Ok(Some((7, 1))),
            }
        }));
        assert_eq!(reads.get(), 4);
        let soon = Instant::now() + Duration::from_millis(15);
        assert!(!confirm_focus(soon, (7, 1), |_| Ok(Some((8, 1)))));
    }

    #[test]
    fn settle_returns_the_first_of_two_agreeing_reads_within_the_deadline() {
        let mut reads = 0;
        let mut observe = |_| {
            reads += 1;
            Ok::<_, &str>(reads.min(2))
        };
        let settling = settled(in_a_second(), &mut observe, |read| *read, || "unsettled");
        assert_eq!(settling, Ok(2));

        let mut reads = 0;
        let mut observe = |_| {
            reads += 1;
            Ok::<_, &str>(reads)
        };
        let expired = settled(Instant::now(), &mut observe, |read| *read, || "unsettled");
        assert_eq!(expired, Err("unsettled"));
        let moving = settled(in_a_second(), &mut observe, |read| *read, || "unsettled");
        assert_eq!((moving, reads), (Err("unsettled"), SETTLE_READS));
    }

    #[test]
    fn a_nested_hold_borrows_the_outer_lease_and_only_the_outer_one_frees_it() {
        let outer = lane().unwrap();
        drop(hold(Some(&outer), || panic!("waited for its own lane")).unwrap());
        let (entered, entered_rx) = std::sync::mpsc::channel();
        let other = std::thread::spawn(move || {
            let held = lane();
            entered.send(held.is_ok()).unwrap();
        });
        assert!(entered_rx.recv_timeout(Duration::from_millis(100)).is_err());
        drop(outer);
        assert!(entered_rx.recv_timeout(Duration::from_secs(3)).unwrap());
        other.join().unwrap();
    }

    #[test]
    fn a_wait_for_the_lane_ends_with_its_action() {
        let _outer = lane().unwrap();
        let waited = std::thread::spawn(|| hold(None, || bail!("the call ran out of time")))
            .join()
            .unwrap();
        assert_eq!(
            waited.err().unwrap().to_string(),
            "the call ran out of time"
        );
    }

    #[test]
    fn a_restore_leaves_focus_only_on_a_third_choice() {
        assert_eq!(newer_choice(Some(3), Some(1), Some(2)), Some(3));
        assert_eq!(newer_choice(Some(1), Some(1), Some(2)), None);
        assert_eq!(newer_choice(Some(2), Some(1), Some(2)), None);
        assert_eq!(newer_choice(None, Some(1), Some(2)), None);
        assert_eq!(newer_choice(Some(3), None, None), Some(3));
    }

    #[test]
    fn a_point_reaches_the_window_only_when_every_fact_holds_and_the_first_failure_refuses() {
        let point = |fresh, on_window, shown, unobscured| Point {
            fresh,
            on_window,
            shown,
            unobscured,
        };
        assert_eq!(reach(&point(true, true, true, true)), Ok(()));
        assert_eq!(reach(&point(false, false, false, false)), Err(Miss::Stale));
        assert_eq!(
            reach(&point(true, false, false, false)),
            Err(Miss::OffWindow)
        );
        assert_eq!(reach(&point(true, true, false, false)), Err(Miss::Hidden));
        assert_eq!(reach(&point(true, true, true, false)), Err(Miss::Obscured));
    }

    #[test]
    fn identity_requires_both_the_process_and_window() {
        let target = (107, 7);
        identity(&target, Some(&target)).unwrap();
        for observed in [Some((108, 7)), Some((107, 8)), None] {
            assert!(identity(&target, observed.as_ref())
                .unwrap_err()
                .to_string()
                .starts_with("foreground_unavailable:"));
        }
    }
}
