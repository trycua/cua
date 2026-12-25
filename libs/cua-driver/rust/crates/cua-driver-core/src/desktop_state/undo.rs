// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the driver may undo while it works behind the user. An app can raise
//! or activate itself in answer to a background action, also after the tool
//! returned. One right per action covers all of it, and an intentional
//! activation or evidence of a user switch ends that right for good.

use super::{desktop, DesktopMode, DesktopState, KeyFocus, WindowStack};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Activations are undone at most this long, also for a leaked lease.
const SUPPRESSION_LIMIT: Duration = Duration::from_secs(5);
/// How long the order stays watched after a guarded action ends. A target
/// can raise a window a moment after the call that caused it returns (a
/// banner, a sheet, or a menu that a renderer process opens later).
const ORDER_TAIL: Duration = Duration::from_millis(2500);
// Some stacking changes have no native notification. Desktop events
// wake the worker early. Polling is bounded to the background watch.
const ORDER_POLL: Duration = Duration::from_millis(20);
const MAX_RESTORES: u32 = 3;

/// Everything that may be undone now.
#[derive(Default)]
pub(super) struct Rights {
    suppressions: Vec<Suppression>,
    orders: Vec<Order>,
    /// The suppression that outlives its action, and until when an answer to
    /// that action is still expected.
    detached: Option<(Instant, Option<u64>)>,
}

/// One action's right to undo activations, shared by all its leases and
/// loops.
#[derive(Clone, Default)]
pub struct UndoWatch(Option<Arc<Right>>);

struct Right {
    desktop: &'static DesktopState,
    era: u64,
    left: AtomicBool,
}

impl UndoWatch {
    pub fn arm() -> Self {
        Self::arm_on(desktop)
    }

    pub(super) fn arm_on(desktop: impl FnOnce() -> &'static DesktopState) -> Self {
        Self((!DesktopMode::foreground()).then(|| {
            let desktop = desktop();
            Arc::new(Right {
                desktop,
                era: desktop.enter(),
                left: AtomicBool::new(false),
            })
        }))
    }

    fn is(&self, other: &Self) -> bool {
        matches!((&self.0, &other.0), (Some(a), Some(b)) if Arc::ptr_eq(a, b))
    }

    /// The driver activated no app since this watch was armed.
    fn is_current(&self) -> bool {
        self.0.as_ref().is_some_and(|r| r.desktop.era() == r.era)
    }

    /// Whether this watch may still undo: it has left nothing alone and the
    /// driver activated no app since it was armed.
    pub fn is_armed(&self) -> bool {
        let kept = |right: &Arc<Right>| !right.left.load(Ordering::SeqCst);
        self.is_current() && self.0.as_ref().is_some_and(kept)
    }

    /// Leave every change alone from now on.
    pub fn leave(&self) {
        if let Some(right) = &self.0 {
            right.left.store(true, Ordering::SeqCst);
        }
    }

    /// Whether the activation just observed may be undone. Call it only when
    /// there is one to undo: a `false` is final for this watch.
    pub fn may_undo(&self, user_switched: impl FnOnce() -> bool) -> bool {
        // An input probe can overlap another action taking ownership, or a
        // second watcher of this action that leaves the change alone.
        let undo = self.is_armed() && !user_switched() && self.is_armed();
        if !undo {
            self.leave();
        }
        undo
    }

    /// Follow a late application activation only while this launch owns
    /// the handback. A successful one-shot restore or a user switch ends
    /// the watch. Some applications repeatedly raise on receiving files.
    pub async fn watch_launch(
        &self,
        delay: Duration,
        interval: Duration,
        limit: Duration,
        is_target: impl Fn() -> bool,
        user_switched: impl Fn() -> bool,
        mut restore: impl FnMut() -> bool,
    ) {
        let start = tokio::time::Instant::now();
        let end = start + limit;
        let mut next = start + delay;
        while next <= end && self.is_armed() {
            tokio::time::sleep_until(next).await;
            if !self.is_armed() || tokio::time::Instant::now() > end {
                return;
            }
            if is_target() && (!self.may_undo(&user_switched) || restore()) {
                return;
            }
            if interval.is_zero() {
                return;
            }
            next = tokio::time::Instant::now() + interval;
        }
    }
}

// ── Activations ──────────────────────────────────────────────────────────────

/// Undo activations by `target`, or by any app but `prior` and `allowed`. A
/// target may be unknown until its launch returns.
struct Suppression {
    id: u64,
    target: Option<i32>,
    allowed: Option<i32>,
    prior: i32,
    until: Instant,
    undo: UndoWatch,
}

