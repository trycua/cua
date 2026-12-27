// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Small higher-order functions over native steps. An adapter supplies the
//! steps as closures; the order they run in, and what a missing answer means,
//! is decided here.

use crate::{
    desktop_state::{desktop, DesktopSnapshot},
    os_backend::DeliveryOutcome,
};
use std::time::{Duration, Instant};

/// Something the OS will announce, armed before the act that causes it so that
/// an answer that comes at once is not missed. Dropping it releases whatever
/// the OS holds for it.
pub trait SignalToken {
    /// Block until the announcement or for at most `limit`. An early return is
    /// harmless: only a read-back says that the effect is there.
    fn wait(&mut self, limit: Duration);
}

/// For an effect nothing announces: it is read again only when the time is up.
pub struct NothingToWaitFor;
impl SignalToken for NothingToWaitFor {
    fn wait(&mut self, limit: Duration) {
        std::thread::sleep(limit);
    }
}

impl<S: SignalToken> SignalToken for &mut S {
    fn wait(&mut self, limit: Duration) {
        (**self).wait(limit);
    }
}

/// The desktop event feed as a signal: any structural change ends the wait. A
/// connected feed is trusted for `missed`; without one nothing announces a
/// change, so the fact is read again each `unfed`.
pub struct FeedSignal {
    before: DesktopSnapshot,
    unfed: Duration,
    missed: Duration,
}

impl FeedSignal {
    pub fn arm(unfed: Duration, missed: Duration) -> Self {
        Self {
            before: desktop().snapshot(),
            unfed,
            missed,
        }
    }
}

impl SignalToken for FeedSignal {
    fn wait(&mut self, limit: Duration) {
        let tick = if self.before.connected {
            self.missed
        } else {
            self.unfed
        };
        desktop().changed_after(self.before.epoch, Instant::now() + limit.min(tick));
        self.before = desktop().snapshot();
    }
}

/// Act, then read the effect back until it shows or `cap` is over. `None` is
/// an act that was accepted and never seen to work. The effect is read at once
/// after the act, on each signal, and one last time when the time is up.
pub fn wait_for_effect<S: SignalToken, T, E>(
    mut armed: S,
    act: impl FnOnce(&S) -> Result<(), E>,
    mut read_back: impl FnMut(&S) -> Option<T>,
    cap: Duration,
) -> Result<Option<T>, E> {
    act(&armed)?;
    let deadline = Instant::now() + cap;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Some(seen) = read_back(&armed) {
            return Ok(Some(seen));
        }
        if left.is_zero() {
            return Ok(None);
        }
        armed.wait(left);
    }
}

/// The foreground, held by one call. Dropping it gives back whatever was
/// borrowed to get it.
pub trait Foreground {
    /// Asked for while it is still held, and applied to the outcome once it
    /// was given back: what the call saw happen to the desktop.
    fn after(&self) -> AfterRelease {
        Box::new(|sent| sent)
    }
}

pub type AfterRelease = Box<dyn FnOnce(DeliveryOutcome) -> DeliveryOutcome + Send>;

/// Run `body` while `acquire`'s guard holds the foreground. The guard is
/// dropped on every way out of `body`.
pub(crate) fn with_foreground<G, T, E>(
    acquire: impl FnOnce() -> Result<G, E>,
    body: impl FnOnce(&G) -> Result<T, E>,
) -> Result<T, E> {
    let guard = acquire()?;
    body(&guard)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};

    /// Announces at once and counts how often it was waited on.
    struct Prompt<'a>(&'a Cell<u32>);
    impl SignalToken for Prompt<'_> {
        fn wait(&mut self, _limit: Duration) {
            self.0.set(self.0.get() + 1);
        }
    }

    const LONG: Duration = Duration::from_secs(60);

    #[test]
    fn an_effect_is_read_after_the_act_and_after_each_signal() {
        let (waits, acted) = (Cell::new(0), Cell::new(false));
        let mut reads = 0;
        let seen = wait_for_effect(
            Prompt(&waits),
            |_| {
                acted.set(true);
                Ok::<_, ()>(())
            },
            |_| {
                assert!(acted.get(), "a match from before the act proves nothing");
                reads += 1;
                (reads == 3).then_some("there")
            },
            LONG,
        );
        assert_eq!((seen, waits.get()), (Ok(Some("there")), 2));
    }

    #[test]
    fn a_rejected_act_is_never_read_back_and_a_silent_one_is_read_once_more() {
        let waits = Cell::new(0);
        let rejected = wait_for_effect(
            Prompt(&waits),
            |_| Err("no"),
            |_| -> Option<()> { panic!("nothing was done") },
            LONG,
        );
        assert_eq!(rejected, Err("no"));
        let silent = wait_for_effect(
            Prompt(&waits),
            |_| Ok::<_, ()>(()),
            |_| None::<()>,
            Duration::ZERO,
        );
        assert_eq!((silent, waits.get()), (Ok(None), 0));
    }

    #[test]
    fn the_foreground_is_given_back_after_the_body_even_when_it_fails() {
        let order = RefCell::new(Vec::new());
        struct Guard<'a>(&'a RefCell<Vec<&'static str>>);
        impl Drop for Guard<'_> {
            fn drop(&mut self) {
                self.0.borrow_mut().push("release");
            }
        }
        let run = |fails: bool| {
            with_foreground(
                || Ok(Guard(&order)),
                |_| {
                    order.borrow_mut().push("body");
                    (!fails).then_some(1).ok_or("failed")
                },
            )
        };
        assert_eq!((run(false), run(true)), (Ok(1), Err("failed")));
        assert_eq!(*order.borrow(), ["body", "release", "body", "release"]);
        let refused = with_foreground(|| Err::<(), _>("busy"), |_| -> Result<(), _> { panic!() });
        assert_eq!(refused, Err("busy"));
    }
}
