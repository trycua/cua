// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the driver undoes while it works behind the user: activations of any
//! app, and raises over the user's window. One action's [`UndoWatch`] covers
//! all of it.

use super::key_focus::{KeyFocus, StackedWindow, WindowStack};
use super::FocusState;
use cua_driver_core::desktop_state::UndoWatch;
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
    /// The last id given to a suppression.
    ids: u64,
    detached: Option<Detached>,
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

/// The watch that outlives its action.
struct Detached {
    /// The suppression it keeps, if the action had one.
    id: Option<u64>,
    /// Until when an answer to the action is still expected.
    until: Instant,
    /// Ends it when the driver activates an app or hands the desktop over.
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
        if let Some(id) = self.detached.take().and_then(|detached| detached.id) {
            self.end(id);
        }
    }
}

/// Ends its suppression when dropped.
pub struct SuppressionLease {
    focus: &'static FocusState,
    id: u64,
}

impl SuppressionLease {
    pub fn limit(&self, deadline: Instant) {
        self.focus.lock().rights.limit(self.id, deadline);
    }

    /// Let the suppression go on for `grace`.
    pub fn expire_after(self, grace: Duration) {
        self.limit(Instant::now() + grace);
        std::mem::forget(self);
    }
}

impl Drop for SuppressionLease {
    fn drop(&mut self) {
        self.focus.lock().rights.end(self.id);
    }
}

impl FocusState {
    #[cfg(test)]
    pub(super) fn suppression_until(&self, pid: i32) -> Option<Instant> {
        self.lock()
            .rights
            .suppressions
            .iter()
            .find(|s| s.covers(pid))
            .map(|s| s.until)
    }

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
        let rights = &mut self.lock().rights;
        rights.ids += 1;
        let id = rights.ids;
        rights.suppressions.retain(|s| s.until > now);
        rights.suppressions.push(Suppression {
            id,
            target,
            allowed,
            prior,
            until: now + SUPPRESSION_LIMIT,
            undo,
        });
        SuppressionLease { focus: self, id }
    }

    pub(super) fn activation_changed<'a>(
        &'a self,
        pid: i32,
        user_switched: impl Fn() -> bool + 'a,
        frontmost: impl Fn() -> Option<i32> + 'a,
        restore: impl Fn(i32) + 'a,
    ) -> Option<impl Fn() + 'a> {
        let now = Instant::now();
        let due: Vec<_> = {
            let suppressions = &mut self.lock().rights.suppressions;
            suppressions.retain(|s| s.until > now);
            let covering = suppressions.iter().filter(|s| s.covers(pid));
            covering.map(|s| (s.id, s.prior, s.undo.clone())).collect()
        };
        (!due.is_empty()).then_some(move || {
            for (id, prior, undo) in &due {
                if frontmost() != Some(pid) || !undo.may_undo(&user_switched) {
                    continue;
                }
                let live = self
                    .lock()
                    .rights
                    .suppressions
                    .iter()
                    .any(|s| s.id == *id && s.until > Instant::now());
                if live && undo.is_armed() {
                    restore(*prior);
                }
            }
        })
    }
}

impl KeyFocus {
    /// Keep the remaining notification window after a fast observation.
    /// The native observer checks the deadline. No input lane is held.
    pub fn detach(self, lease: Option<SuppressionLease>, until: Instant) {
        let undo = UndoWatch::arm_on(|| self.desktop());
        let id = lease.map(|lease| std::mem::ManuallyDrop::new(lease).id);
        let rights = &mut self.state().lock().rights;
        rights.end_detached();
        if let Some(id) = id {
            rights.limit(id, until);
        }
        rights.detached = Some(Detached { id, until, undo });
    }

    pub fn end_detached(self) {
        self.state().lock().rights.end_detached();
    }

    pub fn has_detached(self) -> bool {
        let state = self.state().lock();
        let expected = |d: &Detached| d.until > Instant::now() && d.undo.is_armed();
        state.rights.detached.as_ref().is_some_and(expected)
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
    /// Ordinary windows above `target` when the order began, front to back.
    covering: Vec<StackedWindow>,
    /// The last restore could not raise one of `covering`, so the order on
    /// screen may be wrong with the target below all of them.
    unfinished: bool,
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

    /// Whether the order of its target below `front` is being kept.
    fn is_kept(&self, front: i32, now: Instant) -> bool {
        self.front == front && self.raises && self.is_live(now) && self.undo.is_armed()
    }
}

impl Rights {
    fn order(&mut self, target: i32) -> Option<&mut Order> {
        self.orders.iter_mut().find(|order| order.target == target)
    }

