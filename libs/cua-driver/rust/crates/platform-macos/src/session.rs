// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Security-session capability probe.
//!
//! AppKit's `+[NSApplication sharedApplication]` registers the process with
//! the Window Server (`_RegisterApplication`). When the calling process has
//! no graphic-session access — `cua-driver mcp` spawned as a stdio child from
//! an SSH session, a `LaunchDaemon`, or a headless CI runner — that
//! registration **aborts the whole process with SIGABRT** before any error
//! reaches the caller (issue #1724).
//!
//! `SessionGetInfo` answers "can this session talk to the Window Server?"
//! *without* touching AppKit, so we can gate overlay init on it and degrade
//! to a headless MCP server instead of crashing. This is the macOS analogue
//! of the Session-0 short-circuit guard used on Windows.

// `SecuritySessionId` and `SessionAttributeBits` are both 32-bit ints in
// <Security/AuthSession.h>.
type SecuritySessionId = i32;
type SessionAttributeBits = u32;

/// `callerSecuritySession` — the session of the calling process.
const CALLER_SECURITY_SESSION: SecuritySessionId = -1;
/// `sessionHasGraphicAccess` — the session can use the Window Server.
const SESSION_HAS_GRAPHIC_ACCESS: SessionAttributeBits = 0x0010;

#[link(name = "Security", kind = "framework")]
extern "C" {
    fn SessionGetInfo(
        session: SecuritySessionId,
        session_id: *mut SecuritySessionId,
        attributes: *mut SessionAttributeBits,
    ) -> i32; // OSStatus; errSecSuccess == 0
}

/// Whether the current security session can use the Window Server (and thus
/// safely initialize AppKit). On any failure we return `false` — skipping the
/// overlay is always recoverable, but a wrong `true` re-introduces the
/// `_RegisterApplication` SIGABRT (issue #1724).
pub fn has_graphic_access() -> bool {
    let mut session_id: SecuritySessionId = 0;
    let mut attributes: SessionAttributeBits = 0;
    let status =
        unsafe { SessionGetInfo(CALLER_SECURITY_SESSION, &mut session_id, &mut attributes) };
    status == 0 && (attributes & SESSION_HAS_GRAPHIC_ACCESS) != 0
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGSessionCopyCurrentDictionary() -> core_foundation::dictionary::CFDictionaryRef;
}

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Once};
use std::time::{Duration, Instant};

/// Safety TTL for the cached unlocked (`false`) screen-lock flag while
/// distributed and workspace notifications are registered. Every lock, unlock,
/// screen-saver, session-switch, and display-sleep/wake notification
/// invalidates the cache without synthesizing `true` so the next check confirms
/// `CGSSessionScreenIsLocked` live; locked (`true`) results are never cached.
const SCREEN_LOCK_CACHE_TTL: Duration = Duration::from_secs(60);

const DISTRIBUTED_INVALIDATION_NOTIFICATIONS: &[&str] = &[
    "com.apple.screenIsLocked",
    "com.apple.screenIsUnlocked",
    "com.apple.screensaver.didstart",
    "com.apple.screensaver.didstop",
];

const WORKSPACE_INVALIDATION_NOTIFICATIONS: &[&str] = &[
    "NSWorkspaceSessionDidResignActiveNotification",
    "NSWorkspaceScreensDidSleepNotification",
    "NSWorkspaceScreensDidWakeNotification",
];

struct ScreenLockCache {
    /// Incremented on every notification or invalidation (including a live
    /// `locked = true` probe) so a concurrent `CGSessionCopyCurrentDictionary`
    /// read started before the transition cannot write a stale `false` back.
    generation: u64,
    /// Cached unlocked (`false`) observation and its timestamp. `true` is never
    /// cached so subsequent checks always confirm lock state live.
    entry: Option<(bool, Instant)>,
    observer_installed: bool,
}

impl ScreenLockCache {
    const fn new() -> Self {
        Self {
            generation: 0,
            entry: None,
            observer_installed: false,
        }
    }