impl Suppression {
    fn covers(&self, pid: i32) -> bool {
        self.allowed != Some(pid) && self.target.map_or(pid != self.prior, |t| t == pid)
    }
}

impl Rights {
    fn limit(&mut self, id: u64, until: Instant) {
        let of = self.suppressions.iter_mut().find(|s| s.id == id);
        if let Some(suppression) = of {
            suppression.until = suppression.until.min(until);
        }
    }

    fn end(&mut self, id: u64) {
        self.suppressions.retain(|s| s.id != id);
    }

    fn end_detached(&mut self) {
        if let Some((_, Some(id))) = self.detached.take() {
            self.end(id);
        }
    }
}

/// Ends its suppression when dropped.
pub struct SuppressionLease {
    desktop: &'static DesktopState,
    id: u64,
}

impl SuppressionLease {
    pub fn limit(&self, deadline: Instant) {
        self.desktop.lock().rights.limit(self.id, deadline);
    }

    /// Let the suppression go on for `grace`.
    pub fn expire_after(self, grace: Duration) {
        self.limit(Instant::now() + grace);
        std::mem::forget(self);
    }
}

impl Drop for SuppressionLease {
    fn drop(&mut self) {
        self.desktop.lock().rights.end(self.id);
    }
}

impl DesktopState {
    /// Install a bounded suppression. An intentional activation supersedes
    /// every earlier one even when a native notification arrives late.
    pub(super) fn suppress(
        &'static self,
        target: Option<i32>,
        allowed: Option<i32>,
        prior: i32,
        undo: UndoWatch,
    ) -> SuppressionLease {
        let now = Instant::now();
        let mut state = self.lock();
        let id = state.next_id();
        let suppressions = &mut state.rights.suppressions;
        suppressions.retain(|s| s.until > now);
        suppressions.push(Suppression {
            id,
            target,
            allowed,
            prior,
            until: now + SUPPRESSION_LIMIT,
            undo,
        });
        SuppressionLease { desktop: self, id }
    }

    /// The native observer saw `pid` become active. Only this calls `restore`.
    pub(super) fn activation_changed(
        &self,
        pid: i32,
        user_switched: impl Fn() -> bool,
        restore: impl Fn(i32),
    ) {
        let now = Instant::now();
        let due: Vec<_> = {
            let suppressions = &mut self.lock().rights.suppressions;
            suppressions.retain(|s| s.until > now);
            let covering = suppressions.iter().filter(|s| s.covers(pid));
            covering.map(|s| (s.prior, s.undo.clone())).collect()
        };
        // One restore can trigger another activation. Ask each right again,
        // outside the lock and after any earlier callback.
        for (prior, undo) in due {
            if undo.may_undo(&user_switched) {
                restore(prior);
            }
        }
    }

    /// Keep the remaining notification window after a fast observation.
    /// The native observer checks the deadline. No input lane is held.
    pub fn detach(&self, lease: Option<SuppressionLease>, until: Instant) {
        self.enter();
        let id = lease.map(|lease| std::mem::ManuallyDrop::new(lease).id);
        let rights = &mut self.lock().rights;
        rights.end_detached();
        if let Some(id) = id {
            rights.limit(id, until);
        }
        rights.detached = Some((until, id));
    }

    pub fn end_detached(&self) {
        self.lock().rights.end_detached();
    }

    pub fn has_detached(&self) -> bool {
        let detached = self.lock().rights.detached;
        detached.is_some_and(|(until, _)| until > Instant::now())
    }
}

// ── Raises and the window order ──────────────────────────────────────────────

/// One target's watch during and after a guarded action. Some window managers
/// raise a target independently of keyboard focus, so a thread per target
/// observes both.
#[derive(Clone)]
struct Order {
    target: i32,
    front: i32,
    /// Also restore the window order (off when the user had put the target
    /// above their window before the action).
    raises: bool,
    /// The latest action's right to undo the target's changes.
    undo: UndoWatch,
    /// The end of the tail after the last action.
    until: Instant,
    /// Actions that run now. Blocking ones remain covered past `until`.
    actions: usize,
    /// A thread observes this target.
    watched: bool,
}

impl Order {
    fn is_live(&self, now: Instant) -> bool {
        self.actions > 0 || now < self.until
    }
}

impl Rights {
    fn order(&mut self, target: i32) -> Option<&mut Order> {
        self.orders.iter_mut().find(|order| order.target == target)
    }

