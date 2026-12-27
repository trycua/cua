// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Generation-fenced process-local cache and single-flight coalescing for
//! WindowServer [`WindowDescription`] lookups.

use super::{kCGNullWindowID, WindowDescription, WindowOwner};
use crate::event_cache::Bounded;
use std::{
    collections::{HashMap, HashSet},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Condvar, Mutex, MutexGuard, OnceLock,
    },
    time::{Duration, Instant},
};

/// Safety TTL for the short-lived process-local `WindowDescription` cache used
/// by `verify` preflight and `events::watch` seeding before all display,
/// workspace, Space, and screen-lock lifecycle observers are installed.
pub(crate) const WINDOW_DESCRIPTION_CACHE_TTL: Duration = Duration::from_secs(2);

/// Safety TTL once all display, workspace, Space, and screen-lock lifecycle
/// observers are installed. Entries are also invalidated immediately on
/// display reconfiguration, Space/session/lock changes, hide/terminate,
/// mutating tool actions, AX lifecycle/geometry events, and any owner/bounds
/// mismatch.
pub(crate) const WINDOW_DESCRIPTION_CACHE_OBSERVED_TTL: Duration = Duration::from_secs(15);

/// Maximum number of cached `WindowDescription` entries retained (LRU eviction).
pub(crate) const WINDOW_DESCRIPTION_CACHE_CAPACITY: usize = 64;

/// Upper bound on retained per-window invalidation sequence entries. Evicting
/// the oldest entry advances `min_evicted_window_event_seq` so older in-flight
/// batches still fail closed instead of growing memory without bound.
const WINDOW_GENERATION_CACHE_CAPACITY: usize = WINDOW_DESCRIPTION_CACHE_CAPACITY * 16;

