// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Who may move the front window on macOS, and whether an exact window came to
//! the front.

use super::{focus_state, unpoisoned, FocusState, State};
use cua_driver_core::desktop_state::{desktop, DesktopSnapshot, Window};
use std::time::{Duration, Instant};

/// One thread's exclusive right to move the foreground, for adapters whose
/// callers do not all come through a registry worker. Two activations at once
/// restore each other's "previous" front window mid-flight, so the second one
/// never sees its own window focused. A nested call on the holding thread
/// passes through.
pub struct Turn {
    pub nested: bool,
    focus: &'static FocusState,
}

impl Turn {
    /// Wait for the turn. Watchers armed before it, including the previous
    /// action's detached window watch, no longer undo an activation.
    pub fn take() -> Self {
        desktop().note_activation();
        Self::wait(focus_state())
    }

    fn wait(focus: &'static FocusState) -> Self {
        let me = Some(std::thread::current().id());
        let mut state = focus.lock();
        let nested = state.turn == me;
        if !nested {
            let taken = |state: &mut State| state.turn.is_some();
            state = unpoisoned(focus.changed.wait_while(state, taken));
            state.turn = me;
        }
        Self { nested, focus }
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        if !self.nested {
            self.focus.lock().turn = None;
            self.focus.changed.notify_all();
        }
    }
}

// ── Whether an exact window came to the front ────────────────────────────────
//
// An accepted native request is only a receipt, so two independent
// observations must agree before a window counts as front.
// `crates/cua-driver-live/models/activation.tla` models [`Streak`].

pub const FRONT_TIMEOUT: Duration = Duration::from_millis(900);
const FRONT_POLL: Duration = Duration::from_millis(20);
const FRONT_STABLE: Duration = Duration::from_millis(100);

/// What one native observation shows about the window asked to the front.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Front {
    /// Its process is the active one.
    pub process_activated: bool,
    /// The exact window has the keyboard focus.
    pub focused: bool,
    /// It is visible and first among its process's windows on its display.
    pub front_in_process: bool,
    /// Every native source of the front process and window names it. Only
    /// this can shorten the stability window.
    pub unanimous: bool,
}

/// What the request and the observation after it add up to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Activated,
    Partial,
    Failed,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Activated => "activated",
            Self::Partial => "partial",
            Self::Failed => "failed",
        }
    }
}

impl Front {
    /// Every fact that makes the exact window front holds.
    pub fn exact(self) -> bool {
        self.process_activated && self.focused && self.front_in_process
    }

    pub fn outcome(self, request_accepted: bool, timed_out: bool) -> Outcome {
        if self.exact() && !timed_out {
            Outcome::Activated
        } else if request_accepted
            || self.process_activated
            || self.focused
            || self.front_in_process
        {
            Outcome::Partial
        } else {
            Outcome::Failed
        }
    }

    /// Which facts kept the window from being verified.
    pub fn failing(self, timed_out: bool) -> Vec<&'static str> {
        let facts = [
            (self.process_activated, "process_activated"),
            (self.focused, "focused"),
            (self.front_in_process, "front_in_process_on_display"),
            // The last read met every live fact, but verification stopped
            // before a second independent observation confirmed stability.
            (!(timed_out && self.exact()), "stability_confirmed"),
        ];
        facts
            .into_iter()
            .filter_map(|(holds, name)| (!holds).then_some(name))
            .collect()
    }
}

/// The early return for a window that already is front, by the adapter's own
/// `front`. `request` asks for what an observation cannot show. The
/// observation after it must still be front, or the caller takes the full
/// activation path. A window that is not front gets no early request.
pub fn remains_front<T>(
    mut observe: impl FnMut() -> T,
    front: impl Fn(&T) -> bool,
    request: impl FnOnce() -> bool,
) -> Option<(bool, T)> {
    if !front(&observe()) {
        return None;
    }
    let accepted = request();
    let confirmed = observe();
    front(&confirmed).then_some((accepted, confirmed))
}

/// Wait until `pid` is the active process by the adapter's own reading.
pub fn await_process(mut active: impl FnMut() -> bool) -> bool {
    desktop()
        .poll(Instant::now() + FRONT_TIMEOUT, FRONT_POLL, || {
            active().then_some(())
        })
        .is_some()
}

/// An unbroken run of observations of the exact window in front.
#[derive(Clone, Copy)]
struct Streak {
    since: Instant,
    focus_epoch: u64,
    /// A fresh, exact focus notice that every native source corroborates, and
    /// nothing else since. An absent, stale or pid-only one is none.
    corroborated: bool,
}

