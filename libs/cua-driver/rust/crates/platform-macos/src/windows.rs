// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! macOS window enumeration via CGWindowList APIs.
//!
//! Uses the C-level CGWindowListCopyWindowInfo API which returns a CFArray
//! of CFDictionary objects describing each window.

use cua_driver_contract::WindowKind;
use cua_driver_core::desktop_state::Window;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Whether a window can receive a screen-point click at a point of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cover {
    /// On screen, holds the point, and no other interactive window covers it.
    Uncovered,
    /// This other window, not the driver's, is in front and would receive the
    /// click (or pass-through could not be confirmed).
    Covered(Window),
    /// The target is not on screen.
    TargetMissing,
    /// The target is on screen, but does not hold the point.
    PointOutsideTarget,
}

/// The area two window bounds share; zero when they only touch or are apart.
pub(crate) fn overlap_area(left: &WindowBounds, right: &WindowBounds) -> f64 {
    let width = (left.x + left.width).min(right.x + right.width) - left.x.max(right.x);
    let height = (left.y + left.height).min(right.y + right.height) - left.y.max(right.y);
    if width > 0.0 && height > 0.0 {
        width * height
    } else {
        0.0
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
    pub bounds: WindowBounds,
    pub layer: i32,
    pub z_index: Option<usize>,
    pub is_on_screen: bool,
    /// Active Space on the display WindowServer associates with this window.
    /// This can differ between windows when displays use independent Spaces.
    pub current_space_id: Option<u64>,
    pub on_current_space: Option<bool>,
    pub space_ids: Option<Vec<u64>>,
    /// [`WindowKind::Normal`] until [`crate::window_kind::classify`] ran.
    #[serde(skip)]
    pub kind: WindowKind,
}

pub(crate) struct WindowEnumeration {
    pub(crate) windows: Vec<WindowInfo>,
    pub(crate) current_space_id: Option<u64>,
    /// Unfiltered `kCGWindowListExcludeDesktopElements` descriptions captured in
    /// the same `CGWindowListCopyWindowInfo` call when requested and
    /// `kCGWindowListOptionOnScreenOnly` was not set.
    pub(crate) all_descriptions: Option<Vec<WindowDescription>>,
    /// Unfiltered `kCGWindowListOptionOnScreenOnly |
    /// kCGWindowListExcludeDesktopElements` snapshot shared from the same
    /// enumeration when requested and `kCGWindowListOptionOnScreenOnly` was set.
    pub(crate) on_screen_descriptions: Option<Arc<[WindowDescription]>>,
    /// Generation fence captured before `CGWindowListCopyWindowInfo` and the
    /// window ids queued for caching so callers can stamp completion time
    /// after downstream filtering and classification.
    pub(crate) cache_stamp: Option<WindowCacheStamp>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct WindowCacheFence {
    all_generation: u64,
    window_event_seq: u64,
    snapshot_seq: u64,
    /// `(pid, observer_generation)` of the active, attached, subscribed
    /// geometry `AXObserver` when this fence was captured, if any.
    geometry_observer: Option<(u32, u64)>,
}

#[derive(Debug, Clone)]
pub(crate) struct WindowCacheStamp {
    fence: WindowCacheFence,
    window_ids: Vec<u32>,
}

impl WindowCacheStamp {
    /// Advance `inserted_at` to now for entries recorded by the originating
    /// enumeration that have not been invalidated (globally or individually)
    /// since the snapshot began.
    pub(crate) fn refresh(&self) {
        refresh_window_description_timestamps(self);
    }
}

// ── CGWindow option flags ─────────────────────────────────────────────────────
// Apple-canonical kCG* naming preserved to match the public Apple headers — the
// upper-case-globals lint would rename them to KCG_..., which would silently
// shadow the Apple-namespaced constant references in any future code that
// re-introduces them. Mirrors platform-windows::uia/windows_enum.rs which uses
// the same allow for UIA_* constants.
#[allow(non_upper_case_globals)]
const kCGWindowListExcludeDesktopElements: u32 = 16;
#[allow(non_upper_case_globals)]
const kCGWindowListOptionOnScreenOnly: u32 = 1;
#[allow(non_upper_case_globals)]
const kCGNullWindowID: u32 = 0;
const ON_SCREEN_EXCL_DESKTOP: u32 =
    kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;

/// Safety TTL for the short-lived process-local `WindowDescription` cache used
/// by `preflight_window_owner` and `events::watch` seeding before both the
/// display-reconfiguration callback and `NSWorkspace` lifecycle observers are
/// installed.
pub(crate) const WINDOW_DESCRIPTION_CACHE_TTL: Duration = Duration::from_secs(2);
/// Safety TTL once both the display-reconfiguration callback and `NSWorkspace`
/// lifecycle observers are installed, matching the existing observer-backed
/// `SCShareableContent` cache TTL. Entries are also invalidated immediately on
/// display reconfiguration, Space/session changes, hide/terminate, mutating
/// tool actions, AX lifecycle/geometry events, and any owner/bounds mismatch.
pub(crate) const WINDOW_DESCRIPTION_CACHE_OBSERVED_TTL: Duration =
    crate::capture::SHAREABLE_CONTENT_CACHE_TTL;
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

/// WindowServer lookups [`windows_present_in_window_server`] issued on this
/// thread.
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

#[derive(Clone)]
struct CachedWindowDescription {
    description: WindowDescription,
    inserted_at: Instant,
    seq: u64,
    snapshot_seq: u64,
    /// `(pid, observer_generation)` of the geometry `AXObserver` active for
    /// `description.pid` when the read's `WindowCacheFence` was captured.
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
        full_snapshot_ids: Option<&std::collections::HashSet<u32>>,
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

    fn refresh_timestamps_at(
        &mut self,
        expected_fence: WindowCacheFence,
        window_ids: &[u32],
        now: Instant,
    ) {
        if !self.is_batch_fence_valid(expected_fence) {
            return;
        }
        for &window_id in window_ids {
            if self
                .window_generations
                .get(&window_id)
                .is_some_and(|&seq| seq > expected_fence.window_event_seq)
            {
                continue;
            }
            if let Some(entry) = self.entries.get_mut(&window_id) {
                if entry.snapshot_seq <= expected_fence.snapshot_seq && now > entry.inserted_at {
                    entry.inserted_at = now;
                }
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

    /// Look up `window_id`, returning `(description, is_fresh)`. Past-TTL,
    /// non-invalidated entries remain retained (until evicted or invalidated)
    /// so callers can overlap a live preflight check with speculative capture
    /// and AX walk without ever accepting a stale entry as fresh.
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

    /// Return a fresh `WindowDescription` together with its current
    /// invalidation token only when lifecycle observers are installed and the
    /// entry was fetched under the same attached `(expected_pid,
    /// expected_observer_generation)` geometry `AXObserver`.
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

    fn descriptions_for_pid_at(&mut self, pid: i32, now: Instant) -> Vec<WindowDescription> {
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

    fn len_raw(&self) -> usize {
        self.entries.len()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.entries.len()
    }
}

fn has_valid_bounds(description: &WindowDescription) -> bool {
    description.bounds.x.is_finite()
        && description.bounds.y.is_finite()
        && description.bounds.width.is_finite()
        && description.bounds.height.is_finite()
        && description.bounds.width > 0.0
        && description.bounds.height > 0.0
}

fn is_cacheable_description(description: &WindowDescription) -> bool {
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

fn lock_window_description_cache() -> std::sync::MutexGuard<'static, WindowDescriptionCache> {
    window_description_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn ensure_window_description_observers() {
    static INSTALLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    if INSTALLED.load(std::sync::atomic::Ordering::Acquire) {
        return;
    }
    let display_ok = crate::capture::ensure_display_reconfiguration_callback();
    let workspace_ok = crate::apps::ensure_frontmost_pid_observer();
    let space_ok = crate::input::skylight::ensure_active_space_observer();
    if display_ok && workspace_ok && space_ok {
        lock_window_description_cache().mark_observers_installed();
        INSTALLED.store(true, std::sync::atomic::Ordering::Release);
    }
}

fn window_description_cache_fence() -> WindowCacheFence {
    // Capture the active geometry observer before taking the cache fence (and
    // before issuing WindowServer IPC) so entries are never stamped with an
    // observer that attached mid-read, while keeping both mutexes leaf locks.
    let geometry_observer = crate::events::current_geometry_observer();
    lock_window_description_cache().fence_with_observer(geometry_observer)
}

/// Monotonic invalidation token for `window_id` covering both global and
/// per-window invalidations, used by single-flight preflight coalescing to
/// avoid joining an in-flight lookup started before an invalidation.
pub(crate) fn window_description_invalidation_token(window_id: u32) -> (u64, u64) {
    lock_window_description_cache().window_token(window_id)
}

fn record_window_description(description: &WindowDescription, expected_fence: WindowCacheFence) {
    let now = Instant::now();
    lock_window_description_cache().insert_at(description.clone(), expected_fence, now);
}

fn record_window_descriptions(
    descriptions: Vec<WindowDescription>,
    expected_fence: WindowCacheFence,
    full_snapshot_ids: Option<&std::collections::HashSet<u32>>,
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

fn refresh_window_description_timestamps(stamp: &WindowCacheStamp) {
    if stamp.window_ids.is_empty() {
        return;
    }
    let now = Instant::now();
    lock_window_description_cache().refresh_timestamps_at(stamp.fence, &stamp.window_ids, now);
}

/// Immediately discard all cached `WindowDescription` entries and advance the
/// cache generation so in-flight WindowServer lookups cannot write back stale
/// descriptions.
pub(crate) fn invalidate_window_description_cache() {
    lock_window_description_cache().invalidate_all();
}

/// Immediately evict `window_id` from the `WindowDescription` cache and advance
/// its per-window invalidation sequence without discarding unrelated windows in
/// an in-flight enumeration batch.
pub(crate) fn invalidate_window_description(window_id: u32) {
    if window_id != kCGNullWindowID {
        lock_window_description_cache().invalidate_window(window_id);
    }
}

/// Scope guard that invalidates the `WindowDescription` cache both on entry
/// and on drop (including early return, cancellation, or unwind) around
/// mutating tool entrypoints.
pub(crate) struct InvalidateWindowCacheGuard;

impl InvalidateWindowCacheGuard {
    pub(crate) fn new() -> Self {
        invalidate_window_description_cache();
        Self
    }

    /// Defer invalidation until drop so a read-before-write entrypoint (such as
    /// non-pixel unlocked background `press_key`) can inspect an observer-backed
    /// cached description before verifying it against live AX ownership, while
    /// still flushing the cache on exit, early return, cancellation, or unwind.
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

#[cfg(test)]
pub(crate) fn record_window_description_for_test(description: WindowDescription) {
    let mut cache = lock_window_description_cache();
    let fence = cache.fence();
    cache.insert_at(description, fence, Instant::now());
}

#[cfg(test)]
pub(crate) fn seed_expired_descriptions_with_stamp_for_test(
    descriptions: Vec<WindowDescription>,
) -> WindowCacheStamp {
    let mut cache = lock_window_description_cache();
    let fence = cache.fence();
    let window_ids: Vec<u32> = descriptions.iter().map(|d| d.window_id).collect();
    let past = Instant::now() - (cache.effective_ttl() + Duration::from_secs(1));
    cache.insert_batch_at(descriptions, fence, past, None);
    WindowCacheStamp { fence, window_ids }
}

// ── Internal CGWindowInfo parsing ─────────────────────────────────────────────
//
// We use `system_profiler` workaround via `CGWindowListCopyWindowInfo` which
// returns a plist-like structure. The simplest cross-compile-safe approach
// is to dump via `osascript` or use the Objective-C runtime.
//
// For the initial version we use the `core-foundation` crate + direct C linkage.

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(
        option: u32,
        relativeToWindow: u32,
    ) -> core_foundation::array::CFArrayRef;
    fn CGWindowListCreateDescriptionFromArray(
        windowArray: core_foundation::array::CFArrayRef,
    ) -> core_foundation::array::CFArrayRef;
}

/// Which of `ids` WindowServer still has, read in one lookup however many
/// ids are asked about. `None` when the lookup itself fails.
///
/// A lookup by id answers for every live window: off screen, minimized, on
/// another Space or covered alike. Only a destroyed window is missing. The
/// cache is neither read nor written, so a window still present keeps its
/// cached description.
pub(crate) fn windows_present_in_window_server(ids: &[u32]) -> Option<HashSet<u32>> {
    use core_foundation::{
        array::{CFArray, CFArrayCreate, CFIndex},
        base::{kCFAllocatorDefault, CFTypeRef, TCFType},
    };
    use std::os::raw::c_void;

    let asked: HashSet<u32> = ids
        .iter()
        .copied()
        .filter(|&id| id != kCGNullWindowID)
        .collect();
    if asked.is_empty() {
        return Some(HashSet::new());
    }
    // A CGWindowID array holds the ids themselves, not CFNumbers.
    let mut request: Vec<*const c_void> = asked
        .iter()
        .map(|&id| id as usize as *const c_void)
        .collect();
    let count = CFIndex::try_from(request.len()).ok()?;
    let request = unsafe {
        CFArrayCreate(
            kCFAllocatorDefault,
            request.as_mut_ptr(),
            count,
            std::ptr::null(),
        )
    };
    if request.is_null() {
        return None;
    }
    let request: CFArray<*const c_void> = unsafe { CFArray::wrap_under_create_rule(request) };
    #[cfg(test)]
    THREAD_PRESENCE_LOOKUPS.with(|c| c.set(c.get() + 1));
    let raw_ref = unsafe { CGWindowListCreateDescriptionFromArray(request.as_concrete_TypeRef()) };
    if raw_ref.is_null() {
        return None;
    }
    let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw_ref as _) };
    let present = raw
        .iter()
        .filter_map(|item| parse_description(*item))
        .map(|window| window.window_id)
        .filter(|id| asked.contains(id))
        .collect();
    Some(present)
}

/// `window_id` as an enumeration with `kCGWindowListExcludeDesktopElements`
/// would list it, read without describing every window in the session.
///
/// Every enumeration describes all windows (over a thousand on a busy
/// desktop, several milliseconds each time); a lookup by id asks WindowServer
/// for the one window. Desktop elements (wallpaper, desktop icons and the
/// layers around them) all sit far below the normal window level, so a window
/// below it is checked against the enumeration to apply exactly the same
/// exclusion.
pub(crate) fn describe_window(window_id: u32) -> Option<WindowDescription> {
    use core_foundation::{
        array::{CFArray, CFArrayCreate},
        base::{kCFAllocatorDefault, CFTypeRef, TCFType},
    };
    use std::os::raw::c_void;

    if window_id == kCGNullWindowID {
        return None;
    }
    ensure_window_description_observers();
    let cache_fence = window_description_cache_fence();
    // A CGWindowID array holds the ids themselves, not CFNumbers.
    let mut ids = [window_id as usize as *const c_void];
    let request =
        unsafe { CFArrayCreate(kCFAllocatorDefault, ids.as_mut_ptr(), 1, std::ptr::null()) };
    if request.is_null() {
        invalidate_window_description(window_id);
        return None;
    }
    let request: CFArray<*const c_void> = unsafe { CFArray::wrap_under_create_rule(request) };
    #[cfg(test)]
    THREAD_DESCRIBE_WINDOW_CALLS.with(|c| c.set(c.get() + 1));
    let raw_ref = unsafe { CGWindowListCreateDescriptionFromArray(request.as_concrete_TypeRef()) };
    if raw_ref.is_null() {
        invalidate_window_description(window_id);
        return None;
    }
    let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw_ref as _) };
    let Some(window) = raw
        .iter()
        .filter_map(|item| parse_description(*item))
        .find(|window| window.window_id == window_id)
    else {
        invalidate_window_description(window_id);
        return None;
    };
    if window.layer >= 0 {
        if has_valid_bounds(&window) {
            record_window_description(&window, cache_fence);
        } else {
            invalidate_window_description(window_id);
        }
        return Some(window);
    }
    invalidate_window_description(window_id);
    descriptions(kCGWindowListExcludeDesktopElements)
        .iter()
        .any(|listed| listed.window_id == window_id)
        .then_some(window)
}

/// Enumerate all windows (including off-screen).
pub fn all_windows() -> Vec<WindowInfo> {
    all_windows_with_space_snapshot().windows
}

pub(crate) fn all_windows_with_space_snapshot() -> WindowEnumeration {
    enumerate_windows(
        kCGWindowListExcludeDesktopElements,
        LayerFilter::ZeroOnly,
        None,
        true,
    )
}

/// [`all_windows`] without the Space snapshot or live z-order pass, for callers
/// that read only window ids, owners, titles, and bounds. Leaves `z_index` and
/// Space fields as `None`.
pub(crate) fn all_windows_without_spaces() -> Vec<WindowInfo> {
    enumerate_windows_inner(
        kCGWindowListExcludeDesktopElements,
        LayerFilter::ZeroOnly,
        None,
        false,
        false,
        false,
    )
    .windows
}

/// Layer-0 windows of `pid` (including off-screen) without the Space snapshot
/// or live z-order pass, avoiding cloning unrelated processes' windows. Leaves
/// `z_index` and Space fields as `None`.
pub(crate) fn pid_layer0_windows_without_spaces(pid: i32) -> Vec<WindowInfo> {
    enumerate_windows_inner(
        kCGWindowListExcludeDesktopElements,
        LayerFilter::ZeroOnly,
        Some(pid),
        false,
        false,
        false,
    )
    .windows
}

/// Enumerate only on-screen windows.
pub fn visible_windows() -> Vec<WindowInfo> {
    visible_windows_with_space_snapshot().windows
}

pub(crate) fn visible_windows_with_space_snapshot() -> WindowEnumeration {
    visible_layer0(true)
}

/// [`visible_windows`] without the Space snapshot, for callers that read only
/// window ids, owners, titles, and bounds.
pub(crate) fn visible_windows_without_spaces() -> Vec<WindowInfo> {
    visible_layer0(false).windows
}

fn visible_layer0(spaces: bool) -> WindowEnumeration {
    enumerate_windows(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        LayerFilter::ZeroOnly,
        None,
        spaces,
    )
}

pub(crate) fn pid_layer0_windows_with_space_snapshot(pid: i32) -> WindowEnumeration {
    enumerate_windows_inner(
        kCGWindowListExcludeDesktopElements,
        LayerFilter::ZeroOnly,
        Some(pid),
        true,
        false,
        true,
    )
}

pub(crate) fn pid_windows_with_space_snapshot(pid: i32, on_screen_only: bool) -> WindowEnumeration {
    let on_screen = if on_screen_only {
        kCGWindowListOptionOnScreenOnly
    } else {
        0
    };
    enumerate_windows_inner(
        on_screen | kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        Some(pid),
        true,
        true,
        true,
    )
}

/// On-screen windows of `pid` on every layer, without the Space snapshot.
/// Cheap enough to poll during a gesture (the drag tool watches for a
/// drag-image window at the dragging level).
pub(crate) fn pid_on_screen_windows_any_layer(pid: i32) -> Vec<WindowInfo> {
    enumerate_windows(
        kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        Some(pid),
        false,
    )
    .windows
}

/// Whether `pid` currently owns at least one on-screen normal window or modal
/// panel larger than 1×1 pt, matching `list_windows({"on_screen_only": true})`
/// without querying Spaces or normalizing stacking order.
pub(crate) fn pid_has_on_screen_window(pid: i32) -> bool {
    let windows = on_screen_descriptions_shared();
    has_listed_on_screen_window(&windows, pid)
}

fn has_listed_on_screen_window(windows: &[WindowDescription], pid: i32) -> bool {
    windows.iter().any(|window| {
        window.pid == pid
            && window.is_on_screen
            && LayerFilter::ZeroAndModalPanels.admits(window)
            && window.bounds.width > 1.0
            && window.bounds.height > 1.0
    })
}

/// The popup or menu of `pid` drawn over `target` at screen point `(x, y)`,
/// if one is.
///
/// A background pointer event is routed to `target` by window number, so it
/// lands on `target` even where another window covers the point. For another
/// app's window, or a titled sibling window, that is the point of background
/// input. A popup or menu of the same app is different: the user sees it on
/// top (Chrome's omnibox dropdown, a context menu), and the click goes to the
/// window underneath it instead (issue #4242). Such a surface is untitled or
/// above the normal window layer.
/// Outcome of [`same_app_surface_over_targeted`], which walks interactive
/// windows at `(x, y)` via SkyLight hit-testing before resorting to a full
/// `CGWindowListCopyWindowInfo` scan.
#[derive(Debug, Clone)]
pub(crate) enum TargetedPopupCheck {
    Clear,
    Covered(WindowDescription),
    FallbackRequired,
}

const MAX_POPUP_HIT_DEPTH: usize = 16;

/// Check whether an interactive same-app popup or menu sits above `target` at
/// `(x, y)` using `SLSFindWindowAndOwner` and targeted `describe_window` only
/// for intervening windows above `target`. Returns
/// [`TargetedPopupCheck::FallbackRequired`] whenever hit-testing is
/// unavailable, repeats an id, hits the depth cap, or fails to reach `target`,
/// so callers fail closed to [`same_app_surface_over_in`] over a full scan.
pub(crate) fn same_app_surface_over_targeted(
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> TargetedPopupCheck {
    same_app_surface_over_targeted_with(
        pid,
        target,
        x,
        y,
        crate::session::has_graphic_access(),
        |below| crate::input::skylight::window_at_point_below(x, y, below),
        crate::cursor::overlay::is_overlay_window,
        describe_window,
    )
}

#[allow(clippy::too_many_arguments)]
fn same_app_surface_over_targeted_with(
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
    has_graphic_access: bool,
    mut hit_below: impl FnMut(u32) -> Option<u32>,
    is_overlay: impl Fn(u32) -> bool,
    mut describe: impl FnMut(u32) -> Option<WindowDescription>,
) -> TargetedPopupCheck {
    if !has_graphic_access || !x.is_finite() || !y.is_finite() || target == kCGNullWindowID {
        return TargetedPopupCheck::FallbackRequired;
    }
    let mut seen = [kCGNullWindowID; MAX_POPUP_HIT_DEPTH];
    let mut below = kCGNullWindowID;
    for depth in 0..MAX_POPUP_HIT_DEPTH {
        let Some(hit) = hit_below(below).filter(|&id| id != kCGNullWindowID) else {
            return TargetedPopupCheck::FallbackRequired;
        };
        if seen[..depth].contains(&hit) {
            return TargetedPopupCheck::FallbackRequired;
        }
        seen[depth] = hit;
        if hit == target {
            return TargetedPopupCheck::Clear;
        }
        if is_overlay(hit) {
            below = hit;
            continue;
        }
        let Some(desc) = describe(hit) else {
            return TargetedPopupCheck::FallbackRequired;
        };
        if popup_candidate_at(&desc, pid, x, y) {
            return TargetedPopupCheck::Covered(desc);
        }
        below = hit;
    }
    TargetedPopupCheck::FallbackRequired
}

/// [`same_app_surface_over_in`] resolves the popup or menu of `pid` drawn over
/// `target` at screen point `(x, y)` from an already-captured front-to-back
/// on-screen window list.
pub(crate) fn same_app_surface_over_in(
    windows: &[WindowDescription],
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> Option<WindowDescription> {
    let probe = PopupProbe {
        pid,
        target,
        x,
        y,
        has_graphic_access: crate::session::has_graphic_access(),
    };
    resolve_surface_over(
        windows,
        probe,
        || appkit_mouse_hit(windows, pid, target, x, y),
        |below| crate::input::skylight::window_at_point_below(x, y, below),
    )
}

#[derive(Clone, Copy)]
struct PopupProbe {
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
    has_graphic_access: bool,
}

#[derive(Clone, Copy)]
struct HitProbe {
    target: u32,
    has_graphic_access: bool,
}

#[derive(Clone, Copy)]
struct CoverProbe {
    target: u32,
    x: f64,
    y: f64,
    own_pid: i32,
    has_graphic_access: bool,
}

/// Confirm whether a geometric candidate above `target` actually receives a
/// mouse hit, preferring AppKit's public hit-test when available, falling back
/// to SkyLight's thread-safe hit-test when AppKit cannot run (e.g. no `NSApp`
/// or no pumped main queue), and failing closed to `fallback` whenever
/// hit-testing cannot confirm pass-through.
fn resolve_hit_over(
    windows: &[WindowDescription],
    probe: HitProbe,
    fallback: WindowDescription,
    matches: impl Fn(&WindowDescription) -> bool,
    run_appkit: impl FnOnce() -> Option<Option<WindowDescription>>,
    mut skylight_hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<WindowDescription> {
    if !probe.has_graphic_access {
        return Some(fallback);
    }
    let hit = match run_appkit() {
        Some(result) => result,
        None => {
            mouse_hit_matching(windows, probe.target, matches, &mut skylight_hit_below).cloned()
        }
    }
    .unwrap_or(fallback);
    (hit.window_id != probe.target).then_some(hit)
}

/// Resolve [`same_app_surface_over`] against a snapshot, preferring AppKit's
/// public mouse hit-test when available, falling back to SkyLight's
/// thread-safe hit-test when AppKit cannot run (e.g. no `NSApp` or no pumped
/// main queue), and failing closed to the geometric popup candidate whenever
/// hit-testing cannot confirm pass-through.
fn resolve_surface_over(
    windows: &[WindowDescription],
    probe: PopupProbe,
    run_appkit: impl FnOnce() -> Option<Option<WindowDescription>>,
    skylight_hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<WindowDescription> {
    let fallback = surface_over_in(windows, probe.pid, probe.target, probe.x, probe.y)?;
    resolve_hit_over(
        windows,
        HitProbe {
            target: probe.target,
            has_graphic_access: probe.has_graphic_access,
        },
        fallback,
        |window| popup_candidate_at(window, probe.pid, probe.x, probe.y),
        run_appkit,
        skylight_hit_below,
    )
}

/// Run AppKit's `windowNumberAtPoint:belowWindowWithWindowNumber:` only when
/// `NSApp` is initialized (it returns 0 otherwise) and the main thread can
/// execute it without stalling on an unpumped queue.
///
/// Returns `None` when AppKit was skipped or timed out, and `Some(result)`
/// when AppKit actually executed.
fn appkit_mouse_hit(
    windows: &[WindowDescription],
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> Option<Option<WindowDescription>> {
    appkit_mouse_hit_matching(windows, target, x, y, move |window| {
        popup_candidate_at(window, pid, x, y)
    })
}

fn appkit_mouse_hit_matching(
    windows: &[WindowDescription],
    target: u32,
    x: f64,
    y: f64,
    matches: impl Fn(&WindowDescription) -> bool + Send + 'static,
) -> Option<Option<WindowDescription>> {
    if !crate::ax::main_thread::can_run_appkit_on_main_thread() {
        return None;
    }
    if let Some(mtm) = objc2_foundation::MainThreadMarker::new() {
        return Some(appkit_mouse_hit_on_main(
            windows, target, x, y, mtm, &matches,
        ));
    }
    let Some(at) = windows.iter().position(|window| window.window_id == target) else {
        return Some(None);
    };
    let snapshot = windows[..=at].to_vec();
    // The selector runs in the driver process, regardless of the hit window's owner.
    crate::ax::main_thread::run_ax_mutation(
        std::process::id() as i32,
        std::time::Duration::from_millis(100),
        move || {
            let mtm = objc2_foundation::MainThreadMarker::new()?;
            appkit_mouse_hit_on_main(&snapshot, target, x, y, mtm, &matches)
        },
    )
    .ok()
}

fn appkit_mouse_hit_on_main(
    windows: &[WindowDescription],
    target: u32,
    x: f64,
    y: f64,
    mtm: objc2_foundation::MainThreadMarker,
    matches: impl Fn(&WindowDescription) -> bool,
) -> Option<WindowDescription> {
    use core_graphics::display::CGDisplay;
    use objc2_app_kit::NSWindow;
    use objc2_foundation::NSPoint;

    let height = CGDisplay::main().bounds().size.height;
    if !height.is_finite() || height <= 0.0 {
        return None;
    }
    // Both coordinate spaces use global points, with opposite y axes.
    let point = NSPoint::new(x, height - y);
    mouse_hit_matching(windows, target, matches, |below| {
        // SAFETY: the marker proves this runs on the AppKit main thread.
        let number = unsafe {
            NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(point, below as isize, mtm)
        };
        u32::try_from(number)
            .ok()
            .filter(|&id| id != kCGNullWindowID)
    })
    .cloned()
}

/// Request-scoped, lazily captured front-to-back snapshot of every on-screen
/// window (`kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements`).
///
/// Shared across strictly contiguous pre-action checks inside a single tool
/// invocation so each check avoids repeating `CGWindowListCopyWindowInfo`.
/// Never stored across calls or reused after any sleep, activation, or input
/// dispatch.
#[derive(Clone, Default)]
pub(crate) struct OnScreenWindows {
    windows: Option<std::sync::Arc<[WindowDescription]>>,
    captured_at: Option<(u64, u64)>,
}

impl OnScreenWindows {
    /// Wrap an on-screen window list together with the `(windows_epoch, epoch)`
    /// snapshot observed immediately before it was captured.
    #[cfg(test)]
    pub(crate) fn from_captured(windows: Vec<WindowDescription>, captured_at: (u64, u64)) -> Self {
        Self {
            windows: Some(std::sync::Arc::from(windows.into_boxed_slice())),
            captured_at: Some(captured_at),
        }
    }

    /// Return the captured slice without querying WindowServer.
    pub(crate) fn as_deref(&self) -> Option<&[WindowDescription]> {
        self.windows.as_deref()
    }

    /// Return the captured slice, invoking `capture` once if empty.
    pub(crate) fn get_or_capture_with(
        &mut self,
        capture: impl FnOnce() -> Vec<WindowDescription>,
    ) -> &[WindowDescription] {
        self.windows
            .get_or_insert_with(|| std::sync::Arc::from(capture().into_boxed_slice()))
    }

    /// Return the captured slice, querying WindowServer once if empty and
    /// stamping it with the `(windows_epoch, epoch)` snapshot read immediately
    /// beforehand.
    pub(crate) fn get_or_capture(&mut self) -> &[WindowDescription] {
        if self.windows.is_none() {
            let snap = cua_driver_core::desktop_state::desktop().snapshot();
            self.windows = Some(on_screen_descriptions_shared());
            self.captured_at = Some((snap.windows_epoch, snap.epoch));
        }
        self.windows.as_deref().unwrap_or(&[])
    }

    /// Discard the captured snapshot when either `(windows_epoch, epoch)` has
    /// changed since it was captured or when no epoch stamp was recorded.
    pub(crate) fn clear_if_stale(&mut self, current: (u64, u64)) {
        if self.captured_at != Some(current) {
            self.clear();
        }
    }

    /// Discard any captured snapshot before a sleeping or mutating step.
    pub(crate) fn clear(&mut self) {
        self.windows = None;
        self.captured_at = None;
    }
}

/// Request-scoped WindowServer snapshot shared across strictly contiguous
/// pre-action checks in a single tool call (`px_frame`, background exact-target
/// gating, popup occlusion, `KEY_FOCUS`, `BackgroundPixelFocus`, and
/// `WindowChangeDetector`).
///
/// Captures `describe_window(wid)`, `front_process_pid()`, and lazily
/// `on_screen_descriptions()` at most once per action, and clears them only
/// across a genuinely sleeping or mutating step (such as AX dispatch,
/// `activate_without_raise`, or a key-window prime).
/// Observer-verified validity stamp for an intra-request `AXFocusedUIElement`
/// probe, requiring an attached `AXObserver` for `pid` with
/// `AXFocusedUIElementChanged` registered and unchanged epochs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FocusedElementStamp {
    pub(crate) pid: u32,
    pub(crate) observer_generation: u64,
    pub(crate) epoch: u64,
    pub(crate) focus_epoch: u64,
}

impl FocusedElementStamp {
    pub(crate) fn matches(
        self,
        pid: i32,
        connected: bool,
        epoch: u64,
        observer_state: Option<(u64, u64)>,
    ) -> bool {
        let Some((observer_generation, focus_epoch)) = observer_state else {
            return false;
        };
        connected
            && u32::try_from(pid).ok() == Some(self.pid)
            && self.epoch == epoch
            && self.observer_generation == observer_generation
            && self.focus_epoch == focus_epoch
    }
}

#[derive(Clone, Default)]
pub(crate) struct ActionWindowSnapshot {
    descriptions: std::collections::HashMap<u32, Option<WindowDescription>>,
    front_process: Option<Option<i32>>,
    on_screen: OnScreenWindows,
    focused_window: Option<(crate::ax::exact_target::AxWindowId, u64)>,
    /// `(window_id, in_target_window, element_window, stamp)` captured from a
    /// single `AXFocusedUIElement` probe while `DesktopState` was connected and
    /// `AXFocusedUIElementChanged` was actively observed for the target pid.
    focused_element: Option<(
        u32,
        Option<crate::ax::bindings::Ax>,
        Option<u32>,
        FocusedElementStamp,
    )>,
}

impl ActionWindowSnapshot {
    /// Seed a freshly fetched `WindowDescription` into this request's snapshot.
    pub(crate) fn seed_window_description(&mut self, description: WindowDescription) {
        self.descriptions
            .insert(description.window_id, Some(description));
    }

    /// Return a previously cached description for `window_id` without issuing
    /// WindowServer IPC.
    pub(crate) fn cached_window_description(&self, window_id: u32) -> Option<&WindowDescription> {
        if let Some(cached) = self.descriptions.get(&window_id) {
            return cached.as_ref();
        }
        self.on_screen
            .as_deref()?
            .iter()
            .find(|w| w.window_id == window_id && w.layer >= 0)
    }

    /// Look up `window_id`, reusing any cached entry or already-captured
    /// on-screen layer >= 0 description, otherwise calling `fetch` once.
    #[cfg(test)]
    pub(crate) fn window_description_with(
        &mut self,
        window_id: u32,
        fetch: impl FnOnce(u32) -> Option<WindowDescription>,
    ) -> Option<WindowDescription> {
        if let Some(cached) = self.descriptions.get(&window_id) {
            return cached.clone();
        }
        if let Some(found) = self
            .on_screen
            .as_deref()
            .and_then(|list| {
                list.iter()
                    .find(|w| w.window_id == window_id && w.layer >= 0)
            })
            .cloned()
        {
            self.descriptions.insert(window_id, Some(found.clone()));
            return Some(found);
        }
        let fetched = fetch(window_id);
        self.descriptions.insert(window_id, fetched.clone());
        fetched
    }

    /// Return the cached `front_process_pid()` result without issuing IPC
    /// (`None` if not yet read; `Some(pid)` once read, even if `pid` was `None`).
    pub(crate) fn cached_front_process_pid(&self) -> Option<Option<i32>> {
        self.front_process
    }

    /// Read the frontmost process pid at most once per snapshot.
    pub(crate) fn front_process_pid_with(
        &mut self,
        fetch: impl FnOnce() -> Option<i32>,
    ) -> Option<i32> {
        *self.front_process.get_or_insert_with(fetch)
    }

    /// Return the prior frontmost pid for background focus restoration (honoring
    /// `DesktopMode::foreground()`), caching the read for downstream guards.
    pub(crate) fn prior_front(&mut self) -> Option<i32> {
        cua_driver_core::desktop_state::DesktopMode::prior(|| {
            self.front_process_pid_with(crate::apps::frontmost_pid)
        })
    }

    /// Seed a pre-captured `OnScreenWindows` snapshot into this request.
    pub(crate) fn seed_on_screen(&mut self, on_screen: OnScreenWindows) {
        self.on_screen = on_screen;
    }

    /// Discard the cached on-screen window list if either `windows_epoch` or
    /// `epoch` has advanced since it was captured.
    pub(crate) fn invalidate_on_screen_if_epoch_changed(&mut self) {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        self.on_screen
            .clear_if_stale((snap.windows_epoch, snap.epoch));
    }

    /// Seed the target application's `AXFocusedWindow` observed at `epoch`.
    pub(crate) fn seed_focused_window(
        &mut self,
        focused: Option<crate::ax::exact_target::AxWindowId>,
        epoch: u64,
    ) {
        self.focused_window = focused.map(|window| (window, epoch));
    }

    /// Return the cached `AXFocusedWindow` when the desktop observer is
    /// connected and `epoch` has not advanced since it was observed.
    pub(crate) fn cached_focused_window(&self) -> Option<crate::ax::exact_target::AxWindowId> {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        self.cached_focused_window_at(snap.connected, snap.epoch)
    }

    /// Like [`Self::cached_focused_window`], returning the `DesktopState::epoch`
    /// it was observed at so blocking callers can re-validate it after hopping
    /// onto a worker thread.
    pub(crate) fn cached_focused_window_with_epoch(
        &self,
    ) -> Option<(crate::ax::exact_target::AxWindowId, u64)> {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        self.cached_focused_window_at(snap.connected, snap.epoch)
            .map(|window| (window, snap.epoch))
    }

    pub(crate) fn cached_focused_window_at(
        &self,
        connected: bool,
        epoch: u64,
    ) -> Option<crate::ax::exact_target::AxWindowId> {
        connected
            .then_some(self.focused_window)
            .flatten()
            .and_then(|(window, at)| (at == epoch).then_some(window))
    }

    /// Seed a focused-element probe for `window_id` observed under `stamp`.
    pub(crate) fn seed_focused_element(
        &mut self,
        window_id: u32,
        in_target_window: Option<crate::ax::bindings::Ax>,
        element_window: Option<u32>,
        stamp: FocusedElementStamp,
    ) {
        self.focused_element = Some((window_id, in_target_window, element_window, stamp));
    }

    /// Return the cached `(element_window, stamp)` probed for `window_id` when
    /// the desktop observer is connected and `pid`'s `AXFocusedUIElementChanged`
    /// observer state matches `stamp`.
    pub(crate) fn cached_focused_element_window_with_stamp(
        &self,
        pid: i32,
        window_id: u32,
    ) -> Option<(Option<u32>, FocusedElementStamp)> {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        let obs = u32::try_from(pid)
            .ok()
            .and_then(crate::events::active_focused_element_observer_state);
        self.cached_focused_element_window_at(pid, window_id, snap.connected, snap.epoch, obs)
    }

    pub(crate) fn cached_focused_element_window_at(
        &self,
        pid: i32,
        window_id: u32,
        connected: bool,
        epoch: u64,
        observer_state: Option<(u64, u64)>,
    ) -> Option<(Option<u32>, FocusedElementStamp)> {
        let (wid, _, element_window, stamp) = self.focused_element.as_ref()?;
        (*wid == window_id && stamp.matches(pid, connected, epoch, observer_state))
            .then_some((*element_window, *stamp))
    }

    /// Return the cached `(in_target_window, stamp)` probed for `window_id`
    /// when the desktop observer is connected and `pid`'s
    /// `AXFocusedUIElementChanged` observer state matches `stamp`.
    pub(crate) fn cached_focused_element_in_window_with_stamp(
        &self,
        pid: i32,
        window_id: u32,
    ) -> Option<(Option<crate::ax::bindings::Ax>, FocusedElementStamp)> {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        let obs = u32::try_from(pid)
            .ok()
            .and_then(crate::events::active_focused_element_observer_state);
        let (wid, element, _, stamp) = self.focused_element.as_ref()?;
        (*wid == window_id && stamp.matches(pid, snap.connected, snap.epoch, obs))
            .then(|| (element.clone(), *stamp))
    }

    /// Borrow the request-scoped lazy on-screen window list.
    pub(crate) fn on_screen(&self) -> &OnScreenWindows {
        &self.on_screen
    }

    /// Mutably borrow the request-scoped lazy on-screen window list.
    pub(crate) fn on_screen_mut(&mut self) -> &mut OnScreenWindows {
        &mut self.on_screen
    }

    /// Discard cached focus, frontmost, sole-window, and on-screen list state
    /// after a key-scope prime or activation, keeping already-fetched window
    /// geometry (`descriptions`) for downstream cursor placement.
    pub(crate) fn clear_focus_after_scope_mutation(&mut self) {
        self.front_process = None;
        self.on_screen.clear();
        self.focused_window = None;
        self.focused_element = None;
    }

    /// Discard cached state after a sleeping or mutating step (AX mutation,
    /// focus-without-raise activation, key-scope record post, or retry pause).
    pub(crate) fn invalidate_after_mutation(&mut self) {
        self.descriptions.clear();
        self.front_process = None;
        self.on_screen.clear();
        self.focused_window = None;
        self.focused_element = None;
    }
}

type OnScreenFlightSlot<K, T> = Mutex<Option<Arc<OnScreenFlight<K, T>>>>;

struct OnScreenFlight<K, T> {
    fence_key: K,
    /// `None` while running, `Some(Some(val))` on success, `Some(None)` if the
    /// leader panicked so waiters retry and elect a new leader.
    result: Mutex<Option<Option<T>>>,
    done: Condvar,
}

fn run_on_screen_single_flight<K, T>(
    slot: &OnScreenFlightSlot<K, T>,
    mut current_fence: impl FnMut() -> K,
    mut fetch: impl FnMut() -> T,
) -> T
where
    K: Copy + Eq,
    T: Clone,
{
    struct PanicCleanup<'a, K, T> {
        slot: &'a OnScreenFlightSlot<K, T>,
        flight: Arc<OnScreenFlight<K, T>>,
        completed: bool,
    }
    impl<K, T> Drop for PanicCleanup<'_, K, T> {
        fn drop(&mut self) {
            if self.completed {
                return;
            }
            {
                let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
                if guard
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
                {
                    *guard = None;
                }
            }
            let mut res = self.flight.result.lock().unwrap_or_else(|e| e.into_inner());
            if res.is_none() {
                *res = Some(None);
            }
            self.flight.done.notify_all();
        }
    }

    loop {
        let fence_key = current_fence();
        let (flight, is_leader) = {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.as_ref().filter(|f| f.fence_key == fence_key) {
                (Arc::clone(existing), false)
            } else {
                let created = Arc::new(OnScreenFlight {
                    fence_key,
                    result: Mutex::new(None),
                    done: Condvar::new(),
                });
                *guard = Some(Arc::clone(&created));
                (created, true)
            }
        };
        if is_leader {
            let mut cleanup = PanicCleanup {
                slot,
                flight: Arc::clone(&flight),
                completed: false,
            };
            let value = fetch();
            {
                let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
                if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &flight)) {
                    *guard = None;
                }
            }
            {
                let mut res = flight.result.lock().unwrap_or_else(|e| e.into_inner());
                *res = Some(Some(value.clone()));
            }
            cleanup.completed = true;
            flight.done.notify_all();
            return value;
        }
        let mut res = flight.result.lock().unwrap_or_else(|e| e.into_inner());
        while res.is_none() {
            res = flight.done.wait(res).unwrap_or_else(|e| e.into_inner());
        }
        if let Some(Some(value)) = res.as_ref() {
            return value.clone();
        }
    }
}

#[derive(Clone)]
struct OnScreenSnapshot {
    descriptions: Arc<[WindowDescription]>,
    cache_fence: WindowCacheFence,
    windows_epoch: u64,
    connected: bool,
    is_null: bool,
}

static ON_SCREEN_FLIGHT: OnScreenFlightSlot<(u64, u64, u64), OnScreenSnapshot> = Mutex::new(None);

fn on_screen_fence_key() -> (u64, u64, u64) {
    let (all_gen, win_seq) = {
        let cache = lock_window_description_cache();
        (cache.all_generation, cache.window_event_seq)
    };
    let windows_epoch = cua_driver_core::desktop_state::desktop()
        .snapshot()
        .windows_epoch;
    (all_gen, win_seq, windows_epoch)
}

fn on_screen_descriptions_shared_inner() -> OnScreenSnapshot {
    ensure_window_description_observers();
    run_on_screen_single_flight(&ON_SCREEN_FLIGHT, on_screen_fence_key, || {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        let cache_fence = window_description_cache_fence();
        match descriptions_raw(ON_SCREEN_EXCL_DESKTOP, Some(cache_fence)) {
            Some(parsed) => OnScreenSnapshot {
                descriptions: Arc::from(parsed.into_boxed_slice()),
                cache_fence,
                windows_epoch: snap.windows_epoch,
                connected: snap.connected,
                is_null: false,
            },
            None => OnScreenSnapshot {
                descriptions: Arc::from([]),
                cache_fence,
                windows_epoch: snap.windows_epoch,
                connected: snap.connected,
                is_null: true,
            },
        }
    })
}

/// Every on-screen window, front to back, coalescing strictly concurrent
/// callers that share the same `(all_generation, window_event_seq,
/// windows_epoch)` fence (0-TTL: nothing is kept after the flight finishes, and
/// any invalidation starts a fresh flight).
pub(crate) fn on_screen_descriptions_shared() -> Arc<[WindowDescription]> {
    on_screen_descriptions_shared_inner().descriptions
}

/// Like [`on_screen_descriptions_shared`], returning `None` when
/// `CGWindowListCopyWindowInfo` returned null so callers that gate AX scans on
/// WindowServer visibility fail closed instead of treating a null reply as an
/// empty window list.
pub(crate) fn on_screen_descriptions_checked() -> Option<Arc<[WindowDescription]>> {
    let snapshot = on_screen_descriptions_shared_inner();
    (!snapshot.is_null).then_some(snapshot.descriptions)
}

/// Every on-screen window, front to back, as WindowServer describes it.
pub(crate) fn on_screen_descriptions() -> Vec<WindowDescription> {
    on_screen_descriptions_shared().to_vec()
}

/// Frontmost on-screen layer-0 window id of `pid` from a front-to-back
/// on-screen description list.
pub(crate) fn frontmost_visible_layer0_window_id(
    windows: &[WindowDescription],
    pid: i32,
) -> Option<u32> {
    windows
        .iter()
        .find(|w| w.pid == pid && w.layer == 0 && w.is_on_screen)
        .map(|w| w.window_id)
}

/// Every window `options` selects, as WindowServer describes it.
fn descriptions(options: u32) -> Vec<WindowDescription> {
    let cache_fence = (options & kCGWindowListExcludeDesktopElements != 0).then(|| {
        ensure_window_description_observers();
        window_description_cache_fence()
    });
    descriptions_raw(options, cache_fence).unwrap_or_default()
}

fn descriptions_raw(
    options: u32,
    cache_fence: Option<WindowCacheFence>,
) -> Option<Vec<WindowDescription>> {
    use core_foundation::{
        array::CFArray,
        base::{CFTypeRef, TCFType},
    };
    #[cfg(test)]
    THREAD_FULL_WINDOW_LIST_CALLS.with(|c| c.set(c.get() + 1));
    let raw_ref = unsafe { CGWindowListCopyWindowInfo(options, kCGNullWindowID) };
    if raw_ref.is_null() {
        return None;
    }
    let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw_ref as _) };
    let parsed: Vec<WindowDescription> = raw
        .iter()
        .filter_map(|item| parse_description(*item))
        .collect();
    if let Some(fence) = cache_fence {
        let track_full_snapshot = options == kCGWindowListExcludeDesktopElements
            && lock_window_description_cache().len_raw() > 0;
        let (batch, full_snapshot_ids) = collect_description_cache_batch(
            &parsed,
            track_full_snapshot,
            WINDOW_DESCRIPTION_CACHE_CAPACITY,
        );
        if !batch.is_empty() || full_snapshot_ids.is_some() {
            record_window_descriptions(batch, fence, full_snapshot_ids.as_ref());
        }
    }
    Some(parsed)
}

fn collect_description_cache_batch(
    parsed: &[WindowDescription],
    track_full_snapshot: bool,
    capacity: usize,
) -> (
    Vec<WindowDescription>,
    Option<std::collections::HashSet<u32>>,
) {
    let mut full_snapshot_ids =
        track_full_snapshot.then(|| std::collections::HashSet::with_capacity(parsed.len()));
    let mut cache_on_screen = Vec::new();
    let mut cache_off_screen = Vec::new();
    for description in parsed {
        accumulate_cache_candidate(
            description,
            LayerFilter::ZeroAndModalPanels.admits(description),
            full_snapshot_ids.as_mut(),
            &mut cache_on_screen,
            &mut cache_off_screen,
            capacity,
        );
    }
    cache_on_screen.extend(cache_off_screen);
    (cache_on_screen, full_snapshot_ids)
}

/// The first geometric popup candidate in a front-to-back on-screen window list.
fn surface_over_in(
    windows: &[WindowDescription],
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> Option<WindowDescription> {
    let above = windows
        .iter()
        .position(|window| window.window_id == target)?;
    windows[..above]
        .iter()
        .find(|window| popup_candidate_at(window, pid, x, y))
        .cloned()
}

fn popup_candidate_at(window: &WindowDescription, pid: i32, x: f64, y: f64) -> bool {
    let b = &window.bounds;
    window.pid == pid
        && window.is_on_screen
        && window.alpha > 0.0
        && (window.layer != 0 || window.title.trim().is_empty())
        && b.width >= 2.0
        && b.height >= 2.0
        && x >= b.x
        && x < b.x + b.width
        && y >= b.y
        && y < b.y + b.height
}

/// Confirm `target` or a window matching `matches` using mouse hits in the
/// snapshot's front-to-back z-order.
fn mouse_hit_matching(
    windows: &[WindowDescription],
    target: u32,
    matches: impl Fn(&WindowDescription) -> bool,
    mut hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<&WindowDescription> {
    let at = windows
        .iter()
        .position(|window| window.window_id == target)?;
    let mut remaining = windows[..=at].iter();
    let mut below = kCGNullWindowID;
    loop {
        let hit = hit_below(below)?;
        let window = remaining.find(|window| window.window_id == hit)?;
        if hit == target || matches(window) {
            return Some(window);
        }
        // Keep searching below windows that are ignored for this check.
        below = hit;
    }
}

/// Confirm a popup or the target using mouse hits in the snapshot's z-order.
#[cfg(test)]
fn mouse_hit_in(
    windows: &[WindowDescription],
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
    hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<&WindowDescription> {
    mouse_hit_matching(
        windows,
        target,
        |window| popup_candidate_at(window, pid, x, y),
        hit_below,
    )
}

fn bounds_contain_point(bounds: &WindowBounds, x: f64, y: f64) -> bool {
    x.is_finite()
        && y.is_finite()
        && x >= bounds.x
        && x < bounds.x + bounds.width
        && y >= bounds.y
        && y < bounds.y + bounds.height
}

fn is_visible_other_window(window: &WindowDescription, own_pid: i32) -> bool {
    window.pid != own_pid && window.is_on_screen && window.alpha > 0.0
}

/// The frontmost visible window of another process at a point, from a
/// front-to-back list.
fn topmost_in(windows: &[WindowDescription], x: f64, y: f64, own_pid: i32) -> Option<u32> {
    windows
        .iter()
        .filter(|window| is_visible_other_window(window, own_pid))
        .find(|window| bounds_contain_point(&window.bounds, x, y))
        .map(|window| window.window_id)
}

/// Whether `target` is uncovered at screen point `(x, y)`.
///
/// Considers visible, non-driver windows in front of `target` on every layer
/// (including floating palettes, modal panels, alerts, and popup menus), and
/// uses AppKit/SkyLight mouse hit-testing to ignore click-through surfaces such
/// as screen dimmers and notification overlays. Fails closed when `target` is
/// missing, `(x, y)` is outside `target`'s bounds, or hit-testing cannot
/// confirm pass-through.
pub(crate) fn window_covering(target: u32, x: f64, y: f64) -> Cover {
    let windows = on_screen_descriptions();
    let own_pid = std::process::id() as i32;
    let probe = CoverProbe {
        target,
        x,
        y,
        own_pid,
        has_graphic_access: crate::session::has_graphic_access(),
    };
    covering_in(
        &windows,
        probe,
        || {
            appkit_mouse_hit_matching(&windows, target, x, y, move |window| {
                is_visible_other_window(window, own_pid)
            })
        },
        |below| crate::input::skylight::window_at_point_below(x, y, below),
    )
}

/// [`window_covering`] over a front-to-back on-screen window list.
fn covering_in(
    windows: &[WindowDescription],
    probe: CoverProbe,
    run_appkit: impl FnOnce() -> Option<Option<WindowDescription>>,
    skylight_hit_below: impl FnMut(u32) -> Option<u32>,
) -> Cover {
    let Some(at) = windows
        .iter()
        .position(|window| window.window_id == probe.target && window.is_on_screen)
    else {
        return Cover::TargetMissing;
    };
    if !bounds_contain_point(&windows[at].bounds, probe.x, probe.y) {
        return Cover::PointOutsideTarget;
    }
    let Some(front) = topmost_in(&windows[..at], probe.x, probe.y, probe.own_pid) else {
        return Cover::Uncovered;
    };
    let fallback = windows[..at]
        .iter()
        .find(|window| window.window_id == front)
        .expect("topmost_in returned an id from windows[..at]")
        .clone();
    match resolve_hit_over(
        &windows[..=at],
        HitProbe {
            target: probe.target,
            has_graphic_access: probe.has_graphic_access,
        },
        fallback,
        |window| is_visible_other_window(window, probe.own_pid),
        run_appkit,
        skylight_hit_below,
    ) {
        Some(cover) => Cover::Covered(Window {
            pid: cover.pid as u32,
            id: u64::from(cover.window_id),
        }),
        None => Cover::Uncovered,
    }
}

/// AppKit's theme-widget XPC service. While something holds a window-sharing
/// capture on an app, macOS attaches a small indicator window to that app,
/// and this service draws the indicator's only control in its own window on
/// top of it.
const THEME_WIDGET_SERVICE_PATH: &str = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/ThemeWidgetControlViewService.xpc/Contents/MacOS/ThemeWidgetControlViewService";

/// The size class of the window-sharing indicator, in points (66 x 20
/// measured on macOS 26). The theme-widget service also hosts controls
/// inside full-size app windows, which this keeps unclassified.
const INDICATOR_WIDTH: std::ops::RangeInclusive<f64> = 32.0..=200.0;
const INDICATOR_HEIGHT: std::ops::RangeInclusive<f64> = 12.0..=40.0;

/// Ids of the window-sharing indicators, on screen or retained off screen
/// (issue #3909).
///
/// WindowServer describes an indicator exactly like an ordinary layer-0
/// window owned by the captured app. What sets it apart: it is
/// indicator-sized, and a window of AppKit's theme-widget service lies inside
/// its bounds. Every window is described, whatever `list_windows` was asked
/// to filter, because the service's window belongs to another process.
pub(crate) fn window_sharing_indicator_ids() -> std::collections::HashSet<u32> {
    window_sharing_indicator_ids_with(any_theme_widget_service_for_current_user, || {
        descriptions(kCGWindowListExcludeDesktopElements)
    })
}

const XPC_PROXY_PATH: &str = "/usr/libexec/xpcproxy";

fn classify_theme_widget_service_path(path: &str) -> Option<bool> {
    // XPC helpers spawned through `xpcproxy` retain the same PID and start
    // stamp across `POSIX_SPAWN_SETEXEC`, so treat `xpcproxy` as inconclusive
    // and never cache it as a negative result.
    if path == XPC_PROXY_PATH || path.ends_with("/xpcproxy") {
        return None;
    }
    Some(path == THEME_WIDGET_SERVICE_PATH)
}

/// Bounded `(pid, start_stamp)` cache for `ThemeWidgetControlViewService`
/// classification, reusing `PanelServiceCache` (`MAX_PANEL_SERVICE_CACHE_ENTRIES`
/// = 2048, `PANEL_SERVICE_CACHE_TTL` = 60 s) so full-UID scans do not thrash
/// and negative entries expire cleanly.
fn theme_widget_service_cache() -> &'static Mutex<PanelServiceCache> {
    static CACHE: OnceLock<Mutex<PanelServiceCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PanelServiceCache::new()))
}

fn is_theme_widget_service_with(
    cache: &Mutex<PanelServiceCache>,
    pid: i32,
    now: Instant,
    read_stamp: impl Fn(i32) -> Option<ProcessStartStamp>,
    executable_path: impl FnOnce(i32) -> Option<String>,
) -> bool {
    if pid <= 0 {
        return false;
    }
    let Some(stamp) = read_stamp(pid) else {
        return executable_path(pid)
            .as_deref()
            .and_then(classify_theme_widget_service_path)
            .unwrap_or(false);
    };
    if let Some(hit) = cache
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .lookup(pid, stamp, now)
    {
        return hit;
    }
    let Some(is_service) = executable_path(pid)
        .as_deref()
        .and_then(classify_theme_widget_service_path)
    else {
        return false;
    };
    // Re-read the start stamp after probing so PID reuse during `proc_pidpath`
    // cannot poison the cache for the replacement process.
    if read_stamp(pid) == Some(stamp) {
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remember(pid, stamp, is_service, now);
    }
    is_service
}

fn is_theme_widget_service(pid: i32) -> bool {
    is_theme_widget_service_with(
        theme_widget_service_cache(),
        pid,
        Instant::now(),
        crate::ax::enablement::process_start_stamp,
        executable_for_pid,
    )
}

fn any_theme_widget_service_in(
    pids: Option<Vec<i32>>,
    is_service: impl FnMut(i32) -> bool,
) -> bool {
    match pids {
        Some(pids) => pids.into_iter().any(is_service),
        // Fail closed to the full WindowServer window-list check when `proc_listpids` fails.
        None => true,
    }
}

fn any_theme_widget_service_for_current_user() -> bool {
    any_theme_widget_service_in(current_user_pids(), is_theme_widget_service)
}

fn window_sharing_indicator_ids_with(
    any_service: impl FnOnce() -> bool,
    fetch_descriptions: impl FnOnce() -> Vec<WindowDescription>,
) -> std::collections::HashSet<u32> {
    if !any_service() {
        return std::collections::HashSet::new();
    }
    window_sharing_indicator_ids_in(&fetch_descriptions())
}

/// [`window_sharing_indicator_ids`] over an already-fetched unfiltered
/// `kCGWindowListExcludeDesktopElements` snapshot (every layer and owner,
/// including off-screen windows) or an unfiltered on-screen snapshot.
pub(crate) fn window_sharing_indicator_ids_in(
    windows: &[WindowDescription],
) -> std::collections::HashSet<u32> {
    sharing_indicators_in(windows, is_theme_widget_service)
}

/// [`window_sharing_indicator_ids`] over a window list in any order: an
/// indicator-sized layer-0 window enclosing a window of the theme-widget
/// service, owned by another process. Only the owners of enclosed windows
/// are asked about.
fn sharing_indicators_in(
    windows: &[WindowDescription],
    mut is_theme_widget_service: impl FnMut(i32) -> bool,
) -> std::collections::HashSet<u32> {
    let mut service_pids = std::collections::HashMap::new();
    windows
        .iter()
        .filter(|host| indicator_shaped(host.layer, &host.bounds))
        .filter(|host| {
            windows.iter().any(|widget| {
                widget.pid != host.pid
                    && widget.window_id != host.window_id
                    && contains(&host.bounds, &widget.bounds)
                    && *service_pids
                        .entry(widget.pid)
                        .or_insert_with(|| is_theme_widget_service(widget.pid))
            })
        })
        .map(|host| host.window_id)
        .collect()
}

pub(crate) fn is_indicator_shaped(window: &WindowInfo) -> bool {
    indicator_shaped(window.layer, &window.bounds)
}

pub(crate) fn is_description_indicator_shaped(window: &WindowDescription) -> bool {
    indicator_shaped(window.layer, &window.bounds)
}

fn indicator_shaped(layer: i32, bounds: &WindowBounds) -> bool {
    layer == 0
        && INDICATOR_WIDTH.contains(&bounds.width)
        && INDICATOR_HEIGHT.contains(&bounds.height)
}

fn contains(outer: &WindowBounds, inner: &WindowBounds) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x + inner.width <= outer.x + outer.width
        && inner.y + inner.height <= outer.y + outer.height
}

/// The executable path of `pid`, as `proc_pidpath` reports it.
pub(crate) fn executable_for_pid(pid: i32) -> Option<String> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if len <= 0 {
        return None;
    }
    buffer.truncate(len as usize);
    String::from_utf8(buffer).ok()
}