#[cfg(test)]
pub(crate) static WINDOW_CACHE_TEST_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
thread_local! {
    static THREAD_FULL_WINDOW_LIST_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static THREAD_DESCRIBE_WINDOW_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    static THREAD_PRESENCE_LOOKUPS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(super) fn note_full_window_list_call() {
    THREAD_FULL_WINDOW_LIST_CALLS.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
pub(super) fn note_describe_window_call() {
    THREAD_DESCRIBE_WINDOW_CALLS.with(|c| c.set(c.get() + 1));
}

#[cfg(test)]
pub(super) fn note_presence_lookup() {
    THREAD_PRESENCE_LOOKUPS.with(|c| c.set(c.get() + 1));
}

/// WindowServer lookups [`super::windows_present_in_window_server`] issued on
/// this thread.
#[cfg(test)]
pub(crate) fn thread_presence_lookups_for_test() -> usize {
    THREAD_PRESENCE_LOOKUPS.with(|c| c.get())
}

#[cfg(test)]
pub(crate) fn reset_thread_ipc_counters_for_test() {
    THREAD_FULL_WINDOW_LIST_CALLS.with(|c| c.set(0));
    THREAD_DESCRIBE_WINDOW_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn thread_ipc_counters_for_test() -> (usize, usize) {
    (
        THREAD_FULL_WINDOW_LIST_CALLS.with(|c| c.get()),
        THREAD_DESCRIBE_WINDOW_CALLS.with(|c| c.get()),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct WindowCacheFence {
    all_generation: u64,
    window_event_seq: u64,
    snapshot_seq: u64,
    /// `(pid, observer_generation)` of the active, attached, subscribed
    /// geometry `AXObserver` when this fence was captured, if any.
    geometry_observer: Option<(u32, u64)>,
}

impl WindowCacheFence {
    pub(super) fn generations(self) -> (u64, u64) {
        (self.all_generation, self.window_event_seq)
    }
}

#[derive(Clone)]
struct CachedWindowDescription {
    description: WindowDescription,
    inserted_at: Instant,
    seq: u64,
    snapshot_seq: u64,
    geometry_observer: Option<(u32, u64)>,
}

struct WindowDescriptionCache {
    ttl: Duration,
    observed_ttl: Duration,
    observers_installed: bool,
    capacity: usize,
    all_generation: u64,
    window_event_seq: u64,
    min_evicted_window_event_seq: u64,
    window_generations: HashMap<u32, u64>,
    next_seq: u64,
    next_snapshot_seq: u64,
    entries: HashMap<u32, CachedWindowDescription>,
}

impl WindowDescriptionCache {
    fn new(ttl: Duration, capacity: usize) -> Self {
        Self::with_observed_ttl(ttl, WINDOW_DESCRIPTION_CACHE_OBSERVED_TTL, capacity)
    }

    fn with_observed_ttl(ttl: Duration, observed_ttl: Duration, capacity: usize) -> Self {
        Self {
            ttl,
            observed_ttl,
            observers_installed: false,
            capacity,
            all_generation: 0,
            window_event_seq: 0,
            min_evicted_window_event_seq: 0,
            window_generations: HashMap::new(),
            next_seq: 0,
            next_snapshot_seq: 0,
            entries: HashMap::new(),
        }
    }

    fn effective_ttl(&self) -> Duration {
        if self.observers_installed {
            self.observed_ttl
        } else {
            self.ttl
        }
    }

    fn mark_observers_installed(&mut self) {
        if !self.observers_installed {
            self.observers_installed = true;
            // Drop pre-observer entries and advance `all_generation` so a read
            // that began before lifecycle observers were registered is neither
            // retained nor promoted to the longer TTL.
            self.invalidate_all();
        }
    }

    fn alloc_seq(&mut self) -> u64 {
        let seq = self.next_seq;
        self.next_seq = self.next_seq.wrapping_add(1);
        seq
    }

    fn alloc_snapshot_seq(&mut self) -> u64 {
        let Some(next) = self.next_snapshot_seq.checked_add(1) else {
            self.all_generation = self.all_generation.wrapping_add(1);
            self.window_event_seq = 0;
            self.min_evicted_window_event_seq = 0;
            self.window_generations.clear();
            self.entries.clear();
            self.next_snapshot_seq = 1;
            return 1;
        };
        self.next_snapshot_seq = next;
        next
    }

    #[cfg(test)]
    fn fence(&mut self) -> WindowCacheFence {
        self.fence_with_observer(None)
    }

    fn fence_with_observer(&mut self, geometry_observer: Option<(u32, u64)>) -> WindowCacheFence {
        let snapshot_seq = self.alloc_snapshot_seq();
        WindowCacheFence {
            all_generation: self.all_generation,
            window_event_seq: self.window_event_seq,
            snapshot_seq,
            geometry_observer,
        }
    }

    fn window_token(&self, window_id: u32) -> (u64, u64) {
        let window_seq = self
            .window_generations
            .get(&window_id)
            .copied()
            .unwrap_or(self.min_evicted_window_event_seq);
        (self.all_generation, window_seq)
    }

    fn is_batch_fence_valid(&self, expected: WindowCacheFence) -> bool {
        self.all_generation == expected.all_generation
            && expected.window_event_seq >= self.min_evicted_window_event_seq
    }

    fn was_window_invalidated_since(&self, window_id: u32, expected: WindowCacheFence) -> bool {
        self.window_generations
            .get(&window_id)
            .is_some_and(|&seq| seq > expected.window_event_seq)
    }

    fn invalidate_all(&mut self) {
        self.all_generation = self.all_generation.wrapping_add(1);
        self.entries.clear();
        self.window_generations.clear();
        self.min_evicted_window_event_seq = self.window_event_seq;
    }

    fn bump_window_generation(&mut self, window_id: u32) -> bool {
        let Some(next) = self.window_event_seq.checked_add(1) else {
            self.all_generation = self.all_generation.wrapping_add(1);
            self.window_event_seq = 0;
            self.min_evicted_window_event_seq = 0;
            self.window_generations.clear();
            self.entries.clear();
            return false;
        };
        self.window_event_seq = next;
        if !self.window_generations.contains_key(&window_id)
            && self.window_generations.len() >= WINDOW_GENERATION_CACHE_CAPACITY
        {
            if let Some((&oldest_id, &oldest_seq)) =
                self.window_generations.iter().min_by_key(|(_, &seq)| seq)
            {
                self.window_generations.remove(&oldest_id);
                self.min_evicted_window_event_seq =
                    self.min_evicted_window_event_seq.max(oldest_seq);
            }
        }
        self.window_generations.insert(window_id, next);
        true
    }

    fn invalidate_window(&mut self, window_id: u32) {
        if self.bump_window_generation(window_id) {
            self.entries.remove(&window_id);
        }
    }

    fn is_fresh(&self, inserted_at: Instant, now: Instant) -> bool {
        now.checked_duration_since(inserted_at)
            .unwrap_or(Duration::ZERO)
            < self.effective_ttl()
    }

    fn evict_one(&mut self, now: Instant) {
        let ttl = self.effective_ttl();
        let victim = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                now.checked_duration_since(entry.inserted_at)
                    .unwrap_or(Duration::ZERO)
                    >= ttl
            })
            .min_by_key(|(_, entry)| entry.seq)
            .or_else(|| self.entries.iter().min_by_key(|(_, entry)| entry.seq))
            .map(|(&id, _)| id);
        if let Some(id) = victim {
            self.entries.remove(&id);
        }
    }

    fn insert_at(
        &mut self,
        description: WindowDescription,
        expected_fence: WindowCacheFence,
        now: Instant,
    ) {
        if self.capacity == 0 || !self.is_batch_fence_valid(expected_fence) {
            return;
        }
        if self.was_window_invalidated_since(description.window_id, expected_fence) {
            return;
        }
        if !is_cacheable_description(&description) {
            if self
                .entries
                .get(&description.window_id)
                .is_none_or(|existing| existing.snapshot_seq <= expected_fence.snapshot_seq)
                && self.entries.remove(&description.window_id).is_some()
            {
                let _ = self.bump_window_generation(description.window_id);
            }
            return;
        }
        self.insert_unchecked(
            description,
            expected_fence.snapshot_seq,
            expected_fence.geometry_observer,
            now,
        );
    }

    fn insert_batch_at(
        &mut self,
        descriptions: Vec<WindowDescription>,
        expected_fence: WindowCacheFence,
        now: Instant,
        full_snapshot_ids: Option<&HashSet<u32>>,
    ) {
        if self.capacity == 0 || !self.is_batch_fence_valid(expected_fence) {
            return;
        }
        if let Some(seen) = full_snapshot_ids {
            let mut removed = Vec::new();
            let window_generations = &self.window_generations;
            self.entries.retain(|id, existing| {
                let keep = seen.contains(id)
                    || existing.snapshot_seq > expected_fence.snapshot_seq
                    || window_generations
                        .get(id)
                        .is_some_and(|&seq| seq > expected_fence.window_event_seq);
                if !keep {
                    removed.push(*id);
                }
                keep
            });
            for id in removed {
                if !self.bump_window_generation(id) {
                    return;
                }
            }
        }
        // Prioritize front-to-back on-screen windows, then fill remaining slots
        // with off-screen windows. Insert in reverse so the frontmost entries
        // receive the highest LRU sequence numbers.
        let mut selected = Vec::with_capacity(self.capacity.min(descriptions.len()));
        let mut off_screen = Vec::new();
        for desc in descriptions {
            if !is_cacheable_description(&desc)
                || self.was_window_invalidated_since(desc.window_id, expected_fence)
            {
                continue;
            }
            if desc.is_on_screen {
                if selected.len() < self.capacity {
                    selected.push(desc);
                }
            } else if selected.len() + off_screen.len() < self.capacity {
                off_screen.push(desc);
            }
            if selected.len() == self.capacity {
                break;
            }
        }
        for desc in off_screen {
            if selected.len() == self.capacity {
                break;
            }
            selected.push(desc);
        }
        for desc in selected.into_iter().rev() {
            if !self.insert_unchecked(
                desc,
                expected_fence.snapshot_seq,
                expected_fence.geometry_observer,
                now,
            ) {
                break;
            }
        }
    }

    fn insert_unchecked(
        &mut self,
        description: WindowDescription,
        snapshot_seq: u64,
        geometry_observer: Option<(u32, u64)>,
        now: Instant,
    ) -> bool {
        let key = description.window_id;
        let entry_observer = geometry_observer
            .filter(|&(obs_pid, _)| i32::try_from(obs_pid).ok() == Some(description.pid));
        if let Some(existing) = self.entries.get(&key) {
            if existing.snapshot_seq > snapshot_seq {
                return true;
            }
            let changed = existing.description.pid != description.pid
                || existing.description.bounds != description.bounds
                || existing.description.layer != description.layer
                || existing.description.is_on_screen != description.is_on_screen
                || existing.description.alpha.to_bits() != description.alpha.to_bits();
            if changed && !self.bump_window_generation(key) {
                return false;
            }
            let seq = self.alloc_seq();
            if let Some(existing) = self.entries.get_mut(&key) {
                existing.description = description;
                existing.inserted_at = now;
                existing.seq = seq;
                existing.snapshot_seq = snapshot_seq;
                existing.geometry_observer = entry_observer;
            }
            return true;
        }
        while self.entries.len() >= self.capacity {
            self.evict_one(now);
        }
        let seq = self.alloc_seq();
        self.entries.insert(
            key,
            CachedWindowDescription {
                description,
                inserted_at: now,
                seq,
                snapshot_seq,
                geometry_observer: entry_observer,
            },
        );
        true
    }

    fn lookup_entry_at(
        &mut self,
        window_id: u32,
        now: Instant,
    ) -> Option<(WindowDescription, bool)> {
        if window_id == kCGNullWindowID {
            return None;
        }
        let fresh = self.is_fresh(self.entries.get(&window_id)?.inserted_at, now);
        if fresh {
            let seq = self.alloc_seq();
            let entry = self.entries.get_mut(&window_id)?;
            entry.seq = seq;
            return Some((entry.description.clone(), true));
        }
        let desc = self.entries.get(&window_id)?.description.clone();
        Some((desc, false))
    }

    fn get_at(&mut self, window_id: u32, now: Instant) -> Option<WindowDescription> {
        self.lookup_entry_at(window_id, now)
            .filter(|(_, fresh)| *fresh)
            .map(|(desc, _)| desc)
    }

    fn observer_backed_get_with_token_at(
        &mut self,
        window_id: u32,
        expected_pid: u32,
        expected_observer_generation: u64,
        now: Instant,
    ) -> Option<(WindowDescription, (u64, u64))> {
        if !self.observers_installed {
            return None;
        }
        let entry_observer = self.entries.get(&window_id)?.geometry_observer;
        if entry_observer != Some((expected_pid, expected_observer_generation)) {
            return None;
        }
        let token = self.window_token(window_id);
        self.get_at(window_id, now).map(|desc| (desc, token))
    }

    fn descriptions_for_pid_at(&self, pid: i32, now: Instant) -> Vec<WindowDescription> {
        let ttl = self.effective_ttl();
        self.entries
            .values()
            .filter(|entry| {
                entry.description.pid == pid
                    && now
                        .checked_duration_since(entry.inserted_at)
                        .unwrap_or(Duration::ZERO)
                        < ttl
            })
            .map(|entry| entry.description.clone())
            .collect()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

pub(super) fn has_valid_bounds(description: &WindowDescription) -> bool {
    description.bounds.x.is_finite()
        && description.bounds.y.is_finite()
        && description.bounds.width.is_finite()
        && description.bounds.height.is_finite()
        && description.bounds.width > 0.0
        && description.bounds.height > 0.0
}

pub(super) fn is_cacheable_description(description: &WindowDescription) -> bool {
    description.window_id != kCGNullWindowID
        && description.layer >= 0
        && has_valid_bounds(description)
}

fn window_description_cache() -> &'static Mutex<WindowDescriptionCache> {
    static CACHE: OnceLock<Mutex<WindowDescriptionCache>> = OnceLock::new();
    CACHE.get_or_init(|| {
        Mutex::new(WindowDescriptionCache::new(
            WINDOW_DESCRIPTION_CACHE_TTL,
            WINDOW_DESCRIPTION_CACHE_CAPACITY,
        ))
    })
}

fn lock_window_description_cache() -> MutexGuard<'static, WindowDescriptionCache> {
    window_description_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(super) fn ensure_window_description_observers() -> bool {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.load(Ordering::Acquire) {
        return true;
    }
    let display_ok = crate::os::screen::watch_displays();
    let workspace_ok = crate::apps::ensure_frontmost_pid_observer();
    let space_ok = crate::input::skylight::ensure_active_space_observer();
    let lock_ok = crate::session::install_screen_lock_observer();
    if display_ok && workspace_ok && space_ok && lock_ok {
        lock_window_description_cache().mark_observers_installed();
        super::clear_on_screen_cache();
        super::covering::clear_connection_pid_cache();
        INSTALLED.store(true, Ordering::Release);
        return true;
    }
    false
}

pub(super) fn window_cache_generations() -> (u64, u64) {
    let cache = lock_window_description_cache();
    (cache.all_generation, cache.window_event_seq)
}

pub(super) fn window_cache_all_generation() -> u64 {
    lock_window_description_cache().all_generation
}

pub(super) fn window_description_cache_fence() -> WindowCacheFence {
    // Capture the active geometry observer before taking the cache fence (and
    // before issuing WindowServer IPC) so entries are never stamped with an
    // observer that attached mid-read, while keeping both mutexes leaf locks.
    let geometry_observer = crate::events::current_geometry_observer();
    lock_window_description_cache().fence_with_observer(geometry_observer)
}

/// Monotonic invalidation token for `window_id` covering both global and
/// per-window invalidations.
pub(crate) fn window_description_invalidation_token(window_id: u32) -> (u64, u64) {
    lock_window_description_cache().window_token(window_id)
}

pub(super) fn record_window_description(
    description: &WindowDescription,
    expected_fence: WindowCacheFence,
) {
    let now = Instant::now();
    lock_window_description_cache().insert_at(description.clone(), expected_fence, now);
}

pub(super) fn record_window_descriptions(
    descriptions: Vec<WindowDescription>,
    expected_fence: WindowCacheFence,
    full_snapshot_ids: Option<&HashSet<u32>>,
) {
    if descriptions.is_empty() && full_snapshot_ids.is_none() {
        return;
    }
    let now = Instant::now();
    lock_window_description_cache().insert_batch_at(
        descriptions,
        expected_fence,
        now,
        full_snapshot_ids,
    );
}

/// Record a batch into `WindowDescriptionCache` and report the resulting
/// `window_event_seq` when no external invalidation or update moved
/// `(all_generation, window_event_seq)` away from `expected_generations` before
/// the lock was acquired (and `all_generation` did not wrap during insertion).
///
/// This lets an on-screen scan whose own write updates a previously stale
/// `WindowDescriptionCache` entry still populate `ON_SCREEN_CACHE` under its
/// updated `window_event_seq`, while failing closed on any concurrent change.
pub(super) fn record_window_descriptions_and_track_seq(
    descriptions: Vec<WindowDescription>,
    expected_fence: WindowCacheFence,
    expected_generations: (u64, u64),
) -> Option<u64> {
    let mut cache = lock_window_description_cache();
    record_batch_and_track_seq_at(
        &mut cache,
        descriptions,
        expected_fence,
        expected_generations,
        Instant::now(),
    )
}

fn record_batch_and_track_seq_at(
    cache: &mut WindowDescriptionCache,
    descriptions: Vec<WindowDescription>,
    expected_fence: WindowCacheFence,
    expected_generations: (u64, u64),
    now: Instant,
) -> Option<u64> {
    let unchanged_before = (cache.all_generation, cache.window_event_seq) == expected_generations;
    if !descriptions.is_empty() {
        cache.insert_batch_at(descriptions, expected_fence, now, None);
    }
    (unchanged_before && cache.all_generation == expected_generations.0)
        .then_some(cache.window_event_seq)
}

/// Immediately discard all cached `WindowDescription` entries (along with any
/// retained on-screen snapshot and connection-pid mappings) and advance the
/// cache generation so in-flight WindowServer lookups cannot write back stale
/// descriptions.
pub(crate) fn invalidate_window_description_cache() {
    lock_window_description_cache().invalidate_all();
    super::clear_on_screen_cache();
    super::covering::clear_connection_pid_cache();
}

/// Immediately evict `window_id` from the `WindowDescription` cache, discard
/// any retained on-screen snapshot, and advance the per-window invalidation
/// sequence without discarding unrelated windows in an in-flight enumeration
/// batch.
pub(crate) fn invalidate_window_description(window_id: u32) {
    if window_id != kCGNullWindowID {
        lock_window_description_cache().invalidate_window(window_id);
        super::clear_on_screen_cache();
    }
}

/// Scope guard that invalidates the `WindowDescription` cache on entry (unless
/// constructed with [`Self::on_drop`]) and always on drop (including early
/// return, cancellation, or unwind) around mutating tool entrypoints.
pub(crate) struct InvalidateWindowCacheGuard;

impl InvalidateWindowCacheGuard {
    pub(crate) fn new() -> Self {
        invalidate_window_description_cache();
        Self
    }

    /// Defer invalidation until drop so a read-before-write entrypoint (such as
    /// background window-pixel `click` or non-pixel unlocked background
    /// `press_key`) can inspect an observer-backed cached description before
    /// verifying it against live AX ownership, while still flushing on exit.
    pub(crate) fn on_drop() -> Self {
        Self
    }
}

impl Drop for InvalidateWindowCacheGuard {
    fn drop(&mut self) {
        invalidate_window_description_cache();
    }
}

/// Return a fresh cached `WindowDescription` for `window_id` without issuing
/// any WindowServer IPC.
pub(crate) fn cached_window_description(window_id: u32) -> Option<WindowDescription> {
    lock_window_description_cache().get_at(window_id, Instant::now())
}

/// Return a fresh observer-backed `WindowDescription` and its atomic
/// invalidation token `(all_generation, window_seq)` without issuing any
/// WindowServer IPC. Returns `None` unless lifecycle observers are installed
/// and the cached entry was read while the matching `(expected_pid,
/// expected_observer_generation)` geometry `AXObserver` was already attached.
pub(crate) fn observer_backed_cached_window_description(
    window_id: u32,
    expected_pid: u32,
    expected_observer_generation: u64,
) -> Option<(WindowDescription, (u64, u64))> {
    lock_window_description_cache().observer_backed_get_with_token_at(
        window_id,
        expected_pid,
        expected_observer_generation,
        Instant::now(),
    )
}

/// Return all fresh cached `WindowDescription` entries owned by `pid` without
/// issuing any WindowServer IPC.
pub(crate) fn cached_descriptions_for_pid(pid: i32) -> Vec<WindowDescription> {
    lock_window_description_cache().descriptions_for_pid_at(pid, Instant::now())
}

pub(crate) type PreflightWindowOwner = (WindowOwner, Option<bool>, Option<WindowDescription>);

#[derive(Debug, Clone, PartialEq)]
enum CachedPreflight {
    Fresh(PreflightWindowOwner),
    Stale,
    Miss,
}

/// Return a zero-IPC preflight hit when `window_id` is fresh in the cache,
/// belongs to `pid`, has valid non-negative-layer bounds, and (for layer 0) is
/// on screen under a cached single-Space display layout.
pub(crate) fn try_cached_preflight_window_owner(
    pid: i32,
    window_id: u32,
) -> Option<PreflightWindowOwner> {
    let mut cache = lock_window_description_cache();
    match cached_preflight_window_owner_with(
        &mut cache,
        Instant::now(),
        pid,
        window_id,
        crate::input::skylight::SpaceQuery::cached_all_displays_single_space,
    ) {
        CachedPreflight::Fresh(hit) => Some(hit),
        CachedPreflight::Stale | CachedPreflight::Miss => None,
    }
}

fn cached_preflight_window_owner_with(
    cache: &mut WindowDescriptionCache,
    now: Instant,
    pid: i32,
    window_id: u32,
    cached_single_space: impl FnOnce() -> bool,
) -> CachedPreflight {
    let Some((desc, fresh)) = cache.lookup_entry_at(window_id, now) else {
        return CachedPreflight::Miss;
    };
    if desc.pid != pid || desc.layer < 0 || !has_valid_bounds(&desc) {
        cache.invalidate_window(window_id);
        return CachedPreflight::Miss;
    }
    let on_current_space = if desc.layer == 0 {
        if desc.is_on_screen && cached_single_space() {
            Some(true)
        } else {
            return CachedPreflight::Miss;
        }
    } else {
        None
    };
    if fresh {
        CachedPreflight::Fresh((WindowOwner::SamePid, on_current_space, Some(desc)))
    } else {
        CachedPreflight::Stale
    }
}

// ── Single-flight coalescing for concurrent describe_window calls ─────────────

type DescribeKey = (u32, (u64, u64));

struct DescribeFlight {
    state: Mutex<Option<Option<WindowDescription>>>,
    done: Condvar,
}

impl DescribeFlight {
    fn new() -> Self {
        Self {
            state: Mutex::new(None),
            done: Condvar::new(),
        }
    }
}

struct DescribeWindowFlights {
    in_flight: Mutex<HashMap<DescribeKey, Arc<DescribeFlight>>>,
}

impl DescribeWindowFlights {
    fn new() -> Self {
        Self {
            in_flight: Mutex::new(HashMap::new()),
        }
    }
}

fn describe_window_flights() -> &'static DescribeWindowFlights {
    static FLIGHTS: OnceLock<DescribeWindowFlights> = OnceLock::new();
    FLIGHTS.get_or_init(DescribeWindowFlights::new)
}

/// Remove `key` from `flights` first (under the map lock alone) and then
/// publish `result` to `flight.state` and wake waiters (under the flight lock
/// alone) so the two mutexes are never nested.
struct FlightFinishGuard<'a> {
    flights: &'a DescribeWindowFlights,
    key: DescribeKey,
    flight: Arc<DescribeFlight>,
    result: Option<Option<WindowDescription>>,
}

impl Drop for FlightFinishGuard<'_> {
    fn drop(&mut self) {
        {
            let mut map = self
                .flights
                .in_flight
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if map
                .get(&self.key)
                .is_some_and(|current| Arc::ptr_eq(current, &self.flight))
            {
                map.remove(&self.key);
            }
        }
        let published = self.result.take().unwrap_or(None);
        {
            let mut state = self
                .flight
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            *state = Some(published);
        }
        self.flight.done.notify_all();
    }
}

fn describe_window_coalesced_with_deadline(
    flights: &DescribeWindowFlights,
    window_id: u32,
    deadline: Option<Instant>,
    token_of: impl FnOnce(u32) -> (u64, u64),
    describe_live: impl FnOnce(u32) -> Option<WindowDescription>,
) -> Bounded<Option<WindowDescription>> {
    if window_id == kCGNullWindowID {
        return Bounded::Ready(None);
    }
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return Bounded::TimedOut;
    }
    let key = (window_id, token_of(window_id));
    let join_or_lead = {
        let mut map = flights
            .in_flight
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = map.get(&key) {
            Err(Arc::clone(existing))
        } else {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Bounded::TimedOut;
            }
            let flight = Arc::new(DescribeFlight::new());
            map.insert(key, Arc::clone(&flight));
            Ok(flight)
        }
    };
    match join_or_lead {
        Ok(flight) => {
            let mut guard = FlightFinishGuard {
                flights,
                key,
                flight,
                result: None,
            };
            let result = describe_live(window_id);
            guard.result = Some(result.clone());
            Bounded::Ready(result)
        }
        Err(flight) => {
            let mut state = flight
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while state.is_none() {
                match deadline {
                    Some(d) => {
                        let Some(remaining) = d.checked_duration_since(Instant::now()) else {
                            return Bounded::TimedOut;
                        };
                        if remaining.is_zero() {
                            return Bounded::TimedOut;
                        }
                        let (next, timeout) = flight
                            .done
                            .wait_timeout(state, remaining)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                        state = next;
                        if state.is_none() && timeout.timed_out() {
                            return Bounded::TimedOut;
                        }
                    }
                    None => {
                        state = flight
                            .done
                            .wait(state)
                            .unwrap_or_else(|poisoned| poisoned.into_inner());
                    }
                }
            }
            Bounded::Ready(state.clone().flatten())
        }
    }
}

