// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A native read that stays right until the OS announces a change.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// Result of a deadline-bounded lookup. [`Bounded::TimedOut`] is about the
/// deadline the caller passed. A lookup that also has a limit of its own
/// reports that one with [`Bounded::or_gave_up`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Bounded<T> {
    Ready(T),
    TimedOut,
}

/// The lookup stopped at a limit of its own, though its caller set no deadline.
/// It read nothing, so there is no answer to act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct GaveUp;

impl<T> Bounded<T> {
    /// Tell the two timeouts apart for a lookup that also has a limit of its
    /// own: without a caller `deadline`, a timeout is [`GaveUp`].
    pub(crate) fn or_gave_up(self, deadline: Option<Instant>) -> Bounded<Result<T, GaveUp>> {
        match self {
            Bounded::Ready(value) => Bounded::Ready(Ok(value)),
            Bounded::TimedOut if deadline.is_none() => Bounded::Ready(Err(GaveUp)),
            Bounded::TimedOut => Bounded::TimedOut,
        }
    }
}

struct FlightEntry<F, T> {
    fence: F,
    /// `None` while the leader is running, `Some(Some(val))` on completion, and
    /// `Some(None)` if the leader panicked so waiters retry and elect a new leader.
    result: Mutex<Option<Option<T>>>,
    done: Condvar,
}

/// Generation-fenced, keyed single-flight coordinator for blocking lookups.
///
/// Concurrent callers sharing the same `(key, fence)` wait on one leader
/// instead of issuing duplicate IPCs. Callers observing a newer `fence` after
/// an invalidation bypass the stale flight and elect a fresh leader. When a
/// `deadline` is supplied, waiters wake and return [`Bounded::TimedOut`]
/// instead of remaining parked on a stalled leader.
pub(crate) struct KeyedSingleFlight<K, F, T> {
    flights: Mutex<HashMap<K, Arc<FlightEntry<F, T>>>>,
}

impl<K, F, T> KeyedSingleFlight<K, F, T>
where
    K: Eq + Hash + Clone,
    F: Copy + Eq,
    T: Clone,
{
    pub(crate) fn new() -> Self {
        Self {
            flights: Mutex::new(HashMap::new()),
        }
    }

    #[cfg(test)]
    pub(crate) fn flight_holders(&self, key: &K) -> usize {
        self.flights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(key)
            .map_or(0, Arc::strong_count)
    }

    pub(crate) fn run_until(
        &self,
        key: K,
        deadline: Option<Instant>,
        mut current_fence: impl FnMut() -> F,
        fetch: impl FnOnce() -> T,
    ) -> Bounded<T> {
        struct LeaderCleanup<'a, K: Eq + Hash, F, T> {
            flights: &'a Mutex<HashMap<K, Arc<FlightEntry<F, T>>>>,
            key: K,
            entry: Arc<FlightEntry<F, T>>,
            completed: bool,
        }
        impl<K: Eq + Hash, F, T> Drop for LeaderCleanup<'_, K, F, T> {
            fn drop(&mut self) {
                if self.completed {
                    return;
                }
                {
                    let mut guard = self.flights.lock().unwrap_or_else(|e| e.into_inner());
                    if guard
                        .get(&self.key)
                        .is_some_and(|cur| Arc::ptr_eq(cur, &self.entry))
                    {
                        guard.remove(&self.key);
                    }
                }
                let mut res = self.entry.result.lock().unwrap_or_else(|e| e.into_inner());
                if res.is_none() {
                    *res = Some(None);
                }
                self.entry.done.notify_all();
            }
        }

        let mut fetch = Some(fetch);
        loop {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Bounded::TimedOut;
            }
            let fence = current_fence();
            let (entry, is_leader) = {
                let mut guard = self.flights.lock().unwrap_or_else(|e| e.into_inner());
                if let Some(existing) = guard.get(&key).filter(|e| e.fence == fence) {
                    (Arc::clone(existing), false)
                } else {
                    if deadline.is_some_and(|d| Instant::now() >= d) {
                        return Bounded::TimedOut;
                    }
                    let created = Arc::new(FlightEntry {
                        fence,
                        result: Mutex::new(None),
                        done: Condvar::new(),
                    });
                    guard.insert(key.clone(), Arc::clone(&created));
                    (created, true)
                }
            };
            if is_leader {
                let mut cleanup = LeaderCleanup {
                    flights: &self.flights,
                    key: key.clone(),
                    entry: Arc::clone(&entry),
                    completed: false,
                };
                let value = fetch.take().expect("leader invokes fetch once")();
                {
                    let mut res = entry.result.lock().unwrap_or_else(|e| e.into_inner());
                    *res = Some(Some(value.clone()));
                }
                {
                    let mut guard = self.flights.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.get(&key).is_some_and(|cur| Arc::ptr_eq(cur, &entry)) {
                        guard.remove(&key);
                    }
                }
                cleanup.completed = true;
                entry.done.notify_all();
                return Bounded::Ready(value);
            }
            let mut res = entry.result.lock().unwrap_or_else(|e| e.into_inner());
            while res.is_none() {
                match deadline {
                    Some(d) => {
                        let Some(remaining) = d.checked_duration_since(Instant::now()) else {
                            return Bounded::TimedOut;
                        };
                        if remaining.is_zero() {
                            return Bounded::TimedOut;
                        }
                        let (guard, timeout) = entry
                            .done
                            .wait_timeout(res, remaining)
                            .unwrap_or_else(|e| e.into_inner());
                        res = guard;
                        if res.is_none() && timeout.timed_out() {
                            return Bounded::TimedOut;
                        }
                    }
                    None => {
                        res = entry.done.wait(res).unwrap_or_else(|e| e.into_inner());
                    }
                }
            }
            if let Some(Some(value)) = res.as_ref() {
                return Bounded::Ready(value.clone());
            }
        }
    }
}