pub(crate) fn prefer_layer0(windows: &mut Vec<WindowInfo>) {
    if windows.iter().any(|w| w.layer == 0) {
        windows.retain(|w| w.layer == 0);
    }
}

/// Enumerate windows on every CGWindow layer, including the accessory layers
/// (`layer != 0`) that [`all_windows`] hides.
///
/// Only used to answer "does this CGWindowID exist, and who owns it?" — the
/// question `list_windows` must NOT answer, because surfacing tooltips,
/// popovers, the Dock and every NSMenu window would swamp callers. Keeping the
/// layer filter on enumeration and off identity lookup is what lets
/// `get_window_state` tell "no such window" apart from "exists, but is not a
/// layer-0 window" (issue #2237).
#[cfg(test)]
pub(crate) fn all_windows_any_layer() -> Vec<WindowInfo> {
    enumerate_windows(
        kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        None,
        false,
    )
    .windows
}

/// `kCGModalPanelWindowLevel`: the layer of an app's alerts, open and save
/// panels and other app-modal dialogs.
pub(crate) const MODAL_PANEL_LAYER: i32 = 8;

/// Smallest edge, in points, of a layer-8 window that counts as a modal panel.
/// The system keeps invisible helpers on that layer too (UserNotificationCenter
/// holds an untitled 4×4 pt window at alpha 0 that WindowServer reports on
/// screen and frontmost); a real alert or open/save panel is far larger.
const MIN_MODAL_PANEL_EDGE_PT: f64 = 40.0;