#[cfg(test)]
fn describe_window_coalesced_with(
    flights: &DescribeWindowFlights,
    window_id: u32,
    token_of: impl FnOnce(u32) -> (u64, u64),
    describe_live: impl FnOnce(u32) -> Option<WindowDescription>,
) -> Option<WindowDescription> {
    match describe_window_coalesced_with_deadline(flights, window_id, None, token_of, describe_live)
    {
        Bounded::Ready(result) => result,
        Bounded::TimedOut => unreachable!("unbounded describe_window cannot time out"),
    }
}

/// Like [`super::describe_window`], coalescing concurrent calls for the same
/// `window_id` and unchanged cache invalidation token onto a single live
/// WindowServer lookup. A caller arriving after an invalidation starts a fresh
/// lookup instead of joining the pre-invalidation call.
pub(crate) fn describe_window_coalesced(window_id: u32) -> Option<WindowDescription> {
    match describe_window_coalesced_within(window_id, None) {
        Bounded::Ready(result) => result,
        Bounded::TimedOut => unreachable!("unbounded describe_window cannot time out"),
    }
}

/// Like [`describe_window_coalesced`], returning [`Bounded::TimedOut`] when
/// `deadline` is reached before starting a lookup or while waiting on an
/// in-flight leader for `(window_id, token)`.
pub(crate) fn describe_window_coalesced_within(
    window_id: u32,
    deadline: Option<Instant>,
) -> Bounded<Option<WindowDescription>> {
    describe_window_coalesced_with_deadline(
        describe_window_flights(),
        window_id,
        deadline,
        window_description_invalidation_token,
        super::describe_window,
    )
}

