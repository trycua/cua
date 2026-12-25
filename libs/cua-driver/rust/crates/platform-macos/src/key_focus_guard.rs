// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! WindowServer and AppKit under the shared key-focus guard
//! ([`cua_driver_core::desktop_state::KeyFocus`]), which decides what a theft,
//! a raise or an activation means and what to do about it.
//!
//! When an app that is not active opens a menu (a popup button, a `<select>`,
//! a context menu), AppKit's menu tracking calls
//! `SLPSStealKeyFocusReturningID`. WindowServer then tells the app that holds
//! key focus that it lost it, with a type-21 event of subtype `0x4000` whose
//! field 73 is the thief's pid, and routes the keyboard to the menu until it
//! closes. A per-process event tap sees that event before the app does and
//! drops it when the guard says so; `SLPSReleaseKeyFocusWithID` releases the
//! theft. AppKit also orders the menu's window group to the front, which
//! lifts the parent window, and no client can reorder another app's windows:
//! only that app's own `AXRaise`, or its activation, does.

use cua_driver_core::desktop_state::{KeyFocus, KeyFocusNative, StackedWindow, WindowStack};
use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use std::collections::HashMap;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::input::skylight;
use crate::windows::{OnScreenWindows, WindowDescription};

pub const KEY_FOCUS: KeyFocus = KeyFocus::new(&WindowServer);

/// A front-to-back window list as the shared guard reads it.
pub(crate) fn stacked(windows: &[WindowDescription]) -> WindowStack {
    let shown = windows.iter().filter(|w| w.is_on_screen);
    let stacked = shown.map(|w| StackedWindow {
        pid: w.pid,
        id: w.window_id,
        ordinary: w.layer == 0 && w.bounds.width > 1.0 && w.bounds.height > 1.0,
    });
    WindowStack(stacked.collect())
}

/// [`KeyFocus::menu_would_raise`] over the windows this action has read, or
/// reads now and keeps for its next check.
pub(crate) fn menu_would_raise(
    pid: i32,
    window_id: u32,
    windows: Option<&mut OnScreenWindows>,
) -> bool {
    KEY_FOCUS.menu_would_raise(pid, window_id, || match windows {
        Some(windows) => stacked(windows.get_or_capture()),
        None => WindowServer.stack(),
    })
}

struct WindowServer;

impl KeyFocusNative for WindowServer {
    fn available(&self) -> bool {
        std::env::var_os("CUA_DRIVER_DISABLE_KEY_FOCUS_GUARD").is_none()
            && skylight::key_focus_theft_available()
    }

    fn observe(&self) {
        crate::focus_steal::observe();
    }

    fn listen(&self, pid: i32) -> bool {
        tap(pid)
    }

    /// `NSWorkspace` learns of an activation once the process's run loop
    /// handled the notice, which can take about a second in the daemon.
    fn frontmost(&self) -> Option<i32> {
        crate::apps::frontmost_pid()
    }

    fn front_process(&self) -> Option<i32> {
        skylight::front_process_pid()
    }

    fn key_holder(&self) -> Option<i32> {
        skylight::key_focus_pid()
    }

    fn key_window(&self, pid: i32) -> Option<u32> {
        skylight::key_window_of_pid(pid)
    }

    /// Without the Space queries of `visible_windows`: this runs while a raise
    /// is on screen, so it has to be quick. On-screen windows only: the
    /// all-windows list did not show a Chromium raise.
    fn stack(&self) -> WindowStack {
        stacked(&crate::windows::on_screen_descriptions())
    }

    fn menu_shown(&self, pid: i32) -> bool {
        /// CGWindowLevel of popup menus (`kCGPopUpMenuWindowLevel`).
        const POPUP_MENU_LAYER: i32 = 101;
        // A menu is above the layer-zero windows in the regular list.
        crate::windows::all_windows_any_layer()
            .iter()
            .any(|w| w.pid == pid && w.layer >= POPUP_MENU_LAYER && w.is_on_screen)
    }

    fn user_switched(&self) -> bool {
        crate::hid_activity::user_switched_recently()
    }

