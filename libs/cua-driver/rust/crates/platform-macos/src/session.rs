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
/// the cache without synthesizing either an unlocked entry or a cached `true`,
/// so `UNLOCKED` is only populated after a live `CGSessionCopyCurrentDictionary`
/// read confirms `CGSSessionScreenIsLocked` is false.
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
    "NSWorkspaceSessionDidBecomeActiveNotification",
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

const LOCK_SIGNAL: u8 = 1;
const SAVER_SIGNAL: u8 = 2;

/// Update the independent lock and screen-saver signal bits using `SeqCst`
/// atomic RMWs paired with `SeqCst` loads in [`with_signals`],
/// [`with_signals_opt`], and cache-writeback guards so ARM64 cannot reorder a
/// signal store past a concurrent cache load (StoreLoad).
fn note_signal(signals: &AtomicU8, name: &str) {
    match name {
        "com.apple.screenIsLocked" => signals.fetch_or(LOCK_SIGNAL, Ordering::SeqCst),
        "com.apple.screenIsUnlocked" => signals.fetch_and(!LOCK_SIGNAL, Ordering::SeqCst),
        "com.apple.screensaver.didstart" => signals.fetch_or(SAVER_SIGNAL, Ordering::SeqCst),
        "com.apple.screensaver.didstop" => signals.fetch_and(!SAVER_SIGNAL, Ordering::SeqCst),
        _ => return,
    };
}

/// The dictionary update can lag behind its notification, including while
/// a probe is in flight. A negative reading cannot clear an active signal.
fn with_signals(signals: &AtomicU8, probe: impl FnOnce() -> LockState) -> LockState {
    let locked = || LockState::Locked("screen locked or screen saver active".into());
    if signals.load(Ordering::SeqCst) != 0 {
        return locked();
    }
    let state = probe();
    if signals.load(Ordering::SeqCst) != 0 {
        locked()
    } else {
        state
    }
}

/// Signal-fenced wrapper matching [`with_signals`] for `Option<bool>` cached
/// lock checks (`Some(true)` = locked, `Some(false)` = unlocked, `None` =
/// cache miss or indeterminate). Pre- and post-checks `signals` with `SeqCst`
/// so callers such as `ax::exact_target` never observe `Some(false)` while a
/// lock or screen-saver signal is active.
fn with_signals_opt(signals: &AtomicU8, probe: impl FnOnce() -> Option<bool>) -> Option<bool> {
    if signals.load(Ordering::SeqCst) != 0 {
        return Some(true);
    }
    let result = probe();
    if signals.load(Ordering::SeqCst) != 0 {
        Some(true)
    } else {
        result
    }
}

/// Invalidate all downstream session-scoped caches (`space_cache`,
/// `primed_key_windows`, `window_description_cache`, `window_parent_cache`,
/// and `visible_frame_cache`). `invalidate_space_cache` clears all five in a
/// single pass without double-counting primed key-window invalidations.
fn invalidate_downstream_session_caches() {
    crate::input::skylight::invalidate_space_cache();
}

#[cfg(test)]
fn handle_screen_lock_invalidation_on(cache: &EventCache<()>) {
    cache.invalidate();
    invalidate_downstream_session_caches();
}

/// Invalidate the shared screen-lock cache entry and all downstream
/// session-scoped caches (`space_cache`, `primed_key_windows`,
/// `window_description_cache`, `window_parent_cache`, and
/// `visible_frame_cache`) so the next check confirms
/// `CGSSessionScreenIsLocked` live.
#[cfg(test)]
pub(crate) fn handle_screen_lock_invalidation() {
    handle_screen_lock_invalidation_on(&UNLOCKED);
}

/// Handle one distributed or workspace session notification on the serial
/// observer queue with strict fail-closed ordering:
///
/// - Lock and screen-saver-start notifications raise their bit in `signals`
///   *before* invalidating `cache` and downstream caches so concurrent readers
///   immediately fail closed.
/// - Unlock and screen-saver-stop notifications invalidate `cache` and all
///   downstream session-scoped caches *before* clearing their bit in `signals`
///   so no reader can observe a cleared signal alongside stale session caches
///   or a stale unlocked entry.
/// - No notification ever synthesizes an unlocked entry into `cache` without a
///   live `CGSessionCopyCurrentDictionary` read from `WindowServer`. Both
///   `NSWorkspaceSessionDidBecomeActiveNotification` and unauthenticated
///   `com.apple.screenIsUnlocked` broadcasts are strictly invalidation-only;
///   for `com.apple.screenIsUnlocked`, `prewarm` runs only when `signals` is
///   `0` after clearing `LOCK`, scheduling at most one non-blocking background
///   live probe to warm `cache` once `WindowServer` confirms unlocked.
fn handle_session_notification_on(
    name: &str,
    signals: &AtomicU8,
    cache: &EventCache<()>,
    invalidate_downstream: impl FnOnce(),
    notify_displays: impl FnOnce(),
    prewarm: impl FnOnce(),
) {
    let sets_signal = matches!(
        name,
        "com.apple.screenIsLocked" | "com.apple.screensaver.didstart"
    );
    let clears_signal = matches!(
        name,
        "com.apple.screenIsUnlocked" | "com.apple.screensaver.didstop"
    );
    if sets_signal {
        note_signal(signals, name);
    }
    cache.invalidate();
    invalidate_downstream();
    if clears_signal {
        note_signal(signals, name);
    }
    notify_displays();
    if name == "com.apple.screenIsUnlocked" && signals.load(Ordering::SeqCst) == 0 {
        prewarm();
    }
}

fn handle_session_notification(name: &str) {
    handle_session_notification_on(
        name,
        &LOCK_SIGNALS,
        &UNLOCKED,
        invalidate_downstream_session_caches,
        crate::events::note_displays,
        refresh_screen_lock_cache_if_expired,
    );
}

/// Subscribe once to lock, unlock, screen-saver, session-switch, and display-
/// and system-sleep/wake notifications on a private serial `NSOperationQueue`
/// so [`screen_locked`] and [`current_lock_state`] avoid issuing
/// `CGSessionCopyCurrentDictionary` on every unlocked action.
///
/// Every notification invalidates [`UNLOCKED`] and downstream session-scoped
/// caches without synthesizing an unlocked entry; `com.apple.screenIsUnlocked`
/// additionally clears only the lock bit (after invalidation) and schedules at
/// most one non-blocking background live refresh when no signal remains active.
/// Safe to call from any thread; no-op without graphic access.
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

        let register_on = |center: &NSNotificationCenter, name: &'static str| {
            let ns_name = NSString::from_str(name);
            let block = block2::RcBlock::new(move |_note: NonNull<NSNotification>| {
                handle_session_notification(name);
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

        // SAFETY: `+[NSDistributedNotificationCenter defaultCenter]` returns an
        // `NSNotificationCenter` subclass instance valid for the process.
        let distributed: Option<&NSNotificationCenter> =
            unsafe { msg_send![class!(NSDistributedNotificationCenter), defaultCenter] };
        let Some(distributed) = distributed else {
            return;
        };

        for &name in DISTRIBUTED_INVALIDATION_NOTIFICATIONS {
            register_on(distributed, name);
        }

        let workspace_center = unsafe { NSWorkspace::sharedWorkspace().notificationCenter() };
        for &name in WORKSPACE_INVALIDATION_NOTIFICATIONS {
            register_on(&workspace_center, name);
        }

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
/// Collapse a [`LockState`] into a fail-closed boolean: only confirmed
/// [`LockState::Unlocked`] and [`LockState::Unavailable`] (no lock source)
/// return `false`; [`LockState::Locked`] and indeterminate
/// [`LockState::Unknown`] both return `true`.
pub(crate) fn screen_locked_from_state(state: &LockState) -> bool {
    !matches!(state, LockState::Unlocked | LockState::Unavailable(_))
}

pub fn screen_locked() -> bool {
    screen_locked_from_state(&lock_state())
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
    probe_timeout: Duration,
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
    lock_state_from_probe(probe_fresh(probe_timeout))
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
            SCREEN_LOCK_PREWARM_TIMEOUT,
            Instant::now,
            has_graphic_access,
            install_screen_lock_observer,
            screen_locked_fresh_result,
        )
    })
}