#[cfg(test)]
pub(crate) fn record_window_description_for_test(description: WindowDescription) {
    let mut cache = lock_window_description_cache();
    let fence = cache.fence();
    cache.insert_at(description, fence, Instant::now());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::{fixture, WindowBounds};

    fn sample(id: u32, pid: i32, layer: i32, on_screen: bool) -> WindowDescription {
        WindowDescription {
            is_on_screen: on_screen,
            ..fixture(id, pid, layer, [10.0, 20.0, 300.0, 200.0])
        }
    }

    #[test]
    fn capacity_lru_ttl_and_observer_ttl_upgrade() {
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 3);
        let t0 = Instant::now();
        for id in 1..=3 {
            let f = cache.fence();
            cache.insert_at(sample(id, 42, 0, true), f, t0);
        }
        assert_eq!(cache.len(), 3);
        // Touch 1 so 2 becomes least recently used.
        assert!(cache.get_at(1, t0 + Duration::from_millis(10)).is_some());
        let f = cache.fence();
        cache.insert_at(sample(4, 42, 0, true), f, t0 + Duration::from_millis(20));
        assert_eq!(cache.len(), 3);
        assert!(cache.get_at(2, t0 + Duration::from_millis(20)).is_none());
        assert!(cache.get_at(1, t0 + Duration::from_millis(20)).is_some());

        // Pre-observer TTL expires at 2 s.
        assert!(cache.get_at(1, t0 + WINDOW_DESCRIPTION_CACHE_TTL).is_none());

        // Marking observers installed clears pre-observer entries and rejects
        // an in-flight pre-observer fence.
        let pre_fence = cache.fence_with_observer(Some((42, 7)));
        cache.mark_observers_installed();
        assert_eq!(cache.len(), 0);
        cache.insert_at(sample(10, 42, 0, true), pre_fence, t0);
        assert_eq!(cache.len(), 0);

        let post_fence = cache.fence_with_observer(Some((42, 7)));
        cache.insert_at(sample(10, 42, 0, true), post_fence, t0);
        assert!(cache
            .get_at(
                10,
                t0 + WINDOW_DESCRIPTION_CACHE_OBSERVED_TTL - Duration::from_millis(1)
            )
            .is_some());
        assert!(cache
            .get_at(10, t0 + WINDOW_DESCRIPTION_CACHE_OBSERVED_TTL)
            .is_none());
    }

    #[test]
    fn observer_backed_lookup_requires_observers_matching_pid_and_generation() {
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 16);
        let t0 = Instant::now();
        let fence = cache.fence_with_observer(Some((42, 9)));
        cache.insert_at(sample(100, 42, 0, true), fence, t0);
        assert!(cache
            .observer_backed_get_with_token_at(100, 42, 9, t0)
            .is_none());

        cache.mark_observers_installed();
        let fence = cache.fence_with_observer(Some((42, 9)));
        cache.insert_at(sample(100, 42, 0, true), fence, t0);
        cache.insert_at(sample(101, 99, 0, true), fence, t0);

        let (desc, token) = cache
            .observer_backed_get_with_token_at(100, 42, 9, t0)
            .expect("matching observer-backed entry");
        assert_eq!(desc.window_id, 100);
        assert_eq!(token, cache.window_token(100));
        assert!(cache
            .observer_backed_get_with_token_at(100, 42, 10, t0)
            .is_none());
        assert!(cache
            .observer_backed_get_with_token_at(100, 43, 9, t0)
            .is_none());
        // Entry belonging to pid 99 is not stamped with pid 42's observer.
        assert!(cache
            .observer_backed_get_with_token_at(101, 99, 9, t0)
            .is_none());

        cache.invalidate_window(100);
        assert!(cache
            .observer_backed_get_with_token_at(100, 42, 9, t0)
            .is_none());
        assert_ne!(cache.window_token(100), token);
    }

    #[test]
    fn fences_reject_stale_writes_and_full_snapshots_prune_vanished_windows() {
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 16);
        let t0 = Instant::now();
        let f1 = cache.fence();
        cache.insert_at(sample(1, 10, 0, true), f1, t0);
        cache.insert_at(sample(2, 10, 0, true), f1, t0);

        let slow_fence = cache.fence();
        cache.invalidate_window(1);
        cache.insert_batch_at(
            vec![sample(1, 10, 0, true), sample(3, 10, 0, true)],
            slow_fence,
            t0,
            None,
        );
        assert!(
            cache.get_at(1, t0).is_none(),
            "invalidated window must not be reinserted by older batch"
        );
        assert!(cache.get_at(3, t0).is_some());

        // Full snapshot missing window 2 prunes it while keeping a newer write.
        let snap_fence = cache.fence();
        let newer_fence = cache.fence();
        cache.insert_at(sample(4, 10, 0, true), newer_fence, t0);
        let seen = HashSet::from([3]);
        cache.insert_batch_at(vec![sample(3, 10, 0, true)], snap_fence, t0, Some(&seen));
        assert!(cache.get_at(2, t0).is_none());
        assert!(cache.get_at(3, t0).is_some());
        assert!(cache.get_at(4, t0).is_some());
    }

    #[test]
    fn cached_preflight_checks_freshness_owner_bounds_and_single_space() {
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 16);
        let t0 = Instant::now();
        let fence = cache.fence();
        cache.insert_at(sample(10, 42, 0, true), fence, t0);
        cache.insert_at(sample(11, 42, 0, false), fence, t0);
        cache.insert_at(sample(12, 42, 8, false), fence, t0);

        assert!(matches!(
            cached_preflight_window_owner_with(&mut cache, t0, 42, 10, || true),
            CachedPreflight::Fresh((WindowOwner::SamePid, Some(true), Some(_)))
        ));
        assert_eq!(
            cached_preflight_window_owner_with(&mut cache, t0, 42, 10, || false),
            CachedPreflight::Miss
        );
        assert_eq!(
            cached_preflight_window_owner_with(&mut cache, t0, 42, 11, || true),
            CachedPreflight::Miss
        );
        assert!(matches!(
            cached_preflight_window_owner_with(&mut cache, t0, 42, 12, || false),
            CachedPreflight::Fresh((WindowOwner::SamePid, None, Some(_)))
        ));
        assert_eq!(
            cached_preflight_window_owner_with(
                &mut cache,
                t0 + WINDOW_DESCRIPTION_CACHE_TTL,
                42,
                10,
                || true,
            ),
            CachedPreflight::Stale
        );
        // Wrong PID misses and invalidates the entry.
        assert_eq!(
            cached_preflight_window_owner_with(&mut cache, t0, 99, 10, || true),
            CachedPreflight::Miss
        );
        assert!(cache.get_at(10, t0).is_none());

        // Invalid bounds are rejected from caching.
        let mut bad = sample(13, 42, 0, true);
        bad.bounds = WindowBounds {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 100.0,
        };
        assert!(!is_cacheable_description(&bad));
    }

    #[test]
    fn invalidate_guard_flushes_on_entry_or_only_on_drop() {
        let _serial = WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        invalidate_window_description_cache();
        record_window_description_for_test(sample(0x7FFF_0101, 42, 0, true));
        {
            let _deferred = InvalidateWindowCacheGuard::on_drop();
            assert!(cached_window_description(0x7FFF_0101).is_some());
        }
        assert!(cached_window_description(0x7FFF_0101).is_none());

        record_window_description_for_test(sample(0x7FFF_0101, 42, 0, true));
        {
            let _eager = InvalidateWindowCacheGuard::new();
            assert!(cached_window_description(0x7FFF_0101).is_none());
            record_window_description_for_test(sample(0x7FFF_0102, 42, 0, true));
        }
        assert!(cached_window_description(0x7FFF_0102).is_none());
    }

    #[test]
    fn global_cache_invalidates_on_lifecycle_events_and_keeps_focus_switches() {
        let _serial = WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wid = 0x7FFF_0103;
        let seed = || {
            invalidate_window_description_cache();
            record_window_description_for_test(sample(wid, 42, 0, true));
            assert!(cached_window_description(wid).is_some());
        };

        for focus_note in [
            "NSWorkspaceDidActivateApplicationNotification",
            "NSWorkspaceDidDeactivateApplicationNotification",
        ] {
            seed();
            crate::apps::handle_workspace_invalidation_notification(focus_note);
            assert!(
                cached_window_description(wid).is_some(),
                "{focus_note} must keep WindowDescriptionCache warm"
            );
        }

        for lifecycle_note in [
            "NSWorkspaceDidHideApplicationNotification",
            "NSWorkspaceDidTerminateApplicationNotification",
            "NSWorkspaceSessionDidBecomeActiveNotification",
            "NSWorkspaceSessionDidResignActiveNotification",
        ] {
            seed();
            crate::apps::handle_workspace_invalidation_notification(lifecycle_note);
            assert!(
                cached_window_description(wid).is_none(),
                "{lifecycle_note} must flush WindowDescriptionCache"
            );
        }

        seed();
        crate::os::screen::report_display_change_for_test();
        assert!(cached_window_description(wid).is_none());

        seed();
        crate::input::skylight::invalidate_space_cache();
        assert!(cached_window_description(wid).is_none());

        seed();
        crate::session::handle_screen_lock_invalidation();
        assert!(cached_window_description(wid).is_none());
    }

    #[test]
    fn describe_window_coalesced_shares_one_ipc_and_isolates_invalidations_and_panics() {
        use std::sync::{atomic::AtomicUsize, mpsc};

        let flights = Arc::new(DescribeWindowFlights::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let expected = sample(77, 42, 0, true);

        let f1 = Arc::clone(&flights);
        let c1 = Arc::clone(&calls);
        let e1 = expected.clone();
        let leader = std::thread::spawn(move || {
            describe_window_coalesced_with(
                &f1,
                77,
                |_| (1, 0),
                move |_| {
                    c1.fetch_add(1, Ordering::SeqCst);
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    Some(e1)
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let wait_for_join = |flights: &DescribeWindowFlights, key: DescribeKey| {
            let deadline = Instant::now() + Duration::from_secs(2);
            loop {
                let count = flights
                    .in_flight
                    .lock()
                    .unwrap()
                    .get(&key)
                    .map(Arc::strong_count)
                    .unwrap_or(0);
                // Map slot + leader FlightFinishGuard + at least one waiter = 3.
                if count >= 3 {
                    return;
                }
                assert!(
                    Instant::now() < deadline,
                    "waiter did not join flight {key:?}"
                );
                std::thread::yield_now();
            }
        };

        let f2 = Arc::clone(&flights);
        let c2 = Arc::clone(&calls);
        let follower = std::thread::spawn(move || {
            describe_window_coalesced_with(
                &f2,
                77,
                |_| (1, 0),
                move |_| {
                    c2.fetch_add(1, Ordering::SeqCst);
                    panic!("follower must join in-flight lookup");
                },
            )
        });
        wait_for_join(&flights, (77, (1, 0)));

        // A caller with a newer invalidation token must not join the stale flight.
        let fresh = sample(77, 42, 0, false);
        let fresh_out = describe_window_coalesced_with(
            &flights,
            77,
            |_| (1, 1),
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(fresh.clone())
            },
        );
        assert_eq!(fresh_out, Some(fresh));

        // A distinct window_id runs without blocking on window 77.
        let other = sample(88, 42, 0, true);
        let other_out =
            describe_window_coalesced_with(&flights, 88, |_| (1, 0), |_| Some(other.clone()));
        assert_eq!(other_out, Some(other));

        // Release the leader; both leader and follower receive `expected`.
        release_tx.send(()).unwrap();
        assert_eq!(leader.join().unwrap(), Some(expected.clone()));
        assert_eq!(follower.join().unwrap(), Some(expected));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert!(flights.in_flight.lock().unwrap().is_empty());

        // A panicking leader releases the slot and wakes waiters with `None`.
        let (p_enter_tx, p_enter_rx) = mpsc::channel();
        let (p_rel_tx, p_rel_rx) = mpsc::channel();
        let fp1 = Arc::clone(&flights);
        let panicker = std::thread::spawn(move || {
            describe_window_coalesced_with(
                &fp1,
                99,
                |_| (2, 0),
                move |_| {
                    p_enter_tx.send(()).unwrap();
                    p_rel_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    panic!("boom");
                },
            )
        });
        p_enter_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let fp2 = Arc::clone(&flights);
        let waiter = std::thread::spawn(move || {
            describe_window_coalesced_with(&fp2, 99, |_| (2, 0), |_| panic!("must join"))
        });
        wait_for_join(&flights, (99, (2, 0)));
        p_rel_tx.send(()).unwrap();
        assert!(panicker.join().is_err());
        assert_eq!(waiter.join().unwrap(), None);
        assert!(flights.in_flight.lock().unwrap().is_empty());

        // Null window id skips immediately.
        assert_eq!(
            describe_window_coalesced_with(&flights, 0, |_| panic!("null"), |_| panic!("null")),
            None
        );

        // Expired deadline returns TimedOut without invoking `describe_live`.
        assert_eq!(
            describe_window_coalesced_with_deadline(
                &flights,
                55,
                Some(Instant::now() - Duration::from_millis(1)),
                |_| panic!("expired caller must not read token"),
                |_| panic!("expired caller must not invoke fetch"),
            ),
            Bounded::TimedOut
        );

        // Follower waiting past deadline wakes with TimedOut while leader stays in flight.
        let (d_enter_tx, d_enter_rx) = mpsc::channel();
        let (d_rel_tx, d_rel_rx) = mpsc::channel();
        let fd = Arc::clone(&flights);
        let d_leader = std::thread::spawn(move || {
            describe_window_coalesced_with_deadline(
                &fd,
                55,
                None,
                |_| (3, 0),
                move |_| {
                    d_enter_tx.send(()).unwrap();
                    d_rel_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    None
                },
            )
        });
        d_enter_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(
            describe_window_coalesced_with_deadline(
                &flights,
                55,
                Some(Instant::now() + Duration::from_millis(20)),
                |_| (3, 0),
                |_| panic!("coalesced waiter must not invoke fetch"),
            ),
            Bounded::TimedOut
        );
        d_rel_tx.send(()).unwrap();
        assert_eq!(d_leader.join().unwrap(), Bounded::Ready(None));
        assert!(flights.in_flight.lock().unwrap().is_empty());
    }

    #[test]
    fn record_batch_and_track_seq_advances_for_own_update_and_rejects_external_drift() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 8);
        let initial = sample(10, 42, 0, true);
        let f0 = cache.fence();
        cache.insert_at(initial.clone(), f0, t0);

        // Scan started when window 10 was already cached; scan observes moved bounds.
        let f1 = cache.fence();
        let mut moved = initial.clone();
        moved.bounds.x += 25.0;
        let tracked = record_batch_and_track_seq_at(
            &mut cache,
            vec![moved.clone()],
            f1,
            f1.generations(),
            t0,
        );
        assert_eq!(tracked, Some(f1.generations().1 + 1));

        // Empty batch preserves the unchanged window_event_seq.
        let f_empty = cache.fence();
        assert_eq!(
            record_batch_and_track_seq_at(
                &mut cache,
                Vec::new(),
                f_empty,
                f_empty.generations(),
                t0
            ),
            Some(f_empty.generations().1)
        );

        // External per-window invalidation mid-scan returns None.
        let f2 = cache.fence();
        cache.invalidate_window(10);
        assert_eq!(
            record_batch_and_track_seq_at(
                &mut cache,
                vec![moved.clone()],
                f2,
                f2.generations(),
                t0
            ),
            None
        );

        // External global invalidation mid-scan returns None.
        let f3 = cache.fence();
        cache.invalidate_all();
        assert_eq!(
            record_batch_and_track_seq_at(&mut cache, vec![moved], f3, f3.generations(), t0),
            None
        );
    }
}
