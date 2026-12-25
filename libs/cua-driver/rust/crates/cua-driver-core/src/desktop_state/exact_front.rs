// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Whether an exact window came to the front. An accepted native request is
//! only a receipt, so two independent observations must agree before a window
//! counts as front. Adapters read the native facts and say what each one
//! shows. How long they must hold and what a miss means is decided here.
//! `crates/cua-driver/models/activation.tla` models [`Activation`].

use super::{desktop, DesktopSnapshot, Window};
use std::time::{Duration, Instant};

pub const TIMEOUT: Duration = Duration::from_millis(900);
const POLL: Duration = Duration::from_millis(20);
const STABLE: Duration = Duration::from_millis(100);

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
pub fn already<T>(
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
        .poll(Instant::now() + TIMEOUT, POLL, || active().then_some(()))
        .is_some()
}

/// Two independent native observations must agree. A fresh, exact focus
/// notification that every native source corroborates can use one poll
/// interval. An absent, stale or pid-only notice keeps the full stability
/// window. Losing focus discards the candidate.
#[derive(Clone, Copy, Default)]
enum Activation {
    #[default]
    Seeking,
    Confirming {
        since: Instant,
        focus_epoch: u64,
        corroborated: bool,
    },
}

fn stability(corroborated: bool) -> Duration {
    if corroborated {
        POLL
    } else {
        STABLE
    }
}

impl Activation {
    fn sample(
        &mut self,
        target: Window,
        before: DesktopSnapshot,
        view: DesktopSnapshot,
        front: Front,
        now: Instant,
    ) -> bool {
        if !front.exact() {
            *self = Self::Seeking;
            return false;
        }
        let corroborated = front.unanimous
            && before.connected
            && view.connected
            && view.focus_epoch > before.epoch
            && view.epoch == view.focus_epoch
            && view.focus == Some(target)
            && view.menu.is_none();
        if let Self::Confirming {
            since,
            focus_epoch,
            corroborated: first,
        } = self
        {
            if *focus_epoch == view.focus_epoch {
                *first &= corroborated;
                return now.duration_since(*since) >= stability(*first);
            }
        }
        *self = Self::Confirming {
            since: now,
            focus_epoch: view.focus_epoch,
            corroborated,
        };
        false
    }
}

/// Observe `target` until it is verified front, or time runs out. `before` is
/// the desktop before the request. Answers the last observation and whether
/// it timed out. Blocking.
pub fn confirm<T>(
    target: Window,
    before: DesktopSnapshot,
    observe: impl FnMut() -> T,
    front: impl Fn(&T) -> Front,
) -> (T, bool) {
    confirm_with(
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

fn confirm_with<T>(
    target: Window,
    before: DesktopSnapshot,
    now: impl Fn() -> Instant,
    snapshot: impl Fn() -> DesktopSnapshot,
    mut observe: impl FnMut() -> T,
    front: impl Fn(&T) -> Front,
    // Park until the predicate holds, which it reports, or the instant passes.
    mut park: impl FnMut(Instant, &dyn Fn(DesktopSnapshot) -> bool) -> bool,
) -> (T, bool) {
    let deadline = now() + TIMEOUT;
    let mut state = Activation::default();
    let mut race_retry_used = false;
    let mut confirm_grace_used = false;
    loop {
        let start = snapshot();
        let seen = observe();
        let view = snapshot();
        let current = now();
        // An event racing a multi-source read invalidates that sample.
        let raced = start.epoch != view.epoch;
        if raced {
            state = Activation::Seeking;
        } else if state.sample(target, before, view, front(&seen), current) {
            return (seen, false);
        }
        if current >= deadline {
            // When a clean read already satisfied every fact (for example
            // after a single slow native read outlasted the timeout, or
            // activation landed inside the final stability window), allow one
            // confirming read after the required stability interval instead of
            // returning a contradictory timed-out refusal.
            if let Activation::Confirming {
                since,
                focus_epoch,
                corroborated,
            } = state
            {
                if !confirm_grace_used {
                    confirm_grace_used = true;
                    let until = since + stability(corroborated);
                    let disturbed = |s: DesktopSnapshot| {
                        s.focus_epoch != focus_epoch
                            || s.windows_epoch != view.windows_epoch
                            || s.menu != view.menu
                    };
                    if current < until && park(until, &disturbed) {
                        return (seen, true);
                    }
                    continue;
                }
            } else if raced && !race_retry_used && !confirm_grace_used && front(&seen).exact() {
                // A read that already matched raced a structural event (such
                // as the activation notice itself) past the timeout. Take at
                // most one clean sample before failing.
                race_retry_used = true;
                continue;
            }
            return (seen, true);
        }
        if !raced {
            park(deadline.min(current + POLL), &|s| s.epoch != view.epoch);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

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
        let mut state = Activation::Seeking;
        assert!(!state.sample(TARGET, before, fresh, EXACT, t));
        assert!(state.sample(TARGET, before, fresh, EXACT, t + POLL));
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
            let mut state = Activation::Seeking;
            assert!(!state.sample(TARGET, before, view, EXACT, t));
            assert!(!state.sample(TARGET, before, view, EXACT, t + POLL));
            assert!(state.sample(TARGET, before, view, EXACT, t + STABLE));
        }
        let partial = Front {
            unanimous: false,
            ..EXACT
        };
        let mut state = Activation::Seeking;
        assert!(!state.sample(TARGET, before, fresh, partial, t));
        assert!(!state.sample(TARGET, before, fresh, EXACT, t + POLL));
        assert!(state.sample(TARGET, before, fresh, EXACT, t + STABLE));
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
        let mut state = Activation::Seeking;
        assert!(!state.sample(TARGET, before, fresh, EXACT, t));
        assert!(!state.sample(TARGET, before, bounce, EXACT, t + POLL));
        assert!(!state.sample(TARGET, before, bounce, sibling, t + POLL * 2));
        assert!(!state.sample(TARGET, before, bounce, EXACT, t + STABLE));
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
            already(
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
            confirm_with(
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
