// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Holds one app in the state where it believes it is active, across the
//! actions of a burst, while the user's app stays in front. Only one app is
//! held at a time, so no app is left believing it is active.

use super::{desktop, Dispatch};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// How long the activated state outlives the last action of a burst. A
/// sequence of clicks and keys within this window shares one activation; the
/// deactivation goes out once the target has been idle this long.
const IDLE_DEACTIVATE: Duration = Duration::from_millis(1500);
/// How long to wait for the app to report the activation.
const ACTIVATION_CONFIRM: Duration = Duration::from_millis(400);
/// How long an acquirer waits for another app's actions or another
/// acquirer's confirmation before refusing.
const ACQUIRE_WAIT: Duration = Duration::from_secs(10);

/// The window system's side of an activation.
pub trait AppActivation: Sync {
    /// Tell `pid` alone, through `window_id`, that it is active or no longer is.
    fn post(&self, pid: i32, window_id: u32, active: bool);
    /// Whether `pid` reports itself active.
    fn confirmed(&self, pid: i32) -> bool;
}

/// Why an app is not held active. No input may be sent then.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotActivated {
    /// Another app's actions did not finish in time.
    Busy,
    /// The app never reported itself active.
    Unconfirmed,
}

/// One pid's activation as the table tracks it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    /// No pid holds an activation.
    Idle,
    /// The activation event went out and is being confirmed; nobody may send
    /// input to that pid yet.
    Activating,
    /// Confirmed. `holders` actions are using it; at zero the idle timer
    /// deactivates it.
    Active,
    /// The deactivation event is being posted. Nobody may activate any pid
    /// until it has gone out, or the stale event would undo the new one.
    Deactivating,
}

/// What an acquirer does next, from the table as it stands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// The pid is already confirmed active: join as another holder.
    Join,
    /// Another acquirer is confirming this pid, or another pid has actions in
    /// flight: wait and look again.
    Wait,
    /// Post the activation (after deactivating `previous` when it was active).
    Activate { deactivate_previous: bool },
}

struct Table {
    pid: Option<i32>,
    window_id: u32,
    phase: Phase,
    holders: usize,
    /// Bumped on every acquire and release, so a pending idle timer can tell
    /// whether anything happened since it was armed.
    generation: u64,
}

impl Table {
    fn next(&self, pid: i32) -> Next {
        match (self.pid, self.phase) {
            (_, Phase::Deactivating) => Next::Wait,
            (_, Phase::Idle) | (None, _) => Next::Activate {
                deactivate_previous: false,
            },
            (Some(held), Phase::Active) if held == pid => Next::Join,
            (Some(_), Phase::Activating) => Next::Wait,
            (Some(_), Phase::Active) if self.holders > 0 => Next::Wait,
            (Some(_), Phase::Active) => Next::Activate {
                deactivate_previous: true,
            },
        }
    }
}

/// The one activation this process holds.
pub struct Activations {
    native: &'static dyn AppActivation,
    table: Mutex<Table>,
    changed: Condvar,
}