    fn invalidate(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entry = None;
    }

    fn record_probe(&mut self, generation: u64, locked: bool, fetched_at: Instant) {
        if self.generation == generation && self.observer_installed {
            if !locked {
                self.entry = Some((false, fetched_at));
            } else {
                // Never cache `true`: invalidate to clear any prior unlocked
                // entry and bump `generation` so a concurrent pre-lock `false`
                // probe cannot write back a stale unlocked result.
                self.invalidate();
            }
        }
    }

    fn mark_observer_installed(&mut self) {
        if !self.observer_installed {
            self.observer_installed = true;
            self.invalidate();
        }
    }
}

fn screen_lock_cache() -> &'static Mutex<ScreenLockCache> {
    static CACHE: Mutex<ScreenLockCache> = Mutex::new(ScreenLockCache::new());
    &CACHE
}

fn lock_screen_lock_cache(
    cache: &Mutex<ScreenLockCache>,
) -> std::sync::MutexGuard<'_, ScreenLockCache> {
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn screen_locked_cached_with<N, F>(
    cache: &Mutex<ScreenLockCache>,
    ttl: Duration,
    now: N,
    probe: F,
) -> bool
where
    N: Fn() -> Instant,
    F: FnOnce() -> bool,
{
    let (generation, should_store) = {
        let guard = lock_screen_lock_cache(cache);
        if guard.observer_installed {
            let current = now();
            if let Some((false, fetched_at)) = guard.entry {
                let age = current
                    .checked_duration_since(fetched_at)
                    .unwrap_or(Duration::ZERO);
                if age < ttl {
                    return false;
                }
            }
        }
        (guard.generation, guard.observer_installed)
    };
    let locked = probe();
    if should_store {
        let fetched_at = now();
        lock_screen_lock_cache(cache).record_probe(generation, locked, fetched_at);
    }
    locked
}

fn screen_locked_fresh_recordable_with<N, C, F>(
    cache: &Mutex<ScreenLockCache>,
    now: N,
    can_cache_unlocked: C,
    probe: F,
) -> bool
where
    N: Fn() -> Instant,
    C: FnOnce() -> bool,
    F: FnOnce() -> bool,
{
    let generation = lock_screen_lock_cache(cache).generation;
    let started_at = now();
    let locked = probe();
    if locked || can_cache_unlocked() {
        lock_screen_lock_cache(cache).record_probe(generation, locked, started_at);
    }
    locked
}

fn screen_locked_fresh_with<N, F>(cache: &Mutex<ScreenLockCache>, now: N, probe: F) -> bool
where
    N: Fn() -> Instant,
    F: FnOnce() -> bool,
{
    screen_locked_fresh_recordable_with(cache, now, || true, probe)
}

/// Subscribe once to lock, unlock, screen-saver, session-switch, and
/// display-sleep notifications on a private serial `NSOperationQueue` so
/// [`screen_locked`] avoids issuing `CGSessionCopyCurrentDictionary` on every
/// unlocked action. Every notification only invalidates the cached unlocked
/// entry so the next check confirms lock state live. Safe to call from any
/// thread; no-op without graphic access.
pub(crate) fn handle_screen_lock_invalidation() {
    lock_screen_lock_cache(screen_lock_cache()).invalidate();
    crate::input::skylight::invalidate_primed_key_windows();
}

