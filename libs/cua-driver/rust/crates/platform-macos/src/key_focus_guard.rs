// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! WindowServer and AppKit under the key-focus guard
//! ([`crate::focus::key_focus::KeyFocus`]), which decides what a theft, a raise
//! or an activation means and what to do about it.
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

use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use crate::focus::key_focus::{KeyFocus, KeyFocusNative, StackedWindow, WindowStack};
use crate::input::skylight;
use crate::windows::{OnScreenWindows, WindowDescription};

pub const KEY_FOCUS: KeyFocus = KeyFocus::new(&WindowServer);

/// A front-to-back window list as the guard reads it.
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

/// Like [`menu_would_raise`], bounded by `deadline` and reusing `windows`.
/// Reads the frontmost process fresh (`frontmost_pid_fresh`) unless the caller
/// passes a freshly read `known_front`, so a delayed workspace notification can
/// never admit a popup key after the user switched to a covering app.
pub(crate) fn menu_would_raise_within(
    pid: i32,
    window_id: u32,
    known_front: Option<Option<i32>>,
    windows: &mut OnScreenWindows,
    deadline: Instant,
) -> crate::event_cache::Bounded<bool> {
    if Instant::now() >= deadline {
        return crate::event_cache::Bounded::TimedOut;
    }
    let front = known_front.unwrap_or_else(crate::apps::frontmost_pid_fresh);
    if front == Some(pid) {
        return crate::event_cache::Bounded::Ready(false);
    }
    let slice = match windows.get_or_capture_within(Some(deadline)) {
        crate::event_cache::Bounded::Ready(slice) => slice,
        crate::event_cache::Bounded::TimedOut => return crate::event_cache::Bounded::TimedOut,
    };
    crate::event_cache::Bounded::Ready(stacked(slice).covered(pid, window_id))
}

/// Evaluate whether `target` sits above `front` from a front-to-back slice of
/// on-screen windows at or above `anchor`. Returns `None` when `anchor` is no
/// longer an ordinary on-screen window of `front` so the caller falls back to a
/// full on-screen scan.
fn eval_raised_above_anchor(
    above: &[WindowDescription],
    target: i32,
    front: i32,
    anchor: u32,
) -> Option<(bool, u32)> {
    let stack = stacked(above);
    if !stack
        .0
        .iter()
        .any(|w| w.id == anchor && w.pid == front && w.ordinary)
    {
        return None;
    }
    let top_front = stack.top_ordinary_window(front)?;
    Some((stack.raised(target, front), top_front))
}

