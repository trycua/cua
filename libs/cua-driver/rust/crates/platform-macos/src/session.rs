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
use cua_driver_core::screen_lock::LockState;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, LazyLock, Mutex, Once};
use std::time::{Duration, Instant};

/// Safety TTL for the cached unlocked (`false`) screen-lock flag while
/// distributed and workspace notifications are registered. Scaled per process
/// by [`jittered_observer_ttl`] (`±15%`) so co-located daemon processes do not
/// expire their lock cache in lockstep. Every lock, unlock, screen-saver,
/// session-switch, and display- or system-sleep/wake notification invalidates
/// the cache without synthesizing `true` so the next check confirms
/// `CGSSessionScreenIsLocked` live; locked (`true`) results are never cached.
pub(crate) const SCREEN_LOCK_CACHE_TTL: Duration = Duration::from_secs(300);

/// Bound on background pre-warm / refresh probes of [`UNLOCKED`] and on the
/// fallback [`screen_locked`] probe.
const SCREEN_LOCK_PREWARM_TIMEOUT: Duration = Duration::from_secs(5);

/// Scale an observer-backed safety TTL by a deterministic per-process factor in
/// `[0.85, 1.15]` (`±15%`) so co-located processes do not expire caches in
/// lockstep.
pub(crate) use crate::event_cache::jittered_observer_ttl;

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

/// The two notification pairs are independent. A saver stop cannot clear a
/// screen lock, and an unlock cannot override an active saver.
static LOCK_SIGNALS: AtomicU8 = AtomicU8::new(0);

fn note_signal(signals: &AtomicU8, name: &str) {
    const LOCK: u8 = 1;
    const SAVER: u8 = 2;
    match name {
        "com.apple.screenIsLocked" => signals.fetch_or(LOCK, Ordering::Release),
        "com.apple.screenIsUnlocked" => signals.fetch_and(!LOCK, Ordering::Release),
        "com.apple.screensaver.didstart" => signals.fetch_or(SAVER, Ordering::Release),
        "com.apple.screensaver.didstop" => signals.fetch_and(!SAVER, Ordering::Release),
        _ => return,
    };
}

/// The dictionary update can lag behind its notification, including while
/// a probe is in flight. A negative reading cannot clear an active signal.
fn with_signals(signals: &AtomicU8, probe: impl FnOnce() -> LockState) -> LockState {
    let locked = || LockState::Locked("screen locked or screen saver active".into());
    if signals.load(Ordering::Acquire) != 0 {
        return locked();
    }
    let state = probe();
    if signals.load(Ordering::Acquire) != 0 {
        locked()
    } else {
        state
    }
}

fn handle_screen_lock_invalidation_on(cache: &EventCache<()>) {
    cache.invalidate();
    crate::input::skylight::invalidate_primed_key_windows();
    crate::windows::invalidate_window_description_cache();
    crate::capture::invalidate_visible_frame_cache();
}

