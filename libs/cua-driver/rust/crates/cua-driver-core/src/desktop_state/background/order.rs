// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Some window managers raise a target independently of keyboard focus.
//! A single worker per target observes both, including delayed responses
//! to a background action. Direct input never starts a worker.

use super::{BackgroundMachine, DesktopMode, KeyFocus, UndoWatch, WindowStack};
use std::{
    collections::HashMap,
    sync::MutexGuard,
    time::{Duration, Instant},
};

/// How long the order stays watched after a guarded action ends. A target
/// can raise a window a moment after the call that caused it returns (a
/// banner, a sheet, or a menu that a renderer process opens later).
const ORDER_WATCH: Duration = Duration::from_millis(2500);
// Some stacking changes have no native notification. Desktop events
// wake the worker early. Polling is bounded to the background watch.
const ORDER_POLL: Duration = Duration::from_millis(20);
const MAX_RESTORES_PER_WATCH: u32 = 3;

/// One target's watch during and after a guarded action.
#[derive(Clone)]
struct Watch {
    until: Instant,
    front: i32,
    /// Also restore the window order (off when the user had put the target
    /// above their window before the action).
    order: bool,
    /// The action's right to undo the target's changes.
    undo: UndoWatch,
    /// Live [`OrderWatch`] guards currently covering this target. While non-zero,
    /// the watch stays alive past `until` so blocking actions remain covered.
    active_leases: usize,
    /// Monotonic token incremented whenever a new action arms or extends this
    /// watch, so the watcher thread resets its restore and revert budgets.
    generation: u64,
    /// Whether a watcher thread currently owns polling this target.
    running: bool,
}

impl Watch {
    fn is_live(&self, now: Instant) -> bool {
        self.active_leases > 0 || now < self.until
    }

    /// Whether this watch is actively restoring `(target, front)` in `epoch`.
    fn is_restoring(&self, front: i32, now: Instant, epoch: u64) -> bool {
        self.front == front
            && self.order
            && self.is_live(now)
            && !self.undo.has_left()
            && self.undo.epoch() == epoch
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WatchBegin {
    /// Effective `order` flag after preserving any active restore for `(target, front)`.
    order: bool,
    /// Whether the caller must spawn a watcher thread for `target`.
    spawn: bool,
}

/// Pure state machine for per-target order/activation watches, tested without
/// spawning threads or querying WindowServer.
#[derive(Default)]
pub(super) struct WatchTable {
    watches: HashMap<i32, Watch>,
    next_generation: u64,
}

impl WatchTable {
    fn alloc_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        if self.next_generation == 0 {
            self.next_generation = 1;
        }
        self.next_generation
    }

    fn get(&self, target: i32) -> Option<Watch> {
        self.watches.get(&target).cloned()
    }

    fn is_restoring(&self, target: i32, front: i32, now: Instant, epoch: u64) -> bool {
        self.watches
            .get(&target)
            .is_some_and(|w| w.is_restoring(front, now, epoch))
    }

    /// Start or extend a watch when a guarded action begins. Preserves
    /// `order == true` when an active watch is already restoring
    /// `(target, front)` in `current_epoch`, and bumps `generation` so the
    /// watcher thread refreshes its restore/revert budget.
    fn begin(
        &mut self,
        target: i32,
        front: i32,
        order: bool,
        undo: UndoWatch,
        now: Instant,
        current_epoch: u64,
    ) -> WatchBegin {
        let generation = self.alloc_generation();
        let tail = now + ORDER_WATCH;
        let (effective_order, active_leases, until, running) = match self.watches.get(&target) {
            Some(existing) if existing.front == front => {
                let preserved = existing.is_restoring(front, now, current_epoch);
                (
                    order || preserved,
                    existing.active_leases.saturating_add(1),
                    existing.until.max(tail),
                    existing.running,
                )
            }
            Some(existing) => (
                order,
                existing.active_leases.saturating_add(1),
                tail,
                existing.running,
            ),
            None => (order, 1, tail, false),
        };
        let spawn = !running;
        self.watches.insert(
            target,
            Watch {
                until,
                front,
                order: effective_order,
                undo,
                active_leases,
                generation,
                running: true,
            },
        );
        WatchBegin {
            order: effective_order,
            spawn,
        }
    }

    /// Release one lease when its action ends and extend the post-action tail
    /// without bumping `generation` (so a single action's re-raising popup
    /// stays capped at [`MAX_RESTORES_PER_WATCH`] across the action and tail).
    /// Returns whether the caller must spawn a watcher thread.
    fn finish(&mut self, target: i32, front: i32, now: Instant) -> bool {
        // A live lease prevents expiry, including after a failed spawn.
        let Some(existing) = self.watches.get_mut(&target) else {
            return false;
        };
        existing.active_leases = existing.active_leases.saturating_sub(1);
        if existing.front == front {
            existing.until = existing.until.max(now + ORDER_WATCH);
        }
        let restart = !existing.running && existing.is_live(now);
        existing.running |= restart;
        restart
    }

    fn spawn_failed(&mut self, target: i32) {
        if let Some(existing) = self.watches.get_mut(&target) {
            existing.running = false;
            if existing.active_leases == 0 {
                self.watches.remove(&target);
            }
        }
    }

    /// Compute the next wait deadline for `target`'s watcher, or remove it and
    /// return `None` when no lease is live and the post-action tail has ended.
    fn poll_deadline(&mut self, target: i32, now: Instant) -> Option<Instant> {
        let existing = self.watches.get(&target)?;
        if existing.active_leases == 0 && now >= existing.until {
            self.watches.remove(&target);
            return None;
        }
        Some(if existing.active_leases > 0 {
            now + ORDER_POLL
        } else {
            existing.until.min(now + ORDER_POLL)
        })
    }
}

/// Per-generation restore and revert counters inside the watcher thread.
#[derive(Debug, Default)]
struct WatchBudget {
    generation: u64,
    restores: u32,
    reverts: u32,
}

impl WatchBudget {
    fn sync_generation(&mut self, generation: u64) {
        if self.generation != generation {
            self.generation = generation;
            self.restores = 0;
            self.reverts = 0;
        }
    }