/// [`KeyFocus::protect_with_front_lazy`] backed by a request-scoped
/// [`OnScreenWindows`] cache so downstream focus checks reuse the same capture
/// only when `protect` actually needs to inspect stacking order.
pub(crate) fn protect_with_front_windows(
    pid: i32,
    known_front: Option<Option<i32>>,
    windows: &mut OnScreenWindows,
) -> Option<crate::focus::undo::OrderWatch> {
    KEY_FOCUS.protect_with_front_lazy(pid, known_front, || stacked(windows.get_or_capture()))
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
        crate::apps::frontmost_pid_fresh()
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

    fn raised_above(&self, target: i32, front: i32, front_anchor: &mut Option<u32>) -> bool {
        if let Some(anchor) = front_anchor.filter(|&id| id != 0) {
            if let Some(above) = crate::windows::on_screen_above_including(anchor) {
                if let Some((is_raised, top_front)) =
                    eval_raised_above_anchor(&above, target, front, anchor)
                {
                    *front_anchor = Some(top_front);
                    return is_raised;
                }
            }
        }
        let stack = self.stack();
        *front_anchor = stack.top_ordinary_window(front);
        stack.raised(target, front)
    }

    fn menu_shown(&self, pid: i32) -> bool {
        /// CGWindowLevel of popup menus (`kCGPopUpMenuWindowLevel`).
        const POPUP_MENU_LAYER: i32 = 101;
        // A menu is above the layer-zero windows in the regular list.
        crate::windows::on_screen_descriptions()
            .iter()
            .any(|w| w.pid == pid && w.layer >= POPUP_MENU_LAYER && w.is_on_screen)
    }

    fn user_switched(&self) -> bool {
        crate::hid_activity::user_switched_recently()
    }

    fn can_restore(&self, pid: i32, window: Option<u32>) -> bool {
        crate::focus_steal::can_restore(pid, window)
    }

    /// The way the foreground tools front an exact window: a user-generated
    /// front request plus the make-key records.
    fn return_key(&self, pid: i32, window: u32) -> bool {
        skylight::return_key_to(pid, window)
    }

    /// Under cooperative activation the system may ignore the daemon's
    /// request.
    fn activate(&self, pid: i32, all_windows: bool) -> bool {
        if !all_windows {
            return crate::apps::reactivate_app(pid);
        }
        let options = NSApplicationActivationOptions::NSApplicationActivateAllWindows;
        skylight::invalidate_primed_key_windows();
        let activated =
            unsafe { NSRunningApplication::runningApplicationWithProcessIdentifier(pid) }
                .is_some_and(|app| unsafe { app.activateWithOptions(options) });
        skylight::invalidate_primed_key_windows();
        crate::apps::invalidate_frontmost_pid_cache();
        activated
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
    fn CFRunLoopRemoveSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopSourceInvalidate(source: *mut c_void);
    fn CFRunLoopRunInMode(mode: *const c_void, seconds: f64, return_after_source: u8) -> i32;
    fn CFRetain(cf: *const c_void) -> *const c_void;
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

/// Owned, retained `CFMachPortRef` (`CFRetain` on clone, `CFRelease` on drop).
///
/// The owning run-loop thread calls [`Self::invalidate`] before exiting; any
/// concurrent caller holding a clone keeps the underlying `CFMachPort` object
/// alive across `CGEventTapEnable` so it can never dereference a freed port.
#[derive(Debug)]
struct RetainedMachPort(NonNull<c_void>);

// SAFETY: CoreFoundation reference-counts `CFMachPort` objects atomically, and
// `CGEventTapEnable` / `CFMachPortInvalidate` are thread-safe on a retained
// port reference.
unsafe impl Send for RetainedMachPort {}
unsafe impl Sync for RetainedMachPort {}

impl RetainedMachPort {
    /// Take ownership of a newly created (`+1`) `CFMachPortRef`.
    ///
    /// # Safety
    /// When non-null, `raw` must be a valid owned `CFMachPortRef` (`+1`).
    unsafe fn from_owned(raw: *mut c_void) -> Option<Self> {
        NonNull::new(raw).map(Self)
    }

    fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr()
    }

    fn invalidate(&self) {
        // SAFETY: `self.0` is a live retained `CFMachPortRef`.
        unsafe { CFMachPortInvalidate(self.0.as_ptr()) };
    }
}

impl Clone for RetainedMachPort {
    fn clone(&self) -> Self {
        // SAFETY: `self.0` is a live retained `CFMachPortRef`.
        unsafe { CFRetain(self.0.as_ptr().cast()) };
        Self(self.0)
    }
}

impl Drop for RetainedMachPort {
    fn drop(&mut self) {
        // SAFETY: Balances the `+1` from `from_owned` or `Clone::clone`.
        unsafe { CFRelease(self.0.as_ptr().cast()) };
    }
}

trait TapPort: Clone {
    fn id(&self) -> usize;
}

impl TapPort for RetainedMachPort {
    fn id(&self) -> usize {
        self.0.as_ptr() as usize
    }
}

#[derive(Debug)]
struct TapFlags {
    /// True while a background action (or its tail) actively guards this PID.
    active: AtomicBool,
    /// True if WindowServer disabled the tap while it was parked idle.
    needs_reenable: AtomicBool,
    /// True once evicted, expired, or replaced by a newer process incarnation.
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

    fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire) && !self.retired.load(Ordering::Acquire)
    }

    fn is_retired(&self) -> bool {
        self.retired.load(Ordering::Acquire)
    }

    fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
        self.active.store(false, Ordering::SeqCst);
    }

    /// Mark the tap active and return whether a prior disable notification
    /// arrived while parked idle. Uses `SeqCst` ordering paired with
    /// [`Self::handle_disabled`] (Dekker protocol) so a concurrent disable
    /// cannot be missed between parking and reactivation.
    fn activate_and_take_reenable(&self) -> bool {
        self.active.store(true, Ordering::SeqCst);
        self.needs_reenable.swap(false, Ordering::SeqCst)
    }

    /// Record a `TAP_DISABLED_*` callback for this tap and return `true` if
    /// the callback should re-enable its own port immediately.
    fn handle_disabled(&self) -> bool {
        if self.retired.load(Ordering::SeqCst) {
            return false;
        }
        self.needs_reenable.store(true, Ordering::SeqCst);
        if self.active.load(Ordering::SeqCst) && !self.retired.load(Ordering::SeqCst) {
            return self.needs_reenable.swap(false, Ordering::SeqCst);
        }
        false
    }
}

/// Per-tap callback context passed as `user_info` to `CGEventTapCreateForPid`
/// so `on_notice` never looks up another generation's port by `pid`.
///
/// Freed on the owning run-loop thread strictly after `CFRunLoopRunInMode`
/// returns, the source is removed and invalidated, and `CFMachPortInvalidate`
/// has completed.
struct TapContext {
    pid: i32,
    flags: Arc<TapFlags>,
    /// Populated on the run-loop thread immediately after
    /// `CGEventTapCreateForPid` succeeds and before attaching the source.
    port: OnceLock<RetainedMachPort>,
}

enum TapState<P> {
    Starting {
        generation: u64,
        stamp: Option<ProcessStamp>,
    },
    Ready {
        generation: u64,
        reuse_seq: u64,
        stamp: Option<ProcessStamp>,
        port: P,
        last_used: Instant,
        flags: Arc<TapFlags>,
    },
    Failed {
        stamp: Option<ProcessStamp>,
        failed_at: Instant,
    },
}

impl<P> TapState<P> {
    fn last_activity(&self, now: Instant) -> Instant {
        match self {
            Self::Ready { last_used, .. } => *last_used,
            Self::Failed { failed_at, .. } => *failed_at,
            Self::Starting { .. } => now,
        }
    }
}