    /// Whether the order of `target` below `front` is being kept. A transient
    /// raise from an earlier step is not the user's resting window order.
    fn restores(&mut self, target: i32, front: i32, now: Instant) -> bool {
        self.order(target)
            .is_some_and(|o| o.front == front && o.raises && o.is_live(now) && o.undo.is_armed())
    }

    /// An action on `target` begins. Whether the order is restored, and
    /// whether the caller must start the thread that does so.
    fn begin(
        &mut self,
        target: i32,
        front: i32,
        raises: bool,
        undo: UndoWatch,
        now: Instant,
    ) -> (bool, bool) {
        let raises = raises || self.restores(target, front, now);
        let mut order = Order {
            target,
            front,
            raises,
            undo,
            until: now + ORDER_TAIL,
            actions: 1,
            watched: true,
        };
        let Some(known) = self.order(target) else {
            self.orders.push(order);
            return (raises, true);
        };
        order.actions += known.actions;
        if known.front == front {
            order.until = order.until.max(known.until);
        }
        let watched = std::mem::replace(known, order).watched;
        (raises, !watched)
    }

    /// An action on `target` ended, and its tail begins. Whether the caller
    /// must start a thread for it, as after a failed start.
    fn finish(&mut self, target: i32, front: i32, now: Instant) -> bool {
        // A running action keeps its order, whatever became of the thread.
        let Some(order) = self.order(target) else {
            return false;
        };
        order.actions -= 1;
        if order.front == front {
            order.until = order.until.max(now + ORDER_TAIL);
        }
        order.is_live(now) && !std::mem::replace(&mut order.watched, true)
    }

    /// The order of `target`, unless its last action and tail are over.
    fn kept(&mut self, target: i32, now: Instant) -> Option<Order> {
        self.orders.retain(|o| o.target != target || o.is_live(now));
        self.order(target).cloned()
    }

    /// No thread could be started for `target`.
    fn unwatched(&mut self, target: i32) {
        self.orders.retain(|o| o.target != target || o.actions > 0);
        if let Some(order) = self.order(target) {
            order.watched = false;
        }
    }

    /// Whether an action on `target`, or on any target, runs or just ended, so
    /// a change by that target answers it. Not once the driver activated an app
    /// since: the change is that activation then.
    pub(super) fn guards(&self, target: Option<i32>) -> bool {
        let now = Instant::now();
        self.orders.iter().any(|order| {
            target.is_none_or(|target| order.target == target)
                && order.is_live(now)
                && order.undo.is_current()
        })
    }
}

/// How often the thread acted for one action. A popup that raises itself again
/// and again is left alone in the end.
#[derive(Default)]
struct Spent {
    undo: UndoWatch,
    reverts: u32,
    raises: u32,
}

impl Spent {
    fn step(
        &mut self,
        order: &Order,
        revert: impl FnOnce() -> bool,
        restore: impl FnOnce() -> bool,
    ) {
        let armed = || order.undo.is_armed();
        if !self.undo.is(&order.undo) {
            *self = Self {
                undo: order.undo.clone(),
                ..Self::default()
            };
        }
        if self.reverts < MAX_RESTORES && armed() && revert() {
            self.reverts += 1;
        }
        if self.raises < MAX_RESTORES && order.raises && armed() && restore() {
            self.raises += 1;
        }
    }
}

/// Protects one action. Native work is always performed outside the desktop
/// lock.
pub struct OrderWatch {
    desktop: &'static DesktopState,
    target: i32,
    front: i32,
    raises: bool,
    undo: UndoWatch,
    ops: KeyFocus,
}

impl Drop for OrderWatch {
    fn drop(&mut self) {
        let Self { target, front, .. } = *self;
        if self.undo.is_armed() {
            self.ops.revert(target, front, &self.undo);
            if self.raises && self.undo.is_armed() {
                self.ops.restore_raise(target, front);
            }
        }
        let now = Instant::now();
        let restart = self.desktop.lock().rights.finish(target, front, now);
        if restart {
            self.desktop.watch_order(target, self.ops);
        }
    }
}

impl DesktopState {
    pub(super) fn guard_order(
        &'static self,
        target: i32,
        front: i32,
        undo: UndoWatch,
        ops: KeyFocus,
        stack: Option<&WindowStack>,
    ) -> OrderWatch {
        let now = Instant::now();
        let restores = self.lock().rights.restores(target, front, now);
        let raises = restores
            || !match stack {
                Some(stack) => stack.raised(target, front),
                None => ops.raised(target, front),
            };
        let now = Instant::now();
        let mut state = self.lock();
        let (raises, start) = state.rights.begin(target, front, raises, undo.clone(), now);
        drop(state);
        if start {
            self.watch_order(target, ops);
        }
        OrderWatch {
            desktop: self,
            target,
            front,
            raises,
            undo,
            ops,
        }
    }