pub(crate) fn install_screen_lock_observer() -> bool {
    use std::sync::atomic::{AtomicBool, Ordering};
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.load(Ordering::Acquire) {
        return true;
    }
    if !has_graphic_access() {
        return false;
    }
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        use objc2::{class, msg_send};
        use objc2_app_kit::NSWorkspace;
        use objc2_foundation::{NSNotification, NSNotificationCenter, NSOperationQueue, NSString};
        use std::ptr::NonNull;

        let queue = unsafe { NSOperationQueue::new() };
        unsafe { queue.setMaxConcurrentOperationCount(1) };

        let register_on = |center: &NSNotificationCenter, name: &str, handler: fn()| {
            let ns_name = NSString::from_str(name);
            let block = block2::RcBlock::new(move |_note: NonNull<NSNotification>| {
                handler();
            });
            std::mem::forget(unsafe {
                center.addObserverForName_object_queue_usingBlock(
                    Some(&ns_name),
                    None,
                    Some(&queue),
                    &block,
                )
            });
        };

        fn on_invalidated() {
            handle_screen_lock_invalidation();
            crate::events::note_displays();
        }
        fn on_session_became_active() {
            lock_screen_lock_cache(screen_lock_cache()).invalidate();
            crate::input::skylight::invalidate_space_cache();
        }

        // SAFETY: `+[NSDistributedNotificationCenter defaultCenter]` returns an
        // `NSNotificationCenter` subclass instance valid for the process.
        let distributed: Option<&NSNotificationCenter> =
            unsafe { msg_send![class!(NSDistributedNotificationCenter), defaultCenter] };
        let Some(distributed) = distributed else {
            return;
        };

        // Notifications only invalidate rather than synthesizing `locked = true`.
        // In particular, `NSWorkspaceSessionDidResignActiveNotification` fires on
        // multi-session hosts (Fast User Switching / background GUI sessions)
        // even when `CGSSessionScreenIsLocked` is still `false`.
        for &name in DISTRIBUTED_INVALIDATION_NOTIFICATIONS {
            register_on(distributed, name, on_invalidated);
        }

        let workspace_center = unsafe { NSWorkspace::sharedWorkspace().notificationCenter() };
        for &name in WORKSPACE_INVALIDATION_NOTIFICATIONS {
            register_on(&workspace_center, name, on_invalidated);
        }
        register_on(
            &workspace_center,
            "NSWorkspaceSessionDidBecomeActiveNotification",
            on_session_became_active,
        );

        // Mark installed only after observers are registered so no lock
        // transition is missed between installation and the first cached read.
        lock_screen_lock_cache(screen_lock_cache()).mark_observer_installed();
        crate::input::skylight::invalidate_primed_key_windows();
        INSTALLED.store(true, Ordering::Release);
    });
    INSTALLED.load(Ordering::Acquire)
}

fn read_screen_locked_live() -> bool {
    use core_foundation::base::TCFType;
    use core_foundation::boolean::CFBoolean;
    use core_foundation::dictionary::CFDictionary;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;

    let raw = unsafe { CGSessionCopyCurrentDictionary() };
    if raw.is_null() {
        return false;
    }
    // SAFETY: the "Copy" function returns a +1 reference we now own.
    let dict: CFDictionary = unsafe { CFDictionary::wrap_under_create_rule(raw) };
    let key = CFString::from_static_string("CGSSessionScreenIsLocked");
    let Some(value) = dict.find(key.as_CFTypeRef() as *const _) else {
        return false;
    };
    let value = unsafe { core_foundation::base::CFType::wrap_under_get_rule(*value as _) };
    if let Some(flag) = value.downcast::<CFBoolean>() {
        return flag.into();
    }
    value
        .downcast::<CFNumber>()
        .and_then(|number| number.to_i64())
        .is_some_and(|number| number != 0)
}

