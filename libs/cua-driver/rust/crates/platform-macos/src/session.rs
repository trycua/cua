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

use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

/// Safety TTL for the cached screen-lock flag while distributed and workspace
/// lock/unlock observers are registered. Lock and session-resign notifications
/// immediately mark the session locked; unlock, screen-saver, and display-sleep
/// notifications invalidate the cache so the next check re-reads live.
const SCREEN_LOCK_CACHE_TTL: Duration = Duration::from_secs(60);

struct ScreenLockCache {
    /// Incremented on every lock/unlock notification or explicit invalidation so
    /// a concurrent `CGSessionCopyCurrentDictionary` read started before the
    /// transition cannot write a stale value back.
    generation: u64,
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

    fn set_locked(&mut self, locked: bool, now: Instant) {
        self.generation = self.generation.wrapping_add(1);
        self.entry = Some((locked, now));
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
            if let Some((locked, fetched_at)) = guard.entry {
                let age = current
                    .checked_duration_since(fetched_at)
                    .unwrap_or(Duration::ZERO);
                if age < ttl {
                    return locked;
                }
            }
        }
        (guard.generation, guard.observer_installed)
    };
    let locked = probe();
    if should_store {
        let fetched_at = now();
        let mut guard = lock_screen_lock_cache(cache);
        if guard.generation == generation && guard.observer_installed {
            guard.entry = Some((locked, fetched_at));
        }
    }
    locked
}

fn screen_locked_fresh_with<N, F>(cache: &Mutex<ScreenLockCache>, now: N, probe: F) -> bool
where
    N: Fn() -> Instant,
    F: FnOnce() -> bool,
{
    let generation = lock_screen_lock_cache(cache).generation;
    let locked = probe();
    let fetched_at = now();
    let mut guard = lock_screen_lock_cache(cache);
    if guard.generation == generation && guard.observer_installed {
        guard.entry = Some((locked, fetched_at));
    }
    locked
}

/// Subscribe once to lock, unlock, screen-saver, session-switch, and
/// display-sleep notifications on a private serial `NSOperationQueue` so
/// [`screen_locked`] avoids issuing `CGSessionCopyCurrentDictionary` on every
/// unlocked action. Safe to call from any thread; no-op without graphic access.
pub(crate) fn install_screen_lock_observer() {
    if !has_graphic_access() {
        return;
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

        fn on_locked() {
            lock_screen_lock_cache(screen_lock_cache()).set_locked(true, Instant::now());
        }
        fn on_invalidated() {
            lock_screen_lock_cache(screen_lock_cache()).invalidate();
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

        for (name, handler) in [
            ("com.apple.screenIsLocked", on_locked as fn()),
            ("com.apple.screenIsUnlocked", on_invalidated as fn()),
            ("com.apple.screensaver.didstart", on_invalidated as fn()),
            ("com.apple.screensaver.didstop", on_invalidated as fn()),
        ] {
            register_on(distributed, name, handler);
        }

        let workspace_center = unsafe { NSWorkspace::sharedWorkspace().notificationCenter() };
        for (name, handler) in [
            (
                "NSWorkspaceSessionDidResignActiveNotification",
                on_locked as fn(),
            ),
            (
                "NSWorkspaceSessionDidBecomeActiveNotification",
                on_session_became_active as fn(),
            ),
            (
                "NSWorkspaceScreensDidSleepNotification",
                on_invalidated as fn(),
            ),
            (
                "NSWorkspaceScreensDidWakeNotification",
                on_invalidated as fn(),
            ),
        ] {
            register_on(&workspace_center, name, handler);
        }

        // Mark installed only after observers are registered so no lock
        // transition is missed between installation and the first cached read.
        lock_screen_lock_cache(screen_lock_cache()).mark_observer_installed();
    });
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
/// (`CGSSessionScreenIsLocked` in `CGSessionCopyCurrentDictionary`), served
/// from an event-invalidated cache updated by distributed lock/unlock and
/// workspace session/sleep notifications.
///
/// On macOS 14 and later the screen saver and display sleep put the session
/// behind the lock screen (`loginwindow` frontmost) even before a password is
/// required, and while that holds every app's `AXWindows` reads as empty.
/// Callers that require an uncached check (such as `locked_input`, degraded AX
/// reads where `AXWindows` is empty, or post-wake shield polling) call
/// [`screen_locked_fresh`]. `false` when the session dictionary is unavailable
/// (no window-server session) or the key is absent.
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
/// `CGSessionCopyCurrentDictionary`, refreshing the cache if no lock/unlock
/// transition occurred while the read was in flight.
pub fn screen_locked_fresh() -> bool {
    if !has_graphic_access() {
        return false;
    }
    screen_locked_fresh_with(screen_lock_cache(), Instant::now, read_screen_locked_live)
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

        // Once installed, first read populates cache; subsequent reads within TTL hit cache.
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

        // Lock notification immediately fails closed with zero probes.
        lock_screen_lock_cache(&cache).set_locked(true, clock.get());
        assert!(screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || { panic!("lock notification must be served from cache") }
        ));

        // Unlock/screensaver notification invalidates so next read verifies live.
        lock_screen_lock_cache(&cache).invalidate();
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

        // A stale concurrent read that started before a lock notification cannot overwrite `true`.
        lock_screen_lock_cache(&cache).invalidate();
        let stale = screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || {
                lock_screen_lock_cache(&cache).set_locked(true, clock.get());
                false
            },
        );
        assert!(!stale);
        assert!(screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || { panic!("lock notification must survive a stale in-flight read") }
        ));

        // `screen_locked_fresh_with` always probes live and updates the cache.
        assert!(!screen_locked_fresh_with(
            &cache,
            || clock.get(),
            || {
                probes.set(probes.get() + 1);
                false
            }
        ));
        assert_eq!(probes.get(), 5);
        assert!(!screen_locked_cached_with(
            &cache,
            ttl,
            || clock.get(),
            || { panic!("fresh read should refresh cached value") }
        ));

        // Expiry past TTL triggers a fresh probe.
        clock.set(clock.get() + ttl);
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

    /// The probe must resolve the `Security` symbol and return a `bool`
    /// without aborting. We can't assert the value: it's `true` on a dev GUI
    /// session and `false` on a headless CI runner — which is exactly the
    /// distinction the guard relies on (issue #1724).
    #[test]
    fn graphic_access_probe_does_not_abort() {
        let _ = has_graphic_access();
    }
}
