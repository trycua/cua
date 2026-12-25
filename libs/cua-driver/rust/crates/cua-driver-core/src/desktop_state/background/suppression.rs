// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Reactive handback for applications that raise themselves during a
//! background action. A target may be unknown until its launch returns.
//! Only the native observer invokes the restore callback.

use super::{BackgroundMachine, Decision, DesktopMode, UndoWatch};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

const ENTRY_DEADLINE: Duration = Duration::from_secs(5);
const JANITOR_TICK: Duration = Duration::from_secs(1);

#[derive(Clone, Debug)]
pub struct SuppressionFlags {
    pub came_forward: Arc<AtomicBool>,
    pub restored: Arc<AtomicBool>,
}

#[derive(Clone, Debug)]
struct Entry {
    target_pid: Option<i32>,
    allowed_pid: Option<i32>,
    restore_to: i32,
    deadline: Instant,
    watch: UndoWatch,
    observed: Option<SuppressionFlags>,
}

#[derive(Default)]
struct Entries {
    active: HashMap<u64, Entry>,
    next: u64,
    cleanup: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Default)]
pub(super) struct Dispatcher(Mutex<Entries>);

pub(super) type Pending = (Instant, Option<SuppressionLease>);

pub struct SuppressionLease {
    handle: u64,
    dispatcher: Arc<Dispatcher>,
    released: bool,
}

impl SuppressionLease {
    pub fn limit(&self, deadline: Instant) {
        if let Some(entry) = self.dispatcher.lock().active.get_mut(&self.handle) {
            entry.deadline = entry.deadline.min(deadline);
        }
    }

    pub fn expire_after(mut self, grace: Duration) {
        self.limit(Instant::now() + grace);
        self.released = true;
    }

    pub fn release(self) {
        drop(self)
    }
}

impl Drop for SuppressionLease {
    fn drop(&mut self) {
        if !self.released {
            self.dispatcher.remove(self.handle);
        }
    }
}

/// While any is alive, no other process can take the foreground.
pub struct ForegroundHold {
    machine: &'static BackgroundMachine,
    lock: fn(bool) -> bool,
}

impl Drop for ForegroundHold {
    fn drop(&mut self) {
        let mut holders = self.machine.foreground_holds();
        *holders -= 1;
        if *holders == 0 {
            (self.lock)(false);
        }
    }
}

impl BackgroundMachine {
    fn foreground_holds(&self) -> std::sync::MutexGuard<'_, usize> {
        self.foreground_holds
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Overlapping background launches share the one native lock. `lock` takes
    /// it (`true`), for the first of them, and releases it after the last.
    pub fn hold_foreground(&'static self, lock: fn(bool) -> bool) -> Option<ForegroundHold> {
        let mut holders = self.foreground_holds();
        if *holders == 0 && !lock(true) {
            return None;
        }
        *holders += 1;
        Some(ForegroundHold {
            machine: self,
            lock,
        })
    }

    fn pending(&self) -> std::sync::MutexGuard<'_, Option<Pending>> {
        self.detached
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Keep the remaining notification window after a fast observation.
    /// The native observer checks the deadline. No input lane is held.
    pub fn detach(&self, lease: Option<SuppressionLease>, until: Instant) {
        if let Some(l) = &lease {
            l.limit(until);
        }
        let prior = self.enter().pending().replace((until, lease));
        drop(prior);
    }

    pub fn end_detached(&self) {
        let released = self.pending().take();
        drop(released);
    }

    pub fn has_detached(&self) -> bool {
        self.pending()
            .as_ref()
            .is_some_and(|(end, _)| *end > Instant::now())
    }

    /// Install a bounded active entry. An intentional activation supersedes
    /// every earlier entry even when a native notification arrives late.
    pub fn suppress(
        &self,
        target: Option<i32>,
        allowed: Option<i32>,
        prior: i32,
        origin: &'static str,
        watch: UndoWatch,
        observed: Option<SuppressionFlags>,
    ) -> Option<SuppressionLease> {
        if DesktopMode::foreground() || !watch.is_armed() {
            return None;
        }
        let dispatcher = self.suppression.get_or_init(Default::default);
        let handle = dispatcher.add_entry(target, allowed, prior, origin, watch, observed);
        Some(SuppressionLease {
            handle,
            dispatcher: dispatcher.clone(),
            released: false,
        })
    }