#[derive(Debug)]
enum AcquireTap<P> {
    /// Warm tap is ready for reuse (no `CGEventTapCreateForPid` needed).
    Reuse {
        port: P,
        flags: Arc<TapFlags>,
        reenable: bool,
    },
    /// Caller should spawn a single run-loop thread for `(pid, generation)`.
    Spawn { generation: u64 },
    /// A creation attempt is already in flight (single-flight).
    InFlight,
    /// Recent creation failure is still inside [`TAP_RETRY_COOLDOWN`].
    Cooldown,
}

#[derive(Clone, Copy)]
struct TapKey {
    pid: i32,
    generation: u64,
}

struct TapPool<P = RetainedMachPort> {
    next_generation: u64,
    entries: HashMap<i32, TapState<P>>,
}

impl<P: TapPort> TapPool<P> {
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

    fn acquire(
        &mut self,
        pid: i32,
        stamp: Option<ProcessStamp>,
        now: Instant,
    ) -> (AcquireTap<P>, Option<P>) {
        let mut retired = None;
        if let Some(entry) = self.entries.get_mut(&pid) {
            match entry {
                TapState::Ready {
                    reuse_seq,
                    stamp: entry_stamp,
                    port,
                    last_used,
                    flags,
                    ..
                } if *entry_stamp == stamp && stamp.is_some() && !flags.is_retired() => {
                    *last_used = now;
                    *reuse_seq = reuse_seq.wrapping_add(1);
                    let reenable = flags.activate_and_take_reenable();
                    return (
                        AcquireTap::Reuse {
                            port: port.clone(),
                            flags: Arc::clone(flags),
                            reenable,
                        },
                        None,
                    );
                }
                TapState::Starting {
                    stamp: entry_stamp, ..
                } if *entry_stamp == stamp && stamp.is_some() => {
                    return (AcquireTap::InFlight, None);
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
                    return (AcquireTap::Cooldown, None);
                }
                TapState::Ready { .. } | TapState::Starting { .. } | TapState::Failed { .. } => {}
            }
            if let Some(TapState::Ready { flags, port, .. }) = self.entries.remove(&pid) {
                // Process was replaced (or stamp unreadable); retire old tap.
                flags.retire();
                retired = Some(port);
            }
        }

        if self.entries.len() >= MAX_CACHED_TAPS {
            if let Some((&evict_pid, _)) = self
                .entries
                .iter()
                .min_by_key(|(_, state)| state.last_activity(now))
            {
                if let Some(TapState::Ready { flags, port, .. }) = self.entries.remove(&evict_pid) {
                    flags.retire();
                    retired = Some(port);
                }
            }
        }

        let generation = self.alloc_generation();
        self.entries
            .insert(pid, TapState::Starting { generation, stamp });
        (AcquireTap::Spawn { generation }, retired)
    }

    /// Transition `Starting` -> `Ready` if `key.generation` is still current.
    /// Returns `false` if the slot was already superseded or evicted.
    fn mark_ready(
        &mut self,
        key: TapKey,
        stamp: Option<ProcessStamp>,
        port: P,
        flags: Arc<TapFlags>,
        now: Instant,
    ) -> bool {
        let matches = matches!(
            self.entries.get(&key.pid),
            Some(TapState::Starting { generation: g, .. }) if *g == key.generation
        );
        if !matches {
            return false;
        }
        self.entries.insert(
            key.pid,
            TapState::Ready {
                generation: key.generation,
                reuse_seq: 0,
                stamp,
                port,
                last_used: now,
                flags,
            },
        );
        true
    }

    fn reuse_seq(&self, key: TapKey) -> Option<u64> {
        match self.entries.get(&key.pid) {
            Some(TapState::Ready {
                generation: g,
                reuse_seq,
                flags,
                ..
            }) if *g == key.generation && !flags.is_retired() => Some(*reuse_seq),
            _ => None,
        }
    }

    fn mark_failed(&mut self, key: TapKey, stamp: Option<ProcessStamp>, now: Instant) {
        let matches = matches!(
            self.entries.get(&key.pid),
            Some(TapState::Starting { generation: g, .. }) if *g == key.generation
        );
        if matches {
            self.entries.insert(
                key.pid,
                TapState::Failed {
                    stamp,
                    failed_at: now,
                },
            );
        }
    }

    /// Decide on the run-loop tick whether the tap stays alive (`true`) or
    /// should be torn down (`false`, returning any removed retained port so the
    /// caller can drop it outside the mutex).
    fn keep_alive(
        &mut self,
        key: TapKey,
        observed_seq: u64,
        wanted: bool,
        current_stamp: Option<ProcessStamp>,
        now: Instant,
    ) -> (bool, Option<P>) {
        let Some(TapState::Ready {
            generation: g,
            reuse_seq,
            stamp,
            last_used,
            flags,
            ..
        }) = self.entries.get_mut(&key.pid)
        else {
            return (false, None);
        };
        if *g != key.generation || flags.is_retired() {
            return (false, None);
        }
        if stamp.is_some() && current_stamp != *stamp {
            flags.retire();
            let removed = match self.entries.remove(&key.pid) {
                Some(TapState::Ready { port, .. }) => Some(port),
                _ => None,
            };
            return (false, removed);
        }
        if wanted || *reuse_seq != observed_seq {
            *last_used = now;
            flags.active.store(true, Ordering::SeqCst);
            return (true, None);
        }
        flags.active.store(false, Ordering::SeqCst);
        let idle = now
            .checked_duration_since(*last_used)
            .unwrap_or(Duration::ZERO);
        if stamp.is_some() && idle < TAP_IDLE_TTL {
            return (true, None);
        }
        flags.retire();
        let removed = match self.entries.remove(&key.pid) {
            Some(TapState::Ready { port, .. }) => Some(port),
            _ => None,
        };
        (false, removed)
    }