/// Invalidate the shared screen-lock cache entry, primed key windows, and the
/// window description cache so the next check confirms
/// `CGSSessionScreenIsLocked` live.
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

        let register_on = |center: &NSNotificationCenter, name: &'static str, handler: fn()| {
            let ns_name = NSString::from_str(name);
            let block = block2::RcBlock::new(move |_note: NonNull<NSNotification>| {
                note_signal(&LOCK_SIGNALS, name);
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
            crate::windows::invalidate_window_description_cache();
        }

        // SAFETY: `+[NSDistributedNotificationCenter defaultCenter]` returns an
        // `NSNotificationCenter` subclass instance valid for the process.
        let distributed: Option<&NSNotificationCenter> =
            unsafe { msg_send![class!(NSDistributedNotificationCenter), defaultCenter] };
        let Some(distributed) = distributed else {
            return;
        };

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

fn session_dict_screen_locked(dict: &core_foundation::dictionary::CFDictionary) -> bool {
    use core_foundation::base::TCFType;
    use core_foundation::boolean::CFBoolean;
    use core_foundation::number::CFNumber;
    use core_foundation::string::CFString;

    let key = CFString::from_static_string("CGSSessionScreenIsLocked");
    let Some(value) = dict.find(key.as_CFTypeRef() as *const _) else {
        return false;
    };
    if (*value).is_null() {
        return false;
    }
    let value = unsafe { core_foundation::base::CFType::wrap_under_get_rule(*value as _) };
    if let Some(flag) = value.downcast::<CFBoolean>() {
        return flag.into();
    }
    value
        .downcast::<CFNumber>()
        .and_then(|number| number.to_i64())
        .is_some_and(|number| number != 0)
}

fn read_screen_locked_live() -> bool {
    use core_foundation::base::TCFType;
    use core_foundation::dictionary::CFDictionary;

    let raw = unsafe { CGSessionCopyCurrentDictionary() };
    if raw.is_null() {
        return false;
    }
    // SAFETY: the "Copy" function returns a +1 reference we now own.
    let dict: CFDictionary = unsafe { CFDictionary::wrap_under_create_rule(raw) };
    session_dict_screen_locked(&dict)
}

/// Whether the login session currently reports its screen as locked
/// (`CGSSessionScreenIsLocked` in `CGSessionCopyCurrentDictionary`).
///
/// Only unlocked (`false`) results are cached (up to the PID-jittered
/// [`SCREEN_LOCK_CACHE_TTL`]).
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
/// [`screen_locked_fresh`] or [`screen_locked_fresh_bounded`]. Returns `false`
/// when the session dictionary is unavailable (no window-server session) or
/// the key is absent, and returns `true` (fail-closed) if a live probe cannot
/// complete within [`SCREEN_LOCK_PREWARM_TIMEOUT`] so callers never block
/// indefinitely. Callers that must distinguish an indeterminate probe from a
/// confirmed lock (such as tool-entry refusal guards) should call
/// [`lock_state`] instead so transient probe failures map to
/// [`LockState::Unknown`] rather than `screen_locked`.
pub fn screen_locked() -> bool {
    !matches!(
        lock_state(),
        LockState::Unlocked | LockState::Unavailable(_)
    )
}

fn lock_state_from_probe(result: Result<bool, ScreenLockProbeError>) -> LockState {
    match result {
        Ok(false) => LockState::Unlocked,
        Ok(true) => LockState::Locked("screen locked".into()),
        Err(err) => LockState::Unknown(err.reason().into()),
    }
}

fn lock_state_with(
    cache: &EventCache<()>,
    ttl: Duration,
    now: impl FnOnce() -> Instant,
    has_graphic: impl FnOnce() -> bool,
    install_observer: impl FnOnce() -> bool,
    probe_fresh: impl FnOnce(Duration) -> Result<bool, ScreenLockProbeError>,
) -> LockState {
    if cache.cached_with(ttl, now).is_some() {
        return LockState::Unlocked;
    }
    if !has_graphic() {
        return LockState::Unlocked;
    }
    let _ = install_observer();
    lock_state_from_probe(probe_fresh(SCREEN_LOCK_PREWARM_TIMEOUT))
}

/// Probe the login session's screen-lock state for admission guards.
///
/// Returns [`LockState::Unlocked`] on a warm cache hit, without graphic
/// access, or when `CGSSessionScreenIsLocked` is false or absent;
/// [`LockState::Locked`] only when `CGSSessionScreenIsLocked` explicitly reads
/// true or a lock or screen saver notification is active. Returns
/// [`LockState::Unknown`] when the bounded probe times out, hits an
/// already-stalled earlier probe, is superseded by a session notification, or
/// cannot run its worker thread.
pub fn lock_state() -> LockState {
    with_signals(&LOCK_SIGNALS, || {
        lock_state_with(
            &UNLOCKED,
            jittered_observer_ttl(SCREEN_LOCK_CACHE_TTL),
            Instant::now,
            has_graphic_access,
            install_screen_lock_observer,
            screen_locked_fresh_result,
        )
    })
}

/// Capture publication and input admission never rely on the unlocked TTL.
pub(crate) fn current_lock_state() -> LockState {
    let _ = install_screen_lock_observer();
    with_signals(&LOCK_SIGNALS, || {
        let timeout = Duration::from_millis(150);
        let probe = screen_locked_fresh_result_with(
            &SCREEN_LOCK_GATE,
            true,
            UNLOCKED.generation(),
            timeout,
            |_| read_screen_locked_live(),
        );
        lock_state_from_probe(probe)
    })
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
/// the PID-jittered [`SCREEN_LOCK_CACHE_TTL`].
///
/// Returns `None` without calling `CGSessionCopyCurrentDictionary` when the
/// observer is not installed or the cache is empty, expired, invalidated, or
/// timestamped ahead of the current clock. Locked (`true`) observations are
/// never stored in [`UNLOCKED`], so recovery probes always confirm live.
pub(crate) fn screen_locked_if_cached() -> Option<bool> {
    screen_locked_if_cached_with(
        &UNLOCKED,
        jittered_observer_ttl(SCREEN_LOCK_CACHE_TTL),
        Instant::now,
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
    UNLOCKED.refresh(read_unlocked).is_none()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ScreenLockProbeError {
    ZeroTimeout,
    Stalled,
    Superseded,
    TimedOut,
    Unavailable,
}

impl ScreenLockProbeError {
    const fn reason(self) -> &'static str {
        match self {
            Self::ZeroTimeout => "screen-lock probe had zero remaining budget",
            Self::Stalled => "an earlier screen-lock probe is still stalled",
            Self::Superseded => {
                "an earlier screen-lock probe was superseded by a session notification"
            }
            Self::TimedOut => "CGSessionCopyCurrentDictionary did not complete in time",
            Self::Unavailable => "screen-lock probe worker could not run",
        }
    }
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
    ) -> Result<Arc<ScreenLockFlight>, ScreenLockProbeError>
    where
        F: FnOnce(Arc<AtomicBool>) -> bool + Send + 'static,
    {
        let mut slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flight) = slot.as_ref() {
            let mut st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
            if st.stalled {
                return Err(ScreenLockProbeError::Stalled);
            }
            if flight.generation != generation {
                return Err(ScreenLockProbeError::Superseded);
            }
            st.waiters = st.waiters.saturating_add(1);
            return Ok(Arc::clone(flight));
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
            .map_err(|_| ScreenLockProbeError::Unavailable)?;
        *slot = Some(Arc::clone(&flight));
        Ok(flight)
    }

    fn is_in_flight(&self) -> bool {
        self.current
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_some()
    }
}

static SCREEN_LOCK_GATE: LazyLock<Arc<ScreenLockGate>> =
    LazyLock::new(|| Arc::new(ScreenLockGate::new()));

fn screen_locked_fresh_result_with<F>(
    gate: &Arc<ScreenLockGate>,
    has_graphic: bool,
    generation: u64,
    timeout: Duration,
    probe: F,
) -> Result<bool, ScreenLockProbeError>
where
    F: FnOnce(Arc<AtomicBool>) -> bool + Send + 'static,
{
    if !has_graphic {
        return Ok(false);
    }
    if timeout.is_zero() {
        return Err(ScreenLockProbeError::ZeroTimeout);
    }
    let flight = gate.join_or_start(generation, probe)?;
    let st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
    let (mut st, _) = flight
        .done
        .wait_timeout_while(st, timeout, |s| s.result.is_none())
        .unwrap_or_else(|e| e.into_inner());
    st.waiters = st.waiters.saturating_sub(1);
    match st.result {
        Some(Some(answer)) => Ok(answer),
        Some(None) => Err(ScreenLockProbeError::Unavailable),
        None => {
            if st.waiters == 0 {
                st.stalled = true;
                flight.expired.store(true, Ordering::Release);
            }
            Err(ScreenLockProbeError::TimedOut)
        }
    }
}

#[cfg(test)]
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
    screen_locked_fresh_result_with(gate, has_graphic, generation, timeout, probe).ok()
}

fn screen_locked_fresh_result(timeout: Duration) -> Result<bool, ScreenLockProbeError> {
    if !has_graphic_access() {
        return Ok(false);
    }
    let generation = UNLOCKED.generation();
    screen_locked_fresh_result_with(&SCREEN_LOCK_GATE, true, generation, timeout, |expired| {
        let in_time = || !expired.load(Ordering::Acquire);
        UNLOCKED.refresh_if(in_time, read_unlocked).is_none()
    })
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
    screen_locked_fresh_result(timeout).ok()
}

fn prewarm_screen_lock_cache_with(
    has_graphic: bool,
    install_observer: impl FnOnce() -> bool,
    spawn: impl FnOnce(Duration),
) -> bool {
    if !has_graphic || !install_observer() {
        return false;
    }
    spawn(SCREEN_LOCK_PREWARM_TIMEOUT);
    true
}

/// Spawn one non-blocking bounded probe after [`install_screen_lock_observer`]
/// succeeds so [`UNLOCKED`] is populated before the first interactive action
/// instead of hitting a cold `CGSessionCopyCurrentDictionary` burst under load.
/// No-op without graphic access, and concurrent callers coalesce onto the same
/// in-flight probe via [`screen_locked_fresh_bounded`].
pub(crate) fn prewarm_screen_lock_cache() {
    static STARTED: Once = Once::new();
    if STARTED.is_completed() {
        return;
    }
    prewarm_screen_lock_cache_with(
        has_graphic_access(),
        install_screen_lock_observer,
        |timeout| {
            STARTED.call_once(|| {
                let _ = std::thread::Builder::new()
                    .name("cua-lock-prewarm".into())
                    .spawn(move || {
                        let _ = screen_locked_fresh_bounded(timeout);
                    });
            });
        },
    );
}

fn screen_locked_cached_bounded_with<N, I, F>(
    cache: &EventCache<()>,
    ttl: Duration,
    timeout: Duration,
    now: N,
    install_observer: I,
    probe_fresh: F,
) -> Option<bool>
where
    N: FnOnce() -> Instant,
    I: FnOnce() -> bool,
    F: FnOnce(Duration) -> Option<bool>,
{
    if cache.cached_with(ttl, now).is_some() {
        return Some(false);
    }
    if timeout.is_zero() {
        return None;
    }
    let _ = install_observer();
    probe_fresh(timeout)
}

/// Deadline-bounded cached check of `CGSSessionScreenIsLocked`.
///
/// Fast path: when distributed and workspace invalidation observers are
/// installed and an unlocked (`false`) observation is still within the
/// PID-jittered [`SCREEN_LOCK_CACHE_TTL`], returns `Some(false)` immediately
/// with zero IPCs (no `SessionGetInfo` or `CGSessionCopyCurrentDictionary`),
/// even when `timeout` is zero.
///
/// Slow path (miss, expiry, or observers not yet installed): returns `None`
/// immediately when `timeout` is zero; otherwise ensures the invalidation
/// observers are installed via [`install_screen_lock_observer`] and delegates
/// to [`screen_locked_fresh_bounded`] (`SCREEN_LOCK_GATE`), which coalesces
/// concurrent callers, bounds waiting to `timeout`, never caches `true`, and
/// preserves the generation fence against stale `false` writeback.
pub(crate) fn screen_locked_cached_bounded(timeout: Duration) -> Option<bool> {
    screen_locked_cached_bounded_with(
        &UNLOCKED,
        jittered_observer_ttl(SCREEN_LOCK_CACHE_TTL),
        timeout,
        Instant::now,
        install_screen_lock_observer,
        screen_locked_fresh_bounded,
    )
}

#[allow(clippy::too_many_arguments)]
fn refresh_screen_lock_cache_if_expired_with<N, G, I, S>(
    cache: &EventCache<()>,
    ttl: Duration,
    now: N,
    gate_in_flight: bool,
    refresh_flag: &AtomicBool,
    has_graphic: G,
    install_observer: I,
    spawn: S,
) -> bool
where
    N: FnOnce() -> Instant,
    G: FnOnce() -> bool,
    I: FnOnce() -> bool,
    S: FnOnce(Duration) -> bool,
{
    if cache.cached_with(ttl, now).is_some() || gate_in_flight {
        return false;
    }
    if !has_graphic() || !install_observer() {
        return false;
    }
    if refresh_flag
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return false;
    }
    if !spawn(SCREEN_LOCK_PREWARM_TIMEOUT) {
        refresh_flag.store(false, Ordering::Release);
        return false;
    }
    true
}