/// Scale an observer-backed safety TTL by a deterministic per-process factor in
/// `[0.85, 1.15]` (`±15%`) so co-located processes do not expire caches in
/// lockstep.
pub(crate) fn jittered_observer_ttl(base: Duration) -> Duration {
    jittered_observer_ttl_for_pid(base, std::process::id())
}

pub(crate) fn jittered_observer_ttl_for_pid(base: Duration, pid: u32) -> Duration {
    // SplitMix64 finalizer spreads consecutive PIDs uniformly across 85..=115%.
    let mut z = u64::from(pid).wrapping_add(0x9e37_79b9_7f4a_7c15);
    z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    z ^= z >> 31;
    let pct = 85u128 + u128::from(z % 31);
    let nanos = base.as_nanos().saturating_mul(pct) / 100;
    let secs = nanos / 1_000_000_000;
    if secs > u128::from(u64::MAX) {
        Duration::MAX
    } else {
        Duration::new(secs as u64, (nanos % 1_000_000_000) as u32)
    }
}

/// Keeps nothing before [`Self::observe`]. A probe that returns `None` has no value to keep, and
/// drops the last one.
pub(crate) struct EventCache<T>(Mutex<Held<T>>);

struct Held<T> {
    /// Moves on with each invalidation, so that a read begun before one can't
    /// put its old value back.
    generation: u64,
    value: Option<(T, Instant)>,
    observed: bool,
}