/// Whether the login session currently reports its screen as locked
/// (`CGSSessionScreenIsLocked` in `CGSessionCopyCurrentDictionary`).
///
/// Only unlocked (`false`) results are cached (up to [`SCREEN_LOCK_CACHE_TTL`]).
/// Distributed lock/unlock/screen-saver and workspace session/sleep
/// notifications only invalidate the cache without synthesizing `true`, so
/// `NSWorkspaceSessionDidResignActiveNotification` on multi-session hosts (Fast
/// User Switching / background GUI sessions) never causes a false-positive lock
/// when `CGSSessionScreenIsLocked` is `false`. Locked (`true`) results are never
/// cached and are always confirmed live on subsequent calls.
///
/// On macOS 14 and later the screen saver and display sleep put the session
/// behind the lock screen (`loginwindow` frontmost) even before a password is
/// required, and while that holds every app's `AXWindows` reads as empty.
/// Callers that require an uncached check even when recently unlocked (such as
/// `locked_input`, degraded AX reads where `AXWindows` is empty, or post-wake
/// shield polling) call [`screen_locked_fresh`]. `false` when the session
/// dictionary is unavailable (no window-server session) or the key is absent.
pub fn screen_locked() -> bool {
    if !has_graphic_access() {
        return false;
    }
    install_screen_lock_observer();
    screen_locked_cached_with(
        screen_lock_cache(),
        SCREEN_LOCK_CACHE_TTL,
        Instant::now,
        read_screen_locked_live,
    )
}

/// Uncached read of `CGSSessionScreenIsLocked` via
/// `CGSessionCopyCurrentDictionary`. Caches the result only when unlocked
/// (`false`) and no invalidation occurred while the read was in flight; a
/// locked (`true`) result invalidates and clears the cache instead of being
/// cached.
pub fn screen_locked_fresh() -> bool {
    if !has_graphic_access() {
        return false;
    }
    screen_locked_fresh_with(screen_lock_cache(), Instant::now, read_screen_locked_live)
}

struct ScreenLockFlightState {
    /// `None` while the worker is running, `Some(Some(locked))` on normal
    /// return, and `Some(None)` if the worker panicked.
    result: Option<Option<bool>>,
    /// Active callers still awaiting this flight.
    waiters: usize,
    /// Set once the last active waiter times out so subsequent callers fail
    /// fast until the abandoned worker exits.
    stalled: bool,
}

struct ScreenLockFlight {
    generation: u64,
    state: Mutex<ScreenLockFlightState>,
    done: Condvar,
    expired: Arc<AtomicBool>,
}

/// Single-slot, generation-fenced, 0-TTL gate for bounded screen-lock probes.
///
/// Concurrent callers observing the same cache generation join a healthy
/// in-flight probe (waiting up to their own `timeout`) instead of spawning a
/// second thread or failing immediately. Once every waiter has timed out, the
/// flight is marked `stalled` and `expired`: later callers fail fast until the
/// worker finishes, and a late `false` result skips populating the cache.
/// Lock order is strictly `current` -> `flight.state` (never reversed, and
/// `ScreenLockCache` is never held when acquiring either lock).
struct ScreenLockGate {
    current: Mutex<Option<Arc<ScreenLockFlight>>>,
}

impl ScreenLockGate {
    const fn new() -> Self {
        Self {
            current: Mutex::new(None),
        }
    }

    fn join_or_start<F>(
        self: &Arc<Self>,
        generation: u64,
        probe: F,
    ) -> Option<Arc<ScreenLockFlight>>
    where
        F: FnOnce(Arc<AtomicBool>) -> bool + Send + 'static,
    {
        let mut slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flight) = slot.as_ref() {
            let mut st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.stalled || flight.generation != generation {
                return None;
            }
            st.waiters = st.waiters.saturating_add(1);
            return Some(Arc::clone(flight));
        }
        let flight = Arc::new(ScreenLockFlight {
            generation,
            state: Mutex::new(ScreenLockFlightState {
                result: None,
                waiters: 1,
                stalled: false,
            }),
            done: Condvar::new(),
            expired: Arc::new(AtomicBool::new(false)),
        });
        let worker_gate = Arc::clone(self);
        let worker_flight = Arc::clone(&flight);
        let worker_expired = Arc::clone(&flight.expired);
        std::thread::Builder::new()
            .name("cua-screen-lock".into())
            .spawn(move || {
                let answer = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    probe(worker_expired)
                }))
                .ok();
                // Publish and clear under `current` -> `flight.state` so no
                // caller can join a finished flight and nothing is retained.
                let mut slot = worker_gate
                    .current
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if slot
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(cur, &worker_flight))
                {
                    *slot = None;
                }
                let mut st = worker_flight
                    .state
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                st.result = Some(answer);
                worker_flight.done.notify_all();
            })
            .ok()?;
        *slot = Some(Arc::clone(&flight));
        Some(flight)
    }

    #[cfg(test)]
    fn is_in_flight(&self) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