struct ResetRefreshFlag(&'static AtomicBool);

impl Drop for ResetRefreshFlag {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

/// Trigger at most one non-blocking bounded refresh of [`UNLOCKED`] when the
/// cached entry is missing or past the PID-jittered [`SCREEN_LOCK_CACHE_TTL`].
///
/// Called when `get_window_state` enters so a long-lived daemon whose startup
/// pre-warm expired refreshes `UNLOCKED` off the interactive critical path.
/// Zero IPCs when the cache is still fresh; coalesces with concurrent callers
/// on `SCREEN_LOCK_GATE`, skips spawning while any probe is already running or
/// stalled, never caches `true`, and remains generation-fenced against lock
/// notifications arriving mid-flight.
pub(crate) fn refresh_screen_lock_cache_if_expired() {
    static REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    let _ = refresh_screen_lock_cache_if_expired_with(
        &UNLOCKED,
        jittered_observer_ttl(SCREEN_LOCK_CACHE_TTL),
        Instant::now,
        SCREEN_LOCK_GATE.is_in_flight(),
        &REFRESH_IN_FLIGHT,
        has_graphic_access,
        install_screen_lock_observer,
        |timeout| {
            std::thread::Builder::new()
                .name("cua-lock-refresh".into())
                .spawn(move || {
                    let _reset = ResetRefreshFlag(&REFRESH_IN_FLIGHT);
                    let _ = screen_locked_fresh_bounded(timeout);
                })
                .is_ok()
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Resolves the CoreGraphics symbol and reads the session dictionary
    /// without crashing, with or without a window-server session.
    #[test]
    fn screen_lock_probe_does_not_abort() {
        let _ = lock_state();
        let _ = screen_locked();
        let _ = screen_locked_fresh();
        let _ = screen_locked_cached_bounded(Duration::from_millis(50));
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
    fn prewarm_screen_lock_cache_requires_graphic_access_and_observer() {
        assert!(!prewarm_screen_lock_cache_with(
            false,
            || panic!("headless must not install observer"),
            |_| panic!("headless must not spawn probe"),
        ));
        assert!(!prewarm_screen_lock_cache_with(
            true,
            || false,
            |_| panic!("failed observer install must not spawn probe"),
        ));
        let order = std::cell::RefCell::new(Vec::new());
        let mut seen_timeout = None;
        assert!(prewarm_screen_lock_cache_with(
            true,
            || {
                order.borrow_mut().push("observer");
                true
            },
            |timeout| {
                order.borrow_mut().push("spawn");
                seen_timeout = Some(timeout);
            },
        ));
        assert_eq!(order.into_inner(), vec!["observer", "spawn"]);
        assert_eq!(seen_timeout, Some(SCREEN_LOCK_PREWARM_TIMEOUT));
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

    fn run_cached_bounded_probe<N, I, F>(
        cache: &Arc<EventCache<()>>,
        gate: &Arc<ScreenLockGate>,
        ttl: Duration,
        timeout: Duration,
        now: N,
        install_observer: I,
        probe: F,
    ) -> Option<bool>
    where
        N: Fn() -> Instant + Send + Sync + Clone + 'static,
        I: FnOnce() -> bool,
        F: FnOnce() -> bool + Send + 'static,
    {
        let now_fast = now.clone();
        screen_locked_cached_bounded_with(
            cache,
            ttl,
            timeout,
            now_fast,
            install_observer,
            move |budget| {
                let generation = cache.generation();
                let worker_cache = Arc::clone(cache);
                screen_locked_fresh_bounded_with(gate, true, generation, budget, move |expired| {
                    let in_time = || !expired.load(Ordering::Acquire);
                    worker_cache
                        .refresh_if_with(now, in_time, move || (!probe()).then_some(()))
                        .is_none()
                })
            },
        )
    }

    #[test]
    fn screen_locked_cached_bounded_hits_invalidates_never_caches_true_and_blocks_stale_writeback()
    {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        let global_gen_before = UNLOCKED.generation();
        handle_screen_lock_invalidation();
        let global_gen_after = UNLOCKED.generation();
        assert!(
            global_gen_after.wrapping_sub(global_gen_before) >= 1,
            "handle_screen_lock_invalidation must bump generation"
        );

        let cache = Arc::new(EventCache::new());
        let gate = Arc::new(ScreenLockGate::new());
        let t0 = Instant::now();
        let clock = Arc::new(Mutex::new(t0));
        let now = {
            let clock = Arc::clone(&clock);
            move || *clock.lock().unwrap()
        };
        let ttl = Duration::from_secs(300);
        let probes = Arc::new(AtomicUsize::new(0));
        let installs = Arc::new(AtomicUsize::new(0));

        // Zero timeout on a cold cache fails closed without installing or probing.
        assert_eq!(
            run_cached_bounded_probe(
                &cache,
                &gate,
                ttl,
                Duration::ZERO,
                now.clone(),
                || panic!("zero-timeout miss must not install observer"),
                || panic!("zero-timeout miss must not invoke probe"),
            ),
            None
        );

        // While observer is not installed, unlocked reads do not populate cache.
        for _ in 0..2 {
            let probes_w = Arc::clone(&probes);
            let installs_c = Arc::clone(&installs);
            assert_eq!(
                run_cached_bounded_probe(
                    &cache,
                    &gate,
                    ttl,
                    Duration::from_secs(2),
                    now.clone(),
                    move || {
                        installs_c.fetch_add(1, Ordering::SeqCst);
                        false
                    },
                    move || {
                        probes_w.fetch_add(1, Ordering::SeqCst);
                        false
                    },
                ),
                Some(false)
            );
        }
        assert_eq!(probes.load(Ordering::SeqCst), 2);
        assert_eq!(installs.load(Ordering::SeqCst), 2);
        assert!(cache.kept().is_none());

        // Once observer is installed, first unlocked miss populates the cache.
        cache.observe();
        {
            let probes_w = Arc::clone(&probes);
            let installs_c = Arc::clone(&installs);
            assert_eq!(
                run_cached_bounded_probe(
                    &cache,
                    &gate,
                    ttl,
                    Duration::from_secs(2),
                    now.clone(),
                    move || {
                        installs_c.fetch_add(1, Ordering::SeqCst);
                        true
                    },
                    move || {
                        probes_w.fetch_add(1, Ordering::SeqCst);
                        false
                    },
                ),
                Some(false)
            );
        }
        assert_eq!(probes.load(Ordering::SeqCst), 3);
        assert_eq!(cache.kept(), Some(((), t0)));

        // Warm hit within TTL returns Some(false) with zero observer/probe calls,
        // even when the caller has zero remaining budget.
        *clock.lock().unwrap() = t0 + ttl - Duration::from_secs(1);
        assert_eq!(
            run_cached_bounded_probe(
                &cache,
                &gate,
                ttl,
                Duration::ZERO,
                now.clone(),
                || panic!("warm hit must not call install_observer"),
                || panic!("warm hit must not invoke probe"),
            ),
            Some(false)
        );
        assert_eq!(probes.load(Ordering::SeqCst), 3);

        // Lock notification invalidation clears the cached entry, bumps generation,
        // and clears primed key windows.
        let primed_before = crate::input::skylight::thread_primed_invalidations_for_test();
        let gen_before = cache.generation();
        handle_screen_lock_invalidation_on(&cache);
        assert!(cache.kept().is_none());
        assert_eq!(cache.generation(), gen_before.wrapping_add(1));
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            primed_before + 1
        );

        {
            let probes_w = Arc::clone(&probes);
            assert_eq!(
                run_cached_bounded_probe(
                    &cache,
                    &gate,
                    ttl,
                    Duration::from_secs(2),
                    now.clone(),
                    || true,
                    move || {
                        probes_w.fetch_add(1, Ordering::SeqCst);
                        false
                    },
                ),
                Some(false)
            );
        }
        assert_eq!(probes.load(Ordering::SeqCst), 4);

        // TTL expiry triggers a fresh bounded probe; `Some(true)` is never cached.
        let after_inval = *clock.lock().unwrap();
        *clock.lock().unwrap() = after_inval + ttl;
        {
            let probes_w = Arc::clone(&probes);
            assert_eq!(
                run_cached_bounded_probe(
                    &cache,
                    &gate,
                    ttl,
                    Duration::from_secs(2),
                    now.clone(),
                    || true,
                    move || {
                        probes_w.fetch_add(1, Ordering::SeqCst);
                        true
                    },
                ),
                Some(true)
            );
        }
        assert_eq!(probes.load(Ordering::SeqCst), 5);
        assert!(cache.kept().is_none());

        // Generation bump mid-flight blocks stale `false` writeback.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let cache_bg = Arc::clone(&cache);
        let gate_bg = Arc::clone(&gate);
        let now_bg = now.clone();
        let probes_w = Arc::clone(&probes);
        let handle = std::thread::spawn(move || {
            run_cached_bounded_probe(
                &cache_bg,
                &gate_bg,
                ttl,
                Duration::from_secs(2),
                now_bg,
                || true,
                move || {
                    probes_w.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    false
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        cache.invalidate();
        let _ = release_tx.send(());
        assert_eq!(handle.join().unwrap(), Some(false));
        assert_eq!(probes.load(Ordering::SeqCst), 6);
        assert!(
            cache.kept().is_none(),
            "stale false probe after generation bump must not populate cache"
        );
    }

    #[test]
    fn screen_locked_cached_bounded_times_out_and_coalesces_concurrent_misses() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::mpsc;

        let cache = Arc::new(EventCache::new());
        cache.observe();
        let gate = Arc::new(ScreenLockGate::new());
        let t0 = Instant::now();
        let now = move || t0;
        let ttl = Duration::from_secs(300);
        let spawns = Arc::new(AtomicUsize::new(0));

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let cache_a = Arc::clone(&cache);
        let gate_a = Arc::clone(&gate);
        let spawns_a = Arc::clone(&spawns);
        let leader = std::thread::spawn(move || {
            run_cached_bounded_probe(
                &cache_a,
                &gate_a,
                ttl,
                Duration::from_secs(2),
                now,
                || true,
                move || {
                    spawns_a.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    false
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let cache_b = Arc::clone(&cache);
        let gate_b = Arc::clone(&gate);
        let joiner = std::thread::spawn(move || {
            run_cached_bounded_probe(
                &cache_b,
                &gate_b,
                ttl,
                Duration::from_secs(2),
                now,
                || true,
                || panic!("coalesced concurrent miss must not spawn a second probe"),
            )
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

        // Cold miss blocking past timeout returns None, fails fast while stalled,
        // and does not write back stale `false`.
        cache.invalidate();
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let cache_bg = Arc::clone(&cache);
        let gate_bg = Arc::clone(&gate);
        let spawns_bg = Arc::clone(&spawns);
        let caller = std::thread::spawn(move || {
            run_cached_bounded_probe(
                &cache_bg,
                &gate_bg,
                ttl,
                Duration::from_millis(15),
                now,
                || true,
                move || {
                    spawns_bg.fetch_add(1, Ordering::SeqCst);
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    let _ = done_tx.send(());
                    false
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(caller.join().unwrap(), None);
        assert_eq!(spawns.load(Ordering::SeqCst), 2);
        assert_eq!(
            run_cached_bounded_probe(
                &cache,
                &gate,
                ttl,
                Duration::from_secs(2),
                now,
                || true,
                || panic!("stalled gate must fail fast without spawning a probe"),
            ),
            None
        );
        let _ = release_tx.send(());
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while gate.is_in_flight() {
            assert!(Instant::now() < deadline, "gate did not reopen");
            std::thread::yield_now();
        }
        assert!(cache.kept().is_none());
    }

    #[test]
    fn screen_lock_and_saver_signals_are_independent_and_fence_in_flight_probes() {
        for (stop, remaining) in [
            (
                "com.apple.screensaver.didstop",
                "com.apple.screenIsUnlocked",
            ),
            (
                "com.apple.screenIsUnlocked",
                "com.apple.screensaver.didstop",
            ),
        ] {
            let signals = AtomicU8::new(0);
            let state = with_signals(&signals, || {
                note_signal(&signals, "com.apple.screenIsLocked");
                LockState::Unlocked
            });
            assert!(matches!(state, LockState::Locked(_)));
            note_signal(&signals, "com.apple.screensaver.didstart");
            note_signal(&signals, stop);
            note_signal(&signals, "NSWorkspaceScreensDidWakeNotification");
            let state = with_signals(&signals, || panic!("an active signal must win"));
            assert!(matches!(state, LockState::Locked(_)));
            note_signal(&signals, remaining);
            assert!(matches!(
                with_signals(&signals, || LockState::Unlocked),
                LockState::Unlocked
            ));
        }
    }

    #[test]
    fn screen_locked_if_cached_and_sleep_wake_notifications() {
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
        assert_eq!(screen_locked_if_cached_with(&cache, ttl, || t0), None);
        cache.seed_for_test(false, Some(((), t0)));
        assert_eq!(
            screen_locked_if_cached_with(&cache, ttl, || t0 + Duration::from_secs(10)),
            None
        );
        cache.seed_for_test(true, Some(((), t0)));
        assert_eq!(
            screen_locked_if_cached_with(&cache, ttl, || t0 + Duration::from_secs(299)),
            Some(false)
        );
        assert_eq!(screen_locked_if_cached_with(&cache, ttl, || t0 + ttl), None);
        cache.seed_for_test(true, Some(((), t0 + Duration::from_secs(1))));
        assert_eq!(screen_locked_if_cached_with(&cache, ttl, || t0), None);
    }

    #[test]
    fn refresh_screen_lock_cache_if_expired_is_non_blocking_and_single_flight() {
        let cache = EventCache::new();
        let flag = AtomicBool::new(false);
        let t0 = Instant::now();
        let ttl = Duration::from_secs(300);

        // Fresh entry skips all checks and never spawns.
        cache.seed_for_test(true, Some(((), t0)));
        assert!(!refresh_screen_lock_cache_if_expired_with(
            &cache,
            ttl,
            || t0 + Duration::from_secs(299),
            false,
            &flag,
            || panic!("fresh cache must not query graphic access"),
            || panic!("fresh cache must not install observer"),
            |_| panic!("fresh cache must not spawn refresh"),
        ));

        // Expired entry while gate is already in flight does not spawn.
        assert!(!refresh_screen_lock_cache_if_expired_with(
            &cache,
            ttl,
            || t0 + ttl,
            true,
            &flag,
            || panic!("in-flight gate must not query graphic access"),
            || panic!("in-flight gate must not install observer"),
            |_| panic!("in-flight gate must not spawn refresh"),
        ));

        // Headless and failed observer install do not spawn.
        assert!(!refresh_screen_lock_cache_if_expired_with(
            &cache,
            ttl,
            || t0 + ttl,
            false,
            &flag,
            || false,
            || panic!("headless must not install observer"),
            |_| panic!("headless must not spawn"),
        ));
        assert!(!refresh_screen_lock_cache_if_expired_with(
            &cache,
            ttl,
            || t0 + ttl,
            false,
            &flag,
            || true,
            || false,
            |_| panic!("failed observer install must not spawn"),
        ));

        // Spawn failure clears the in-flight flag so a later refresh can retry.
        assert!(!refresh_screen_lock_cache_if_expired_with(
            &cache,
            ttl,
            || t0 + ttl,
            false,
            &flag,
            || true,
            || true,
            |_| false,
        ));
        assert!(!flag.load(Ordering::Acquire));

        // Successful trigger spawns once with `SCREEN_LOCK_PREWARM_TIMEOUT` and
        // deduplicates while `flag` stays set.
        let mut seen_timeout = None;
        assert!(refresh_screen_lock_cache_if_expired_with(
            &cache,
            ttl,
            || t0 + ttl,
            false,
            &flag,
            || true,
            || true,
            |timeout| {
                seen_timeout = Some(timeout);
                true
            },
        ));
        assert_eq!(seen_timeout, Some(SCREEN_LOCK_PREWARM_TIMEOUT));
        assert!(flag.load(Ordering::Acquire));
        assert!(!refresh_screen_lock_cache_if_expired_with(
            &cache,
            ttl,
            || t0 + ttl,
            false,
            &flag,
            || true,
            || true,
            |_| panic!("duplicate refresh while flag is set must not spawn"),
        ));
    }

    #[test]
    fn jittered_observer_ttl_bounds_and_spread() {
        use crate::event_cache::jittered_observer_ttl_for_pid;
        use std::collections::HashSet;

        assert_eq!(SCREEN_LOCK_CACHE_TTL, Duration::from_secs(300));
        let base = SCREEN_LOCK_CACHE_TTL;
        let lo = Duration::from_secs(255);
        let hi = Duration::from_secs(345);
        let mut distinct = HashSet::new();
        for pid in 1..=256 {
            let ttl = jittered_observer_ttl_for_pid(base, pid);
            assert!(
                (lo..=hi).contains(&ttl),
                "pid {pid} out of [85%, 115%] range: {ttl:?}"
            );
            assert_eq!(ttl, jittered_observer_ttl_for_pid(base, pid));
            distinct.insert(ttl);
        }
        assert!(
            distinct.len() >= 15,
            "expected distinct jittered TTLs across consecutive PIDs, got {}",
            distinct.len()
        );
        assert_eq!(
            jittered_observer_ttl(base),
            jittered_observer_ttl_for_pid(base, std::process::id())
        );
        assert_eq!(
            jittered_observer_ttl_for_pid(Duration::ZERO, 42),
            Duration::ZERO
        );
        assert_eq!(
            jittered_observer_ttl_for_pid(Duration::MAX, 42),
            Duration::MAX
        );
    }

    #[test]
    fn session_dict_screen_locked_parses_only_true_boolean_or_nonzero_number() {
        use core_foundation::base::{kCFAllocatorDefault, CFType, TCFType};
        use core_foundation::boolean::CFBoolean;
        use core_foundation::dictionary::{
            kCFTypeDictionaryKeyCallBacks, CFDictionary, CFDictionaryCreate,
        };
        use core_foundation::number::CFNumber;
        use core_foundation::string::CFString;
        use std::ffi::c_void;
        use std::ptr;

        let empty = CFDictionary::<CFString, CFType>::from_CFType_pairs(&[]).into_untyped();
        assert!(!session_dict_screen_locked(&empty));

        let key = CFString::from_static_string("CGSSessionScreenIsLocked");
        let with_val =
            |val: CFType| CFDictionary::from_CFType_pairs(&[(key.clone(), val)]).into_untyped();
        assert!(!session_dict_screen_locked(&with_val(
            CFBoolean::false_value().as_CFType()
        )));
        assert!(session_dict_screen_locked(&with_val(
            CFBoolean::true_value().as_CFType()
        )));
        assert!(!session_dict_screen_locked(&with_val(
            CFNumber::from(0i64).as_CFType()
        )));
        assert!(session_dict_screen_locked(&with_val(
            CFNumber::from(1i64).as_CFType()
        )));
        assert!(session_dict_screen_locked(&with_val(
            CFNumber::from(-1i64).as_CFType()
        )));
        assert!(!session_dict_screen_locked(&with_val(
            CFString::from_static_string("true").as_CFType()
        )));
        assert!(!session_dict_screen_locked(&with_val(
            CFString::from_static_string("1").as_CFType()
        )));

        // Null value pointer stored with raw value callbacks must return false safely.
        let mut keys = [key.as_CFTypeRef()];
        let mut vals = [ptr::null::<c_void>()];
        let raw = unsafe {
            CFDictionaryCreate(
                kCFAllocatorDefault,
                keys.as_mut_ptr(),
                vals.as_mut_ptr(),
                1,
                &kCFTypeDictionaryKeyCallBacks,
                ptr::null(),
            )
        };
        assert!(!raw.is_null());
        let null_dict: CFDictionary = unsafe { CFDictionary::wrap_under_create_rule(raw) };
        assert!(!session_dict_screen_locked(&null_dict));
    }

    #[test]
    fn lock_state_reports_unknown_instead_of_locked_when_probe_is_indeterminate() {
        use std::sync::mpsc;

        let cache = EventCache::new();
        let t0 = Instant::now();
        let ttl = SCREEN_LOCK_CACHE_TTL;

        // Warm unlocked cache returns Unlocked without probing.
        cache.seed_for_test(true, Some(((), t0)));
        assert_eq!(
            lock_state_with(
                &cache,
                ttl,
                || t0 + Duration::from_secs(1),
                || panic!("warm hit must not query graphic access"),
                || panic!("warm hit must not install observer"),
                |_| panic!("warm hit must not probe"),
            ),
            LockState::Unlocked
        );

        // Without graphic access, returns Unlocked without installing or probing.
        cache.invalidate();
        assert_eq!(
            lock_state_with(
                &cache,
                ttl,
                || t0,
                || false,
                || panic!("headless must not install observer"),
                |_| panic!("headless must not probe"),
            ),
            LockState::Unlocked
        );

        // Explicit live results map cleanly to Unlocked and Locked.
        assert_eq!(lock_state_from_probe(Ok(false)), LockState::Unlocked);
        assert!(matches!(
            lock_state_from_probe(Ok(true)),
            LockState::Locked(_)
        ));

        // Indeterminate gate outcomes (timeout, stalled slot from a tight-deadline
        // caller, generation mismatch from an in-flight notification, and worker
        // panic) all map to LockState::Unknown rather than LockState::Locked.
        let gate = Arc::new(ScreenLockGate::new());
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let gate_bg = Arc::clone(&gate);
        let tight_caller = std::thread::spawn(move || {
            screen_locked_fresh_result_with(
                &gate_bg,
                true,
                1,
                Duration::from_millis(5),
                move |_| {
                    let _ = entered_tx.send(());
                    let _ = release_rx.recv();
                    let _ = done_tx.send(());
                    false
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let timed_out = lock_state_from_probe(tight_caller.join().unwrap());
        assert_eq!(
            timed_out,
            LockState::Unknown(ScreenLockProbeError::TimedOut.reason().into())
        );

        // A follow-up entry probe with the full 5 s budget hitting the stalled slot
        // must report Unknown (stalled), not Locked.
        let stalled = lock_state_with(
            &cache,
            ttl,
            || t0,
            || true,
            || true,
            |budget| {
                assert_eq!(budget, SCREEN_LOCK_PREWARM_TIMEOUT);
                screen_locked_fresh_result_with(&gate, true, 1, budget, |_| {
                    panic!("stalled gate must fail fast without spawning");
                })
            },
        );
        assert_eq!(
            stalled,
            LockState::Unknown(ScreenLockProbeError::Stalled.reason().into())
        );
        let _ = release_tx.send(());
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while gate.is_in_flight() {
            assert!(Instant::now() < deadline, "gate did not reopen");
            std::thread::yield_now();
        }

        // A generation bump while a healthy flight is in progress yields Unknown
        // (superseded), not Locked.
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let gate_bg = Arc::clone(&gate);
        let in_flight = std::thread::spawn(move || {
            screen_locked_fresh_result_with(&gate_bg, true, 2, Duration::from_secs(2), move |_| {
                let _ = entered_tx.send(());
                let _ = release_rx.recv();
                false
            })
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let superseded = lock_state_from_probe(screen_locked_fresh_result_with(
            &gate,
            true,
            3,
            Duration::from_secs(2),
            |_| panic!("superseded check must not spawn"),
        ));
        assert_eq!(
            superseded,
            LockState::Unknown(ScreenLockProbeError::Superseded.reason().into())
        );
        let _ = release_tx.send(());
        assert_eq!(in_flight.join().unwrap(), Ok(false));

        // A panicking probe worker yields Unknown (unavailable), not Locked.
        let panicked = lock_state_from_probe(screen_locked_fresh_result_with(
            &gate,
            true,
            4,
            Duration::from_secs(2),
            |_| panic!("simulated probe panic"),
        ));
        assert_eq!(
            panicked,
            LockState::Unknown(ScreenLockProbeError::Unavailable.reason().into())
        );
        assert!(cache.kept().is_none());
    }
}