impl<T: Clone> EventCache<T> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(Held {
            generation: 0,
            value: None,
            observed: false,
        }))
    }

    fn held(&self) -> MutexGuard<'_, Held<T>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn generation(&self) -> u64 {
        self.held().generation
    }

    pub(crate) fn invalidate(&self) {
        let mut held = self.held();
        held.generation = held.generation.wrapping_add(1);
        held.value = None;
    }

    /// Every notification that invalidates is registered: values may be kept.
    pub(crate) fn observe(&self) {
        if !std::mem::replace(&mut self.held().observed, true) {
            self.invalidate();
        }
    }

    /// The kept value without probing, unless it is `ttl` old or absent.
    pub(crate) fn peek(&self, ttl: Duration) -> Option<T> {
        self.held()
            .value
            .clone()
            .filter(|(_, read)| read.elapsed() < ttl)
            .map(|(value, _)| value)
    }

    /// The kept value when changes are observed and it is younger than `ttl`,
    /// without issuing a new read.
    ///
    /// Samples `Instant::now` while holding the cache mutex so a preempted
    /// reader racing a writer cannot compare against an earlier timestamp, and
    /// fails closed (`None`) if the clock moved backwards past the entry.
    pub(crate) fn cached(&self, ttl: Duration) -> Option<T> {
        self.cached_with(ttl, Instant::now)
    }

    pub(crate) fn cached_with(&self, ttl: Duration, now: impl FnOnce() -> Instant) -> Option<T> {
        let held = self.held();
        if !held.observed {
            return None;
        }
        let (value, read) = held.value.as_ref()?;
        let age = now().checked_duration_since(*read)?;
        (age < ttl).then(|| value.clone())
    }

    /// The kept value, unless it is `ttl` old, else a new read.
    pub(crate) fn get(&self, ttl: Duration, probe: impl FnOnce() -> Option<T>) -> Option<T> {
        self.cached(ttl).or_else(|| self.refresh(probe))
    }

    /// A new read, which later calls of [`Self::get`] may use.
    pub(crate) fn refresh(&self, probe: impl FnOnce() -> Option<T>) -> Option<T> {
        self.refresh_if(|| true, probe)
    }

    /// [`Self::refresh`] that keeps its value only when `keep` still says so.
    pub(crate) fn refresh_if(
        &self,
        keep: impl FnOnce() -> bool,
        probe: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        self.refresh_if_with(Instant::now, keep, probe)
    }

    /// [`Self::refresh_if`] stamped with `now` when the read begins.
    pub(crate) fn refresh_if_with(
        &self,
        now: impl FnOnce() -> Instant,
        keep: impl FnOnce() -> bool,
        probe: impl FnOnce() -> Option<T>,
    ) -> Option<T> {
        let (generation, observed, started) = {
            let held = self.held();
            (held.generation, held.observed, now())
        };
        let value = probe();
        if !observed {
            return value;
        }
        let Some(read) = &value else {
            self.invalidate();
            return None;
        };
        if keep() {
            let mut held = self.held();
            if held.generation == generation {
                held.value = Some((read.clone(), started));
            }
        }
        value
    }

    #[cfg(test)]
    pub(crate) fn kept(&self) -> Option<(T, Instant)> {
        self.held().value.clone()
    }

    #[cfg(test)]
    pub(crate) fn seed_for_test(&self, observed: bool, value: Option<(T, Instant)>) {
        let mut held = self.held();
        held.observed = observed;
        held.value = value;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: Duration = Duration::from_secs(3600);

    fn kept(cache: &EventCache<u8>) -> Option<u8> {
        cache.held().value.map(|(value, _)| value)
    }

    #[test]
    fn a_value_is_kept_only_while_its_changes_are_observed() {
        let cache = EventCache::new();
        assert_eq!(cache.get(HOUR, || Some(1)), Some(1));
        assert_eq!(kept(&cache), None);
        assert_eq!(cache.peek(HOUR), None);
        cache.observe();
        assert_eq!(cache.get(HOUR, || Some(2)), Some(2));
        assert_eq!(cache.peek(HOUR), Some(2));
        assert_eq!(cache.peek(Duration::ZERO), None);
        assert_eq!(cache.get(HOUR, || panic!("kept")), Some(2));
        cache.observe();
        assert_eq!(kept(&cache), Some(2), "observed already");
        assert_eq!(cache.get(Duration::ZERO, || Some(3)), Some(3), "expired");
        assert_eq!(cache.refresh(|| Some(4)), Some(4));
        assert_eq!(cache.get(HOUR, || panic!("refreshed")), Some(4));
        cache.invalidate();
        assert_eq!(cache.get(HOUR, || Some(5)), Some(5));
    }

    #[test]
    fn an_old_read_never_overwrites_an_invalidation() {
        let cache = EventCache::new();
        cache.observe();
        let raced = cache.get(HOUR, || {
            cache.invalidate();
            Some(1)
        });
        assert_eq!((raced, kept(&cache)), (Some(1), None));
        // A read without a value (a locked screen) fences the reads that
        // began before it too.
        let raced = cache.refresh(|| {
            assert_eq!(cache.refresh(|| None), None);
            Some(1)
        });
        assert_eq!((raced, kept(&cache)), (Some(1), None));
        cache.refresh(|| Some(2));
        assert_eq!(cache.refresh_if(|| false, || Some(3)), Some(3));
        assert_eq!(kept(&cache), Some(2), "an expired read keeps nothing");
        assert_eq!(cache.refresh_if(|| false, || None), None);
        assert_eq!(kept(&cache), None);
    }

    #[test]
    fn cached_with_enforces_observation_ttl_clock_regression_and_lock_sampling() {
        let cache = EventCache::new();
        let t0 = Instant::now();
        let ttl = Duration::from_secs(60);

        assert_eq!(cache.cached_with(ttl, || t0), None);
        cache.observe();
        assert_eq!(cache.cached_with(ttl, || t0), None);

        cache.seed_for_test(false, Some((7u8, t0)));
        assert_eq!(
            cache.cached_with(ttl, || t0 + Duration::from_secs(10)),
            None
        );

        cache.seed_for_test(true, Some((7u8, t0)));
        assert_eq!(cache.cached_with(ttl, || t0), Some(7));
        assert_eq!(
            cache.cached_with(ttl, || t0 + Duration::from_secs(59)),
            Some(7)
        );
        assert_eq!(cache.cached_with(ttl, || t0 + ttl), None);
        assert_eq!(
            cache.cached_with(ttl, || t0 + ttl + Duration::from_secs(1)),
            None
        );

        let future = t0 + Duration::from_secs(600);
        cache.seed_for_test(true, Some((7u8, future)));
        assert_eq!(cache.cached_with(ttl, || t0), None);
        assert_eq!(cache.get(HOUR, || Some(8u8)), Some(8));

        cache.seed_for_test(true, Some((9u8, t0)));
        assert_eq!(
            cache.cached_with(ttl, || {
                assert!(matches!(
                    cache.0.try_lock(),
                    Err(std::sync::TryLockError::WouldBlock)
                ));
                t0
            }),
            Some(9)
        );
    }

    #[test]
    fn slow_probe_uses_pre_probe_timestamp() {
        use std::cell::Cell;

        let cache = EventCache::new();
        cache.observe();
        let slow_start = Instant::now();
        let clock = Cell::new(slow_start);
        let ttl = Duration::from_secs(60);

        assert_eq!(
            cache.refresh_if_with(
                || clock.get(),
                || true,
                || {
                    clock.set(slow_start + Duration::from_secs(10));
                    Some(1u8)
                },
            ),
            Some(1)
        );
        assert_eq!(cache.kept(), Some((1, slow_start)));
        assert_eq!(
            cache.cached_with(ttl, || slow_start + Duration::from_secs(59)),
            Some(1)
        );
        assert_eq!(cache.cached_with(ttl, || slow_start + ttl), None);
    }

    #[test]
    fn jittered_observer_ttl_is_bounded_deterministic_and_spread() {
        use std::collections::HashSet;

        let base = Duration::from_secs(300);
        let lo = Duration::from_secs(255);
        let hi = Duration::from_secs(345);
        let mut distinct = HashSet::new();
        for pid in 1000..1064 {
            let ttl = jittered_observer_ttl_for_pid(base, pid);
            assert!(ttl >= lo && ttl <= hi, "pid {pid} out of range: {ttl:?}");
            assert_eq!(ttl, jittered_observer_ttl_for_pid(base, pid));
            distinct.insert(ttl);
        }
        assert!(
            distinct.len() >= 10,
            "expected spread across consecutive PIDs, got {}",
            distinct.len()
        );
    }

    #[test]
    fn keyed_single_flight_recovers_from_leader_panic_and_honors_expired_deadline() {
        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            mpsc,
        };

        let flights = Arc::new(KeyedSingleFlight::<u32, u64, u32>::new());
        assert_eq!(
            flights.run_until(
                1,
                Some(Instant::now() - Duration::from_millis(1)),
                || 1,
                || panic!("expired caller must not invoke fetch"),
            ),
            Bounded::TimedOut
        );

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let f1 = Arc::clone(&flights);
        let panicking = std::thread::spawn(move || {
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                f1.run_until(
                    9,
                    None,
                    || 1,
                    || {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                        panic!("leader boom");
                    },
                )
            }));
        });
        entered_rx.recv().unwrap();

        let attempts = Arc::new(AtomicUsize::new(0));
        let f2 = Arc::clone(&flights);
        let a2 = Arc::clone(&attempts);
        let follower = std::thread::spawn(move || {
            f2.run_until(
                9,
                None,
                || 1,
                || {
                    a2.fetch_add(1, Ordering::SeqCst);
                    42
                },
            )
        });
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while flights.flight_holders(&9) < 4 {
            assert!(Instant::now() < wait_deadline);
            std::thread::yield_now();
        }
        let _ = release_tx.send(());
        panicking.join().unwrap();
        assert_eq!(follower.join().unwrap(), Bounded::Ready(42));
        assert_eq!(attempts.load(Ordering::SeqCst), 1);
    }
}