/// Which CGWindow layers an enumeration admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerFilter {
    /// Normal application windows only.
    ZeroOnly,
    /// Normal windows and modal panels — what `list_windows` reports without
    /// a pid. A modal panel holds its app's key focus, so a caller that
    /// cannot see it cannot answer it. A layer-8 window counts only when it
    /// is visible (alpha above 0) and panel-sized; titles are not required,
    /// since alerts are often untitled.
    ZeroAndModalPanels,
    /// Every layer, accessory windows included.
    AnyLayer,
}

impl LayerFilter {
    fn admits(self, window: &WindowDescription) -> bool {
        match self {
            LayerFilter::ZeroOnly => window.layer == 0,
            LayerFilter::ZeroAndModalPanels => {
                window.layer == 0
                    || (window.layer == MODAL_PANEL_LAYER
                        && window.alpha > 0.0
                        && window.bounds.width >= MIN_MODAL_PANEL_EDGE_PT
                        && window.bounds.height >= MIN_MODAL_PANEL_EDGE_PT)
            }
            LayerFilter::AnyLayer => true,
        }
    }
}

/// The windows `list_windows` reports without a pid: normal windows and
/// modal panels, with the Space snapshot.
pub(crate) fn listed_windows_with_space_snapshot(on_screen_only: bool) -> WindowEnumeration {
    let on_screen = if on_screen_only {
        kCGWindowListOptionOnScreenOnly
    } else {
        0
    };
    enumerate_windows_inner(
        on_screen | kCGWindowListExcludeDesktopElements,
        LayerFilter::ZeroAndModalPanels,
        None,
        true,
        true,
        true,
    )
}

/// One window as WindowServer describes it, before Space membership and
/// stacking order are attached.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowDescription {
    pub(crate) window_id: u32,
    pub(crate) pid: i32,
    pub(crate) app_name: String,
    pub(crate) title: String,
    pub(crate) bounds: WindowBounds,
    pub(crate) layer: i32,
    pub(crate) is_on_screen: bool,
    /// `kCGWindowAlpha`: 0 is fully transparent.
    pub(crate) alpha: f64,
}

/// Parse one CGWindowList description dictionary.
fn parse_description(item: core_foundation::base::CFTypeRef) -> Option<WindowDescription> {
    use core_foundation::{
        base::{CFGetTypeID, TCFType},
        boolean::CFBoolean,
        dictionary::CFDictionary,
        number::CFNumber,
        string::CFString,
    };
    use std::os::raw::c_void;

    // Each item should be a CFDictionary.
    let dict_type = CFDictionary::<*const c_void, *const c_void>::type_id();
    if unsafe { CFGetTypeID(item) } != dict_type {
        return None;
    }

    let dict: CFDictionary<*const c_void, *const c_void> =
        unsafe { CFDictionary::wrap_under_get_rule(item as _) };

    // Helper: get number from dict by key string.
    let get_num = |key: &str| -> i64 {
        let k = CFString::new(key);
        dict.find(k.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFNumber::type_id() {
                    CFNumber::wrap_under_get_rule(v as _).to_i64()
                } else {
                    None
                }
            })
            .unwrap_or(0)
    };

    let get_str = |key: &str| -> String {
        let k = CFString::new(key);
        dict.find(k.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFString::type_id() {
                    Some(crate::ax::bindings::lossy_string(
                        &CFString::wrap_under_get_rule(v as _),
                    ))
                } else {
                    None
                }
            })
            .unwrap_or_default()
    };

    let get_bool = |key: &str| -> bool {
        let k = CFString::new(key);
        dict.find(k.as_concrete_TypeRef() as *const c_void)
            .map(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFBoolean::type_id() {
                    bool::from(CFBoolean::wrap_under_get_rule(v as _))
                } else {
                    false
                }
            })
            .unwrap_or(false)
    };

    let window_id = get_num("kCGWindowNumber") as u32;
    let pid = get_num("kCGWindowOwnerPID") as i32;
    let app_name = get_str("kCGWindowOwnerName");
    let title = get_str("kCGWindowName");
    let layer = get_num("kCGWindowLayer") as i32;
    let is_on_screen = get_bool("kCGWindowIsOnscreen");
    let alpha = get_bounds_num(&dict, "kCGWindowAlpha");

    // Parse bounds dict.
    let bounds = {
        let bk = CFString::new("kCGWindowBounds");
        dict.find(bk.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFDictionary::<*const c_void, *const c_void>::type_id() {
                    let bd: CFDictionary<*const c_void, *const c_void> =
                        CFDictionary::wrap_under_get_rule(v as _);
                    let x = get_bounds_num(&bd, "X");
                    let y = get_bounds_num(&bd, "Y");
                    let w = get_bounds_num(&bd, "Width");
                    let h = get_bounds_num(&bd, "Height");
                    Some(WindowBounds {
                        x,
                        y,
                        width: w,
                        height: h,
                    })
                } else {
                    None
                }
            })
            .unwrap_or(WindowBounds {
                x: 0.,
                y: 0.,
                width: 0.,
                height: 0.,
            })
    };

    Some(WindowDescription {
        window_id,
        pid,
        app_name,
        title,
        bounds,
        layer,
        is_on_screen,
        alpha,
    })
}

fn enumerate_windows(
    options: u32,
    layers: LayerFilter,
    pid_filter: Option<i32>,
    spaces: bool,
) -> WindowEnumeration {
    enumerate_windows_inner(options, layers, pid_filter, spaces, true, false)
}

fn should_fetch_live_z_order(options: u32, live_z_order: bool, on_screen_count: usize) -> bool {
    live_z_order && options & kCGWindowListOptionOnScreenOnly == 0 && on_screen_count > 1
}

fn should_retain_all_descriptions(options: u32, retain_all_descriptions: bool) -> bool {
    retain_all_descriptions && options == kCGWindowListExcludeDesktopElements
}

fn should_retain_on_screen_descriptions(options: u32, retain_all_descriptions: bool) -> bool {
    retain_all_descriptions && options == ON_SCREEN_EXCL_DESKTOP
}

fn should_skip_redundant_shared_cache_write(
    from_shared_on_screen: bool,
    has_space_query: bool,
    has_pid_filter: bool,
    layers: LayerFilter,
) -> bool {
    from_shared_on_screen
        && !has_space_query
        && !has_pid_filter
        && !matches!(layers, LayerFilter::AnyLayer)
}

fn accumulate_cache_candidate(
    description: &WindowDescription,
    admitted: bool,
    full_snapshot_ids: Option<&mut std::collections::HashSet<u32>>,
    cache_on_screen: &mut Vec<WindowDescription>,
    cache_off_screen: &mut Vec<WindowDescription>,
    capacity: usize,
) {
    if !is_cacheable_description(description) {
        return;
    }
    if let Some(seen) = full_snapshot_ids {
        seen.insert(description.window_id);
    }
    if !admitted {
        return;
    }
    if description.is_on_screen {
        if cache_on_screen.len() < capacity {
            cache_on_screen.push(description.clone());
        }
    } else if cache_on_screen.len() + cache_off_screen.len() < capacity {
        cache_off_screen.push(description.clone());
    }
}

fn enumerate_windows_inner(
    options: u32,
    layers: LayerFilter,
    pid_filter: Option<i32>,
    spaces: bool,
    live_z_order: bool,
    retain_all_descriptions: bool,
) -> WindowEnumeration {
    use core_foundation::{
        array::CFArray,
        base::{CFTypeRef, TCFType},
    };

    let space_query = spaces
        .then(crate::input::skylight::SpaceQuery::new)
        .flatten();
    let current_space_id = space_query
        .as_ref()
        .and_then(|query| query.current_space_id());

    let (shared_on_screen, raw_owned, cache_fence, known_snap) =
        if options == ON_SCREEN_EXCL_DESKTOP {
            let shared = on_screen_descriptions_shared_inner();
            if shared.is_null {
                return WindowEnumeration {
                    windows: vec![],
                    current_space_id,
                    all_descriptions: None,
                    on_screen_descriptions: None,
                    cache_stamp: None,
                };
            }
            let fence = shared.cache_fence;
            let known = (shared.connected, shared.windows_epoch);
            (Some(shared.descriptions), None, fence, known)
        } else {
            ensure_window_description_observers();
            let snap = cua_driver_core::desktop_state::desktop().snapshot();
            let cache_fence = window_description_cache_fence();
            #[cfg(test)]
            THREAD_FULL_WINDOW_LIST_CALLS.with(|c| c.set(c.get() + 1));
            let raw_ref = unsafe { CGWindowListCopyWindowInfo(options, kCGNullWindowID) };
            if raw_ref.is_null() {
                return WindowEnumeration {
                    windows: vec![],
                    current_space_id,
                    all_descriptions: None,
                    on_screen_descriptions: None,
                    cache_stamp: None,
                };
            }
            let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw_ref as _) };
            (
                None,
                Some(raw),
                cache_fence,
                (snap.connected, snap.windows_epoch),
            )
        };

    let skip_redundant_cache_write = should_skip_redundant_shared_cache_write(
        shared_on_screen.is_some(),
        space_query.is_some(),
        pid_filter.is_some(),
        layers,
    );
    let estimated_len = shared_on_screen.as_ref().map_or_else(
        || raw_owned.as_ref().map_or(0, |r| r.len() as usize),
        |s| s.len(),
    );
    let mut results = Vec::new();
    let mut cache_on_screen = Vec::new();
    let mut cache_off_screen = Vec::new();
    let mut cache_stamp_ids = Vec::new();
    let track_full_snapshot = pid_filter.is_none()
        && options & kCGWindowListOptionOnScreenOnly == 0
        && options & kCGWindowListExcludeDesktopElements != 0
        && lock_window_description_cache().len_raw() > 0;
    let mut full_snapshot_ids =
        track_full_snapshot.then(|| std::collections::HashSet::with_capacity(estimated_len));
    let mut all_descriptions = should_retain_all_descriptions(options, retain_all_descriptions)
        .then(|| Vec::with_capacity(estimated_len));
    let mut known_layer0 =
        (options & kCGWindowListExcludeDesktopElements != 0 && known_snap.0).then(HashSet::new);

    let mut visit = |description: WindowDescription| {
        if let Some(known) = &mut known_layer0 {
            if description.layer == 0
                && description.is_on_screen
                && !crate::cursor::overlay::is_overlay_window(description.window_id)
            {
                known.insert(description.window_id);
            }
        }
        let admitted = layers.admits(&description)
            && pid_filter.is_none_or(|wanted| wanted == description.pid);
        if skip_redundant_cache_write {
            if admitted
                && is_cacheable_description(&description)
                && cache_stamp_ids.len() < WINDOW_DESCRIPTION_CACHE_CAPACITY
            {
                cache_stamp_ids.push(description.window_id);
            }
        } else {
            accumulate_cache_candidate(
                &description,
                admitted,
                full_snapshot_ids.as_mut(),
                &mut cache_on_screen,
                &mut cache_off_screen,
                WINDOW_DESCRIPTION_CACHE_CAPACITY,
            );
        }
        if let Some(all) = &mut all_descriptions {
            if admitted {
                all.push(description.clone());
            } else {
                all.push(description);
                return;
            }
        } else if !admitted {
            return;
        }
        results.push(window_info_from_description(description));
    };

    if let Some(shared) = &shared_on_screen {
        for description in shared.iter() {
            visit(description.clone());
        }
    } else if let Some(raw) = raw_owned {
        for item in raw.iter() {
            if let Some(description) = parse_description(*item) {
                visit(description);
            }
        }
    }

    if let Some(known) = known_layer0 {
        crate::window_change_detector::record_known_windows_if_unchanged(known_snap.1, &known);
    }

    if live_z_order {
        let on_screen_count = results.iter().filter(|w| w.is_on_screen).count();
        let live_front_to_back =
            if should_fetch_live_z_order(options, live_z_order, on_screen_count) {
                on_screen_window_ids(options)
            } else if options & kCGWindowListOptionOnScreenOnly != 0 {
                results.iter().map(|w| w.window_id).collect()
            } else {
                results
                    .iter()
                    .filter(|w| w.is_on_screen)
                    .map(|w| w.window_id)
                    .collect()
            };
        apply_live_z_order(&mut results, &live_front_to_back);
        normalize_z_indices(&mut results);
    }

    if let Some(query) = &space_query {
        let sole_space = query.sole_space_id();
        for window in &mut results {
            let (space_ids, display_space_id) = match sole_space {
                Some(space_id) if window.is_on_screen => (Some(vec![space_id]), Some(space_id)),
                _ => {
                    let space_ids = query.window_space_ids(window.window_id);
                    let display_space_id = space_ids
                        .as_deref()
                        .and_then(|ids| query.current_space_for_window(window.window_id, ids));
                    (space_ids, display_space_id)
                }
            };
            apply_window_space_metadata(window, space_ids, display_space_id);
        }
    }

    // Stamp the cache after z-order and Space metadata resolution complete so
    // slow post-enumeration queries do not consume the TTL before returning;
    // `cache_fence` still guards against any concurrent invalidation.
    let mut cache_stamp = None;
    if skip_redundant_cache_write {
        if !cache_stamp_ids.is_empty() {
            cache_stamp = Some(WindowCacheStamp {
                fence: cache_fence,
                window_ids: cache_stamp_ids,
            });
        }
    } else if !cache_on_screen.is_empty()
        || !cache_off_screen.is_empty()
        || full_snapshot_ids.is_some()
    {
        cache_on_screen.extend(cache_off_screen);
        let window_ids: Vec<u32> = cache_on_screen.iter().map(|d| d.window_id).collect();
        record_window_descriptions(cache_on_screen, cache_fence, full_snapshot_ids.as_ref());
        if !window_ids.is_empty() {
            cache_stamp = Some(WindowCacheStamp {
                fence: cache_fence,
                window_ids,
            });
        }
    }

    let on_screen_descriptions = shared_on_screen
        .filter(|_| should_retain_on_screen_descriptions(options, retain_all_descriptions));
    WindowEnumeration {
        windows: results,
        current_space_id,
        all_descriptions,
        on_screen_descriptions,
        cache_stamp,
    }
}

/// Parse only `kCGWindowNumber` from one CGWindowList entry, matching
/// `parse_description(item).map(|window| window.window_id)` without reading
/// titles, owner names, or bounds.
fn parse_window_id(
    item: core_foundation::base::CFTypeRef,
    dict_type: core_foundation::base::CFTypeID,
    number_type: core_foundation::base::CFTypeID,
    window_number_key: *const std::os::raw::c_void,
) -> Option<u32> {
    use core_foundation::{
        base::{CFGetTypeID, TCFType},
        dictionary::CFDictionary,
        number::CFNumber,
    };
    use std::os::raw::c_void;

    if item.is_null() || unsafe { CFGetTypeID(item) } != dict_type {
        return None;
    }
    let dict: CFDictionary<*const c_void, *const c_void> =
        unsafe { CFDictionary::wrap_under_get_rule(item as _) };
    let window_id = dict
        .find(window_number_key)
        .and_then(|v| unsafe {
            let v = *v;
            if !v.is_null() && CFGetTypeID(v) == number_type {
                CFNumber::wrap_under_get_rule(v as _).to_i64()
            } else {
                None
            }
        })
        .unwrap_or(0) as u32;
    Some(window_id)
}

fn window_ids_from_array(
    raw: &core_foundation::array::CFArray<core_foundation::base::CFTypeRef>,
) -> Vec<u32> {
    use core_foundation::{
        base::TCFType, dictionary::CFDictionary, number::CFNumber, string::CFString,
    };
    use std::os::raw::c_void;

    let dict_type = CFDictionary::<*const c_void, *const c_void>::type_id();
    let number_type = CFNumber::type_id();
    let key = CFString::from_static_string("kCGWindowNumber");
    let key_ref = key.as_concrete_TypeRef() as *const c_void;
    let mut ids = Vec::with_capacity(raw.len() as usize);
    for item in raw.iter() {
        if let Some(id) = parse_window_id(*item, dict_type, number_type, key_ref) {
            ids.push(id);
        }
    }
    ids
}

/// Window ids from one on-screen pass, front to back. Unlike the all-windows
/// list, this order follows a raise (#3471).
fn on_screen_window_ids(options: u32) -> Vec<u32> {
    use core_foundation::{
        array::CFArray,
        base::{CFTypeRef, TCFType},
    };

    #[cfg(test)]
    THREAD_FULL_WINDOW_LIST_CALLS.with(|c| c.set(c.get() + 1));
    let raw_ref = unsafe {
        CGWindowListCopyWindowInfo(options | kCGWindowListOptionOnScreenOnly, kCGNullWindowID)
    };
    if raw_ref.is_null() {
        return Vec::new();
    }
    let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw_ref as _) };
    window_ids_from_array(&raw)
}

/// Rank windows by their place in the live on-screen order. A window missing
/// from it is off-screen, so its stacking is unknown and `z_index` is null.
fn apply_live_z_order(windows: &mut [WindowInfo], on_screen_front_to_back: &[u32]) {
    let total = on_screen_front_to_back.len();
    let positions: std::collections::HashMap<u32, usize> = on_screen_front_to_back
        .iter()
        .enumerate()
        .map(|(position, &window_id)| (window_id, position))
        .collect();
    for window in windows {
        window.z_index = positions.get(&window.window_id).map(|&position| {
            cua_driver_core::window_target::z_index_from_front_to_back(total, position)
        });
    }
}

