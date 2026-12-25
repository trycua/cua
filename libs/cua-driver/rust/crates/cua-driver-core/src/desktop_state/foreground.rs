// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The one foreground transaction: save the focus, focus the target and read
//! it back, send the input, give the focus back. Adapters supply the native
//! save, focus and restore steps and measure geometry. What an observed fact
//! means is decided here.

use super::{desktop, DesktopMode, Dispatch};
use crate::tool::DesktopLease;
use anyhow::{bail, Result};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::thread::ThreadId;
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
/// claim it here. A fresh focus check inside a running transaction borrows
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

/// The thread that holds the [`Turn`], and the wait for it.
static TURN: (Mutex<Option<ThreadId>>, Condvar) = (Mutex::new(None), Condvar::new());

fn turn_holder() -> MutexGuard<'static, Option<ThreadId>> {
    TURN.0.lock().unwrap_or_else(|e| e.into_inner())
}

/// One thread's exclusive right to move the foreground, for adapters whose
/// callers do not all come through a registry worker. Two activations at once
/// restore each other's "previous" front window mid-flight, so the second one
/// never sees its own window focused. A nested call on the holding thread
/// passes through.
pub struct Turn {
    pub nested: bool,
}

impl Turn {
    /// Wait for the turn. Watchers armed before it, including the previous
    /// action's detached window watch, no longer undo an activation.
    pub fn take() -> Self {
        desktop().note_activation();
        let me = Some(std::thread::current().id());
        let mut holder = turn_holder();
        let nested = *holder == me;
        if !nested {
            holder = TURN
                .1
                .wait_while(holder, |holder| holder.is_some())
                .unwrap_or_else(|e| e.into_inner());
            *holder = me;
        }
        Self { nested }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if !self.nested {
            *turn_holder() = None;
            TURN.1.notify_one();
        }
    }
}