    fn watch_order(&'static self, target: i32, ops: KeyFocus) {
        let watch = move || {
            let mut spent = Spent::default();
            loop {
                let mut state = self.lock();
                let epoch = state.view.epoch;
                let Some(order) = state.rights.kept(target, Instant::now()) else {
                    return;
                };
                drop(state);
                spent.step(
                    &order,
                    || ops.revert(target, order.front, &order.undo),
                    || ops.restore_raise(target, order.front),
                );
                self.changed_after(epoch, Instant::now() + ORDER_POLL);
            }
        };
        let thread = std::thread::Builder::new().name("cua-order-watch".into());
        if thread.spawn(watch).is_err() {
            self.lock().rights.unwatched(target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::key_focus::tests::{desk, stack, win, TARGET, USER};
    use super::*;
    use std::cell::{Cell, RefCell};

    fn machine() -> &'static DesktopState {
        Box::leak(Box::default())
    }

    /// A right on the shared desktop would end with another test's activation.
    fn armed(desktop: &'static DesktopState) -> UndoWatch {
        UndoWatch::arm_on(|| desktop)
    }

    #[tokio::test]
    async fn a_foreground_or_cancelled_launch_never_probes_or_restores() {
        let direct = DesktopMode::Foreground
            .scope(async { UndoWatch::arm() })
            .await;
        let cancelled = armed(machine());
        cancelled.leave();
        for watch in [direct, cancelled] {
            assert!(!watch.is_armed());
            watch
                .watch_launch(
                    Duration::ZERO,
                    Duration::from_millis(10),
                    Duration::from_secs(1),
                    || panic!("unexpected focus probe"),
                    || panic!("unexpected input probe"),
                    || panic!("unexpected focus handback"),
                )
                .await;
        }
    }

    #[test]
    fn an_activation_during_the_input_probe_cancels_the_restore() {
        let desktop = machine();
        let watch = armed(desktop);
        let probe = || {
            desktop.note_activation();
            false
        };
        assert!(!watch.may_undo(probe) && !watch.is_armed());
    }

    #[test]
    fn an_undo_needs_its_own_era_and_no_user_input() {
        let desktop = machine();
        let watch = armed(desktop);
        assert!(watch.may_undo(|| false) && watch.may_undo(|| false));
        // The driver activated an app since the watch was armed, or handed the
        // desktop over. Isolation that starts again is another era.
        for leave in [false, true] {
            let watch = armed(desktop);
            desktop.end_era(leave);
            armed(desktop);
            assert!(!watch.may_undo(|| panic!("not asked")));
        }
    }

    /// The user switched to the target while one lease watched; a later check
    /// by another lease or loop of the same action, after the input is old,
    /// must not undo that switch.
    #[test]
    fn a_left_change_stays_left_for_the_whole_action() {
        let desktop = machine();
        let watch = armed(desktop);
        let loop_after = watch.clone();
        assert!(!watch.may_undo(|| true));
        assert!(!loop_after.may_undo(|| false) && !watch.is_armed());
        assert!(armed(desktop).is_armed(), "the next action's own right");
    }

    // ── Activations ──────────────────────────────────────────────────────────

    /// The apps that an activation of `pid` would make active again.
    fn undone(desktop: &DesktopState, pid: i32) -> Vec<i32> {
        let restored = RefCell::new(Vec::new());
        desktop.activation_changed(pid, || false, |prior| restored.borrow_mut().push(prior));
        restored.into_inner()
    }

    fn suppress(
        desktop: &'static DesktopState,
        target: Option<i32>,
        allowed: Option<i32>,
        prior: i32,
    ) -> SuppressionLease {
        desktop.suppress(target, allowed, prior, armed(desktop))
    }

    fn active(desktop: &DesktopState) -> usize {
        desktop.lock().rights.suppressions.len()
    }

    #[test]
    fn a_suppression_ends_with_its_lease_or_a_driver_activation() {
        let desktop = machine();
        let lease = suppress(desktop, Some(42), None, 7);
        assert_eq!(undone(desktop, 42), [7]);
        assert!(undone(desktop, 99).is_empty(), "another app");
        // The driver's own activation (bring_to_front, foreground delivery).
        desktop.note_activation();
        assert!(undone(desktop, 42).is_empty());
        drop(lease);
        assert_eq!(active(desktop), 0);
    }

    #[test]
    fn without_a_target_every_app_but_the_prior_and_the_allowed_one_is_undone() {
        let desktop = machine();
        let lease = suppress(desktop, None, None, 7);
        assert_eq!(undone(desktop, 99), [7]);
        assert!(undone(desktop, 7).is_empty(), "don't fight ourselves");
        drop(lease);
        // A background pixel click intentionally makes its target AppKit-active
        // without raising it.
        let _lease = suppress(desktop, None, Some(42), 7);
        assert!(undone(desktop, 42).is_empty() && undone(desktop, 7).is_empty());
        assert_eq!(undone(desktop, 99), [7]);
    }

    #[test]
    fn an_expired_suppression_is_dropped_by_the_next_notice_or_action() {
        let desktop = machine();
        let expired = || {
            let lease = suppress(desktop, Some(42), None, 7);
            lease.expire_after(Duration::ZERO);
        };
        expired();
        assert_eq!(active(desktop), 1, "outlives its lease");
        assert!(undone(desktop, 42).is_empty());
        assert_eq!(active(desktop), 0);
        expired();
        let _lease = suppress(desktop, Some(1), None, 2);
        assert_eq!(active(desktop), 1);
    }

    #[test]
    fn a_detached_suppression_lasts_until_its_end_or_the_next_one() {
        let desktop = machine();
        let soon = Instant::now() + Duration::from_secs(60);
        desktop.detach(Some(suppress(desktop, Some(42), None, 7)), soon);
        assert!(desktop.has_detached());
        assert_eq!(undone(desktop, 42), [7]);
        desktop.detach(Some(suppress(desktop, Some(43), None, 8)), soon);
        assert!(undone(desktop, 42).is_empty());
        assert_eq!(undone(desktop, 43), [8]);
        desktop.end_detached();
        assert!(!desktop.has_detached() && active(desktop) == 0);
        desktop.detach(Some(suppress(desktop, Some(42), None, 7)), Instant::now());
        assert!(!desktop.has_detached() && undone(desktop, 42).is_empty());
    }

    #[test]
    fn each_restore_asks_its_right_again_after_previous_callbacks() {
        let desktop = machine();
        let _leases = [7, 8].map(|prior| suppress(desktop, Some(42), None, prior));
        assert_eq!(undone(desktop, 42), [7, 8], "both cover it");
        let restored = Cell::new(0);
        let restore = |_| {
            restored.set(restored.get() + 1);
            // Native callbacks can re-enter the machine.
            desktop.note_activation();
        };
        desktop.activation_changed(42, || false, restore);
        assert_eq!(restored.get(), 1);
    }

    // ── Raises and the window order ──────────────────────────────────────────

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
            assert_eq!(watch.raises, restores, "{read:?}");
        }
    }

