// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Observer-scoped, single-flight cache for WindowServer parent-window lookups.
//!
//! Attached sheets and child windows can have capture dimensions that differ
//! from their bounds (#2237, #9254). When the target process has an attached
//! `AXObserver` covering window creation, destruction, and sheets — and system
//! display, workspace, and Space push invalidators are installed — entries stay
//! warm across unrelated `windows_epoch` bumps up to a jittered 300 s safety
//! TTL. Unobserved callers keep a 5 s `windows_epoch`-keyed fallback, and
//! entries are never promoted across observed/unobserved scopes.

use crate::{
    event_cache::{jittered_observer_ttl, Bounded, KeyedSingleFlight},
    windows::WindowDescription,
};
use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex, OnceLock,
    },
    time::{Duration, Instant},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowParentScope {
    /// Connected to an active `AXObserver` for `pid` subscribed to
    /// `AXWindowCreated`, `AXUIElementDestroyed`, and `AXSheetCreated`, with
    /// system display, workspace, and Space push invalidators installed.
    /// Survives unrelated `windows_epoch` bumps.
    Observed { observer_generation: u64 },
    /// No active parent-invalidating observer for `pid`; keyed on the global
    /// `windows_epoch` with the short fallback TTL.
    Unobserved { windows_epoch: u64 },
}

impl WindowParentScope {
    fn is_observed(self) -> bool {
        matches!(self, Self::Observed { .. })
    }
}

struct CachedWindowParent {
    pid: i32,
    scope: WindowParentScope,
    fetched_at: Instant,
    /// Cached `query_window_parent` result, including `None` (unavailable or
    /// omitted by WindowServer, which stays fail-closed until invalidated or
    /// the TTL expires).
    parent: Option<Option<u32>>,
}

struct WindowParentCache {
    generation: u64,
    entries: HashMap<u32, CachedWindowParent>,
}

impl WindowParentCache {
    fn new() -> Self {
        Self {
            generation: 0,
            entries: HashMap::new(),
        }
    }

    fn invalidate_all(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
    }

    fn invalidate_window(&mut self, window_id: u32) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.remove(&window_id);
    }
}

fn window_parent_cache() -> &'static Mutex<WindowParentCache> {
    static CACHE: OnceLock<Mutex<WindowParentCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(WindowParentCache::new()))
}

pub(crate) fn invalidate_window_parent_cache() {
    window_parent_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .invalidate_all();
}

pub(crate) fn invalidate_window_parent(window_id: u32) {
    if window_id != 0 {
        window_parent_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_window(window_id);
    }
}

const WINDOW_PARENT_CACHE_TTL: Duration = Duration::from_secs(5);
const WINDOW_PARENT_CACHE_CONNECTED_TTL: Duration = Duration::from_secs(300);
const MAX_WINDOW_PARENT_CACHE_ENTRIES: usize = 64;

type WindowParentFlights =
    KeyedSingleFlight<u32, (u64, i32, WindowParentScope), Option<Option<u32>>>;

fn window_parent_flights() -> &'static WindowParentFlights {
    static FLIGHTS: OnceLock<WindowParentFlights> = OnceLock::new();
    FLIGHTS.get_or_init(KeyedSingleFlight::new)
}

fn ensure_window_parent_observers() -> bool {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.load(Ordering::Acquire) {
        return true;
    }
    let display_ok = crate::os::screen::watch_displays();
    let workspace_ok = crate::apps::ensure_frontmost_pid_observer();
    let space_ok = crate::input::skylight::ensure_active_space_observer();
    if display_ok && workspace_ok && space_ok {
        window_parent_cache()
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .invalidate_all();
        INSTALLED.store(true, Ordering::Release);
        true
    } else {
        false
    }
}

fn window_parent_cache_ttl(observer_backed: bool) -> Duration {
    if observer_backed {
        jittered_observer_ttl(WINDOW_PARENT_CACHE_CONNECTED_TTL)
    } else {
        WINDOW_PARENT_CACHE_TTL
    }
}