/// Save the prior focus, focus the target and read it back, run `body`, then
/// restore the saved focus within [`CLEANUP_CAP`]. `save` returns `None` when
/// the target already has focus, which runs `body` with nothing to restore.
/// Once `focus` was asked, focus may have moved even when the adapter could
/// not confirm it, so the restore runs either way. One transaction runs at a
/// time: a worker whose call timed out still gives focus back late, and a
/// retry on the same window would read that window as the prior focus and
/// lose it to the late restore. A direct host takes no lease and never reads
/// a prior window. Its focus step gets no saved state.
pub fn transaction<A, S, T>(
    lease: impl FnOnce() -> Result<DesktopLease>,
    adapter: &mut A,
    save: impl FnOnce(&mut A) -> Result<Option<S>>,
    focus: impl FnOnce(&mut A, Option<&S>) -> Result<()>,
    body: impl FnOnce(Option<&DesktopLease>) -> Result<T>,
    restore: impl FnOnce(&mut A, S, Instant) -> Result<()>,
) -> Result<T> {
    if DesktopMode::foreground() {
        focus(adapter, None)?;
        return body(None);
    }
    let lease = lease()?;
    let Some(saved) = save(adapter)? else {
        return body(Some(&lease));
    };
    let result = focus(adapter, Some(&saved)).and_then(|()| body(Some(&lease)));
    let cleanup = Instant::now() + CLEANUP_CAP;
    match (result, restore(adapter, saved, cleanup)) {
        (Ok(value), Ok(())) => Ok(value),
        (Err(error), Ok(())) => Err(error),
        // The body sent its input: say so, so the caller does not repeat it.
        (Ok(_), Err(error)) => {
            Err(error.context("the input was sent, but the prior focus could not be restored"))
        }
        (Err(error), Err(restore)) => {
            let note = format!("{error}; the prior focus also could not be restored: {restore:#}");
            Err(error.context(note))
        }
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

/// Where the input focus was after the body ran.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusAfter {
    /// Inside the target toplevel.
    Target,
    /// Inside another toplevel owned by the same process (a dialog opened or
    /// closed, a new document window, ...).
    SamePid,
    /// Somewhere else entirely.
    Elsewhere,
    /// Could not be determined before the post-check deadline.
    Unknown,
}

impl FocusAfter {
    /// Judge from where the focused window sits: inside the target, inside
    /// another window of the target process, or owned by the target's pid.
    /// The pid was read before the body, so a body that closed the target
    /// (Escape on a dialog, alt+F4, a popup item click) still compares.
    /// Unknown owners are elsewhere.
    pub fn of(
        in_target: bool,
        in_target_process_window: bool,
        target_pid: Option<u32>,
        focused_pid: Option<u32>,
    ) -> Self {
        match (target_pid, focused_pid) {
            _ if in_target => Self::Target,
            _ if in_target_process_window => Self::SamePid,
            (Some(target), Some(focused)) if target == focused => Self::SamePid,
            _ => Self::Elsewhere,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Target => "target",
            Self::SamePid => "same_pid",
            Self::Elsewhere => "elsewhere",
            Self::Unknown => "unknown",
        }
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

    #[tokio::test]
    async fn a_direct_host_neither_saves_nor_restores() {
        DesktopMode::Foreground
            .scope(async {
                let mut focused = false;
                let sent = transaction(
                    || panic!("took the lane"),
                    &mut focused,
                    |_| -> Result<Option<()>> { panic!("read prior focus") },
                    |focused, saved| {
                        assert!(saved.is_none());
                        *focused = true;
                        Ok(())
                    },
                    |lease| {
                        assert!(lease.is_none());
                        Ok("sent")
                    },
                    |_, _, _| panic!("restored focus"),
                );
                assert!(focused);
                assert_eq!(sent.unwrap(), "sent");
                assert!(Dispatch::current().focus_guard().is_none());
            })
            .await;
    }

    /// The steps a transaction ran and what it answered.
    fn run(saved: Option<&str>, focus: bool, body: bool, restore: bool) -> (Vec<String>, String) {
        let mut steps = Vec::new();
        let ran = std::cell::Cell::new(false);
        let answer = transaction(
            lane,
            &mut steps,
            |steps| {
                steps.push("save".to_owned());
                Ok(saved)
            },
            |steps, _| {
                steps.push("focus".to_owned());
                anyhow::ensure!(focus, "not focused");
                Ok(())
            },
            |lease| {
                assert!(lease.is_some());
                ran.set(true);
                anyhow::ensure!(body, "not sent");
                Ok("sent")
            },
            |steps, prior, cleanup| {
                assert!(cleanup > Instant::now());
                steps.push(format!("restore {prior}"));
                anyhow::ensure!(restore, "gone");
                Ok(())
            },
        );
        if ran.get() {
            steps.push("body ran".to_owned());
        }
        let answer = answer.map_or_else(|error| error.to_string(), str::to_owned);
        (steps, answer)
    }

    #[test]
    fn a_transaction_restores_whenever_focus_may_have_moved() {
        assert_eq!(
            run(None, true, true, true),
            (vec!["save".into(), "body ran".into()], "sent".into())
        );
        let moved = |ran: bool| {
            let mut steps = vec!["save".to_owned(), "focus".into(), "restore prior".into()];
            steps.extend(ran.then(|| "body ran".to_owned()));
            steps
        };
        let prior = Some("prior");
        assert_eq!(run(prior, true, true, true), (moved(true), "sent".into()));
        assert_eq!(
            run(prior, false, true, true),
            (moved(false), "not focused".into())
        );
        assert_eq!(
            run(prior, true, true, false),
            (
                moved(true),
                "the input was sent, but the prior focus could not be restored".into()
            )
        );
        assert_eq!(
            run(prior, true, false, false),
            (
                moved(true),
                "not sent; the prior focus also could not be restored: gone".into()
            )
        );
    }

    #[test]
    fn a_nested_transaction_borrows_the_outer_lease_and_only_the_outer_one_frees_it() {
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
    fn focus_after_prefers_the_target_then_its_process_and_never_guesses_an_owner() {
        use FocusAfter::{Elsewhere, SamePid, Target};
        assert_eq!(FocusAfter::of(true, false, None, None), Target);
        assert_eq!(FocusAfter::of(false, true, None, None), SamePid);
        assert_eq!(FocusAfter::of(false, false, Some(7), Some(7)), SamePid);
        for (target, focused) in [(Some(7), Some(8)), (Some(7), None), (None, Some(7))] {
            assert_eq!(FocusAfter::of(false, false, target, focused), Elsewhere);
        }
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

    #[test]
    fn foreground_turns_serialize_across_threads_and_nest_on_one() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let inside = std::sync::Arc::new(AtomicUsize::new(0));
        let max_inside = std::sync::Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let inside = inside.clone();
                let max_inside = max_inside.clone();
                std::thread::spawn(move || {
                    let _turn = Turn::take();
                    // A nested helper on the holding thread must not deadlock.
                    let _nested = Turn::take();
                    let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                    max_inside.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(5));
                    inside.fetch_sub(1, Ordering::SeqCst);
                })
            })
            .collect();
        for thread in threads {
            thread.join().unwrap();
        }
        assert_eq!(max_inside.load(Ordering::SeqCst), 1);
    }
}