    /// The way the foreground tools front an exact window: a user-generated
    /// front request plus the make-key records.
    fn return_key(&self, pid: i32, window: u32) -> bool {
        skylight::return_key_to(pid, window)
    }

    /// Under cooperative activation the system may ignore the daemon's
    /// request.
    fn activate(&self, pid: i32, all_windows: bool) -> bool {
        let options = if all_windows {
            NSApplicationActivationOptions::NSApplicationActivateAllWindows
        } else {
            NSApplicationActivationOptions(0)
        };
        unsafe { NSRunningApplication::runningApplicationWithProcessIdentifier(pid) }
            .is_some_and(|app| unsafe { app.activateWithOptions(options) })
    }

    fn raise(&self, pid: i32) -> bool {
        crate::ax::bindings::raise_focused_window_of_pid(pid)
    }

    fn reordered(&self) {
        crate::cursor::overlay::request_repin();
    }

    fn steal(&self) -> Option<i32> {
        skylight::steal_key_focus()
    }

    fn release(&self, theft: i32) -> bool {
        skylight::release_key_focus(theft) == 0
    }
}

/// CGEvent type of the WindowServer focus notices an app receives.
const FOCUS_NOTICE_TYPE: u32 = 21;
/// Field holding the notice subtype.
const FIELD_SUBTYPE: u32 = 64;
/// Field holding the pid of the process that took key focus.
const FIELD_THIEF_PID: u32 = 73;
/// Subtype: "you lost key focus".
const SUBTYPE_LOST_KEY_FOCUS: i64 = 0x4000;

const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    fn CGEventTapCreateForPid(
        pid: i32,
        place: u32,
        options: u32,
        events_of_interest: u64,
        callback: extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
    fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFMachPortInvalidate(port: *mut c_void);
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
    fn CFRelease(cf: *const c_void);
    static kCFRunLoopDefaultMode: *const c_void;
}

/// Whether the event tells an app that it lost key focus.
fn is_key_focus_loss(event_type: u32, subtype: impl FnOnce() -> i64) -> bool {
    event_type == FOCUS_NOTICE_TYPE && subtype() == SUBTYPE_LOST_KEY_FOCUS
}

/// Maximum number of persistent per-PID event taps kept warm simultaneously.
const MAX_CACHED_TAPS: usize = 8;
/// Keep an idle tap parked (with `active = false`) this long after its last
/// guarded action so consecutive background actions reuse it without repeating
/// `CGEventTapCreateForPid`, while still releasing taps between tasks.
const TAP_IDLE_TTL: Duration = Duration::from_secs(120);
/// Bounded synchronous wait for a freshly spawned `CGEventTapCreateForPid`.
/// On an uncongested WindowServer creation finishes in a few milliseconds;
/// under contention the action proceeds without stalling for 2 s while the
/// background thread finishes registering the tap for subsequent actions.
const TAP_READY_WAIT: Duration = Duration::from_millis(50);
/// Cooldown before retrying `CGEventTapCreateForPid` after it returns null.
const TAP_RETRY_COOLDOWN: Duration = Duration::from_secs(10);

type ProcessStamp = (u64, u64);

struct TapFlags {
    /// True while a background action (or its tail) actively guards this PID.
    active: AtomicBool,
    /// True if WindowServer disabled the tap while it was parked idle.
    needs_reenable: AtomicBool,
    /// True once evicted or replaced by a newer process incarnation.
    retired: AtomicBool,
}

impl TapFlags {
    fn new() -> Self {
        Self {
            active: AtomicBool::new(true),
            needs_reenable: AtomicBool::new(false),
            retired: AtomicBool::new(false),
        }
    }
}

enum TapState {
    Starting {
        generation: u64,
        stamp: Option<ProcessStamp>,
    },
    Ready {
        generation: u64,
        reuse_seq: u64,
        stamp: Option<ProcessStamp>,
        port: usize,
        last_used: Instant,
        flags: Arc<TapFlags>,
    },
    Failed {
        stamp: Option<ProcessStamp>,
        failed_at: Instant,
    },
}