fn lookup_cached_window_parent(
    cache: &WindowParentCache,
    window_id: u32,
    pid: i32,
    scope: WindowParentScope,
    ttl: Duration,
    now: Instant,
) -> Option<Option<Option<u32>>> {
    let entry = cache.entries.get(&window_id)?;
    (entry.pid == pid
        && entry.scope == scope
        && now
            .checked_duration_since(entry.fetched_at)
            .is_some_and(|age| age < ttl))
    .then_some(entry.parent)
}

#[allow(clippy::too_many_arguments)]
fn cached_window_parent_with_flight(
    cache: &Mutex<WindowParentCache>,
    flights: &WindowParentFlights,
    window_id: u32,
    pid: i32,
    scope: WindowParentScope,
    ttl: Duration,
    deadline: Option<Instant>,
    now: impl Fn() -> Instant,
    query: impl FnOnce(u32) -> Option<Option<u32>>,
) -> Bounded<Option<Option<u32>>> {
    let hit = {
        let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
        lookup_cached_window_parent(&guard, window_id, pid, scope, ttl, now())
    };
    if let Some(cached) = hit {
        return Bounded::Ready(cached);
    }
    flights.run_until(
        window_id,
        deadline,
        || {
            let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            (guard.generation, pid, scope)
        },
        move || {
            let (start_generation, fetched_at) = {
                let guard = cache.lock().unwrap_or_else(|e| e.into_inner());
                let current = now();
                if let Some(cached) =
                    lookup_cached_window_parent(&guard, window_id, pid, scope, ttl, current)
                {
                    return cached;
                }
                (guard.generation, current)
            };
            let result = query(window_id);
            let mut guard = cache.lock().unwrap_or_else(|e| e.into_inner());
            if guard.generation == start_generation {
                if !guard.entries.contains_key(&window_id)
                    && guard.entries.len() >= MAX_WINDOW_PARENT_CACHE_ENTRIES
                {
                    if let Some((&oldest, _)) = guard
                        .entries
                        .iter()
                        .min_by_key(|(_, entry)| entry.fetched_at)
                    {
                        guard.entries.remove(&oldest);
                    }
                }
                guard.entries.insert(
                    window_id,
                    CachedWindowParent {
                        pid,
                        scope,
                        fetched_at,
                        parent: result,
                    },
                );
            }
            result
        },
    )
}

fn current_window_parent_scope(pid: i32) -> (WindowParentScope, Duration) {
    let observers_ready = ensure_window_parent_observers();
    let snap = cua_driver_core::desktop_state::desktop().snapshot();
    // Capture `observer_generation` strictly before any WindowServer query so
    // an entry read prior to observer attachment can never be stamped with a
    // later generation.
    let scope = if observers_ready && snap.connected && pid > 0 {
        match crate::events::active_window_parent_observer_generation(pid as u32) {
            Some(observer_generation) => WindowParentScope::Observed {
                observer_generation,
            },
            None => WindowParentScope::Unobserved {
                windows_epoch: snap.windows_epoch,
            },
        }
    } else {
        WindowParentScope::Unobserved {
            windows_epoch: snap.windows_epoch,
        }
    };
    (scope, window_parent_cache_ttl(scope.is_observed()))
}

/// Look up `window`'s WindowServer parent id via the single-flight,
/// observer-scoped cache without guessing from the window title, so titled
/// child and modal windows still get accurate parent checks (#9254).
pub(super) fn query_window_parent_cached_within(
    window: &WindowDescription,
    deadline: Option<Instant>,
) -> Bounded<Option<Option<u32>>> {
    let (scope, ttl) = current_window_parent_scope(window.pid);
    cached_window_parent_with_flight(
        window_parent_cache(),
        window_parent_flights(),
        window.window_id,
        window.pid,
        scope,
        ttl,
        deadline,
        Instant::now,
        crate::input::skylight::query_window_parent,
    )
}

fn prewarm_if_eligible_with(
    info: Option<&WindowDescription>,
    seen_layer: i32,
    verified: bool,
    foreground: bool,
    warm_budget: bool,
    warm: impl FnOnce(&WindowDescription),
) {
    if !verified || !warm_budget || foreground || seen_layer != 0 {
        return;
    }
    if let Some(info) = info {
        if info.window_id != 0
            && info.pid > 0
            && info.layer == 0
            && info.is_on_screen
            && info.alpha > 0.0
        {
            warm(info);
        }
    }
}

