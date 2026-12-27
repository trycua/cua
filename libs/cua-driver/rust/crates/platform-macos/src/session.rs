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

use crate::event_cache::EventCache;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Once};
use std::time::{Duration, Instant};

/// Safety TTL for the cached unlocked (`false`) screen-lock flag while
/// distributed and workspace notifications are registered. Every lock, unlock,
/// screen-saver, session-switch, and display- and system-sleep/wake notification
/// invalidates the cache without synthesizing `true` so the next check confirms
/// `CGSSessionScreenIsLocked` live; locked (`true`) results are never cached.
pub(crate) const SCREEN_LOCK_CACHE_TTL: Duration = Duration::from_secs(60);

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
    "NSWorkspaceWillSleepNotification",
    "NSWorkspaceDidWakeNotification",
];

/// Holds only that the screen is unlocked: a locked one is always read again.
static UNLOCKED: EventCache<()> = EventCache::new();

fn handle_screen_lock_invalidation_on(cache: &EventCache<()>) {
    cache.invalidate();
    crate::input::skylight::invalidate_primed_key_windows();
}

/// Invalidate the shared screen-lock cache entry and primed key windows so the
/// next check confirms `CGSSessionScreenIsLocked` live.
pub(crate) fn handle_screen_lock_invalidation() {
    handle_screen_lock_invalidation_on(&UNLOCKED);
}

/// Subscribe once to lock, unlock, screen-saver, session-switch, and display-
/// and system-sleep/wake notifications on a private serial `NSOperationQueue`
/// so [`screen_locked`] avoids issuing `CGSessionCopyCurrentDictionary` on
/// every unlocked action. Every notification only invalidates the cached
/// unlocked entry so the next check confirms lock state live. Safe to call from
/// any thread; no-op without graphic access.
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
            UNLOCKED.invalidate();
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
        UNLOCKED.observe();
        crate::input::skylight::invalidate_primed_key_windows();
        INSTALLED.store(true, Ordering::Release);
    });
    INSTALLED.load(Ordering::Acquire)
}