impl TapState {
    fn last_activity(&self, now: Instant) -> Instant {
        match self {
            Self::Ready { last_used, .. } => *last_used,
            Self::Failed { failed_at, .. } => *failed_at,
            Self::Starting { .. } => now,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum AcquireTap {
    /// Warm tap is ready for reuse (no `CGEventTapCreateForPid` needed).
    Reuse {
        generation: u64,
        port: usize,
        reenable: bool,
    },
    /// Caller should spawn a single run-loop thread for `(pid, generation)`.
    Spawn { generation: u64 },
    /// A creation attempt is already in flight (single-flight).
    InFlight,
    /// Recent creation failure is still inside [`TAP_RETRY_COOLDOWN`].
    Cooldown,
}

struct TapPool {
    next_generation: u64,
    entries: HashMap<i32, TapState>,
}

impl TapPool {
    fn new() -> Self {
        Self {
            next_generation: 0,
            entries: HashMap::new(),
        }
    }

    fn alloc_generation(&mut self) -> u64 {
        self.next_generation = self.next_generation.wrapping_add(1);
        self.next_generation
    }

    fn acquire(&mut self, pid: i32, stamp: Option<ProcessStamp>, now: Instant) -> AcquireTap {
        if let Some(entry) = self.entries.get_mut(&pid) {
            match entry {
                TapState::Ready {
                    generation,
                    reuse_seq,
                    stamp: entry_stamp,
                    port,
                    last_used,
                    flags,
                } if *entry_stamp == stamp && stamp.is_some() => {
                    *last_used = now;
                    *reuse_seq = reuse_seq.wrapping_add(1);
                    flags.active.store(true, Ordering::Release);
                    let reenable = flags.needs_reenable.swap(false, Ordering::AcqRel);
                    return AcquireTap::Reuse {
                        generation: *generation,
                        port: *port,
                        reenable,
                    };
                }
                TapState::Starting {
                    stamp: entry_stamp, ..
                } if *entry_stamp == stamp && stamp.is_some() => {
                    return AcquireTap::InFlight;
                }
                TapState::Failed {
                    stamp: entry_stamp,
                    failed_at,
                } if *entry_stamp == stamp
                    && now
                        .checked_duration_since(*failed_at)
                        .unwrap_or(Duration::ZERO)
                        < TAP_RETRY_COOLDOWN =>
                {
                    return AcquireTap::Cooldown;
                }
                TapState::Ready { flags, .. } => {
                    // Process was replaced (or stamp unreadable); retire old tap.
                    flags.active.store(false, Ordering::Release);
                    flags.retired.store(true, Ordering::Release);
                }
                TapState::Starting { .. } | TapState::Failed { .. } => {}
            }
            self.entries.remove(&pid);
        }

        if self.entries.len() >= MAX_CACHED_TAPS {
            if let Some((&evict_pid, _)) = self
                .entries
                .iter()
                .min_by_key(|(_, state)| state.last_activity(now))
            {
                if let Some(TapState::Ready { flags, .. }) = self.entries.remove(&evict_pid) {
                    flags.active.store(false, Ordering::Release);
                    flags.retired.store(true, Ordering::Release);
                }
            }
        }

        let generation = self.alloc_generation();
        self.entries
            .insert(pid, TapState::Starting { generation, stamp });
        AcquireTap::Spawn { generation }
    }

    /// Transition `Starting` -> `Ready` if `generation` is still current.
    /// Returns `None` if the slot was already superseded or evicted.
    fn mark_ready(
        &mut self,
        pid: i32,
        generation: u64,
        stamp: Option<ProcessStamp>,
        port: usize,
        now: Instant,
    ) -> Option<Arc<TapFlags>> {
        let matches = matches!(
            self.entries.get(&pid),
            Some(TapState::Starting { generation: g, .. }) if *g == generation
        );
        if !matches {
            return None;
        }
        let flags = Arc::new(TapFlags::new());
        self.entries.insert(
            pid,
            TapState::Ready {
                generation,
                reuse_seq: 0,
                stamp,
                port,
                last_used: now,
                flags: Arc::clone(&flags),
            },
        );
        Some(flags)
    }

    fn reuse_seq(&self, pid: i32, generation: u64) -> Option<u64> {
        match self.entries.get(&pid) {
            Some(TapState::Ready {
                generation: g,
                reuse_seq,
                ..
            }) if *g == generation => Some(*reuse_seq),
            _ => None,
        }
    }

    /// Re-assert `active = true` and advance `reuse_seq` after re-registering
    /// `port` in `KEY_FOCUS` so a concurrent `keep_listener` check cannot park
    /// a freshly reused tap.
    fn confirm_reused(&mut self, pid: i32, generation: u64, now: Instant) {
        if let Some(TapState::Ready {
            generation: g,
            reuse_seq,
            last_used,
            flags,
            ..
        }) = self.entries.get_mut(&pid)
        {
            if *g == generation && !flags.retired.load(Ordering::Acquire) {
                *last_used = now;
                *reuse_seq = reuse_seq.wrapping_add(1);
                flags.active.store(true, Ordering::Release);
            }
        }
    }

    fn mark_failed(
        &mut self,
        pid: i32,
        generation: u64,
        stamp: Option<ProcessStamp>,
        now: Instant,
    ) {
        let matches = matches!(
            self.entries.get(&pid),
            Some(TapState::Starting { generation: g, .. }) if *g == generation
        );
        if matches {
            self.entries.insert(
                pid,
                TapState::Failed {
                    stamp,
                    failed_at: now,
                },
            );
        }
    }

    /// Decide on the run-loop tick whether the tap stays alive (`true`) or
    /// should be torn down (`false`).
    fn keep_alive(
        &mut self,
        pid: i32,
        generation: u64,
        observed_seq: u64,
        wanted: bool,
        current_stamp: Option<ProcessStamp>,
        now: Instant,
    ) -> bool {
        let Some(TapState::Ready {
            generation: g,
            reuse_seq,
            stamp,
            last_used,
            flags,
            ..
        }) = self.entries.get_mut(&pid)
        else {
            return false;
        };
        if *g != generation || flags.retired.load(Ordering::Acquire) {
            return false;
        }
        if stamp.is_some() && current_stamp != *stamp {
            flags.active.store(false, Ordering::Release);
            self.entries.remove(&pid);
            return false;
        }
        if wanted || *reuse_seq != observed_seq {
            *last_used = now;
            flags.active.store(true, Ordering::Release);
            return true;
        }
        flags.active.store(false, Ordering::Release);
        let idle = now
            .checked_duration_since(*last_used)
            .unwrap_or(Duration::ZERO);
        if stamp.is_some() && idle < TAP_IDLE_TTL {
            return true;
        }
        self.entries.remove(&pid);
        false
    }

    fn remove_if_generation(&mut self, pid: i32, generation: u64) {
        let matches = match self.entries.get(&pid) {
            Some(TapState::Ready { generation: g, .. }) => *g == generation,
            Some(TapState::Starting { generation: g, .. }) => *g == generation,
            _ => false,
        };
        if matches {
            self.entries.remove(&pid);
        }
    }
}

fn tap_pool() -> &'static Mutex<TapPool> {
    static POOL: OnceLock<Mutex<TapPool>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(TapPool::new()))
}

fn lock_tap_pool() -> std::sync::MutexGuard<'static, TapPool> {
    tap_pool().lock().unwrap_or_else(|e| e.into_inner())
}