    #[test]
    fn a_target_is_guarded_through_its_action_and_the_tail_only() {
        let desktop = machine();
        let mut rights = Rights::default();
        assert!(!rights.guards(None));
        let Some(long_ago) = Instant::now().checked_sub(Duration::from_secs(60)) else {
            return;
        };
        rights.begin(42, 7, true, armed(desktop), long_ago);
        assert!(rights.guards(Some(42)) && rights.guards(None), "acting");
        assert!(!rights.guards(Some(43)), "another app");
        rights.finish(42, 7, long_ago);
        assert!(!rights.guards(Some(42)) && !rights.guards(None), "over");
        rights.begin(42, 7, true, armed(desktop), long_ago);
        rights.finish(42, 7, Instant::now());
        assert!(rights.guards(Some(42)), "just ended");
        desktop.note_activation();
        assert!(!rights.guards(Some(42)), "the driver activated an app");
    }

    #[test]
    fn a_restored_order_survives_overlapping_actions_and_their_tail_for_one_pair_only() {
        let desktop = machine();
        let undo = || armed(desktop);
        let t0 = Instant::now();
        let mut rights = Rights::default();
        // The target starts below the user's window, and a thread must watch.
        assert_eq!(rights.begin(42, 7, true, undo(), t0), (true, true));
        assert!(rights.restores(42, 7, t0) && !rights.restores(42, 9, t0));

        // A second action sees the target above it, after a raise that was not
        // yet put back.
        let t1 = t0 + Duration::from_millis(20);
        assert_eq!(rights.begin(42, 7, false, undo(), t1), (true, false));
        assert_eq!(rights.order(42).unwrap().actions, 2);
        // Both end. The order is still restored during the tail.
        assert!(!rights.finish(42, 7, t1) && !rights.finish(42, 7, t1));
        let tail = t1 + Duration::from_millis(500);
        assert_eq!(rights.begin(42, 7, false, undo(), tail), (true, false));
        rights.finish(42, 7, tail);

        // Neither another app in front nor an action after the tail inherits it.
        assert_eq!(rights.begin(42, 9, false, undo(), tail), (false, false));
        rights.finish(42, 9, tail);
        assert!(rights.begin(42, 9, true, undo(), tail).0);
        rights.finish(42, 9, tail);
        let after = tail + ORDER_TAIL + Duration::from_millis(1);
        assert!(!rights.restores(42, 9, after));
        assert!(!rights.begin(42, 9, false, undo(), after).0);

        // An intentional activation or a user switch ends it.
        let mut rights = Rights::default();
        rights.begin(42, 7, true, undo(), t0);
        desktop.note_activation();
        assert!(!rights.begin(42, 7, false, undo(), t0).0);
        let switched = undo();
        rights.begin(42, 7, true, switched.clone(), t0);
        switched.leave();
        assert!(!rights.begin(42, 7, false, undo(), t0).0);

        // The end of an earlier action on the same pair does not turn it on.
        let mut rights = Rights::default();
        rights.begin(42, 7, true, undo(), t0);
        rights.begin(42, 9, false, undo(), t0);
        assert!(!rights.begin(42, 7, false, undo(), t0).0);
        rights.finish(42, 7, t0);
        assert!(!rights.order(42).unwrap().raises);
        rights.finish(42, 9, t0);
        rights.finish(42, 7, t0);
        assert!(rights.begin(42, 7, true, undo(), t0).0);
    }