    fn remove_if_generation(&mut self, key: TapKey) -> Option<P> {
        let matches = match self.entries.get(&key.pid) {
            Some(TapState::Ready { generation: g, .. }) => *g == key.generation,
            Some(TapState::Starting { generation: g, .. }) => *g == key.generation,
            _ => false,
        };
        if !matches {
            return None;
        }
        match self.entries.remove(&key.pid) {
            Some(TapState::Ready { flags, port, .. }) => {
                flags.retire();
                Some(port)
            }
            _ => None,
        }
    }
}

fn tap_pool() -> &'static Mutex<TapPool> {
    static POOL: OnceLock<Mutex<TapPool>> = OnceLock::new();
    POOL.get_or_init(|| Mutex::new(TapPool::new()))
}

fn lock_pool<P>(pool: &Mutex<TapPool<P>>) -> std::sync::MutexGuard<'_, TapPool<P>> {
    pool.lock().unwrap_or_else(|e| e.into_inner())
}

fn lock_tap_pool() -> std::sync::MutexGuard<'static, TapPool> {
    lock_pool(tap_pool())
}

/// Acquire a pooled tap and synchronize `KEY_FOCUS` listener registration while
/// still holding `TapPool` (strictly acyclic lock order `TapPool -> FocusState`,
/// since `FocusState` never locks `TapPool`). Any evicted or replaced retained
/// port is dropped after releasing `TapPool`.
fn acquire_with_listener<P: TapPort>(
    pool: &Mutex<TapPool<P>>,
    pid: i32,
    stamp: Option<ProcessStamp>,
    now: Instant,
    add_listener: impl FnOnce(i32, usize),
    remove_listener: impl FnOnce(usize),
) -> AcquireTap<P> {
    let (action, retired) = {
        let mut guard = lock_pool(pool);
        let (action, retired) = guard.acquire(pid, stamp, now);
        if let Some(ref old_port) = retired {
            remove_listener(old_port.id());
        }
        if let AcquireTap::Reuse { ref port, .. } = action {
            add_listener(pid, port.id());
        }
        (action, retired)
    };
    drop(retired);
    action
}

fn retire_with_listener<P: TapPort>(
    pool: &Mutex<TapPool<P>>,
    key: TapKey,
    port_id: usize,
    flags: &TapFlags,
    remove_listener: impl FnOnce(usize),
) {
    flags.retire();
    let removed = {
        let mut guard = lock_pool(pool);
        let removed = guard.remove_if_generation(key);
        remove_listener(port_id);
        removed
    };
    drop(removed);
}