impl Streak {
    /// The run after one clean observation of `target`. It ends when the
    /// window loses any fact, and a new focus notice starts another one.
    fn after(
        run: Option<Self>,
        target: Window,
        before: DesktopSnapshot,
        view: DesktopSnapshot,
        front: Front,
        now: Instant,
    ) -> Option<Self> {
        let corroborated = front.unanimous
            && before.connected
            && view.connected
            && view.focus_epoch > before.epoch
            && view.epoch == view.focus_epoch
            && view.focus == Some(target)
            && view.menu.is_none();
        let focus_epoch = view.focus_epoch;
        let run = run.filter(|run| run.focus_epoch == focus_epoch);
        front.exact().then(|| Self {
            since: run.map_or(now, |run| run.since),
            focus_epoch,
            corroborated: corroborated && run.is_none_or(|run| run.corroborated),
        })
    }

    /// When an observation that continues the run proves the window stable.
    fn stable_at(self) -> Instant {
        self.since
            + if self.corroborated {
                FRONT_POLL
            } else {
                FRONT_STABLE
            }
    }
}

/// Observe `target` until it is verified front, or time runs out. `before` is
/// the desktop before the request. Answers the last observation and whether
/// it timed out. Blocking.
pub fn confirm_front<T>(
    target: Window,
    before: DesktopSnapshot,
    observe: impl FnMut() -> T,
    front: impl Fn(&T) -> Front,
) -> (T, bool) {
    confirm_front_with(
        target,
        before,
        Instant::now,
        || desktop().snapshot(),
        observe,
        front,
        |until, changed| {
            desktop()
                .until(until, |s| changed(s).then_some(()))
                .is_some()
        },
    )
}