/// Look up whether `pid`'s pooled tap is currently active, and mark it
/// needing re-enable if it was disabled while parked idle.
fn handle_tap_disabled(pid: i32) -> Option<usize> {
    let guard = lock_tap_pool();
    if let Some(TapState::Ready { port, flags, .. }) = guard.entries.get(&pid) {
        if flags.active.load(Ordering::Acquire) {
            return Some(*port);
        }
        flags.needs_reenable.store(true, Ordering::Release);
    }
    None
}

fn tap_is_active(pid: i32) -> bool {
    let guard = lock_tap_pool();
    matches!(
        guard.entries.get(&pid),
        Some(TapState::Ready { flags, .. }) if flags.active.load(Ordering::Acquire)
    )
}

/// The tap on `tapped` (its `user_info`), the front app or a guarded target.
extern "C" fn on_notice(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    tapped: *mut c_void,
) -> *mut c_void {
    let tapped = tapped as isize as i32;
    if event_type == TAP_DISABLED_BY_TIMEOUT || event_type == TAP_DISABLED_BY_USER_INPUT {
        if let Some(port) = handle_tap_disabled(tapped) {
            unsafe { CGEventTapEnable(port as *mut c_void, true) };
        }
        return event;
    }
    if event.is_null() || event_type != FOCUS_NOTICE_TYPE || !tap_is_active(tapped) {
        return event;
    }
    let field = |field| unsafe { CGEventGetIntegerValueField(event, field) };
    if is_key_focus_loss(event_type, || field(FIELD_SUBTYPE))
        && KEY_FOCUS.lost(tapped, field(FIELD_THIEF_PID))
    {
        std::ptr::null_mut()
    } else {
        event
    }
}