    fn can_restore(&self) -> bool {
        self.restores < MAX_RESTORES_PER_WATCH
    }

    fn record_restore(&mut self) {
        self.restores = self.restores.saturating_add(1);
    }

    fn can_revert(&self) -> bool {
        self.reverts < MAX_RESTORES_PER_WATCH
    }

    fn record_revert(&mut self) {
        self.reverts = self.reverts.saturating_add(1);
    }
}

/// Protects one action. Native work is always performed outside the desktop
/// lock.
pub struct OrderWatch {
    desktop: &'static BackgroundMachine,
    target: i32,
    front: i32,
    order: bool,
    undo: UndoWatch,
    ops: KeyFocus,
}

impl Drop for OrderWatch {
    fn drop(&mut self) {
        if self.undo.is_armed() {
            self.ops.revert(self.target, self.front, &self.undo);
            if self.order && self.undo.is_armed() {
                self.ops.restore_raise(self.target, self.front);
            }
        }
        let restart = self
            .desktop
            .order()
            .finish(self.target, self.front, Instant::now());
        if restart {
            self.desktop.watch_order(self.target, self.ops);
        }
    }
}

impl BackgroundMachine {
    fn order(&self) -> MutexGuard<'_, WatchTable> {
        self.order.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(super) fn guard_order(
        &'static self,
        target: i32,
        front: i32,
        undo: UndoWatch,
        ops: KeyFocus,
        stack: Option<&WindowStack>,
    ) -> Option<OrderWatch> {
        if DesktopMode::foreground() || !undo.is_armed() {
            return None;
        }
        let epoch = undo.epoch();
        let restoring = self
            .order()
            .is_restoring(target, front, Instant::now(), epoch);
        let raised = || match stack {
            Some(stack) => stack.raised(target, front),
            None => ops.raised(target, front),
        };
        let order = restoring || !raised();
        let started = self
            .order()
            .begin(target, front, order, undo.clone(), Instant::now(), epoch);
        if started.spawn {
            self.watch_order(target, ops);
        }
        Some(OrderWatch {
            desktop: self,
            target,
            front,
            order: started.order,
            undo,
            ops,
        })
    }