    /// Whether the order of `target` below `front` is being kept. A transient
    /// raise from an earlier step is not the user's resting window order.
    fn restores(&mut self, target: i32, front: i32, now: Instant) -> bool {
        self.order(target).is_some_and(|o| o.is_kept(front, now))
    }

    /// The windows to put back above `target` and the right to do so, if
    /// `stack` shows it over one it was below. Its order then stays live until
    /// [`Self::restored`], so an action that begins meanwhile sees it. When no
    /// kept order is disturbed, `stack` is how the user has their windows now,
    /// so later restores follow it.
    pub(super) fn displaced(
        &mut self,
        target: i32,
        front: i32,
        stack: &WindowStack,
    ) -> Option<(Vec<StackedWindow>, UndoWatch)> {
        let now = Instant::now();
        let kept = |o: &Order| o.is_kept(front, now);
        let displaced = |o: &Order| o.unfinished || stack.displaced(o.target, &o.covering);
        let disturbed = |o: &Order| stack.raised(o.target, front) || displaced(o);
        if let Some(order) = self.order(target).filter(|o| kept(o)) {
            if displaced(order) {
                order.actions += 1;
                return Some((order.covering.clone(), order.undo.clone()));
            }
        }
        // An empty order is a failed read.
        if !stack.0.is_empty() && !self.orders.iter().any(|o| kept(o) && disturbed(o)) {
            for order in self.orders.iter_mut().filter(|o| kept(o)) {
                order.covering = stack.covering(order.target);
            }
        }
        None
    }

    /// The restore that [`Self::displaced`] asked for ended, with every window
    /// raised if `complete`. A new tail begins: an action may have read the
    /// window order while it ran.
    pub(super) fn restored(&mut self, target: i32, complete: bool, now: Instant) {
        if let Some(order) = self.order(target) {
            order.actions -= 1;
            order.unfinished = !complete;
            order.until = order.until.max(now + ORDER_TAIL);
        }
    }

    /// An action on `target` begins. Whether the order is restored, and
    /// whether the caller must start the thread that does so.
    #[cfg(test)]
    fn begin(
        &mut self,
        target: i32,
        front: i32,
        raises: bool,
        undo: UndoWatch,
        now: Instant,
    ) -> (bool, bool) {
        self.begin_with_covering(target, front, raises, undo, now, Vec::new())
    }