static SCREEN_LOCK_GATE: LazyLock<Arc<ScreenLockGate>> =
    LazyLock::new(|| Arc::new(ScreenLockGate::new()));

fn screen_locked_fresh_bounded_with<F>(
    gate: &Arc<ScreenLockGate>,
    has_graphic: bool,
    generation: u64,
    timeout: Duration,
    probe: F,
) -> Option<bool>
where
    F: FnOnce(Arc<AtomicBool>) -> bool + Send + 'static,
{
    if !has_graphic {
        return Some(false);
    }
    if timeout.is_zero() {
        return None;
    }
    let flight = gate.join_or_start(generation, probe)?;
    let st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
    let (mut st, _) = flight
        .done
        .wait_timeout_while(st, timeout, |s| s.result.is_none())
        .unwrap_or_else(|e| e.into_inner());
    st.waiters = st.waiters.saturating_sub(1);
    match st.result {
        Some(answer) => answer,
        None => {
            if st.waiters == 0 {
                st.stalled = true;
                flight.expired.store(true, Ordering::Release);
            }
            None
        }
    }
}

/// Bounded version of [`screen_locked_fresh`] backed by a single-slot,
/// generation-fenced gate so a stalled `CGSessionCopyCurrentDictionary` IPC
/// never blocks past `timeout` or spawns unbounded worker threads.
///
/// Concurrent callers observing the same cache generation coalesce onto a
/// healthy in-flight probe up to their own `timeout`. Returns `Some(false)`
/// immediately without graphic-session access, and `None` when `timeout` is
/// zero, expires, panics, an earlier probe is stalled, or a lock-state
/// invalidation advanced the generation while an earlier probe was running.
pub(crate) fn screen_locked_fresh_bounded(timeout: Duration) -> Option<bool> {
    if !has_graphic_access() {
        return Some(false);
    }
    let generation = lock_screen_lock_cache(screen_lock_cache()).generation;
    screen_locked_fresh_bounded_with(&SCREEN_LOCK_GATE, true, generation, timeout, |expired| {
        screen_locked_fresh_recordable_with(
            screen_lock_cache(),
            Instant::now,
            || !expired.load(Ordering::Acquire),
            read_screen_locked_live,
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolves the CoreGraphics symbol and reads the session dictionary
    /// without crashing, with or without a window-server session.
    #[test]
    fn screen_lock_probe_does_not_abort() {
        let _ = screen_locked();
        let _ = screen_locked_fresh();
    }

    #[test]
    fn screen_lock_cache_hits_invalidates_and_rejects_stale_reads() {
        use std::cell::Cell;

        let cache = Mutex::new(ScreenLockCache::new());
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let probes = Cell::new(0u32);
        let ttl = Duration::from_secs(60);

        // Before the observer is installed, every read probes live and does not cache.
        for _ in 0..2 {
            assert!(!screen_locked_cached_with(
                &cache,
                ttl,
                || clock.get(),
                || {
                    probes.set(probes.get() + 1);
                    false
                }
            ));
        }
        assert_eq!(probes.get(), 2);

        // Once installed, first unlocked read populates cache; subsequent reads within TTL hit cache.
        lock_screen_lock_cache(&cache).mark_observer_installed();
        assert!(!screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                false
            }
        ));
        clock.set(t0 + Duration::from_secs(59));
        assert!(!screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || { panic!("cached unlocked state must not probe within TTL") }
        ));
        assert_eq!(probes.get(), 3);

        // Invalidation clears the cached unlocked entry so the next read verifies live.
        let gen_before = lock_screen_lock_cache(&cache).generation;
        lock_screen_lock_cache(&cache).invalidate();
        assert_eq!(
            lock_screen_lock_cache(&cache).generation,
            gen_before.wrapping_add(1)
        );
        assert!(lock_screen_lock_cache(&cache).entry.is_none());
        assert!(!screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                false
            }
        ));
        assert_eq!(probes.get(), 4);

        // A stale concurrent read that started before `invalidate()` cannot write `false` back.
        lock_screen_lock_cache(&cache).invalidate();
        let stale = screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                lock_screen_lock_cache(&cache).invalidate();
                false
            },
        );
        assert!(!stale);
        assert!(lock_screen_lock_cache(&cache).entry.is_none());
        assert!(screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                true
            }
        ));
        assert_eq!(probes.get(), 5);

        // `screen_locked_fresh_with` always probes live, respects concurrent invalidation,
        // and caches `false` when no invalidation happened in flight.
        assert!(!screen_locked_fresh_with(
            &cache,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                lock_screen_lock_cache(&cache).invalidate();
                false
            }
        ));
        assert_eq!(probes.get(), 6);
        assert!(lock_screen_lock_cache(&cache).entry.is_none());

        assert!(!screen_locked_fresh_with(
            &cache,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                false
            }
        ));
        assert_eq!(probes.get(), 7);
        assert!(!screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || { panic!("fresh unlocked read should refresh cached value") }
        ));

        // Expiry past TTL triggers a fresh probe.
        clock.set(clock.get() + ttl);
        assert!(!screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                false
            }
        ));
        assert_eq!(probes.get(), 8);
    }

    #[test]
    fn screen_lock_cache_never_caches_locked_result() {
        use std::cell::Cell;

        let cache = Mutex::new(ScreenLockCache::new());
        lock_screen_lock_cache(&cache).mark_observer_installed();
        let clock = Cell::new(Instant::now());
        let probes = Cell::new(0u32);
        let ttl = Duration::from_secs(60);

        // `screen_locked_cached_with` returning `true` does not populate the cache.
        assert!(screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                true
            }
        ));
        assert_eq!(probes.get(), 1);
        assert!(lock_screen_lock_cache(&cache).entry.is_none());

        // An immediate follow-up call (same instant, no notification) probes live and sees `false`.
        assert!(!screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                false
            }
        ));
        assert_eq!(probes.get(), 2);
        assert_eq!(
            lock_screen_lock_cache(&cache).entry,
            Some((false, clock.get()))
        );

        // `screen_locked_fresh_with` returning `true` clears a cached `false` and never caches `true`.
        assert!(screen_locked_fresh_with(
            &cache,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                true
            }
        ));
        assert_eq!(probes.get(), 3);
        assert!(lock_screen_lock_cache(&cache).entry.is_none());

        // Next cached check immediately probes live and observes `false` without waiting for TTL.
        assert!(!screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                false
            }
        ));
        assert_eq!(probes.get(), 4);

        // A concurrent live `true` probe bumps `generation` so an older in-flight `false`
        // probe cannot repopulate the cache with a stale unlocked entry.
        lock_screen_lock_cache(&cache).invalidate();
        let stale = screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                assert!(screen_locked_fresh_with(
                    &cache,
                    || clock.get(),
                    || {
                        probes.set(probes.get() + 1);
                        true
                    }
                ));
                false
            },
        );
        assert!(!stale);
        assert_eq!(probes.get(), 5);
        assert!(lock_screen_lock_cache(&cache).entry.is_none());
        assert!(screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                true
            }
        ));
        assert_eq!(probes.get(), 6);
    }

    #[test]
    fn lock_and_session_resign_notifications_invalidate_without_synthesizing_locked() {
        use std::cell::Cell;

        assert!(DISTRIBUTED_INVALIDATION_NOTIFICATIONS.contains(&"com.apple.screenIsLocked"));
        assert!(DISTRIBUTED_INVALIDATION_NOTIFICATIONS.contains(&"com.apple.screenIsUnlocked"));
        assert!(WORKSPACE_INVALIDATION_NOTIFICATIONS
            .contains(&"NSWorkspaceSessionDidResignActiveNotification"));

        let cache = Mutex::new(ScreenLockCache::new());
        lock_screen_lock_cache(&cache).mark_observer_installed();
        let clock = Cell::new(Instant::now());
        let probes = Cell::new(0u32);
        let ttl = Duration::from_secs(60);

        for _notification in [
            "NSWorkspaceSessionDidResignActiveNotification",
            "com.apple.screenIsLocked",
        ] {
            // Seed a cached unlocked result.
            let _ = screen_locked_fresh_with(&cache, || clock.get(), || false);
            assert!(lock_screen_lock_cache(&cache).entry.is_some());

            // Notification handler invalidates instead of writing `true`.
            lock_screen_lock_cache(&cache).invalidate();
            assert!(lock_screen_lock_cache(&cache).entry.is_none());

            // When `CGSessionCopyCurrentDictionary` reports unlocked, `screen_locked`
            // probes live and returns `false` rather than synthesizing `true`.
            let before = probes.get();
            assert!(!screen_locked_cached_with(
                &cache,
                ttl,
                || clock.get(),
                || {
                    probes.set(probes.get() + 1);
                    false
                }
            ));
            assert_eq!(probes.get(), before + 1);
        }
    }

    /// The probe must resolve the `Security` symbol and return a `bool`
    /// without aborting. We can't assert the value: it's `true` on a dev GUI
    /// session and `false` on a headless CI runner — which is exactly the
    /// distinction the guard relies on (issue #1724).
    #[test]
    fn graphic_access_probe_does_not_abort() {
        let _ = has_graphic_access();
    }

    #[test]
    fn screen_locked_fresh_bounded_handles_headless_zero_timeout_coalescing_and_expiry() {
        use std::cell::Cell;
        use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
        use std::sync::mpsc;

        let gate = Arc::new(ScreenLockGate::new());
        assert_eq!(
            screen_locked_fresh_bounded_with(&gate, false, 1, Duration::from_secs(1), |_| {
                panic!("headless must not invoke probe");
            }),
            Some(false)
        );
        assert_eq!(
            screen_locked_fresh_bounded_with(&gate, true, 1, Duration::ZERO, |_| {
                panic!("zero timeout must not invoke probe");
            }),
            None
        );
        assert_eq!(
            screen_locked_fresh_bounded_with(&gate, true, 1, Duration::from_secs(2), |_| true),
            Some(true)
        );
        assert_eq!(
            screen_locked_fresh_bounded_with(&gate, true, 1, Duration::from_secs(2), |_| false),
            Some(false)
        );

        // Concurrent healthy callers on the same generation coalesce onto one probe;
        // a caller on a newer generation fails closed without spawning a second probe;
        // a short-timeout waiter leaving another waiter active does not stall it.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let spawns = Arc::new(AtomicUsize::new(0));
        let spawns_w = Arc::clone(&spawns);
        let saw_expired = Arc::new(AtomicBool::new(false));
        let saw_expired_w = Arc::clone(&saw_expired);
        let gate_a = Arc::clone(&gate);
        let leader = std::thread::spawn(move || {
            screen_locked_fresh_bounded_with(
                &gate_a,
                true,
                7,
                Duration::from_secs(2),
                move |expired| {
                    spawns_w.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    saw_expired_w.store(expired.load(Ordering::Acquire), Ordering::SeqCst);
                    false
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        // Newer generation cannot join the pre-invalidation flight and fails closed.
        let stale_gen =
            screen_locked_fresh_bounded_with(&gate, true, 8, Duration::from_secs(1), |_| {
                panic!("stale-generation refusal must not spawn a second probe");
            });
        assert_eq!(stale_gen, None);

        // Short-timeout waiter exits cleanly without marking the flight stalled/expired.
        let short =
            screen_locked_fresh_bounded_with(&gate, true, 7, Duration::from_millis(5), |_| {
                panic!("coalesced waiter must not spawn a second probe");
            });
        assert_eq!(short, None);

        // Coalesced waiter on the same generation shares the probe and gets the result.
        let gate_b = Arc::clone(&gate);
        let joiner = std::thread::spawn(move || {
            screen_locked_fresh_bounded_with(&gate_b, true, 7, Duration::from_secs(2), |_| {
                panic!("coalesced waiter must not spawn a second probe");
            })
        });
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let count = gate
                .current
                .lock()
                .unwrap()
                .as_ref()
                .map_or(0, |f| f.state.lock().unwrap().waiters);
            if count == 2 {
                break;
            }
            assert!(Instant::now() < wait_deadline, "joiner did not attach");
            std::thread::yield_now();
        }
        let _ = release_tx.send(());
        assert_eq!(leader.join().unwrap(), Some(false));
        assert_eq!(joiner.join().unwrap(), Some(false));
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert!(!saw_expired.load(Ordering::SeqCst));

        // Once the last waiter times out:
        // 1. Timeout returns None and expires the worker's timeout flag.
        // 2. A concurrent second caller fails fast without waiting or spawning.
        // 3. Once the worker exits, the slot reopens cleanly.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let timed_out_flag = Arc::new(AtomicBool::new(false));
        let timed_out_worker = Arc::clone(&timed_out_flag);
        let gate_bg = Arc::clone(&gate);
        let spawns_w = Arc::clone(&spawns);

        let handle = std::thread::spawn(move || {
            screen_locked_fresh_bounded_with(
                &gate_bg,
                true,
                7,
                Duration::from_millis(15),
                move |expired| {
                    spawns_w.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    timed_out_worker.store(expired.load(Ordering::Acquire), Ordering::SeqCst);
                    let _ = done_tx.send(());
                    true
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(handle.join().unwrap(), None);
        assert_eq!(spawns.load(Ordering::SeqCst), 2);

        let fail_fast_started = Instant::now();
        let second =
            screen_locked_fresh_bounded_with(&gate, true, 7, Duration::from_secs(2), |_| {
                panic!("stalled slot must not spawn a second probe");
            });
        assert_eq!(second, None);
        assert!(
            fail_fast_started.elapsed() < Duration::from_millis(500),
            "stalled slot must fail fast instead of waiting"
        );

        let _ = release_tx.send(());
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(timed_out_flag.load(Ordering::SeqCst));
        let deadline = Instant::now() + Duration::from_secs(2);
        while gate.is_in_flight() {
            assert!(Instant::now() < deadline, "gate did not reopen");
            std::thread::yield_now();
        }
        assert_eq!(
            screen_locked_fresh_bounded_with(&gate, true, 7, Duration::from_secs(2), |_| false),
            Some(false)
        );

        // Cache write contract on expiry and start-time stamping:
        let cache = Mutex::new(ScreenLockCache::new());
        lock_screen_lock_cache(&cache).mark_observer_installed();
        let t0 = Instant::now();
        let clock = Cell::new(t0);

        // Expired `false` must NOT populate the cache.
        assert!(!screen_locked_fresh_recordable_with(
            &cache,
            || clock.get(),
            || false,
            || false,
        ));
        assert!(lock_screen_lock_cache(&cache).entry.is_none());

        // Non-expired `false` populates the cache using the pre-probe timestamp.
        assert!(!screen_locked_fresh_recordable_with(
            &cache,
            || clock.get(),
            || true,
            || {
                clock.set(t0 + Duration::from_secs(10));
                false
            },
        ));
        assert_eq!(lock_screen_lock_cache(&cache).entry, Some((false, t0)));

        // Expired `true` still invalidates an existing cached `false` entry.
        assert!(screen_locked_fresh_recordable_with(
            &cache,
            || clock.get(),
            || false,
            || true,
        ));
        assert!(lock_screen_lock_cache(&cache).entry.is_none());
    }
}