fn confirm_front_with<T>(
    target: Window,
    before: DesktopSnapshot,
    now: impl Fn() -> Instant,
    snapshot: impl Fn() -> DesktopSnapshot,
    mut observe: impl FnMut() -> T,
    front: impl Fn(&T) -> Front,
    // Park until the predicate holds, which it reports, or the instant passes.
    mut park: impl FnMut(Instant, &dyn Fn(DesktopSnapshot) -> bool) -> bool,
) -> (T, bool) {
    let deadline = now() + FRONT_TIMEOUT;
    let mut streak: Option<Streak> = None;
    let (mut retried, mut waited) = (false, false);
    loop {
        let start = snapshot();
        let seen = observe();
        let view = snapshot();
        let current = now();
        let shown = front(&seen);
        // An event racing a multi-source read invalidates that sample.
        let raced = start.epoch != view.epoch;
        streak = match raced {
            true => None,
            false => Streak::after(streak, target, before, view, shown, current),
        };
        if streak.is_some_and(|run| current >= run.stable_at()) {
            return (seen, false);
        }
        if current < deadline {
            if !raced {
                let until = deadline.min(current + FRONT_POLL);
                park(until, &|s| s.epoch != view.epoch);
            }
            continue;
        }
        match streak {
            // A clean read already satisfied every fact (for example after a
            // single slow native read outlasted the timeout, or activation
            // landed inside the final stability window). Allow one confirming
            // read after the required stability interval instead of returning
            // a contradictory timed-out refusal.
            Some(run) if !waited => {
                waited = true;
                let disturbed = |s: DesktopSnapshot| {
                    s.focus_epoch != run.focus_epoch
                        || s.windows_epoch != view.windows_epoch
                        || s.menu != view.menu
                };
                if park(run.stable_at(), &disturbed) {
                    return (seen, true);
                }
            }
            // A read that already matched raced a structural event (such as
            // the activation notice itself) past the timeout. Take at most one
            // clean sample before failing.
            None if shown.exact() && !retried && !waited => retried = true,
            _ => return (seen, true),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn foreground_turns_serialize_across_threads_and_nest_on_one() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let focus: &'static FocusState = Box::leak(Box::default());
        let inside = std::sync::Arc::new(AtomicUsize::new(0));
        let max_inside = std::sync::Arc::new(AtomicUsize::new(0));
        let threads: Vec<_> = (0..4)
            .map(|_| {
                let inside = inside.clone();
                let max_inside = max_inside.clone();
                std::thread::spawn(move || {
                    let _turn = Turn::wait(focus);
                    // A nested helper on the holding thread must not deadlock.
                    let nested = Turn::wait(focus);
                    assert!(nested.nested);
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

    const TARGET: Window = Window { pid: 42, id: 7 };
    const EXACT: Front = Front {
        process_activated: true,
        focused: true,
        front_in_process: true,
        unanimous: true,
    };
    const ELSEWHERE: Front = Front {
        process_activated: false,
        focused: false,
        front_in_process: false,
        unanimous: false,
    };

    fn ms(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    struct Run(Option<Streak>);

    impl Run {
        /// Whether one more clean observation proves the window stable.
        fn sample(
            &mut self,
            target: Window,
            before: DesktopSnapshot,
            view: DesktopSnapshot,
            front: Front,
            now: Instant,
        ) -> bool {
            self.0 = Streak::after(self.0, target, before, view, front, now);
            self.0.is_some_and(|run| now >= run.stable_at())
        }
    }

    fn connected(epoch: u64, focus_epoch: u64) -> DesktopSnapshot {
        DesktopSnapshot {
            connected: true,
            epoch,
            focus_epoch,
            ..Default::default()
        }
    }

    #[test]
    fn activation_needs_a_fresh_exact_notice_and_two_consistent_native_reads_to_finish_early() {
        let t = Instant::now();
        let before = connected(10, 0);
        let fresh = DesktopSnapshot {
            focus: Some(TARGET),
            ..connected(11, 11)
        };
        let mut state = Run(None);
        assert!(!state.sample(TARGET, before, fresh, EXACT, t));
        assert!(state.sample(TARGET, before, fresh, EXACT, t + FRONT_POLL));
        let focused = |pid, id| DesktopSnapshot {
            focus: Some(Window { pid, id }),
            ..fresh
        };
        for view in [
            DesktopSnapshot {
                connected: false,
                ..fresh
            },
            DesktopSnapshot {
                focus_epoch: 10,
                epoch: 10,
                ..fresh
            },
            focused(42, 0),
            focused(42, 8),
            focused(43, 7),
            DesktopSnapshot { epoch: 12, ..fresh },
            DesktopSnapshot {
                menu: Some(TARGET),
                ..fresh
            },
        ] {
            let mut state = Run(None);
            assert!(!state.sample(TARGET, before, view, EXACT, t));
            assert!(!state.sample(TARGET, before, view, EXACT, t + FRONT_POLL));
            assert!(state.sample(TARGET, before, view, EXACT, t + FRONT_STABLE));
        }
        let partial = Front {
            unanimous: false,
            ..EXACT
        };
        let mut state = Run(None);
        assert!(!state.sample(TARGET, before, fresh, partial, t));
        assert!(!state.sample(TARGET, before, fresh, EXACT, t + FRONT_POLL));
        assert!(state.sample(TARGET, before, fresh, EXACT, t + FRONT_STABLE));
    }

    #[test]
    fn a_focus_bounce_restarts_activation_and_a_lone_deadline_match_is_partial() {
        let t = Instant::now();
        let before = connected(0, 0);
        let fresh = DesktopSnapshot {
            focus: Some(TARGET),
            ..connected(1, 1)
        };
        let bounce = DesktopSnapshot {
            focus: Some(TARGET),
            ..connected(3, 3)
        };
        let sibling = Front {
            focused: false,
            ..EXACT
        };
        let mut state = Run(None);
        assert!(!state.sample(TARGET, before, fresh, EXACT, t));
        assert!(!state.sample(TARGET, before, bounce, EXACT, t + FRONT_POLL));
        assert!(!state.sample(TARGET, before, bounce, sibling, t + FRONT_POLL * 2));
        assert!(!state.sample(TARGET, before, bounce, EXACT, t + FRONT_STABLE));
        assert_eq!(EXACT.outcome(true, true), Outcome::Partial);
    }

    #[test]
    fn only_every_fact_together_activates_and_nothing_at_all_fails() {
        assert_eq!(EXACT.outcome(false, false), Outcome::Activated);
        assert!(EXACT.failing(false).is_empty());
        assert_eq!(EXACT.failing(true), ["stability_confirmed"]);
        for (partial, failing) in [
            (
                Front {
                    process_activated: false,
                    ..EXACT
                },
                "process_activated",
            ),
            (
                Front {
                    focused: false,
                    ..EXACT
                },
                "focused",
            ),
            (
                Front {
                    front_in_process: false,
                    ..EXACT
                },
                "front_in_process_on_display",
            ),
        ] {
            for timed_out in [false, true] {
                assert_eq!(partial.outcome(false, timed_out), Outcome::Partial);
                assert_eq!(partial.failing(timed_out), [failing]);
            }
        }
        assert_eq!(ELSEWHERE.outcome(true, true), Outcome::Partial);
        assert_eq!(ELSEWHERE.outcome(false, true), Outcome::Failed);
    }

    #[test]
    fn a_window_that_loses_the_front_during_the_requests_takes_the_full_path() {
        let requested = Cell::new(0);
        let already = |reads: [bool; 2]| {
            let mut reads = reads.into_iter();
            remains_front(
                || reads.next().unwrap(),
                |front| *front,
                || {
                    requested.set(requested.get() + 1);
                    true
                },
            )
        };
        assert_eq!(already([true, true]), Some((true, true)));
        assert_eq!(already([true, false]), None);
        assert_eq!(requested.get(), 2);
        assert_eq!(already([false, true]), None);
        assert_eq!(requested.get(), 2, "not front: no early request");
    }

    /// A desktop on its own clock, where every native read takes `read`.
    struct Fake {
        started: Instant,
        clock: Cell<Instant>,
        epoch: Cell<u64>,
        read: Duration,
        reads: Cell<usize>,
        parks: Cell<usize>,
        /// The epoch a parked wait sees.
        disturbed: Option<u64>,
    }

    impl Fake {
        fn new(epoch: u64, read: u64) -> Self {
            let started = Instant::now();
            Self {
                started,
                clock: Cell::new(started),
                epoch: Cell::new(epoch),
                read: ms(read),
                reads: Cell::new(0),
                parks: Cell::new(0),
                disturbed: None,
            }
        }

        /// `observe` receives the number of the read and the time after it.
        fn confirm(
            &self,
            before: DesktopSnapshot,
            focus: Option<Window>,
            observe: impl Fn(usize, Duration) -> Front,
        ) -> (Front, bool) {
            let view = |epoch| DesktopSnapshot {
                focus,
                ..connected(epoch, epoch)
            };
            confirm_front_with(
                TARGET,
                before,
                || self.clock.get(),
                || view(self.epoch.get()),
                || {
                    self.reads.set(self.reads.get() + 1);
                    self.clock.set(self.clock.get() + self.read);
                    observe(
                        self.reads.get(),
                        self.clock.get().duration_since(self.started),
                    )
                },
                |front| *front,
                |until, changed| {
                    self.parks.set(self.parks.get() + 1);
                    self.clock.set(self.clock.get().max(until));
                    self.disturbed.is_some_and(|epoch| changed(view(epoch)))
                },
            )
        }
    }

    #[test]
    fn slow_matching_read_past_deadline_still_completes_one_confirming_read() {
        // Each native read takes longer than the timeout (1.2 s > 0.9 s).
        let fake = Fake::new(5, 1_200);
        let seen = fake.confirm(connected(4, 0), Some(TARGET), |_, _| EXACT);
        assert_eq!(seen, (EXACT, false));
        assert_eq!((fake.reads.get(), fake.parks.get()), (2, 1));
    }

    #[test]
    fn late_activation_within_stability_window_confirms_via_grace_and_rejects_bounce() {
        // Activation arrives at 860 ms (uncorroborated, needs 100 ms -> 960 ms) and holds.
        let before = connected(10, 10);
        let held =
            Fake::new(10, 10).confirm(
                before,
                None,
                |_, at| {
                    if at >= ms(860) {
                        EXACT
                    } else {
                        ELSEWHERE
                    }
                },
            );
        assert_eq!(held, (EXACT, false));

        // Same late activation, but focus bounces to another window before 960 ms: fails closed.
        let bounced = Fake::new(10, 10).confirm(before, None, |_, at| {
            if at >= ms(860) && at < ms(940) {
                EXACT
            } else {
                ELSEWHERE
            }
        });
        assert_eq!(bounced, (ELSEWHERE, true));

        // Focus epoch changes during the stability grace wait: aborts and fails closed.
        let fake = Fake {
            disturbed: Some(11),
            ..Fake::new(10, 1_000)
        };
        assert_eq!(fake.confirm(before, None, |_, _| EXACT), (EXACT, true));
        assert_eq!(fake.reads.get(), 1);
    }

    #[test]
    fn raced_slow_matching_read_retries_once_while_non_matching_stops_at_deadline() {
        // Read 1 matches but races epoch 1 -> 2 past deadline; read 2 is clean; read 3 confirms.
        let fake = Fake::new(1, 1_000);
        let recovered = fake.confirm(connected(1, 0), None, |read, _| {
            if read == 1 {
                fake.epoch.set(2);
            }
            EXACT
        });
        assert_eq!(recovered, (EXACT, false));
        assert_eq!(fake.reads.get(), 3);

        // Continuous epoch churn past deadline stops after the single retry and fails closed.
        let fake = Fake::new(1, 1_000);
        let churn = fake.confirm(connected(1, 0), None, |_, _| {
            fake.epoch.set(fake.epoch.get() + 1);
            EXACT
        });
        assert_eq!(churn, (EXACT, true));
        assert_eq!(fake.reads.get(), 2);

        // A slow non-matching read (wrong frontmost app) never gets extra reads past deadline.
        let fake = Fake::new(0, 1_000);
        let wrong = fake.confirm(DesktopSnapshot::default(), None, |_, _| ELSEWHERE);
        assert_eq!(wrong, (ELSEWHERE, true));
        assert_eq!(fake.reads.get(), 1);
    }
}