/// The tap callback whose `user_info` points to its own [`TapContext`].
extern "C" fn on_notice(
    _proxy: *mut c_void,
    event_type: u32,
    event: *mut c_void,
    user_info: *mut c_void,
) -> *mut c_void {
    if user_info.is_null() {
        return event;
    }
    // SAFETY: `user_info` is the heap-allocated `TapContext` created for this
    // tap and kept alive until after its run loop exits, its source is removed
    // and invalidated, and `CFMachPortInvalidate` finishes.
    let ctx = unsafe { &*(user_info as *const TapContext) };
    if event_type == TAP_DISABLED_BY_TIMEOUT || event_type == TAP_DISABLED_BY_USER_INPUT {
        if ctx.flags.handle_disabled() {
            if let Some(port) = ctx.port.get() {
                unsafe { CGEventTapEnable(port.as_ptr(), true) };
            }
        }
        return event;
    }
    if event.is_null() || event_type != FOCUS_NOTICE_TYPE || !ctx.flags.is_active() {
        return event;
    }
    let field = |field| unsafe { CGEventGetIntegerValueField(event, field) };
    if is_key_focus_loss(event_type, || field(FIELD_SUBTYPE))
        && KEY_FOCUS.lost(ctx.pid, field(FIELD_THIEF_PID))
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
    let generation = match acquire_with_listener(
        tap_pool(),
        pid,
        stamp,
        now,
        |p, id| KEY_FOCUS.add_listener(p, id),
        |id| KEY_FOCUS.remove_listener(id),
    ) {
        AcquireTap::Reuse {
            port,
            flags,
            reenable,
        } => {
            if reenable && !flags.is_retired() {
                // `port` is a retained clone, so even concurrent invalidation
                // and pool eviction cannot free the `CFMachPort` during this call.
                unsafe { CGEventTapEnable(port.as_ptr(), true) };
            }
            return true;
        }
        AcquireTap::InFlight | AcquireTap::Cooldown => return false,
        AcquireTap::Spawn { generation } => generation,
    };
    let key = TapKey { pid, generation };

    let (ready, tapped) = std::sync::mpsc::sync_channel::<bool>(1);
    let spawned = std::thread::Builder::new()
        .name("cua-key-focus-guard".into())
        .spawn(move || unsafe {
            let flags = Arc::new(TapFlags::new());
            let ctx = Box::into_raw(Box::new(TapContext {
                pid,
                flags: Arc::clone(&flags),
                port: OnceLock::new(),
            }));
            let mask = 1u64 << FOCUS_NOTICE_TYPE;
            // kCGHeadInsertEventTap = 0, kCGEventTapOptionDefault = 0.
            let raw_port = CGEventTapCreateForPid(pid, 0, 0, mask, on_notice, ctx.cast());
            let Some(port) = RetainedMachPort::from_owned(raw_port) else {
                flags.retire();
                lock_tap_pool().mark_failed(key, stamp, Instant::now());
                let _ = ready.send(false);
                drop(Box::from_raw(ctx));
                return;
            };
            let _ = (&*ctx).port.set(port.clone());
            let source = CFMachPortCreateRunLoopSource(std::ptr::null(), port.as_ptr(), 0);
            if source.is_null() {
                flags.retire();
                lock_tap_pool().mark_failed(key, stamp, Instant::now());
                let _ = ready.send(false);
                port.invalidate();
                drop(Box::from_raw(ctx));
                return;
            }
            let run_loop = CFRunLoopGetCurrent();
            CFRunLoopAddSource(run_loop, source, kCFRunLoopDefaultMode);
            CGEventTapEnable(port.as_ptr(), true);
            let registered = {
                let mut pool = lock_tap_pool();
                if pool.mark_ready(key, stamp, port.clone(), Arc::clone(&flags), Instant::now()) {
                    KEY_FOCUS.add_listener(pid, port.id());
                    true
                } else {
                    false
                }
            };
            if !registered {
                // Superseded or evicted while `CGEventTapCreateForPid` was running.
                flags.retire();
                let _ = ready.send(false);
                CFRunLoopRemoveSource(run_loop, source, kCFRunLoopDefaultMode);
                CFRunLoopSourceInvalidate(source);
                port.invalidate();
                CFRelease(source);
                drop(Box::from_raw(ctx));
                return;
            }
            let _ = ready.send(true);
            while CFRunLoopRunInMode(kCFRunLoopDefaultMode, 1.0, 0) != FINISHED {
                let Some(observed_seq) = lock_tap_pool().reuse_seq(key) else {
                    break;
                };
                let wanted = KEY_FOCUS.keep_listener(pid, port.id());
                let stamp_for_check = if wanted {
                    stamp
                } else {
                    crate::ax::enablement::process_start_stamp(pid)
                };
                let (stay, removed) = {
                    let mut pool = lock_tap_pool();
                    let (keep, removed) =
                        pool.keep_alive(key, observed_seq, wanted, stamp_for_check, Instant::now());
                    if !keep {
                        KEY_FOCUS.remove_listener(port.id());
                    }
                    (keep, removed)
                };
                drop(removed);
                if !stay {
                    break;
                }
            }
            retire_with_listener(tap_pool(), key, port.id(), &flags, |id| {
                KEY_FOCUS.remove_listener(id);
            });
            CFRunLoopRemoveSource(run_loop, source, kCFRunLoopDefaultMode);
            CFRunLoopSourceInvalidate(source);
            port.invalidate();
            CFRelease(source);
            drop(Box::from_raw(ctx));
        });
    if spawned.is_err() {
        lock_tap_pool().mark_failed(key, stamp, Instant::now());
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

    #[derive(Debug)]
    struct FakePort {
        id: usize,
        refs: Arc<std::sync::atomic::AtomicUsize>,
    }

    impl FakePort {
        fn new(id: usize) -> Self {
            Self {
                id,
                refs: Arc::new(std::sync::atomic::AtomicUsize::new(1)),
            }
        }

        fn ref_count(&self) -> usize {
            self.refs.load(Ordering::Acquire)
        }
    }

    impl Clone for FakePort {
        fn clone(&self) -> Self {
            let prev = self.refs.fetch_add(1, Ordering::AcqRel);
            assert!(prev > 0, "cloned a freed port {}", self.id);
            Self {
                id: self.id,
                refs: Arc::clone(&self.refs),
            }
        }
    }

    impl Drop for FakePort {
        fn drop(&mut self) {
            let prev = self.refs.fetch_sub(1, Ordering::AcqRel);
            assert!(prev > 0, "double-freed port {}", self.id);
        }
    }

    impl TapPort for FakePort {
        fn id(&self) -> usize {
            assert!(self.ref_count() > 0, "used a freed port {}", self.id);
            self.id
        }
    }

    #[test]
    fn tap_pool_reuses_single_flights_evicts_and_invalidates_on_pid_reuse() {
        let mut pool: TapPool<FakePort> = TapPool::new();
        let t0 = Instant::now();
        let stamp_a = Some((1000, 1));
        let stamp_b = Some((2000, 2));

        // First acquire spawns; concurrent acquire for same (pid, stamp) is InFlight.
        let (action, retired) = pool.acquire(10, stamp_a, t0);
        assert!(retired.is_none());
        let gen1 = match action {
            AcquireTap::Spawn { generation } => generation,
            other => panic!("expected Spawn, got {other:?}"),
        };
        let key1 = TapKey {
            pid: 10,
            generation: gen1,
        };
        assert!(matches!(
            pool.acquire(10, stamp_a, t0).0,
            AcquireTap::InFlight
        ));

        // Stale generation cannot mark ready; current generation transitions to Ready.
        let stale_flags = Arc::new(TapFlags::new());
        assert!(!pool.mark_ready(
            TapKey {
                pid: 10,
                generation: gen1 + 99,
            },
            stamp_a,
            FakePort::new(0x1),
            stale_flags,
            t0,
        ));
        let flags1 = Arc::new(TapFlags::new());
        let port1 = FakePort::new(0x1111);
        assert!(pool.mark_ready(key1, stamp_a, port1.clone(), Arc::clone(&flags1), t0));
        assert!(flags1.is_active());
        assert_eq!(port1.ref_count(), 2);

        // Subsequent acquire returns a retained clone without spawning.
        match pool.acquire(10, stamp_a, t0 + Duration::from_secs(5)).0 {
            AcquireTap::Reuse {
                port,
                flags,
                reenable,
            } => {
                assert_eq!(port.id(), 0x1111);
                assert!(Arc::ptr_eq(&flags, &flags1));
                assert!(!reenable);
                assert_eq!(port1.ref_count(), 3);
            }
            other => panic!("expected Reuse, got {other:?}"),
        }
        assert_eq!(port1.ref_count(), 2);

        // When no longer wanted, tap stays parked (active = false) inside TAP_IDLE_TTL.
        let seq = pool.reuse_seq(key1).unwrap();
        let (keep, removed) =
            pool.keep_alive(key1, seq, false, stamp_a, t0 + Duration::from_secs(60));
        assert!(keep);
        assert!(removed.is_none());
        assert!(!flags1.is_active());

        // Disable notification while parked marks needs_reenable and does not
        // re-enable immediately; next acquire returns reenable = true.
        assert!(!flags1.handle_disabled());
        match pool.acquire(10, stamp_a, t0 + Duration::from_secs(61)).0 {
            AcquireTap::Reuse { port, reenable, .. } => {
                assert_eq!(port.id(), 0x1111);
                assert!(reenable);
            }
            other => panic!("expected Reuse with reenable, got {other:?}"),
        }
        // While active, handle_disabled returns true immediately once.
        assert!(flags1.handle_disabled());
        // Concurrent reuse (sequence mismatch) prevents keep_alive from clearing active.
        assert!(
            pool.keep_alive(key1, seq, false, stamp_a, t0 + Duration::from_secs(61))
                .0
        );
        assert!(flags1.is_active());

        // PID reuse (different start stamp) retires and returns the old retained port.
        let (action2, retired1) = pool.acquire(10, stamp_b, t0 + Duration::from_secs(62));
        let gen2 = match action2 {
            AcquireTap::Spawn { generation } => generation,
            other => panic!("expected Spawn on PID reuse, got {other:?}"),
        };
        assert_eq!(retired1.as_ref().map(TapPort::id), Some(0x1111));
        assert_ne!(gen2, gen1);
        assert!(flags1.is_retired());
        // Retired tap's handle_disabled never triggers re-enable.
        assert!(!flags1.handle_disabled());
        drop(retired1);
        assert_eq!(port1.ref_count(), 1);

        let key2 = TapKey {
            pid: 10,
            generation: gen2,
        };
        let flags2 = Arc::new(TapFlags::new());
        let port2 = FakePort::new(0x2222);
        assert!(pool.mark_ready(
            key2,
            stamp_b,
            port2.clone(),
            Arc::clone(&flags2),
            t0 + Duration::from_secs(62),
        ));

        // Idle past TAP_IDLE_TTL evicts and retires the tap.
        let seq2 = pool.reuse_seq(key2).unwrap();
        let (keep2, removed2) = pool.keep_alive(
            key2,
            seq2,
            false,
            stamp_b,
            t0 + Duration::from_secs(62) + TAP_IDLE_TTL,
        );
        assert!(!keep2);
        assert_eq!(removed2.as_ref().map(TapPort::id), Some(0x2222));
        assert!(flags2.is_retired());
        assert!(!flags2.is_active());

        // Failed creation enters cooldown for TAP_RETRY_COOLDOWN, then retries.
        let gen_fail = match pool.acquire(20, stamp_a, t0).0 {
            AcquireTap::Spawn { generation } => generation,
            other => panic!("expected Spawn, got {other:?}"),
        };
        pool.mark_failed(
            TapKey {
                pid: 20,
                generation: gen_fail,
            },
            stamp_a,
            t0,
        );
        assert!(matches!(
            pool.acquire(20, stamp_a, t0 + Duration::from_secs(1)).0,
            AcquireTap::Cooldown
        ));
        assert!(matches!(
            pool.acquire(20, stamp_a, t0 + TAP_RETRY_COOLDOWN).0,
            AcquireTap::Spawn { .. }
        ));

        // Bounded eviction at MAX_CACHED_TAPS retires and returns the oldest entry.
        let mut bounded: TapPool<FakePort> = TapPool::new();
        let mut oldest_flags = None;
        for i in 0..MAX_CACHED_TAPS {
            let pid = 100 + i as i32;
            let ts = t0 + Duration::from_secs(i as u64);
            let g = match bounded.acquire(pid, Some((1, i as u64)), ts).0 {
                AcquireTap::Spawn { generation } => generation,
                other => panic!("expected Spawn, got {other:?}"),
            };
            let f = Arc::new(TapFlags::new());
            assert!(bounded.mark_ready(
                TapKey { pid, generation: g },
                Some((1, i as u64)),
                FakePort::new(i + 1),
                Arc::clone(&f),
                ts,
            ));
            if i == 0 {
                oldest_flags = Some(f);
            }
        }
        let (evict_action, evicted_port) =
            bounded.acquire(999, Some((1, 999)), t0 + Duration::from_secs(100));
        assert!(matches!(evict_action, AcquireTap::Spawn { .. }));
        assert_eq!(evicted_port.as_ref().map(TapPort::id), Some(1));
        assert_eq!(bounded.entries.len(), MAX_CACHED_TAPS);
        assert!(!bounded.entries.contains_key(&100));
        assert!(oldest_flags.unwrap().is_retired());
    }

    #[test]
    fn tap_pool_concurrent_reuse_vs_eviction_and_teardown_never_frees_early_or_leaks_listener() {
        let pool: Arc<Mutex<TapPool<FakePort>>> = Arc::new(Mutex::new(TapPool::new()));
        let listeners: Arc<Mutex<HashMap<i32, usize>>> = Arc::new(Mutex::new(HashMap::new()));
        let add = |listeners: &Mutex<HashMap<i32, usize>>, pid: i32, id: usize| {
            listeners.lock().unwrap().insert(pid, id);
        };
        let remove = |listeners: &Mutex<HashMap<i32, usize>>, id: usize| {
            listeners.lock().unwrap().retain(|_, live| *live != id);
        };

        let t0 = Instant::now();
        let stamp_a = Some((500, 1));
        let stamp_b = Some((600, 2));

        // 1. Retained clone from Reuse survives concurrent teardown & pool drop.
        let gen1 = match acquire_with_listener(
            &pool,
            42,
            stamp_a,
            t0,
            |p, id| add(&listeners, p, id),
            |id| remove(&listeners, id),
        ) {
            AcquireTap::Spawn { generation } => generation,
            other => panic!("expected Spawn, got {other:?}"),
        };
        let key1 = TapKey {
            pid: 42,
            generation: gen1,
        };
        let owner_port = FakePort::new(0xA001);
        let refs_handle = Arc::clone(&owner_port.refs);
        let flags1 = Arc::new(TapFlags::new());
        {
            let mut guard = lock_pool(&pool);
            assert!(guard.mark_ready(key1, stamp_a, owner_port.clone(), Arc::clone(&flags1), t0));
            add(&listeners, 42, owner_port.id());
        }
        flags1.active.store(false, Ordering::SeqCst);
        assert!(!flags1.handle_disabled());

        let (reused_port, reused_flags, reenable) = match acquire_with_listener(
            &pool,
            42,
            stamp_a,
            t0 + Duration::from_secs(1),
            |p, id| add(&listeners, p, id),
            |id| remove(&listeners, id),
        ) {
            AcquireTap::Reuse {
                port,
                flags,
                reenable,
            } => (port, flags, reenable),
            other => panic!("expected Reuse, got {other:?}"),
        };
        assert!(reenable);
        assert_eq!(refs_handle.load(Ordering::Acquire), 3);

        // Concurrent eviction + owner teardown run while caller still holds `reused_port`.
        let gen2 = match acquire_with_listener(
            &pool,
            42,
            stamp_b,
            t0 + Duration::from_secs(2),
            |p, id| add(&listeners, p, id),
            |id| remove(&listeners, id),
        ) {
            AcquireTap::Spawn { generation } => generation,
            other => panic!("expected Spawn on replacement, got {other:?}"),
        };
        assert!(listeners.lock().unwrap().is_empty());
        retire_with_listener(&pool, key1, owner_port.id(), &flags1, |id| {
            remove(&listeners, id);
        });
        drop(owner_port);
        // Caller's clone is still valid (refcount == 1) and sees retired == true.
        assert_eq!(refs_handle.load(Ordering::Acquire), 1);
        assert_eq!(reused_port.id(), 0xA001);
        assert!(reused_flags.is_retired());
        drop(reused_port);
        assert_eq!(refs_handle.load(Ordering::Acquire), 0);

        // Clean up gen2 slot.
        let key2 = TapKey {
            pid: 42,
            generation: gen2,
        };
        lock_pool(&pool).remove_if_generation(key2);

        // 2. Multi-threaded barrier race: acquire vs teardown over many rounds.
        for round in 0..200usize {
            let pid = 77;
            let stamp = Some((900, round as u64));
            let now = t0 + Duration::from_secs(round as u64);
            let gen = match acquire_with_listener(
                &pool,
                pid,
                stamp,
                now,
                |p, id| add(&listeners, p, id),
                |id| remove(&listeners, id),
            ) {
                AcquireTap::Spawn { generation } => generation,
                other => panic!("expected Spawn in round {round}, got {other:?}"),
            };
            let key = TapKey {
                pid,
                generation: gen,
            };
            let port_id = 0xB000 + round;
            let port = FakePort::new(port_id);
            let flags = Arc::new(TapFlags::new());
            {
                let mut guard = lock_pool(&pool);
                assert!(guard.mark_ready(key, stamp, port.clone(), Arc::clone(&flags), now));
                add(&listeners, pid, port_id);
            }

            let barrier = Arc::new(std::sync::Barrier::new(2));
            let p_reuse = Arc::clone(&pool);
            let l_reuse = Arc::clone(&listeners);
            let b_reuse = Arc::clone(&barrier);
            let reuser = std::thread::spawn(move || {
                b_reuse.wait();
                let res = acquire_with_listener(
                    &p_reuse,
                    pid,
                    stamp,
                    now + Duration::from_millis(1),
                    |p, id| {
                        l_reuse.lock().unwrap().insert(p, id);
                    },
                    |id| l_reuse.lock().unwrap().retain(|_, live| *live != id),
                );
                if let AcquireTap::Reuse {
                    port,
                    flags,
                    reenable,
                } = res
                {
                    if reenable && !flags.is_retired() {
                        assert_eq!(port.id(), port_id);
                    }
                    // Simulate calling CGEventTapEnable after releasing TapPool.
                    assert_eq!(port.id(), port_id);
                }
            });

            barrier.wait();
            retire_with_listener(&pool, key, port_id, &flags, |id| remove(&listeners, id));
            drop(port);
            reuser.join().unwrap();

            // After teardown completes, the dead port must NEVER remain registered.
            assert!(
                listeners.lock().unwrap().get(&pid) != Some(&port_id),
                "round {round}: stale dead listener {port_id:#x} leaked after teardown"
            );
            // Clean up any replacement Starting slot spawned if reuser arrived after teardown.
            let mut guard = lock_pool(&pool);
            if matches!(guard.entries.get(&pid), Some(TapState::Starting { .. })) {
                guard.entries.remove(&pid);
            }
        }
    }

    #[test]
    fn eval_raised_above_anchor_matches_full_stack_semantics() {
        let w =
            |id, pid, layer, size| crate::windows::fixture(id, pid, layer, [0.0, 0.0, size, size]);
        let off = |id, pid| WindowDescription {
            is_on_screen: false,
            ..w(id, pid, 0, 400.0)
        };
        // Anchor at top -> not raised, anchor preserved.
        assert_eq!(
            eval_raised_above_anchor(&[w(5, 10, 0, 400.0)], 20, 10, 5),
            Some((false, 5))
        );
        // Target ordinary window above anchor -> raised.
        assert_eq!(
            eval_raised_above_anchor(&[w(3, 20, 0, 400.0), w(5, 10, 0, 400.0)], 20, 10, 5),
            Some((true, 5))
        );
        // Non-ordinary (1x1 helper or higher layer) above anchor -> not raised.
        assert_eq!(
            eval_raised_above_anchor(
                &[w(3, 20, 0, 1.0), w(4, 20, 25, 400.0), w(5, 10, 0, 400.0)],
                20,
                10,
                5
            ),
            Some((false, 5))
        );
        // Newer front window above target above anchor -> not raised, updates anchor.
        assert_eq!(
            eval_raised_above_anchor(
                &[w(9, 10, 0, 400.0), w(3, 20, 0, 400.0), w(5, 10, 0, 400.0)],
                20,
                10,
                5
            ),
            Some((false, 9))
        );
        // Missing, off-screen, wrong-pid, or non-ordinary anchor -> None (fallback to full stack).
        assert_eq!(
            eval_raised_above_anchor(&[w(3, 20, 0, 400.0)], 20, 10, 5),
            None
        );
        assert_eq!(eval_raised_above_anchor(&[off(5, 10)], 20, 10, 5), None);
        assert_eq!(
            eval_raised_above_anchor(&[w(5, 99, 0, 400.0)], 20, 10, 5),
            None
        );
        assert_eq!(
            eval_raised_above_anchor(&[w(5, 10, 0, 1.0)], 20, 10, 5),
            None
        );
    }

    #[test]
    fn menu_would_raise_within_respects_deadline_known_front_and_cached_slice() {
        let now = Instant::now();
        let expired = now - Duration::from_millis(1);
        let future = now + Duration::from_secs(5);
        let mut empty = OnScreenWindows::default();
        assert!(matches!(
            menu_would_raise_within(20, 3, Some(Some(10)), &mut empty, expired),
            crate::event_cache::Bounded::TimedOut
        ));
        // Target is already frontmost -> Ready(false) without touching empty OnScreenWindows.
        assert!(matches!(
            menu_would_raise_within(20, 3, Some(Some(20)), &mut empty, future),
            crate::event_cache::Bounded::Ready(false)
        ));
        assert!(empty.as_deref().is_none());

        // Pre-populated slice showing window 5 of pid 10 above window 3 of pid 20 -> Ready(true).
        let mut covered = OnScreenWindows::from_captured(
            vec![
                crate::windows::fixture(5, 10, 0, [0.0, 0.0, 400.0, 300.0]),
                crate::windows::fixture(3, 20, 0, [0.0, 0.0, 400.0, 300.0]),
            ],
            (1, 1),
        );
        assert!(matches!(
            menu_would_raise_within(20, 3, Some(Some(10)), &mut covered, future),
            crate::event_cache::Bounded::Ready(true)
        ));
    }
}
