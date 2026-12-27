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

    /// The kept value when changes are observed and it is younger than `ttl`,
    /// without probing.
    pub(crate) fn cached_with(&self, now: impl FnOnce() -> Instant, ttl: Duration) -> Option<T> {
        let held = self.held();
        if !held.observed {
            return None;
        }
        let (value, read) = held.value.as_ref()?;
        (now().saturating_duration_since(*read) < ttl).then(|| value.clone())
    }

    /// The kept value, unless it is `ttl` old, else a new read.
    pub(crate) fn get(&self, ttl: Duration, probe: impl FnOnce() -> Option<T>) -> Option<T> {
        match self.cached_with(Instant::now, ttl) {
            Some(value) => Some(value),
            None => self.refresh(probe),
        }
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
        cache.observe();
        assert_eq!(cache.get(HOUR, || Some(2)), Some(2));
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
}