/// Budget for the fallback live `CGSessionCopyCurrentDictionary` probe when
/// [`current_lock_state`] cannot answer from the observer-backed [`UNLOCKED`]
/// cache.
///
/// Because [`current_lock_state`] is cache-first, this budget is only spent on
/// a cold miss: startup before pre-warm finishes, after TTL expiry, or after a
/// session/lock notification invalidates [`UNLOCKED`] (including while a
/// non-blocking background refresh triggered by `screenIsUnlocked` is still
/// waiting on `WindowServer`). Using 2 s instead of a tight per-action timeout
/// lets a single cold seed succeed when `WindowServer` is temporarily busy for
/// hundreds of milliseconds, while still failing closed
/// ([`LockState::Unknown`]) if `WindowServer` is genuinely wedged past 2 s.
const CURRENT_LOCK_STATE_PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Admission guard for `key`, `click`, `scroll`, `type_text`, capture
/// publication, and `Native::screen_locked` during partial accessibility walks.
///
/// Cache-first by design, so under high-concurrency GUI load one stalled
/// `CGSessionCopyCurrentDictionary` IPC never cascades into
/// `foreground_unavailable` refusals across every subsequent input on the
/// same process. The resolution order is:
///
/// 1. [`LOCK_SIGNALS`]: any outstanding `screenIsLocked` or
///    `screensaver.didstart` returns [`LockState::Locked`] immediately with
///    zero IPCs (and overrides any result via the [`with_signals`] post-check
///    if raised mid-call).
/// 2. [`UNLOCKED`]: when the observer is installed and holds an unlocked
///    entry younger than the PID-jittered [`SCREEN_LOCK_CACHE_TTL`],
///    returns [`LockState::Unlocked`] with zero IPCs. Session and unlock
///    notifications strictly invalidate this cache rather than synthesizing an
///    unlocked entry; `com.apple.screenIsUnlocked` only triggers a
///    non-blocking background live probe when [`LOCK_SIGNALS`] is `0`, so
///    [`UNLOCKED`] is populated only after `WindowServer` confirms
///    `CGSSessionScreenIsLocked == false`.
/// 3. Fallback: issue one bounded live probe through the single-flight
///    [`SCREEN_LOCK_GATE`] with [`CURRENT_LOCK_STATE_PROBE_TIMEOUT`] passed
///    explicitly as `probe_timeout`. On `Ok(false)` (with no concurrent
///    invalidation or active signal) the probe repopulates [`UNLOCKED`] so
///    subsequent calls hit the warm path. On timeout, stall, generation bump,
///    or worker panic the probe returns [`LockState::Unknown`], which the
///    admission guard refuses fail-closed (`foreground_unavailable`).
///
/// Never silently assumes unlocked: a stalled background probe during a
/// cache-warm window is bypassed entirely by the cache fast path, while a
/// stalled probe during a cold window maps to [`LockState::Unknown`] so
/// admission still fails closed.
pub(crate) fn current_lock_state() -> LockState {
    with_signals(&LOCK_SIGNALS, || {
        lock_state_with(
            &UNLOCKED,
            jittered_observer_ttl(SCREEN_LOCK_CACHE_TTL),
            CURRENT_LOCK_STATE_PROBE_TIMEOUT,
            Instant::now,
            has_graphic_access,
            install_screen_lock_observer,
            screen_locked_fresh_result,
        )
    })
}

pub(crate) fn screen_locked_if_cached_with(
    cache: &EventCache<()>,
    ttl: Duration,
    now: impl FnOnce() -> Instant,
) -> Option<bool> {
    cache.cached_with(ttl, now).map(|()| false)
}

/// Returns `Some(true)` whenever [`LOCK_SIGNALS`] indicates an active screen
/// lock or screen saver (checked before and after reading [`UNLOCKED`] via
/// [`with_signals_opt`]), even if [`UNLOCKED`] still holds an older entry.
///
/// Otherwise returns `Some(false)` when the session lock-state notification
/// observer is installed and the cache holds an uninvalidated unlocked entry
/// younger than the PID-jittered [`SCREEN_LOCK_CACHE_TTL`].
///
/// Returns `None` without calling `CGSessionCopyCurrentDictionary` when no
/// signal is active and the observer is not installed or the cache is empty,
/// expired, invalidated, or timestamped ahead of the current clock. Locked
/// (`true`) observations are never stored in [`UNLOCKED`], so recovery probes
/// always confirm live.
pub(crate) fn screen_locked_if_cached() -> Option<bool> {
    with_signals_opt(&LOCK_SIGNALS, || {
        screen_locked_if_cached_with(
            &UNLOCKED,
            jittered_observer_ttl(SCREEN_LOCK_CACHE_TTL),
            Instant::now,
        )
    })
}