    /// Whether an action on `target`, or on any target, runs or just ended, so
    /// a change by that target answers it. Not once the driver activated an app
    /// since: the change is that activation then.
    pub(super) fn guards(&self, target: Option<i32>) -> bool {
        let (now, watches) = (Instant::now(), self.order());
        let guards = |w: &Watch| w.is_live(now) && w.undo.current();
        match target {
            Some(target) => watches.watches.get(&target).is_some_and(guards),
            None => watches.watches.values().any(guards),
        }
    }

    fn watch_order(&'static self, target: i32, ops: KeyFocus) {
        let spawned = std::thread::Builder::new()
            .name("cua-order-watch".into())
            .spawn(move || {
                let mut budget = WatchBudget::default();
                loop {
                    let epoch = self.snapshot().epoch;
                    let Some(current) = self.order().get(target) else {
                        return;
                    };
                    if current.undo.is_armed() {
                        step_order_watch(
                            &current,
                            &mut budget,
                            current.undo.is_armed(),
                            || ops.revert(target, current.front, &current.undo),
                            || current.undo.is_armed() && ops.restore_raise(target, current.front),
                        );
                    }
                    let Some(next) = self.order().poll_deadline(target, Instant::now()) else {
                        return;
                    };
                    self.until(next, |s| (s.epoch != epoch).then_some(()));
                }
            });
        if spawned.is_err() {
            self.order().spawn_failed(target);
        }
    }
}

fn step_order_watch(
    current: &Watch,
    budget: &mut WatchBudget,
    epoch_current: bool,
    revert: impl FnOnce() -> bool,
    restore: impl FnOnce() -> bool,
) {
    budget.sync_generation(current.generation);
    if budget.can_revert() && revert() {
        budget.record_revert();
    }
    if current.order && budget.can_restore() && epoch_current && restore() {
        budget.record_restore();
    }
}

#[cfg(test)]
mod tests {
    use super::super::key_focus::tests::{desk, stack, win, TARGET, USER};
    use super::*;

    /// The checks before one input share a single read of the window order.
    #[test]
    fn arming_reuses_a_window_order_the_caller_has_read() {
        let below = stack(&[win(USER, true, 5), win(TARGET, true, 3)]);
        let raised = stack(&[win(TARGET, true, 3), win(USER, true, 5)]);
        // The live order says the opposite of what the caller read.
        for (read, live, restores) in [
            (Some(&below), TARGET, true),
            (Some(&raised), USER, false),
            (None, USER, true),
            (None, TARGET, false),
        ] {
            let (fake, guard) = desk();
            fake.desk().lift(live);
            let watch = guard.protect(TARGET, read).expect("guarded");
            assert_eq!(watch.order, restores, "{read:?}");
        }
    }

    #[test]
    fn a_target_is_guarded_through_its_action_and_the_tail_only() {
        let machine = BackgroundMachine::default();
        let begin = |target, now| {
            let undo = UndoWatch::arm();
            let epoch = undo.epoch();
            machine.order().begin(target, 7, true, undo, now, epoch);
        };
        assert!(!machine.guards(None));
        let Some(long_ago) = Instant::now().checked_sub(Duration::from_secs(60)) else {
            return;
        };
        begin(42, long_ago);
        assert!(machine.guards(Some(42)) && machine.guards(None), "acting");
        assert!(!machine.guards(Some(43)), "another app");
        machine.order().finish(42, 7, long_ago);
        assert!(!machine.guards(Some(42)) && !machine.guards(None), "over");
        begin(42, long_ago);
        machine.order().finish(42, 7, Instant::now());
        assert!(machine.guards(Some(42)), "just ended");
    }