/// Renumber the windows with a known `z_index` to the shared contract:
/// zero-based and contiguous, highest in front, relative order kept. Null
/// stays null. Run it after every filter so the returned values stay
/// contiguous.
pub(crate) fn normalize_z_indices(windows: &mut [WindowInfo]) {
    let mut ranked: Vec<(usize, usize)> = windows
        .iter()
        .enumerate()
        .filter_map(|(slot, window)| Some((window.z_index?, slot)))
        .collect();
    // Highest first; equal values keep array order, which is front to back.
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let total = ranked.len();
    for (position, (_, slot)) in ranked.into_iter().enumerate() {
        windows[slot].z_index = Some(cua_driver_core::window_target::z_index_from_front_to_back(
            total, position,
        ));
    }
}

fn apply_window_space_metadata(
    window: &mut WindowInfo,
    space_ids: Option<Vec<u64>>,
    current_space_id: Option<u64>,
) {
    window.on_current_space = window_on_current_space(space_ids.as_deref(), current_space_id);
    window.current_space_id = current_space_id;
    window.space_ids = space_ids;
}

fn window_on_current_space(
    space_ids: Option<&[u64]>,
    current_space_id: Option<u64>,
) -> Option<bool> {
    Some(space_ids?.contains(&current_space_id?))
}

fn get_bounds_num(
    dict: &core_foundation::dictionary::CFDictionary<
        *const std::os::raw::c_void,
        *const std::os::raw::c_void,
    >,
    key: &str,
) -> f64 {
    use core_foundation::{
        base::{CFGetTypeID, TCFType},
        number::CFNumber,
        string::CFString,
    };
    use std::os::raw::c_void;

    let k = CFString::new(key);
    dict.find(k.as_concrete_TypeRef() as *const c_void)
        .and_then(|v| unsafe {
            let v = *v;
            if CFGetTypeID(v) == CFNumber::type_id() {
                CFNumber::wrap_under_get_rule(v as _).to_f64()
            } else {
                None
            }
        })
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

fn window_info_from_description(description: WindowDescription) -> WindowInfo {
    let WindowDescription {
        window_id,
        pid,
        app_name,
        title,
        bounds,
        layer,
        is_on_screen,
        ..
    } = description;
    WindowInfo {
        window_id,
        pid,
        app_name,
        title,
        bounds,
        layer,
        z_index: None,
        is_on_screen,
        current_space_id: None,
        on_current_space: None,
        space_ids: None,
        kind: WindowKind::Normal,
    }
}

/// Look up a window by its CGWindowID across every layer.
///
/// Returns `None` only when WindowServer has no record of the id at all —
/// which is precisely the "closed or fabricated window_id" signal callers need.
/// Uses a targeted [`describe_window`] lookup (preserving desktop-element
/// exclusion below layer 0) and leaves `z_index` and Space fields
/// (`current_space_id`, `on_current_space`, `space_ids`) as `None`.
pub fn window_info_by_id(window_id: u32) -> Option<WindowInfo> {
    describe_window(window_id).map(window_info_from_description)
}

/// Whether `window_id` is on the current Space of its display. `None` when
/// WindowServer does not know the window or Space membership is unreadable.
pub fn window_on_current_space_by_id(window_id: u32) -> Option<bool> {
    window_space_view_by_id(window_id)?.on_current_space
}

/// WindowServer's Space and on-screen view of one layer-0 window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowSpaceView {
    /// See [`WindowInfo::on_current_space`].
    pub(crate) on_current_space: Option<bool>,
    /// `kCGWindowIsOnscreen`.
    pub(crate) is_on_screen: bool,
}

/// Whether a `WindowDescription` sits on the active Space of its display.
/// Returns `None` for non-layer-0 windows or when Space membership is unreadable.
pub(crate) fn on_current_space_for_description(window: &WindowDescription) -> Option<bool> {
    if window.layer != 0 {
        return None;
    }
    let query = crate::input::skylight::SpaceQuery::new()?;
    if window.is_on_screen && query.all_displays_single_space() {
        return Some(true);
    }
    let space_ids = query.window_space_ids(window.window_id);
    let display_space_id = space_ids
        .as_deref()
        .and_then(|ids| query.current_space_for_window(window.window_id, ids));
    window_on_current_space(space_ids.as_deref(), display_space_id)
}

/// [`WindowSpaceView`] of `window_id`, or `None` when WindowServer does not
/// list it as a layer-0 window.
pub(crate) fn window_space_view_by_id(window_id: u32) -> Option<WindowSpaceView> {
    window_space_view(&describe_window(window_id)?)
}

/// [`window_space_view_by_id`] of a window already described.
pub(crate) fn window_space_view(window: &WindowDescription) -> Option<WindowSpaceView> {
    // The same layer-0 window `all_windows` would list, with Space membership
    // read for this window alone rather than for every window in the session.
    if window.layer != 0 {
        return None;
    }
    Some(WindowSpaceView {
        on_current_space: on_current_space_for_description(window),
        is_on_screen: window.is_on_screen,
    })
}

/// Look up a window's bounds by its CGWindowID.
///
/// Returns `None` if the window is not currently known to WindowServer
/// (e.g. it was closed or the window_id is stale).
pub fn window_bounds_by_id(window_id: u32) -> Option<WindowBounds> {
    describe_window(window_id).map(|w| w.bounds)
}

/// Who owns a requested CGWindowID, as seen by a caller that asked about `pid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowOwner {
    /// The window exists and `pid` owns it.
    SamePid,
    /// The window exists, but a different process owns it. macOS hosts a
    /// sandboxed app's Open/Save panel in
    /// `com.apple.appkit.xpc.openAndSavePanelService`, so the panel's
    /// CGWindowID belongs to that service and not to the app that opened it
    /// (issue #2237).
    ForeignPid {
        owner_pid: i32,
        owner_app_name: String,
    },
    /// WindowServer has no record of the id — closed, stale, or fabricated.
    Unknown,
}

/// Resolve whether `pid` really owns `window_id`. Blocking (one WindowServer
/// lookup of that window).
pub fn resolve_window_owner(pid: i32, window_id: u32) -> WindowOwner {
    window_owner(describe_window(window_id), pid)
}

/// Resolve whether `pid` owns `window_id` and, when it does, whether the window
/// sits on the active Space of its display. Shares a single `describe_window`
/// lookup so callers can pass Space routing into capture without repeating
/// WindowServer IPC inside the capture deadline.
/// Return a zero-IPC preflight hit when `window_id` is fresh in the
/// `WindowDescription` cache, belongs to `pid`, has `layer >= 0` and valid
/// non-zero bounds, and (for layer-0 windows) is on screen while the cached
/// `SpaceQuery` confirms every managed display has a single Space.
///
/// Any owner/layer/bounds mismatch invalidates the cached entry immediately so
/// callers fail closed to a live lookup.
pub(crate) type PreflightWindowOwner = (WindowOwner, Option<bool>, Option<WindowDescription>);

/// Result of consulting `WindowDescriptionCache` for a preflight lookup.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum CachedPreflight {
    /// Entry is within its safety TTL and matches `(pid, window_id)`.
    Fresh(PreflightWindowOwner),
    /// Entry is past its safety TTL but was never invalidated and still
    /// matches `(pid, window_id)`. Must be verified by a live lookup before
    /// returning or storing any snapshot, but may overlap speculative capture
    /// and AX traversal.
    Stale(PreflightWindowOwner),
    /// Absent, invalidated, mismatched, or requires live Space resolution.
    Miss,
}

pub(crate) fn cached_preflight_window_owner(pid: i32, window_id: u32) -> CachedPreflight {
    let mut cache = lock_window_description_cache();
    cached_preflight_window_owner_with(
        &mut cache,
        Instant::now(),
        pid,
        window_id,
        crate::input::skylight::SpaceQuery::cached_all_displays_single_space,
    )
}

pub(crate) fn try_cached_preflight_window_owner(
    pid: i32,
    window_id: u32,
) -> Option<PreflightWindowOwner> {
    match cached_preflight_window_owner(pid, window_id) {
        CachedPreflight::Fresh(hit) => Some(hit),
        CachedPreflight::Stale(_) | CachedPreflight::Miss => None,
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
    let result = (WindowOwner::SamePid, on_current_space, Some(desc));
    if fresh {
        CachedPreflight::Fresh(result)
    } else {
        CachedPreflight::Stale(result)
    }
}

#[cfg(test)]
fn try_cached_preflight_window_owner_with(
    cache: &mut WindowDescriptionCache,
    now: Instant,
    pid: i32,
    window_id: u32,
    cached_single_space: impl FnOnce() -> bool,
) -> Option<PreflightWindowOwner> {
    match cached_preflight_window_owner_with(cache, now, pid, window_id, cached_single_space) {
        CachedPreflight::Fresh(hit) => Some(hit),
        CachedPreflight::Stale(_) | CachedPreflight::Miss => None,
    }
}

/// Live (uncached) ownership and active-Space lookup for `preflight_window_owner`.
pub(crate) fn preflight_window_owner_live(
    pid: i32,
    window_id: u32,
) -> (WindowOwner, Option<bool>, Option<WindowDescription>) {
    preflight_window_owner_with(
        describe_window(window_id),
        pid,
        on_current_space_for_description,
    )
}

#[cfg(test)]
pub(crate) fn preflight_window_owner(
    pid: i32,
    window_id: u32,
) -> (WindowOwner, Option<bool>, Option<WindowDescription>) {
    if let Some(cached) = try_cached_preflight_window_owner(pid, window_id) {
        return cached;
    }
    preflight_window_owner_live(pid, window_id)
}

fn preflight_window_owner_with(
    window: Option<WindowDescription>,
    pid: i32,
    space_lookup: impl FnOnce(&WindowDescription) -> Option<bool>,
) -> (WindowOwner, Option<bool>, Option<WindowDescription>) {
    let Some(window) = window else {
        return (WindowOwner::Unknown, None, None);
    };
    if window.pid == pid {
        let on_current_space = space_lookup(&window);
        (WindowOwner::SamePid, on_current_space, Some(window))
    } else {
        (
            WindowOwner::ForeignPid {
                owner_pid: window.pid,
                owner_app_name: window.app_name,
            },
            None,
            None,
        )
    }
}

pub(crate) fn window_owner(window: Option<WindowDescription>, pid: i32) -> WindowOwner {
    match window {
        None => WindowOwner::Unknown,
        Some(w) if w.pid == pid => WindowOwner::SamePid,
        Some(w) => WindowOwner::ForeignPid {
            owner_pid: w.pid,
            owner_app_name: w.app_name,
        },
    }
}

unsafe extern "C" {
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
}

/// Chrome can own the frame while AppKit's Open and Save Panel Service
/// draws the field and receives its keys. Match the focused frame only.
///
/// The service's windows are read from the full window list: WindowServer
/// does not report them as on screen even while the panel is showing (seen on
/// a macOS 26.5 guest), so an on-screen-only list never finds them.
pub(crate) fn panel_key_recipient(pid: i32, window: u32) -> Option<i32> {
    panel_key_recipient_with(
        any_open_save_panel_service_for_current_user,
        all_windows_without_spaces,
        pid,
        window,
        |candidate| {
            if unsafe { responsibility_get_pid_responsible_for_pid(candidate) } != pid {
                return false;
            }
            is_open_save_panel_service(candidate)
        },
    )
}

fn panel_key_recipient_with(
    any_panel_service: impl FnOnce() -> bool,
    fetch_windows: impl FnOnce() -> Vec<WindowInfo>,
    pid: i32,
    window: u32,
    is_panel_for_app: impl Fn(i32) -> bool,
) -> Option<i32> {
    if !any_panel_service() {
        return None;
    }
    panel_key_recipient_in(&fetch_windows(), pid, window, is_panel_for_app)
}

type ProcessStartStamp = (u64, u64);

const MAX_PANEL_SERVICE_CACHE_ENTRIES: usize = 2048;
const PANEL_SERVICE_CACHE_TTL: Duration = Duration::from_secs(60);

struct CachedPanelService {
    stamp: ProcessStartStamp,
    is_panel: bool,
    fetched_at: Instant,
    last_used: u64,
}

struct PanelServiceCache {
    clock: u64,
    entries: HashMap<i32, CachedPanelService>,
}

impl PanelServiceCache {
    fn new() -> Self {
        Self {
            clock: 0,
            entries: HashMap::new(),
        }
    }

    fn lookup(&mut self, pid: i32, stamp: ProcessStartStamp, now: Instant) -> Option<bool> {
        let entry = self.entries.get_mut(&pid)?;
        if entry.stamp != stamp
            || now
                .checked_duration_since(entry.fetched_at)
                .unwrap_or(Duration::ZERO)
                >= PANEL_SERVICE_CACHE_TTL
        {
            self.entries.remove(&pid);
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        Some(entry.is_panel)
    }

    fn remember(&mut self, pid: i32, stamp: ProcessStartStamp, is_panel: bool, now: Instant) {
        if !self.entries.contains_key(&pid) && self.entries.len() >= MAX_PANEL_SERVICE_CACHE_ENTRIES
        {
            self.entries.retain(|_, entry| {
                now.checked_duration_since(entry.fetched_at)
                    .unwrap_or(Duration::ZERO)
                    < PANEL_SERVICE_CACHE_TTL
            });
            if self.entries.len() >= MAX_PANEL_SERVICE_CACHE_ENTRIES {
                if let Some((&oldest, _)) =
                    self.entries.iter().min_by_key(|(_, entry)| entry.last_used)
                {
                    self.entries.remove(&oldest);
                }
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            pid,
            CachedPanelService {
                stamp,
                is_panel,
                fetched_at: now,
                last_used: self.clock,
            },
        );
    }
}

fn panel_service_cache() -> &'static Mutex<PanelServiceCache> {
    static CACHE: OnceLock<Mutex<PanelServiceCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PanelServiceCache::new()))
}

fn path_is_open_save_panel_service(path: &str) -> bool {
    path.starts_with("/System/Library/")
        && path.contains("/com.apple.appkit.xpc.openAndSavePanelService.xpc/")
}

fn is_open_save_panel_service_with(
    cache: &Mutex<PanelServiceCache>,
    pid: i32,
    now: Instant,
    get_stamp: impl FnOnce(i32) -> Option<ProcessStartStamp>,
    executable_path: impl FnOnce(i32) -> Option<String>,
) -> bool {
    if pid <= 0 {
        return false;
    }
    let stamp = get_stamp(pid);
    if let Some(stamp) = stamp {
        if let Some(hit) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup(pid, stamp, now)
        {
            return hit;
        }
    }
    let Some(path) = executable_path(pid) else {
        return false;
    };
    let is_panel = path_is_open_save_panel_service(&path);
    if let Some(stamp) = stamp {
        cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remember(pid, stamp, is_panel, now);
    }
    is_panel
}

/// Whether `pid` is AppKit's Open and Save Panel Service. Cached by
/// `(pid, kernel start stamp)` with bounded LRU eviction and a 60 s TTL so
/// PID reuse invalidates immediately without calling `proc_pidpath` on every
/// process for every click.
fn is_open_save_panel_service(pid: i32) -> bool {
    is_open_save_panel_service_with(
        panel_service_cache(),
        pid,
        Instant::now(),
        crate::ax::enablement::process_start_stamp,
        executable_for_pid,
    )
}

/// Return `true` when any process running as the current effective UID is
/// AppKit's `openAndSavePanelService` XPC helper (or `true` fail-closed if
/// `proc_listpids` fails). Avoids calling `CGWindowListCopyWindowInfo` for the
/// full non-desktop window list on every pixel click when no panel service is
/// alive.
fn current_user_pids() -> Option<Vec<i32>> {
    // `<sys/proc_info.h>`: `#define PROC_UID_ONLY 4`.
    const PROC_UID_ONLY: u32 = 4;
    extern "C" {
        fn proc_listpids(
            kind: u32,
            typeinfo: u32,
            buffer: *mut std::ffi::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }
    let uid = unsafe { libc::geteuid() };
    current_user_pids_with(|buf| {
        let (ptr, len) = match buf {
            Some(slice) => (
                slice.as_mut_ptr().cast(),
                libc::c_int::try_from(std::mem::size_of_val(slice)).ok()?,
            ),
            None => (std::ptr::null_mut(), 0),
        };
        let ret = unsafe { proc_listpids(PROC_UID_ONLY, uid, ptr, len) };
        (ret >= 0).then_some(ret as usize)
    })
}

fn current_user_pids_with(
    mut query: impl FnMut(Option<&mut [i32]>) -> Option<usize>,
) -> Option<Vec<i32>> {
    let pid_size = std::mem::size_of::<i32>();
    let mut min_capacity = 0usize;
    // Retry once with a larger buffer if new processes spawned between sizing
    // and filling; fail closed (`None`) if still filled to capacity so trailing
    // PIDs can never be silently truncated.
    for slack in [32usize, 256usize] {
        let needed = query(None)?;
        if needed == 0 {
            return Some(Vec::new());
        }
        let capacity = needed
            .div_ceil(pid_size)
            .max(min_capacity)
            .checked_add(slack)?;
        let cap_bytes = capacity.checked_mul(pid_size)?;
        let _ = libc::c_int::try_from(cap_bytes).ok()?;
        let mut pids = vec![0i32; capacity];
        let written = query(Some(&mut pids))?;
        if written >= cap_bytes {
            min_capacity = capacity;
            continue;
        }
        pids.truncate(written / pid_size);
        pids.retain(|pid| *pid > 0);
        return Some(pids);
    }
    None
}

fn any_open_save_panel_service_for_current_user() -> bool {
    match current_user_pids() {
        Some(pids) => pids.into_iter().any(is_open_save_panel_service),
        // Fail closed to the full WindowServer window-list check when `proc_listpids` fails.
        None => true,
    }
}

/// Whether `window` is an Open or Save panel: owned by AppKit's panel service,
/// or an app's own panel frame, which the service shadows with a window of the
/// same bounds. Checks `window.pid` and whether the current user even has an
/// `openAndSavePanelService` process before reading the full non-desktop
/// WindowServer window list.
pub(crate) fn is_open_save_panel(window: &WindowDescription) -> bool {
    if is_open_save_panel_service(window.pid) {
        return true;
    }
    if !any_open_save_panel_service_for_current_user() {
        return false;
    }
    is_open_save_panel_in(
        &descriptions(kCGWindowListExcludeDesktopElements),
        window,
        is_open_save_panel_service,
    )
}

/// Whether `window` is an Open/Save panel service window or is shadowed in
/// `windows` by an `openAndSavePanelService` window with identical bounds.
/// Reuses the caller's `windows` slice without issuing another WindowServer
/// enumeration.
pub(crate) fn window_has_open_save_panel_service_overlay(
    windows: &[WindowDescription],
    window: &WindowDescription,
) -> bool {
    is_open_save_panel_in(windows, window, is_open_save_panel_service)
}

fn is_open_save_panel_in(
    windows: &[WindowDescription],
    window: &WindowDescription,
    is_panel_service: impl Fn(i32) -> bool,
) -> bool {
    is_panel_service(window.pid)
        || windows.iter().any(|other| {
            other.pid != window.pid && other.bounds == window.bounds && is_panel_service(other.pid)
        })
}

/// Where the keys for a sheet of `pid` really go: the Open and Save Panel
/// Service drawing it over the app's own frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanelRoute {
    pub(crate) recipient: i32,
    sheet: u32,
}

/// The sheet whose service may take the keys: the app's focused window, when
/// it is the addressed `window` (or none was addressed), and, with
/// `sheet_only`, when it is a sheet of another window. The last check keeps an
/// ordinary window from paying for a window-list read on every key.
fn panel_sheet(
    focused: crate::ax::exact_target::AxWindowId,
    window: Option<u32>,
    sheet_only: bool,
) -> Option<u32> {
    if window.is_some_and(|w| !focused.is(w)) || (sheet_only && focused.own == focused.root) {
        return None;
    }
    Some(focused.own)
}

impl PanelRoute {
    pub(crate) fn find(pid: i32, window: Option<u32>, sheet_only: bool) -> Option<Self> {
        Self::find_with_focused(pid, window, sheet_only, None)
    }

    /// Like [`Self::find`], reusing `cached_focused` when the caller just read
    /// `AXFocusedWindow` under the same connected `DesktopState` epoch.
    pub(crate) fn find_with_focused(
        pid: i32,
        window: Option<u32>,
        sheet_only: bool,
        cached_focused: Option<crate::ax::exact_target::AxWindowId>,
    ) -> Option<Self> {
        Self::find_with_focused_and(
            window,
            sheet_only,
            cached_focused,
            || crate::ax::bindings::focused_window_id_of_pid(pid),
            |sheet| panel_key_recipient(pid, sheet),
        )
    }

    fn find_with_focused_and(
        window: Option<u32>,
        sheet_only: bool,
        cached_focused: Option<crate::ax::exact_target::AxWindowId>,
        read_focused: impl FnOnce() -> Option<crate::ax::exact_target::AxWindowId>,
        resolve_recipient: impl FnOnce(u32) -> Option<i32>,
    ) -> Option<Self> {
        let focused = cached_focused.or_else(read_focused)?;
        let sheet = panel_sheet(focused, window, sheet_only)?;
        resolve_recipient(sheet).map(|recipient| Self { recipient, sheet })
    }

    /// The same sheet is still the app's focused window. Checked before each
    /// key, so a panel that closed mid-send stops the send.
    pub(crate) fn holds(&self, pid: i32, window: Option<u32>) -> bool {
        crate::ax::bindings::focused_window_id_of_pid(pid).is_some_and(|focused| {
            focused.own == self.sheet && window.is_none_or(|w| focused.is(w))
        })
    }
}

fn panel_key_recipient_in(
    windows: &[WindowInfo],
    pid: i32,
    window: u32,
    is_panel_for_app: impl Fn(i32) -> bool,
) -> Option<i32> {
    let host = windows
        .iter()
        .find(|w| w.window_id == window && w.pid == pid)?;
    let mut matches = windows.iter().filter(|w| {
        w.pid != pid && w.layer == host.layer && w.bounds == host.bounds && is_panel_for_app(w.pid)
    });
    let recipient = matches.next()?.pid;
    matches.all(|w| w.pid == recipient).then_some(recipient)
}

/// Select the best window_id for a pid.
pub fn resolve_main_window_id(pid: i32) -> anyhow::Result<u32> {
    let mut pid_windows = enumerate_windows(
        kCGWindowListExcludeDesktopElements,
        LayerFilter::AnyLayer,
        Some(pid),
        false,
    )
    .windows;
    prefer_layer0(&mut pid_windows);
    if pid_windows.is_empty() {
        anyhow::bail!("pid {pid} has no windows");
    }
    let mut on_screen: Vec<&WindowInfo> = pid_windows.iter().filter(|w| w.is_on_screen).collect();
    if !on_screen.is_empty() {
        on_screen.sort_by_key(|window| std::cmp::Reverse(window.z_index));
        return Ok(on_screen[0].window_id);
    }
    let largest = pid_windows.iter().max_by(|a, b| {
        let area_a = a.bounds.width * a.bounds.height;
        let area_b = b.bounds.width * b.bounds.height;
        area_a
            .partial_cmp(&area_b)
            .unwrap_or(std::cmp::Ordering::Equal)
    });
    Ok(largest.unwrap().window_id)
}

/// kCGPopUpMenuWindowLevel: the WindowServer layer of an open menu's window.
const MENU_WINDOW_LAYER: i32 = 101;

/// The ids of the menu windows `pid` has on screen; `None` when
/// WindowServer's window list could not be read (unknown, never "no menu").
pub(crate) fn menu_window_ids(pid: i32) -> Option<Vec<u32>> {
    let shared = on_screen_descriptions_shared_inner();
    menu_window_ids_from_snapshot(shared.is_null, &shared.descriptions, pid)
}

fn menu_window_ids_from_snapshot(
    is_null: bool,
    windows: &[WindowDescription],
    pid: i32,
) -> Option<Vec<u32>> {
    (!is_null)
        .then(|| menu_window_ids_in(windows, pid))
        .flatten()
}

fn menu_window_ids_in(windows: &[WindowDescription], pid: i32) -> Option<Vec<u32>> {
    (!windows.is_empty()).then(|| {
        windows
            .iter()
            .filter(|w| w.pid == pid && w.is_on_screen && w.layer == MENU_WINDOW_LAYER)
            .map(|w| w.window_id)
            .collect()
    })
}

/// How many menu windows of `pid` are on screen that were not in `before`;
/// `None` when unknown.
pub(crate) fn new_menu_windows(pid: i32, before: &[u32]) -> Option<usize> {
    menu_window_ids(pid).map(|ids| ids.iter().filter(|id| !before.contains(id)).count())
}

/// `Some(true)` once no menu window of `pid` outside `before` is on screen
/// (polled for up to 400 ms), `Some(false)` when one still is, `None` when
/// that could not be read.
pub(crate) fn wait_for_new_menus_closed(pid: i32, before: &[u32]) -> Option<bool> {
    poll_until_no_menu(
        || new_menu_windows(pid, before),
        std::time::Duration::from_millis(400),
    )
}