/// Uncached read of `CGSSessionScreenIsLocked` via
/// `CGSessionCopyCurrentDictionary`. Caches the result only when unlocked
/// (`false`), no invalidation occurred while the read was in flight, and no
/// lock or screen-saver signal is active in [`LOCK_SIGNALS`]; a locked (`true`)
/// result invalidates and clears the cache instead of being cached.
pub fn screen_locked_fresh() -> bool {
    if !has_graphic_access() {
        return false;
    }
    let keep = || LOCK_SIGNALS.load(Ordering::SeqCst) == 0;
    UNLOCKED.refresh_if(keep, read_unlocked).is_none()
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

/// How long a single-flight screen-lock probe may run after earlier waiters
/// time out before subsequent same-generation cold callers fail fast with
/// [`ScreenLockProbeError::Stalled`] instead of coalescing onto it.
///
/// Matches [`SCREEN_LOCK_PREWARM_TIMEOUT`] so one tight-deadline caller timing
/// out cannot poison the gate for follow-up cold callers while `WindowServer`
/// is merely slow, while a genuinely wedged probe still fails fast past 5 s
/// without spawning extra worker threads.
const SCREEN_LOCK_STALL_PATIENCE: Duration = SCREEN_LOCK_PREWARM_TIMEOUT;

struct ScreenLockFlight {
    generation: u64,
    started_at: Instant,
    state: Mutex<ScreenLockFlightState>,
    done: Condvar,
    expired: Arc<AtomicBool>,
}

/// Single-slot, generation-fenced gate for bounded screen-lock probes.
///
/// Concurrent callers observing the same cache generation join an in-flight
/// probe (waiting up to their own `timeout`) instead of spawning a second
/// thread. Once every waiter times out, `stalled` and `expired` are recorded;
/// a subsequent same-generation caller arriving while the flight is still
/// younger than `stall_patience` re-joins it (capped to the remaining patience)
/// instead of failing fast with `Stalled`. Once `stall_patience` has elapsed
/// with no active waiters, later callers fail fast with
/// [`ScreenLockProbeError::Stalled`] until the worker exits. A completed
/// unlocked probe still populates [`UNLOCKED`] when the generation fence and
/// [`LOCK_SIGNALS`] remain clear (see [`refresh_unlocked_if_valid`]).
///
/// Lock order is strictly `current` -> `flight.state` (never reversed, and
/// [`UNLOCKED`] is never held when acquiring either lock).
struct ScreenLockGate {
    current: Mutex<Option<Arc<ScreenLockFlight>>>,
    stall_patience: Duration,
}

impl ScreenLockGate {
    const fn new() -> Self {
        Self::with_stall_patience(SCREEN_LOCK_STALL_PATIENCE)
    }

    const fn with_stall_patience(stall_patience: Duration) -> Self {
        Self {
            current: Mutex::new(None),
            stall_patience,
        }
    }

    fn join_or_start<F>(
        self: &Arc<Self>,
        generation: u64,
        timeout: Duration,
        probe: F,
    ) -> Result<(Arc<ScreenLockFlight>, Duration), ScreenLockProbeError>
    where
        F: FnOnce(Arc<AtomicBool>) -> bool + Send + 'static,
    {
        let mut slot = self.current.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(flight) = slot.as_ref() {
            let mut st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
            if flight.generation != generation {
                return Err(
                    if st.stalled && flight.started_at.elapsed() >= self.stall_patience {
                        ScreenLockProbeError::Stalled
                    } else {
                        ScreenLockProbeError::Superseded
                    },
                );
            }
            let wait_timeout = if st.stalled {
                let remaining = self
                    .stall_patience
                    .checked_sub(flight.started_at.elapsed())
                    .unwrap_or(Duration::ZERO);
                if remaining.is_zero() {
                    return Err(ScreenLockProbeError::Stalled);
                }
                // Re-admit the caller while the orphaned probe is still younger
                // than `stall_patience` so a single tight-deadline caller cannot
                // trigger immediate `Stalled` failures during a slow cold seed.
                st.stalled = false;
                timeout.min(remaining)
            } else {
                timeout
            };
            st.waiters = st.waiters.saturating_add(1);
            return Ok((Arc::clone(flight), wait_timeout));
        }
        let flight = Arc::new(ScreenLockFlight {
            generation,
            started_at: Instant::now(),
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
        Ok((flight, timeout))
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
    let (flight, wait_timeout) = gate.join_or_start(generation, timeout, probe)?;
    let st = flight.state.lock().unwrap_or_else(|e| e.into_inner());
    let (mut st, _) = flight
        .done
        .wait_timeout_while(st, wait_timeout, |s| s.result.is_none())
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

/// Store an unlocked observation in `cache` whenever `signals` is still zero
/// and `cache`'s generation has not advanced since the read began.
///
/// Does not discard the completed result merely because earlier waiters timed
/// out (`expired`): dropping a cold-seed result that finished slightly past a
/// caller's wait budget leaves `cache` cold and forces every subsequent caller
/// to restart the same cold probe. Safety rests on three fences:
/// - [`EventCache::refresh_if`] skips writeback if any lock, unlock,
///   screen-saver, session-switch, or sleep/wake notification bumped the
///   generation while the probe ran (or if observers are not installed).
/// - `signals.load(Ordering::SeqCst) == 0` rejects writeback if a lock or
///   screen-saver signal bit is active (even before `invalidate()` completes).
/// - [`EventCache::refresh_if`] stamps the entry with the pre-probe start
///   instant, so a probe stuck longer than the safety TTL is already expired on
///   the next read.
fn refresh_unlocked_if_valid(
    cache: &EventCache<()>,
    signals: &AtomicU8,
    read_unlocked_fn: impl FnOnce() -> Option<()>,
) -> bool {
    let keep = || signals.load(Ordering::SeqCst) == 0;
    cache.refresh_if(keep, read_unlocked_fn).is_none()
}

fn screen_locked_fresh_result(timeout: Duration) -> Result<bool, ScreenLockProbeError> {
    if !has_graphic_access() {
        return Ok(false);
    }
    let generation = UNLOCKED.generation();
    screen_locked_fresh_result_with(&SCREEN_LOCK_GATE, true, generation, timeout, |_expired| {
        refresh_unlocked_if_valid(&UNLOCKED, &LOCK_SIGNALS, read_unlocked)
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
/// Signal gate: pre- and post-checks [`LOCK_SIGNALS`] via [`with_signals_opt`]
/// and returns `Some(true)` with zero IPCs whenever a lock or screen-saver
/// signal is active (even when `timeout` is zero or [`UNLOCKED`] still holds an
/// older entry), so callers never observe `Some(false)` under an active signal.
///
/// Fast path: when no signal is active, distributed and workspace invalidation
/// observers are installed, and an unlocked (`false`) observation is still
/// within the PID-jittered [`SCREEN_LOCK_CACHE_TTL`], returns `Some(false)`
/// immediately with zero IPCs (no `SessionGetInfo` or
/// `CGSessionCopyCurrentDictionary`), even when `timeout` is zero.
///
/// Slow path (miss, expiry, or observers not yet installed): returns `None`
/// immediately when `timeout` is zero; otherwise ensures the invalidation
/// observers are installed via [`install_screen_lock_observer`] and delegates
/// to [`screen_locked_fresh_bounded`] (`SCREEN_LOCK_GATE`), which coalesces
/// concurrent callers, bounds waiting to `timeout`, never caches `true`, and
/// preserves the generation fence against stale `false` writeback.
pub(crate) fn screen_locked_cached_bounded(timeout: Duration) -> Option<bool> {
    with_signals_opt(&LOCK_SIGNALS, || {
        screen_locked_cached_bounded_with(
            &UNLOCKED,
            jittered_observer_ttl(SCREEN_LOCK_CACHE_TTL),
            timeout,
            Instant::now,
            install_screen_lock_observer,
            screen_locked_fresh_bounded,
        )
    })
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
/// pre-warm expired refreshes `UNLOCKED` off the interactive critical path, and
/// after `com.apple.screenIsUnlocked` when [`LOCK_SIGNALS`] is `0` so the cache
/// is warmed only after `WindowServer` confirms `CGSSessionScreenIsLocked` is
/// false. Zero IPCs when the cache is still fresh or any signal is active;
/// coalesces with concurrent callers on `SCREEN_LOCK_GATE`, skips spawning
/// while any probe is already running or stalled, never caches `true`, and
/// remains generation- and signal-fenced against lock notifications arriving
/// mid-flight.
pub(crate) fn refresh_screen_lock_cache_if_expired() {
    static REFRESH_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    if LOCK_SIGNALS.load(Ordering::SeqCst) != 0 {
        return;
    }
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
                    if LOCK_SIGNALS.load(Ordering::SeqCst) == 0 {
                        let _ = screen_locked_fresh_bounded(timeout);
                    }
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

        let gate = Arc::new(ScreenLockGate::with_stall_patience(Duration::ZERO));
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
                screen_locked_fresh_bounded_with(gate, true, generation, budget, move |_expired| {
                    worker_cache
                        .refresh_if_with(now, || true, move || (!probe()).then_some(()))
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
        let gate = Arc::new(ScreenLockGate::with_stall_patience(Duration::ZERO));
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

        // Cold miss blocking past timeout returns None and fails fast while
        // stalled; once it finishes with `false` while the generation is
        // unchanged, it populates the cache so subsequent callers hit warm.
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
        assert!(cache.kept().is_some());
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
        assert!(DISTRIBUTED_INVALIDATION_NOTIFICATIONS.contains(&"com.apple.screensaver.didstart"));
        assert!(DISTRIBUTED_INVALIDATION_NOTIFICATIONS.contains(&"com.apple.screensaver.didstop"));
        assert!(WORKSPACE_INVALIDATION_NOTIFICATIONS
            .contains(&"NSWorkspaceSessionDidBecomeActiveNotification"));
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
                SCREEN_LOCK_PREWARM_TIMEOUT,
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
                SCREEN_LOCK_PREWARM_TIMEOUT,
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

        // Indeterminate gate outcomes (timeout, stalled slot once patience
        // expires, generation mismatch from an in-flight notification, and worker
        // panic) all map to LockState::Unknown rather than LockState::Locked.
        let gate = Arc::new(ScreenLockGate::with_stall_patience(Duration::ZERO));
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
            SCREEN_LOCK_PREWARM_TIMEOUT,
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

    /// Core regression for the input hot path: a warm unlocked cache must
    /// admit `key`, `click`, `scroll`, and `type_text` with zero
    /// `CGSessionCopyCurrentDictionary` IPCs, even when a stalled background
    /// probe would otherwise mark the single-flight gate stalled.
    ///
    /// Before the fix, every tool entry called
    /// `screen_locked_fresh_result_with` with a 150 ms budget and ignored
    /// `UNLOCKED`. Under `WindowServer` load one probe would time out, the
    /// gate marked itself stalled, and the next calls returned
    /// `LockState::Unknown("an earlier screen-lock probe is still stalled")`
    /// which the admission guard refused with `foreground_unavailable`.
    #[test]
    fn current_lock_state_hits_cache_without_probing_even_with_stalled_background_probe() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        // Prime the cache as if the pre-warm succeeded while the screen was
        // unlocked at `t0`.
        let cache = Arc::new(EventCache::new());
        cache.observe();
        let t0 = Instant::now();
        cache.seed_for_test(true, Some(((), t0)));
        let ttl = SCREEN_LOCK_CACHE_TTL;
        let now = move || t0 + Duration::from_secs(1);

        // Mark a background probe as stalled by leaving the single-flight gate
        // with a finished-waiter-count-of-zero stalled flight. If the fix
        // regressed, the hot path would observe this stalled gate and return
        // `LockState::Unknown("an earlier screen-lock probe is still stalled")`.
        let gate = Arc::new(ScreenLockGate::with_stall_patience(Duration::ZERO));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let (done_tx, done_rx) = mpsc::channel();
        let gate_bg = Arc::clone(&gate);
        let cache_bg = Arc::clone(&cache);
        let stalled = std::thread::spawn(move || {
            screen_locked_fresh_result_with(
                &gate_bg,
                true,
                cache_bg.generation(),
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
        assert_eq!(stalled.join().unwrap(), Err(ScreenLockProbeError::TimedOut));
        assert!(
            gate.is_in_flight(),
            "background probe must still be stalled"
        );

        let probes = AtomicUsize::new(0);
        let installs = AtomicUsize::new(0);
        let state = with_signals(&AtomicU8::new(0), || {
            lock_state_with(
                &cache,
                ttl,
                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                now,
                || {
                    panic!("warm cache hit must not query graphic access");
                },
                || {
                    installs.fetch_add(1, Ordering::SeqCst);
                    true
                },
                |_| {
                    probes.fetch_add(1, Ordering::SeqCst);
                    panic!("warm cache hit must not spawn a live probe");
                },
            )
        });
        assert_eq!(state, LockState::Unlocked);
        assert_eq!(probes.load(Ordering::SeqCst), 0);
        assert_eq!(installs.load(Ordering::SeqCst), 0);

        // Let the stalled background worker exit and verify the gate reopens.
        let _ = release_tx.send(());
        done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while gate.is_in_flight() {
            assert!(Instant::now() < deadline, "gate did not reopen");
            std::thread::yield_now();
        }
    }

    /// A `screenIsLocked` or `screensaver.didstart` notification sets a
    /// `LOCK_SIGNALS` bit that the tool-entry guard honors without issuing a
    /// live probe. The guard must refuse admission even when the
    /// `UNLOCKED` cache is warm from an earlier unlocked observation that
    /// became stale when the lock bit was raised.
    #[test]
    fn current_lock_state_short_circuits_to_locked_on_signal_without_probing() {
        for name in ["com.apple.screenIsLocked", "com.apple.screensaver.didstart"] {
            let signals = AtomicU8::new(0);
            note_signal(&signals, name);
            let state = with_signals(&signals, || {
                panic!("active {name} signal must not call the cache or probe");
            });
            match state {
                LockState::Locked(_) => {}
                other => panic!("expected LockState::Locked for {name}, got {other:?}"),
            }
        }
    }

    /// `com.apple.screenIsUnlocked` is an unauthenticated distributed broadcast
    /// and must NEVER synthesize an unlocked entry into `UNLOCKED`. It must
    /// invalidate `UNLOCKED` and all downstream caches *before* clearing the
    /// `LOCK` bit, then trigger a non-blocking background pre-warm only when
    /// `LOCK_SIGNALS` is `0` so the cache is populated only after
    /// `WindowServer` confirms `CGSSessionScreenIsLocked == false`.
    #[test]
    fn screen_is_unlocked_invalidates_before_clearing_lock_and_only_prewarms_when_clear() {
        use std::cell::RefCell;

        let cache = EventCache::new();
        cache.observe();
        let signals = AtomicU8::new(0);
        let t0 = Instant::now();
        cache.seed_for_test(true, Some(((), t0)));

        // Lock notification sets LOCK before invalidating cache and downstream.
        let lock_events = RefCell::new(Vec::new());
        handle_session_notification_on(
            "com.apple.screenIsLocked",
            &signals,
            &cache,
            || {
                assert_eq!(signals.load(Ordering::SeqCst), LOCK_SIGNAL);
                assert!(cache.kept().is_none());
                lock_events.borrow_mut().push("downstream");
            },
            || lock_events.borrow_mut().push("displays"),
            || panic!("screenIsLocked must not trigger prewarm"),
        );
        assert_eq!(*lock_events.borrow(), vec!["downstream", "displays"]);

        // Re-seed stale cache to verify unlock invalidates it and downstream
        // caches *while* LOCK is still set, then clears LOCK, notifies displays,
        // and schedules prewarm only once signals == 0.
        cache.seed_for_test(true, Some(((), t0)));
        let space_gen_before = crate::input::skylight::space_cache_generation();
        let primed_before = crate::input::skylight::thread_primed_invalidations_for_test();
        let unlock_events = RefCell::new(Vec::new());
        handle_session_notification_on(
            "com.apple.screenIsUnlocked",
            &signals,
            &cache,
            || {
                assert_eq!(
                    signals.load(Ordering::SeqCst),
                    LOCK_SIGNAL,
                    "downstream invalidation must run before clearing LOCK"
                );
                assert!(
                    cache.kept().is_none(),
                    "UNLOCKED must be invalidated before clearing LOCK"
                );
                invalidate_downstream_session_caches();
                unlock_events.borrow_mut().push("downstream");
            },
            || {
                assert_eq!(
                    signals.load(Ordering::SeqCst),
                    0,
                    "LOCK must be cleared before waking display waiters"
                );
                unlock_events.borrow_mut().push("displays");
            },
            || {
                assert_eq!(signals.load(Ordering::SeqCst), 0);
                assert!(
                    cache.kept().is_none(),
                    "screenIsUnlocked must not synthesize UNLOCKED before live probe"
                );
                unlock_events.borrow_mut().push("prewarm");
            },
        );
        assert_eq!(
            *unlock_events.borrow(),
            vec!["downstream", "displays", "prewarm"]
        );
        assert!(cache.kept().is_none());
        assert_eq!(signals.load(Ordering::SeqCst), 0);
        assert!(
            crate::input::skylight::space_cache_generation().wrapping_sub(space_gen_before) >= 1
        );
        assert_eq!(
            crate::input::skylight::thread_primed_invalidations_for_test(),
            primed_before + 1
        );

        // If the screenIsUnlocked broadcast was spoofed while the session is
        // still locked, the follow-up cold probe still fails closed.
        let spoofed_locked = with_signals(&signals, || {
            lock_state_with(
                &cache,
                SCREEN_LOCK_CACHE_TTL,
                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                || t0 + Duration::from_millis(1),
                || true,
                || true,
                |_| Ok(true),
            )
        });
        assert!(matches!(spoofed_locked, LockState::Locked(_)));
        assert!(cache.kept().is_none());

        // Same ordering guarantee for screensaver.didstop (and no prewarm).
        note_signal(&signals, "com.apple.screensaver.didstart");
        cache.seed_for_test(true, Some(((), t0)));
        handle_session_notification_on(
            "com.apple.screensaver.didstop",
            &signals,
            &cache,
            || {
                assert_eq!(signals.load(Ordering::SeqCst), SAVER_SIGNAL);
                assert!(cache.kept().is_none());
            },
            || assert_eq!(signals.load(Ordering::SeqCst), 0),
            || panic!("screensaver.didstop must not trigger prewarm"),
        );
        assert!(cache.kept().is_none());
    }

    /// A completely cold cache (no entry, no graphic access denial) must still
    /// fail closed when the live probe cannot complete — never silently
    /// assume unlocked — and `lock_state_with` must forward the caller's
    /// explicit `probe_timeout` verbatim.
    #[test]
    fn current_lock_state_fails_closed_on_cold_cache_when_probe_is_indeterminate() {
        let cache = EventCache::new();
        cache.observe();
        let ttl = SCREEN_LOCK_CACHE_TTL;
        let t0 = Instant::now();

        // Live probe times out: tool entry must refuse with Unknown, which
        // `admit` maps to `foreground_unavailable`.
        let mut seen_timeout = None;
        let state = with_signals(&AtomicU8::new(0), || {
            lock_state_with(
                &cache,
                ttl,
                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                || t0,
                || true,
                || true,
                |budget| {
                    seen_timeout = Some(budget);
                    Err(ScreenLockProbeError::TimedOut)
                },
            )
        });
        assert_eq!(seen_timeout, Some(CURRENT_LOCK_STATE_PROBE_TIMEOUT));
        assert_eq!(
            state,
            LockState::Unknown(ScreenLockProbeError::TimedOut.reason().into())
        );

        // Stalled gate: still fails closed.
        let state = with_signals(&AtomicU8::new(0), || {
            lock_state_with(
                &cache,
                ttl,
                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                || t0,
                || true,
                || true,
                |budget| {
                    assert_eq!(budget, CURRENT_LOCK_STATE_PROBE_TIMEOUT);
                    Err(ScreenLockProbeError::Stalled)
                },
            )
        });
        assert_eq!(
            state,
            LockState::Unknown(ScreenLockProbeError::Stalled.reason().into())
        );
    }

    /// A lock bit raised *during* the probe closure must be caught by the
    /// `with_signals` post-check and override a cache hit, so a lock event
    /// that arrived mid-call is never silently ignored.
    #[test]
    fn with_signals_post_check_overrides_a_cached_unlocked_result() {
        let cache = EventCache::new();
        cache.observe();
        cache.seed_for_test(true, Some(((), Instant::now())));
        let signals = AtomicU8::new(0);
        let state = with_signals(&signals, || {
            // The cache hit fires inside the closure. The probe's result is
            // `Unlocked`, but a `screenIsLocked` notification arrived while
            // the closure was running.
            let cache_hit = lock_state_with(
                &cache,
                SCREEN_LOCK_CACHE_TTL,
                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                Instant::now,
                || true,
                || true,
                |_| panic!("warm cache hit must not probe"),
            );
            assert_eq!(cache_hit, LockState::Unlocked);
            note_signal(&signals, "com.apple.screenIsLocked");
            cache_hit
        });
        assert!(
            matches!(state, LockState::Locked(_)),
            "post-check must override a stale cache hit, got {state:?}"
        );
    }

    /// Adversarial test: `screenIsUnlocked` arriving while `SAVER` is still
    /// active must clear only `LOCK`, must keep `UNLOCKED` empty without
    /// triggering prewarm, and both `screen_locked_if_cached` and
    /// `screen_locked_cached_bounded` (pre- and post-check) must return
    /// `Some(true)` instead of `Some(false)` even if the cache holds an entry.
    #[test]
    fn screen_is_unlocked_while_saver_active_stays_locked_across_cached_helpers() {
        let cache = EventCache::new();
        cache.observe();
        let signals = AtomicU8::new(0);
        let t0 = Instant::now();
        cache.seed_for_test(true, Some(((), t0)));

        handle_session_notification_on(
            "com.apple.screenIsLocked",
            &signals,
            &cache,
            || {},
            || {},
            || panic!("lock must not prewarm"),
        );
        handle_session_notification_on(
            "com.apple.screensaver.didstart",
            &signals,
            &cache,
            || {},
            || {},
            || panic!("saver start must not prewarm"),
        );
        assert_eq!(signals.load(Ordering::SeqCst), LOCK_SIGNAL | SAVER_SIGNAL);

        handle_session_notification_on(
            "com.apple.screenIsUnlocked",
            &signals,
            &cache,
            || assert_eq!(signals.load(Ordering::SeqCst), LOCK_SIGNAL | SAVER_SIGNAL),
            || {},
            || panic!("screenIsUnlocked while SAVER is active must not prewarm"),
        );
        assert_eq!(signals.load(Ordering::SeqCst), SAVER_SIGNAL);
        assert!(cache.kept().is_none());
        assert!(matches!(
            with_signals(&signals, || panic!("active SAVER must short-circuit")),
            LockState::Locked(_)
        ));

        // Even with a warm entry in `cache`, both cached helpers return
        // `Some(true)` without reading the cache or probing when `SAVER` is set.
        cache.seed_for_test(true, Some(((), t0)));
        assert_eq!(
            with_signals_opt(&signals, || {
                panic!("screen_locked_if_cached must short-circuit to Some(true)");
            }),
            Some(true)
        );
        for timeout in [Duration::ZERO, Duration::from_secs(1)] {
            assert_eq!(
                with_signals_opt(&signals, || {
                    screen_locked_cached_bounded_with(
                        &cache,
                        SCREEN_LOCK_CACHE_TTL,
                        timeout,
                        || t0,
                        || panic!("active SAVER must not install observer"),
                        |_| panic!("active SAVER must not probe"),
                    )
                }),
                Some(true)
            );
        }

        // Post-check: a signal raised mid-call overrides both `Some(false)` and
        // `None` (cache miss / zero timeout) to `Some(true)`.
        for name in ["com.apple.screenIsLocked", "com.apple.screensaver.didstart"] {
            let live_signals = AtomicU8::new(0);
            let cached_override = with_signals_opt(&live_signals, || {
                let hit = screen_locked_if_cached_with(&cache, SCREEN_LOCK_CACHE_TTL, || t0);
                assert_eq!(hit, Some(false));
                note_signal(&live_signals, name);
                hit
            });
            assert_eq!(cached_override, Some(true));

            let miss_signals = AtomicU8::new(0);
            let empty_cache = EventCache::new();
            let bounded_override = with_signals_opt(&miss_signals, || {
                let miss = screen_locked_cached_bounded_with(
                    &empty_cache,
                    SCREEN_LOCK_CACHE_TTL,
                    Duration::ZERO,
                    || t0,
                    || true,
                    |_| None,
                );
                assert_eq!(miss, None);
                note_signal(&miss_signals, name);
                miss
            });
            assert_eq!(bounded_override, Some(true));
        }
    }

    /// Adversarial test: `NSWorkspaceSessionDidBecomeActiveNotification` must
    /// strictly invalidate (never seed) `UNLOCKED`, invalidate downstream
    /// caches including `space_cache`, notify displays, leave active lock/saver
    /// bits untouched, and never trigger prewarm — so a subsequent cold probe
    /// returning `Ok(true)` or `Err(TimedOut)` fails closed.
    #[test]
    fn session_did_become_active_invalidates_never_seeds_and_fails_closed() {
        let cache = EventCache::new();
        cache.observe();
        let t0 = Instant::now();
        cache.seed_for_test(true, Some(((), t0)));
        let signals = AtomicU8::new(0);
        let gen_before = cache.generation();
        let space_gen_before = crate::input::skylight::space_cache_generation();
        let mut notified_displays = false;

        handle_session_notification_on(
            "NSWorkspaceSessionDidBecomeActiveNotification",
            &signals,
            &cache,
            invalidate_downstream_session_caches,
            || notified_displays = true,
            || panic!("SessionDidBecomeActive must not trigger prewarm"),
        );
        assert!(cache.kept().is_none(), "must invalidate, never seed");
        assert_eq!(cache.generation(), gen_before.wrapping_add(1));
        assert!(
            crate::input::skylight::space_cache_generation().wrapping_sub(space_gen_before) >= 1
        );
        assert!(notified_displays);

        let locked = with_signals(&signals, || {
            lock_state_with(
                &cache,
                SCREEN_LOCK_CACHE_TTL,
                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                || t0 + Duration::from_millis(1),
                || true,
                || true,
                |_| Ok(true),
            )
        });
        assert!(matches!(locked, LockState::Locked(_)));

        let timed_out = with_signals(&signals, || {
            lock_state_with(
                &cache,
                SCREEN_LOCK_CACHE_TTL,
                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                || t0 + Duration::from_millis(1),
                || true,
                || true,
                |_| Err(ScreenLockProbeError::TimedOut),
            )
        });
        assert_eq!(
            timed_out,
            LockState::Unknown(ScreenLockProbeError::TimedOut.reason().into())
        );

        // Must also not clear an already-active LOCK or SAVER bit.
        note_signal(&signals, "com.apple.screenIsLocked");
        handle_session_notification_on(
            "NSWorkspaceSessionDidBecomeActiveNotification",
            &signals,
            &cache,
            || {},
            || {},
            || panic!("SessionDidBecomeActive must not trigger prewarm"),
        );
        assert_eq!(signals.load(Ordering::SeqCst), LOCK_SIGNAL);
        assert!(cache.kept().is_none());
    }

    /// Adversarial test: `NSWorkspaceSessionDidResignActiveNotification` and
    /// `NSWorkspaceScreensDidSleepNotification` must invalidate `UNLOCKED` and
    /// fail closed (`Unknown`) when the follow-up cold probe times out.
    #[test]
    fn session_resign_and_screen_sleep_invalidate_and_fail_closed_on_timeout() {
        for name in [
            "NSWorkspaceSessionDidResignActiveNotification",
            "NSWorkspaceScreensDidSleepNotification",
        ] {
            let cache = EventCache::new();
            cache.observe();
            let t0 = Instant::now();
            cache.seed_for_test(true, Some(((), t0)));
            let signals = AtomicU8::new(0);
            let mut downstream_cleared = false;
            let mut displays_notified = false;

            handle_session_notification_on(
                name,
                &signals,
                &cache,
                || downstream_cleared = true,
                || displays_notified = true,
                || panic!("{name} must not trigger prewarm"),
            );
            assert!(cache.kept().is_none(), "{name} must invalidate UNLOCKED");
            assert!(downstream_cleared, "{name} must clear downstream caches");
            assert!(displays_notified, "{name} must notify displays");

            let state = with_signals(&signals, || {
                lock_state_with(
                    &cache,
                    SCREEN_LOCK_CACHE_TTL,
                    CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                    || t0 + Duration::from_millis(1),
                    || true,
                    || true,
                    |_| Err(ScreenLockProbeError::TimedOut),
                )
            });
            assert_eq!(
                state,
                LockState::Unknown(ScreenLockProbeError::TimedOut.reason().into()),
                "{name} follow-up timeout must fail closed"
            );
        }
    }

    /// Adversarial test: when a cold-cache `ScreenLockGate` probe reads
    /// unlocked (`Ok(false)`) while `screenIsLocked` fires mid-flight,
    /// `with_signals` must override the returned state to `Locked` AND
    /// `UNLOCKED` must remain empty — both after full notification
    /// invalidation and during the narrow window where only the signal bit has
    /// been raised before `cache.invalidate()` completes.
    #[test]
    fn cold_cache_gate_probe_overridden_and_not_cached_when_locked_mid_flight() {
        use std::sync::mpsc;

        for full_invalidation in [true, false] {
            let cache = Arc::new(EventCache::new());
            cache.observe();
            let gate = Arc::new(ScreenLockGate::new());
            let signals = Arc::new(AtomicU8::new(0));
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();

            let cache_c = Arc::clone(&cache);
            let gate_c = Arc::clone(&gate);
            let signals_c = Arc::clone(&signals);
            let caller = std::thread::spawn(move || {
                with_signals(&signals_c, || {
                    lock_state_with(
                        &cache_c,
                        SCREEN_LOCK_CACHE_TTL,
                        Duration::from_secs(2),
                        Instant::now,
                        || true,
                        || true,
                        |budget| {
                            let generation = cache_c.generation();
                            let cache_w = Arc::clone(&cache_c);
                            let signals_w = Arc::clone(&signals_c);
                            screen_locked_fresh_result_with(
                                &gate_c,
                                true,
                                generation,
                                budget,
                                move |_expired| {
                                    refresh_unlocked_if_valid(&cache_w, &signals_w, move || {
                                        let _ = entered_tx.send(());
                                        let _ = release_rx.recv();
                                        Some(())
                                    })
                                },
                            )
                        },
                    )
                })
            });

            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            if full_invalidation {
                handle_session_notification_on(
                    "com.apple.screenIsLocked",
                    &signals,
                    &cache,
                    || {},
                    || {},
                    || panic!("lock must not prewarm"),
                );
            } else {
                note_signal(&signals, "com.apple.screenIsLocked");
            }
            let _ = release_tx.send(());

            let state = caller.join().unwrap();
            assert!(
                matches!(state, LockState::Locked(_)),
                "full_invalidation={full_invalidation}: expected Locked, got {state:?}"
            );
            assert!(
                cache.kept().is_none(),
                "full_invalidation={full_invalidation}: UNLOCKED must stay empty"
            );
        }
    }

    /// Thread-safety smoke test: many concurrent tool-entry readers and a
    /// flipper that alternates `screenIsLocked` and `screenIsUnlocked` through
    /// [`handle_session_notification_on`]. The `with_signals` pre+post fence is
    /// the authoritative guard, so no reader panics and every reader completes
    /// within a bounded number of iterations (no deadlock, no stalled probe
    /// left behind by the fast path).
    #[test]
    fn current_lock_state_is_race_free_under_concurrent_lock_unlock_transitions() {
        let cache = Arc::new(EventCache::new());
        cache.observe();
        cache.seed_for_test(true, Some(((), Instant::now())));
        let signals = Arc::new(AtomicU8::new(0));
        let ttl = SCREEN_LOCK_CACHE_TTL;

        let flipper_stop = Arc::new(AtomicBool::new(false));
        let flipper_stop_bg = Arc::clone(&flipper_stop);
        let signals_flip = Arc::clone(&signals);
        let cache_flip = Arc::clone(&cache);
        let flipper = std::thread::spawn(move || {
            let mut on = false;
            while !flipper_stop_bg.load(Ordering::Acquire) {
                let name = if on {
                    "com.apple.screenIsLocked"
                } else {
                    "com.apple.screenIsUnlocked"
                };
                handle_session_notification_on(
                    name,
                    &signals_flip,
                    &cache_flip,
                    || {},
                    || {},
                    || {},
                );
                on = !on;
                std::thread::yield_now();
            }
        });

        let readers: Vec<_> = (0..8)
            .map(|_| {
                let signals_r = Arc::clone(&signals);
                let cache_r = Arc::clone(&cache);
                std::thread::spawn(move || {
                    for _ in 0..2_000 {
                        let state = with_signals(&signals_r, || {
                            lock_state_with(
                                &cache_r,
                                ttl,
                                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                                Instant::now,
                                || true,
                                || true,
                                |_| Ok(false),
                            )
                        });
                        // Every return value must be a well-formed variant;
                        // the only outcomes a benign Ok(false) probe allows
                        // are Unlocked (cache hit or probe path) and Locked
                        // (signal fence). Any other variant would indicate a
                        // race leaked uninitialized state.
                        assert!(
                            matches!(state, LockState::Unlocked | LockState::Locked(_)),
                            "unexpected state: {state:?}"
                        );
                    }
                })
            })
            .collect();
        for r in readers {
            r.join().unwrap();
        }
        flipper_stop.store(true, Ordering::Release);
        flipper.join().unwrap();
    }

    #[test]
    fn screen_locked_from_state_fails_closed_and_current_lock_state_uses_cache() {
        assert!(!screen_locked_from_state(&LockState::Unlocked));
        assert!(!screen_locked_from_state(&LockState::Unavailable(
            "no lock source".into()
        )));
        assert!(screen_locked_from_state(&LockState::Locked(
            "screen locked".into()
        )));
        assert!(screen_locked_from_state(&LockState::Unknown(
            "probe timed out".into()
        )));

        let t0 = Instant::now();
        let cache = EventCache::new();
        let signals = AtomicU8::new(0);
        cache.seed_for_test(true, Some(((), t0)));

        // Warm unlocked cache with no active signal returns false without probing.
        let warm = screen_locked_from_state(&with_signals(&signals, || {
            lock_state_with(
                &cache,
                SCREEN_LOCK_CACHE_TTL,
                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                || t0 + Duration::from_secs(5),
                || panic!("warm cache hit must not call has_graphic"),
                || panic!("warm cache hit must not install observer"),
                |_| panic!("warm cache hit must not probe live"),
            )
        }));
        assert!(!warm);

        // Active lock or screen-saver signal overrides a warm cache without probing.
        for bit in [LOCK_SIGNAL, SAVER_SIGNAL] {
            signals.store(bit, Ordering::SeqCst);
            let locked = screen_locked_from_state(&with_signals(&signals, || {
                lock_state_with(
                    &cache,
                    SCREEN_LOCK_CACHE_TTL,
                    CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                    || t0 + Duration::from_secs(5),
                    || true,
                    || true,
                    |_| panic!("active signal must not probe live"),
                )
            }));
            assert!(locked, "signal bit {bit} must fail closed");
        }
        signals.store(0, Ordering::SeqCst);

        // Cold cache forwards CURRENT_LOCK_STATE_PROBE_TIMEOUT and fails closed on
        // every indeterminate probe error.
        cache.invalidate();
        for err in [
            ScreenLockProbeError::ZeroTimeout,
            ScreenLockProbeError::Stalled,
            ScreenLockProbeError::Superseded,
            ScreenLockProbeError::TimedOut,
            ScreenLockProbeError::Unavailable,
        ] {
            let mut seen_timeout = None;
            let locked = screen_locked_from_state(&with_signals(&signals, || {
                lock_state_with(
                    &cache,
                    SCREEN_LOCK_CACHE_TTL,
                    CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                    || t0,
                    || true,
                    || true,
                    |timeout| {
                        seen_timeout = Some(timeout);
                        Err(err)
                    },
                )
            }));
            assert_eq!(seen_timeout, Some(CURRENT_LOCK_STATE_PROBE_TIMEOUT));
            assert!(locked, "probe error {err:?} must fail closed");
        }

        // Mid-probe lock signal overrides a benign Ok(false) probe.
        let raced = screen_locked_from_state(&with_signals(&signals, || {
            lock_state_with(
                &cache,
                SCREEN_LOCK_CACHE_TTL,
                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                || t0,
                || true,
                || true,
                |_| {
                    signals.fetch_or(LOCK_SIGNAL, Ordering::SeqCst);
                    Ok(false)
                },
            )
        }));
        assert!(raced);
        signals.store(0, Ordering::SeqCst);

        // Cold cache without graphic access returns false without probing.
        let headless = screen_locked_from_state(&with_signals(&signals, || {
            lock_state_with(
                &cache,
                SCREEN_LOCK_CACHE_TTL,
                CURRENT_LOCK_STATE_PROBE_TIMEOUT,
                || t0,
                || false,
                || panic!("headless must not install observer"),
                |_| panic!("headless must not probe live"),
            )
        }));
        assert!(!headless);
    }

    #[test]
    fn cold_seed_coalesces_within_stall_patience_and_populates_cache_after_timeout() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::mpsc;

        assert_eq!(CURRENT_LOCK_STATE_PROBE_TIMEOUT, Duration::from_secs(2));
        assert_eq!(SCREEN_LOCK_STALL_PATIENCE, SCREEN_LOCK_PREWARM_TIMEOUT);

        // 1. A tight-deadline caller timing out while a cold seed is still
        //    younger than `stall_patience` lets the next same-generation caller
        //    coalesce onto the same worker instead of failing with `Stalled`.
        let cache = Arc::new(EventCache::new());
        cache.observe();
        let signals = Arc::new(AtomicU8::new(0));
        let gate = Arc::new(ScreenLockGate::with_stall_patience(Duration::from_secs(2)));
        let spawns = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let c1 = Arc::clone(&cache);
        let s1 = Arc::clone(&signals);
        let g1 = Arc::clone(&gate);
        let sp1 = Arc::clone(&spawns);
        let first = std::thread::spawn(move || {
            let generation = c1.generation();
            let cw = Arc::clone(&c1);
            screen_locked_fresh_result_with(
                &g1,
                true,
                generation,
                Duration::from_millis(25),
                move |_| {
                    sp1.fetch_add(1, Ordering::SeqCst);
                    refresh_unlocked_if_valid(&cw, &s1, move || {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                        Some(())
                    })
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        assert_eq!(first.join().unwrap(), Err(ScreenLockProbeError::TimedOut));

        let c2 = Arc::clone(&cache);
        let g2 = Arc::clone(&gate);
        let second = std::thread::spawn(move || {
            screen_locked_fresh_result_with(
                &g2,
                true,
                c2.generation(),
                Duration::from_secs(2),
                |_| {
                    panic!("follow-up cold caller within stall_patience must coalesce");
                },
            )
        });
        let wait_deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let waiters = gate
                .current
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_ref()
                .map_or(0, |f| {
                    f.state.lock().unwrap_or_else(|e| e.into_inner()).waiters
                });
            if waiters == 1 {
                break;
            }
            assert!(
                Instant::now() < wait_deadline,
                "second caller did not coalesce"
            );
            std::thread::yield_now();
        }
        let _ = release_tx.send(());
        assert_eq!(second.join().unwrap(), Ok(false));
        assert_eq!(spawns.load(Ordering::SeqCst), 1);
        assert!(
            cache.kept().is_some(),
            "completed probe must populate cache"
        );

        // 2. Once `stall_patience` elapses with no waiters, subsequent cold
        //    callers fail fast with `Stalled`, yet when the worker later
        //    finishes unlocked with unchanged generation and zero signals it
        //    still warms the cache and reopens the gate.
        cache.invalidate();
        let gate_short = Arc::new(ScreenLockGate::with_stall_patience(Duration::from_millis(
            80,
        )));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let c3 = Arc::clone(&cache);
        let s3 = Arc::clone(&signals);
        let g3 = Arc::clone(&gate_short);
        let timed_out = std::thread::spawn(move || {
            let generation = c3.generation();
            let cw = Arc::clone(&c3);
            screen_locked_fresh_result_with(
                &g3,
                true,
                generation,
                Duration::from_millis(20),
                move |_| {
                    refresh_unlocked_if_valid(&cw, &s3, move || {
                        let _ = entered_tx.send(());
                        let _ = release_rx.recv();
                        Some(())
                    })
                },
            )
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let started = Instant::now();
        assert_eq!(
            timed_out.join().unwrap(),
            Err(ScreenLockProbeError::TimedOut)
        );
        if let Some(remaining) = Duration::from_millis(100).checked_sub(started.elapsed()) {
            std::thread::sleep(remaining);
        }
        assert_eq!(
            screen_locked_fresh_result_with(
                &gate_short,
                true,
                cache.generation(),
                Duration::from_secs(2),
                |_| panic!("probe past stall_patience must fail fast"),
            ),
            Err(ScreenLockProbeError::Stalled)
        );
        let _ = release_tx.send(());
        let reopen_deadline = Instant::now() + Duration::from_secs(2);
        while gate_short.is_in_flight() {
            assert!(Instant::now() < reopen_deadline, "gate did not reopen");
            std::thread::yield_now();
        }
        assert!(
            cache.kept().is_some(),
            "late unlocked probe must still warm cache"
        );

        // 3. A late unlocked probe must NOT populate the cache if a lock/session
        //    notification invalidated the cache or raised a signal bit before it
        //    completed.
        for raise_signal_only in [false, true] {
            cache.invalidate();
            signals.store(0, Ordering::SeqCst);
            let (entered_tx, entered_rx) = mpsc::channel();
            let (release_tx, release_rx) = mpsc::channel();
            let c4 = Arc::clone(&cache);
            let s4 = Arc::clone(&signals);
            let g4 = Arc::clone(&gate_short);
            let invalidated = std::thread::spawn(move || {
                let generation = c4.generation();
                let cw = Arc::clone(&c4);
                screen_locked_fresh_result_with(
                    &g4,
                    true,
                    generation,
                    Duration::from_millis(20),
                    move |_| {
                        refresh_unlocked_if_valid(&cw, &s4, move || {
                            let _ = entered_tx.send(());
                            let _ = release_rx.recv();
                            Some(())
                        })
                    },
                )
            });
            entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert_eq!(
                invalidated.join().unwrap(),
                Err(ScreenLockProbeError::TimedOut)
            );
            if raise_signal_only {
                note_signal(&signals, "com.apple.screenIsLocked");
            } else {
                cache.invalidate();
            }
            let _ = release_tx.send(());
            let reopen_deadline = Instant::now() + Duration::from_secs(2);
            while gate_short.is_in_flight() {
                assert!(Instant::now() < reopen_deadline, "gate did not reopen");
                std::thread::yield_now();
            }
            assert!(
                cache.kept().is_none(),
                "raise_signal_only={raise_signal_only}: fence must block late writeback"
            );
        }
    }
}