    #[test]
    fn sticky_order_survives_overlapping_and_tail_watches_for_same_pair() {
        let mut table = WatchTable::default();
        let t0 = Instant::now();
        let undo1 = UndoWatch::arm();
        let epoch = undo1.epoch();

        // Action 1 starts with target below front (`order = true`).
        assert_eq!(
            table.begin(42, 7, true, undo1, t0, epoch),
            WatchBegin {
                order: true,
                spawn: true,
            }
        );
        assert!(table.is_restoring(42, 7, t0, epoch));
        assert!(!table.is_restoring(42, 9, t0, epoch));

        // Action 2 starts while Action 1's lease is live and sees target above
        // front (`order = false`) due to an unrestored transient raise.
        let t1 = t0 + Duration::from_millis(20);
        let undo2 = UndoWatch::arm();
        assert_eq!(
            table.begin(42, 7, false, undo2, t1, epoch),
            WatchBegin {
                order: true,
                spawn: false,
            }
        );
        assert!(table.get(42).unwrap().order);
        assert_eq!(table.get(42).unwrap().active_leases, 2);

        // Both leases finish; watch remains restoring during the 2.5 s tail.
        assert!(!table.finish(42, 7, t1 + Duration::from_millis(10)));
        assert!(!table.finish(42, 7, t1 + Duration::from_millis(20)));
        let t_tail = t1 + Duration::from_millis(500);
        let undo3 = UndoWatch::arm();
        assert_eq!(
            table.begin(42, 7, false, undo3, t_tail, epoch),
            WatchBegin {
                order: true,
                spawn: false,
            }
        );
        assert!(!table.finish(42, 7, t_tail));

        // A different front app does not inherit sticky `order = true`.
        let t_other = t_tail + Duration::from_millis(50);
        let undo_other = UndoWatch::arm();
        assert_eq!(
            table.begin(42, 9, false, undo_other, t_other, epoch),
            WatchBegin {
                order: false,
                spawn: false,
            }
        );
        assert!(!table.finish(42, 9, t_other));

        // After the tail expires (even before the watcher removes the entry),
        // `order = true` is no longer inherited.
        let mut expired_table = WatchTable::default();
        let u = UndoWatch::arm();
        let e = u.epoch();
        expired_table.begin(42, 7, true, u, t0, e);
        expired_table.finish(42, 7, t0);
        let past_tail = t0 + ORDER_WATCH + Duration::from_millis(1);
        assert!(!expired_table.is_restoring(42, 7, past_tail, e));
        assert_eq!(
            expired_table.begin(42, 7, false, UndoWatch::arm(), past_tail, e),
            WatchBegin {
                order: false,
                spawn: false,
            }
        );

        // An intentional activation (advanced epoch) or a user switch (`leave`)
        // ends sticky restoration.
        let mut epoch_table = WatchTable::default();
        let u = UndoWatch::arm();
        let e = u.epoch();
        epoch_table.begin(42, 7, true, u, t0, e);
        assert!(!epoch_table.is_restoring(42, 7, t0, e + 1));
        assert!(
            !epoch_table
                .begin(42, 7, false, UndoWatch::arm(), t0, e + 1)
                .order
        );

        let mut left_table = WatchTable::default();
        let u = UndoWatch::arm();
        let e = u.epoch();
        left_table.begin(42, 7, true, u.clone(), t0, e);
        u.leave();
        assert!(!left_table.is_restoring(42, 7, t0, e));
        assert!(
            !left_table
                .begin(42, 7, false, UndoWatch::arm(), t0, e)
                .order
        );

        // A watch that started with `order = false` stays false until a step
        // observes the target below front, and a stale finish from an earlier
        // `(42, 7)` lease cannot flip a newer `(42, 7)` `order = false` watch.
        let mut switch_table = WatchTable::default();
        let l1 = UndoWatch::arm();
        let e = l1.epoch();
        assert!(switch_table.begin(42, 7, true, l1, t0, e).order);
        let l2 = UndoWatch::arm();
        assert!(!switch_table.begin(42, 9, false, l2, t0, e).order);
        let l3 = UndoWatch::arm();
        assert!(!switch_table.begin(42, 7, false, l3, t0, e).order);
        switch_table.finish(42, 7, t0);
        assert!(!switch_table.get(42).unwrap().order);
        switch_table.finish(42, 9, t0);
        switch_table.finish(42, 7, t0);
        assert!(
            switch_table
                .begin(42, 7, true, UndoWatch::arm(), t0, e)
                .order
        );
    }