fn read_unlocked() -> Option<()> {
    (!read_screen_locked_live()).then_some(())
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
/// per-key `locked_input` dispatch checks, degraded AX reads where `AXWindows`
/// is empty or the app is unresponsive, or post-wake shield polling) call
/// [`screen_locked_fresh`] or [`screen_locked_fresh_bounded`]. `false` when the session
/// dictionary is unavailable (no window-server session) or the key is absent.
pub fn screen_locked() -> bool {
    if !has_graphic_access() {
        return false;
    }
    install_screen_lock_observer();
    UNLOCKED.get(SCREEN_LOCK_CACHE_TTL, read_unlocked).is_none()
}

pub(crate) fn screen_locked_if_cached_with(
    cache: &EventCache<()>,
    ttl: Duration,
    now: impl FnOnce() -> Instant,
) -> Option<bool> {
    cache.cached_with(ttl, now).map(|()| false)
}

/// Returns `Some(false)` when the session lock-state notification observer is
/// installed and the cache holds an uninvalidated unlocked entry younger than
/// [`SCREEN_LOCK_CACHE_TTL`].
///
/// Returns `None` without calling `CGSessionCopyCurrentDictionary` when the
/// observer is not installed or the cache is empty, expired, invalidated, or
/// timestamped ahead of the current clock. Locked (`true`) observations are
/// never stored in [`UNLOCKED`], so recovery probes always confirm live.
pub(crate) fn screen_locked_if_cached() -> Option<bool> {
    screen_locked_if_cached_with(&UNLOCKED, SCREEN_LOCK_CACHE_TTL, Instant::now)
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
    UNLOCKED.refresh(read_unlocked).is_none()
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
/// [`UNLOCKED`] is never held when acquiring either lock).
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
    let generation = UNLOCKED.generation();
    screen_locked_fresh_bounded_with(&SCREEN_LOCK_GATE, true, generation, timeout, |expired| {
        let in_time = || !expired.load(Ordering::Acquire);
        UNLOCKED.refresh_if(in_time, read_unlocked).is_none()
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
    }

    #[test]
    fn screen_locked_if_cached_requires_observer_fresh_unlocked_and_uninvalidated() {
        assert!(DISTRIBUTED_INVALIDATION_NOTIFICATIONS.contains(&"com.apple.screenIsLocked"));
        assert!(DISTRIBUTED_INVALIDATION_NOTIFICATIONS.contains(&"com.apple.screenIsUnlocked"));
        assert!(WORKSPACE_INVALIDATION_NOTIFICATIONS
            .contains(&"NSWorkspaceSessionDidResignActiveNotification"));
        assert!(WORKSPACE_INVALIDATION_NOTIFICATIONS
            .contains(&"NSWorkspaceScreensDidSleepNotification"));
        assert!(
            WORKSPACE_INVALIDATION_NOTIFICATIONS.contains(&"NSWorkspaceScreensDidWakeNotification")
        );
        assert!(WORKSPACE_INVALIDATION_NOTIFICATIONS.contains(&"NSWorkspaceWillSleepNotification"));
        assert!(WORKSPACE_INVALIDATION_NOTIFICATIONS.contains(&"NSWorkspaceDidWakeNotification"));

        let cache = EventCache::new();
        let t0 = Instant::now();
        let ttl = SCREEN_LOCK_CACHE_TTL;

        // Empty cache misses before and after observer installation.
        assert_eq!(screen_locked_if_cached_with(&cache, ttl, || t0), None);
        cache.observe();
        assert_eq!(screen_locked_if_cached_with(&cache, ttl, || t0), None);

        // Fresh unlocked entry without observer installed misses fail-closed.
        cache.seed_for_test(false, Some(((), t0)));
        assert_eq!(
            screen_locked_if_cached_with(&cache, ttl, || t0 + Duration::from_secs(10)),
            None
        );

        // Fresh unlocked entry with observer installed hits strictly below TTL.
        cache.seed_for_test(true, Some(((), t0)));
        assert_eq!(
            screen_locked_if_cached_with(&cache, ttl, || t0),
            Some(false)
        );
        assert_eq!(
            screen_locked_if_cached_with(&cache, ttl, || t0 + Duration::from_secs(10)),
            Some(false)
        );
        assert_eq!(
            screen_locked_if_cached_with(&cache, ttl, || t0 + Duration::from_secs(59)),
            Some(false)
        );

        // At or past TTL misses fail-closed.
        assert_eq!(screen_locked_if_cached_with(&cache, ttl, || t0 + ttl), None);
        assert_eq!(
            screen_locked_if_cached_with(&cache, ttl, || t0 + ttl + Duration::from_secs(1)),
            None
        );

        // Clock regression (`now < fetched_at`) fails closed.
        cache.seed_for_test(true, Some(((), t0 + Duration::from_secs(1))));
        assert_eq!(screen_locked_if_cached_with(&cache, ttl, || t0), None);

        // Recording a live locked probe (`None`) clears a prior unlocked entry
        // and advances `generation` so recovery probes live.
        cache.seed_for_test(true, Some(((), t0)));
        let gen_before = cache.generation();
        assert_eq!(cache.refresh(|| None), None);
        assert_eq!(cache.generation(), gen_before.wrapping_add(1));
        assert_eq!(
            screen_locked_if_cached_with(&cache, ttl, || t0 + Duration::from_secs(10)),
            None
        );

        // Invalidation via the notification helper clears a fresh unlocked entry,
        // bumps generation, and invalidates primed key windows.
        cache.seed_for_test(true, Some(((), t0)));
        let gen_before = cache.generation();
        let primed_before = crate::input::skylight::thread_primed_invalidations_for_test();
        handle_screen_lock_invalidation_on(&cache);
        assert_eq!(cache.generation(), gen_before.wrapping_add(1));
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            primed_before + 1
        );
        assert_eq!(
            screen_locked_if_cached_with(&cache, ttl, || t0 + Duration::from_secs(10)),
            None
        );

        // Global invalidation entry point advances the shared cache generation.
        let shared_before = UNLOCKED.generation();
        handle_screen_lock_invalidation();
        let shared_after = UNLOCKED.generation();
        assert!(shared_after.wrapping_sub(shared_before) >= 1);
    }
}