    pub fn activation_changed(
        &self,
        pid: i32,
        user_switched: impl Fn() -> bool,
        restore: impl Fn(i32) -> bool,
    ) {
        if let Some(dispatcher) = self.suppression.get() {
            dispatch_matches(
                dispatcher,
                pid,
                |watch| watch.decide(&user_switched) == Decision::Undo,
                restore,
            );
        }
    }
}

impl Dispatcher {
    fn lock(&self) -> std::sync::MutexGuard<'_, Entries> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn add_entry(
        self: &Arc<Self>,
        target_pid: Option<i32>,
        allowed_pid: Option<i32>,
        restore_to: i32,
        origin: &'static str,
        watch: UndoWatch,
        observed: Option<SuppressionFlags>,
    ) -> u64 {
        tracing::trace!(
            target_pid,
            allowed_pid,
            restore_to,
            origin,
            "watching background activation"
        );
        let mut state = self.lock();
        let id = state.next;
        state.next = id.wrapping_add(1);
        state.active.insert(
            id,
            Entry {
                target_pid,
                allowed_pid,
                restore_to,
                deadline: Instant::now() + ENTRY_DEADLINE,
                watch,
                observed,
            },
        );
        // An early call on an OS thread may have no Tokio runtime. Retry on
        // each add, including after a runtime shuts down. Only one cleanup
        // task can own the table, and it exits as soon as the table empties.
        if state.cleanup.as_ref().is_none_or(|task| task.is_finished()) {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let weak = Arc::downgrade(self);
                state.cleanup = Some(runtime.spawn(async move {
                    loop {
                        tokio::time::sleep(JANITOR_TICK).await;
                        let Some(dispatcher) = weak.upgrade() else {
                            return;
                        };
                        let mut state = dispatcher.lock();
                        let now = Instant::now();
                        state.active.retain(|_, e| e.deadline > now);
                        if state.active.is_empty() {
                            state.cleanup = None;
                            return;
                        }
                    }
                }));
            }
        }
        id
    }

    fn remove(&self, handle: u64) {
        self.lock().active.remove(&handle);
    }

    fn snapshot_match_targets(&self, activated_pid: i32) -> Vec<Entry> {
        let mut state = self.lock();
        let now = Instant::now();
        state.active.retain(|_, e| e.deadline > now);
        state
            .active
            .values()
            .filter_map(|e| {
                if e.allowed_pid == Some(activated_pid)
                    || !e
                        .target_pid
                        .map_or(activated_pid != e.restore_to, |pid| pid == activated_pid)
                {
                    return None;
                }
                if let Some(flags) = &e.observed {
                    flags.came_forward.store(true, Ordering::SeqCst);
                }
                Some(e.clone())
            })
            .collect()
    }
}

