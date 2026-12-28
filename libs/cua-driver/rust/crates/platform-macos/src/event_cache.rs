// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! A native read that stays right until the OS announces a change.

use std::{
    sync::{Mutex, MutexGuard},
    time::{Duration, Instant},
};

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
}