    /// Begin an action on `target`, keeping `covering`, the ordinary windows
    /// above `target` before the action, so a raise can put the same stack
    /// back.
    pub(super) fn begin_with_covering(
        &mut self,
        target: i32,
        front: i32,
        raises: bool,
        undo: UndoWatch,
        now: Instant,
        covering: Vec<StackedWindow>,
    ) -> (bool, bool) {
        let restoring = self.restores(target, front, now);
        let raises = raises || restoring;
        let covering = if !raises {
            Vec::new()
        } else if restoring {
            self.orders
                .iter()
                .find(|o| o.target == target && o.front == front)
                .map(|o| o.covering.clone())
                .unwrap_or(covering)
        } else {
            covering
        };
        let mut order = Order {
            target,
            front,
            raises,
            covering,
            unfinished: false,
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

    /// `stack` as it will be once the orders kept now are restored. A thread
    /// may be halfway through one, with no window out of place yet.
    fn settled(&self, front: i32, now: Instant, stack: WindowStack) -> WindowStack {
        let kept = self.orders.iter().filter(|o| o.is_kept(front, now));
        kept.fold(stack, |stack, order| stack.restored(&order.covering))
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
        revert: impl FnOnce() -> (bool, Option<i32>),
        restore: impl FnOnce(Option<i32>) -> bool,
    ) {
        let armed = || order.undo.is_armed();
        if !self.undo.is(&order.undo) {
            *self = Self {
                undo: order.undo.clone(),
                ..Self::default()
            };
        }
        let observed_front = if self.reverts < MAX_RESTORES && armed() {
            let (reverted, observed) = revert();
            if reverted {
                self.reverts += 1;
            }
            observed
        } else {
            None
        };
        if self.raises < MAX_RESTORES && order.raises && armed() && restore(observed_front) {
            self.raises += 1;
        }
    }
}

/// Protects one action. Native work is always performed outside the lock.
pub struct OrderWatch {
    target: i32,
    front: i32,
    raises: bool,
    undo: UndoWatch,
    ops: KeyFocus,
    finished: bool,
}

impl OrderWatch {
    /// Complete the watch explicitly, reusing `observed_front` only when the
    /// caller just read WindowServer's frontmost process with no intervening
    /// focus mutation.
    pub fn finish_with_observed_front(mut self, observed_front: Option<i32>) {
        self.finish_inner(observed_front);
    }

    fn finish_inner(&mut self, observed_front: Option<i32>) {
        if self.finished {
            return;
        }
        self.finished = true;
        let Self { target, front, .. } = *self;
        if self.undo.is_armed() {
            let (_, current) =
                self.ops
                    .revert_observing_front(target, front, &self.undo, observed_front);
            if self.raises && self.undo.is_armed() {
                self.ops.restore_raise(target, front, current);
            }
        }
        let now = Instant::now();
        let restart = self.ops.state().lock().rights.finish(target, front, now);
        if restart {
            self.ops.watch_order(target);
        }
    }
}

impl Drop for OrderWatch {
    fn drop(&mut self) {
        self.finish_inner(None);
    }
}

impl KeyFocus {
    #[cfg(test)]
    pub(super) fn guard_order(
        self,
        target: i32,
        front: i32,
        undo: UndoWatch,
        stack: Option<&WindowStack>,
    ) -> OrderWatch {
        self.guard_order_with_stack(target, front, undo, || match stack {
            Some(stack) => stack.clone(),
            None => self.current_stack(),
        })
    }

    pub(super) fn guard_order_with_stack(
        self,
        target: i32,
        front: i32,
        undo: UndoWatch,
        stack: impl FnOnce() -> WindowStack,
    ) -> OrderWatch {
        let now = Instant::now();
        let restores = self.state().lock().rights.restores(target, front, now);
        // Read outside the lock, and only when no order is kept yet.
        let stack = (!restores).then(stack);
        let now = Instant::now();
        let mut state = self.state().lock();
        let stack = stack.map(|stack| state.rights.settled(front, now, stack));
        let raises = stack.as_ref().is_none_or(|s| !s.raised(target, front));
        let covering = match stack {
            Some(stack) if raises => stack.covering(target),
            _ => Vec::new(),
        };
        let (raises, start) =
            state
                .rights
                .begin_with_covering(target, front, raises, undo.clone(), now, covering);
        drop(state);
        if start {
            self.watch_order(target);
        }
        OrderWatch {
            target,
            front,
            raises,
            undo,
            ops: self,
            finished: false,
        }
    }

    fn watch_order(self, target: i32) {
        let watch = move || {
            let mut spent = Spent::default();
            loop {
                // Before the order and its native reads, so a notice that
                // races them is not slept through.
                let epoch = self.desktop().snapshot().epoch;
                let kept = self.state().lock().rights.kept(target, Instant::now());
                let Some(order) = kept else {
                    return;
                };
                spent.step(
                    &order,
                    || self.revert_observing_front(target, order.front, &order.undo, None),
                    |front| self.restore_order(target, order.front, front),
                );
                self.desktop()
                    .changed_after(epoch, Instant::now() + ORDER_POLL);
            }
        };
        let thread = std::thread::Builder::new().name("cua-order-watch".into());
        if thread.spawn(watch).is_err() {
            self.state().lock().rights.unwatched(target);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::key_focus::tests::{desk, eventually, stack, win, TARGET, USER};
    use super::*;
    use cua_driver_core::desktop_state::DesktopState;
    use std::cell::{Cell, RefCell};

    fn machine() -> &'static DesktopState {
        Box::leak(Box::default())
    }

    /// A right on the shared desktop would end with another test's activation.
    fn armed(desktop: &'static DesktopState) -> UndoWatch {
        UndoWatch::arm_on(|| desktop)
    }

    // ── Activations ──────────────────────────────────────────────────────────

    /// The apps that an activation of `pid` would make active again.
    fn undone(guard: KeyFocus, pid: i32) -> Vec<i32> {
        let restored = RefCell::new(Vec::new());
        let restore = |prior| restored.borrow_mut().push(prior);
        if let Some(work) = guard
            .state()
            .activation_changed(pid, || false, || Some(pid), restore)
        {
            work();
        }
        restored.into_inner()
    }

    fn suppress(
        guard: KeyFocus,
        target: Option<i32>,
        allowed: Option<i32>,
        prior: i32,
    ) -> SuppressionLease {
        let undo = armed(guard.desktop());
        guard.state().suppress(target, allowed, prior, undo)
    }

    fn active(guard: KeyFocus) -> usize {
        guard.state().lock().rights.suppressions.len()
    }

    #[test]
    fn a_suppression_ends_with_its_lease_or_a_driver_activation() {
        let guard = desk().1;
        let lease = suppress(guard, Some(42), None, 7);
        assert_eq!(undone(guard, 42), [7]);
        assert!(undone(guard, 99).is_empty(), "another app");
        // The driver's own activation (bring_to_front, foreground delivery).
        guard.desktop().note_activation();
        assert!(undone(guard, 42).is_empty());
        drop(lease);
        assert_eq!(active(guard), 0);
    }

    #[test]
    fn without_a_target_every_app_but_the_prior_and_the_allowed_one_is_undone() {
        let guard = desk().1;
        let lease = suppress(guard, None, None, 7);
        assert_eq!(undone(guard, 99), [7]);
        assert!(undone(guard, 7).is_empty(), "don't fight ourselves");
        drop(lease);
        // A background pixel click intentionally makes its target AppKit-active
        // without raising it.
        let _lease = suppress(guard, None, Some(42), 7);
        assert!(undone(guard, 42).is_empty() && undone(guard, 7).is_empty());
        assert_eq!(undone(guard, 99), [7]);
    }

    #[test]
    fn an_expired_suppression_is_dropped_by_the_next_notice_or_action() {
        let guard = desk().1;
        let expired = || {
            let lease = suppress(guard, Some(42), None, 7);
            lease.expire_after(Duration::ZERO);
        };
        expired();
        assert_eq!(active(guard), 1, "outlives its lease");
        assert!(undone(guard, 42).is_empty());
        assert_eq!(active(guard), 0);
        expired();
        let _lease = suppress(guard, Some(1), None, 2);
        assert_eq!(active(guard), 1);
    }

    #[test]
    fn a_detached_suppression_lasts_until_its_end_or_the_next_one() {
        let guard = desk().1;
        let soon = Instant::now() + Duration::from_secs(60);
        guard.detach(Some(suppress(guard, Some(42), None, 7)), soon);
        assert!(guard.has_detached());
        assert_eq!(undone(guard, 42), [7]);
        guard.detach(Some(suppress(guard, Some(43), None, 8)), soon);
        assert!(undone(guard, 42).is_empty());
        assert_eq!(undone(guard, 43), [8]);
        guard.end_detached();
        assert!(!guard.has_detached() && active(guard) == 0);
        guard.detach(Some(suppress(guard, Some(42), None, 7)), Instant::now());
        assert!(!guard.has_detached() && undone(guard, 42).is_empty());
    }

    /// The driver's own activation ends the detached watch with every other
    /// right, although the desktop knows nothing of it.
    #[test]
    fn a_detached_suppression_ends_with_the_era_it_was_detached_in() {
        let guard = desk().1;
        let soon = Instant::now() + Duration::from_secs(60);
        for lease in [Some(suppress(guard, Some(42), None, 7)), None] {
            guard.detach(lease, soon);
            assert!(guard.has_detached());
            guard.desktop().note_activation();
            assert!(!guard.has_detached() && undone(guard, 42).is_empty());
        }
    }

    #[test]
    fn each_restore_asks_its_right_again_after_previous_callbacks() {
        let guard = desk().1;
        let _leases = [7, 8].map(|prior| suppress(guard, Some(42), None, prior));
        assert_eq!(undone(guard, 42), [7, 8], "both cover it");
        let restored = Cell::new(0);
        let restore = |_| {
            restored.set(restored.get() + 1);
            // Native callbacks can re-enter the machine.
            guard.desktop().note_activation();
        };
        guard
            .state()
            .activation_changed(42, || false, || Some(42), restore)
            .unwrap()();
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
    fn a_raise_restores_all_windows_that_were_above_the_target() {
        const OTHER: i32 = -73;
        let (fake, guard) = desk();
        let original = stack(&[
            win(USER, true, 5),
            win(USER, true, 6),
            win(OTHER, true, 4),
            win(TARGET, true, 3),
        ]);
        fake.desk().stack = original.clone();
        let mut rights = Rights::default();
        let covering = original.covering(TARGET);
        rights.begin_with_covering(
            TARGET,
            USER,
            true,
            armed(guard.desktop()),
            Instant::now(),
            covering,
        );
        guard.state().lock().rights = rights;
        fake.desk().stack = stack(&[
            win(TARGET, true, 3),
            win(USER, true, 5),
            win(USER, true, 6),
            win(OTHER, true, 4),
        ]);

        assert!(guard.restore_order(TARGET, USER, None));
        assert_eq!(fake.desk().stack, original);
    }

    #[test]
    fn a_partial_raise_failure_is_retried_until_every_window_is_restored() {
        const OTHER: i32 = -73;
        let (fake, guard) = desk();
        let original = stack(&[
            win(USER, true, 5),
            win(USER, true, 6),
            win(OTHER, true, 4),
            win(TARGET, true, 3),
        ]);
        let mut rights = Rights::default();
        rights.begin_with_covering(
            TARGET,
            USER,
            true,
            armed(guard.desktop()),
            Instant::now(),
            original.covering(TARGET),
        );
        guard.state().lock().rights = rights;
        fake.desk().stack = stack(&[
            win(TARGET, true, 3),
            win(USER, true, 5),
            win(USER, true, 6),
            win(OTHER, true, 4),
        ]);
        fake.desk().deny_window = Some((OTHER, 4));

        assert!(guard.restore_order(TARGET, USER, None));
        assert_ne!(fake.desk().stack, original);
        fake.desk().deny_window = None;
        assert!(guard.restore_order(TARGET, USER, None));
        assert_eq!(fake.desk().stack, original);
    }

    #[test]
    fn a_window_that_did_not_rise_is_tried_again_though_the_target_is_below() {
        const OTHER: i32 = -73;
        let (fake, guard) = desk();
        let resting = stack(&[
            win(USER, true, 5),
            win(OTHER, true, 4),
            win(OTHER, true, 8),
            win(TARGET, true, 3),
        ]);
        ordered(guard, &resting);
        // Over the lowest window alone.
        fake.desk().stack = stack(&[
            win(USER, true, 5),
            win(OTHER, true, 4),
            win(TARGET, true, 3),
            win(OTHER, true, 8),
        ]);
        fake.desk().deny_window = Some((OTHER, 4));
        assert!(guard.restore_order(TARGET, USER, None));
        assert_ne!(fake.desk().stack, resting);
        fake.desk().deny_window = None;
        assert!(guard.restore_order(TARGET, USER, None));
        assert_eq!(fake.desk().stack, resting);
        assert!(!guard.restore_order(TARGET, USER, None));
    }

    #[test]
    fn a_raise_restores_the_prefix_above_a_multi_window_target() {
        let (fake, guard) = desk();
        let original = stack(&[
            win(USER, true, 5),
            win(TARGET, true, 7),
            win(USER, true, 6),
            win(TARGET, true, 3),
        ]);
        fake.desk().stack = original.clone();
        let mut rights = Rights::default();
        rights.begin_with_covering(
            TARGET,
            USER,
            true,
            armed(guard.desktop()),
            Instant::now(),
            original.covering(TARGET),
        );
        guard.state().lock().rights = rights;
        fake.desk().stack = stack(&[
            win(TARGET, true, 3),
            win(USER, true, 5),
            win(TARGET, true, 7),
            win(USER, true, 6),
        ]);

        assert!(guard.restore_order(TARGET, USER, None));
        assert_eq!(fake.desk().stack, original);
    }

    /// A watched order of `TARGET` below `USER`, as an action that found
    /// `resting` on screen begins it.
    fn ordered(guard: KeyFocus, resting: &WindowStack) {
        let undo = armed(guard.desktop());
        let covering = resting.covering(TARGET);
        let now = Instant::now();
        let rights = &mut guard.state().lock().rights;
        rights.begin_with_covering(TARGET, USER, true, undo, now, covering);
    }

    #[test]
    fn windows_of_the_user_between_those_of_the_target_are_no_raise() {
        let (fake, guard) = desk();
        let resting = stack(&[
            win(USER, true, 5),
            win(TARGET, true, 7),
            win(USER, true, 6),
            win(TARGET, true, 3),
        ]);
        fake.desk().stack = resting.clone();
        ordered(guard, &resting);
        assert!(!guard.restore_order(TARGET, USER, None));
        // The upper window rises alone, and one restore is enough.
        fake.desk().lift_window(TARGET, 7);
        assert!(guard.restore_order(TARGET, USER, None));
        assert_eq!(fake.desk().stack, resting);
        assert!(!guard.restore_order(TARGET, USER, None));
        // So does a window that is new.
        fake.desk().stack.0.insert(0, win(TARGET, true, 9));
        assert!(guard.restore_order(TARGET, USER, None));
        assert_eq!(fake.desk().stack.0[..3], resting.0[..3]);
    }

    #[test]
    fn a_restore_follows_what_the_user_did_to_their_windows_since() {
        const OTHER: i32 = -73;
        let (fake, guard) = desk();
        ordered(
            guard,
            &stack(&[
                win(USER, true, 5),
                win(USER, true, 6),
                win(OTHER, true, 4),
                win(TARGET, true, 3),
            ]),
        );
        // They closed 4, opened 8 and went to 6 while the target stayed below.
        let now = stack(&[
            win(USER, true, 6),
            win(OTHER, true, 8),
            win(USER, true, 5),
            win(TARGET, true, 3),
        ]);
        fake.desk().stack = now.clone();
        assert!(!guard.restore_order(TARGET, USER, None));
        fake.desk().lift(TARGET);
        assert!(guard.restore_order(TARGET, USER, None));
        assert_eq!(fake.desk().stack, now);
        assert_eq!(fake.called(&format!("raise_window {OTHER} 4")), 0);

        // They go to a new window while the target is raised: it stays on top.
        fake.desk().lift(TARGET);
        fake.desk().stack.0.insert(0, win(USER, true, 9));
        fake.desk().focused = Some(9);
        assert!(guard.restore_order(TARGET, USER, None));
        assert_eq!(fake.desk().stack.0[0], win(USER, true, 9));
        assert_eq!(fake.desk().stack.0[1..], now.0);
    }

    #[test]
    fn a_failed_read_or_another_raised_target_does_not_change_the_order_to_restore() {
        const OTHER: i32 = -73;
        let (fake, guard) = desk();
        let resting = stack(&[
            win(USER, true, 5),
            win(OTHER, true, 4),
            win(TARGET, true, 3),
        ]);
        ordered(guard, &resting);
        let undo = armed(guard.desktop());
        let covering = resting.covering(OTHER);
        let now = Instant::now();
        guard
            .state()
            .lock()
            .rights
            .begin_with_covering(OTHER, USER, true, undo, now, covering);
        fake.desk().stack = WindowStack::default();
        assert!(!guard.restore_order(TARGET, USER, None));
        // The target is over the other one, which is not disturbed itself.
        let partly = stack(&[
            win(USER, true, 5),
            win(TARGET, true, 3),
            win(OTHER, true, 4),
        ]);
        fake.desk().stack = partly;
        assert!(!guard.restore_order(OTHER, USER, None));
        assert!(guard.restore_order(TARGET, USER, None));
        assert_eq!(fake.desk().stack, resting);
    }

    #[test]
    fn an_action_on_a_covering_app_does_not_keep_an_order_that_is_being_restored() {
        const OTHER: i32 = -73;
        const THIRD: i32 = -74;
        let (user, target) = (win(USER, true, 5), win(TARGET, true, 3));
        let (other, third) = (win(OTHER, true, 4), win(THIRD, true, 8));
        let (target_1, other_2) = (win(TARGET, true, 7), win(OTHER, true, 9));
        for (resting, partly) in [
            // The user's window alone is back, then one more of the others.
            (
                vec![user, other, third, target],
                vec![user, target, other, third],
            ),
            (
                vec![user, other, third, target],
                vec![third, user, target, other],
            ),
            // The app acted on is itself above the user's window for a moment.
            (
                vec![user, other, third, target],
                vec![other, third, user, target],
            ),
            (
                vec![user, other, third, target],
                vec![other, user, target, third],
            ),
            // The windows of both apps lie between one another.
            (
                vec![user, other, target_1, other_2, target],
                vec![user, target_1, other, other_2, target],
            ),
        ] {
            let (resting, partly) = (stack(&resting), stack(&partly));
            let (fake, guard) = desk();
            ordered(guard, &resting);
            fake.desk().stack = partly.clone();
            let undo = armed(guard.desktop());
            let _watch = guard.guard_order(OTHER, USER, undo, Some(&partly));
            let covering = |target| {
                let rights = &mut guard.state().lock().rights;
                rights.order(target).unwrap().covering.clone()
            };
            assert_eq!(covering(OTHER), resting.covering(OTHER));
            eventually("both agree on the order", || {
                guard.restore_order(TARGET, USER, None);
                fake.desk().stack == resting
            });
            assert_eq!(covering(OTHER), resting.covering(OTHER));
        }
    }

    /// An action, and the release of a key-focus theft, put back the user's
    /// window only, and do not wait while the thread restores the others.
    #[test]
    fn an_action_neither_raises_the_other_windows_nor_waits_for_them() {
        let (fake, guard) = desk();
        let resting = stack(&[win(USER, true, 5), win(USER, true, 6), win(TARGET, true, 3)]);
        ordered(guard, &resting);
        fake.desk().stack = resting;
        fake.desk().lift(TARGET);
        let _restoring = guard.state().try_restore().unwrap();
        assert!(guard.restore_raise(TARGET, USER, None));
        assert_eq!(fake.called(&format!("raise {USER}")), 1);
        assert_eq!(fake.called(&format!("raise_window {USER} 6")), 0);
    }

    #[test]
    fn a_restore_that_outlasts_the_tail_still_ends_with_the_users_window_on_top() {
        let (fake, guard) = desk();
        let resting = stack(&[win(USER, true, 5), win(USER, true, 6), win(TARGET, true, 3)]);
        ordered(guard, &resting);
        fake.desk().stack = resting.clone();
        fake.desk().lift(TARGET);
        fake.desk().raise_delay = Duration::from_millis(60);
        {
            let rights = &mut guard.state().lock().rights;
            let order = rights.order(TARGET).unwrap();
            order.actions = 0;
            order.until = Instant::now() + Duration::from_millis(50);
        }
        assert!(guard.restore_order(TARGET, USER, None));
        assert_eq!(fake.desk().stack, resting);
    }

    #[test]
    fn an_action_during_a_restore_that_outlasts_the_tail_keeps_the_restored_order() {
        const OTHER: i32 = -73;
        let (fake, guard) = desk();
        let resting = stack(&[
            win(USER, true, 5),
            win(OTHER, true, 4),
            win(TARGET, true, 3),
        ]);
        ordered(guard, &resting);
        let partly = stack(&[
            win(USER, true, 5),
            win(TARGET, true, 3),
            win(OTHER, true, 4),
        ]);
        fake.desk().stack = partly.clone();
        {
            let rights = &mut guard.state().lock().rights;
            assert!(rights.displaced(TARGET, USER, &partly).is_some());
            let order = rights.order(TARGET).unwrap();
            order.actions -= 1;
            order.until = Instant::now();
        }
        // The other action reads the order now, and begins once that is over.
        guard
            .state()
            .lock()
            .rights
            .restored(TARGET, true, Instant::now());
        let _watch = guard.guard_order(OTHER, USER, armed(guard.desktop()), Some(&partly));
        let rights = &mut guard.state().lock().rights;
        assert_eq!(
            rights.order(OTHER).unwrap().covering,
            resting.covering(OTHER)
        );
        assert_eq!(rights.order(TARGET).unwrap().actions, 0);
    }

    #[test]
    fn a_restore_stops_once_the_driver_activated_an_app() {
        let (fake, guard) = desk();
        let resting = stack(&[win(USER, true, 5), win(USER, true, 6), win(TARGET, true, 3)]);
        ordered(guard, &resting);
        fake.desk().stack = resting;
        fake.desk().lift(TARGET);
        guard.desktop().note_activation();
        guard.restore_order(TARGET, USER, None);
        assert_eq!(fake.called(&format!("raise_window {USER} 6")), 0);
    }

    #[test]
    fn a_follow_up_action_keeps_the_covering_windows_of_an_active_order() {
        let desktop = machine();
        let mut rights = Rights::default();
        let now = Instant::now();
        let covering = vec![win(USER, true, 5), win(USER, true, 6)];
        assert_eq!(
            rights.begin_with_covering(42, USER, true, armed(desktop), now, covering.clone()),
            (true, true)
        );
        assert_eq!(rights.order(42).unwrap().covering, covering);

        assert_eq!(
            rights.begin_with_covering(42, USER, false, armed(desktop), now, Vec::new()),
            (true, false)
        );
        assert_eq!(rights.order(42).unwrap().covering, covering);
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
            spent.step(&order, || (count(&reverts), None), |_| count(&raises));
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

    #[test]
    fn order_watch_drop_queries_frontmost_only_once_when_revert_is_noop() {
        let (fake, guard) = desk();
        fake.desk().front = Some(USER);
        fake.desk().stack = stack(&[win(TARGET, true, 3), win(USER, true, 5)]);
        let watch = OrderWatch {
            target: TARGET,
            front: USER,
            raises: true,
            undo: armed(guard.desktop()),
            ops: guard,
            finished: false,
        };
        drop(watch);
        let d = fake.desk();
        assert_eq!(d.front_process_calls, 1);
        assert_eq!(d.frontmost_calls, 0);
        // Raise check still ran and restored USER above TARGET.
        assert!(d.calls.iter().any(|c| c == &format!("raise {USER}")));
    }

    #[test]
    fn order_watch_drop_re_reads_frontmost_after_revert_mutates() {
        let (fake, guard) = desk();
        // TARGET stole frontmost and raised itself above USER.
        fake.desk().front = Some(TARGET);
        fake.desk().stack = stack(&[win(TARGET, true, 3), win(USER, true, 5)]);
        let watch = OrderWatch {
            target: TARGET,
            front: USER,
            raises: true,
            undo: armed(guard.desktop()),
            ops: guard,
            finished: false,
        };
        drop(watch);
        let d = fake.desk();
        // revert called front_process (1 to detect TARGET + 1 after return_key),
        // and because it mutated focus, restore_raise re-read frontmost fresh.
        assert_eq!(d.front_process_calls, 2);
        assert_eq!(d.frontmost_calls, 1);
        assert!(d.calls.iter().any(|c| c == &format!("return_key {USER}")));
        assert!(d.calls.iter().any(|c| c == &format!("raise {USER}")));
    }

    #[test]
    fn order_watch_finish_with_observed_front_reuses_front_and_is_idempotent() {
        let (fake, guard) = desk();
        fake.desk().front = Some(USER);
        fake.desk().stack = stack(&[win(TARGET, true, 3), win(USER, true, 5)]);
        let watch = OrderWatch {
            target: TARGET,
            front: USER,
            raises: true,
            undo: armed(guard.desktop()),
            ops: guard,
            finished: false,
        };
        // Explicit finish consumes watch and runs Drop as a no-op.
        watch.finish_with_observed_front(Some(USER));
        let d = fake.desk();
        assert_eq!(d.front_process_calls, 0);
        assert_eq!(d.frontmost_calls, 0);
        assert_eq!(
            d.calls
                .iter()
                .filter(|c| *c == &format!("raise {USER}"))
                .count(),
            1
        );
    }

    #[test]
    fn spent_step_threads_observed_front_into_restore_only_without_mutation() {
        let desktop = machine();
        let mut rights = Rights::default();
        let t0 = Instant::now();
        rights.begin(42, 7, true, armed(desktop), t0);
        let order = rights.kept(42, t0).expect("watched");
        let mut spent = Spent::default();

        let seen = Cell::new(None);
        spent.step(
            &order,
            || (false, Some(7)),
            |front| {
                seen.set(front);
                false
            },
        );
        assert_eq!(seen.get(), Some(7));

        let seen_after_revert = Cell::new(Some(999));
        spent.step(
            &order,
            || (true, None),
            |front| {
                seen_after_revert.set(front);
                false
            },
        );
        assert_eq!(seen_after_revert.get(), None);
    }
}