fn dispatch_matches(
    dispatcher: &Dispatcher,
    activated_pid: i32,
    may_undo: impl Fn(&UndoWatch) -> bool,
    restore: impl Fn(i32) -> bool,
) {
    // One restore can trigger another activation. Recheck each entry at
    // admission, outside the table lock and after any earlier callback.
    for entry in dispatcher.snapshot_match_targets(activated_pid) {
        if !may_undo(&entry.watch) {
            continue;
        }
        let did_restore = restore(entry.restore_to);
        if let Some(flags) = entry.observed {
            flags.restored.store(did_restore, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
impl Dispatcher {
    fn new() -> Self {
        Self::default()
    }
    fn len(&self) -> usize {
        self.lock().active.len()
    }
    fn add(self: &Arc<Self>, target: Option<i32>, prior: i32, origin: &'static str) -> u64 {
        self.add_entry(target, None, prior, origin, UndoWatch::arm(), None)
    }
    fn add_allowing(self: &Arc<Self>, allowed: i32, prior: i32, origin: &'static str) -> u64 {
        self.add_entry(None, Some(allowed), prior, origin, UndoWatch::arm(), None)
    }
    fn snapshot_matches(&self, pid: i32, may_undo: impl Fn(&UndoWatch) -> bool) -> Vec<i32> {
        self.snapshot_match_targets(pid)
            .into_iter()
            .filter(|e| may_undo(&e.watch))
            .map(|e| e.restore_to)
            .collect()
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// Every entry may undo; the epoch rule has its own test.
    const ANY: fn(&UndoWatch) -> bool = |_| true;

    /// An entry armed before a driver activation never restores: the
    /// activation is the driver's own (bring_to_front, foreground delivery).
    #[test]
    fn an_entry_armed_before_a_driver_activation_does_not_restore() {
        let d = Arc::new(Dispatcher::new());
        let _h = d.add(Some(42), 7, "test.epoch");
        let armed = crate::desktop_state::desktop().activation();
        assert_eq!(d.snapshot_matches(42, |w| w.epoch() == armed), vec![7]);
        assert!(d
            .snapshot_matches(42, |w| w.epoch() == armed + 1)
            .is_empty());
    }

    #[test]
    fn dispatcher_add_match_remove() {
        let d = Arc::new(Dispatcher::new());
        let h = d.add(Some(42), 7, "test.add");
        assert_eq!(d.len(), 1);
        let matches = d.snapshot_matches(42, ANY);
        assert_eq!(matches, vec![7]);
        // Non-matching pid: no restore candidates.
        assert!(d.snapshot_matches(99, ANY).is_empty());
        d.remove(h);
        assert_eq!(d.len(), 0);
    }

    /// Wildcard entries (`target_pid = None`) match every activation
    /// except the entry's own restore_to pid.
    #[test]
    fn wildcard_matches_all_but_restore_to() {
        let d = Arc::new(Dispatcher::new());
        let _h = d.add(None, 7, "test.wild");
        // pid 99 != restore_to 7 → should match.
        assert_eq!(d.snapshot_matches(99, ANY), vec![7]);
        // pid 7 == restore_to → must NOT match (don't fight ourselves).
        assert!(d.snapshot_matches(7, ANY).is_empty());
    }

    /// A background pixel click intentionally makes its target AppKit-active
    /// without raising it. The wildcard guard must allow that one pid while
    /// continuing to suppress unrelated cross-app activations.
    #[test]
    fn wildcard_can_allow_intentional_target_activation() {
        let d = Arc::new(Dispatcher::new());
        let _h = d.add_allowing(42, 7, "test.allow");

        assert!(
            d.snapshot_matches(42, ANY).is_empty(),
            "intentional target activation must not be restored before the click"
        );
        assert_eq!(
            d.snapshot_matches(99, ANY),
            vec![7],
            "unrelated activations must remain suppressed"
        );
        assert!(
            d.snapshot_matches(7, ANY).is_empty(),
            "restoring the original foreground must never recurse"
        );
    }

    /// Lease Drop is the standard remove path.
    #[test]
    fn lease_drop_removes_entry() {
        // Use a private dispatcher to avoid singleton coupling.
        let d = Arc::new(Dispatcher::new());
        let h = d.add(Some(1), 2, "test.lease");
        let lease = SuppressionLease {
            handle: h,
            dispatcher: Arc::clone(&d),
            released: false,
        };
        assert_eq!(d.len(), 1);
        drop(lease);
        assert_eq!(d.len(), 0);
    }

    /// Explicit release() short-circuits the Drop path.
    #[test]
    fn lease_release_removes_entry() {
        let d = Arc::new(Dispatcher::new());
        let h = d.add(Some(1), 2, "test.lease");
        let lease = SuppressionLease {
            handle: h,
            dispatcher: Arc::clone(&d),
            released: false,
        };
        lease.release();
        assert_eq!(d.len(), 0);
    }

    /// Force a leaked entry whose deadline is already past, then call
    /// reap_expired and snapshot_matches — both must purge it.
    #[test]
    fn deadline_reaps_leaked_entry() {
        let d = Arc::new(Dispatcher::new());
        // Insert a handle manually with a past deadline.
        let id = 42;
        {
            let mut guard = d.lock();
            guard.active.insert(
                id,
                Entry {
                    target_pid: Some(42),
                    allowed_pid: None,
                    restore_to: 7,
                    deadline: Instant::now() - Duration::from_secs(1),
                    watch: UndoWatch::arm(),
                    observed: None,
                },
            );
        }
        assert_eq!(d.len(), 1);
        // snapshot_matches reaps expired entries before matching.
        let matches = d.snapshot_matches(42, ANY);
        assert!(matches.is_empty(), "expired entry should not fire");
        assert_eq!(d.len(), 0, "snapshot_matches should purge expired");
    }

    /// Verifies the CodeRabbit #2 fix: `add()` always calls
    /// `kick_janitor()`, regardless of whether the map was empty.
    ///
    /// Scenario: first `add()` happens outside a tokio runtime —
    /// `kick_janitor()` short-circuits via `Handle::try_current()` and
    /// leaves `started = false`. A second `add()` from a tokio-aware
    /// caller (the more common case in practice) must retry the spawn.
    /// The old code skipped the kick because the map was non-empty,
    /// stranding the janitor forever.
    #[test]
    fn add_always_kicks_janitor_after_initial_runtime_miss() {
        let d = Arc::new(Dispatcher::new());
        // Outside any tokio runtime — kick_janitor's `try_current` guard
        // returns Err, the function returns without setting started.
        let h1 = d.add(Some(1), 2, "test.no_runtime");
        assert_eq!(d.len(), 1);
        assert!(
            d.lock().cleanup.is_none(),
            "kick without a runtime must leave started=false so the next \
             add retries"
        );

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("build current-thread runtime");
        let d_in = Arc::clone(&d);
        rt.block_on(async move {
            let _h2 = d_in.add(Some(3), 4, "test.with_runtime");
            assert_eq!(d_in.len(), 2);
            assert!(
                d_in.lock().cleanup.is_some(),
                "second add from inside the runtime must retry the spawn \
"
            );
        });

        d.remove(h1);
    }

    /// Snapshot ordering doesn't matter, but the restore pid set
    /// must contain every match. Multiple concurrent suppressions
    /// targeting the same pid should both fire.
    #[test]
    fn multiple_entries_match_independently() {
        let d = Arc::new(Dispatcher::new());
        let _a = d.add(Some(42), 1, "test.m1");
        let _b = d.add(Some(42), 2, "test.m2");
        let matches = d.snapshot_matches(42, ANY);
        assert_eq!(matches.len(), 2);
        // Set equality — order is HashMap-dependent.
        assert!(matches.contains(&1));
        assert!(matches.contains(&2));
    }

    #[test]
    fn each_restore_rechecks_the_watch_after_previous_callbacks() {
        let d = Arc::new(Dispatcher::new());
        d.add(Some(42), 7, "one");
        d.add(Some(42), 8, "two");
        let restored = std::cell::Cell::new(false);
        dispatch_matches(
            &d,
            42,
            |_| !restored.get(),
            |_| {
                assert!(!restored.replace(true));
                // Native callbacks can re-enter the dispatcher.
                assert!(d.0.try_lock().is_ok());
                true
            },
        );
        assert!(restored.get());
    }

    #[test]
    fn observed_suppression_tracks_match_and_restore_outcome() {
        let d = Arc::new(Dispatcher::new());
        let came_forward = Arc::new(AtomicBool::new(false));
        let restored = Arc::new(AtomicBool::new(false));
        let _h = d.add_entry(
            Some(42),
            None,
            7,
            "test.obs",
            UndoWatch::arm(),
            Some(SuppressionFlags {
                came_forward: Arc::clone(&came_forward),
                restored: Arc::clone(&restored),
            }),
        );
        // Unrelated pid leaves both flags false.
        dispatch_matches(&d, 99, ANY, |_| true);
        assert!(!came_forward.load(Ordering::SeqCst));
        assert!(!restored.load(Ordering::SeqCst));

        // Target matched but watch disallowed undo: came_forward is recorded,
        // restored stays false, and restore callback does not run.
        let restore_calls = std::sync::atomic::AtomicUsize::new(0);
        dispatch_matches(
            &d,
            42,
            |_| false,
            |_| {
                restore_calls.fetch_add(1, Ordering::SeqCst);
                true
            },
        );
        assert!(came_forward.load(Ordering::SeqCst));
        assert!(!restored.load(Ordering::SeqCst));
        assert_eq!(restore_calls.load(Ordering::SeqCst), 0);

        // Target matched and restore failed: restored stays false.
        dispatch_matches(&d, 42, ANY, |pid| {
            assert_eq!(pid, 7);
            false
        });
        assert!(!restored.load(Ordering::SeqCst));

        // Target matched and restore succeeded: restored flips true.
        dispatch_matches(&d, 42, ANY, |pid| {
            assert_eq!(pid, 7);
            true
        });
        assert!(restored.load(Ordering::SeqCst));
    }

    #[test]
    fn overlapping_launches_share_one_foreground_lock() {
        use std::sync::atomic::AtomicI32;
        static LOCKED: AtomicI32 = AtomicI32::new(0);
        let machine: &'static BackgroundMachine = Box::leak(Box::default());
        let lock = |take: bool| {
            LOCKED.fetch_add(if take { 1 } else { -1 }, Ordering::SeqCst);
            true
        };
        assert!(machine.hold_foreground(|_| false).is_none(), "refused");
        let first = machine.hold_foreground(lock).unwrap();
        let second = machine.hold_foreground(lock).unwrap();
        drop(first);
        assert_eq!(LOCKED.load(Ordering::SeqCst), 1);
        drop(second);
        assert_eq!(LOCKED.load(Ordering::SeqCst), 0);
    }
}