impl Activations {
    pub const fn new(native: &'static dyn AppActivation) -> Self {
        Self {
            native,
            table: Mutex::new(Table {
                pid: None,
                window_id: 0,
                phase: Phase::Idle,
                holders: 0,
                generation: 0,
            }),
            changed: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Table> {
        self.table.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Activate `pid` through `window_id`, or join its confirmed activation.
    pub fn acquire(
        &'static self,
        pid: i32,
        window_id: u32,
    ) -> Result<ActivationLease, NotActivated> {
        let lease = || ActivationLease { table: self, pid };
        let deadline = Instant::now() + ACQUIRE_WAIT;
        let previous = loop {
            let mut t = self.lock();
            match t.next(pid) {
                Next::Join => {
                    t.holders += 1;
                    t.generation += 1;
                    return Ok(lease());
                }
                Next::Wait => {
                    let left = deadline.saturating_duration_since(Instant::now());
                    if left.is_zero() {
                        return Err(NotActivated::Busy);
                    }
                    let woken = self.changed.wait_timeout(t, left);
                    drop(woken.unwrap_or_else(|e| e.into_inner()));
                }
                Next::Activate {
                    deactivate_previous,
                } => {
                    let previous = t.pid.filter(|_| deactivate_previous);
                    let previous = previous.map(|pid| (pid, t.window_id));
                    t.pid = Some(pid);
                    t.window_id = window_id;
                    t.phase = Phase::Activating;
                    t.holders = 1;
                    t.generation += 1;
                    break previous;
                }
            }
        };
        // The table is Activating, so no other acquirer posts anything until
        // this one finishes: the old app's deactivation and this activation go
        // out in order.
        if let Some((pid, window_id)) = previous {
            self.native.post(pid, window_id, false);
        }
        self.native.post(pid, window_id, true);
        let deadline = Dispatch::current().limit(Instant::now() + ACTIVATION_CONFIRM);
        let confirmed = desktop().confirm(deadline, || self.native.confirmed(pid));
        let mut t = self.lock();
        if confirmed {
            t.phase = Phase::Active;
            self.changed.notify_all();
            return Ok(lease());
        }
        t.phase = Phase::Deactivating;
        t.holders = 0;
        t.generation += 1;
        drop(t);
        self.deactivate(pid, window_id);
        Err(NotActivated::Unconfirmed)
    }

    fn release(&'static self, pid: i32) {
        let generation = {
            let mut t = self.lock();
            if t.pid != Some(pid) || t.holders == 0 {
                return;
            }
            t.holders -= 1;
            t.generation += 1;
            self.changed.notify_all();
            if t.holders > 0 {
                return;
            }
            t.generation
        };
        std::thread::spawn(move || {
            std::thread::sleep(IDLE_DEACTIVATE);
            self.expire(pid, generation);
        });
    }

    /// Deactivate `pid` unless something happened since `generation`.
    fn expire(&self, pid: i32, generation: u64) {
        let window_id = {
            let mut t = self.lock();
            if t.pid != Some(pid)
                || t.generation != generation
                || t.holders > 0
                || t.phase != Phase::Active
            {
                return;
            }
            t.phase = Phase::Deactivating;
            t.generation += 1;
            t.window_id
        };
        self.deactivate(pid, window_id);
    }

    /// Post the deactivation, then free the table for the next acquirer.
    fn deactivate(&self, pid: i32, window_id: u32) {
        self.native.post(pid, window_id, false);
        let mut t = self.lock();
        t.pid = None;
        t.phase = Phase::Idle;
        t.holders = 0;
        t.generation += 1;
        self.changed.notify_all();
    }
}

/// Holds its app active for the duration of one action. When the last holder
/// drops, the deactivation goes out after [`IDLE_DEACTIVATE`] unless another
/// action joins first.
pub struct ActivationLease {
    table: &'static Activations,
    pid: i32,
}

impl Drop for ActivationLease {
    fn drop(&mut self) {
        self.table.release(self.pid);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const APP: i32 = -7;
    const OTHER: i32 = -9;
    const DEAF: i32 = -11;

    /// Apps that report whatever they were last told, except [`DEAF`].
    #[derive(Default)]
    struct Apps {
        posts: Mutex<Vec<(i32, u32, bool)>>,
    }

    impl AppActivation for Apps {
        fn post(&self, pid: i32, window_id: u32, active: bool) {
            self.posts.lock().unwrap().push((pid, window_id, active));
        }

        fn confirmed(&self, pid: i32) -> bool {
            let posts = self.posts.lock().unwrap();
            let last = posts.iter().rev().find(|post| post.0 == pid);
            pid != DEAF && last.is_some_and(|post| post.2)
        }
    }

    fn apps() -> (&'static Apps, &'static Activations) {
        let apps: &'static Apps = Box::leak(Box::default());
        (apps, Box::leak(Box::new(Activations::new(apps))))
    }

    fn table(pid: Option<i32>, phase: Phase, holders: usize) -> Table {
        Table {
            pid,
            window_id: 0,
            phase,
            holders,
            generation: 0,
        }
    }

    #[test]
    fn acquirers_join_a_confirmed_activation_and_wait_out_an_unconfirmed_one() {
        let first = Next::Activate {
            deactivate_previous: false,
        };
        assert_eq!(table(None, Phase::Idle, 0).next(7), first);
        assert_eq!(table(Some(7), Phase::Active, 1).next(7), Next::Join);
        assert_eq!(table(Some(7), Phase::Active, 0).next(7), Next::Join);
        assert_eq!(
            table(Some(7), Phase::Activating, 1).next(7),
            Next::Wait,
            "no input before the activation is confirmed"
        );
    }

    #[test]
    fn nobody_activates_while_a_deactivation_is_being_posted() {
        for (held, pid) in [(Some(7), 7), (Some(7), 9), (None, 9)] {
            assert_eq!(table(held, Phase::Deactivating, 0).next(pid), Next::Wait);
        }
    }

    #[test]
    fn another_pid_waits_while_actions_are_in_flight_and_takes_over_an_idle_activation() {
        assert_eq!(table(Some(7), Phase::Active, 1).next(9), Next::Wait);
        assert_eq!(table(Some(7), Phase::Activating, 1).next(9), Next::Wait);
        assert_eq!(
            table(Some(7), Phase::Active, 0).next(9),
            Next::Activate {
                deactivate_previous: true
            }
        );
    }

    #[test]
    fn a_burst_shares_one_activation_until_it_goes_quiet() {
        let (apps, held) = apps();
        let first = held.acquire(APP, 1).unwrap();
        let second = held.acquire(APP, 1).unwrap();
        drop(first);
        drop(second);
        let armed = held.lock().generation;
        // An action that joins before the timer fires keeps the app active.
        let third = held.acquire(APP, 1).unwrap();
        held.expire(APP, armed);
        assert_eq!(*apps.posts.lock().unwrap(), [(APP, 1, true)]);
        drop(third);
        let armed = held.lock().generation;
        held.expire(APP, armed);
        assert_eq!(
            *apps.posts.lock().unwrap(),
            [(APP, 1, true), (APP, 1, false)]
        );
        assert_eq!(held.lock().phase, Phase::Idle);
    }

    #[test]
    fn the_next_app_takes_over_after_the_first_ones_deactivation() {
        let (apps, held) = apps();
        drop(held.acquire(APP, 1).unwrap());
        let _other = held.acquire(OTHER, 2).unwrap();
        assert_eq!(
            *apps.posts.lock().unwrap(),
            [(APP, 1, true), (APP, 1, false), (OTHER, 2, true)]
        );
    }

    #[test]
    fn an_app_that_never_reports_itself_active_is_deactivated_and_refused() {
        let (apps, held) = apps();
        assert_eq!(held.acquire(DEAF, 3).err(), Some(NotActivated::Unconfirmed));
        assert_eq!(
            *apps.posts.lock().unwrap(),
            [(DEAF, 3, true), (DEAF, 3, false)]
        );
        assert!(held.acquire(APP, 1).is_ok(), "the table is free again");
    }
}