    #[test]
    fn restore_and_revert_budgets_reset_on_new_action_extension() {
        let mut table = WatchTable::default();
        let mut budget = WatchBudget::default();
        let t0 = Instant::now();
        let undo1 = UndoWatch::arm();
        let epoch = undo1.epoch();

        let started = table.begin(42, 7, true, undo1, t0, epoch);
        assert!(started.spawn);
        let gen1 = table.get(42).unwrap().generation;

        // Within a single generation, restores and reverts stop at MAX_RESTORES_PER_WATCH.
        let mut restores = 0;
        let mut reverts = 0;
        for _ in 0..(MAX_RESTORES_PER_WATCH + 2) {
            let current = table.get(42).unwrap();
            step_order_watch(
                &current,
                &mut budget,
                true,
                || {
                    reverts += 1;
                    true
                },
                || {
                    restores += 1;
                    true
                },
            );
        }
        assert_eq!(restores, MAX_RESTORES_PER_WATCH);
        assert_eq!(reverts, MAX_RESTORES_PER_WATCH);

        // Finishing the same lease extends the tail without refreshing the
        // budget, so one persistently re-raising popup stays capped.
        let t_drop = t0 + Duration::from_millis(100);
        assert!(!table.finish(42, 7, t_drop));
        assert_eq!(table.get(42).unwrap().generation, gen1);
        assert_eq!(table.get(42).unwrap().until, t_drop + ORDER_WATCH);
        let current = table.get(42).unwrap();
        step_order_watch(
            &current,
            &mut budget,
            true,
            || {
                reverts += 1;
                true
            },
            || {
                restores += 1;
                true
            },
        );
        assert_eq!(restores, MAX_RESTORES_PER_WATCH);
        assert_eq!(reverts, MAX_RESTORES_PER_WATCH);

        // Back-to-back subsequent actions within the 2.5 s tail bump the
        // generation without spawning a second thread, refreshing both budgets.
        for step in 1..=3 {
            let t = t_drop + Duration::from_millis(100 * step);
            let u = UndoWatch::arm();
            assert_eq!(
                table.begin(42, 7, true, u, t, epoch),
                WatchBegin {
                    order: true,
                    spawn: false,
                }
            );
            let current = table.get(42).unwrap();
            assert_ne!(current.generation, gen1);
            step_order_watch(
                &current,
                &mut budget,
                true,
                || {
                    reverts += 1;
                    true
                },
                || {
                    restores += 1;
                    true
                },
            );
            table.finish(42, 7, t);
        }
        assert_eq!(restores, MAX_RESTORES_PER_WATCH + 3);
        assert_eq!(reverts, MAX_RESTORES_PER_WATCH + 3);
    }

    #[test]
    fn order_watch_starts_before_drop_and_outlives_blocking_actions() {
        let mut table = WatchTable::default();
        let mut budget = WatchBudget::default();
        let t0 = Instant::now();
        let undo = UndoWatch::arm();
        let epoch = undo.epoch();

        // Watch activates immediately on `begin`, before `finish` (`Lease::drop`).
        assert_eq!(
            table.begin(42, 7, true, undo, t0, epoch),
            WatchBegin {
                order: true,
                spawn: true,
            }
        );
        let mut restored_during_action = 0;
        let current = table.get(42).unwrap();
        step_order_watch(
            &current,
            &mut budget,
            true,
            || false,
            || {
                restored_during_action += 1;
                true
            },
        );
        assert_eq!(restored_during_action, 1);

        // Even well past `ORDER_WATCH`, a live lease keeps the watch alive.
        let blocking_now = t0 + ORDER_WATCH + Duration::from_secs(10);
        assert_eq!(
            table.poll_deadline(42, blocking_now),
            Some(blocking_now + ORDER_POLL)
        );
        assert!(table.get(42).is_some());

        // Once the lease finishes, the watch stays alive for the full tail and
        // exits only after `t_end + ORDER_WATCH`.
        let t_end = blocking_now + Duration::from_secs(1);
        assert!(!table.finish(42, 7, t_end));
        assert_eq!(table.get(42).unwrap().active_leases, 0);
        let near_end = t_end + ORDER_WATCH - Duration::from_millis(5);
        assert_eq!(table.poll_deadline(42, near_end), Some(t_end + ORDER_WATCH));
        assert_eq!(table.poll_deadline(42, t_end + ORDER_WATCH), None);
        assert!(table.get(42).is_none());

        // If thread spawn fails while a lease is live, sticky order is kept and
        // `finish` retries spawning; if spawn fails with no live lease, the
        // entry is removed instead of leaking.
        let u = UndoWatch::arm();
        assert!(table.begin(99, 7, true, u, t0, epoch).spawn);
        table.spawn_failed(99);
        assert!(table.is_restoring(99, 7, t0, epoch));
        assert!(table.finish(99, 7, t0));
        table.spawn_failed(99);
        assert!(table.get(99).is_none());
    }
}