    #[test]
    fn each_action_may_put_a_raise_and_an_activation_back_three_times() {
        let desktop = machine();
        let mut rights = Rights::default();
        let t0 = Instant::now();
        let (reverts, raises) = (Cell::new(0), Cell::new(0));
        let count = |done: &Cell<u32>| {
            done.set(done.get() + 1);
            true
        };
        let mut spent = Spent::default();
        let mut step = |rights: &mut Rights, now| {
            let order = rights.kept(42, now).expect("watched");
            spent.step(&order, || count(&reverts), || count(&raises));
            (reverts.get(), raises.get())
        };
        rights.begin(42, 7, true, armed(desktop), t0);
        for _ in 0..MAX_RESTORES + 2 {
            step(&mut rights, t0);
        }
        // The tail of the same action gets no more: one popup that raises
        // itself again and again is left alone.
        rights.finish(42, 7, t0);
        assert_eq!(step(&mut rights, t0), (MAX_RESTORES, MAX_RESTORES));
        for action in 1..=3 {
            assert_eq!(
                rights.begin(42, 7, true, armed(desktop), t0),
                (true, false),
                "one thread"
            );
            let more = MAX_RESTORES + action;
            assert_eq!(step(&mut rights, t0), (more, more));
            rights.finish(42, 7, t0);
        }
        // Nothing is put back once the user switched.
        let switched = armed(desktop);
        rights.begin(42, 7, true, switched.clone(), t0);
        switched.leave();
        assert_eq!(step(&mut rights, t0), (MAX_RESTORES + 3, MAX_RESTORES + 3));
    }

    #[test]
    fn an_order_is_kept_through_a_blocking_action_and_its_tail() {
        let desktop = machine();
        let mut rights = Rights::default();
        let t0 = Instant::now();
        rights.begin(42, 7, true, armed(desktop), t0);
        let blocking = t0 + ORDER_TAIL + Duration::from_secs(10);
        assert!(rights.kept(42, blocking).is_some());
        assert!(!rights.finish(42, 7, blocking));
        let end = blocking + ORDER_TAIL;
        assert!(rights.kept(42, end - Duration::from_millis(5)).is_some());
        assert!(rights.kept(42, end).is_none() && rights.orders.is_empty());

        // Without a thread the order stays, and the end of the action asks for
        // one again. With no action left it is dropped.
        rights.begin(99, 7, true, armed(desktop), t0);
        rights.unwatched(99);
        assert!(rights.restores(99, 7, t0));
        assert!(rights.finish(99, 7, t0), "start one now");
        rights.unwatched(99);
        assert!(rights.orders.is_empty());
    }
}