/// Pre-warm the parent cache after a verified background `layer == 0` snapshot
/// when capture budget remains, so the first pixel click does not enter cold.
pub(super) fn prewarm_if_eligible(
    info: &WindowDescription,
    seen_layer: i32,
    verified: bool,
    foreground: bool,
    deadline: Instant,
) {
    let warm_budget = Instant::now() < deadline;
    prewarm_if_eligible_with(
        Some(info),
        seen_layer,
        verified,
        foreground,
        warm_budget,
        |window| {
            let _ = query_window_parent_cached_within(window, Some(deadline));
        },
    );
}

#[cfg(test)]
pub(crate) fn seed_window_parent_for_test(window_id: u32, pid: i32, parent: Option<Option<u32>>) {
    let mut guard = window_parent_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner());
    guard.entries.insert(
        window_id,
        CachedWindowParent {
            pid,
            scope: WindowParentScope::Observed {
                observer_generation: 1,
            },
            fetched_at: Instant::now(),
            parent,
        },
    );
}

#[cfg(test)]
pub(crate) fn has_cached_window_parent_for_test(window_id: u32) -> bool {
    window_parent_cache()
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .entries
        .contains_key(&window_id)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::windows::fixture;
    use std::{
        cell::Cell,
        sync::{atomic::AtomicUsize, mpsc, Arc},
    };

    fn cached_unobserved(
        cache: &Mutex<WindowParentCache>,
        window_id: u32,
        pid: i32,
        windows_epoch: u64,
        ttl: Duration,
        now: Instant,
        query: impl FnOnce(u32) -> Option<Option<u32>>,
    ) -> Option<Option<u32>> {
        let flights = WindowParentFlights::new();
        match cached_window_parent_with_flight(
            cache,
            &flights,
            window_id,
            pid,
            WindowParentScope::Unobserved { windows_epoch },
            ttl,
            None,
            || now,
            query,
        ) {
            Bounded::Ready(parent) => parent,
            Bounded::TimedOut => None,
        }
    }

    #[test]
    fn window_parent_cache_ttl_epoch_and_capacity() {
        let short_ttl = window_parent_cache_ttl(false);
        let long_ttl = window_parent_cache_ttl(true);
        assert_eq!(short_ttl, WINDOW_PARENT_CACHE_TTL);
        assert_eq!(WINDOW_PARENT_CACHE_CONNECTED_TTL, Duration::from_secs(300));
        assert_eq!(
            long_ttl,
            jittered_observer_ttl(WINDOW_PARENT_CACHE_CONNECTED_TTL)
        );
        assert!(long_ttl >= Duration::from_secs(255) && long_ttl <= Duration::from_secs(345));

        let cache = Mutex::new(WindowParentCache::new());
        let t0 = Instant::now();
        let queries = Cell::new(0u32);

        // `None` (query unavailable) is cached fail-closed within TTL.
        assert_eq!(
            cached_unobserved(&cache, 10, 50, 1, short_ttl, t0, |_| {
                queries.set(queries.get() + 1);
                None
            }),
            None
        );
        assert_eq!(
            cached_unobserved(
                &cache,
                10,
                50,
                1,
                short_ttl,
                t0 + Duration::from_secs(4),
                |_| panic!("negative entry must remain cached within TTL")
            ),
            None
        );
        // Unobserved entry misses on epoch bump and on TTL expiry.
        assert_eq!(
            cached_unobserved(
                &cache,
                10,
                50,
                2,
                long_ttl,
                t0 + Duration::from_secs(10),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                }
            ),
            Some(None)
        );
        assert_eq!(
            cached_unobserved(
                &cache,
                10,
                51,
                2,
                long_ttl,
                t0 + Duration::from_secs(10) + long_ttl,
                |_| {
                    queries.set(queries.get() + 1);
                    Some(Some(12))
                }
            ),
            Some(Some(12))
        );
        assert_eq!(queries.get(), 3);

        // Capacity stays bounded at MAX_WINDOW_PARENT_CACHE_ENTRIES by evicting the oldest entry.
        let cap_cache = Mutex::new(WindowParentCache::new());
        for i in 0..=(MAX_WINDOW_PARENT_CACHE_ENTRIES as u32) {
            let _ = cached_unobserved(
                &cap_cache,
                1000 + i,
                1,
                1,
                long_ttl,
                t0 + Duration::from_millis(u64::from(i)),
                |_| Some(None),
            );
        }
        let guard = cap_cache.lock().unwrap();
        assert_eq!(guard.entries.len(), MAX_WINDOW_PARENT_CACHE_ENTRIES);
        assert!(!guard.entries.contains_key(&1000));
        assert!(guard
            .entries
            .contains_key(&(1000 + MAX_WINDOW_PARENT_CACHE_ENTRIES as u32)));
    }

    #[test]
    fn window_parent_cache_observed_scope_survives_epoch_and_invalidates_precisely() {
        let cache = Mutex::new(WindowParentCache::new());
        let flights = WindowParentFlights::new();
        let t0 = Instant::now();
        let observed_ttl = window_parent_cache_ttl(true);
        let queries = Cell::new(0u32);

        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                42,
                50,
                WindowParentScope::Observed {
                    observer_generation: 7,
                },
                observed_ttl,
                None,
                || t0,
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                },
            ),
            Bounded::Ready(Some(None))
        );
        // Unrelated desktop `windows_epoch` bumps do not change `Observed` scope.
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                42,
                50,
                WindowParentScope::Observed {
                    observer_generation: 7,
                },
                observed_ttl,
                None,
                || t0 + Duration::from_secs(200),
                |_| panic!("observed entry must stay warm within jittered 300 s TTL"),
            ),
            Bounded::Ready(Some(None))
        );
        // Falling back to Unobserved does NOT reuse an Observed entry.
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                42,
                50,
                WindowParentScope::Unobserved { windows_epoch: 1 },
                WINDOW_PARENT_CACHE_TTL,
                None,
                || t0 + Duration::from_secs(1),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(Some(99))
                },
            ),
            Bounded::Ready(Some(Some(99)))
        );
        // Conversely, attaching an observer does NOT promote an Unobserved entry.
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                42,
                50,
                WindowParentScope::Observed {
                    observer_generation: 7,
                },
                observed_ttl,
                None,
                || t0 + Duration::from_secs(1),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                },
            ),
            Bounded::Ready(Some(None))
        );
        // Observer generation bump misses immediately.
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                42,
                50,
                WindowParentScope::Observed {
                    observer_generation: 8,
                },
                observed_ttl,
                None,
                || t0 + Duration::from_secs(1),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                },
            ),
            Bounded::Ready(Some(None))
        );
        // PID change misses immediately even with the same observer generation.
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                42,
                51,
                WindowParentScope::Observed {
                    observer_generation: 8,
                },
                observed_ttl,
                None,
                || t0 + Duration::from_secs(1),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                },
            ),
            Bounded::Ready(Some(None))
        );
        // Per-window invalidation and full cache invalidation miss immediately.
        cache.lock().unwrap().invalidate_window(42);
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                42,
                51,
                WindowParentScope::Observed {
                    observer_generation: 8,
                },
                observed_ttl,
                None,
                || t0 + Duration::from_secs(1),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                },
            ),
            Bounded::Ready(Some(None))
        );
        cache.lock().unwrap().invalidate_all();
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                42,
                51,
                WindowParentScope::Observed {
                    observer_generation: 8,
                },
                observed_ttl,
                None,
                || t0 + Duration::from_secs(1),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                },
            ),
            Bounded::Ready(Some(None))
        );
        assert_eq!(queries.get(), 7);

        // Workspace window-invalidation, Space, and display invalidations clear the global cache.
        let _serial = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let wid = 0x7FFF_0901;
        for note in [
            "NSWorkspaceDidHideApplicationNotification",
            "NSWorkspaceDidTerminateApplicationNotification",
            "NSWorkspaceSessionDidBecomeActiveNotification",
            "NSWorkspaceSessionDidResignActiveNotification",
        ] {
            seed_window_parent_for_test(wid, 51, Some(None));
            crate::apps::handle_workspace_invalidation_notification(note);
            assert!(
                !has_cached_window_parent_for_test(wid),
                "{note} must invalidate WINDOW_PARENT_CACHE"
            );
        }
        // Routine app activation/deactivation must not clear the global parent cache.
        for note in [
            "NSWorkspaceDidActivateApplicationNotification",
            "NSWorkspaceDidDeactivateApplicationNotification",
        ] {
            assert!(
                (0..50).any(|_| {
                    seed_window_parent_for_test(wid, 51, Some(None));
                    crate::apps::handle_workspace_invalidation_notification(note);
                    has_cached_window_parent_for_test(wid)
                }),
                "{note} must not invalidate WINDOW_PARENT_CACHE"
            );
        }
        seed_window_parent_for_test(wid, 51, Some(None));
        crate::input::skylight::invalidate_space_cache();
        assert!(!has_cached_window_parent_for_test(wid));

        seed_window_parent_for_test(wid, 51, Some(None));
        crate::os::screen::report_display_change_for_test();
        assert!(!has_cached_window_parent_for_test(wid));
    }

    #[test]
    fn window_parent_single_flight_coalesces_and_fences_invalidations() {
        let cache = Arc::new(Mutex::new(WindowParentCache::new()));
        let flights = Arc::new(WindowParentFlights::new());
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let scope = WindowParentScope::Observed {
            observer_generation: 3,
        };
        let ttl = Duration::from_secs(300);

        let c1 = Arc::clone(&cache);
        let f1 = Arc::clone(&flights);
        let n1 = Arc::clone(&calls);
        let t1 = std::thread::spawn(move || {
            cached_window_parent_with_flight(
                &c1,
                &f1,
                77,
                10,
                scope,
                ttl,
                None,
                Instant::now,
                |_| {
                    n1.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    Some(None)
                },
            )
        });
        entered_rx.recv().expect("leader entered");

        let c2 = Arc::clone(&cache);
        let f2 = Arc::clone(&flights);
        let n2 = Arc::clone(&calls);
        let t2 = std::thread::spawn(move || {
            cached_window_parent_with_flight(
                &c2,
                &f2,
                77,
                10,
                scope,
                ttl,
                None,
                Instant::now,
                |_| {
                    n2.fetch_add(1, Ordering::SeqCst);
                    Some(Some(999))
                },
            )
        });

        let timed_out = cached_window_parent_with_flight(
            &cache,
            &flights,
            77,
            10,
            scope,
            ttl,
            Some(Instant::now() + Duration::from_millis(20)),
            Instant::now,
            |_| panic!("coalesced waiter must not invoke query on timeout"),
        );
        assert_eq!(timed_out, Bounded::TimedOut);

        let wait_deadline = Instant::now() + Duration::from_secs(2);
        while flights.flight_holders(&77) < 4 {
            assert!(
                Instant::now() < wait_deadline,
                "follower did not join in-flight leader"
            );
            std::thread::yield_now();
        }
        cache.lock().unwrap().invalidate_all();

        let fresh = cached_window_parent_with_flight(
            &cache,
            &flights,
            77,
            10,
            scope,
            ttl,
            None,
            Instant::now,
            |_| {
                calls.fetch_add(1, Ordering::SeqCst);
                Some(Some(12))
            },
        );
        assert_eq!(fresh, Bounded::Ready(Some(Some(12))));

        let _ = release_tx.send(());
        assert_eq!(t1.join().unwrap(), Bounded::Ready(Some(None)));
        assert_eq!(t2.join().unwrap(), Bounded::Ready(Some(None)));
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                77,
                10,
                scope,
                ttl,
                None,
                Instant::now,
                |_| panic!("fresh post-invalidation entry must remain cached"),
            ),
            Bounded::Ready(Some(Some(12)))
        );
    }

    #[test]
    fn verified_snapshot_prewarms_window_parent_cache_only_for_eligible_layer_zero() {
        let info = fixture(100, 42, 0, [0.0, 0.0, 800.0, 600.0]);
        let cache = Mutex::new(WindowParentCache::new());
        let flights = WindowParentFlights::new();
        let queries = Cell::new(0u32);
        let scope = WindowParentScope::Observed {
            observer_generation: 5,
        };
        let ttl = Duration::from_secs(300);

        let sheet = WindowDescription {
            layer: 1,
            ..info.clone()
        };
        let hidden = WindowDescription {
            is_on_screen: false,
            ..info.clone()
        };
        let transparent = WindowDescription {
            alpha: 0.0,
            ..info.clone()
        };
        let zero_wid = WindowDescription {
            window_id: 0,
            ..info.clone()
        };
        let zero_pid = WindowDescription {
            pid: 0,
            ..info.clone()
        };
        for (win, seen_layer, verified, fg, budget) in [
            (Some(&info), 0, false, false, true),
            (Some(&info), 0, true, true, true),
            (Some(&info), 0, true, false, false),
            (None, 0, true, false, true),
            (Some(&sheet), 1, true, false, true),
            (Some(&info), 1, true, false, true),
            (Some(&sheet), 0, true, false, true),
            (Some(&hidden), 0, true, false, true),
            (Some(&transparent), 0, true, false, true),
            (Some(&zero_wid), 0, true, false, true),
            (Some(&zero_pid), 0, true, false, true),
        ] {
            prewarm_if_eligible_with(win, seen_layer, verified, fg, budget, |_| {
                panic!("ineligible snapshot must not warm window parent cache");
            });
        }
        assert_eq!(queries.get(), 0);

        let warm = |win: &WindowDescription| {
            let _ = cached_window_parent_with_flight(
                &cache,
                &flights,
                win.window_id,
                win.pid,
                scope,
                ttl,
                None,
                Instant::now,
                |_| {
                    queries.set(queries.get() + 1);
                    Some(None)
                },
            );
        };
        prewarm_if_eligible_with(Some(&info), 0, true, false, true, warm);
        assert_eq!(queries.get(), 1);

        // Repeated snapshot and subsequent lookup make zero extra queries.
        prewarm_if_eligible_with(Some(&info), 0, true, false, true, warm);
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                info.window_id,
                info.pid,
                scope,
                ttl,
                None,
                Instant::now,
                |_| panic!("pre-warmed parent entry must hit with zero queries"),
            ),
            Bounded::Ready(Some(None))
        );
        assert_eq!(queries.get(), 1);
    }

    #[test]
    fn window_parent_cache_timestamps_before_query_and_fails_closed_on_clock_regression() {
        let cache = Mutex::new(WindowParentCache::new());
        let flights = WindowParentFlights::new();
        let ttl = Duration::from_secs(5);
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let scope = WindowParentScope::Unobserved { windows_epoch: 1 };

        // Query stalls for 4 s; entry must be stamped at start (t0), not completion (t0 + 4 s).
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                77,
                42,
                scope,
                ttl,
                None,
                || clock.get(),
                |_| {
                    clock.set(t0 + Duration::from_secs(4));
                    Some(None)
                },
            ),
            Bounded::Ready(Some(None))
        );

        // Clock regression before t0 must fail closed (miss).
        if let Some(before_t0) = t0.checked_sub(Duration::from_secs(1)) {
            let guard = cache.lock().unwrap();
            assert_eq!(
                lookup_cached_window_parent(&guard, 77, 42, scope, ttl, before_t0),
                None
            );
        }

        // At t0 + 4 s, entry is still fresh (4 < 5).
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                77,
                42,
                scope,
                ttl,
                None,
                || t0 + Duration::from_secs(4),
                |_| panic!("entry must remain fresh before t0 + ttl"),
            ),
            Bounded::Ready(Some(None))
        );

        // At t0 + 5 s (only 1 s after slow query finished), entry has expired and re-queries.
        let queries = Cell::new(0u32);
        assert_eq!(
            cached_window_parent_with_flight(
                &cache,
                &flights,
                77,
                42,
                scope,
                ttl,
                None,
                || t0 + Duration::from_secs(5),
                |_| {
                    queries.set(queries.get() + 1);
                    Some(Some(99))
                },
            ),
            Bounded::Ready(Some(Some(99)))
        );
        assert_eq!(queries.get(), 1);
    }
}