/// Reuse a warm persistent event tap for `pid` when available, or start one
/// single-flight on a run-loop thread with a short bounded wait so WindowServer
/// contention never stalls an action for multiple seconds.
fn tap(pid: i32) -> bool {
    /// `kCFRunLoopRunFinished`: the tap's port died, with its process.
    const FINISHED: i32 = 1;
    let stamp = crate::ax::enablement::process_start_stamp(pid);
    let now = Instant::now();
    let generation = match lock_tap_pool().acquire(pid, stamp, now) {
        AcquireTap::Reuse {
            generation,
            port,
            reenable,
        } => {
            if reenable {
                unsafe { CGEventTapEnable(port as *mut c_void, true) };
            }
            KEY_FOCUS.add_listener(pid, port);
            lock_tap_pool().confirm_reused(pid, generation, Instant::now());
            return true;
        }
        AcquireTap::InFlight | AcquireTap::Cooldown => return false,
        AcquireTap::Spawn { generation } => generation,
    };

    let (ready, tapped) = std::sync::mpsc::sync_channel::<bool>(1);
    let spawned = std::thread::Builder::new()
        .name("cua-key-focus-guard".into())
        .spawn(move || unsafe {
            let mask = 1u64 << FOCUS_NOTICE_TYPE;
            // kCGHeadInsertEventTap = 0, kCGEventTapOptionDefault = 0.
            let port =
                CGEventTapCreateForPid(pid, 0, 0, mask, on_notice, pid as isize as *mut c_void);
            if port.is_null() {
                lock_tap_pool().mark_failed(pid, generation, stamp, Instant::now());
                let _ = ready.send(false);
                return;
            }
            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port, 0);
            if source.is_null() {
                lock_tap_pool().mark_failed(pid, generation, stamp, Instant::now());
                let _ = ready.send(false);
                CFMachPortInvalidate(port);
                CFRelease(port);
                return;
            }
            let Some(_flags) =
                lock_tap_pool().mark_ready(pid, generation, stamp, port as usize, Instant::now())
            else {
                // Superseded or evicted while `CGEventTapCreateForPid` was running.
                let _ = ready.send(false);
                CFRelease(source);
                CFMachPortInvalidate(port);
                CFRelease(port);
                return;
            };
            CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopDefaultMode);
            CGEventTapEnable(port, true);
            KEY_FOCUS.add_listener(pid, port as usize);
            let _ = ready.send(true);
            while CFRunLoopRunInMode(kCFRunLoopDefaultMode, 1.0, 0) != FINISHED {
                let Some(observed_seq) = lock_tap_pool().reuse_seq(pid, generation) else {
                    break;
                };
                let wanted = KEY_FOCUS.keep_listener(pid, port as usize);
                let stamp_for_check = if wanted {
                    stamp
                } else {
                    crate::ax::enablement::process_start_stamp(pid)
                };
                if !lock_tap_pool().keep_alive(
                    pid,
                    generation,
                    observed_seq,
                    wanted,
                    stamp_for_check,
                    Instant::now(),
                ) {
                    break;
                }
            }
            lock_tap_pool().remove_if_generation(pid, generation);
            KEY_FOCUS.remove_listener(port as usize);
            CFRelease(source);
            CFMachPortInvalidate(port);
            CFRelease(port);
        });
    if spawned.is_err() {
        lock_tap_pool().mark_failed(pid, generation, stamp, Instant::now());
        tracing::warn!(pid, "key-focus guard: failed to spawn event tap thread");
        return false;
    }
    match tapped.recv_timeout(TAP_READY_WAIT) {
        Ok(true) => true,
        Ok(false) => {
            tracing::warn!(pid, "key-focus guard: event tap unavailable");
            false
        }
        Err(_) => {
            tracing::debug!(
                pid,
                wait_ms = TAP_READY_WAIT.as_millis() as u64,
                "key-focus guard: event tap still initializing in background"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_key_focus_loss_reaches_the_guard() {
        assert!(is_key_focus_loss(21, || 0x4000));
        // "Key focus returned" and other subtypes are never touched.
        for subtype in [0x8000, 0x2000] {
            assert!(!is_key_focus_loss(21, || subtype));
        }
        // Other event types are never touched.
        for kind in [10, 13] {
            assert!(!is_key_focus_loss(kind, || 0x4000));
        }
    }

    fn desc(
        window_id: u32,
        pid: i32,
        layer: i32,
        size: f64,
        is_on_screen: bool,
    ) -> crate::windows::WindowDescription {
        crate::windows::WindowDescription {
            window_id,
            pid,
            app_name: String::new(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: size,
                height: size,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        }
    }

    #[test]
    fn description_ordering_matches_front_to_back_stacking() {
        // Front-to-back order (index 0 is frontmost).
        let raised = stacked(&[
            desc(1, 42, 0, 400.0, true),
            desc(2, 7, 0, 400.0, true),
            desc(3, 7, 0, 400.0, true),
        ]);
        assert!(raised.raised(42, 7));
        assert!(!raised.covered(42, 1));

        let below = stacked(&[desc(2, 7, 0, 400.0, true), desc(1, 42, 0, 400.0, true)]);
        assert!(!below.raised(42, 7));
        assert!(below.covered(42, 1));

        // Menus, 1x1 helpers, and off-screen windows do not count.
        let ignored = stacked(&[
            desc(9, 42, 101, 200.0, true),
            desc(8, 42, 0, 1.0, true),
            desc(7, 42, 0, 400.0, false),
            desc(4, 7, 25, 400.0, true),
            desc(5, 7, 0, 400.0, true),
            desc(6, 42, 0, 400.0, true),
        ]);
        assert!(!ignored.raised(42, 7));
        assert!(ignored.covered(42, 6));
        assert!(!ignored.covered(42, 99));
        assert!(!ignored.covered(42, 7), "off screen");
    }

    #[test]
    fn tap_pool_reuses_single_flights_evicts_and_invalidates_on_pid_reuse() {
        let mut pool = TapPool::new();
        let t0 = Instant::now();
        let stamp_a = Some((1000, 1));
        let stamp_b = Some((2000, 2));

        // First acquire spawns; concurrent acquire for same (pid, stamp) is InFlight.
        let gen1 = match pool.acquire(10, stamp_a, t0) {
            AcquireTap::Spawn { generation } => generation,
            other => panic!("expected Spawn, got {other:?}"),
        };
        assert_eq!(pool.acquire(10, stamp_a, t0), AcquireTap::InFlight);

        // Stale generation cannot mark ready; current generation transitions to Ready.
        assert!(pool.mark_ready(10, gen1 + 99, stamp_a, 0x1, t0).is_none());
        let flags1 = pool
            .mark_ready(10, gen1, stamp_a, 0x1111, t0)
            .expect("ready");
        assert!(flags1.active.load(Ordering::Acquire));

        // Subsequent acquire reuses without spawning.
        assert_eq!(
            pool.acquire(10, stamp_a, t0 + Duration::from_secs(5)),
            AcquireTap::Reuse {
                generation: gen1,
                port: 0x1111,
                reenable: false,
            }
        );

        // When no longer wanted, tap stays parked (active = false) inside TAP_IDLE_TTL.
        let seq = pool.reuse_seq(10, gen1).unwrap();
        assert!(pool.keep_alive(10, gen1, seq, false, stamp_a, t0 + Duration::from_secs(60)));
        assert!(!flags1.active.load(Ordering::Acquire));

        // Concurrent reuse (sequence mismatch) prevents keep_alive from clearing active.
        flags1.needs_reenable.store(true, Ordering::Release);
        assert_eq!(
            pool.acquire(10, stamp_a, t0 + Duration::from_secs(61)),
            AcquireTap::Reuse {
                generation: gen1,
                port: 0x1111,
                reenable: true,
            }
        );
        pool.confirm_reused(10, gen1, t0 + Duration::from_secs(61));
        assert!(pool.keep_alive(10, gen1, seq, false, stamp_a, t0 + Duration::from_secs(61)));
        assert!(flags1.active.load(Ordering::Acquire));

        // PID reuse (different start stamp) retires the old tap and spawns a new one.
        let gen2 = match pool.acquire(10, stamp_b, t0 + Duration::from_secs(62)) {
            AcquireTap::Spawn { generation } => generation,
            other => panic!("expected Spawn on PID reuse, got {other:?}"),
        };
        assert_ne!(gen2, gen1);
        assert!(flags1.retired.load(Ordering::Acquire));
        let flags2 = pool
            .mark_ready(10, gen2, stamp_b, 0x2222, t0 + Duration::from_secs(62))
            .expect("ready");

        // Idle past TAP_IDLE_TTL evicts the tap.
        let seq2 = pool.reuse_seq(10, gen2).unwrap();
        assert!(!pool.keep_alive(
            10,
            gen2,
            seq2,
            false,
            stamp_b,
            t0 + Duration::from_secs(62) + TAP_IDLE_TTL
        ));
        assert!(!flags2.active.load(Ordering::Acquire));

        // Failed creation enters cooldown for TAP_RETRY_COOLDOWN, then retries.
        let gen_fail = match pool.acquire(20, stamp_a, t0) {
            AcquireTap::Spawn { generation } => generation,
            other => panic!("expected Spawn, got {other:?}"),
        };
        pool.mark_failed(20, gen_fail, stamp_a, t0);
        assert_eq!(
            pool.acquire(20, stamp_a, t0 + Duration::from_secs(1)),
            AcquireTap::Cooldown
        );
        assert!(matches!(
            pool.acquire(20, stamp_a, t0 + TAP_RETRY_COOLDOWN),
            AcquireTap::Spawn { .. }
        ));

        // Bounded eviction at MAX_CACHED_TAPS retires the oldest entry.
        let mut bounded = TapPool::new();
        let mut oldest_flags = None;
        for i in 0..MAX_CACHED_TAPS {
            let pid = 100 + i as i32;
            let ts = t0 + Duration::from_secs(i as u64);
            let g = match bounded.acquire(pid, Some((1, i as u64)), ts) {
                AcquireTap::Spawn { generation } => generation,
                other => panic!("expected Spawn, got {other:?}"),
            };
            let f = bounded
                .mark_ready(pid, g, Some((1, i as u64)), i + 1, ts)
                .unwrap();
            if i == 0 {
                oldest_flags = Some(f);
            }
        }
        assert!(matches!(
            bounded.acquire(999, Some((1, 999)), t0 + Duration::from_secs(100)),
            AcquireTap::Spawn { .. }
        ));
        assert_eq!(bounded.entries.len(), MAX_CACHED_TAPS);
        assert!(!bounded.entries.contains_key(&100));
        assert!(oldest_flags.unwrap().retired.load(Ordering::Acquire));
    }
}