fn poll_until_no_menu(
    mut open_menus: impl FnMut() -> Option<usize>,
    timeout: std::time::Duration,
) -> Option<bool> {
    let poll = std::time::Duration::from_millis(40);
    cua_driver_core::pacing::poll_until(timeout, poll, || match open_menus() {
        Some(0) => Some(Some(true)),
        Some(_) => None,
        None => Some(None),
    })
    .unwrap_or(Some(false))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn covered_by(window: &WindowDescription) -> Cover {
        Cover::Covered(Window {
            pid: window.pid as u32,
            id: u64::from(window.window_id),
        })
    }

    fn cover_window(window_id: u32, pid: i32, layer: i32, alpha: f64, x: f64) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "App".into(),
            title: String::new(),
            bounds: WindowBounds {
                x,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            layer,
            is_on_screen: true,
            alpha,
        }
    }

    #[test]
    fn covering_reports_missing_target_and_out_of_bounds_points() {
        const OWN: i32 = 1;
        let off_screen = WindowDescription {
            is_on_screen: false,
            ..cover_window(8, 42, 0, 1.0, 0.0)
        };
        let empty = WindowDescription {
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 100.0,
            },
            ..cover_window(9, 42, 0, 1.0, 0.0)
        };
        let windows = vec![cover_window(7, 42, 0, 1.0, 0.0), off_screen, empty];
        let check = |target, x, y| {
            covering_in(
                &windows,
                CoverProbe {
                    target,
                    x,
                    y,
                    own_pid: OWN,
                    has_graphic_access: true,
                },
                || panic!("AppKit must not run when target is missing or point is outside"),
                |_| panic!("SkyLight must not run when target is missing or point is outside"),
            )
        };
        assert_eq!(check(99, 50.0, 50.0), Cover::TargetMissing);
        assert_eq!(check(8, 50.0, 50.0), Cover::TargetMissing);
        assert_eq!(check(7, 0.0, 0.0), Cover::Uncovered);
        for (x, y) in [
            (-0.1, 50.0),
            (50.0, -0.1),
            (100.0, 50.0),
            (50.0, 100.0),
            (150.0, 50.0),
            (f64::NAN, 50.0),
            (50.0, f64::INFINITY),
        ] {
            assert_eq!(
                check(7, x, y),
                Cover::PointOutsideTarget,
                "point ({x}, {y})"
            );
        }
        assert_eq!(check(9, 0.0, 50.0), Cover::PointOutsideTarget);
    }

    #[test]
    fn covering_ignores_own_transparent_off_screen_and_behind_windows_without_hit_testing() {
        const OWN: i32 = 1;
        let off_screen = WindowDescription {
            is_on_screen: false,
            ..cover_window(4, 35, 25, 1.0, 0.0)
        };
        let windows = vec![
            cover_window(2, OWN, 25, 1.0, 0.0),
            cover_window(3, 30, 8, 0.0, 0.0),
            cover_window(11, 31, 8, -0.5, 0.0),
            cover_window(12, 32, 8, f64::NAN, 0.0),
            off_screen,
            cover_window(5, 40, 0, 1.0, 60.0),
            cover_window(7, 42, 0, 1.0, 0.0),
            cover_window(8, 50, 0, 1.0, 0.0),
        ];
        let cover = covering_in(
            &windows,
            CoverProbe {
                target: 7,
                x: 50.0,
                y: 50.0,
                own_pid: OWN,
                has_graphic_access: true,
            },
            || panic!("AppKit must not run without a geometric covering candidate"),
            |_| panic!("SkyLight must not run without a geometric covering candidate"),
        );
        assert_eq!(cover, Cover::Uncovered);
    }

    #[test]
    fn covering_detects_same_and_higher_layer_occluders_and_skips_click_through_overlays() {
        const OWN: i32 = 1;
        let own_overlay = cover_window(1, OWN, 25, 1.0, 0.0);
        let dimmer = cover_window(2, 20, 25, 0.3, 0.0);
        let floating = cover_window(3, 21, 3, 1.0, 0.0);
        let modal = cover_window(4, 42, MODAL_PANEL_LAYER, 1.0, 0.0);
        let popup = cover_window(5, 42, MENU_WINDOW_LAYER, 1.0, 0.0);
        let same_layer = cover_window(6, 40, 0, 1.0, 0.0);
        let target = cover_window(7, 42, 0, 1.0, 0.0);
        let behind = cover_window(8, 50, 0, 1.0, 0.0);
        let probe = CoverProbe {
            target: 7,
            x: 50.0,
            y: 50.0,
            own_pid: OWN,
            has_graphic_access: true,
        };

        // Higher-layer click-through dimmer passes through to target via AppKit or SkyLight.
        let with_dimmer = vec![dimmer.clone(), target.clone()];
        assert_eq!(
            covering_in(
                &with_dimmer,
                probe,
                || Some(Some(target.clone())),
                |_| panic!("SkyLight must not run after AppKit returned a result"),
            ),
            Cover::Uncovered
        );
        assert_eq!(
            covering_in(&with_dimmer, probe, || None, |_| Some(7)),
            Cover::Uncovered
        );

        // Real interactive windows on higher layers and the same layer are reported.
        for occluder in [&popup, &modal, &floating, &same_layer] {
            let windows = vec![dimmer.clone(), occluder.clone(), target.clone()];
            assert_eq!(
                covering_in(
                    &windows,
                    probe,
                    || Some(Some(occluder.clone())),
                    |_| panic!("SkyLight must not run after AppKit returned a result"),
                ),
                covered_by(occluder)
            );
            assert_eq!(
                covering_in(&windows, probe, || None, |_| Some(occluder.window_id)),
                covered_by(occluder)
            );
        }

        // Own-PID windows returned by hit-testing are stepped past until the real hit.
        let with_own = vec![
            own_overlay.clone(),
            dimmer.clone(),
            modal.clone(),
            target.clone(),
        ];
        assert_eq!(
            covering_in(
                &with_own,
                probe,
                || None,
                |below| match below {
                    0 => Some(1),
                    1 => Some(7),
                    _ => panic!("unexpected hit-test boundary {below}"),
                },
            ),
            Cover::Uncovered
        );
        assert_eq!(
            covering_in(
                &with_own,
                probe,
                || None,
                |below| match below {
                    0 => Some(1),
                    1 => Some(4),
                    _ => panic!("unexpected hit-test boundary {below}"),
                },
            ),
            covered_by(&modal)
        );

        // Fail closed when headless, when AppKit returns None, or when SkyLight is inconsistent.
        let headless = CoverProbe {
            has_graphic_access: false,
            ..probe
        };
        assert_eq!(
            covering_in(
                &with_own,
                headless,
                || panic!("AppKit must not run without graphic access"),
                |_| panic!("SkyLight must not run without graphic access"),
            ),
            covered_by(&dimmer)
        );
        assert_eq!(
            covering_in(
                &with_dimmer,
                probe,
                || Some(None),
                |_| panic!("SkyLight must not run after AppKit returned None"),
            ),
            covered_by(&dimmer)
        );
        let with_behind = vec![own_overlay, dimmer.clone(), target, behind];
        for inconsistent in [None, Some(1), Some(8), Some(999)] {
            assert_eq!(
                covering_in(
                    &with_behind,
                    probe,
                    || None,
                    |below| match below {
                        0 => Some(1),
                        1 => inconsistent,
                        _ => panic!("unexpected hit-test boundary {below}"),
                    },
                ),
                covered_by(&dimmer)
            );
        }

        // A popup target is covered only by windows in front of it, not behind it.
        let front_popup = cover_window(10, 42, MENU_WINDOW_LAYER, 1.0, 0.0);
        let popup_probe = CoverProbe { target: 5, ..probe };
        assert_eq!(
            covering_in(
                &[front_popup.clone(), popup, same_layer],
                popup_probe,
                || None,
                |_| Some(10),
            ),
            covered_by(&front_popup)
        );
    }

    #[test]
    fn the_window_list_admits_modal_panels_and_no_other_accessory_layer() {
        let window =
            |layer: i32, alpha: f64, width: f64, height: f64, title: &str| WindowDescription {
                window_id: 1,
                pid: 1,
                app_name: "App".into(),
                title: title.into(),
                bounds: WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width,
                    height,
                },
                layer,
                is_on_screen: true,
                alpha,
            };
        let panel = |layer| window(layer, 1.0, 420.0, 180.0, "");
        // Floating panels, the Dock, the menu bar, status items, pop-up menus.
        for accessory in [-1, 3, 20, 24, 25, 101] {
            assert!(!LayerFilter::ZeroAndModalPanels.admits(&panel(accessory)));
        }
        assert!(LayerFilter::ZeroAndModalPanels.admits(&panel(0)));
        // An untitled alert is still a modal panel.
        assert!(LayerFilter::ZeroAndModalPanels.admits(&panel(MODAL_PANEL_LAYER)));
        // UserNotificationCenter's invisible helper: layer 8, alpha 0, 4×4, untitled.
        let helper = window(MODAL_PANEL_LAYER, 0.0, 4.0, 4.0, "");
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&helper));
        // Each condition alone excludes a layer-8 window.
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&window(
            MODAL_PANEL_LAYER,
            0.0,
            420.0,
            180.0,
            ""
        )));
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&window(
            MODAL_PANEL_LAYER,
            1.0,
            4.0,
            180.0,
            ""
        )));
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&window(
            MODAL_PANEL_LAYER,
            1.0,
            420.0,
            4.0,
            ""
        )));
        // Normal windows are not size- or alpha-filtered here.
        assert!(LayerFilter::ZeroAndModalPanels.admits(&window(0, 0.0, 4.0, 4.0, "")));
        assert!(!LayerFilter::ZeroOnly.admits(&panel(MODAL_PANEL_LAYER)));
        assert!(LayerFilter::AnyLayer.admits(&panel(101)));
    }

    /// Every per-window lookup must agree with the enumeration it replaced,
    /// for every window in the live session (desktop elements included).
    #[test]
    #[ignore = "reads the live WindowServer; run with --ignored on a macOS desktop"]
    fn single_window_lookups_match_the_enumerations() {
        let listed = all_windows_any_layer();
        let with_spaces = all_windows();
        let every = enumerate_windows(0, LayerFilter::AnyLayer, None, false).windows;
        assert!(!every.is_empty());
        let mut desktop_elements = 0;
        for window in &every {
            let enumerated = listed.iter().find(|w| w.window_id == window.window_id);
            let described = describe_window(window.window_id);
            match (enumerated, described.as_ref()) {
                (None, None) => desktop_elements += 1,
                (Some(enumerated), Some(described)) => {
                    assert_eq!(described.pid, enumerated.pid);
                    assert_eq!(described.app_name, enumerated.app_name);
                    assert_eq!(described.title, enumerated.title);
                    assert_eq!(described.bounds, enumerated.bounds);
                    assert_eq!(described.layer, enumerated.layer);
                    assert_eq!(described.is_on_screen, enumerated.is_on_screen);
                }
                (enumerated, described) => panic!(
                    "window {} (layer {}) enumerated={} described={}",
                    window.window_id,
                    window.layer,
                    enumerated.is_some(),
                    described.is_some(),
                ),
            }
            let layer0 = with_spaces.iter().find(|w| w.window_id == window.window_id);
            assert_eq!(
                window_space_view_by_id(window.window_id),
                layer0.map(|w| WindowSpaceView {
                    on_current_space: w.on_current_space,
                    is_on_screen: w.is_on_screen,
                }),
                "window {}",
                window.window_id
            );
            assert_eq!(
                resolve_window_owner(window.pid, window.window_id),
                window_owner(described, window.pid)
            );
        }
        assert_eq!(describe_window(u32::MAX), None);
        eprintln!(
            "{} windows, {} desktop elements",
            every.len(),
            desktop_elements
        );
    }

    #[test]
    fn preflight_window_owner_queries_space_only_for_matching_pid() {
        let mut space_calls = 0usize;
        let desc = |pid: i32| WindowDescription {
            window_id: 77,
            pid,
            app_name: "Demo".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer: 0,
            is_on_screen: true,
            alpha: 1.0,
        };

        let unknown = preflight_window_owner_with(None, 42, |_| {
            space_calls += 1;
            Some(true)
        });
        assert_eq!(unknown, (WindowOwner::Unknown, None, None));
        assert_eq!(space_calls, 0);

        let foreign = preflight_window_owner_with(Some(desc(99)), 42, |_| {
            space_calls += 1;
            Some(true)
        });
        assert_eq!(
            foreign,
            (
                WindowOwner::ForeignPid {
                    owner_pid: 99,
                    owner_app_name: "Demo".into(),
                },
                None,
                None
            )
        );
        assert_eq!(space_calls, 0);

        let same = preflight_window_owner_with(Some(desc(42)), 42, |w| {
            space_calls += 1;
            assert_eq!(w.window_id, 77);
            Some(false)
        });
        assert_eq!(same, (WindowOwner::SamePid, Some(false), Some(desc(42))));
        assert_eq!(space_calls, 1);
    }

    #[test]
    fn bounds_numbers_preserve_finite_values_and_default_non_finite_or_missing_values() {
        use core_foundation::{
            base::TCFType, dictionary::CFDictionary, number::CFNumber, string::CFString,
        };

        let bounds = CFDictionary::from_CFType_pairs(&[
            (
                CFString::new("X").as_CFType(),
                CFNumber::from(12.5).as_CFType(),
            ),
            (
                CFString::new("Y").as_CFType(),
                CFNumber::from(f64::INFINITY).as_CFType(),
            ),
            (
                CFString::new("Width").as_CFType(),
                CFNumber::from(f64::NAN).as_CFType(),
            ),
            (
                CFString::new("Height").as_CFType(),
                CFNumber::from(f64::NEG_INFINITY).as_CFType(),
            ),
        ]);
        let bounds = unsafe { CFDictionary::wrap_under_get_rule(bounds.as_concrete_TypeRef()) };

        assert_eq!(get_bounds_num(&bounds, "X"), 12.5);
        assert_eq!(get_bounds_num(&bounds, "Y"), 0.0);
        assert_eq!(get_bounds_num(&bounds, "Width"), 0.0);
        assert_eq!(get_bounds_num(&bounds, "Height"), 0.0);
        assert_eq!(get_bounds_num(&bounds, "Missing"), 0.0);
    }

    #[test]
    fn space_membership_stays_unknown_without_either_side() {
        assert_eq!(window_on_current_space(None, Some(4)), None);
        assert_eq!(window_on_current_space(Some(&[4]), None), None);
    }

    #[test]
    fn per_window_current_space_is_the_one_used_for_membership() {
        let mut secondary_display_window = window(42, 800, "TextEdit");
        apply_window_space_metadata(&mut secondary_display_window, Some(vec![2, 4]), Some(4));

        assert_eq!(secondary_display_window.on_current_space, Some(true));
    }

    fn window(window_id: u32, pid: i32, app_name: &str) -> WindowInfo {
        WindowInfo {
            window_id,
            pid,
            app_name: app_name.into(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.,
                y: 580.,
                width: 500.,
                height: 500.,
            },
            layer: 0,
            z_index: Some(1),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
            kind: Default::default(),
        }
    }

    fn surface(
        window_id: u32,
        pid: i32,
        title: &str,
        layer: i32,
        x: f64,
        y: f64,
    ) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "Google Chrome".into(),
            title: title.into(),
            bounds: WindowBounds {
                x,
                y,
                width: 200.,
                height: 100.,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        }
    }

    /// Chrome's main window at (0, 0), 1200 x 900.
    fn chrome_main() -> WindowDescription {
        WindowDescription {
            bounds: WindowBounds {
                x: 0.,
                y: 0.,
                width: 1200.,
                height: 900.,
            },
            ..surface(10, 42, "Issue 4242", 0, 0., 0.)
        }
    }

    #[test]
    fn an_untitled_same_app_popup_covers_the_point_under_it() {
        // The omnibox dropdown: an untitled layer-0 window of Chrome's pid.
        let popup = surface(11, 42, "", 0, 100., 50.);
        let windows = [popup.clone(), chrome_main()];
        assert_eq!(surface_over_in(&windows, 42, 10, 150., 80.), Some(popup));
        // Outside the popup the main window is on top.
        assert_eq!(surface_over_in(&windows, 42, 10, 150., 400.), None);
    }

    #[test]
    fn a_same_app_menu_window_covers_the_point_under_it() {
        // A context menu sits at kCGPopUpMenuWindowLevel and keeps its title empty.
        let menu = surface(12, 42, "", MENU_WINDOW_LAYER, 300., 60.);
        let windows = [menu.clone(), chrome_main()];
        assert_eq!(surface_over_in(&windows, 42, 10, 310., 70.), Some(menu));
    }

    #[test]
    fn only_surfaces_in_front_of_the_target_and_of_its_app_count() {
        let behind = surface(11, 42, "", 0, 100., 50.);
        assert_eq!(
            surface_over_in(&[chrome_main(), behind], 42, 10, 150., 80.),
            None,
            "a popup behind the target does not cover it"
        );
        let other_app = surface(20, 99, "", MENU_WINDOW_LAYER, 100., 50.);
        assert_eq!(
            surface_over_in(&[other_app, chrome_main()], 42, 10, 150., 80.),
            None,
            "another app's window is what background input routes past"
        );
        let sibling = surface(13, 42, "Second document", 0, 100., 50.);
        assert_eq!(
            surface_over_in(&[sibling, chrome_main()], 42, 10, 150., 80.),
            None,
            "a titled sibling window is a target of its own, not a popup"
        );
        assert_eq!(
            surface_over_in(&[chrome_main()], 42, 99, 150., 80.),
            None,
            "a target that is not on screen has nothing over it"
        );
    }

    #[test]
    fn mouse_hits_reach_the_target_or_a_menu_below_overlays() {
        let overlay = surface(11, 42, "", MENU_WINDOW_LAYER, 100., 50.);
        let other_app = surface(20, 99, "Other app", 0, 100., 50.);
        let menu = surface(12, 42, "", 0, 100., 50.);
        let windows = [overlay, other_app, menu, chrome_main()];
        for (first_hit, expected) in [(10, 10), (11, 11), (20, 10), (20, 12)] {
            let resolved = mouse_hit_in(&windows, 42, 10, 150., 80., |below| match below {
                0 => Some(first_hit),
                20 => Some(expected),
                _ => panic!("unexpected hit-test boundary {below}"),
            });
            assert_eq!(resolved.map(|window| window.window_id), Some(expected));
        }
    }

    #[test]
    fn absent_or_inconsistent_mouse_hits_do_not_confirm_pass_through() {
        let other_app = surface(20, 99, "Other app", 0, 100., 50.);
        let overlay = surface(11, 42, "", 0, 100., 50.);
        let behind = surface(21, 99, "Behind", 0, 100., 50.);
        let windows = [other_app, overlay, chrome_main(), behind];
        for unresolved in [None, Some(20), Some(21), Some(999)] {
            assert_eq!(
                mouse_hit_in(&windows, 42, 10, 150., 80., |below| match below {
                    0 => Some(20),
                    20 => unresolved,
                    _ => panic!("unexpected hit-test boundary {below}"),
                }),
                None
            );
        }
    }

    #[test]
    fn resolve_surface_over_guards_graphic_access_and_prefers_appkit_then_skylight() {
        let overlay = surface(11, 42, "", MENU_WINDOW_LAYER, 100., 50.);
        let menu = surface(12, 42, "", 0, 100., 50.);
        let target = chrome_main();
        let windows = [overlay.clone(), menu.clone(), target.clone()];
        let gui = PopupProbe {
            pid: 42,
            target: 10,
            x: 150.,
            y: 80.,
            has_graphic_access: true,
        };
        let headless = PopupProbe {
            has_graphic_access: false,
            ..gui
        };

        // Without graphic access, neither AppKit nor SkyLight runs; fail closed.
        let res = resolve_surface_over(
            &windows,
            headless,
            || panic!("AppKit must not run without graphic access"),
            |_| panic!("SkyLight must not run without graphic access"),
        );
        assert_eq!(res, Some(overlay.clone()));

        // No geometric popup candidate: neither backend runs.
        let outside = PopupProbe { y: 400., ..gui };
        let res = resolve_surface_over(
            &windows,
            outside,
            || panic!("AppKit must not run without a popup candidate"),
            |_| panic!("SkyLight must not run without a popup candidate"),
        );
        assert_eq!(res, None);

        // AppKit ran and hit target: allow click without calling SkyLight.
        let res = resolve_surface_over(
            &windows,
            gui,
            || Some(Some(target)),
            |_| panic!("SkyLight must not run after AppKit returned a result"),
        );
        assert_eq!(res, None);

        // AppKit ran and hit a real popup below the overlay: refuse with that popup.
        let res = resolve_surface_over(
            &windows,
            gui,
            || Some(Some(menu.clone())),
            |_| panic!("SkyLight must not run after AppKit returned a result"),
        );
        assert_eq!(res, Some(menu.clone()));

        // AppKit ran and could not confirm a consistent hit: fail closed without SkyLight.
        let res = resolve_surface_over(
            &windows,
            gui,
            || Some(None),
            |_| panic!("SkyLight must not run after AppKit ran and returned None"),
        );
        assert_eq!(res, Some(overlay.clone()));

        // AppKit unavailable (no NSApp / unpumped main queue / timed out):
        // SkyLight skips click-through overlays, reports real popups, or fails closed.
        assert_eq!(
            resolve_surface_over(&windows, gui, || None, |_| Some(10)),
            None
        );
        assert_eq!(
            resolve_surface_over(&windows, gui, || None, |_| Some(12)),
            Some(menu)
        );
        assert_eq!(
            resolve_surface_over(&windows, gui, || None, |_| None),
            Some(overlay)
        );
    }

    #[test]
    fn appkit_mouse_hit_skips_immediately_without_main_queue() {
        let overlay = surface(11, 42, "", MENU_WINDOW_LAYER, 100., 50.);
        let windows = vec![overlay, chrome_main()];
        let started = std::time::Instant::now();
        let hit = std::thread::spawn(move || appkit_mouse_hit(&windows, 42, 10, 150., 80.))
            .join()
            .unwrap();
        assert_eq!(hit, None);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(50),
            "must skip AppKit dispatch instead of stalling 100ms: {:?}",
            started.elapsed()
        );
        assert!(!crate::ax::main_thread::main_queue_stalled());
    }

    #[test]
    fn the_topmost_window_at_a_point_counts_floating_layers() {
        let panel = surface(20, 99, "", 3, 100., 50.);
        let overlay = surface(30, 7, "", 25, 100., 50.);
        let transparent = WindowDescription {
            alpha: 0.0,
            ..surface(22, 99, "", 0, 100., 50.)
        };
        let windows = [overlay, transparent, panel, chrome_main()];
        assert_eq!(topmost_in(&windows, 150., 80., 7), Some(20));
        assert_eq!(topmost_in(&windows, 150., 400., 7), Some(10));
        assert_eq!(topmost_in(&windows, 5000., 5000., 7), None);
    }

    #[test]
    fn invisible_or_degenerate_surfaces_do_not_cover_the_point() {
        let transparent = WindowDescription {
            alpha: 0.0,
            ..surface(11, 42, "", 0, 100., 50.)
        };
        let helper = WindowDescription {
            bounds: WindowBounds {
                x: 150.,
                y: 80.,
                width: 1.,
                height: 1.,
            },
            ..surface(12, 42, "", 0, 0., 0.)
        };
        assert_eq!(
            surface_over_in(&[transparent, helper, chrome_main()], 42, 10, 150., 80.),
            None
        );
    }

    fn sized(window_id: u32, pid: i32, x: f64, y: f64, side: (f64, f64)) -> WindowDescription {
        WindowDescription {
            bounds: WindowBounds {
                x,
                y,
                width: side.0,
                height: side.1,
            },
            ..surface(window_id, pid, "Window", 0, 0., 0.)
        }
    }

    /// The roster measured in issue #3909: TextEdit's real window, the 66x20
    /// indicator in front of it, and the theme-widget service's 14x14 control
    /// on the indicator. Only the indicator is classified.
    #[test]
    fn the_window_hosting_a_theme_widget_is_the_sharing_indicator() {
        const TEXTEDIT: i32 = 758;
        const SERVICE: i32 = 900;
        let windows = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            sized(10871, TEXTEDIT, 100., 200., (66., 20.)),
            sized(10870, TEXTEDIT, 0., 0., (800., 600.)),
        ];
        let ids = sharing_indicators_in(&windows, |pid| pid == SERVICE);
        assert_eq!(ids, std::collections::HashSet::from([10871]));

        // Without the service no window is an indicator, and a widget no
        // window contains marks none.
        assert!(sharing_indicators_in(&windows, |_| false).is_empty());
        let stray = [
            sized(20, SERVICE, 2000., 2000., (14., 14.)),
            windows[2].clone(),
        ];
        assert!(sharing_indicators_in(&stray, |pid| pid == SERVICE).is_empty());
    }

    /// The service also hosts controls inside ordinary app windows (four on
    /// the roster measured in #3910). A full-size host, or one off layer 0,
    /// is not an indicator.
    /// #3910 measured the indicator while macOS retained it off screen; it
    /// is classified the same way, whatever order the windows come in.
    #[test]
    fn an_off_screen_indicator_is_still_the_sharing_indicator() {
        const TEXTEDIT: i32 = 758;
        const SERVICE: i32 = 900;
        let off = |window: WindowDescription| WindowDescription {
            is_on_screen: false,
            ..window
        };
        let windows = [
            off(sized(10870, TEXTEDIT, 0., 0., (800., 600.))),
            off(sized(10871, TEXTEDIT, 100., 200., (66., 20.))),
            off(sized(20, SERVICE, 103., 203., (14., 14.))),
        ];
        let ids = sharing_indicators_in(&windows, |pid| pid == SERVICE);
        assert_eq!(ids, std::collections::HashSet::from([10871]));
    }

    #[test]
    fn a_full_size_or_accessory_host_is_not_a_sharing_indicator() {
        const APP: i32 = 758;
        const SERVICE: i32 = 900;
        let full_size = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            sized(10870, APP, 0., 0., (800., 600.)),
        ];
        assert!(sharing_indicators_in(&full_size, |pid| pid == SERVICE).is_empty());
        let accessory = [
            sized(20, SERVICE, 103., 203., (14., 14.)),
            WindowDescription {
                layer: 3,
                ..sized(10871, APP, 100., 200., (66., 20.))
            },
        ];
        assert!(sharing_indicators_in(&accessory, |pid| pid == SERVICE).is_empty());
    }

    #[test]
    fn z_index_follows_on_screen_order_when_all_windows_order_disagrees() {
        let mut windows = [30, 20, 40, 10].map(|id| window(id, 800, "TextEdit"));
        apply_live_z_order(&mut windows, &[10, 20]);
        let z: Vec<_> = windows.iter().map(|w| (w.window_id, w.z_index)).collect();
        assert_eq!(z, [(30, None), (20, Some(0)), (40, None), (10, Some(1))]);
    }

    #[test]
    fn normalizing_keeps_null_and_renumbers_the_rest_contiguously() {
        let mut windows = [1, 2, 3, 4].map(|id| window(id, 800, "TextEdit"));
        for (window, z) in windows.iter_mut().zip([Some(5), None, Some(2), Some(9)]) {
            window.z_index = z;
        }
        normalize_z_indices(&mut windows);
        assert_eq!(
            windows.map(|w| w.z_index),
            [Some(1), None, Some(0), Some(2)]
        );
    }

    #[test]
    fn on_screen_enumeration_keeps_its_own_order() {
        let mut windows = [7, 3, 5].map(|id| window(id, 800, "TextEdit"));
        apply_live_z_order(&mut windows, &[7, 3, 5]);
        assert_eq!(windows.map(|w| w.z_index), [Some(2), Some(1), Some(0)]);
    }

    #[test]
    fn layer0_windows_win_over_accessory_windows() {
        let accessory = WindowInfo {
            layer: 3,
            ..window(41, 800, "TextEdit")
        };
        let mut windows = vec![accessory, window(42, 800, "TextEdit")];
        prefer_layer0(&mut windows);
        assert_eq!(
            windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
            [42]
        );
    }

    #[test]
    fn accessory_only_app_keeps_its_accessory_windows() {
        let mut windows = vec![WindowInfo {
            layer: 3,
            ..window(194, 800, "OnboardingApp")
        }];
        prefer_layer0(&mut windows);
        assert_eq!(
            windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
            [194]
        );
    }

    #[test]
    fn menu_close_polling_keeps_an_unreadable_window_list_unknown() {
        let timeout = std::time::Duration::from_millis(100);
        assert_eq!(poll_until_no_menu(|| Some(0), timeout), Some(true));
        assert_eq!(poll_until_no_menu(|| None, timeout), None);
        assert_eq!(poll_until_no_menu(|| Some(1), timeout), Some(false));
        let mut reads = [Some(1), Some(0)].into_iter();
        assert_eq!(
            poll_until_no_menu(|| reads.next().flatten(), timeout),
            Some(true)
        );
    }

    /// Issue #2237: TextEdit's Open panel is a layer-0 CGWindow owned by
    /// `com.apple.appkit.xpc.openAndSavePanelService`, not by TextEdit. The
    /// caller must be told the real owner pid, not handed TextEdit's menu bar.
    #[test]
    fn owner_detects_out_of_process_panel_host() {
        let panel = WindowDescription {
            app_name: "Open and Save Panel Service".into(),
            ..surface(42, 900, "", 0, 0., 0.)
        };
        assert_eq!(
            window_owner(Some(panel.clone()), 800),
            WindowOwner::ForeignPid {
                owner_pid: 900,
                owner_app_name: "Open and Save Panel Service".into(),
            }
        );
        assert_eq!(window_owner(Some(panel), 900), WindowOwner::SamePid);
        // A stale id: the panel was dismissed.
        assert_eq!(window_owner(None, 900), WindowOwner::Unknown);
    }

    #[test]
    fn panel_keys_require_a_unique_service_over_the_addressed_frame() {
        let mut frame = window(20684, 800, "Google Chrome");
        frame.bounds.x = -1200.;
        frame.layer = MODAL_PANEL_LAYER;
        let mut service = frame.clone();
        service.window_id = 20685;
        service.pid = 900;
        let mut windows = vec![window(11, 800, "Google Chrome"), frame, service];
        let recipient =
            |rows: &[WindowInfo], id| panel_key_recipient_in(rows, 800, id, |pid| pid == 900);
        assert_eq!(recipient(&windows, 20684), Some(900));
        assert_eq!(recipient(&windows, 11), None);
        assert_eq!(recipient(&windows, 20685), None);
        assert_eq!(
            panel_key_recipient_in(&windows, 800, 20684, |_| false),
            None
        );
        windows[2].bounds.x += 1.;
        assert_eq!(recipient(&windows, 20684), None);
        windows[2].bounds.x -= 1.;
        windows[2].layer = 0;
        assert_eq!(recipient(&windows, 20684), None);
        windows[2].layer = MODAL_PANEL_LAYER;
        let mut other = windows[2].clone();
        other.pid = 901;
        other.window_id = 20686;
        windows.push(other);
        assert_eq!(panel_key_recipient_in(&windows, 800, 20684, |_| true), None);
    }

    #[test]
    fn a_window_the_panel_service_shadows_is_an_open_save_panel() {
        const APP: i32 = 10;
        const SERVICE: i32 = 20;
        let service = |pid| pid == SERVICE;
        let target = cover_window(1, APP, 0, 1.0, 0.0);
        let mut shadow = WindowDescription {
            app_name: "Open and Save Panel Service".into(),
            // WindowServer omits the on-screen flag on the panel service's shadow window.
            is_on_screen: false,
            ..cover_window(2, SERVICE, 0, 1.0, 0.0)
        };
        assert!(is_open_save_panel_in(&[shadow.clone()], &target, service));

        // Raw descriptions keep non-layer-0 windows; a higher-layer panel service
        // shadow at the same bounds still fails closed.
        shadow.layer = MODAL_PANEL_LAYER;
        assert!(is_open_save_panel_in(&[shadow.clone()], &target, service));
        shadow.layer = 0;

        // Same-PID siblings sharing the bounds do not mark the window as a panel.
        let same_pid = cover_window(3, APP, 0, 1.0, 0.0);
        assert!(!is_open_save_panel_in(&[same_pid], &target, service));

        // Unmatched bounds do not match and never probe `is_panel_service`.
        shadow.bounds.x += 1.0;
        let probed = std::cell::RefCell::new(Vec::new());
        assert!(!is_open_save_panel_in(&[shadow.clone()], &target, |pid| {
            probed.borrow_mut().push(pid);
            pid == SERVICE
        }));
        assert_eq!(probed.into_inner(), vec![APP]);

        // Other apps' windows of the same bounds do not match.
        shadow.bounds.x -= 1.0;
        shadow.pid = 30;
        assert!(!is_open_save_panel_in(&[shadow], &target, service));

        // The service's own window needs no shadow.
        let owned = WindowDescription {
            pid: SERVICE,
            ..target
        };
        assert!(is_open_save_panel_in(&[], &owned, service));
    }

    #[test]
    fn panel_service_cache_hits_and_invalidates_on_pid_reuse_ttl_and_capacity() {
        let cache = Mutex::new(PanelServiceCache::new());
        let t0 = Instant::now();
        let panel_path = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/\
             com.apple.appkit.xpc.openAndSavePanelService.xpc/Contents/MacOS/\
             com.apple.appkit.xpc.openAndSavePanelService";
        let safari_path = "/Applications/Safari.app/Contents/MacOS/Safari";

        assert!(!is_open_save_panel_service_with(
            &cache,
            0,
            t0,
            |_| panic!("pid <= 0 must not query stamp"),
            |_| panic!("pid <= 0 must not query path"),
        ));
        assert!(!is_open_save_panel_service_with(
            &cache,
            100,
            t0,
            |_| Some((1, 2)),
            |_| Some(safari_path.to_owned()),
        ));
        // Same (pid, stamp) within TTL returns cached negative result.
        assert!(!is_open_save_panel_service_with(
            &cache,
            100,
            t0 + Duration::from_secs(30),
            |_| Some((1, 2)),
            |_| panic!("cached negative panel service result must hit"),
        ));
        // PID reuse (different start stamp) invalidates immediately.
        assert!(is_open_save_panel_service_with(
            &cache,
            100,
            t0 + Duration::from_secs(31),
            |_| Some((1, 3)),
            |_| Some(panel_path.to_owned()),
        ));
        assert!(is_open_save_panel_service_with(
            &cache,
            100,
            t0 + Duration::from_secs(60),
            |_| Some((1, 3)),
            |_| panic!("cached positive panel service result must hit"),
        ));
        // TTL expiry refreshes even when stamp is unchanged.
        assert!(!is_open_save_panel_service_with(
            &cache,
            100,
            t0 + Duration::from_secs(91),
            |_| Some((1, 3)),
            |_| Some(safari_path.to_owned()),
        ));
        // Missing executable path is not cached.
        assert!(!is_open_save_panel_service_with(
            &cache,
            101,
            t0,
            |_| Some((9, 9)),
            |_| None,
        ));
        assert!(is_open_save_panel_service_with(
            &cache,
            101,
            t0,
            |_| Some((9, 9)),
            |_| Some(panel_path.to_owned()),
        ));
        // LRU capacity eviction keeps cache bounded.
        let mut guard = cache.lock().unwrap();
        guard.entries.clear();
        for pid in 1..=(MAX_PANEL_SERVICE_CACHE_ENTRIES as i32 + 1) {
            guard.remember(pid, (1, pid as u64), false, t0);
        }
        assert_eq!(guard.entries.len(), MAX_PANEL_SERVICE_CACHE_ENTRIES);
        assert!(!guard.entries.contains_key(&1));
    }

    #[test]
    fn panel_sheet_is_the_focused_sheet_of_the_addressed_window() {
        use crate::ax::exact_target::AxWindowId;
        let plain = AxWindowId::window(50);
        let sheet = AxWindowId::sheet(60, 50);
        // A sheet answers to its parent, so keys addressed to the parent
        // while the sheet is focused belong to the sheet.
        assert_eq!(panel_sheet(sheet, Some(50), true), Some(60));
        assert_eq!(panel_sheet(sheet, None, true), Some(60));
        // Another window addressed: its keys are not the sheet's.
        assert_eq!(panel_sheet(sheet, Some(51), true), None);
        // An ordinary window skips the window-list read when sheet_only.
        assert_eq!(panel_sheet(plain, Some(50), true), None);
        assert_eq!(panel_sheet(plain, Some(50), false), Some(50));
    }

    #[test]
    fn panel_service_windows_are_found_even_when_not_on_screen() {
        // WindowServer lists the service's windows as off screen while its
        // panel is showing, so the lookup must not require is_on_screen.
        let mut frame = window(1253, 800, "Google Chrome");
        frame.is_on_screen = true;
        let mut service = frame.clone();
        service.window_id = 1251;
        service.pid = 900;
        service.is_on_screen = false;
        assert_eq!(
            panel_key_recipient_in(&[frame, service], 800, 1253, |pid| pid == 900),
            Some(900)
        );
    }

    #[test]
    fn has_listed_on_screen_window_ignores_offscreen_helpers_and_non_panel_layers() {
        let desc = |pid, layer, is_on_screen, alpha, width, height| WindowDescription {
            window_id: 1,
            pid,
            app_name: "TextEdit".into(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width,
                height,
            },
            layer,
            is_on_screen,
            alpha,
        };

        // Off-screen 500x500 helper (#4525), 1x1 shim, transparent modal layer,
        // status-bar layer, and another pid's window do not count as visible.
        assert!(!has_listed_on_screen_window(
            &[
                desc(100, 0, false, 1.0, 500.0, 500.0),
                desc(100, 0, true, 1.0, 1.0, 1.0),
                desc(100, MODAL_PANEL_LAYER, true, 0.0, 400.0, 300.0),
                desc(100, MODAL_PANEL_LAYER, true, 1.0, 20.0, 20.0),
                desc(100, 25, true, 1.0, 100.0, 24.0),
                desc(200, 0, true, 1.0, 586.0, 488.0),
            ],
            100,
        ));
        assert!(has_listed_on_screen_window(
            &[desc(100, 0, true, 1.0, 586.0, 488.0)],
            100,
        ));
        assert!(has_listed_on_screen_window(
            &[desc(100, MODAL_PANEL_LAYER, true, 1.0, 400.0, 300.0)],
            100,
        ));
    }

    #[test]
    fn on_screen_windows_captures_once_and_re_captures_after_clear() {
        let mut cache = OnScreenWindows::default();
        assert!(cache.as_deref().is_none());

        let mut calls = 0usize;
        let first_ptr = {
            let slice = cache.get_or_capture_with(|| {
                calls += 1;
                vec![cover_window(10, 42, 0, 1.0, 0.0)]
            });
            assert_eq!(slice.len(), 1);
            slice.as_ptr()
        };
        assert_eq!(calls, 1);

        let second_ptr = cache
            .get_or_capture_with(|| panic!("second read must reuse the cached snapshot"))
            .as_ptr();
        assert_eq!(first_ptr, second_ptr);
        assert_eq!(cache.as_deref().expect("cached").len(), 1);

        // Clearing before a mutating or sleeping step forces a fresh read.
        cache.clear();
        assert!(cache.as_deref().is_none());
        let refreshed = cache.get_or_capture_with(|| {
            calls += 1;
            vec![
                cover_window(10, 42, 0, 1.0, 0.0),
                cover_window(11, 42, 0, 1.0, 200.0),
            ]
        });
        assert_eq!(calls, 2);
        assert_eq!(refreshed.len(), 2);
    }

    #[test]
    fn frontmost_visible_layer0_window_id_picks_first_on_screen_layer0() {
        let mut off_screen = cover_window(1, 42, 0, 1.0, 0.0);
        off_screen.is_on_screen = false;
        let windows = vec![
            cover_window(2, 99, 0, 1.0, 0.0),
            cover_window(3, 42, 101, 1.0, 0.0),
            off_screen,
            cover_window(4, 42, 0, 1.0, 0.0),
            cover_window(5, 42, 0, 1.0, 0.0),
        ];
        assert_eq!(frontmost_visible_layer0_window_id(&windows, 42), Some(4));
        assert_eq!(frontmost_visible_layer0_window_id(&windows, 7), None);
    }

    #[test]
    fn action_window_snapshot_deduplicates_reads_and_clears_on_mutation() {
        let make = |window_id, pid, layer| WindowDescription {
            window_id,
            pid,
            app_name: "Safari".into(),
            title: "Start Page".into(),
            bounds: WindowBounds {
                x: 10.0,
                y: 20.0,
                width: 800.0,
                height: 600.0,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        };
        let mut snap = ActionWindowSnapshot::default();
        assert_eq!(snap.cached_front_process_pid(), None);
        assert_eq!(snap.cached_window_description(42), None);

        // Front process is fetched once and cached for both Some and None.
        let mut front_calls = 0usize;
        assert_eq!(
            snap.front_process_pid_with(|| {
                front_calls += 1;
                Some(100)
            }),
            Some(100)
        );
        assert_eq!(
            snap.front_process_pid_with(|| panic!("front_process_pid must be cached")),
            Some(100)
        );
        assert_eq!(snap.cached_front_process_pid(), Some(Some(100)));
        assert_eq!(front_calls, 1);

        // Window description is fetched once and cached for both Some and None.
        let mut desc_calls = 0usize;
        let first = snap.window_description_with(42, |id| {
            desc_calls += 1;
            Some(make(id, 100, 0))
        });
        assert_eq!(first.as_ref().map(|w| w.window_id), Some(42));
        let second = snap.window_description_with(42, |_| panic!("describe_window must be cached"));
        assert_eq!(second.as_ref().map(|w| w.window_id), Some(42));
        assert_eq!(desc_calls, 1);
        assert!(snap
            .window_description_with(999, |_| {
                desc_calls += 1;
                None
            })
            .is_none());
        assert!(snap
            .window_description_with(999, |_| panic!("missing description must be cached"))
            .is_none());
        assert_eq!(desc_calls, 2);

        // Already-captured on-screen list satisfies layer >= 0 lookups without IPC,
        // while layer < 0 still falls back to describe_window.
        let _ = snap
            .on_screen_mut()
            .get_or_capture_with(|| vec![make(77, 200, 0), make(78, 200, -1)]);
        assert_eq!(snap.cached_window_description(77).map(|w| w.pid), Some(200));
        assert_eq!(snap.cached_window_description(78), None);
        assert_eq!(
            snap.window_description_with(77, |_| panic!("must reuse on_screen entry"))
                .map(|w| w.pid),
            Some(200)
        );

        // Mutation invalidates all cached fields, and None frontmost is cached too.
        snap.invalidate_after_mutation();
        assert_eq!(snap.cached_front_process_pid(), None);
        assert_eq!(snap.cached_window_description(42), None);
        assert!(snap.on_screen().as_deref().is_none());
        assert!(current_user_pids()
            .expect("proc_listpids(PROC_UID_ONLY)")
            .contains(&(std::process::id() as i32)));
        assert_eq!(snap.front_process_pid_with(|| None), None);
        assert_eq!(snap.cached_front_process_pid(), Some(None));
        assert_eq!(
            snap.front_process_pid_with(|| panic!("None frontmost must be cached")),
            None
        );
    }

    #[test]
    fn on_screen_windows_clears_when_epoch_advances() {
        let win = cover_window(10, 42, 0, 1.0, 0.0);
        let mut cache = OnScreenWindows::from_captured(vec![win.clone()], (3, 7));
        assert_eq!(cache.as_deref().map(<[_]>::len), Some(1));

        // Matching (windows_epoch, epoch) retains the snapshot.
        cache.clear_if_stale((3, 7));
        assert_eq!(cache.as_deref().map(<[_]>::len), Some(1));

        // Advancing windows_epoch clears the snapshot.
        cache.clear_if_stale((4, 7));
        assert!(cache.as_deref().is_none());

        // Advancing epoch alone also clears the snapshot.
        let mut cache = OnScreenWindows::from_captured(vec![win.clone()], (3, 7));
        cache.clear_if_stale((3, 8));
        assert!(cache.as_deref().is_none());

        // Unstamped snapshots (`captured_at == None`) are also cleared as unvalidated.
        let mut unstamped = OnScreenWindows::default();
        let _ = unstamped.get_or_capture_with(|| vec![win]);
        assert!(unstamped.as_deref().is_some());
        unstamped.clear_if_stale((3, 7));
        assert!(unstamped.as_deref().is_none());
    }

    #[test]
    fn action_window_snapshot_focused_window_requires_connected_and_matching_epoch() {
        let focused = crate::ax::exact_target::AxWindowId::window(55);
        let mut snap = ActionWindowSnapshot::default();
        assert_eq!(snap.cached_focused_window_at(true, 10), None);

        snap.seed_focused_window(Some(focused), 10);
        assert_eq!(snap.cached_focused_window_at(true, 10), Some(focused));
        assert_eq!(snap.cached_focused_window_at(false, 10), None);
        assert_eq!(snap.cached_focused_window_at(true, 11), None);

        snap.invalidate_after_mutation();
        assert_eq!(snap.cached_focused_window_at(true, 10), None);
    }

    #[test]
    fn current_user_pids_retries_on_full_buffer_and_fails_closed() {
        let pid_size = std::mem::size_of::<i32>();

        // Fits on first try; filters non-positive PIDs.
        let ok = current_user_pids_with(|buf| match buf {
            None => Some(2 * pid_size),
            Some(slice) => {
                slice[0] = 0;
                slice[1] = -3;
                slice[2] = 42;
                Some(3 * pid_size)
            }
        });
        assert_eq!(ok, Some(vec![42]));

        // Full buffer on first attempt retries with a strictly larger buffer.
        let mut seen_caps = Vec::new();
        let retried = current_user_pids_with(|buf| match buf {
            None => Some(4 * pid_size),
            Some(slice) => {
                seen_caps.push(slice.len());
                if seen_caps.len() == 1 {
                    Some(std::mem::size_of_val(slice))
                } else {
                    slice[0] = 99;
                    Some(pid_size)
                }
            }
        });
        assert_eq!(retried, Some(vec![99]));
        assert_eq!(seen_caps.len(), 2);
        assert!(seen_caps[1] > seen_caps[0]);

        // Full buffer on both attempts fails closed (`None`).
        let mut attempts = 0usize;
        let truncated = current_user_pids_with(|buf| match buf {
            None => Some(4 * pid_size),
            Some(slice) => {
                attempts += 1;
                Some(std::mem::size_of_val(slice))
            }
        });
        assert_eq!(attempts, 2);
        assert_eq!(truncated, None);

        // Query error fails closed.
        assert_eq!(current_user_pids_with(|_| None), None);
    }

    #[test]
    fn menu_window_ids_in_filters_on_screen_menus_and_treats_empty_as_unknown() {
        assert_eq!(menu_window_ids_in(&[], 42), None);
        let mut off_screen_menu = cover_window(12, 42, MENU_WINDOW_LAYER, 1.0, 0.0);
        off_screen_menu.is_on_screen = false;
        let windows = vec![
            cover_window(10, 42, 0, 1.0, 0.0),
            cover_window(11, 42, MENU_WINDOW_LAYER, 1.0, 0.0),
            off_screen_menu,
            cover_window(13, 99, MENU_WINDOW_LAYER, 1.0, 0.0),
        ];
        assert_eq!(menu_window_ids_in(&windows, 42), Some(vec![11]));
        assert_eq!(menu_window_ids_in(&windows, 7), Some(vec![]));
    }

    #[test]
    fn should_fetch_live_z_order_only_for_ordered_all_window_queries() {
        assert!(!should_fetch_live_z_order(
            kCGWindowListExcludeDesktopElements,
            true,
            0
        ));
        assert!(!should_fetch_live_z_order(
            kCGWindowListExcludeDesktopElements,
            true,
            1
        ));
        assert!(should_fetch_live_z_order(
            kCGWindowListExcludeDesktopElements,
            true,
            2
        ));
        assert!(!should_fetch_live_z_order(
            kCGWindowListExcludeDesktopElements,
            false,
            5
        ));
        assert!(!should_fetch_live_z_order(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            true,
            5
        ));
        let mut results = vec![
            WindowInfo {
                window_id: 1,
                pid: 42,
                app_name: "App".into(),
                title: "Off".into(),
                bounds: WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 100.0,
                    height: 100.0,
                },
                layer: 0,
                z_index: None,
                is_on_screen: false,
                current_space_id: None,
                on_current_space: None,
                space_ids: None,
                kind: WindowKind::Normal,
            },
            WindowInfo {
                window_id: 2,
                pid: 42,
                app_name: "App".into(),
                title: "On".into(),
                bounds: WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 100.0,
                    height: 100.0,
                },
                layer: 0,
                z_index: None,
                is_on_screen: true,
                current_space_id: None,
                on_current_space: None,
                space_ids: None,
                kind: WindowKind::Normal,
            },
        ];
        let on_screen_ids: Vec<u32> = results
            .iter()
            .filter(|w| w.is_on_screen)
            .map(|w| w.window_id)
            .collect();
        apply_live_z_order(&mut results, &on_screen_ids);
        normalize_z_indices(&mut results);
        assert_eq!(results[0].z_index, None);
        assert_eq!(results[1].z_index, Some(0));
    }

    #[test]
    fn shared_on_screen_snapshot_reused_for_popup_occlusion_detection() {
        let mut cache = OnScreenWindows::default();
        let mut calls = 0usize;
        let popup = cover_window(50, 42, 101, 1.0, 0.0);
        let target = WindowDescription {
            title: "Main".into(),
            ..cover_window(10, 42, 0, 1.0, 0.0)
        };
        let capture = || {
            calls += 1;
            vec![popup.clone(), target.clone()]
        };

        let first = resolve_surface_over(
            cache.get_or_capture_with(capture),
            PopupProbe {
                pid: 42,
                target: 10,
                x: 50.0,
                y: 50.0,
                has_graphic_access: false,
            },
            || None,
            |_| None,
        );
        assert_eq!(first.map(|w| w.window_id), Some(50));

        // Second check against the same snapshot does not recapture.
        let second = resolve_surface_over(
            cache.get_or_capture_with(|| panic!("must reuse shared snapshot")),
            PopupProbe {
                pid: 42,
                target: 10,
                x: 50.0,
                y: 50.0,
                has_graphic_access: false,
            },
            || None,
            |_| None,
        );
        assert_eq!(second.map(|w| w.window_id), Some(50));
        assert_eq!(calls, 1);
    }

    #[test]
    fn a_title_with_half_an_emoji_still_parses() {
        use core_foundation::{
            base::{CFType, TCFType},
            dictionary::CFDictionary,
            number::CFNumber,
            string::{CFString, CFStringCreateWithCharacters},
        };

        let cut = [0x48u16, 0x69, 0xD83D];
        let title = unsafe {
            CFString::wrap_under_create_rule(CFStringCreateWithCharacters(
                std::ptr::null(),
                cut.as_ptr(),
                cut.len() as _,
            ))
        };
        let window: CFDictionary<CFString, CFType> = CFDictionary::from_CFType_pairs(&[
            (
                CFString::new("kCGWindowNumber"),
                CFNumber::from(7i64).as_CFType(),
            ),
            (CFString::new("kCGWindowName"), title.as_CFType()),
        ]);

        let parsed = parse_description(window.as_CFTypeRef()).unwrap();
        assert_eq!((parsed.window_id, parsed.title.as_str()), (7, "Hi\u{FFFD}"));
    }

    #[test]
    fn window_ids_from_array_matches_parse_description_order_and_edge_cases() {
        use core_foundation::{
            array::CFArray,
            base::{CFTypeRef, TCFType},
            dictionary::CFDictionary,
            number::CFNumber,
            string::CFString,
        };
        use std::os::raw::c_void;

        let valid_first = CFDictionary::from_CFType_pairs(&[
            (
                CFString::new("kCGWindowNumber").as_CFType(),
                CFNumber::from(42i64).as_CFType(),
            ),
            (
                CFString::new("kCGWindowName").as_CFType(),
                CFString::new("Front").as_CFType(),
            ),
            (
                CFString::new("kCGWindowOwnerName").as_CFType(),
                CFString::new("App").as_CFType(),
            ),
        ]);
        let missing_number = CFDictionary::from_CFType_pairs(&[(
            CFString::new("kCGWindowName").as_CFType(),
            CFString::new("NoId").as_CFType(),
        )]);
        let wrong_number_type = CFDictionary::from_CFType_pairs(&[(
            CFString::new("kCGWindowNumber").as_CFType(),
            CFString::new("not-a-number").as_CFType(),
        )]);
        let valid_last = CFDictionary::from_CFType_pairs(&[(
            CFString::new("kCGWindowNumber").as_CFType(),
            CFNumber::from(9001i64).as_CFType(),
        )]);
        let non_dict = CFString::new("unexpected");

        let refs = [
            valid_first.as_CFTypeRef(),
            non_dict.as_CFTypeRef(),
            missing_number.as_CFTypeRef(),
            wrong_number_type.as_CFTypeRef(),
            valid_last.as_CFTypeRef(),
        ];
        let raw = CFArray::<CFTypeRef>::from_copyable(&refs);
        let expected: Vec<u32> = raw
            .iter()
            .filter_map(|item| parse_description(*item).map(|window| window.window_id))
            .collect();
        assert_eq!(expected, vec![42, 0, 0, 9001]);
        assert_eq!(window_ids_from_array(&raw), expected);

        let dict_type = CFDictionary::<*const c_void, *const c_void>::type_id();
        let number_type = CFNumber::type_id();
        let key = CFString::from_static_string("kCGWindowNumber");
        assert_eq!(
            parse_window_id(
                std::ptr::null(),
                dict_type,
                number_type,
                key.as_concrete_TypeRef() as *const c_void,
            ),
            None
        );
    }

    #[test]
    fn should_retain_all_descriptions_only_for_unfiltered_non_on_screen_pass() {
        assert!(should_retain_all_descriptions(
            kCGWindowListExcludeDesktopElements,
            true
        ));
        assert!(!should_retain_all_descriptions(
            kCGWindowListExcludeDesktopElements,
            false
        ));
        assert!(!should_retain_all_descriptions(
            kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements,
            true
        ));
        assert!(!should_retain_all_descriptions(0, true));
    }

    fn sample_cached_desc(
        window_id: u32,
        pid: i32,
        layer: i32,
        is_on_screen: bool,
    ) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "Demo".into(),
            title: "Main".into(),
            bounds: WindowBounds {
                x: 10.0,
                y: 20.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        }
    }

    #[test]
    fn window_description_cache_ttl_capacity_lru_and_generation_fencing() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(
            WINDOW_DESCRIPTION_CACHE_TTL,
            WINDOW_DESCRIPTION_CACHE_CAPACITY,
        );
        let gen0 = cache.fence();
        for id in 1..=(WINDOW_DESCRIPTION_CACHE_CAPACITY as u32) {
            cache.insert_at(sample_cached_desc(id, 42, 0, true), gen0, t0);
        }
        assert_eq!(cache.len(), WINDOW_DESCRIPTION_CACHE_CAPACITY);

        // Touch id=1 so id=2 becomes the least recently used entry.
        assert!(cache.get_at(1, t0 + Duration::from_millis(500)).is_some());
        cache.insert_at(
            sample_cached_desc(999, 42, 0, true),
            gen0,
            t0 + Duration::from_millis(500),
        );
        assert_eq!(cache.len(), WINDOW_DESCRIPTION_CACHE_CAPACITY);
        assert!(cache.get_at(1, t0 + Duration::from_millis(600)).is_some());
        assert!(cache.get_at(2, t0 + Duration::from_millis(600)).is_none());
        assert!(cache.get_at(999, t0 + Duration::from_millis(600)).is_some());

        // Entries expire strictly at TTL (2 s).
        assert!(cache
            .get_at(
                1,
                t0 + WINDOW_DESCRIPTION_CACHE_TTL - Duration::from_millis(1)
            )
            .is_some());
        assert!(cache.get_at(1, t0 + WINDOW_DESCRIPTION_CACHE_TTL).is_none());

        // Invalidation advances generation and blocks stale in-flight writes.
        let gen_before = cache.fence();
        cache.invalidate_all();
        assert_ne!(cache.fence().all_generation, gen_before.all_generation);
        assert_eq!(cache.len(), 0);
        cache.insert_at(sample_cached_desc(5, 42, 0, true), gen_before, t0);
        assert_eq!(cache.len(), 0);

        // Non-cacheable entries (zero bounds, layer < 0, null id) are rejected.
        let gen1 = cache.fence();
        let mut zero_bounds = sample_cached_desc(6, 42, 0, true);
        zero_bounds.bounds.width = 0.0;
        cache.insert_at(zero_bounds, gen1, t0);
        cache.insert_at(sample_cached_desc(7, 42, -1, true), gen1, t0);
        cache.insert_at(sample_cached_desc(0, 42, 0, true), gen1, t0);
        assert_eq!(cache.len(), 0);
    }

    #[test]
    fn cached_preflight_hits_with_zero_ipc_and_misses_or_invalidates_on_mismatch() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(
            WINDOW_DESCRIPTION_CACHE_TTL,
            WINDOW_DESCRIPTION_CACHE_CAPACITY,
        );
        let gen0 = cache.fence();
        let on_screen = sample_cached_desc(100, 42, 0, true);
        let off_screen = sample_cached_desc(101, 42, 0, false);
        let modal = sample_cached_desc(102, 42, 8, true);
        cache.insert_batch_at(
            vec![on_screen.clone(), off_screen.clone(), modal.clone()],
            gen0,
            t0,
            None,
        );

        // Fresh layer-0 on-screen hit + warm single-Space -> Some((SamePid, Some(true), Some(desc))).
        assert_eq!(
            try_cached_preflight_window_owner_with(
                &mut cache,
                t0 + Duration::from_secs(1),
                42,
                100,
                || true
            ),
            Some((WindowOwner::SamePid, Some(true), Some(on_screen.clone())))
        );

        // Cold/multi-Space misses so caller falls through to bounded live preflight.
        assert_eq!(
            try_cached_preflight_window_owner_with(
                &mut cache,
                t0 + Duration::from_secs(1),
                42,
                100,
                || false
            ),
            None
        );

        // Off-screen layer-0 misses (Space membership must be checked live).
        assert_eq!(
            try_cached_preflight_window_owner_with(
                &mut cache,
                t0 + Duration::from_secs(1),
                42,
                101,
                || panic!("off-screen must not assume single-Space hit")
            ),
            None
        );

        // Layer > 0 modal panel hits without querying Space (matches on_current_space_for_description).
        assert_eq!(
            try_cached_preflight_window_owner_with(
                &mut cache,
                t0 + Duration::from_secs(1),
                42,
                102,
                || panic!("non-layer-0 does not query Space")
            ),
            Some((WindowOwner::SamePid, None, Some(modal)))
        );

        // PID mismatch invalidates the cached entry immediately and misses.
        assert_eq!(
            try_cached_preflight_window_owner_with(
                &mut cache,
                t0 + Duration::from_secs(1),
                99,
                100,
                || true
            ),
            None
        );
        assert!(cache.get_at(100, t0 + Duration::from_secs(1)).is_none());

        // Expiry past 2 s misses.
        assert_eq!(
            try_cached_preflight_window_owner_with(
                &mut cache,
                t0 + WINDOW_DESCRIPTION_CACHE_TTL,
                42,
                102,
                || true
            ),
            None
        );
    }

    #[test]
    fn batch_insert_prioritizes_frontmost_on_screen_windows() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 3);
        let gen0 = cache.fence();
        cache.insert_batch_at(
            vec![
                sample_cached_desc(1, 10, 0, false),
                sample_cached_desc(2, 10, 0, true),
                sample_cached_desc(3, 10, 0, false),
                sample_cached_desc(4, 10, 0, true),
                sample_cached_desc(5, 10, 0, true),
                sample_cached_desc(6, 10, 0, true),
            ],
            gen0,
            t0,
            None,
        );
        assert_eq!(cache.len(), 3);
        assert!(cache.get_at(2, t0).is_some());
        assert!(cache.get_at(4, t0).is_some());
        assert!(cache.get_at(5, t0).is_some());
        assert!(cache.get_at(1, t0).is_none());
        assert!(cache.get_at(6, t0).is_none());

        // A full unfiltered snapshot prunes cached entries no longer listed.
        let seen: std::collections::HashSet<u32> = [2, 5].into_iter().collect();
        let gen1 = cache.fence();
        cache.insert_batch_at(vec![], gen1, t0, Some(&seen));
        assert!(cache.get_at(2, t0).is_some());
        assert!(cache.get_at(4, t0).is_none());
        assert!(cache.get_at(5, t0).is_some());
    }

    #[test]
    fn full_snapshot_prunes_collapsed_and_negative_layer_cached_windows() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 16);
        let gen0 = cache.fence();
        cache.insert_batch_at(
            vec![
                sample_cached_desc(10, 42, 0, true),
                sample_cached_desc(11, 42, 0, true),
                sample_cached_desc(12, 42, 0, true),
                sample_cached_desc(13, 42, 8, true),
                sample_cached_desc(14, 42, 0, true),
            ],
            gen0,
            t0,
            None,
        );

        let mut collapsed_zero = sample_cached_desc(10, 42, 0, true);
        collapsed_zero.bounds.width = 0.0;
        collapsed_zero.bounds.height = 0.0;
        let negative_layer = sample_cached_desc(11, 42, -1, true);
        let still_valid = sample_cached_desc(12, 42, 0, true);
        let unadmitted_cacheable = sample_cached_desc(13, 42, 8, true);

        let mut seen = std::collections::HashSet::new();
        let mut on_screen = Vec::new();
        let mut off_screen = Vec::new();
        for (desc, admitted) in [
            (&collapsed_zero, true),
            (&negative_layer, true),
            (&still_valid, true),
            (&unadmitted_cacheable, false),
        ] {
            accumulate_cache_candidate(
                desc,
                admitted,
                Some(&mut seen),
                &mut on_screen,
                &mut off_screen,
                16,
            );
        }
        assert!(!seen.contains(&10));
        assert!(!seen.contains(&11));
        assert!(seen.contains(&12));
        assert!(seen.contains(&13));

        on_screen.extend(off_screen);
        let gen1 = cache.fence();
        cache.insert_batch_at(on_screen, gen1, t0 + Duration::from_millis(10), Some(&seen));

        assert!(cache.get_at(10, t0 + Duration::from_millis(20)).is_none());
        assert!(cache.get_at(11, t0 + Duration::from_millis(20)).is_none());
        assert!(cache.get_at(12, t0 + Duration::from_millis(20)).is_some());
        assert!(cache.get_at(13, t0 + Duration::from_millis(20)).is_some());
        assert!(cache.get_at(14, t0 + Duration::from_millis(20)).is_none());
    }

    #[test]
    fn global_preflight_cache_hits_zero_ipc_and_invalidates_on_events() {
        let _serial = WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        invalidate_window_description_cache();
        crate::input::skylight::SpaceQuery::seed_single_space_cache_for_test(true);

        let synthetic = sample_cached_desc(0x7FFF_0101, 4242, 0, true);
        record_window_description_for_test(synthetic.clone());
        reset_thread_ipc_counters_for_test();
        let hit = preflight_window_owner(4242, synthetic.window_id);
        assert_eq!(
            hit,
            (WindowOwner::SamePid, Some(true), Some(synthetic.clone()))
        );
        assert_eq!(
            thread_ipc_counters_for_test(),
            (0, 0),
            "warm preflight_window_owner must perform zero WindowServer IPCs"
        );

        // Display reconfiguration invalidates immediately.
        crate::capture::trigger_display_reconfiguration_for_test();
        assert!(cached_window_description(synthetic.window_id).is_none());

        // Space change invalidates immediately.
        record_window_description_for_test(synthetic.clone());
        crate::input::skylight::invalidate_space_cache();
        assert!(cached_window_description(synthetic.window_id).is_none());

        // Focus activate/deactivate and plain frontmost-pid invalidation do NOT
        // change window PID ownership and must preserve cached descriptions.
        record_window_description_for_test(synthetic.clone());
        crate::apps::invalidate_frontmost_pid_cache();
        assert!(cached_window_description(synthetic.window_id).is_some());
        for focus_note in [
            "NSWorkspaceDidActivateApplicationNotification",
            "NSWorkspaceDidDeactivateApplicationNotification",
        ] {
            crate::apps::handle_workspace_invalidation_notification(focus_note);
            assert!(
                cached_window_description(synthetic.window_id).is_some(),
                "{focus_note} must not flush WindowDescriptionCache"
            );
        }

        // Lifecycle and session workspace notifications still clear immediately.
        for lifecycle_note in [
            "NSWorkspaceDidHideApplicationNotification",
            "NSWorkspaceDidTerminateApplicationNotification",
            "NSWorkspaceSessionDidBecomeActiveNotification",
            "NSWorkspaceSessionDidResignActiveNotification",
        ] {
            record_window_description_for_test(synthetic.clone());
            crate::apps::handle_workspace_invalidation_notification(lifecycle_note);
            assert!(
                cached_window_description(synthetic.window_id).is_none(),
                "{lifecycle_note} must flush WindowDescriptionCache"
            );
        }

        // Mutation scope guard invalidates on entry and drop (including mid-scope writes).
        record_window_description_for_test(synthetic.clone());
        {
            let _guard = InvalidateWindowCacheGuard::new();
            assert!(cached_window_description(synthetic.window_id).is_none());
            record_window_description_for_test(synthetic.clone());
        }
        assert!(cached_window_description(synthetic.window_id).is_none());
    }

    #[test]
    fn per_window_invalidation_only_drops_matching_entry_in_inflight_batch() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 16);
        let fence = cache.fence();

        // Invalidate only window B while an enumeration of [A, B, C] is in flight.
        cache.invalidate_window(20);
        // Also simulate a newer write for D (created/invalidated after fence).
        cache.invalidate_window(40);
        let fence_after_d = cache.fence();
        cache.insert_at(
            sample_cached_desc(40, 99, 0, true),
            fence_after_d,
            t0 + Duration::from_millis(5),
        );

        let seen: std::collections::HashSet<u32> = [10, 20, 30].into_iter().collect();
        cache.insert_batch_at(
            vec![
                sample_cached_desc(10, 42, 0, true),
                sample_cached_desc(20, 42, 0, true),
                sample_cached_desc(30, 42, 0, true),
            ],
            fence,
            t0 + Duration::from_millis(10),
            Some(&seen),
        );

        assert!(cache.get_at(10, t0 + Duration::from_millis(20)).is_some());
        assert!(cache.get_at(20, t0 + Duration::from_millis(20)).is_none());
        assert!(cache.get_at(30, t0 + Duration::from_millis(20)).is_some());
        assert!(
            cache.get_at(40, t0 + Duration::from_millis(20)).is_some(),
            "stale full snapshot must not prune a window updated after fence"
        );
    }

    #[test]
    fn completion_timestamp_refresh_extends_ttl_without_reviving_invalidated_entries() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 16);
        let fence = cache.fence();
        cache.insert_batch_at(
            vec![
                sample_cached_desc(10, 42, 0, true),
                sample_cached_desc(20, 42, 0, true),
            ],
            fence,
            t0,
            None,
        );

        // Simulate 1.8 s of downstream classification work, during which window 20
        // is invalidated (e.g. closed) while window 10 remains valid.
        let t_done = t0 + Duration::from_millis(1_800);
        cache.invalidate_window(20);
        cache.refresh_timestamps_at(fence, &[10, 20], t_done);

        // At t0 + 2.5 s (past t0 + 2 s, within t_done + 2 s), window 10 is still fresh.
        let t_check = t0 + Duration::from_millis(2_500);
        assert!(cache.get_at(10, t_check).is_some());
        assert!(cache.get_at(20, t_check).is_none());

        // Past t_done + 2 s, window 10 expires and is exposed only as Stale (not Fresh).
        let t_stale = t_done + WINDOW_DESCRIPTION_CACHE_TTL;
        assert!(cache.get_at(10, t_stale).is_none());
        assert!(matches!(
            cached_preflight_window_owner_with(&mut cache, t_stale, 42, 10, || true),
            CachedPreflight::Stale((WindowOwner::SamePid, Some(true), Some(_)))
        ));
        // Wrong PID invalidates even a stale entry and returns Miss.
        assert_eq!(
            cached_preflight_window_owner_with(&mut cache, t_stale, 99, 10, || true),
            CachedPreflight::Miss
        );
        assert_eq!(
            cached_preflight_window_owner_with(&mut cache, t_stale, 42, 10, || true),
            CachedPreflight::Miss
        );

        // Global invalidation blocks timestamp refresh for all entries under the old fence.
        let fence2 = cache.fence();
        cache.insert_at(sample_cached_desc(30, 42, 0, true), fence2, t_stale);
        cache.invalidate_all();
        let fence3 = cache.fence();
        cache.insert_at(sample_cached_desc(30, 42, 0, true), fence3, t_stale);
        cache.refresh_timestamps_at(fence2, &[30], t_stale + Duration::from_secs(1));
        assert!(cache
            .get_at(30, t_stale + WINDOW_DESCRIPTION_CACHE_TTL)
            .is_none());
    }

    #[test]
    fn observer_backed_ttl_matches_shareable_content_cache_ttl() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 16);
        assert_eq!(cache.effective_ttl(), Duration::from_secs(2));
        assert_eq!(
            WINDOW_DESCRIPTION_CACHE_OBSERVED_TTL,
            crate::capture::SHAREABLE_CONTENT_CACHE_TTL
        );

        let pre_fence = cache.fence();
        cache.insert_at(sample_cached_desc(10, 42, 0, true), pre_fence, t0);
        // Installing observers drops pre-observer entries and rejects pre-observer fences.
        cache.mark_observers_installed();
        assert_eq!(
            cache.effective_ttl(),
            crate::capture::SHAREABLE_CONTENT_CACHE_TTL
        );
        assert!(cache.get_at(10, t0).is_none());
        cache.insert_at(sample_cached_desc(10, 42, 0, true), pre_fence, t0);
        assert!(cache.get_at(10, t0).is_none());

        let post_fence = cache.fence();
        cache.insert_at(sample_cached_desc(10, 42, 0, true), post_fence, t0);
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
    fn window_generation_eviction_fails_closed_for_older_fences() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 16);
        let old_fence = cache.fence();
        for wid in 1..=(WINDOW_GENERATION_CACHE_CAPACITY as u32 + 5) {
            cache.invalidate_window(wid);
        }
        assert!(cache.window_generations.len() <= WINDOW_GENERATION_CACHE_CAPACITY);
        cache.insert_batch_at(
            vec![sample_cached_desc(999_999, 42, 0, true)],
            old_fence,
            t0,
            None,
        );
        assert!(cache.get_at(999_999, t0).is_none());

        let fresh_fence = cache.fence();
        cache.insert_at(sample_cached_desc(999_999, 42, 0, true), fresh_fence, t0);
        assert!(cache.get_at(999_999, t0).is_some());
    }

    #[test]
    fn snapshot_seq_orders_concurrent_fences_and_bumps_token_on_pid_change() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 16);

        // Seed an entry that should be pruned when absent from an in-flight snapshot.
        let seed_fence = cache.fence();
        cache.insert_at(sample_cached_desc(5, 10, 0, true), seed_fence, t0);
        cache.insert_at(sample_cached_desc(10, 100, 0, true), seed_fence, t0);
        cache.insert_at(sample_cached_desc(15, 50, 0, true), seed_fence, t0);

        // Slow enumeration takes an earlier fence (no invalidate_window calls follow).
        let slow_fence = cache.fence();

        // Newer describe_window inserts update window 10 (new PID), update window 15
        // (same PID, so window_generations is untouched), and add brand-new window 40.
        let token_before_pid_change = cache.window_token(10);
        let token_15_before = cache.window_token(15);
        let newer_fence = cache.fence();
        cache.insert_at(
            sample_cached_desc(10, 200, 0, true),
            newer_fence,
            t0 + Duration::from_millis(5),
        );
        let token_after_pid_change = cache.window_token(10);
        assert_ne!(
            token_after_pid_change, token_before_pid_change,
            "PID change on insert must bump per-window generation"
        );
        let mut fresh_15 = sample_cached_desc(15, 50, 0, true);
        fresh_15.title = "Fresh15".into();
        cache.insert_at(fresh_15, newer_fence, t0 + Duration::from_millis(5));
        assert_eq!(cache.window_token(15), token_15_before);
        cache.insert_at(
            sample_cached_desc(40, 300, 0, true),
            newer_fence,
            t0 + Duration::from_millis(5),
        );

        // Same-PID newer insert does not bump the token, and stale batch cannot overwrite it.
        let same_pid_fence = cache.fence();
        let mut updated_40 = sample_cached_desc(40, 300, 0, true);
        updated_40.title = "Newer".into();
        let token_40_before = cache.window_token(40);
        cache.insert_at(updated_40, same_pid_fence, t0 + Duration::from_millis(6));
        assert_eq!(cache.window_token(40), token_40_before);

        // Slow batch completes with stale window 10 (PID 100), stale window 15 (same PID,
        // no generation bump), and new window 41; windows 5 and 40 are absent from `seen`.
        let seen: std::collections::HashSet<u32> = [10, 15, 41].into_iter().collect();
        let mut stale_10 = sample_cached_desc(10, 100, 0, true);
        stale_10.title = "Stale".into();
        let mut stale_15 = sample_cached_desc(15, 50, 0, true);
        stale_15.title = "Stale15".into();
        cache.insert_batch_at(
            vec![stale_10, stale_15, sample_cached_desc(41, 400, 0, true)],
            slow_fence,
            t0 + Duration::from_millis(10),
            Some(&seen),
        );

        let check_t = t0 + Duration::from_millis(20);
        // (a) Slow batch did not overwrite window 10 or same-PID window 15 (no double-bump).
        let got_10 = cache
            .get_at(10, check_t)
            .expect("window 10 must remain cached");
        assert_eq!(got_10.pid, 200);
        assert_eq!(cache.window_token(10), token_after_pid_change);
        assert_eq!(
            cache.get_at(15, check_t).expect("window 15 retained").title,
            "Fresh15",
            "slow batch must not overwrite a newer same-PID insert via snapshot_seq"
        );
        // (a2) Also verify stale insert_at with same PID cannot overwrite a newer same-PID title.
        let mut stale_40 = sample_cached_desc(40, 300, 0, true);
        stale_40.title = "Stale40".into();
        cache.insert_at(stale_40, slow_fence, t0 + Duration::from_millis(11));
        assert_eq!(
            cache.get_at(40, check_t).expect("window 40 retained").title,
            "Newer",
            "slow earlier fence must not overwrite or prune a newer insert without invalidation"
        );
        // (b) Window 41 from slow batch was inserted; older absent window 5 was pruned.
        assert!(cache.get_at(41, check_t).is_some());
        assert!(cache.get_at(5, check_t).is_none());

        // (c) Global helper: PID change bumps window_description_invalidation_token(wid).
        let _serial = WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        invalidate_window_description_cache();
        const WID: u32 = 0x7FFF_0202;
        record_window_description_for_test(sample_cached_desc(WID, 111, 0, true));
        let global_token_before = window_description_invalidation_token(WID);
        record_window_description_for_test(sample_cached_desc(WID, 111, 0, true));
        assert_eq!(
            window_description_invalidation_token(WID),
            global_token_before
        );
        record_window_description_for_test(sample_cached_desc(WID, 222, 0, true));
        assert_ne!(
            window_description_invalidation_token(WID),
            global_token_before
        );
        assert_eq!(cached_window_description(WID).map(|d| d.pid), Some(222));
    }

    #[test]
    fn descriptions_cache_batch_admits_zero_and_modal_without_overlay_thrashing() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(
            WINDOW_DESCRIPTION_CACHE_TTL,
            WINDOW_DESCRIPTION_CACHE_CAPACITY,
        );
        let seed_fence = cache.fence();
        // Seed 10 layer-0 app windows, 1 previously described high-layer window (900),
        // and 1 window that will disappear before the next full snapshot (999).
        let mut initial = Vec::new();
        for id in 1..=10 {
            initial.push(sample_cached_desc(id, 42, 0, true));
        }
        initial.push(sample_cached_desc(900, 42, 25, true));
        initial.push(sample_cached_desc(999, 42, 0, true));
        cache.insert_batch_at(initial, seed_fence, t0, None);

        // Build a parsed window list dominated by 100 high-layer overlay windows ahead of
        // the real layer-0 app windows and a visible modal panel.
        let mut parsed = Vec::new();
        for id in 1_000..1_100 {
            parsed.push(sample_cached_desc(id, 7, 25, true));
        }
        parsed.push(sample_cached_desc(50, 42, MODAL_PANEL_LAYER, true));
        parsed.push(sample_cached_desc(900, 42, 25, true));
        for id in 1..=10 {
            parsed.push(sample_cached_desc(id, 42, 0, true));
        }

        let (batch, full_snapshot_ids) =
            collect_description_cache_batch(&parsed, true, WINDOW_DESCRIPTION_CACHE_CAPACITY);
        let seen = full_snapshot_ids
            .as_ref()
            .expect("full snapshot tracking should populate seen IDs");
        assert!(seen.contains(&900));
        assert!(seen.contains(&1_000));
        assert!(!seen.contains(&999));

        let full_fence = cache.fence();
        cache.insert_batch_at(
            batch,
            full_fence,
            t0 + Duration::from_millis(10),
            full_snapshot_ids.as_ref(),
        );
        let check_t = t0 + Duration::from_millis(20);
        for id in 1..=10 {
            assert!(
                cache.get_at(id, check_t).is_some(),
                "layer-0 window {id} must not be evicted by high-layer overlays"
            );
        }
        assert!(cache.get_at(50, check_t).is_some(), "modal panel admitted");
        assert!(
            cache.get_at(900, check_t).is_some(),
            "previously cached high-layer window retained via full_snapshot_ids"
        );
        assert!(
            cache.get_at(999, check_t).is_none(),
            "closed window absent from full snapshot must be pruned"
        );
        assert!(
            cache.get_at(1_000, check_t).is_none(),
            "unadmitted high-layer overlays must not enter the cache"
        );

        // Partial (on-screen-only) snapshot of 100 overlays also must not evict layer-0 windows.
        let overlays_only: Vec<WindowDescription> = (2_000..2_100)
            .map(|id| sample_cached_desc(id, 7, 101, true))
            .collect();
        let (partial_batch, partial_seen) = collect_description_cache_batch(
            &overlays_only,
            false,
            WINDOW_DESCRIPTION_CACHE_CAPACITY,
        );
        assert!(partial_batch.is_empty());
        assert!(partial_seen.is_none());
        let partial_fence = cache.fence();
        cache.insert_batch_at(
            partial_batch,
            partial_fence,
            t0 + Duration::from_millis(30),
            partial_seen.as_ref(),
        );
        for id in 1..=10 {
            assert!(cache.get_at(id, t0 + Duration::from_millis(40)).is_some());
        }
    }

    #[test]
    fn on_drop_window_cache_guard_preserves_entry_until_drop() {
        let _serial = WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let synthetic = sample_cached_desc(0x7FFF_0901, 42, 0, true);
        record_window_description_for_test(synthetic.clone());
        {
            let _guard = InvalidateWindowCacheGuard::on_drop();
            assert!(
                cached_window_description(synthetic.window_id).is_some(),
                "on_drop must preserve existing entry during the scope"
            );
            let mid = sample_cached_desc(0x7FFF_0902, 42, 0, true);
            record_window_description_for_test(mid);
        }
        assert!(cached_window_description(0x7FFF_0901).is_none());
        assert!(cached_window_description(0x7FFF_0902).is_none());
    }

    #[test]
    fn observer_backed_window_description_requires_observers_and_tracks_token() {
        let t0 = Instant::now();
        let mut cache = WindowDescriptionCache::new(WINDOW_DESCRIPTION_CACHE_TTL, 16);
        let desc = sample_cached_desc(55, 42, 0, true);
        let fence = cache.fence_with_observer(Some((42, 7)));
        cache.insert_at(desc.clone(), fence, t0);
        assert!(cache
            .observer_backed_get_with_token_at(55, 42, 7, t0)
            .is_none());

        cache.mark_observers_installed();
        assert!(cache
            .observer_backed_get_with_token_at(55, 42, 7, t0)
            .is_none());

        // Entry cached before `pid`'s geometry observer attached (or under another
        // pid's observer) is rejected even after lifecycle observers are installed.
        let pre_attach_fence = cache.fence_with_observer(None);
        cache.insert_at(desc.clone(), pre_attach_fence, t0);
        assert!(cache
            .observer_backed_get_with_token_at(55, 42, 7, t0)
            .is_none());
        let other_pid_fence = cache.fence_with_observer(Some((99, 7)));
        cache.insert_at(desc.clone(), other_pid_fence, t0);
        assert!(cache
            .observer_backed_get_with_token_at(55, 42, 7, t0)
            .is_none());
        assert!(cache
            .observer_backed_get_with_token_at(55, 99, 7, t0)
            .is_none());

        // Entry cached under `(42, 7)` matches only `(42, 7)`.
        let fence = cache.fence_with_observer(Some((42, 7)));
        cache.insert_at(desc.clone(), fence, t0);
        assert!(cache
            .observer_backed_get_with_token_at(55, 42, 8, t0)
            .is_none());
        let (hit, tok1) = cache
            .observer_backed_get_with_token_at(55, 42, 7, t0)
            .expect("observer-backed hit");
        assert_eq!(hit.pid, 42);

        // Same-PID geometry/layer/visibility/alpha changes bump window_seq; title-only does not.
        let mut title_only = desc.clone();
        title_only.title = "Renamed".into();
        let f_title = cache.fence_with_observer(Some((42, 7)));
        cache.insert_at(title_only, f_title, t0);
        assert_eq!(cache.window_token(55), tok1);

        let mut moved = desc.clone();
        moved.bounds.x += 5.0;
        let f_moved = cache.fence_with_observer(Some((42, 7)));
        cache.insert_at(moved, f_moved, t0);
        let tok_moved = cache.window_token(55);
        assert_ne!(tok_moved, tok1);

        // Full-snapshot removal in `insert_batch_at` bumps window_seq for dropped windows.
        let f_prune = cache.fence_with_observer(Some((42, 7)));
        let empty = HashSet::new();
        cache.insert_batch_at(Vec::new(), f_prune, t0, Some(&empty));
        let tok_pruned = cache.window_token(55);
        assert_ne!(tok_pruned, tok_moved);

        let fence = cache.fence_with_observer(Some((42, 7)));
        cache.insert_at(desc, fence, t0);
        let (_, tok2) = cache
            .observer_backed_get_with_token_at(55, 42, 7, t0)
            .expect("re-inserted hit");
        assert_eq!(tok2, tok_pruned);
        cache.invalidate_window(55);
        assert_ne!(cache.window_token(55), tok2);
        assert!(cache
            .observer_backed_get_with_token_at(55, 42, 7, t0)
            .is_none());

        let fence = cache.fence_with_observer(Some((42, 7)));
        cache.insert_at(sample_cached_desc(55, 42, 0, true), fence, t0);
        assert!(cache
            .observer_backed_get_with_token_at(
                55,
                42,
                7,
                t0 + WINDOW_DESCRIPTION_CACHE_OBSERVED_TTL + Duration::from_secs(1),
            )
            .is_none());
    }

    #[test]
    fn action_window_snapshot_tracks_focused_element_stamp_and_clears_on_mutation() {
        let mut snap = ActionWindowSnapshot::default();
        snap.seed_window_description(sample_cached_desc(7, 42, 0, true));
        snap.seed_focused_window(Some(crate::ax::exact_target::AxWindowId::window(7)), 10);
        let stamp = FocusedElementStamp {
            pid: 42,
            observer_generation: 3,
            epoch: 10,
            focus_epoch: 5,
        };
        snap.seed_focused_element(7, None, Some(7), stamp);

        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 10, Some((3, 5))),
            Some((Some(7), stamp))
        );
        assert_eq!(
            snap.cached_focused_element_window_at(43, 7, true, 10, Some((3, 5))),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 8, true, 10, Some((3, 5))),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, false, 10, Some((3, 5))),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 11, Some((3, 5))),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 10, None),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 10, Some((4, 5))),
            None
        );
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 10, Some((3, 6))),
            None
        );

        // `clear_focus_after_scope_mutation` drops focus/on_screen but keeps geometry.
        snap.clear_focus_after_scope_mutation();
        assert_eq!(snap.cached_focused_window_at(true, 10), None);
        assert_eq!(
            snap.cached_focused_element_window_at(42, 7, true, 10, Some((3, 5))),
            None
        );
        assert!(snap.cached_window_description(7).is_some());

        snap.invalidate_after_mutation();
        assert!(snap.cached_window_description(7).is_none());
    }

    #[test]
    fn panel_route_find_with_focused_reuses_cached_window_and_resolves_sheets() {
        use crate::ax::exact_target::AxWindowId;

        // Ordinary window (own == root) with sheet_only: skips both AX read and recipient scan.
        assert_eq!(
            PanelRoute::find_with_focused_and(
                Some(7),
                true,
                Some(AxWindowId::window(7)),
                || panic!("must reuse cached focused window"),
                |_| panic!("must not look up panel recipient for non-sheet"),
            ),
            None
        );

        // Sheet attached to window 7: skips AX read, resolves recipient.
        assert_eq!(
            PanelRoute::find_with_focused_and(
                Some(7),
                true,
                Some(AxWindowId::sheet(99, 7)),
                || panic!("must reuse cached focused sheet"),
                |sheet| {
                    assert_eq!(sheet, 99);
                    Some(500)
                },
            ),
            Some(PanelRoute {
                recipient: 500,
                sheet: 99,
            })
        );

        // Cache miss: falls back to live focused window reader.
        let mut reads = 0;
        assert_eq!(
            PanelRoute::find_with_focused_and(
                Some(7),
                true,
                None,
                || {
                    reads += 1;
                    Some(AxWindowId::sheet(88, 7))
                },
                |_| Some(501),
            ),
            Some(PanelRoute {
                recipient: 501,
                sheet: 88,
            })
        );
        assert_eq!(reads, 1);
    }

    #[test]
    fn same_app_surface_over_targeted_handles_clear_popup_skip_and_fallbacks() {
        let make = |id, pid, layer, title: &str| WindowDescription {
            window_id: id,
            pid,
            app_name: "App".into(),
            title: title.into(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen: true,
            alpha: 1.0,
        };

        // Immediate target hit -> Clear with zero describe calls.
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                true,
                |below| (below == 0).then_some(10),
                |_| false,
                |_| panic!("must not describe target on immediate hit"),
            ),
            TargetedPopupCheck::Clear
        ));

        // Same-app popup above target -> Covered(popup), stops before target.
        let popup = make(20, 42, 101, "");
        let mut described = Vec::new();
        let res = same_app_surface_over_targeted_with(
            42,
            10,
            50.0,
            50.0,
            true,
            |below| match below {
                0 => Some(20),
                20 => panic!("must stop before target once popup is found"),
                _ => None,
            },
            |_| false,
            |id| {
                described.push(id);
                (id == 20).then(|| popup.clone())
            },
        );
        assert!(matches!(res, TargetedPopupCheck::Covered(w) if w.window_id == 20));
        assert_eq!(described, vec![20]);

        // Overlay (skipped without describe), foreign window, and same-app titled
        // layer-0 sibling above target -> Clear.
        let mut described = Vec::new();
        let res = same_app_surface_over_targeted_with(
            42,
            10,
            50.0,
            50.0,
            true,
            |below| match below {
                0 => Some(90),
                90 => Some(91),
                91 => Some(92),
                92 => Some(10),
                _ => None,
            },
            |id| id == 90,
            |id| {
                described.push(id);
                match id {
                    91 => Some(make(91, 99, 101, "")),
                    92 => Some(make(92, 42, 0, "Titled Sibling")),
                    _ => None,
                }
            },
        );
        assert!(matches!(res, TargetedPopupCheck::Clear));
        assert_eq!(described, vec![91, 92]);

        // Headless, non-finite coords, zero target, None hit, duplicate id,
        // None describe, and depth overflow all return FallbackRequired.
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                false,
                |_| panic!("headless must not call hit_below"),
                |_| false,
                |_| None,
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                0,
                50.0,
                50.0,
                true,
                |_| Some(0),
                |_| false,
                |_| None
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                f64::NAN,
                50.0,
                true,
                |_| Some(10),
                |_| false,
                |_| None
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                true,
                |_| None,
                |_| false,
                |_| None
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                true,
                |below| match below {
                    0 => Some(50),
                    50 => Some(50),
                    _ => None,
                },
                |_| false,
                |_| Some(make(50, 99, 0, "Foreign")),
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                10,
                50.0,
                50.0,
                true,
                |below| (below == 0).then_some(50),
                |_| false,
                |_| None,
            ),
            TargetedPopupCheck::FallbackRequired
        ));
        assert!(matches!(
            same_app_surface_over_targeted_with(
                42,
                999,
                50.0,
                50.0,
                true,
                |below| Some(below + 1),
                |_| false,
                |id| Some(make(id, 99, 0, "Foreign")),
            ),
            TargetedPopupCheck::FallbackRequired
        ));
    }

    #[test]
    fn on_screen_single_flight_coalesces_fences_invalidation_and_recovers_from_panic() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use std::sync::mpsc;

        type TestSlot = Arc<OnScreenFlightSlot<(u64, u64), Arc<[u32]>>>;
        let slot: TestSlot = Arc::new(Mutex::new(None));
        let fence = Arc::new(AtomicU64::new(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let spawn_caller = |slot: TestSlot,
                            fence: Arc<AtomicU64>,
                            calls: Arc<AtomicUsize>,
                            entered_tx: Option<mpsc::Sender<()>>,
                            release_rx: Arc<Mutex<mpsc::Receiver<()>>>,
                            block: bool| {
            std::thread::spawn(move || {
                run_on_screen_single_flight(
                    &slot,
                    || (fence.load(Ordering::Acquire), 0),
                    || {
                        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        if let Some(ref tx) = entered_tx {
                            let _ = tx.send(());
                        }
                        if block {
                            let _ = release_rx.lock().unwrap().recv();
                        }
                        Arc::from([n as u32])
                    },
                )
            })
        };

        // Two callers at fence 1 share a single scan.
        let t1 = spawn_caller(
            Arc::clone(&slot),
            Arc::clone(&fence),
            Arc::clone(&calls),
            Some(entered_tx),
            Arc::clone(&release_rx),
            true,
        );
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let t2 = spawn_caller(
            Arc::clone(&slot),
            Arc::clone(&fence),
            Arc::clone(&calls),
            None,
            Arc::clone(&release_rx),
            false,
        );
        // Wait until t2 is parked waiting on the flight result, then verify a
        // third caller arriving after an invalidation (fence bumped to 2) runs
        // its own fresh scan without joining flight 1.
        let deadline = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(slot.lock().unwrap().as_ref().unwrap()) < 4 {
            assert!(Instant::now() < deadline, "waiter did not join flight 1");
            std::thread::yield_now();
        }
        fence.store(2, Ordering::Release);
        let r3 = spawn_caller(
            Arc::clone(&slot),
            Arc::clone(&fence),
            Arc::clone(&calls),
            None,
            Arc::clone(&release_rx),
            false,
        )
        .join()
        .unwrap();
        assert_eq!(&*r3, &[2]);

        let _ = release_tx.send(());
        let r1 = t1.join().unwrap();
        let r2 = t2.join().unwrap();
        assert_eq!(&*r1, &[1]);
        assert_eq!(&*r2, &[1]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 0-TTL: a caller arriving after completion starts a fresh scan.
        let r4 = spawn_caller(
            Arc::clone(&slot),
            Arc::clone(&fence),
            Arc::clone(&calls),
            None,
            Arc::clone(&release_rx),
            false,
        )
        .join()
        .unwrap();
        assert_eq!(&*r4, &[3]);
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Panicking leader clears the slot and wakes the waiter to run a fresh flight.
        let (p_entered_tx, p_entered_rx) = mpsc::channel();
        let (p_release_tx, p_release_rx) = mpsc::channel();
        let slot_p = Arc::clone(&slot);
        let leader = std::thread::spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_on_screen_single_flight(
                    &slot_p,
                    || (9, 0),
                    || -> Arc<[u32]> {
                        let _ = p_entered_tx.send(());
                        let _ = p_release_rx.recv();
                        panic!("simulated scan panic");
                    },
                )
            }))
        });
        p_entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let slot_w = Arc::clone(&slot);
        let waiter = std::thread::spawn(move || {
            run_on_screen_single_flight(&slot_w, || (9, 0), || Arc::from([42u32]))
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(slot.lock().unwrap().as_ref().unwrap()) < 4 {
            assert!(
                Instant::now() < deadline,
                "waiter did not join panicking flight"
            );
            std::thread::yield_now();
        }
        let _ = p_release_tx.send(());
        assert!(leader.join().unwrap().is_err());
        assert_eq!(&*waiter.join().unwrap(), &[42]);
        assert!(slot.lock().unwrap().is_none());

        // Live cache invalidation advances the on-screen single-flight fence key.
        let _lock = WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = on_screen_fence_key();
        invalidate_window_description_cache();
        assert_ne!(on_screen_fence_key(), before);
    }

    #[test]
    fn shared_on_screen_skips_redundant_cache_write_only_when_already_covered() {
        assert!(should_skip_redundant_shared_cache_write(
            true,
            false,
            false,
            LayerFilter::ZeroOnly,
        ));
        assert!(should_skip_redundant_shared_cache_write(
            true,
            false,
            false,
            LayerFilter::ZeroAndModalPanels,
        ));
        assert!(!should_skip_redundant_shared_cache_write(
            false,
            false,
            false,
            LayerFilter::ZeroOnly,
        ));
        assert!(!should_skip_redundant_shared_cache_write(
            true,
            true,
            false,
            LayerFilter::ZeroOnly,
        ));
        assert!(!should_skip_redundant_shared_cache_write(
            true,
            false,
            true,
            LayerFilter::ZeroOnly,
        ));
        assert!(!should_skip_redundant_shared_cache_write(
            true,
            false,
            false,
            LayerFilter::AnyLayer,
        ));
    }

    #[test]
    fn should_retain_on_screen_descriptions_only_for_unfiltered_on_screen_pass() {
        assert!(should_retain_on_screen_descriptions(
            ON_SCREEN_EXCL_DESKTOP,
            true
        ));
        assert!(!should_retain_on_screen_descriptions(
            ON_SCREEN_EXCL_DESKTOP,
            false
        ));
        assert!(!should_retain_on_screen_descriptions(
            kCGWindowListExcludeDesktopElements,
            true
        ));
        assert!(!should_retain_on_screen_descriptions(0, true));
    }

    #[test]
    fn panel_key_recipient_with_short_circuits_when_no_panel_service_runs() {
        assert_eq!(
            panel_key_recipient_with(
                || false,
                || panic!("must not enumerate windows when no panel service is running"),
                800,
                10,
                |_| true,
            ),
            None
        );

        let bounds = WindowBounds {
            x: 100.0,
            y: 100.0,
            width: 600.0,
            height: 400.0,
        };
        let host = WindowInfo {
            window_id: 10,
            pid: 800,
            app_name: "App".into(),
            title: String::new(),
            bounds: bounds.clone(),
            layer: 0,
            z_index: None,
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
            kind: WindowKind::Normal,
        };
        let service = WindowInfo {
            window_id: 11,
            pid: 900,
            app_name: "Panel".into(),
            is_on_screen: false,
            ..host.clone()
        };
        assert_eq!(
            panel_key_recipient_with(
                || true,
                || vec![host, service],
                800,
                10,
                |candidate| candidate == 900,
            ),
            Some(900)
        );
    }

    #[test]
    fn theme_widget_service_cache_and_indicator_guard() {
        // Guard skips window-list fetch when no theme-widget service is running.
        let empty = window_sharing_indicator_ids_with(
            || false,
            || panic!("must not enumerate windows when no theme-widget service is running"),
        );
        assert!(empty.is_empty());

        // `any_theme_widget_service_in` fails closed when `proc_listpids` fails.
        assert!(any_theme_widget_service_in(None, |_| {
            panic!("must not probe PIDs on proc_listpids failure")
        }));
        assert!(!any_theme_widget_service_in(Some(vec![1, 2]), |_| false));
        assert!(any_theme_widget_service_in(Some(vec![1, 2]), |pid| pid == 2));

        // Cache stores positive and negative entries, skips inconclusive None,
        // and invalidates when the process start stamp changes.
        let cache = Mutex::new(PanelServiceCache::new());
        let t0 = Instant::now();
        let stamp_a = std::cell::Cell::new(Some((100u64, 1u64)));
        let mut probes = 0;

        assert!(!is_theme_widget_service_with(
            &cache,
            0,
            t0,
            |_| panic!("non-positive PID must not read stamp"),
            |_| panic!("non-positive PID must not probe"),
        ));

        assert!(is_theme_widget_service_with(
            &cache,
            42,
            t0,
            |_| stamp_a.get(),
            |_| {
                probes += 1;
                Some(THEME_WIDGET_SERVICE_PATH.into())
            }
        ));
        assert!(is_theme_widget_service_with(
            &cache,
            42,
            t0 + Duration::from_secs(30),
            |_| stamp_a.get(),
            |_| {
                probes += 1;
                Some(THEME_WIDGET_SERVICE_PATH.into())
            }
        ));
        assert_eq!(probes, 1, "positive result must hit cache");

        // Stamp change (PID reuse) invalidates and re-probes; negative result caches.
        stamp_a.set(Some((200u64, 2u64)));
        assert!(!is_theme_widget_service_with(
            &cache,
            42,
            t0 + Duration::from_secs(31),
            |_| stamp_a.get(),
            |_| {
                probes += 1;
                Some("/usr/bin/true".into())
            }
        ));
        assert!(!is_theme_widget_service_with(
            &cache,
            42,
            t0 + Duration::from_secs(60),
            |_| stamp_a.get(),
            |_| {
                probes += 1;
                Some("/usr/bin/true".into())
            }
        ));
        assert_eq!(probes, 2, "negative result must hit cache under new stamp");

        // Inconclusive `None` executable path is not cached.
        assert!(!is_theme_widget_service_with(
            &cache,
            43,
            t0,
            |_| Some((300, 3)),
            |_| {
                probes += 1;
                None
            }
        ));
        assert!(is_theme_widget_service_with(
            &cache,
            43,
            t0,
            |_| Some((300, 3)),
            |_| {
                probes += 1;
                Some(THEME_WIDGET_SERVICE_PATH.into())
            }
        ));
        assert_eq!(probes, 4);

        // Missing start stamp bypasses the cache without storing.
        assert!(is_theme_widget_service_with(
            &cache,
            44,
            t0,
            |_| None,
            |_| {
                probes += 1;
                Some(THEME_WIDGET_SERVICE_PATH.into())
            }
        ));
        assert!(!is_theme_widget_service_with(
            &cache,
            44,
            t0,
            |_| Some((400, 4)),
            |_| {
                probes += 1;
                Some("/usr/bin/true".into())
            }
        ));
        assert_eq!(probes, 6);

        // Mid-probe start stamp change (PID reuse during probe) must not poison cache.
        let stamp_reads = std::cell::Cell::new(0);
        assert!(!is_theme_widget_service_with(
            &cache,
            45,
            t0,
            |_| {
                let n = stamp_reads.get() + 1;
                stamp_reads.set(n);
                if n == 1 {
                    Some((500, 1))
                } else {
                    Some((500, 2))
                }
            },
            |_| {
                probes += 1;
                Some("/usr/bin/true".into())
            }
        ));
        assert!(is_theme_widget_service_with(
            &cache,
            45,
            t0,
            |_| Some((500, 1)),
            |_| {
                probes += 1;
                Some(THEME_WIDGET_SERVICE_PATH.into())
            }
        ));
        assert_eq!(probes, 8, "mid-probe stamp mismatch must skip caching");
    }

    #[test]
    fn theme_widget_service_cache_skips_xpcproxy_expires_ttl_and_holds_large_uid_scans() {
        let cache = Mutex::new(PanelServiceCache::new());
        let t0 = Instant::now();
        let mut probes = 0;

        // (a) `/usr/libexec/xpcproxy` (and other `.../xpcproxy` paths) are
        // inconclusive and must not be cached as `false` before `exec`.
        for proxy_path in [XPC_PROXY_PATH, "/System/Library/xpcproxy"] {
            assert!(!is_theme_widget_service_with(
                &cache,
                50,
                t0,
                |_| Some((10, 1)),
                |_| {
                    probes += 1;
                    Some(proxy_path.into())
                }
            ));
        }
        assert!(is_theme_widget_service_with(
            &cache,
            50,
            t0 + Duration::from_millis(5),
            |_| Some((10, 1)),
            |_| {
                probes += 1;
                Some(THEME_WIDGET_SERVICE_PATH.into())
            }
        ));
        assert_eq!(probes, 3, "xpcproxy must not cache negative result");

        // Unrelated suffix like `myxpcproxy` is still cached as negative.
        assert!(!is_theme_widget_service_with(
            &cache,
            51,
            t0,
            |_| Some((11, 1)),
            |_| {
                probes += 1;
                Some("/usr/bin/myxpcproxy".into())
            }
        ));
        assert!(!is_theme_widget_service_with(
            &cache,
            51,
            t0 + Duration::from_secs(10),
            |_| Some((11, 1)),
            |_| panic!("non-xpcproxy binary must stay cached"),
        ));
        assert_eq!(probes, 4);

        // (b) Negative `false` entry hits just before 60 s and expires at 60 s TTL.
        assert!(!is_theme_widget_service_with(
            &cache,
            51,
            t0 + PANEL_SERVICE_CACHE_TTL - Duration::from_secs(1),
            |_| Some((11, 1)),
            |_| panic!("negative entry must still hit before 60 s TTL"),
        ));
        assert!(is_theme_widget_service_with(
            &cache,
            51,
            t0 + PANEL_SERVICE_CACHE_TTL,
            |_| Some((11, 1)),
            |_| {
                probes += 1;
                Some(THEME_WIDGET_SERVICE_PATH.into())
            }
        ));
        assert_eq!(probes, 5, "negative entry must re-probe at 60 s TTL");

        // (c) Capacity holds > 128 distinct PIDs (up to 2048) without thrashing.
        let large_cache = Mutex::new(PanelServiceCache::new());
        let mut large_probes = 0;
        let scan_count = 256i32;
        assert!(scan_count > 128);
        for pid in 1000..(1000 + scan_count) {
            assert!(!is_theme_widget_service_with(
                &large_cache,
                pid,
                t0,
                |p| Some((1, p as u64)),
                |_| {
                    large_probes += 1;
                    Some("/usr/bin/true".into())
                }
            ));
        }
        assert_eq!(large_probes, scan_count);
        for pid in 1000..(1000 + scan_count) {
            assert!(!is_theme_widget_service_with(
                &large_cache,
                pid,
                t0 + Duration::from_secs(30),
                |p| Some((1, p as u64)),
                |_| panic!("PID {pid} must remain cached across >128-process scan"),
            ));
        }
        assert_eq!(large_probes, scan_count);

        // Full capacity matches `MAX_PANEL_SERVICE_CACHE_ENTRIES` (2048).
        let full_cache = Mutex::new(PanelServiceCache::new());
        for pid in 1..=(MAX_PANEL_SERVICE_CACHE_ENTRIES as i32) {
            assert!(!is_theme_widget_service_with(
                &full_cache,
                pid,
                t0,
                |p| Some((1, p as u64)),
                |_| Some("/usr/bin/true".into()),
            ));
        }
        for pid in 1..=(MAX_PANEL_SERVICE_CACHE_ENTRIES as i32) {
            assert!(!is_theme_widget_service_with(
                &full_cache,
                pid,
                t0 + Duration::from_secs(30),
                |p| Some((1, p as u64)),
                |_| panic!("PID {pid} must remain cached up to 2048 entries"),
            ));
        }
    }

    #[test]
    fn menu_window_ids_from_snapshot_preserves_null_and_empty_as_unknown() {
        let menu = cover_window(11, 42, MENU_WINDOW_LAYER, 1.0, 0.0);
        let normal = cover_window(10, 42, 0, 1.0, 0.0);
        assert_eq!(
            menu_window_ids_from_snapshot(true, std::slice::from_ref(&menu), 42),
            None
        );
        assert_eq!(menu_window_ids_from_snapshot(false, &[], 42), None);
        assert_eq!(
            menu_window_ids_from_snapshot(false, std::slice::from_ref(&normal), 42),
            Some(vec![])
        );
        assert_eq!(
            menu_window_ids_from_snapshot(false, &[normal, menu], 42),
            Some(vec![11])
        );
    }

    #[test]
    fn window_info_from_description_leaves_z_index_and_spaces_none() {
        let desc = sample_cached_desc(55, 77, 8, true);
        let info = window_info_from_description(desc.clone());
        assert_eq!(info.window_id, desc.window_id);
        assert_eq!(info.pid, desc.pid);
        assert_eq!(info.app_name, desc.app_name);
        assert_eq!(info.title, desc.title);
        assert_eq!(info.bounds, desc.bounds);
        assert_eq!(info.layer, desc.layer);
        assert_eq!(info.is_on_screen, desc.is_on_screen);
        assert_eq!(info.z_index, None);
        assert_eq!(info.current_space_id, None);
        assert_eq!(info.on_current_space, None);
        assert_eq!(info.space_ids, None);
        assert_eq!(info.kind, WindowKind::Normal);
    }

    #[test]
    fn all_windows_without_spaces_and_pid_variant_use_single_scan_with_no_z_index() {
        assert!(!should_fetch_live_z_order(
            kCGWindowListExcludeDesktopElements,
            false,
            10
        ));
        reset_thread_ipc_counters_for_test();
        let all = all_windows_without_spaces();
        let (full_calls, describe_calls) = thread_ipc_counters_for_test();
        assert_eq!(
            full_calls, 1,
            "expected single CGWindowListCopyWindowInfo scan"
        );
        assert_eq!(describe_calls, 0);
        assert!(all.iter().all(|w| w.z_index.is_none()));

        reset_thread_ipc_counters_for_test();
        let by_pid = pid_layer0_windows_without_spaces(std::process::id() as i32);
        let (full_calls, describe_calls) = thread_ipc_counters_for_test();
        assert_eq!(
            full_calls, 1,
            "expected single CGWindowListCopyWindowInfo scan"
        );
        assert_eq!(describe_calls, 0);
        assert!(by_pid.iter().all(|w| w.z_index.is_none()));

        reset_thread_ipc_counters_for_test();
        assert!(window_info_by_id(u32::MAX).is_none());
        let (full_calls, describe_calls) = thread_ipc_counters_for_test();
        assert_eq!(
            full_calls, 0,
            "window_info_by_id must not run full window-list scan"
        );
        assert_eq!(
            describe_calls, 1,
            "window_info_by_id must use targeted describe_window"
        );
    }
}
