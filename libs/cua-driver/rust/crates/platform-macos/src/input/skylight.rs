// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! SkyLight SPI bridge.
//!
//! `SLEventPostToPid` goes through `SLEventPostToPSN` →
//! `CGSTickleActivityMonitor` → `SLSUpdateSystemActivityWithLocation` →
//! `IOHIDPostEvent`. The public `CGEventPostToPid` skips the activity-monitor
//! tickle, so Chromium/Catalyst targets don't accept those events as live input.
//!
//! Symbols are resolved at first use. When one is missing its function reports
//! failure, and event posts fall back to the public `CGEvent::post_to_pid`.

use crate::ax::bindings::main_thread_turn;
use crate::event_cache::EventCache;
use crate::events::{AxSignal, AxWait};
use crate::focus::front::Turn;
use crate::focus::held_app::ActivationLease;
use crate::key_focus_guard::KEY_FOCUS;
use core_graphics::geometry::CGPoint;
use cua_driver_core::{
    desktop_state::{desktop, Dispatch, Mode, Window, Worker, VALIDATE_LIMIT},
    os_backend::{Refusal, RefusalCode},
};
use libc::pid_t;
use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::ffi::{c_void, CStr};
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Once, OnceLock};
use std::time::{Duration, Instant};

type Psn = [u8; 8];
/// Opaque ProcessSerialNumber returned by [`activate_without_raise_with_psn`]
/// so the matching defocus record can skip re-querying WindowServer for the
/// same window's owner and PSN.
#[derive(Clone, Copy)]
pub(crate) struct WindowPsn(Psn);
/// A synthetic event record for a process's Carbon event queue.
type Record = [u8; 0xF8];

/// Look up a symbol after loading SkyLight, so `RTLD_DEFAULT` finds it.
fn find_sym(name: &CStr) -> Option<*mut c_void> {
    let path = c"/System/Library/PrivateFrameworks/SkyLight.framework/SkyLight";
    unsafe { libc::dlopen(path.as_ptr(), libc::RTLD_LAZY | libc::RTLD_GLOBAL) };
    let symbol = unsafe { libc::dlsym(libc::RTLD_DEFAULT, name.as_ptr()) };
    (!symbol.is_null()).then_some(symbol)
}

/// Accessors for private symbols, resolved once: `fn name(C signature) = first
/// name that exists`.
macro_rules! symbols {
    ($($(#[$doc:meta])* fn $name:ident($($arg:ty),*) $(-> $ret:ty)? = $($symbol:literal)|+;)*) => {$(
        $(#[$doc])*
        fn $name() -> Option<unsafe extern "C" fn($($arg),*) $(-> $ret)?> {
            type Fn = unsafe extern "C" fn($($arg),*) $(-> $ret)?;
            static SYMBOL: OnceLock<Option<Fn>> = OnceLock::new();
            *SYMBOL.get_or_init(|| {
                let found = [$($symbol),+].into_iter().find_map(find_sym)?;
                // SAFETY: the signature is the one the symbol is exported with.
                Some(unsafe { std::mem::transmute::<*mut c_void, Fn>(found) })
            })
        }
    )*};
}

symbols! {
    fn post_to_pid_fn(pid_t, *mut c_void) = c"SLEventPostToPid";
    fn set_window_loc_fn(*mut c_void, CGPoint) = c"CGEventSetWindowLocation";
    fn set_int_field_fn(*mut c_void, u32, i64) = c"SLEventSetIntegerValueField";
    fn connection_id_fn() -> u32 = c"CGSMainConnectionID";
    fn active_space_fn(u32) -> u64 = c"SLSGetActiveSpace" | c"CGSGetActiveSpace";
    /// `(cid, selector, window ids)`, a +1 array of Space ids.
    fn copy_spaces_for_windows_fn(u32, i32, *const c_void) -> *mut c_void
        = c"SLSCopySpacesForWindows" | c"CGSCopySpacesForWindows";
    /// `(cid)`, a +1 `CFArray` of per-display `CFDictionary` records describing
    /// each managed display's identifier, current Space, and Space list.
    fn copy_managed_display_spaces_fn(u32) -> *mut c_void
        = c"SLSCopyManagedDisplaySpaces" | c"CGSCopyManagedDisplaySpaces";
    /// `(cid, window)`, a +1 display identifier string.
    fn copy_managed_display_for_window_fn(u32, u32) -> *mut c_void
        = c"SLSCopyManagedDisplayForWindow" | c"CGSCopyManagedDisplayForWindow";
    fn managed_display_get_current_space_fn(u32, *const c_void) -> u64
        = c"SLSManagedDisplayGetCurrentSpace" | c"CGSManagedDisplayGetCurrentSpace";
    /// `(psn, window, options)`
    fn set_front_process_fn(*const Psn, u32, u32) -> i32 = c"SLPSSetFrontProcessWithOptions";
    fn window_owner_fn(u32, u32, *mut u32) -> i32 = c"SLSGetWindowOwner";
    fn connection_psn_fn(u32, *mut Psn) -> i32 = c"SLSGetConnectionPSN";
    /// WindowServer's mouse hit-test, behind
    /// `+[NSWindow windowNumberAtPoint:belowWindowWithWindowNumber:]`: `(cid,
    /// filter window, order op, 0, screen point, out window point, out window,
    /// out owner)`. Works off the main thread without `NSApp` and takes
    /// CoreGraphics global points.
    fn find_window_and_owner_fn(
        u32, u32, i32, u32, *const CGPoint, *mut CGPoint, *mut u32, *mut u32
    ) -> i32 = c"SLSFindWindowAndOwner" | c"CGSFindWindowAndOwner";
    /// Posts a [`Record`] into the target process's Carbon event queue.
    fn post_event_record_fn(*const Psn, *const Record) -> i32 = c"SLPSPostEventRecordTo";
    fn front_process_fn(*mut Psn) -> i32 = c"_SLPSGetFrontProcess";
    /// Deprecated but still resolves.
    fn process_for_pid_fn(pid_t, *mut Psn) -> i32 = c"GetProcessForPID";
    fn process_pid_fn(*const Psn, *mut pid_t) -> i32 = c"GetProcessPID";
    /// Both are out-parameters; the second receives a connection id.
    fn key_focus_process_fn(*mut Psn, *mut [u64; 2]) -> i32 = c"SLPSGetKeyFocusProcess";
    /// `(cid, options, out theft id)`
    fn steal_key_focus_fn(u32, u32, *mut i32) -> i32 = c"SLPSStealKeyFocusReturningID";
    fn release_key_focus_fn(i32) -> i32 = c"SLPSReleaseKeyFocusWithID";
    /// `(cid, windows, count, options)`, a +1 array of `CGImageRef`, one per
    /// captured window. Unlike ScreenCaptureKit and `screencapture -l`, it
    /// returns the content of a window that sits on another Space (CUA-1351);
    /// window switchers such as AltTab use it for the same reason. Read-only:
    /// it does not switch Spaces, order windows, or activate anything.
    fn hw_capture_window_list_fn(c_int, *mut u32, c_int, u32) -> *const c_void
        = c"SLSHWCaptureWindowList" | c"CGSHWCaptureWindowList";
    fn window_query_fn(u32, *const c_void, u32) -> *const c_void = c"SLSWindowQueryWindows";
    fn query_result_windows_fn(*const c_void) -> *const c_void
        = c"SLSWindowQueryResultCopyWindows";
    fn iterator_advance_fn(*const c_void) -> bool = c"SLSWindowIteratorAdvance";
    fn iterator_parent_id_fn(*const c_void) -> u32 = c"SLSWindowIteratorGetParentID";
    fn iterator_window_id_fn(*const c_void) -> u32 = c"SLSWindowIteratorGetWindowID";
}

/// How the exact window became the app's key window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyPrime {
    AlreadyKey,
    /// The in-app key-window records ([`post_window_key_records`]).
    KeyRecords,
    AxFocusedWindow,
}

/// Where an app's keyboard focus is, as Accessibility reports it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct KeyFocus {
    /// The app's `AXFocusedWindow`.
    pub window: Option<crate::ax::exact_target::AxWindowId>,
    /// The window holding the app's `AXFocusedUIElement`.
    pub element_window: Option<u32>,
}

impl KeyFocus {
    /// Keys posted to the app go to `target`. The focused window is the
    /// predictor: in every LibreOffice trial keys went to `AXFocusedWindow`
    /// (a sibling document or Find & Replace when the switch failed, the
    /// target when it held). The focused element is not used here: VCL keeps
    /// reporting a modeless dialog's field as focused after its document
    /// window has become key and is receiving the keys.
    fn routes_to(self, target: u32) -> bool {
        self.window.is_some_and(|window| window.is(target))
    }

    /// `target` is key with nothing left to prime. A focused window without
    /// any focused element is an app that has never been active: LibreOffice
    /// (CUA-1767) and Electron/WebKit web views drop or mis-route every key
    /// until the window is primed, so no toolkit is exempt.
    fn settled_on(self, target: u32) -> bool {
        self.routes_to(target) && self.element_window.is_some()
    }
}

/// Make `target` the app's key window and PROVE it before any key is posted.
///
/// `focus` re-reads the app's focus; `key_records` posts the in-app key-window
/// records and waits for them to settle; `ax_focus` writes `AXFocusedWindow`.
/// Each step is followed by a re-read, and keys may only be posted when it
/// shows `target` as the window keys route to. Returns `Err` otherwise:
/// refusing is safe, a key that lands in a sibling window (a Find & Replace
/// field, another document) is not.
pub fn prime_exact_window_key(
    target: u32,
    mut focus: impl FnMut() -> KeyFocus,
    mut key_records: impl FnMut() -> bool,
    mut ax_focus: impl FnMut() -> bool,
) -> Result<KeyPrime, String> {
    if focus().settled_on(target) {
        return Ok(KeyPrime::AlreadyKey);
    }
    // The records go out at most twice: WindowServer delivers them
    // asynchronously, and the second pass catches an app that was still
    // handling the first.
    for _ in 0..2 {
        if key_records() && focus().routes_to(target) {
            return Ok(KeyPrime::KeyRecords);
        }
    }
    if ax_focus() && focus().routes_to(target) {
        return Ok(KeyPrime::AxFocusedWindow);
    }
    let now = focus();
    Err(format!(
        "window {target} could not be confirmed as the app's key window (the app's focused \
         window is {:?}, its focused element is in window {:?}), so no keys were sent: they \
         could have gone to another window of the same app. Close the other window, or use \
         delivery_mode:\"foreground\"",
        now.window.map(|window| window.own),
        now.element_window
    ))
}

/// Holds an exact window as the app's key window; hands key back on drop
/// (with the same in-app records, so the app is never activated or raised).
pub struct WindowKeyScope {
    pid: pid_t,
    target: u32,
    previous: Option<u32>,
    /// The app's on-screen windows before priming, front to back.
    order_before: Vec<u32>,
    primed: KeyPrime,
    /// `true` when entering this scope dismissed a first-run blocker before
    /// retrying (even if the retry then observed `KeyPrime::AlreadyKey`).
    dismissed_blocker: bool,
    /// Held for apps that route keys only while AppKit-active (GTK 3); it
    /// drops after key is handed back.
    activation: Option<ActivationLease>,
}

impl WindowKeyScope {
    /// Keep `lease` for as long as this scope holds the window key.
    pub fn hold_activation(&mut self, lease: ActivationLease) {
        self.activation = Some(lease);
    }

    /// Whether this scope holds the app AppKit-active.
    pub fn has_activation(&self) -> bool {
        self.activation.is_some()
    }

    /// Whether entering this scope may have mutated focus or window state
    /// (posted key records, holds an AppKit activation lease, or dismissed a
    /// first-run blocker before retrying into `KeyPrime::AlreadyKey`).
    pub(crate) fn mutated_focus(&self) -> bool {
        self.posted_records() || self.has_activation() || self.dismissed_blocker
    }
}

/// Whether [`restore_target`] can possibly name a window other than `target`.
/// When `false`, [`WindowKeyScope::drop`] returns before querying
/// `app_window_order` (`CGWindowListCopyWindowInfo`).
fn has_restore_candidate(target: u32, previous: Option<u32>, order_before: &[u32]) -> bool {
    previous.is_some_and(|w| w != target) || order_before.iter().any(|&w| w != target)
}

/// The window key goes back to. Normally the previous key window. LibreOffice
/// hides a document's modeless dialog (Find & Replace) while another of its
/// documents is key, and re-shows it, raising its document, when that
/// document is key again. When the previous key window was such a dialog it
/// is gone now, so key goes to the frontmost window that was on screen
/// before: its document, which brings the dialog and the window order back.
fn restore_target(
    target: u32,
    previous: Option<u32>,
    order_before: &[u32],
    on_screen_now: &[u32],
) -> Option<u32> {
    let present = |w: &u32| *w != target && on_screen_now.contains(w);
    previous
        .filter(present)
        .or_else(|| order_before.iter().copied().find(present))
}

/// `pid`'s on-screen layer-0 windows, front to back.
fn app_window_order(pid: pid_t) -> Vec<u32> {
    app_window_order_in(&crate::windows::on_screen_descriptions(), pid)
}

fn app_window_order_in(windows: &[crate::windows::WindowDescription], pid: pid_t) -> Vec<u32> {
    windows
        .iter()
        .filter(|w| w.pid == pid && w.layer == 0 && w.is_on_screen)
        .map(|w| w.window_id)
        .collect()
}

impl WindowKeyScope {
    /// End the scope and leave `target` key, as a click on it would: no
    /// records are posted to hand key back.
    pub fn keep(mut self) {
        self.primed = KeyPrime::AlreadyKey;
    }

    /// Whether entering the scope posted key-window records to the app.
    pub fn posted_records(&self) -> bool {
        self.primed != KeyPrime::AlreadyKey
    }

    /// Whether dropping this scope may perform blocking WindowServer / AX work
    /// (querying `app_window_order` and restoring another window as key).
    pub(crate) fn needs_blocking_release(&self) -> bool {
        self.primed != KeyPrime::AlreadyKey
            && has_restore_candidate(self.target, self.previous, &self.order_before)
    }

    /// Release this scope off the Tokio async executor whenever a blocking
    /// restore is required. Returns inline without spawning when already key or
    /// when no restore candidate exists. `Drop` remains the synchronous fallback
    /// for cancellation and unwind.
    pub(crate) async fn release_async(self) {
        if self.needs_blocking_release() {
            let _ = cua_driver_core::desktop_state::spawn_blocking(move || drop(self)).await;
        }
    }
}

impl WindowKeyScope {
    fn restore_on_drop_with(
        &self,
        read_order: impl FnOnce() -> Vec<u32>,
        restore: impl FnOnce(KeyPrime, u32),
    ) {
        if self.primed == KeyPrime::AlreadyKey
            || !has_restore_candidate(self.target, self.previous, &self.order_before)
        {
            return;
        }
        let Some(previous) = restore_target(
            self.target,
            self.previous,
            &self.order_before,
            &read_order(),
        ) else {
            return;
        };
        restore(self.primed, previous);
    }
}

impl Drop for WindowKeyScope {
    fn drop(&mut self) {
        self.restore_on_drop_with(
            || app_window_order(self.pid),
            |primed, previous| match primed {
                KeyPrime::AlreadyKey => {}
                KeyPrime::KeyRecords => {
                    post_window_key_records(self.pid, Some(self.target), previous);
                }
                KeyPrime::AxFocusedWindow => {
                    set_app_focused_window(self.pid, previous);
                }
            },
        );
    }
}

fn set_app_focused_window(pid: pid_t, wid: u32) -> bool {
    use crate::ax::bindings::{listed_window, set_element_attr, Ax};
    invalidate_primed_key_windows_for_pid(pid);
    let ok = Ax::app(pid).is_some_and(|app| unsafe {
        listed_window(*app, wid)
            .is_some_and(|window| set_element_attr(*app, "AXFocusedWindow", &window) == 0)
    });
    invalidate_primed_key_windows_for_pid(pid);
    ok
}

/// Default capacity for the primed-once key-window set, matching
/// `ToolkitCache` and `ProcessMetadataCache`.
const MAX_PRIMED_KEY_WINDOWS: usize = 128;

/// Bounded safety TTL for primed key-window entries (matching
/// `FRONTMOST_PID_CACHE_TTL`), even when no invalidating event fires.
const PRIMED_KEY_WINDOWS_TTL: Duration = Duration::from_secs(10);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PrimedKeyEntry {
    start_stamp: crate::apps::ProcessStartStamp,
    observer_generation: u64,
    primed_at: Instant,
    last_used: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PrimeToken {
    generation: u64,
    observer_generation: u64,
    start_stamp: crate::apps::ProcessStartStamp,
}

/// Bounded LRU, TTL-capped, generation-fenced set of `(pid, start_stamp, wid)`
/// windows that have already been primed with [`post_window_key_records`] while
/// still actively observed with no deactivation, focused-window change,
/// workspace/Space switch, defocus record, or disconnect since priming.
///
/// Preserves `#10500` (a never-active Electron/WebKit/LibreOffice window with
/// `element_window == None` is still primed on its first key press) while
/// preventing a single-window page with no focusable control from re-running
/// the 120 ms settle + 400 ms wait + SkyLight records on every subsequent key.
struct PrimedKeyWindows {
    capacity: usize,
    ttl: Duration,
    generation: u64,
    clock: u64,
    entries: HashMap<(pid_t, u32), PrimedKeyEntry>,
}

impl PrimedKeyWindows {
    fn new() -> Self {
        Self::with_capacity_and_ttl(MAX_PRIMED_KEY_WINDOWS, PRIMED_KEY_WINDOWS_TTL)
    }

    #[cfg(test)]
    fn with_capacity(capacity: usize) -> Self {
        Self::with_capacity_and_ttl(capacity, PRIMED_KEY_WINDOWS_TTL)
    }

    fn with_capacity_and_ttl(capacity: usize, ttl: Duration) -> Self {
        Self {
            capacity,
            ttl,
            generation: 0,
            clock: 0,
            entries: HashMap::new(),
        }
    }

    fn generation(&self) -> u64 {
        self.generation
    }

    fn is_primed(
        &mut self,
        pid: pid_t,
        wid: u32,
        start_stamp: crate::apps::ProcessStartStamp,
        observer_generation: u64,
    ) -> bool {
        self.is_primed_at(pid, wid, start_stamp, observer_generation, Instant::now())
    }

    fn is_primed_at(
        &mut self,
        pid: pid_t,
        wid: u32,
        start_stamp: crate::apps::ProcessStartStamp,
        observer_generation: u64,
        now: Instant,
    ) -> bool {
        let key = (pid, wid);
        let Some(entry) = self.entries.get_mut(&key) else {
            return false;
        };
        let expired = now
            .checked_duration_since(entry.primed_at)
            .unwrap_or(Duration::ZERO)
            >= self.ttl;
        if entry.start_stamp != start_stamp
            || entry.observer_generation != observer_generation
            || expired
        {
            self.entries.remove(&key);
            return false;
        }
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        true
    }

    fn record(
        &mut self,
        pid: pid_t,
        wid: u32,
        start_stamp: crate::apps::ProcessStartStamp,
        observer_generation: u64,
        expected_generation: u64,
    ) -> bool {
        self.record_at(
            pid,
            wid,
            start_stamp,
            observer_generation,
            expected_generation,
            Instant::now(),
        )
    }

    fn record_at(
        &mut self,
        pid: pid_t,
        wid: u32,
        start_stamp: crate::apps::ProcessStartStamp,
        observer_generation: u64,
        expected_generation: u64,
        now: Instant,
    ) -> bool {
        if self.capacity == 0 || self.generation != expected_generation {
            return false;
        }
        let key = (pid, wid);
        if !self.entries.contains_key(&key) && self.entries.len() >= self.capacity {
            if let Some(&oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k)
            {
                self.entries.remove(&oldest_key);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            key,
            PrimedKeyEntry {
                start_stamp,
                observer_generation,
                primed_at: now,
                last_used: self.clock,
            },
        );
        true
    }

    fn invalidate_pid(&mut self, pid: pid_t) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.retain(|&(entry_pid, _), _| entry_pid != pid);
    }

    fn invalidate_all(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
    }
}

fn primed_key_windows() -> &'static Mutex<PrimedKeyWindows> {
    static CACHE: OnceLock<Mutex<PrimedKeyWindows>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PrimedKeyWindows::new()))
}

fn lock_primed_key_windows() -> std::sync::MutexGuard<'static, PrimedKeyWindows> {
    primed_key_windows()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

#[cfg(test)]
thread_local! {
    static THREAD_PRIMED_INVALIDATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Clear every primed key-window entry and advance the generation fence so
/// in-flight priming cannot record a stale window after a focus/workspace/space
/// transition or observer disconnect.
pub(crate) fn invalidate_primed_key_windows() {
    #[cfg(test)]
    THREAD_PRIMED_INVALIDATIONS.with(|c| c.set(c.get() + 1));
    crate::events::invalidate_focused_ui_element_epoch();
    lock_primed_key_windows().invalidate_all();
}

/// Clear every primed key-window entry belonging to `pid` and advance the
/// generation fence.
pub(crate) fn invalidate_primed_key_windows_for_pid(pid: pid_t) {
    #[cfg(test)]
    THREAD_PRIMED_INVALIDATIONS.with(|c| c.set(c.get() + 1));
    crate::events::invalidate_focused_ui_element_epoch();
    lock_primed_key_windows().invalidate_pid(pid);
}

#[cfg(test)]
pub(crate) fn thread_primed_invalidations_for_test() -> usize {
    THREAD_PRIMED_INVALIDATIONS.with(|c| c.get())
}

fn primed_observer_context_with(
    pid: pid_t,
    connected: bool,
    workspace_observer_ok: impl FnOnce() -> bool,
    active_space_observer_ok: impl FnOnce() -> bool,
    screen_lock_observer_ok: impl FnOnce() -> bool,
    primed_observer_gen: impl FnOnce(u32) -> Option<u64>,
    start_stamp: impl FnOnce(pid_t) -> Option<crate::apps::ProcessStartStamp>,
) -> Option<(u64, crate::apps::ProcessStartStamp)> {
    let pid_u32 = u32::try_from(pid).ok()?;
    if pid <= 0
        || !connected
        || !workspace_observer_ok()
        || !active_space_observer_ok()
        || !screen_lock_observer_ok()
    {
        return None;
    }
    let observer_generation = primed_observer_gen(pid_u32)?;
    let start_stamp = start_stamp(pid)?;
    Some((observer_generation, start_stamp))
}

fn primed_observer_context(pid: pid_t) -> Option<(u64, crate::apps::ProcessStartStamp)> {
    primed_observer_context_with(
        pid,
        desktop().snapshot().connected,
        crate::apps::ensure_frontmost_pid_observer,
        ensure_active_space_observer,
        crate::session::install_screen_lock_observer,
        crate::events::active_primed_observer_generation,
        crate::ax::enablement::process_start_stamp,
    )
}

fn is_window_already_primed(pid: pid_t, wid: u32) -> bool {
    let Some((observer_generation, start_stamp)) = primed_observer_context(pid) else {
        return false;
    };
    lock_primed_key_windows().is_primed(pid, wid, start_stamp, observer_generation)
}

fn capture_prime_token(pid: pid_t) -> Option<PrimeToken> {
    let (observer_generation, start_stamp) = primed_observer_context(pid)?;
    let generation = lock_primed_key_windows().generation();
    Some(PrimeToken {
        generation,
        observer_generation,
        start_stamp,
    })
}

fn record_primed_window(pid: pid_t, wid: u32, token: PrimeToken) {
    let Some((observer_generation, start_stamp)) = primed_observer_context(pid) else {
        return;
    };
    if observer_generation != token.observer_generation || start_stamp != token.start_stamp {
        return;
    }
    lock_primed_key_windows().record(pid, wid, start_stamp, observer_generation, token.generation);
}

/// Optional intra-request focus hints validated against a connected
/// `DesktopState` epoch immediately before entering [`enter_exact_window_key`].
#[derive(Default)]
pub(crate) struct KeyScopeEntryHints<'a> {
    pub(crate) focused_window: Option<crate::ax::exact_target::AxWindowId>,
    /// `Some(element_window)` when `AXFocusedUIElement` was just probed under
    /// the same connected `DesktopState` epoch (`Some(None)` means no focused
    /// element existed).
    pub(crate) focused_element_window: Option<Option<u32>>,
    /// Request-scoped, connected, epoch-validated `CGWindowListCopyWindowInfo`
    /// on-screen window list captured earlier in the same call, reused to skip
    /// `app_window_order` when it confirms `<= 1` layer-0 on-screen window for
    /// `pid` matching `target_wid`.
    pub(crate) on_screen: Option<&'a [crate::windows::WindowDescription]>,
    /// Whether the per-`(pid, start_stamp, wid)` primed-once set may be
    /// consulted and updated.
    pub(crate) allow_primed_cache: bool,
}

fn resolve_initial_key_focus(
    target_wid: u32,
    cached_window: Option<crate::ax::exact_target::AxWindowId>,
    cached_element_window: Option<Option<u32>>,
    read_window: impl FnOnce() -> Option<crate::ax::exact_target::AxWindowId>,
    read_element_window: impl FnOnce() -> Option<u32>,
) -> KeyFocus {
    let window = cached_window.or_else(read_window);
    // `settled_on(target_wid)` requires `window.is(target_wid)`. Skip probing
    // `AXFocusedUIElement` on the initial check when another (or no) window is
    // focused; any subsequent post-prime read still reads live.
    let element_window = if window.is_some_and(|w| w.is(target_wid)) {
        cached_element_window.unwrap_or_else(read_element_window)
    } else {
        None
    };
    KeyFocus {
        window,
        element_window,
    }
}

/// The app's focus as Accessibility reports it, reusing `cached_window` and
/// `cached_element_window` on the initial check when supplied by the caller.
fn key_focus_of_pid_with_cached(
    pid: pid_t,
    target_wid: u32,
    cached_window: Option<crate::ax::exact_target::AxWindowId>,
    cached_element_window: Option<Option<u32>>,
) -> KeyFocus {
    resolve_initial_key_focus(
        target_wid,
        cached_window,
        cached_element_window,
        || crate::ax::bindings::focused_window_id_of_pid(pid),
        || crate::ax::bindings::focused_element_window_id_of_pid(pid),
    )
}

/// The app's focus as Accessibility reports it.
fn key_focus_of_pid(pid: pid_t) -> KeyFocus {
    KeyFocus {
        window: crate::ax::bindings::focused_window_id_of_pid(pid),
        element_window: crate::ax::bindings::focused_element_window_id_of_pid(pid),
    }
}

fn resolve_order_before(
    pid: pid_t,
    target_wid: u32,
    previous: Option<u32>,
    on_screen: Option<&[crate::windows::WindowDescription]>,
    read_order: impl FnOnce() -> Vec<u32>,
) -> Vec<u32> {
    if previous.is_none_or(|prev| prev == target_wid) {
        if let Some(windows) = on_screen {
            let order = app_window_order_in(windows, pid);
            if order.len() <= 1 && order.iter().all(|&w| w == target_wid) {
                return order;
            }
        }
    }
    read_order()
}

fn ax_frontmost_of_pid(pid: pid_t) -> Option<bool> {
    let app = crate::ax::bindings::Ax::app(pid)?;
    unsafe { crate::ax::bindings::copy_bool_attr(*app, "AXFrontmost") }
}

fn prime_is_confirmed(settled: bool, read_ax_frontmost: impl FnOnce() -> Option<bool>) -> bool {
    settled || read_ax_frontmost() == Some(true)
}

/// Longest pause after a key-window record. The next record waits until the
/// app announced that it took this one: an app still handling the defocus can
/// drop the focus record. An app that announces nothing gets the whole pause
/// (measured on LibreOffice 26.8: about half the switches failed without one).
const KEY_RECORD_SETTLE: Duration = Duration::from_millis(120);

/// Wait until the app has handled the record whose effect `taken` was armed
/// for, at most [`KEY_RECORD_SETTLE`].
fn await_record_taken(pid: pid_t, taken: &AxWait) {
    if taken.arrived(KEY_RECORD_SETTLE) {
        // The notice goes out from inside the app's handler; let it finish.
        main_thread_turn(pid, KEY_RECORD_SETTLE);
    }
}

/// Move key status inside `pid` from `current` to `target` without activating
/// the app, raising a window or touching the pointer. Every record goes to
/// `pid` only; the user's front app receives nothing and keeps key focus.
///
/// Sequence, measured on LibreOffice (VCL) where each step alone is ignored:
/// 1. defocus record (0x0d, 0x8a=2) for the app's current key window, unless
///    that is already `target`;
/// 2. focus record (0x0d, 0x8a=1) for `target`;
/// 3. the make-key record pair (0x01/0x02) for `target`, as
///    [`make_exact_window_key`] sends after fronting, here without fronting.
///
/// Returns `true` when every record was posted. Whether the app acted on them
/// is for the caller to confirm.
pub fn post_window_key_records(pid: pid_t, current: Option<u32>, target: u32) -> bool {
    post_window_key_records_with_prime_token(pid, current, target, || None).0
}

fn post_window_key_records_with_prime_token(
    pid: pid_t,
    current: Option<u32>,
    target: u32,
    capture_token: impl FnOnce() -> Option<PrimeToken>,
) -> (bool, Option<PrimeToken>) {
    KEY_FOCUS.end_detached();
    invalidate_primed_key_windows_for_pid(pid);
    let token = capture_token();
    let Some(psn) = psn_of_window(target, pid) else {
        invalidate_primed_key_windows_for_pid(pid);
        crate::apps::invalidate_frontmost_pid_cache();
        return (false, None);
    };
    let mut ok = true;
    // Key-window notices of the defocus can still trail in after it, so then
    // only the activation itself shows that the focus record was taken.
    let mut focus_shown_by = ACTIVATION_SIGNALS;
    if let Some(current) = defocused(current, target) {
        let taken = AxWait::arm(pid, &[AxSignal::Deactivated]);
        ok &= post_records_to_psn(&psn, &[app_activation_record(current, false)]);
        await_record_taken(pid, &taken);
        focus_shown_by = &[AxSignal::Activated];
    }
    let taken = AxWait::arm(pid, focus_shown_by);
    ok &= post_records_to_psn(&psn, &[app_activation_record(target, true)]);
    await_record_taken(pid, &taken);
    let primed = ok && post_records_to_psn(&psn, &make_key_window_records(target));
    crate::apps::invalidate_frontmost_pid_cache();
    let valid_token = if primed {
        token.filter(|tok| lock_primed_key_windows().generation() == tok.generation)
    } else {
        None
    };
    if valid_token.is_none() {
        // Post failed, caller is not caching a prime (e.g. restore on drop), or
        // another invalidation raced while the records were in flight. Bump the
        // fence again after the SPI so no concurrent `capture_prime_token` can
        // commit a stale entry across the post.
        invalidate_primed_key_windows_for_pid(pid);
    }
    (primed, valid_token)
}

/// The window the key records defocus first: none when it is `target`, since a
/// Qt app that loses and regains key resets the focus to its default field.
fn defocused(current: Option<u32>, target: u32) -> Option<u32> {
    current.filter(|&c| c != target)
}

/// Wait until the app's focus has settled on `target`, for at most `budget`.
/// The make-key records are handled on the app's main thread, so the change
/// trails the post; a never-active LibreOffice shows it last, when a focused
/// element appears. The caller re-reads and decides.
fn await_key_focus(pid: pid_t, target: u32, budget: Duration) -> bool {
    desktop().confirm(Instant::now() + budget, || {
        key_focus_of_pid(pid).settled_on(target)
    })
}

/// Name the window that holds key focus in a refused-key message, so the next
/// call acts on it. A modal dialog or panel (LibreOffice's Tip of the Day,
/// Confirmation after File > Reload, Delete Contents) holds focus after an
/// earlier step; the agent otherwise only sees a bare window id and retries.
fn with_blocker_hint(message: String, blocker: Option<(u32, &str)>) -> String {
    let Some((id, title)) = blocker else {
        return message;
    };
    let name = if title.is_empty() {
        format!("an untitled window (window_id {id})")
    } else {
        format!("the window \"{title}\" (window_id {id})")
    };
    format!(
        "{message}. Focus is held by {name}, most likely an open dialog or panel: \
         get_window_state it, answer it (click its OK, Yes or Close button, or press_key \
         escape on that window_id), then repeat this call"
    )
}

/// Whether `title` names a window an app opens by itself on first start and
/// that nothing is waiting on: LibreOffice's Welcome wizard, GnuCash's Tip of
/// the Day. Escape cancels it. Other dialogs stay for the caller to answer: a
/// Delete Contents or Save prompt is a question about the caller's own work.
fn is_first_run_window_title(title: &str) -> bool {
    let title = title.trim().to_lowercase();
    title.starts_with("welcome to ") || title.contains("tip of the day")
}

/// The app's key window when it is a first-run window (see
/// [`is_first_run_window_title`]) other than `target_wid`, as `(window id)`.
fn first_run_blocker(pid: pid_t, target_wid: u32) -> Option<u32> {
    let own = key_focus_of_pid(pid).window?.own;
    if own == target_wid {
        return None;
    }
    let info = crate::windows::describe_window(own)?;
    (info.pid == pid && info.is_on_screen && is_first_run_window_title(&info.title)).then_some(own)
}

/// Close a first-run window that holds the app's key, so a key for another
/// window of the same app can be confirmed instead of refused. The window gets
/// the Escape key it already has focus for: no activation, no raise, no
/// pointer. Returns whether the window is gone.
fn dismiss_first_run_blocker(pid: pid_t, blocker: u32) -> bool {
    invalidate_primed_key_windows_for_pid(pid);
    if crate::input::keyboard::press_key(pid, "escape", &[]).is_err() {
        invalidate_primed_key_windows_for_pid(pid);
        return false;
    }
    let deadline = Instant::now() + Duration::from_millis(1500);
    let dismissed = desktop()
        .poll(deadline, Duration::from_millis(50), || {
            crate::windows::describe_window(blocker)
                .is_none_or(|info| !info.is_on_screen)
                .then_some(())
        })
        .is_some();
    invalidate_primed_key_windows_for_pid(pid);
    dismissed
}

/// Like [`enter_exact_window_key`], reusing epoch-validated intra-request hints
/// on the initial attempt only and consulting/updating the primed-once key
/// window set when `hints.allow_primed_cache` is `true`. Every subsequent read
/// (after posting key records, writing `AXFocusedWindow`, or dismissing a
/// first-run blocker) reads live.
fn enter_exact_window_key_retry_with(
    first: impl FnOnce() -> Result<WindowKeyScope, String>,
    dismiss_blocker: impl FnOnce() -> bool,
    retry: impl FnOnce() -> Result<WindowKeyScope, String>,
) -> Result<WindowKeyScope, String> {
    match first() {
        Err(_) if dismiss_blocker() => {
            let mut scope = retry()?;
            scope.dismissed_blocker = true;
            Ok(scope)
        }
        other => other,
    }
}

pub(crate) fn enter_exact_window_key_with_hints(
    pid: pid_t,
    target_wid: u32,
    hints: KeyScopeEntryHints<'_>,
) -> Result<WindowKeyScope, String> {
    enter_exact_window_key_retry_with(
        || enter_exact_window_key_once(pid, target_wid, hints),
        || first_run_blocker(pid, target_wid).is_some_and(|b| dismiss_first_run_blocker(pid, b)),
        || enter_exact_window_key_once(pid, target_wid, KeyScopeEntryHints::default()),
    )
}

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn enter_exact_window_key_with(
    pid: pid_t,
    target_wid: u32,
    read_focus: impl FnMut() -> KeyFocus,
    read_order: impl FnOnce() -> Vec<u32>,
    mut post_records_for: impl FnMut(Option<u32>) -> bool,
    ax_focus: impl FnMut() -> bool,
    describe_blocker: impl FnOnce(u32) -> String,
) -> Result<WindowKeyScope, String> {
    enter_exact_window_key_with_policy::<()>(
        pid,
        target_wid,
        None,
        || false,
        |_| {},
        read_focus,
        read_order,
        |previous| (post_records_for(previous), None),
        ax_focus,
        describe_blocker,
    )
}

#[allow(clippy::too_many_arguments)]
fn enter_exact_window_key_with_policy<T>(
    pid: pid_t,
    target_wid: u32,
    on_screen: Option<&[crate::windows::WindowDescription]>,
    is_already_primed: impl FnOnce() -> bool,
    record_primed: impl FnOnce(T),
    mut read_focus: impl FnMut() -> KeyFocus,
    read_order: impl FnOnce() -> Vec<u32>,
    mut post_records_for: impl FnMut(Option<u32>) -> (bool, Option<T>),
    ax_focus: impl FnMut() -> bool,
    describe_blocker: impl FnOnce(u32) -> String,
) -> Result<WindowKeyScope, String> {
    let before = read_focus();
    let previous = before.window.map(|window| window.own);
    // Check whether the target window is already settled (or was already primed
    // without an intervening deactivation/focus change/disconnect while still
    // the exact focused window) BEFORE querying `app_window_order`
    // (`CGWindowListCopyWindowInfo`), so steady-state windows perform zero
    // WindowServer IPCs on entry and drop.
    // Exclude sheets (`own != root`) even when directly targeted (`target_wid == own`).
    let is_exact_non_sheet = |window: crate::ax::exact_target::AxWindowId| {
        window.own == target_wid && window.own == window.root
    };
    let already_settled = before.settled_on(target_wid)
        || (before.window.is_some_and(is_exact_non_sheet) && is_already_primed());
    if already_settled {
        return Ok(WindowKeyScope {
            pid,
            target: target_wid,
            previous,
            order_before: Vec::new(),
            primed: KeyPrime::AlreadyKey,
            dismissed_blocker: false,
            activation: None,
        });
    }
    let order_before = resolve_order_before(pid, target_wid, previous, on_screen, read_order);
    let mut initial = Some(before);
    let mut last_focus: Option<KeyFocus> = None;
    let mut last_token: Option<T> = None;
    let primed = prime_exact_window_key(
        target_wid,
        || {
            let focus = initial.take().unwrap_or_else(&mut read_focus);
            last_focus = Some(focus);
            focus
        },
        || {
            let (ok, token) = post_records_for(previous);
            last_token = token;
            ok
        },
        ax_focus,
    )
    .map_err(|message| {
        let blocker = read_focus()
            .window
            .map(|window| window.own)
            .filter(|own| *own != target_wid)
            .map(|own| (own, describe_blocker(own)));
        with_blocker_hint(message, blocker.as_ref().map(|(id, t)| (*id, t.as_str())))
    })?;
    if primed == KeyPrime::KeyRecords
        && !has_restore_candidate(target_wid, previous, &order_before)
        && last_focus.is_some_and(|f| f.window.is_some_and(is_exact_non_sheet))
    {
        if let Some(token) = last_token.take() {
            record_primed(token);
        }
    }
    Ok(WindowKeyScope {
        pid,
        target: target_wid,
        previous,
        order_before,
        primed,
        dismissed_blocker: false,
        activation: None,
    })
}

fn enter_exact_window_key_once(
    pid: pid_t,
    target_wid: u32,
    hints: KeyScopeEntryHints<'_>,
) -> Result<WindowKeyScope, String> {
    let KeyScopeEntryHints {
        mut focused_window,
        mut focused_element_window,
        on_screen,
        allow_primed_cache,
    } = hints;
    let mut initial_read = true;
    enter_exact_window_key_with_policy(
        pid,
        target_wid,
        on_screen,
        || allow_primed_cache && is_window_already_primed(pid, target_wid),
        |token| {
            if allow_primed_cache {
                record_primed_window(pid, target_wid, token);
            }
        },
        || {
            if std::mem::take(&mut initial_read) {
                key_focus_of_pid_with_cached(
                    pid,
                    target_wid,
                    focused_window.take(),
                    focused_element_window.take(),
                )
            } else {
                key_focus_of_pid(pid)
            }
        },
        || app_window_order(pid),
        |previous| {
            let (ok, token) =
                post_window_key_records_with_prime_token(pid, previous, target_wid, || {
                    allow_primed_cache
                        .then(|| capture_prime_token(pid))
                        .flatten()
                });
            if ok {
                let settled = await_key_focus(pid, target_wid, Duration::from_millis(400));
                let confirmed =
                    token.is_some() && prime_is_confirmed(settled, || ax_frontmost_of_pid(pid));
                if !confirmed && token.is_some() {
                    invalidate_primed_key_windows_for_pid(pid);
                }
                (true, confirmed.then_some(token).flatten())
            } else {
                (false, None)
            }
        },
        || {
            let ok = set_app_focused_window(pid, target_wid);
            if ok {
                let _ = await_key_focus(pid, target_wid, Duration::from_millis(200));
            }
            ok
        },
        |own| {
            crate::windows::describe_window(own)
                .map(|info| info.title)
                .unwrap_or_default()
        },
    )
}

// ── WindowServer connection health (CUA-1777) ───────────────────────────────

/// `SLPSPostEventRecordTo` result for "invalid connection". The daemon gets it
/// when it runs as its own responsible process (a bare binary outside
/// CuaDriver.app, which relaunches itself disclaimed): the process has no
/// usable WindowServer connection for the target, so every no-raise focus
/// record is dropped.
pub const WINDOWSERVER_INVALID_CONNECTION: i32 = 1002;

static WINDOWSERVER_CONNECTION_INVALID: AtomicBool = AtomicBool::new(false);

/// Record the status of one `SLPSPostEventRecordTo` and report success. A
/// 1002 is remembered for the life of the process so tools and `health_report`
/// can fail loudly instead of continuing without the focus step.
pub(crate) fn note_post_status(status: i32) -> bool {
    if status == WINDOWSERVER_INVALID_CONNECTION {
        WINDOWSERVER_CONNECTION_INVALID.store(true, Ordering::Relaxed);
    }
    status == 0
}

/// True once any focus-record post returned the invalid-connection status.
pub fn windowserver_connection_invalid() -> bool {
    WINDOWSERVER_CONNECTION_INVALID.load(Ordering::Relaxed)
}

#[cfg(test)]
pub(crate) fn reset_windowserver_connection_invalid_for_test() {
    WINDOWSERVER_CONNECTION_INVALID.store(false, Ordering::Relaxed);
}

/// `true` when `SLEventPostToPid` resolved.
pub fn is_available() -> bool {
    post_to_pid_fn().is_some()
}

/// `true` when the focus-without-raise SPIs resolved, including either the
/// modern window-owner PSN lookup or the deprecated pid fallback.
pub fn is_focus_without_raise_available() -> bool {
    let has_psn_lookup = (connection_id_fn().is_some()
        && window_owner_fn().is_some()
        && connection_psn_fn().is_some())
        || process_for_pid_fn().is_some();
    front_process_fn().is_some() && has_psn_lookup && post_event_record_fn().is_some()
}

/// Post `event` (a raw `CGEventRef`) to `pid` via `SLEventPostToPid`. `false`
/// when the SPI is absent; the caller then uses `CGEvent::post_to_pid`.
pub(super) fn post_to_pid(pid: pid_t, event: *mut c_void) -> bool {
    post_to_pid_fn()
        .map(|post| unsafe { post(pid, event) })
        .is_some()
}

/// Stamp `(x, y)` as the event's window location via
/// `CGEventSetWindowLocation`; a real click carries its window-local point
/// there. Returns `true` when the SPI resolved.
pub(super) fn set_window_location(event: *mut c_void, x: f64, y: f64) -> bool {
    set_window_loc_fn()
        .map(|set| unsafe { set(event, CGPoint::new(x, y)) })
        .is_some()
}

/// Stamp `value` onto `event_ptr` at raw SkyLight field index `field` via
/// `SLEventSetIntegerValueField`. Returns `false` when SPI absent.
pub(super) fn set_integer_field(event: *mut c_void, field: u32, value: i64) -> bool {
    set_int_field_fn()
        .map(|set| unsafe { set(event, field, value) })
        .is_some()
}

/// Return the Skylight main connection ID for the current process.
pub fn main_connection_id() -> Option<u32> {
    connection_id_fn().map(|f| unsafe { f() })
}

fn find_window_order_op(below_window: u32) -> i32 {
    // kCGSOrderBelow (-1) searches strictly below `below_window`;
    // kCGSOrderAbove (1) with window 0 searches from the frontmost window.
    if below_window == 0 {
        1
    } else {
        -1
    }
}

/// Frontmost mouse-receiving window at CoreGraphics global point `(x, y)`
/// strictly below `below_window` (or from the front when `below_window == 0`),
/// skipping click-through windows.
///
/// Used when AppKit's public `windowNumberAtPoint:belowWindowWithWindowNumber:`
/// cannot run (for example `--no-overlay`, direct MCP, or SDK
/// embedders without `NSApp` or a pumped main queue). Returns `None` on
/// non-finite coordinates, missing SPI/connection, error status, or no hit.
pub(crate) fn window_at_point_below(x: f64, y: f64, below_window: u32) -> Option<u32> {
    if !x.is_finite() || !y.is_finite() {
        return None;
    }
    let cid = main_connection_id().filter(|&id| id != 0)?;
    let find = find_window_and_owner_fn()?;
    let screen_point = CGPoint::new(x, y);
    let mut window_point = CGPoint::new(0.0, 0.0);
    let mut out_window: u32 = 0;
    let mut out_owner: u32 = 0;
    // SAFETY: all pointers reference valid initialized stack locals matching
    // SkyLight's `SLSFindWindowAndOwner` ABI.
    let status = unsafe {
        find(
            cid,
            below_window,
            find_window_order_op(below_window),
            0,
            &screen_point,
            &mut window_point,
            &mut out_window,
            &mut out_owner,
        )
    };
    (status == 0 && out_window != 0).then_some(out_window)
}

/// WindowServer's parent window of `window_id`, when it has one.
///
/// A child window (`-[NSWindow addChildWindow:]`) is recorded with its parent
/// in WindowServer. Finder's inline rename field is such a window: a separate
/// small window whose AX element names only the application as its parent, so
/// WindowServer is the only place that links it back to its Finder window.
/// `None` means no parent (a top-level window) or the query is unavailable;
/// [`query_window_parent`] tells the two apart.
pub fn window_parent_id(window_id: u32) -> Option<u32> {
    query_window_parent(window_id).flatten()
}

/// [`window_parent_id`] for callers that must not read a failed query as "no
/// parent": `Some(None)` is a window WindowServer reports without a parent,
/// `None` means the query is unavailable or did not return the window.
pub(crate) fn query_window_parent(window_id: u32) -> Option<Option<u32>> {
    use core_foundation::{array::CFArray, base::TCFType, number::CFNumber};

    let cid = main_connection_id()?;
    let query_windows = window_query_fn()?;
    let copy_windows = query_result_windows_fn()?;
    let advance = iterator_advance_fn()?;
    let parent_of = iterator_parent_id_fn()?;
    let window_of = iterator_window_id_fn()?;

    let ids = CFArray::from_CFTypes(&[CFNumber::from(window_id as i64)]);
    unsafe {
        let query = query_windows(cid, ids.as_concrete_TypeRef() as *const c_void, 0);
        if query.is_null() {
            return None;
        }
        let iterator = copy_windows(query);
        core_foundation::base::CFRelease(query as _);
        if iterator.is_null() {
            return None;
        }
        let mut parent = None;
        while advance(iterator) {
            if window_of(iterator) == window_id {
                parent = Some(Some(parent_of(iterator)).filter(|id| *id != 0));
                break;
            }
        }
        core_foundation::base::CFRelease(iterator as _);
        parent
    }
}

fn nonzero_space_id(space_id: Option<u64>) -> Option<u64> {
    space_id.filter(|id| *id != 0)
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
struct ManagedDisplaySpaces {
    space_to_display_current_space: HashMap<u64, u64>,
    display_current_space: HashMap<String, u64>,
    /// True when at least one managed display was parsed and every display has
    /// exactly one Space (matching its active Space).
    all_displays_single_space: bool,
}

impl ManagedDisplaySpaces {
    fn sole_space_id(&self) -> Option<u64> {
        (self.all_displays_single_space && self.display_current_space.len() == 1)
            .then(|| self.display_current_space.values().next().copied())
            .flatten()
    }
}

/// Safety TTL for cached managed-display Space metadata while workspace Space,
/// session-activation, and display-reconfiguration observers are installed.
const MANAGED_SPACE_CACHE_TTL: Duration = Duration::from_secs(60);

/// The active Space and the Space map of the displays.
type ManagedSpaces = (Option<u64>, Arc<ManagedDisplaySpaces>);

static MANAGED_SPACES: EventCache<ManagedSpaces> = EventCache::new();

/// Invalidate the cached managed-display Space map immediately (called on
/// `NSWorkspaceActiveSpaceDidChangeNotification`, display reconfiguration, and
/// session activation).
pub(crate) fn invalidate_space_cache() {
    MANAGED_SPACES.invalidate();
    invalidate_primed_key_windows();
}

pub(crate) fn ensure_active_space_observer() -> bool {
    static INSTALLED: AtomicBool = AtomicBool::new(false);
    if INSTALLED.load(Ordering::Acquire) {
        return true;
    }
    if !crate::session::has_graphic_access() {
        return false;
    }
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        use objc2_app_kit::{NSWorkspace, NSWorkspaceActiveSpaceDidChangeNotification};
        use objc2_foundation::{NSNotification, NSOperationQueue, NSString};
        use std::ptr::NonNull;

        let queue = unsafe { NSOperationQueue::new() };
        unsafe { queue.setMaxConcurrentOperationCount(1) };
        let workspace_center = unsafe { NSWorkspace::sharedWorkspace().notificationCenter() };
        let session_active = NSString::from_str("NSWorkspaceSessionDidBecomeActiveNotification");
        let space_changed = unsafe { NSWorkspaceActiveSpaceDidChangeNotification };
        for name in [space_changed, &session_active] {
            let block = block2::RcBlock::new(|_note: NonNull<NSNotification>| {
                invalidate_space_cache();
            });
            std::mem::forget(unsafe {
                workspace_center.addObserverForName_object_queue_usingBlock(
                    Some(name),
                    None,
                    Some(&queue),
                    &block,
                )
            });
        }
        // Nothing is kept unless display changes are announced too.
        if crate::os::screen::watch_displays() {
            MANAGED_SPACES.observe();
            invalidate_primed_key_windows();
            INSTALLED.store(true, Ordering::Release);
        }
    });
    INSTALLED.load(Ordering::Acquire)
}

/// `fetch`, whose answer is not kept when it names no display.
fn managed_spaces(
    cache: &EventCache<ManagedSpaces>,
    fetch: impl FnOnce() -> (Option<u64>, ManagedDisplaySpaces),
) -> ManagedSpaces {
    let mut unmapped = ManagedSpaces::default();
    let mapped = cache.get(MANAGED_SPACE_CACHE_TTL, || {
        let (current, managed) = fetch();
        let read = (current, Arc::new(managed));
        if read.1.display_current_space.is_empty() {
            unmapped = read;
            return None;
        }
        Some(read)
    });
    mapped.unwrap_or(unmapped)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpaceLookup {
    SingleDisplay(u64),
    MultiDisplay,
    Unmapped,
}

fn parse_space_dict_id(
    dict: &core_foundation::dictionary::CFDictionary<*const c_void, *const c_void>,
    id64_key: *const c_void,
    managed_space_id_key: *const c_void,
    number_type: core_foundation::base::CFTypeID,
) -> Option<u64> {
    use core_foundation::{
        base::{CFGetTypeID, TCFType},
        number::CFNumber,
    };

    let value = dict
        .find(id64_key)
        .or_else(|| dict.find(managed_space_id_key))?;
    let value = *value;
    if value.is_null() || unsafe { CFGetTypeID(value) } != number_type {
        return None;
    }
    let number = unsafe { CFNumber::wrap_under_get_rule(value as _) };
    nonzero_space_id(u64::try_from(number.to_i64()?).ok())
}

/// Parse the `CFArray` returned by `SLSCopyManagedDisplaySpaces`.
///
/// Returns `None` if the value is null, not an array, or any display/Space
/// entry is missing required fields, has an unexpected CoreFoundation type, or
/// disagrees on a display's active Space. Callers then fail closed to per-window
/// `SLSCopyManagedDisplayForWindow` + `SLSManagedDisplayGetCurrentSpace`.
fn parse_managed_display_spaces(
    raw: core_foundation::base::CFTypeRef,
) -> Option<ManagedDisplaySpaces> {
    use core_foundation::{
        array::CFArray,
        base::{CFGetTypeID, CFTypeRef, TCFType},
        dictionary::CFDictionary,
        number::CFNumber,
        string::CFString,
    };

    let array_type = CFArray::<CFTypeRef>::type_id();
    let dict_type = CFDictionary::<*const c_void, *const c_void>::type_id();
    let string_type = CFString::type_id();
    let number_type = CFNumber::type_id();

    if raw.is_null() || unsafe { CFGetTypeID(raw) } != array_type {
        return None;
    }

    let displays: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_get_rule(raw as _) };
    let display_id_key = CFString::from_static_string("Display Identifier");
    let current_space_key = CFString::from_static_string("Current Space");
    let spaces_key = CFString::from_static_string("Spaces");
    let id64_key = CFString::from_static_string("id64");
    let managed_space_id_key = CFString::from_static_string("ManagedSpaceID");

    let display_id_ref = display_id_key.as_concrete_TypeRef() as *const c_void;
    let current_space_ref = current_space_key.as_concrete_TypeRef() as *const c_void;
    let spaces_ref = spaces_key.as_concrete_TypeRef() as *const c_void;
    let id64_ref = id64_key.as_concrete_TypeRef() as *const c_void;
    let managed_space_id_ref = managed_space_id_key.as_concrete_TypeRef() as *const c_void;

    let mut parsed = ManagedDisplaySpaces {
        all_displays_single_space: true,
        ..ManagedDisplaySpaces::default()
    };
    for entry in displays.iter() {
        let entry = *entry;
        if entry.is_null() || unsafe { CFGetTypeID(entry) } != dict_type {
            return None;
        }
        let display_dict: CFDictionary<*const c_void, *const c_void> =
            unsafe { CFDictionary::wrap_under_get_rule(entry as _) };

        let id_ptr = *display_dict.find(display_id_ref)?;
        if id_ptr.is_null() || unsafe { CFGetTypeID(id_ptr) } != string_type {
            return None;
        }
        let display_id = unsafe { CFString::wrap_under_get_rule(id_ptr as _) }.to_string();
        if display_id.is_empty() {
            return None;
        }

        let current_ptr = *display_dict.find(current_space_ref)?;
        if current_ptr.is_null() || unsafe { CFGetTypeID(current_ptr) } != dict_type {
            return None;
        }
        let current_dict: CFDictionary<*const c_void, *const c_void> =
            unsafe { CFDictionary::wrap_under_get_rule(current_ptr as _) };
        let current_space =
            parse_space_dict_id(&current_dict, id64_ref, managed_space_id_ref, number_type)?;

        if parsed
            .display_current_space
            .insert(display_id, current_space)
            .is_some_and(|prev| prev != current_space)
        {
            return None;
        }

        let spaces_ptr = *display_dict.find(spaces_ref)?;
        if spaces_ptr.is_null() || unsafe { CFGetTypeID(spaces_ptr) } != array_type {
            return None;
        }
        let spaces: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_get_rule(spaces_ptr as _) };
        if spaces.len() != 1 {
            parsed.all_displays_single_space = false;
        }
        for space_entry in spaces.iter() {
            let space_entry = *space_entry;
            if space_entry.is_null() || unsafe { CFGetTypeID(space_entry) } != dict_type {
                return None;
            }
            let space_dict: CFDictionary<*const c_void, *const c_void> =
                unsafe { CFDictionary::wrap_under_get_rule(space_entry as _) };
            let space_id =
                parse_space_dict_id(&space_dict, id64_ref, managed_space_id_ref, number_type)?;
            if space_id != current_space {
                parsed.all_displays_single_space = false;
            }
            if parsed
                .space_to_display_current_space
                .insert(space_id, current_space)
                .is_some_and(|prev| prev != current_space)
            {
                return None;
            }
        }
    }
    if parsed.display_current_space.is_empty() {
        parsed.all_displays_single_space = false;
    }

    Some(parsed)
}

fn load_managed_display_spaces(connection_id: u32) -> ManagedDisplaySpaces {
    use core_foundation::base::{CFType, TCFType};

    let Some(copy_display_spaces) = copy_managed_display_spaces_fn() else {
        return ManagedDisplaySpaces::default();
    };
    let raw_ptr = unsafe { copy_display_spaces(connection_id) };
    if raw_ptr.is_null() {
        return ManagedDisplaySpaces::default();
    }
    let owned = unsafe { CFType::wrap_under_create_rule(raw_ptr as _) };
    parse_managed_display_spaces(owned.as_CFTypeRef()).unwrap_or_default()
}

/// A consistent WindowServer connection and active-Space snapshot for one
/// enumeration, backed by an event-invalidated managed-display Space cache
/// (cleared immediately on `NSWorkspaceActiveSpaceDidChangeNotification`,
/// display reconfiguration, and session activation, with a short safety TTL).
///
/// Space membership is queried one window at a time because
/// `SLSCopySpacesForWindows` returns the set union for its input window list,
/// not a positionally aligned result. When every managed display has exactly
/// one Space, on-screen windows are unambiguously on the active Space without
/// calling `SLSCopySpacesForWindows`.
pub(crate) struct SpaceQuery {
    connection_id: u32,
    current_space_id: Option<u64>,
    managed: Arc<ManagedDisplaySpaces>,
    /// Per-enumeration fallback cache for `SLSManagedDisplayGetCurrentSpace`,
    /// keyed by display identifier.
    live_display_current_space: RefCell<HashMap<String, Option<u64>>>,
}

impl SpaceQuery {
    pub(crate) fn new() -> Option<Self> {
        let connection_id = main_connection_id()?;
        ensure_active_space_observer();
        let (current_space_id, managed) = managed_spaces(&MANAGED_SPACES, || {
            let managed = load_managed_display_spaces(connection_id);
            let current = nonzero_space_id(active_space_fn().map(|f| unsafe { f(connection_id) }));
            (current, managed)
        });
        Some(Self {
            connection_id,
            current_space_id,
            managed,
            live_display_current_space: RefCell::new(HashMap::new()),
        })
    }

    #[cfg(test)]
    fn from_managed_for_test(managed: ManagedDisplaySpaces) -> Self {
        Self {
            connection_id: 0,
            current_space_id: None,
            managed: Arc::new(managed),
            live_display_current_space: RefCell::new(HashMap::new()),
        }
    }

    pub(crate) fn current_space_id(&self) -> Option<u64> {
        self.current_space_id
    }

    /// Return `true` when the event-invalidated managed-display Space cache is
    /// already warm (within `MANAGED_SPACE_CACHE_TTL` with observers installed)
    /// and reports that every managed display has exactly one Space.
    ///
    /// Performs zero WindowServer, SkyLight, or AppKit calls.
    pub(crate) fn cached_all_displays_single_space() -> bool {
        MANAGED_SPACES
            .peek(MANAGED_SPACE_CACHE_TTL)
            .is_some_and(|(_, managed)| managed.all_displays_single_space)
    }

    /// True when every managed display has exactly one Space and it matches
    /// that display's active Space.
    pub(crate) fn all_displays_single_space(&self) -> bool {
        self.managed.all_displays_single_space
    }

    /// The unique Space identifier when there is exactly one managed display
    /// with exactly one Space.
    pub(crate) fn sole_space_id(&self) -> Option<u64> {
        self.managed.sole_space_id()
    }

    /// Return every Space containing `window_id`.
    pub(crate) fn window_space_ids(&self, window_id: u32) -> Option<Vec<u64>> {
        use core_foundation::{
            array::CFArray,
            base::{CFGetTypeID, CFTypeRef, TCFType},
            number::CFNumber,
        };

        let copy_spaces = copy_spaces_for_windows_fn()?;
        let window_number = CFNumber::from(window_id as i64);
        let window_ref = window_number.as_concrete_TypeRef() as *const c_void;
        let windows = CFArray::<CFTypeRef>::from_copyable(&[window_ref]);
        let result_ptr = unsafe {
            copy_spaces(
                self.connection_id,
                0x7,
                windows.as_concrete_TypeRef() as *const c_void,
            )
        };
        if result_ptr.is_null() {
            return None;
        }

        let result: CFArray<CFTypeRef> =
            unsafe { CFArray::wrap_under_create_rule(result_ptr as _) };
        let mut space_ids = Vec::with_capacity(result.len() as usize);
        for item in result.iter() {
            let item = *item;
            if unsafe { CFGetTypeID(item) } != CFNumber::type_id() {
                return None;
            }
            let number = unsafe { CFNumber::wrap_under_get_rule(item as _) };
            let space_id = u64::try_from(number.to_i64()?).ok()?;
            if space_id != 0 {
                space_ids.push(space_id);
            }
        }

        (!space_ids.is_empty()).then_some(space_ids)
    }

    fn resolve_space_ids(&self, space_ids: &[u64]) -> SpaceLookup {
        let mut resolved: Option<u64> = None;
        let mut multi_display = false;
        for &space_id in space_ids {
            let Some(&current_space) = self.managed.space_to_display_current_space.get(&space_id)
            else {
                return SpaceLookup::Unmapped;
            };
            match resolved {
                None => resolved = Some(current_space),
                Some(existing) if existing != current_space => multi_display = true,
                Some(_) => {}
            }
        }
        if multi_display {
            SpaceLookup::MultiDisplay
        } else {
            resolved.map_or(SpaceLookup::Unmapped, SpaceLookup::SingleDisplay)
        }
    }

    fn current_space_for_window_with<D>(
        &self,
        space_ids: &[u64],
        display_for_window: impl FnOnce() -> Option<(String, D)>,
        current_space_for_display: impl FnOnce(&D) -> Option<u64>,
    ) -> Option<u64> {
        let lookup = self.resolve_space_ids(space_ids);
        if let SpaceLookup::SingleDisplay(current_space) = lookup {
            return Some(current_space);
        }
        let (display_id, display_handle) = display_for_window()?;
        if let Some(&cached) = self.live_display_current_space.borrow().get(&display_id) {
            return cached;
        }
        if lookup == SpaceLookup::MultiDisplay {
            if let Some(&snapshot_space) = self.managed.display_current_space.get(&display_id) {
                return Some(snapshot_space);
            }
        }
        let live_space = nonzero_space_id(current_space_for_display(&display_handle));
        self.live_display_current_space
            .borrow_mut()
            .insert(display_id, live_space);
        live_space
    }

    /// Return the active Space on the display WindowServer associates with
    /// `window_id`. This avoids comparing every window against the main
    /// display's active Space when displays use independent Spaces.
    ///
    /// Resolves directly from the single-enumeration display-Space map when all
    /// `space_ids` belong to the same display; otherwise fails closed to
    /// `SLSCopyManagedDisplayForWindow` and `SLSManagedDisplayGetCurrentSpace`
    /// (cached per display identifier for this enumeration).
    pub(crate) fn current_space_for_window(
        &self,
        window_id: u32,
        space_ids: &[u64],
    ) -> Option<u64> {
        use core_foundation::{
            base::{CFGetTypeID, CFType, TCFType},
            string::CFString,
        };

        self.current_space_for_window_with(
            space_ids,
            || {
                let copy_display = copy_managed_display_for_window_fn()?;
                let display_ptr = unsafe { copy_display(self.connection_id, window_id) };
                if display_ptr.is_null() {
                    return None;
                }
                let owned = unsafe { CFType::wrap_under_create_rule(display_ptr as _) };
                if unsafe { CFGetTypeID(owned.as_CFTypeRef()) } != CFString::type_id() {
                    return None;
                }
                let display_id =
                    unsafe { CFString::wrap_under_get_rule(owned.as_CFTypeRef() as _) }.to_string();
                Some((display_id, owned))
            },
            |display_handle| {
                let get_current_space = managed_display_get_current_space_fn()?;
                Some(unsafe {
                    get_current_space(self.connection_id, display_handle.as_CFTypeRef())
                })
            },
        )
    }
}

// ── Off-Space window capture ──────────────────────────────────────────────────

/// Capture through the window's clip shape (rounded corners, Space clipping).
const HW_CAPTURE_IGNORE_GLOBAL_CLIP_SHAPE: u32 = 1 << 11;
/// Backing-store resolution (Retina pixels), matching the ScreenCaptureKit path.
const HW_CAPTURE_BEST_RESOLUTION: u32 = 1 << 8;

/// Capture one window's backing store with `SLSHWCaptureWindowList`.
///
/// `None` when the SPI is missing or WindowServer returns no image.
pub fn hw_capture_window(window_id: u32) -> Option<core_graphics::image::CGImage> {
    use core_foundation::{
        array::CFArray,
        base::{CFGetTypeID, CFRetain, CFTypeRef, TCFType},
    };
    use foreign_types::ForeignType;

    extern "C" {
        fn CGImageGetTypeID() -> core_foundation::base::CFTypeID;
    }

    let capture = hw_capture_window_list_fn()?;
    let cid = c_int::try_from(main_connection_id()?).ok()?;
    let mut window = window_id;
    let array_ptr = unsafe {
        capture(
            cid,
            &mut window,
            1,
            HW_CAPTURE_IGNORE_GLOBAL_CLIP_SHAPE | HW_CAPTURE_BEST_RESOLUTION,
        )
    };
    if array_ptr.is_null() {
        return None;
    }
    let images: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(array_ptr as _) };
    let first = *images.get(0)?;
    if first.is_null() || unsafe { CFGetTypeID(first) } != unsafe { CGImageGetTypeID() } {
        return None;
    }
    // The array owns its element; take our own reference before it drops.
    unsafe {
        CFRetain(first);
        Some(core_graphics::image::CGImage::from_ptr(first as *mut _))
    }
}

// ── Key-focus theft ───────────────────────────────────────────────────────────

fn pid_of(psn: Psn) -> Option<pid_t> {
    let mut pid: pid_t = 0;
    let found = psn != Psn::default() && unsafe { process_pid_fn()?(&psn, &mut pid) } == 0;
    (found && pid > 0).then_some(pid)
}

/// The pid of the process WindowServer gives key focus to: normally the
/// frontmost app, or a non-activating panel (Spotlight-like launchers) or a
/// menu that took it.
pub fn key_focus_pid() -> Option<pid_t> {
    let mut psn = Psn::default();
    let status = unsafe { key_focus_process_fn()?(&mut psn, &mut [0; 2]) };
    pid_of(psn).filter(|_| status == 0)
}

/// The pid of the process WindowServer has frontmost now. Unlike
/// `NSWorkspace.frontmostApplication`, this does not wait for the caller's
/// AppKit run loop to process an activation notice, so it sees a background
/// app's self-activation at once.
pub fn front_process_pid() -> Option<pid_t> {
    pid_of(front_psn()?)
}

/// Whether the key-focus theft SPIs resolve on this system.
pub fn key_focus_theft_available() -> bool {
    steal_key_focus_fn().is_some()
        && release_key_focus_fn().is_some()
        && main_connection_id().is_some()
}

/// Steal key focus for this process's own connection and return the theft id.
///
/// WindowServer numbers thefts from one session-wide counter, so the id tells
/// the caller which id the next theft will get. AppKit uses the same call,
/// with the same options, when it opens a menu in an app that is not active.
pub fn steal_key_focus() -> Option<i32> {
    let steal = steal_key_focus_fn()?;
    let cid = main_connection_id()?;
    invalidate_primed_key_windows();
    let mut id = 0i32;
    let err = unsafe { steal(cid, 0xC80, &mut id) };
    invalidate_primed_key_windows();
    (err == 0 && id != 0).then_some(id)
}

/// Release a key-focus theft by id, whichever connection made it.
/// Returns the CGError (0 on success; 1010 when no such theft is live).
pub fn release_key_focus(theft_id: i32) -> i32 {
    match release_key_focus_fn() {
        Some(release) => {
            invalidate_primed_key_windows();
            let err = unsafe { release(theft_id) };
            invalidate_primed_key_windows();
            err
        }
        None => -1,
    }
}

// ── Focus-without-raise ───────────────────────────────────────────────────────

/// Tell `pid` that its window `wid` is active, without fronting the app,
/// raising a window or following a Space. Derived from yabai (MIT); see
/// THIRD_PARTY_NOTICES.md.
///
/// Deliberately skips `SLPSSetFrontProcessWithOptions`: omitting it keeps
/// Chromium's user-activation gate open. The user's front app receives nothing.
pub fn activate_without_raise(pid: pid_t, wid: u32) -> bool {
    activate_without_raise_with_psn(pid, wid).is_some()
}

/// Like [`activate_without_raise`], returning the target window's resolved PSN
/// on success so [`restore_focus_after_without_raise_with_psn`] can send the
/// matching defocus record without repeating `SLSGetWindowOwner` and
/// `SLSGetConnectionPSN`.
pub(crate) fn activate_without_raise_with_psn(pid: pid_t, wid: u32) -> Option<WindowPsn> {
    KEY_FOCUS.end_detached();
    invalidate_primed_key_windows_for_pid(pid);
    let psn = psn_of_window(wid, pid);
    let ok = psn.is_some_and(|psn| post_records_to_psn(&psn, &[app_activation_record(wid, true)]));
    invalidate_primed_key_windows_for_pid(pid);
    crate::apps::invalidate_frontmost_pid_cache();
    ok.then_some(psn).flatten().map(WindowPsn)
}

/// What an app announces when it took an application-activated record.
pub(crate) const ACTIVATION_SIGNALS: &[AxSignal] = &[AxSignal::Activated, AxSignal::KeyWindow];

/// The window the last [`activate_without_raise_settled`] activated, for as
/// long as nothing moved focus since (see [`PrimedKeyWindows`], whose fence it
/// shares). It is no key-window prime: no make-key records went out for it.
static ACTIVATED_WINDOW: Mutex<Option<(pid_t, u32, PrimeToken, Instant)>> = Mutex::new(None);

fn activated_window() -> std::sync::MutexGuard<'static, Option<(pid_t, u32, PrimeToken, Instant)>> {
    ACTIVATED_WINDOW.lock().unwrap_or_else(|e| e.into_inner())
}

/// Whether `pid` still is as active on `wid` as a confirmed
/// [`activate_without_raise_settled`] or key-window prime left it, so another
/// focus record would change nothing. Accessibility alone cannot tell: it also
/// names a focused window for an active app that has no key window.
pub(crate) fn is_window_still_activated(pid: pid_t, wid: u32) -> bool {
    let last = *activated_window();
    let still = |(active_pid, active_wid, token, at): (pid_t, u32, PrimeToken, Instant)| {
        (active_pid, active_wid) == (pid, wid)
            && at.elapsed() < PRIMED_KEY_WINDOWS_TTL
            && capture_prime_token(pid) == Some(token)
    };
    last.is_some_and(still) || is_window_already_primed(pid, wid)
}

/// Whether `pid` counts itself active (its `NSApp.isActive`) with `wid` as its
/// focused window.
fn counts_itself_active_on(pid: pid_t, wid: u32) -> bool {
    ax_frontmost_of_pid(pid) == Some(true)
        && crate::ax::bindings::focused_window_id_of_pid(pid)
            .is_some_and(|window| window.own == wid)
}

/// [`activate_without_raise_with_psn`], then wait until the app has taken the
/// activation: it announced it, or became active on `wid`. An app that shows
/// neither gets the whole `cap`.
pub(crate) fn activate_without_raise_settled(
    pid: pid_t,
    wid: u32,
    cap: Duration,
) -> Option<WindowPsn> {
    // An app that was active on the window before shows nothing by still being so.
    let was_active = counts_itself_active_on(pid, wid);
    let taken = AxWait::arm(pid, ACTIVATION_SIGNALS);
    let psn = activate_without_raise_with_psn(pid, wid)?;
    let settled = taken.until(cap, |noticed| {
        (noticed > 0 || (!was_active && counts_itself_active_on(pid, wid))).then_some(())
    });
    if settled.is_some() {
        main_thread_turn(pid, cap);
        *activated_window() =
            capture_prime_token(pid).map(|token| (pid, wid, token, Instant::now()));
    }
    Some(psn)
}

/// Undo [`post_window_key_records`] for an app that was never frontmost: post
/// only the defocus record (0x0d, 0x8a=2) for `wid` to `pid`, so the app
/// stops believing it is active. The user's front app receives nothing.
pub fn post_app_defocus_record(pid: pid_t, wid: u32) -> bool {
    invalidate_primed_key_windows_for_pid(pid);
    let ok = post_records(pid, wid, &[app_activation_record(wid, false)]);
    invalidate_primed_key_windows_for_pid(pid);
    crate::apps::invalidate_frontmost_pid_cache();
    ok
}

/// Like [`restore_focus_after_without_raise`], reusing `target_psn` from
/// [`activate_without_raise_with_psn`] when available so the defocus record
/// skips repeating window-owner/PSN lookup and targets the exact process that
/// was activated.
pub(crate) fn restore_focus_after_without_raise_with_psn(
    previous_pid: pid_t,
    previous_key_wid: Option<u32>,
    target_pid: pid_t,
    target_wid: u32,
    target_psn: Option<WindowPsn>,
) -> bool {
    crate::apps::invalidate_frontmost_pid_cache();
    let Some(previous_wid) = previous_key_wid.or_else(|| key_window_of_pid(previous_pid)) else {
        return false;
    };
    invalidate_primed_key_windows_for_pid(target_pid);
    invalidate_primed_key_windows_for_pid(previous_pid);
    let defocused = match target_psn {
        Some(psn) => {
            let ok = post_records_to_psn(&psn.0, &[app_activation_record(target_wid, false)]);
            crate::apps::invalidate_frontmost_pid_cache();
            ok
        }
        None => post_app_defocus_record(target_pid, target_wid),
    };
    let restored = post_records(
        previous_pid,
        previous_wid,
        &[app_activation_record(previous_wid, true)],
    ) && defocused;
    invalidate_primed_key_windows_for_pid(target_pid);
    invalidate_primed_key_windows_for_pid(previous_pid);
    crate::apps::invalidate_frontmost_pid_cache();
    restored
}

/// Post `records` to an already-resolved `psn`, stopping at the first one
/// WindowServer rejects.
fn post_records_to_psn(psn: &Psn, records: &[Record]) -> bool {
    let Some(post) = post_event_record_fn() else {
        return false;
    };
    records
        .iter()
        .all(|record| note_post_status(unsafe { post(psn, record) }))
}

/// Post `records` to the process that owns `wid` (`pid`), stopping at the
/// first one WindowServer rejects.
fn post_records(pid: pid_t, wid: u32, records: &[Record]) -> bool {
    let Some(psn) = psn_of_window(wid, pid) else {
        return false;
    };
    post_records_to_psn(&psn, records)
}

/// The focus and defocus records are AppKit's own application events: type
/// 0x0d is `NSEventTypeAppKitDefined` and byte 0x8a its subtype, 1
/// `NSEventSubtypeApplicationActivated` and 2 `...ApplicationDeactivated`.
/// Posted to one process only, they change what that app's AppKit believes
/// (`NSApp.isActive`); WindowServer's front process stays as it is.
const APPKIT_APPLICATION_ACTIVATED: u8 = 0x01;
const APPKIT_APPLICATION_DEACTIVATED: u8 = 0x02;

/// The application-activated (`activated`) or -deactivated record for `wid`.
fn app_activation_record(wid: u32, activated: bool) -> Record {
    let mut record = event_record(wid, 0x0D);
    record[0x8A] = if activated {
        APPKIT_APPLICATION_ACTIVATED
    } else {
        APPKIT_APPLICATION_DEACTIVATED
    };
    record
}

/// An event record of type `kind` with `wid` stamped little-endian.
fn event_record(wid: u32, kind: u8) -> Record {
    let mut record = [0; 0xF8];
    record[0x04] = 0xF8;
    record[0x08] = kind;
    record[0x3C..0x40].copy_from_slice(&wid.to_le_bytes());
    record
}

/// The press and release that make `wid` its app's key window.
fn make_key_window_records(wid: u32) -> [Record; 2] {
    [0x01, 0x02].map(|kind| {
        let mut record = event_record(wid, kind);
        record[0x3A] = 0x10;
        record[0x20..0x30].fill(0xFF);
        record
    })
}

/// An app that counts itself active while it stays behind the user's app.
///
/// AppKit applies some keyboard behaviour only in an active app (a closed
/// popup's type-select is one). [`InAppActivation::enter`] posts the
/// application-activated record and the make-key records for `wid` to `pid`
/// only: the app's AppKit then counts itself active with `wid` key, while
/// WindowServer's front process, the window order and the user's key focus do
/// not change. Dropping it posts the application-deactivated record to `pid`,
/// so the app counts itself inactive again.
pub struct InAppActivation {
    pid: pid_t,
    wid: u32,
}

impl InAppActivation {
    /// Post the records; `None` when they could not be posted. Whether the
    /// app now counts itself active is for the caller to read back.
    pub fn enter(pid: pid_t, wid: u32) -> Option<Self> {
        post_window_key_records(pid, None, wid).then_some(Self { pid, wid })
    }
}

impl Drop for InAppActivation {
    fn drop(&mut self) {
        post_app_defocus_record(self.pid, self.wid);
    }
}

/// The CGWindowID of `pid`'s key window: its `AXFocusedWindow`, else its
/// frontmost on-screen layer-0 window.
pub fn key_window_of_pid(pid: pid_t) -> Option<u32> {
    key_window_of_pid_with_windows(pid, None)
}

/// Like [`key_window_of_pid`], reusing a front-to-back on-screen snapshot when
/// `AXFocusedWindow` is absent.
pub(crate) fn key_window_of_pid_with_windows(
    pid: pid_t,
    on_screen: Option<&[crate::windows::WindowDescription]>,
) -> Option<u32> {
    use crate::ax::bindings::{ax_get_window_id, copy_element_attr, Ax};
    let focused = Ax::app(pid)
        .and_then(|app| unsafe { copy_element_attr(*app, "AXFocusedWindow") })
        .and_then(|window| unsafe { ax_get_window_id(*window) });
    focused.or_else(|| match on_screen {
        Some(windows) => crate::windows::frontmost_visible_layer0_window_id(windows, pid),
        None => crate::windows::frontmost_visible_layer0_window_id(
            &crate::windows::on_screen_descriptions(),
            pid,
        ),
    })
}

/// Result of querying SkyLight for the process serial number owning a window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowPsnLookup {
    Found(Psn),
    /// SkyLight is available and reported no owner for the window.
    Missing,
    /// SkyLight lookup symbols are absent on this system.
    Unavailable,
}

fn lookup_window_psn(wid: u32) -> WindowPsnLookup {
    let (Some(owner_of), Some(psn_of), Some(cid)) =
        (window_owner_fn(), connection_psn_fn(), main_connection_id())
    else {
        return WindowPsnLookup::Unavailable;
    };
    let mut owner = 0;
    let mut psn = Psn::default();
    let found = unsafe { owner_of(cid, wid, &mut owner) == 0 && owner != 0 };
    if found && unsafe { psn_of(owner, &mut psn) } == 0 {
        WindowPsnLookup::Found(psn)
    } else {
        WindowPsnLookup::Missing
    }
}

fn process_psn_for_pid(pid: pid_t) -> Option<Psn> {
    let mut psn = Psn::default();
    (unsafe { process_for_pid_fn()?(pid, &mut psn) } == 0).then_some(psn)
}

fn resolve_psn_of_window(
    lookup: WindowPsnLookup,
    fallback_by_pid: impl FnOnce() -> Option<Psn>,
) -> Option<Psn> {
    match lookup {
        WindowPsnLookup::Found(psn) => Some(psn),
        WindowPsnLookup::Missing => None,
        WindowPsnLookup::Unavailable => fallback_by_pid(),
    }
}

/// The PSN of the process that owns `wid`, from WindowServer, or of `pid` on
/// systems without that lookup. When `SLSGetWindowOwner` is present and
/// reports no owner for `wid`, return `None` instead of substituting `pid`'s
/// PSN for a closed or unknown window.
fn psn_of_window(wid: u32, pid: pid_t) -> Option<Psn> {
    resolve_psn_of_window(lookup_window_psn(wid), || process_psn_for_pid(pid))
}

/// Return whether WindowServer currently considers the exact window's process
/// frontmost. Unlike `NSWorkspace.frontmostApplication`, this query does not
/// depend on the caller's AppKit run loop processing an activation update.
pub fn front_process_matches(target_pid: pid_t, target_wid: u32) -> Option<bool> {
    Some(front_psn()? == psn_of_window(target_wid, target_pid)?)
}

/// Make `target_pid` and `target_wid` WindowServer-frontmost and leave them
/// there. Unlike [`ForegroundHold`], this deliberately does not save or
/// restore the previous process. It is the persistent counterpart required by
/// focus-proxy surfaces whose input channel is armed only while genuinely
/// frontmost.
///
/// Returns `true` only when the target PSN resolved and WindowServer accepted
/// `SLPSSetFrontProcessWithOptions`.
pub fn set_front_process_persistently(target_pid: pid_t, target_wid: u32) -> bool {
    desktop().note_activation();
    let (Some(set), Some(psn)) = (
        set_front_process_fn(),
        psn_of_window(target_wid, target_pid),
    ) else {
        return false;
    };
    // kCPSNoWindows = 0x400. Supplying the exact target window still makes
    // that window's process frontmost while avoiding a broad all-window raise.
    invalidate_primed_key_windows();
    let ok = unsafe { set(&psn, target_wid, 0x400) == 0 };
    invalidate_primed_key_windows();
    crate::apps::invalidate_frontmost_pid_cache();
    ok
}

/// Make one exact application window native-key and frontmost.
///
/// Accessibility's `AXFocusedWindow` can change without AppKit making the
/// corresponding `NSWindow` key. Native menu validation observes the latter,
/// so focus-sensitive commands remain disabled in that split state. This is
/// the bounded exact-window sequence used by established macOS window tools:
/// mark the front-process request as user generated, synthesize the paired
/// make-key records for the requested WindowServer id, then let the caller
/// raise the matching AX window. No other application window is addressed.
pub fn make_exact_window_key(target_pid: pid_t, target_wid: u32) -> bool {
    desktop().note_activation();
    return_key_to(target_pid, target_wid)
}

/// Give the user's window `wid` of `pid` key and front back after a target
/// took it, by the same sequence as [`make_exact_window_key`]. Not a driver
/// activation: the watcher that undoes the target's change keeps running.
pub fn return_key_to(pid: pid_t, wid: u32) -> bool {
    let (Some(set), Some(psn)) = (set_front_process_fn(), psn_of_window(wid, pid)) else {
        return false;
    };
    // kCPSUserGenerated = 0x200. Unlike kCPSNoWindows, this permits AppKit to
    // establish the requested native key window before it validates NSMenu.
    invalidate_primed_key_windows();
    let fronted = unsafe { set(&psn, wid, 0x200) } == 0;
    let ok = fronted && post_records_to_psn(&psn, &make_key_window_records(wid));
    invalidate_primed_key_windows();
    crate::apps::invalidate_frontmost_pid_cache();
    ok
}

/// SkyLight may change the front PSN without an NSWorkspace activation, and
/// AXObserver may not yet be attached on the first action for an app. Read
/// again on any desktop event and at a short fallback cadence until `ready`.
fn settles(end: Instant, ready: impl Fn() -> bool) -> bool {
    desktop()
        .poll(end, Duration::from_millis(15), || ready().then_some(()))
        .is_some()
}

/// The end of one wait for an activation to show.
fn activation_end() -> Instant {
    Dispatch::current().limit(Instant::now() + Duration::from_millis(400))
}

fn window_focused(pid: pid_t, window_id: u32) -> bool {
    crate::ax::bindings::focused_window_id_of_pid(pid).is_some_and(|w| w.is(window_id))
}

/// Why `target_wid` could not take focus, as a caller-actionable suffix for
/// the refusal: the target window no longer exists (closed before focus could
/// be confirmed), another window of the app holds focus (an open modal dialog,
/// e.g. LibreOffice "Delete Contents"), or the target is not a visible window
/// (a closed Chrome omnibox popup) and can never be key. Empty when none of
/// those is proven.
fn focus_failure_hint(pid: pid_t, target_wid: u32) -> String {
    // A blocked app cannot take focus, and asking it for its focused window
    // would only wait out the timeout again (#9253).
    if crate::ax::responsiveness::pid_unresponsive(pid) {
        return format!(": {}", crate::ax::responsiveness::unresponsive_reason(pid));
    }
    let target = crate::windows::describe_window(target_wid);
    let focused = crate::ax::bindings::focused_window_id_of_pid(pid)
        .filter(|focused| !focused.is(target_wid))
        .map(|focused| focused.own);
    focus_failure_hint_from(
        target_wid,
        target.as_ref().map(|window| {
            window.is_on_screen && window.bounds.width >= 2.0 && window.bounds.height >= 2.0
        }),
        focused.map(|window_id| {
            let title = crate::windows::describe_window(window_id)
                .map(|window| window.title)
                .unwrap_or_default();
            (window_id, title)
        }),
    )
}

fn focus_failure_hint_from(
    target_wid: u32,
    target_visible: Option<bool>,
    focused_other: Option<(u32, String)>,
) -> String {
    match (target_visible, focused_other) {
        (None, Some((window_id, title))) => format!(
            ": window_id {target_wid} no longer exists (it closed before focus could be \
             confirmed); the app's focused window is window_id {window_id} \"{title}\""
        ),
        (None, None) => format!(
            ": window_id {target_wid} no longer exists (it closed before focus could be \
             confirmed)"
        ),
        (Some(false), Some((window_id, title))) => format!(
            ": the target is not a visible window and cannot take keyboard focus; the \
             app's focused window is window_id {window_id} \"{title}\", act on that instead"
        ),
        (Some(false), None) => {
            ": the target is not a visible window and cannot take keyboard focus".to_owned()
        }
        (Some(true), Some((window_id, title))) => format!(
            ": window_id {window_id} \"{title}\" of the same app holds focus (an open \
             dialog or panel); act on that window_id, or close it first"
        ),
        (Some(true), None) => String::new(),
    }
}

/// Whether another window of `pid` than `target_wid` holds the keyboard focus.
/// AppKit hands pid-routed keys to its key window, so keys meant for
/// `target_wid` would type into that sibling instead (#3574). An app that
/// reports no focused window keeps best-effort delivery.
pub fn sibling_window_focused(pid: pid_t, target_wid: u32) -> bool {
    sibling_holds_focus(
        crate::ax::bindings::focused_window_id_of_pid(pid),
        target_wid,
    )
}

/// Take the focus from a sibling for `target_wid` by the exact-window
/// sequence [`ForegroundHold`] uses: make it key, raise it,
/// and ask once more for a slow app. Returns whether the focus was observed.
pub fn focus_exact_window(pid: pid_t, target_wid: u32) -> bool {
    for _ in 0..2 {
        make_exact_window_key(pid, target_wid);
        crate::ax::bindings::raise_exact_window_of_pid(pid, target_wid);
        if settles(activation_end(), || window_focused(pid, target_wid)) {
            return true;
        }
    }
    false
}

/// The error for keys withheld because [`sibling_window_focused`]: before
/// the first key, or once delivery had already `started`.
pub(crate) fn sibling_focus_refusal(pid: pid_t, target_wid: u32, started: bool) -> Refusal {
    let hint = focus_failure_hint(pid, target_wid);
    if started {
        Refusal::uncertain(format!("the focus moved while the text was typed{hint}"))
    } else {
        not_focused(hint)
    }
}

fn sibling_holds_focus(
    focused: Option<crate::ax::exact_target::AxWindowId>,
    target_wid: u32,
) -> bool {
    focused.is_some_and(|window| !window.is(target_wid))
}

fn front_psn() -> Option<Psn> {
    let mut psn = Psn::default();
    (unsafe { front_process_fn()?(&mut psn) } == 0 && psn != Psn::default()).then_some(psn)
}

pub(crate) fn check_window_owner_from(
    pid: pid_t,
    window_id: u32,
    owner: crate::windows::WindowOwner,
) -> Result<(), Refusal> {
    let refusal = match owner {
        crate::windows::WindowOwner::SamePid => return Ok(()),
        crate::windows::WindowOwner::Unknown => crate::windows::gone(window_id),
        crate::windows::WindowOwner::ForeignPid {
            owner_pid,
            owner_app_name,
        } => {
            let app = if owner_app_name.is_empty() {
                String::new()
            } else {
                format!(" ({owner_app_name})")
            };
            Refusal::new(
                RefusalCode::WindowPidMismatch,
                format!("window {window_id} is owned by pid {owner_pid}{app}, not pid {pid}"),
            )
        }
    };
    Err(refusal.target(pid as u32, u64::from(window_id)))
}

/// Verify that `window_id` still exists in WindowServer and is owned by `pid`.
pub(crate) fn check_window_owner(pid: pid_t, window_id: u32) -> Result<(), Refusal> {
    check_window_owner_from(
        pid,
        window_id,
        crate::windows::resolve_window_owner(pid, window_id),
    )
}

#[allow(clippy::too_many_arguments)]
fn resolve_activation_psn_with(
    pid: pid_t,
    wid: u32,
    hid: bool,
    owner_preverified: bool,
    lookup: WindowPsnLookup,
    psn_pid: impl FnOnce(Psn) -> Option<pid_t>,
    owner_of: impl FnOnce() -> crate::windows::WindowOwner,
    fallback_by_pid: impl FnOnce() -> Option<Psn>,
) -> Result<Option<Psn>, Refusal> {
    match lookup {
        WindowPsnLookup::Found(psn) => {
            if hid && owner_preverified && psn_pid(psn) != Some(pid) {
                check_window_owner_from(pid, wid, owner_of())?;
                return Err(crate::windows::gone(wid));
            }
            Ok(Some(psn))
        }
        WindowPsnLookup::Missing => {
            if hid {
                check_window_owner_from(pid, wid, owner_of())?;
                return Err(crate::windows::gone(wid));
            }
            Ok(None)
        }
        WindowPsnLookup::Unavailable => {
            if hid && owner_preverified {
                check_window_owner_from(pid, wid, owner_of())?;
            }
            Ok(fallback_by_pid())
        }
    }
}

/// Bounded per-element AX messaging timeout for foreground sheet probes so a
/// busy app cannot stall foreground delivery.
const FOREGROUND_SHEET_PROBE_TIMEOUT_SECONDS: f32 = 0.2;

/// Total wall-clock budget for one attached-sheet scan, computed fresh after
/// reading `AXFocusedWindow` and `AXRole`.
const FOREGROUND_SHEET_SCAN_BUDGET: Duration = Duration::from_millis(150);

/// Maximum wait for a freshly attached sheet to finish becoming key and taking
/// focus (clamped to the active dispatch/loan deadline).
const ATTACHED_SHEET_SETTLE_TIMEOUT: Duration = Duration::from_millis(1_000);

/// Short grace window when an attached sheet already holds `AXFocusedWindow`
/// and reports `AXFocused == true` while `AXFocusedUIElement` is still absent
/// (for example during initial first-responder handoff). Sheets without a
/// focusable control still proceed once this grace passes.
const ATTACHED_SHEET_ELEMENT_GRACE: Duration = Duration::from_millis(200);

/// Fallback cadence between attached-sheet readiness reads when no desktop
/// structural event wakes the wait sooner.
const ATTACHED_SHEET_POLL_INTERVAL: Duration = Duration::from_millis(15);

/// Minimum gap enforced between consecutive attached-sheet readiness probes so
/// bursts of unrelated `DesktopState` structural events cannot busy-spin AX
/// reads.
const ATTACHED_SHEET_MIN_POLL_GAP: Duration = Duration::from_millis(5);

/// Maximum nested `AXSheet` depth checked when locating the innermost sheet,
/// matching `ax::exact_target::MAX_SHEET_NESTING`.
const MAX_ATTACHED_SHEET_NESTING: usize = 8;

/// Outcome of scanning a window (or application) for a matching attached
/// `AXSheet`. Distinct from a plain `Option` so budget exhaustion or a
/// non-absent `AXError` never collapses into a false "no sheet" (`Clear`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SheetScan {
    /// The scan completed and proved no matching `AXSheet` is attached.
    Clear,
    /// A matching `AXSheet` was found; carries the innermost sheet's non-zero
    /// window id when known.
    Found(Option<u32>),
    /// The scan ran out of budget or hit a non-absent `AXError` before proving
    /// whether a matching sheet is attached.
    Incomplete,
}

/// Outcome of reading a boolean AX attribute (`AXFrontmost` on the
/// application or `AXFocused` on a focused `AXSheet`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SheetFocusedRead {
    Known(bool),
    Absent,
    TimedOut,
}

/// Where the application's `AXFocusedUIElement` sits relative to the active sheet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FocusedElementInSheet {
    /// The focused element is the sheet itself or resolves to it.
    Inside,
    /// The focused element resolves to another window (such as the blocked parent).
    Outside,
    /// No focused element was reported or its owning window could not be resolved.
    AbsentOrUnknown,
    /// The scan deadline elapsed or an AX read failed before the focused
    /// element's owner could be verified.
    TimedOut,
}

/// Focused window and attached-sheet readiness observed for a requested `wid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ForegroundTargetReadiness {
    /// `focused` covers `wid` and no transitioning attached sheet blocks it.
    Ready {
        focused: crate::ax::exact_target::AxWindowId,
    },
    /// An attached sheet covering `wid` already holds `AXFocusedWindow` and
    /// reports `AXFocused == true`, with no deeper nested sheet, while
    /// `AXFocusedUIElement` is not yet reported inside it.
    SheetKeyWithoutElement {
        focused: crate::ax::exact_target::AxWindowId,
    },
    /// An attached sheet covering `wid` is still attaching or not yet key/ready.
    SheetInTransition {
        focused: Option<crate::ax::exact_target::AxWindowId>,
        sheet_wid: Option<u32>,
    },
    /// `AXFocusedWindow` or the attached-sheet scan timed out or hit a
    /// non-absent `AXError` before readiness could be proved. Waiters keep
    /// waiting (preserving any previously observed `sheet_wid`) and fail closed
    /// on timeout instead of aborting as `NotFocused` or flipping to `Ready`.
    Indeterminate {
        focused: Option<crate::ax::exact_target::AxWindowId>,
        sheet_wid: Option<u32>,
    },
    /// `AXFocusedWindow` is absent or belongs to a window that does not cover
    /// `wid`, and no attached sheet was detected for `wid`.
    NotFocused {
        focused: Option<crate::ax::exact_target::AxWindowId>,
    },
}

impl ForegroundTargetReadiness {
    fn focused_window(self) -> Option<crate::ax::exact_target::AxWindowId> {
        match self {
            Self::Ready { focused } | Self::SheetKeyWithoutElement { focused } => Some(focused),
            Self::SheetInTransition { focused, .. }
            | Self::Indeterminate { focused, .. }
            | Self::NotFocused { focused } => focused,
        }
    }

    fn sheet_window_id(self) -> Option<u32> {
        match self {
            Self::Ready { focused } | Self::SheetKeyWithoutElement { focused }
                if focused.own != focused.root =>
            {
                Some(focused.own).filter(|&id| id != 0)
            }
            Self::SheetInTransition {
                focused, sheet_wid, ..
            }
            | Self::Indeterminate {
                focused, sheet_wid, ..
            } => sheet_wid.filter(|&id| id != 0).or_else(|| {
                focused
                    .filter(|w| w.own != w.root && w.own != 0)
                    .map(|w| w.own)
            }),
            Self::Ready { .. } | Self::SheetKeyWithoutElement { .. } | Self::NotFocused { .. } => {
                None
            }
        }
    }

    fn with_fallback_sheet_wid(self, fallback: Option<u32>) -> Self {
        let fallback = fallback.filter(|&id| id != 0);
        match self {
            Self::SheetInTransition { focused, sheet_wid } => Self::SheetInTransition {
                focused,
                sheet_wid: sheet_wid.filter(|&id| id != 0).or(fallback),
            },
            Self::Indeterminate { focused, sheet_wid } => Self::Indeterminate {
                focused,
                sheet_wid: sheet_wid.filter(|&id| id != 0).or(fallback),
            },
            other => other,
        }
    }

    fn is_ready(self) -> bool {
        matches!(self, Self::Ready { .. })
    }

    fn needs_sheet_wait(self) -> bool {
        matches!(
            self,
            Self::SheetInTransition { .. }
                | Self::SheetKeyWithoutElement { .. }
                | Self::Indeterminate { .. }
        )
    }

    /// Window id to make/raise when activating `wid`: prefer the innermost
    /// attached sheet so activation never steals key focus back to a blocked
    /// parent window.
    fn preferred_key_wid(self, wid: u32) -> u32 {
        self.sheet_window_id()
            .or_else(|| self.focused_window().filter(|w| w.is(wid)).map(|w| w.own))
            .filter(|&id| id != 0)
            .unwrap_or(wid)
    }
}

/// Outcome of waiting for a transitioning attached sheet to become key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SheetWaitOutcome {
    /// No transitioning sheet blocks the target. `key_without_element` holds
    /// the sheet's window id when a confirmed-key sheet (`AXFocused == true`)
    /// proceeded after the element-focus grace without `AXFocusedUIElement`.
    Ready {
        focused: crate::ax::exact_target::AxWindowId,
        key_without_element: Option<u32>,
    },
    /// The sheet went away or focus moved to a window not covering the target.
    NotFocused {
        focused: Option<crate::ax::exact_target::AxWindowId>,
    },
    /// Another process became frontmost while waiting.
    FocusLost,
    /// The wait budget expired while the sheet remained in transition (or
    /// readiness stayed indeterminate).
    TimedOut { sheet_wid: Option<u32> },
}

fn sheet_not_ready_message(sheet_wid: Option<u32>) -> String {
    match sheet_wid.filter(|&id| id != 0) {
        Some(id) => format!(
            "attached sheet (window_id {id}) did not become key and focused for foreground delivery"
        ),
        None => "attached sheet did not become key and focused for foreground delivery".into(),
    }
}

fn foreground_readiness_allows_delivery(
    wid: u32,
    hid: bool,
    state: ForegroundTargetReadiness,
    allow_key_without_element: Option<u32>,
) -> Result<bool, String> {
    match state {
        ForegroundTargetReadiness::Ready { focused } => Ok(focused.is(wid)),
        ForegroundTargetReadiness::SheetKeyWithoutElement { focused }
            if allow_key_without_element == Some(focused.own) =>
        {
            Ok(focused.is(wid))
        }
        ForegroundTargetReadiness::SheetInTransition { .. }
        | ForegroundTargetReadiness::SheetKeyWithoutElement { .. } => {
            Err(sheet_not_ready_message(state.sheet_window_id()))
        }
        ForegroundTargetReadiness::Indeterminate { .. } => match state.sheet_window_id() {
            Some(id) => Err(sheet_not_ready_message(Some(id))),
            None => Err(
                "attached sheet readiness could not be confirmed for foreground delivery".into(),
            ),
        },
        ForegroundTargetReadiness::NotFocused { focused } => {
            Ok(focused.map_or(!hid, |w| w.is(wid)))
        }
    }
}

/// Choose the `Window` id recorded on [`Worker::begin`].
///
/// When an attached sheet is the key destination (`key_wid != wid`), guarding
/// `key_wid` keeps macOS's `Event::Focus(key_wid)` (published for
/// `AXFocusedWindowChanged` on the `AXSheet`) aligned with the loan instead of
/// revoking it with `FOCUS_MOVED`, and lets `Event::Close(key_wid)` retire the
/// loan if the sheet closes. A subsequent request step addressed to the parent
/// `wid` intentionally misses `Dispatch::prepare`'s `loan.target == target`
/// reuse check and yields/drains the sheet loan before opening a fresh one so a
/// closed sheet can never leave a loan guarding the wrong window. Conversely,
/// if `Dispatch::prepare` already retained a foreground loan on `wid` right as
/// a sheet appeared (before a revoking focus notice arrived), keep `wid` so
/// `Worker::begin` matches that held loan instead of failing with a mismatch;
/// any subsequent `Event::Focus(key_wid)` revokes it normally and validation
/// still gates delivery on the sheet being ready.
fn loan_target_window(pid: pid_t, wid: u32, key_wid: u32, held: Option<(Mode, Window)>) -> Window {
    let pid_u32 = pid as u32;
    let id = if key_wid != wid
        && matches!(
            held,
            Some((mode, target))
                if mode != Mode::Background
                    && target.pid == pid_u32
                    && target.id == u64::from(wid)
        ) {
        wid
    } else {
        key_wid
    };
    Window {
        pid: pid_u32,
        id: id.into(),
    }
}

/// Classify foreground readiness for `wid` from `AXFocusedWindow` and lazy
/// sheet probes. Non-sheet windows with no attached sheet return `Ready`
/// without invoking `app_frontmost`, `sheet_focused`, `focused_element`, or
/// `attached_sheet_for_target`.
#[allow(clippy::too_many_arguments)]
fn classify_foreground_focus(
    wid: u32,
    focused: Option<crate::ax::exact_target::AxWindowId>,
    focused_is_sheet: bool,
    focused_sheet_wid: Option<u32>,
    attached_sheet_of_focused: impl FnOnce(Option<u32>) -> SheetScan,
    app_frontmost: impl FnOnce() -> SheetFocusedRead,
    sheet_focused: impl FnOnce() -> SheetFocusedRead,
    focused_element: impl FnOnce() -> FocusedElementInSheet,
    attached_sheet_for_target: impl FnOnce() -> SheetScan,
) -> ForegroundTargetReadiness {
    match focused {
        Some(id) if id.is(wid) && !focused_is_sheet => match attached_sheet_of_focused(None) {
            SheetScan::Clear => ForegroundTargetReadiness::Ready { focused: id },
            SheetScan::Found(sheet_wid) => ForegroundTargetReadiness::SheetInTransition {
                focused: Some(id),
                sheet_wid: sheet_wid.filter(|&s| s != 0),
            },
            SheetScan::Incomplete => ForegroundTargetReadiness::Indeterminate {
                focused: Some(id),
                sheet_wid: None,
            },
        },
        Some(id) if id.is(wid) => {
            let own_sheet = focused_sheet_wid.filter(|&s| s != 0);
            // Check deeper nested sheets first so `sheet_wid` and
            // `preferred_key_wid` always target the innermost sheet even while
            // the app is still activating or the outer sheet is not yet key.
            match attached_sheet_of_focused(None) {
                SheetScan::Found(nested_wid) => {
                    return ForegroundTargetReadiness::SheetInTransition {
                        focused: Some(id),
                        sheet_wid: nested_wid.filter(|&s| s != 0).or(own_sheet),
                    };
                }
                SheetScan::Incomplete => {
                    return ForegroundTargetReadiness::Indeterminate {
                        focused: Some(id),
                        sheet_wid: own_sheet,
                    };
                }
                SheetScan::Clear => {}
            }
            // WindowServer switches the front process before AppKit completes
            // activation (`NSApp.isActive` / `AXFrontmost`) and promotes an
            // attached sheet to key, even when `AXFocusedWindow` and
            // `AXFocusedUIElement` already name the sheet while inactive. Wait
            // while the app explicitly reports `AXFrontmost == false` or the
            // read fails; toolkits that omit `AXFrontmost` proceed to
            // element-focus verification.
            match app_frontmost() {
                SheetFocusedRead::Known(false) => {
                    return ForegroundTargetReadiness::SheetInTransition {
                        focused: Some(id),
                        sheet_wid: own_sheet,
                    };
                }
                SheetFocusedRead::TimedOut => {
                    return ForegroundTargetReadiness::Indeterminate {
                        focused: Some(id),
                        sheet_wid: own_sheet,
                    };
                }
                SheetFocusedRead::Known(true) | SheetFocusedRead::Absent => {}
            }
            // On AppKit, an `NSWindow`/`AXSheet` reports `AXFocused == true`
            // only when the sheet itself is first responder (such as an empty
            // sheet or plain alert). Whenever a child control (`NSTextField`)
            // or an out-of-process `NSRemoteView` (`NSSavePanel`/`NSOpenPanel`)
            // is first responder, `AXFocused` on the `AXSheet` is `false` even
            // while the sheet is key and active. Check `AXFocusedUIElement`
            // first and fall back to `AXFocused` on the sheet only when no
            // focused element is reported.
            match focused_element() {
                FocusedElementInSheet::Inside => ForegroundTargetReadiness::Ready { focused: id },
                FocusedElementInSheet::Outside => ForegroundTargetReadiness::SheetInTransition {
                    focused: Some(id),
                    sheet_wid: own_sheet,
                },
                FocusedElementInSheet::TimedOut => ForegroundTargetReadiness::Indeterminate {
                    focused: Some(id),
                    sheet_wid: own_sheet,
                },
                FocusedElementInSheet::AbsentOrUnknown => match sheet_focused() {
                    SheetFocusedRead::Known(true) => {
                        ForegroundTargetReadiness::SheetKeyWithoutElement { focused: id }
                    }
                    SheetFocusedRead::Known(false) | SheetFocusedRead::Absent => {
                        ForegroundTargetReadiness::SheetInTransition {
                            focused: Some(id),
                            sheet_wid: own_sheet,
                        }
                    }
                    SheetFocusedRead::TimedOut => ForegroundTargetReadiness::Indeterminate {
                        focused: Some(id),
                        sheet_wid: own_sheet,
                    },
                },
            }
        }
        Some(id) => {
            // Caller targeted a sheet's own id (including a middle sheet in a
            // nested chain) while its parent or enclosing sheet still holds
            // `AXFocusedWindow` during the attach transition.
            match attached_sheet_of_focused(Some(wid)) {
                SheetScan::Found(deepest) => ForegroundTargetReadiness::SheetInTransition {
                    focused: Some(id),
                    sheet_wid: deepest.filter(|&s| s != 0).or((wid != 0).then_some(wid)),
                },
                SheetScan::Clear => ForegroundTargetReadiness::NotFocused { focused: Some(id) },
                SheetScan::Incomplete => ForegroundTargetReadiness::Indeterminate {
                    focused: Some(id),
                    sheet_wid: None,
                },
            }
        }
        None => match attached_sheet_for_target() {
            SheetScan::Found(sheet_wid) => ForegroundTargetReadiness::SheetInTransition {
                focused: None,
                sheet_wid: sheet_wid.filter(|&s| s != 0),
            },
            SheetScan::Clear => ForegroundTargetReadiness::NotFocused { focused: None },
            SheetScan::Incomplete => ForegroundTargetReadiness::Indeterminate {
                focused: None,
                sheet_wid: None,
            },
        },
    }
}

/// Bounded wait for a transitioning attached sheet to become key and focused.
/// Returns immediately with zero closure calls when `initial` is already
/// `Ready` or `NotFocused`.
#[allow(clippy::too_many_arguments)]
fn await_attached_sheet_ready_with(
    initial: ForegroundTargetReadiness,
    timeout: Duration,
    element_grace: Duration,
    poll_interval: Duration,
    mut check_cancelled: impl FnMut() -> anyhow::Result<()>,
    mut is_front: impl FnMut() -> bool,
    mut read: impl FnMut() -> ForegroundTargetReadiness,
    mut now: impl FnMut() -> Instant,
    mut wait: impl FnMut(Instant, Duration),
) -> anyhow::Result<SheetWaitOutcome> {
    match initial {
        ForegroundTargetReadiness::Ready { focused } => {
            return Ok(SheetWaitOutcome::Ready {
                focused,
                key_without_element: None,
            });
        }
        ForegroundTargetReadiness::NotFocused { focused } => {
            return Ok(SheetWaitOutcome::NotFocused { focused });
        }
        ForegroundTargetReadiness::SheetInTransition { .. }
        | ForegroundTargetReadiness::SheetKeyWithoutElement { .. }
        | ForegroundTargetReadiness::Indeterminate { .. } => {}
    }
    let deadline = now() + timeout;
    let mut state = initial;
    let mut last_sheet_wid = initial.sheet_window_id();
    let mut key_without_element_since: Option<(u32, Instant)> = None;
    loop {
        check_cancelled()?;
        if !is_front() {
            return Ok(SheetWaitOutcome::FocusLost);
        }
        let t = now();
        let expired = t >= deadline;
        match state {
            ForegroundTargetReadiness::Ready { focused } => {
                return Ok(SheetWaitOutcome::Ready {
                    focused,
                    key_without_element: None,
                });
            }
            ForegroundTargetReadiness::NotFocused { focused } => {
                return Ok(SheetWaitOutcome::NotFocused { focused });
            }
            ForegroundTargetReadiness::SheetKeyWithoutElement { focused } => {
                let own = focused.own;
                if own != 0 {
                    last_sheet_wid = Some(own);
                }
                let since = match key_without_element_since {
                    Some((tracked, started)) if tracked == own => started,
                    _ => {
                        key_without_element_since = Some((own, t));
                        t
                    }
                };
                let grace_end = since + element_grace;
                if t >= grace_end {
                    return Ok(SheetWaitOutcome::Ready {
                        focused,
                        key_without_element: Some(own),
                    });
                }
                if expired {
                    return Ok(SheetWaitOutcome::TimedOut {
                        sheet_wid: (own != 0).then_some(own).or(last_sheet_wid),
                    });
                }
                let step_deadline = grace_end.min(deadline);
                let step = step_deadline
                    .saturating_duration_since(t)
                    .min(poll_interval);
                wait(step_deadline, step);
            }
            ForegroundTargetReadiness::SheetInTransition { sheet_wid, .. }
            | ForegroundTargetReadiness::Indeterminate { sheet_wid, .. } => {
                key_without_element_since = None;
                let current_sheet = sheet_wid
                    .filter(|&id| id != 0)
                    .or_else(|| state.sheet_window_id());
                if let Some(id) = current_sheet {
                    last_sheet_wid = Some(id);
                }
                if expired {
                    return Ok(SheetWaitOutcome::TimedOut {
                        sheet_wid: current_sheet.or(last_sheet_wid),
                    });
                }
                let step = deadline.saturating_duration_since(t).min(poll_interval);
                wait(deadline, step);
            }
        }
        check_cancelled()?;
        state = read();
    }
}

fn attached_sheet_wait_floor(started: Instant, wake_limit: Instant, min_gap: Duration) -> Instant {
    wake_limit.min(started + min_gap)
}

fn ax_timeout_within(deadline: Instant) -> Option<f32> {
    crate::ax::responsiveness::clamped_timeout_seconds(
        deadline,
        Instant::now(),
        FOREGROUND_SHEET_PROBE_TIMEOUT_SECONDS,
    )
}

fn fresh_scan_deadline(
    now: Instant,
    scan_budget: Duration,
    scan_cap: Option<Instant>,
    poll_deadline: Option<Instant>,
    cancelled: bool,
    limit: impl FnOnce(Instant) -> Instant,
) -> Instant {
    if cancelled {
        return now;
    }
    let mut deadline = now + scan_budget;
    if let Some(cap) = scan_cap {
        deadline = deadline.min(cap);
    }
    match poll_deadline {
        Some(poll) => deadline.min(poll),
        None => limit(deadline),
    }
}

fn cached_on_screen(
    slot: &OnceCell<Option<Arc<[crate::windows::WindowDescription]>>>,
) -> Option<&[crate::windows::WindowDescription]> {
    slot.get_or_init(crate::windows::on_screen_descriptions_checked)
        .as_deref()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PanelOverlapCheck {
    No,
    Yes,
    Unavailable,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SheetGate {
    Clear,
    MayHaveSheet,
    Incomplete,
}

fn cached_overlay_windows(
    slot: &OnceCell<crate::windows::PanelOverlayWindows>,
    host_pid: pid_t,
    scan_deadline: Instant,
) -> &crate::windows::PanelOverlayWindows {
    static UNAVAILABLE: crate::windows::PanelOverlayWindows =
        crate::windows::PanelOverlayWindows::Unavailable;
    if let Some(existing) = slot.get() {
        return existing;
    }
    if ax_timeout_within(scan_deadline).is_none() {
        return &UNAVAILABLE;
    }
    slot.get_or_init(|| {
        crate::windows::panel_overlay_windows_for_host_checked(host_pid, scan_deadline)
    })
}

fn window_overlaps_panel_service_from(
    window: &crate::windows::WindowDescription,
    overlay_windows: &crate::windows::PanelOverlayWindows,
) -> PanelOverlapCheck {
    match overlay_windows {
        crate::windows::PanelOverlayWindows::NoServiceRunning => PanelOverlapCheck::No,
        crate::windows::PanelOverlayWindows::Windows(all) => {
            if crate::windows::window_has_open_save_panel_service_overlay_in_snapshot(all, window) {
                PanelOverlapCheck::Yes
            } else {
                PanelOverlapCheck::No
            }
        }
        crate::windows::PanelOverlayWindows::Unavailable => PanelOverlapCheck::Unavailable,
    }
}

fn window_overlaps_panel_service(
    window: &crate::windows::WindowDescription,
    on_screen: &[crate::windows::WindowDescription],
    slot: &OnceCell<crate::windows::PanelOverlayWindows>,
    scan_deadline: Instant,
) -> PanelOverlapCheck {
    // Reuse the already-fetched `on_screen` slice (and single-PID panel service
    // check) before touching `proc_listpids` or a full WindowServer snapshot.
    if crate::windows::window_has_open_save_panel_service_overlay(on_screen, window) {
        return PanelOverlapCheck::Yes;
    }
    if ax_timeout_within(scan_deadline).is_none() {
        return PanelOverlapCheck::Unavailable;
    }
    window_overlaps_panel_service_from(
        window,
        cached_overlay_windows(slot, window.pid, scan_deadline),
    )
}

fn candidate_may_be_attached_to(
    candidate: &crate::windows::WindowDescription,
    host_wid: u32,
    pid: pid_t,
    windows: &[crate::windows::WindowDescription],
    parent_of: &mut impl FnMut(&crate::windows::WindowDescription) -> Option<Option<u32>>,
    overlaps_panel_service: &mut impl FnMut(&crate::windows::WindowDescription) -> PanelOverlapCheck,
) -> SheetGate {
    if candidate.layer < 0 {
        return SheetGate::Clear;
    }
    let mut current = candidate;
    let mut visited = [0u32; MAX_ATTACHED_SHEET_NESTING];
    for i in 0..MAX_ATTACHED_SHEET_NESTING {
        visited[i] = current.window_id;
        match parent_of(current).map(|p| p.filter(|&id| id != 0)) {
            None => return SheetGate::MayHaveSheet,
            Some(Some(parent_wid)) if parent_wid == host_wid => return SheetGate::MayHaveSheet,
            Some(Some(parent_wid)) if visited[..=i].contains(&parent_wid) => {
                return SheetGate::Clear;
            }
            Some(Some(parent_wid)) => {
                match windows
                    .iter()
                    .find(|w| w.window_id == parent_wid && w.is_on_screen)
                {
                    Some(parent) if parent.pid == pid => current = parent,
                    Some(_) => return SheetGate::Clear,
                    None => return SheetGate::MayHaveSheet,
                }
            }
            Some(None) => {
                // Only treat an unparented root candidate as a possible sheet
                // when it sits on the modal-panel layer or is shadowed by the
                // Open/Save panel service; ordinary top-level siblings and
                // sheets parented to a different sibling cannot be attached to
                // `host_wid`.
                if current.window_id != candidate.window_id {
                    return SheetGate::Clear;
                }
                if candidate.layer == crate::windows::MODAL_PANEL_LAYER {
                    return SheetGate::MayHaveSheet;
                }
                return match overlaps_panel_service(candidate) {
                    PanelOverlapCheck::Yes => SheetGate::MayHaveSheet,
                    PanelOverlapCheck::No => SheetGate::Clear,
                    PanelOverlapCheck::Unavailable => SheetGate::Incomplete,
                };
            }
        }
    }
    SheetGate::MayHaveSheet
}

/// Whether WindowServer evidence allows `parent_wid` (owned by `pid`) to have
/// an attached sheet. On macOS, AppKit exposes no `AXSheets` attribute on
/// `AXWindow` — sheets live inside `AXChildren` — and each attached sheet owns
/// its own WindowServer window. Returning [`SheetGate::Clear`] skips the
/// `AXChildren` scan completely; any missing/null snapshot or unavailable
/// parent query fails closed ([`SheetGate::MayHaveSheet`]), while an expired
/// deadline or unavailable overlay snapshot returns [`SheetGate::Incomplete`].
fn window_may_have_attached_sheet_with(
    pid: pid_t,
    parent_wid: u32,
    on_screen: Option<&[crate::windows::WindowDescription]>,
    mut parent_of: impl FnMut(&crate::windows::WindowDescription) -> Option<Option<u32>>,
    mut overlaps_panel_service: impl FnMut(&crate::windows::WindowDescription) -> PanelOverlapCheck,
) -> SheetGate {
    let Some(windows) = on_screen else {
        return SheetGate::MayHaveSheet;
    };
    if parent_wid == 0 {
        return SheetGate::MayHaveSheet;
    }
    let parent_visible = windows
        .iter()
        .any(|w| w.pid == pid && w.window_id == parent_wid && w.is_on_screen);
    if !parent_visible {
        return SheetGate::MayHaveSheet;
    }
    let mut incomplete = false;
    for other in windows.iter().filter(|w| {
        w.pid == pid
            && w.window_id != parent_wid
            && w.is_on_screen
            && w.layer >= 0
            && w.bounds.width > 1.0
            && w.bounds.height > 1.0
    }) {
        match candidate_may_be_attached_to(
            other,
            parent_wid,
            pid,
            windows,
            &mut parent_of,
            &mut overlaps_panel_service,
        ) {
            SheetGate::MayHaveSheet => return SheetGate::MayHaveSheet,
            SheetGate::Incomplete => incomplete = true,
            SheetGate::Clear => {}
        }
    }
    if incomplete {
        SheetGate::Incomplete
    } else {
        SheetGate::Clear
    }
}

fn window_may_have_attached_sheet(
    pid: pid_t,
    parent_wid: u32,
    on_screen: Option<&[crate::windows::WindowDescription]>,
    overlay_windows: &OnceCell<crate::windows::PanelOverlayWindows>,
    scan_deadline: Instant,
) -> SheetGate {
    let slice = on_screen.unwrap_or(&[]);
    window_may_have_attached_sheet_with(
        pid,
        parent_wid,
        on_screen,
        |window| query_window_parent(window.window_id),
        |window| window_overlaps_panel_service(window, slice, overlay_windows, scan_deadline),
    )
}

/// Whether `target_wid` could be an attached sheet (direct or nested) of
/// `host_wid`. Skips scanning unrelated sibling windows' `AXChildren` when
/// `target_wid` is a normal top-level window or attached to another host.
fn target_may_be_sheet_attached_to_with(
    pid: pid_t,
    target_wid: u32,
    host_wid: u32,
    on_screen: Option<&[crate::windows::WindowDescription]>,
    mut parent_of: impl FnMut(&crate::windows::WindowDescription) -> Option<Option<u32>>,
    mut overlaps_panel_service: impl FnMut(&crate::windows::WindowDescription) -> PanelOverlapCheck,
) -> SheetGate {
    let Some(windows) = on_screen else {
        return SheetGate::MayHaveSheet;
    };
    if target_wid == 0 || host_wid == 0 {
        return SheetGate::MayHaveSheet;
    }
    if !windows
        .iter()
        .any(|w| w.pid == pid && w.window_id == host_wid && w.is_on_screen)
    {
        return SheetGate::MayHaveSheet;
    }
    if let Some(target) = windows
        .iter()
        .find(|w| w.pid == pid && w.window_id == target_wid && w.is_on_screen)
    {
        return candidate_may_be_attached_to(
            target,
            host_wid,
            pid,
            windows,
            &mut parent_of,
            &mut overlaps_panel_service,
        );
    }
    window_may_have_attached_sheet_with(
        pid,
        host_wid,
        Some(windows),
        parent_of,
        overlaps_panel_service,
    )
}

fn target_may_be_sheet_attached_to(
    pid: pid_t,
    target_wid: u32,
    host_wid: u32,
    on_screen: Option<&[crate::windows::WindowDescription]>,
    overlay_windows: &OnceCell<crate::windows::PanelOverlayWindows>,
    scan_deadline: Instant,
) -> SheetGate {
    let slice = on_screen.unwrap_or(&[]);
    target_may_be_sheet_attached_to_with(
        pid,
        target_wid,
        host_wid,
        on_screen,
        |window| query_window_parent(window.window_id),
        |window| window_overlaps_panel_service(window, slice, overlay_windows, scan_deadline),
    )
}

/// Whether `target_wid` could be an attached sheet of any other window owned by
/// `pid`. Used when `AXFocusedWindow` is absent to skip `AXWindows` sibling
/// scans for ordinary standalone windows.
fn target_may_be_any_attached_sheet_with(
    pid: pid_t,
    target_wid: u32,
    on_screen: Option<&[crate::windows::WindowDescription]>,
    mut parent_of: impl FnMut(&crate::windows::WindowDescription) -> Option<Option<u32>>,
    mut overlaps_panel_service: impl FnMut(&crate::windows::WindowDescription) -> PanelOverlapCheck,
) -> SheetGate {
    let Some(windows) = on_screen else {
        return SheetGate::MayHaveSheet;
    };
    if target_wid == 0 {
        return SheetGate::MayHaveSheet;
    }
    let has_other_host = windows.iter().any(|w| {
        w.pid == pid
            && w.window_id != target_wid
            && w.is_on_screen
            && w.layer >= 0
            && w.bounds.width > 1.0
            && w.bounds.height > 1.0
    });
    match windows
        .iter()
        .find(|w| w.pid == pid && w.window_id == target_wid && w.is_on_screen)
    {
        Some(target) => {
            if target.layer < 0 || !has_other_host {
                return SheetGate::Clear;
            }
            match parent_of(target).map(|p| p.filter(|&id| id != 0)) {
                None | Some(Some(_)) => SheetGate::MayHaveSheet,
                Some(None) => {
                    if target.layer == crate::windows::MODAL_PANEL_LAYER {
                        return SheetGate::MayHaveSheet;
                    }
                    match overlaps_panel_service(target) {
                        PanelOverlapCheck::Yes => SheetGate::MayHaveSheet,
                        PanelOverlapCheck::No => SheetGate::Clear,
                        PanelOverlapCheck::Unavailable => SheetGate::Incomplete,
                    }
                }
            }
        }
        None => SheetGate::MayHaveSheet,
    }
}

fn target_may_be_any_attached_sheet(
    pid: pid_t,
    target_wid: u32,
    on_screen: Option<&[crate::windows::WindowDescription]>,
    overlay_windows: &OnceCell<crate::windows::PanelOverlayWindows>,
    scan_deadline: Instant,
) -> SheetGate {
    let slice = on_screen.unwrap_or(&[]);
    target_may_be_any_attached_sheet_with(
        pid,
        target_wid,
        on_screen,
        |window| query_window_parent(window.window_id),
        |window| window_overlaps_panel_service(window, slice, overlay_windows, scan_deadline),
    )
}

enum SheetChildStep<E> {
    Found(E),
    None,
    Incomplete,
}

enum SheetIdStep {
    Id(Option<u32>),
    Incomplete,
}

/// Pure chain walker behind [`attached_sheet_id_within`]. When `match_wid` is
/// `None`, any attached sheet matches; when `Some(want)`, matches whenever
/// `want` appears anywhere along the nested sheet chain (including a middle
/// sheet) while still returning the innermost sheet's window id.
fn scan_attached_sheet_chain_with<E>(
    start: E,
    max_depth: usize,
    match_wid: Option<u32>,
    mut find_child_sheet: impl FnMut(&E) -> SheetChildStep<E>,
    mut window_id_of: impl FnMut(&E) -> SheetIdStep,
) -> SheetScan {
    let mut current = start;
    let mut found_any = false;
    let mut matched = match_wid.is_none();
    let mut deepest_wid: Option<u32> = None;
    for _ in 0..max_depth {
        let next = match find_child_sheet(&current) {
            SheetChildStep::Found(sheet) => sheet,
            SheetChildStep::None => {
                return if found_any && matched {
                    SheetScan::Found(deepest_wid)
                } else {
                    SheetScan::Clear
                };
            }
            SheetChildStep::Incomplete => {
                return if found_any && matched {
                    SheetScan::Found(deepest_wid)
                } else {
                    SheetScan::Incomplete
                };
            }
        };
        found_any = true;
        match window_id_of(&next) {
            SheetIdStep::Id(id) => {
                let id = id.filter(|&s| s != 0);
                if let (Some(want), Some(got)) = (match_wid, id) {
                    if want != 0 && got == want {
                        matched = true;
                    }
                }
                deepest_wid = id;
            }
            SheetIdStep::Incomplete => {
                return if matched {
                    SheetScan::Found(deepest_wid)
                } else {
                    SheetScan::Incomplete
                };
            }
        }
        current = next;
    }
    if found_any && matched {
        SheetScan::Found(deepest_wid)
    } else {
        SheetScan::Incomplete
    }
}

unsafe fn attached_sheet_id_within(
    window: crate::ax::bindings::AXUIElementRef,
    match_wid: Option<u32>,
    deadline: Instant,
) -> SheetScan {
    use crate::ax::bindings::{
        ax_get_window_id_checked, copy_children_checked, is_absent_value_error, read_optional_attr,
        string_of, Ax,
    };
    use crate::ax::responsiveness::{classify_ipc_error, ElementTimeoutReset, RawTimeoutReset};

    let Some(start) = Ax::retain(window) else {
        return SheetScan::Incomplete;
    };
    let _root_reset = RawTimeoutReset::new(window);
    scan_attached_sheet_chain_with(
        start,
        MAX_ATTACHED_SHEET_NESTING,
        match_wid,
        |current| {
            let Some(timeout) = ax_timeout_within(deadline) else {
                return SheetChildStep::Incomplete;
            };
            let _cur_reset = ElementTimeoutReset::new(current);
            current.set_timeout(timeout);
            let children = match copy_children_checked(**current) {
                Ok(children) => children,
                Err(error) if is_absent_value_error(error) => return SheetChildStep::None,
                Err(_) => return SheetChildStep::Incomplete,
            };
            // AppKit appends attached sheets near the end of `AXChildren`.
            for child in children.into_iter().rev() {
                let Some(timeout) = ax_timeout_within(deadline) else {
                    return SheetChildStep::Incomplete;
                };
                let is_sheet = {
                    let _child_reset = ElementTimeoutReset::new(&child);
                    child.set_timeout(timeout);
                    match read_optional_attr(*child, "AXRole") {
                        Ok(Some(value)) if string_of(&value).as_deref() == Some("AXSheet") => true,
                        Ok(_) => false,
                        Err(_) => return SheetChildStep::Incomplete,
                    }
                };
                if is_sheet {
                    return SheetChildStep::Found(child);
                }
            }
            SheetChildStep::None
        },
        |sheet| {
            let Some(timeout) = ax_timeout_within(deadline) else {
                return SheetIdStep::Incomplete;
            };
            let _sheet_reset = ElementTimeoutReset::new(sheet);
            sheet.set_timeout(timeout);
            let started = Instant::now();
            match ax_get_window_id_checked(**sheet) {
                Ok(id) => SheetIdStep::Id(id),
                Err(error)
                    if classify_ipc_error(
                        error,
                        started.elapsed(),
                        timeout,
                        Some(deadline),
                        Instant::now(),
                    )
                    .is_some()
                        || Instant::now() >= deadline =>
                {
                    SheetIdStep::Incomplete
                }
                Err(_) => SheetIdStep::Id(None),
            }
        },
    )
}

unsafe fn attached_sheet_for_unfocused_target(
    pid: pid_t,
    app: &crate::ax::bindings::Ax,
    wid: u32,
    on_screen: &OnceCell<Option<Arc<[crate::windows::WindowDescription]>>>,
    overlay_windows: &OnceCell<crate::windows::PanelOverlayWindows>,
    deadline: Instant,
    strict_errors: bool,
) -> SheetScan {
    use crate::ax::bindings::{
        ax_get_window_id_checked, copy_ax_windows_or_error, is_absent_value_error,
        read_optional_attr, string_of,
    };
    use crate::ax::responsiveness::{classify_ipc_error, ElementTimeoutReset};

    let snapshot = cached_on_screen(on_screen);
    let wid_may_have_sheet =
        window_may_have_attached_sheet(pid, wid, snapshot, overlay_windows, deadline);
    let wid_may_be_sheet =
        target_may_be_any_attached_sheet(pid, wid, snapshot, overlay_windows, deadline);
    if wid_may_have_sheet == SheetGate::Clear && wid_may_be_sheet == SheetGate::Clear {
        return SheetScan::Clear;
    }
    if wid_may_have_sheet != SheetGate::MayHaveSheet && wid_may_be_sheet != SheetGate::MayHaveSheet
    {
        return SheetScan::Incomplete;
    }

    let Some(timeout) = ax_timeout_within(deadline) else {
        return SheetScan::Incomplete;
    };
    let _app_reset = ElementTimeoutReset::new(app);
    app.set_timeout(timeout);
    let started = Instant::now();
    let windows = match copy_ax_windows_or_error(**app) {
        Ok(windows) => windows,
        Err(error) if is_absent_value_error(error) => return SheetScan::Clear,
        Err(error) => {
            if strict_errors
                || classify_ipc_error(
                    error,
                    started.elapsed(),
                    timeout,
                    Some(deadline),
                    Instant::now(),
                )
                .is_some()
                || Instant::now() >= deadline
            {
                return SheetScan::Incomplete;
            }
            return SheetScan::Clear;
        }
    };
    let mut others = Vec::new();
    for window in windows {
        let Some(timeout) = ax_timeout_within(deadline) else {
            return SheetScan::Incomplete;
        };
        let win_reset = ElementTimeoutReset::new(&window);
        window.set_timeout(timeout);
        let started = Instant::now();
        let window_id = match ax_get_window_id_checked(*window) {
            Ok(id) => id,
            Err(error)
                if classify_ipc_error(
                    error,
                    started.elapsed(),
                    timeout,
                    Some(deadline),
                    Instant::now(),
                )
                .is_some()
                    || Instant::now() >= deadline =>
            {
                return SheetScan::Incomplete;
            }
            Err(_) => None,
        };
        if window_id == Some(wid) {
            if wid_may_have_sheet == SheetGate::MayHaveSheet {
                match attached_sheet_id_within(*window, None, deadline) {
                    SheetScan::Found(sheet) => return SheetScan::Found(sheet),
                    SheetScan::Incomplete => return SheetScan::Incomplete,
                    SheetScan::Clear => {}
                }
            }
            // Short-circuit sibling scans once `wid` itself is confirmed to be
            // an `AXWindow` with no attached sheet.
            let done_for_wid = || {
                if wid_may_have_sheet == SheetGate::Incomplete {
                    SheetScan::Incomplete
                } else {
                    SheetScan::Clear
                }
            };
            if wid_may_be_sheet == SheetGate::Clear {
                return done_for_wid();
            }
            let Some(timeout) = ax_timeout_within(deadline) else {
                return SheetScan::Incomplete;
            };
            window.set_timeout(timeout);
            match read_optional_attr(*window, "AXRole") {
                Ok(Some(value)) if string_of(&value).as_deref() == Some("AXWindow") => {
                    return done_for_wid();
                }
                Ok(_) => {}
                Err(_) => return SheetScan::Incomplete,
            }
        } else {
            drop(win_reset);
            others.push((window, window_id));
        }
    }
    let mut incomplete =
        wid_may_have_sheet == SheetGate::Incomplete || wid_may_be_sheet == SheetGate::Incomplete;
    if wid_may_be_sheet != SheetGate::MayHaveSheet {
        return if incomplete {
            SheetScan::Incomplete
        } else {
            SheetScan::Clear
        };
    }
    for (window, other_id) in others {
        if let Some(oid) = other_id {
            match target_may_be_sheet_attached_to(
                pid,
                wid,
                oid,
                snapshot,
                overlay_windows,
                deadline,
            ) {
                SheetGate::Clear => continue,
                SheetGate::Incomplete => {
                    incomplete = true;
                    continue;
                }
                SheetGate::MayHaveSheet => {}
            }
        }
        if ax_timeout_within(deadline).is_none() {
            return SheetScan::Incomplete;
        }
        match attached_sheet_id_within(*window, Some(wid), deadline) {
            SheetScan::Found(deepest) => {
                return SheetScan::Found(deepest.or((wid != 0).then_some(wid)));
            }
            SheetScan::Incomplete => return SheetScan::Incomplete,
            SheetScan::Clear => {}
        }
    }
    if incomplete {
        SheetScan::Incomplete
    } else {
        SheetScan::Clear
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AxWidRead {
    Known(u32),
    Absent,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TopLevelRead {
    SameAsSheet,
    WindowId(u32),
    WindowRoleWithoutId,
    Other,
    TimedOut,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostFocusedElement<E> {
    Present(E),
    Absent,
    TimedOut,
}

unsafe fn read_optional_bool_within(
    element: &crate::ax::bindings::Ax,
    attr: &str,
    deadline: Instant,
) -> SheetFocusedRead {
    use crate::ax::bindings::{bool_of, read_optional_attr};
    use crate::ax::responsiveness::ElementTimeoutReset;

    let Some(timeout) = ax_timeout_within(deadline) else {
        return SheetFocusedRead::TimedOut;
    };
    let _reset = ElementTimeoutReset::new(element);
    element.set_timeout(timeout);
    match read_optional_attr(**element, attr) {
        Ok(Some(value)) => match bool_of(&value) {
            Some(flag) => SheetFocusedRead::Known(flag),
            None => SheetFocusedRead::Absent,
        },
        Ok(None) => SheetFocusedRead::Absent,
        Err(_) => SheetFocusedRead::TimedOut,
    }
}

unsafe fn read_window_id_within(element: &crate::ax::bindings::Ax, deadline: Instant) -> AxWidRead {
    use crate::ax::bindings::ax_get_window_id_checked;
    use crate::ax::responsiveness::{classify_ipc_error, ElementTimeoutReset};

    let Some(timeout) = ax_timeout_within(deadline) else {
        return AxWidRead::TimedOut;
    };
    let _reset = ElementTimeoutReset::new(element);
    element.set_timeout(timeout);
    let started = Instant::now();
    match ax_get_window_id_checked(**element) {
        Ok(Some(id)) if id != 0 => AxWidRead::Known(id),
        Ok(_) => AxWidRead::Absent,
        Err(error)
            if classify_ipc_error(
                error,
                started.elapsed(),
                timeout,
                Some(deadline),
                Instant::now(),
            )
            .is_some()
                || Instant::now() >= deadline =>
        {
            AxWidRead::TimedOut
        }
        Err(_) => AxWidRead::Absent,
    }
}

/// Pure location classifier for a focused AX element relative to an attached
/// sheet. In-process elements (`element_pid == Some(host_pid)` or `None`) never
/// inspect `remote_overlay`. Cross-process elements match a remote
/// `openAndSavePanelService` window only when `remote_overlay` uniquely binds
/// that exact PID and window ID to `sheet_wid`. Any proven non-matching
/// `TopLevelRead::WindowId` or unverified foreign PID (when `overlay` is
/// `None`) fails closed as `Outside` rather than falling through to
/// `AbsentOrUnknown`.
#[allow(clippy::too_many_arguments)]
fn classify_focused_element_in_sheet_with(
    host_pid: pid_t,
    sheet_wid: Option<u32>,
    is_same_as_sheet: bool,
    element_pid: Option<pid_t>,
    remote_overlay: impl FnOnce() -> crate::windows::PanelOverlayLookup,
    element_wid: impl FnOnce() -> AxWidRead,
    top_level: impl FnOnce() -> TopLevelRead,
    owner_window: impl FnOnce() -> AxWidRead,
) -> FocusedElementInSheet {
    if is_same_as_sheet {
        return FocusedElementInSheet::Inside;
    }
    let sheet_wid = sheet_wid.filter(|&id| id != 0);
    let is_foreign_pid = element_pid.is_some_and(|p| p != host_pid);
    let overlay = if is_foreign_pid && sheet_wid.is_some() {
        match remote_overlay() {
            crate::windows::PanelOverlayLookup::Found(o) if Some(o.pid) == element_pid => Some(o),
            crate::windows::PanelOverlayLookup::Found(_)
            | crate::windows::PanelOverlayLookup::None => None,
            crate::windows::PanelOverlayLookup::Unavailable => {
                return FocusedElementInSheet::TimedOut;
            }
        }
    } else {
        None
    };
    let unverified_foreign = is_foreign_pid && overlay.is_none();
    let matches_sheet = |id: u32| {
        id != 0
            && (sheet_wid == Some(id) || overlay.as_ref().is_some_and(|o| o.contains_window(id)))
    };
    let mut saw_other_window = false;
    if overlay.is_some() {
        match element_wid() {
            AxWidRead::Known(id) if matches_sheet(id) => return FocusedElementInSheet::Inside,
            AxWidRead::Known(id) if id != 0 => saw_other_window = true,
            AxWidRead::TimedOut => return FocusedElementInSheet::TimedOut,
            AxWidRead::Known(_) | AxWidRead::Absent => {}
        }
    }
    match top_level() {
        TopLevelRead::SameAsSheet => return FocusedElementInSheet::Inside,
        TopLevelRead::WindowId(id) if matches_sheet(id) => return FocusedElementInSheet::Inside,
        TopLevelRead::WindowId(id) if id != 0 => saw_other_window = true,
        TopLevelRead::WindowRoleWithoutId if sheet_wid.is_none() => {
            return FocusedElementInSheet::Outside;
        }
        TopLevelRead::TimedOut => return FocusedElementInSheet::TimedOut,
        TopLevelRead::WindowId(_) | TopLevelRead::WindowRoleWithoutId | TopLevelRead::Other => {}
    }
    if sheet_wid.is_none() {
        return if saw_other_window || unverified_foreign {
            FocusedElementInSheet::Outside
        } else {
            FocusedElementInSheet::AbsentOrUnknown
        };
    }
    match owner_window() {
        AxWidRead::Known(id) if matches_sheet(id) => FocusedElementInSheet::Inside,
        AxWidRead::Known(_) => FocusedElementInSheet::Outside,
        AxWidRead::Absent if saw_other_window || unverified_foreign => {
            FocusedElementInSheet::Outside
        }
        AxWidRead::Absent => FocusedElementInSheet::AbsentOrUnknown,
        AxWidRead::TimedOut => FocusedElementInSheet::TimedOut,
    }
}

/// Pure dispatch around [`classify_focused_element_in_sheet_with`]. Only when
/// the host app reports no `AXFocusedUIElement` at all (never when it reports
/// an element outside the sheet) may a strictly responsible
/// `openAndSavePanelService` overlay's own `AXFocusedUIElement` vouch for the
/// sheet.
fn resolve_focused_element_location_in_sheet_with<E>(
    host_focused: HostFocusedElement<E>,
    remote_overlay: impl FnOnce() -> crate::windows::PanelOverlayLookup,
    classify_host: impl FnOnce(E) -> FocusedElementInSheet,
    classify_remote: impl FnOnce(crate::windows::PanelServiceOverlay) -> FocusedElementInSheet,
) -> FocusedElementInSheet {
    match host_focused {
        HostFocusedElement::Present(element) => classify_host(element),
        HostFocusedElement::TimedOut => FocusedElementInSheet::TimedOut,
        HostFocusedElement::Absent => match remote_overlay() {
            crate::windows::PanelOverlayLookup::Found(overlay) if overlay.strictly_responsible => {
                classify_remote(overlay)
            }
            crate::windows::PanelOverlayLookup::Found(_)
            | crate::windows::PanelOverlayLookup::None => FocusedElementInSheet::AbsentOrUnknown,
            crate::windows::PanelOverlayLookup::Unavailable => FocusedElementInSheet::TimedOut,
        },
    }
}

/// Pure helper for the remote-service `HostFocusedElement::Absent` fallback.
/// Requires the panel service's own `AXFocusedWindow` to resolve to one of
/// `overlay`'s verified window IDs before reading `AXFocusedUIElement`.
fn classify_remote_service_focus_with<E>(
    overlay: &crate::windows::PanelServiceOverlay,
    focused_window: impl FnOnce() -> Option<AxWidRead>,
    focused_element: impl FnOnce() -> HostFocusedElement<E>,
    classify_element: impl FnOnce(E) -> FocusedElementInSheet,
) -> FocusedElementInSheet {
    match focused_window() {
        Some(AxWidRead::Known(id)) if overlay.contains_window(id) => {}
        Some(AxWidRead::Known(_) | AxWidRead::Absent) => return FocusedElementInSheet::Outside,
        Some(AxWidRead::TimedOut) => return FocusedElementInSheet::TimedOut,
        None => return FocusedElementInSheet::AbsentOrUnknown,
    }
    match focused_element() {
        HostFocusedElement::Present(element) => classify_element(element),
        HostFocusedElement::Absent => FocusedElementInSheet::AbsentOrUnknown,
        HostFocusedElement::TimedOut => FocusedElementInSheet::TimedOut,
    }
}

fn lookup_remote_panel_overlay(
    host_pid: pid_t,
    sheet_wid: Option<u32>,
    overlay_windows: &OnceCell<crate::windows::PanelOverlayWindows>,
    scan_deadline: Instant,
) -> crate::windows::PanelOverlayLookup {
    let Some(sw) = sheet_wid.filter(|&id| id != 0) else {
        return crate::windows::PanelOverlayLookup::None;
    };
    if ax_timeout_within(scan_deadline).is_none() {
        return crate::windows::PanelOverlayLookup::Unavailable;
    }
    crate::windows::panel_service_overlay_from(
        cached_overlay_windows(overlay_windows, host_pid, scan_deadline),
        host_pid,
        sw,
    )
}

unsafe fn classify_single_element_in_sheet(
    host_pid: pid_t,
    element: &crate::ax::bindings::Ax,
    sheet_el: &crate::ax::bindings::Ax,
    sheet_wid: Option<u32>,
    preloaded_overlay: Option<crate::windows::PanelServiceOverlay>,
    overlay_windows: &OnceCell<crate::windows::PanelOverlayWindows>,
    scan_deadline: Instant,
) -> FocusedElementInSheet {
    use crate::ax::bindings::{ax_get_pid, element_of, read_optional_attr, string_of};
    use crate::ax::responsiveness::ElementTimeoutReset;

    let sheet_wid = sheet_wid.filter(|&id| id != 0);
    let element_pid = ax_get_pid(**element);
    let _element_reset = ElementTimeoutReset::new(element);
    classify_focused_element_in_sheet_with(
        host_pid,
        sheet_wid,
        element == sheet_el,
        element_pid,
        || {
            if let Some(overlay) = preloaded_overlay {
                return crate::windows::PanelOverlayLookup::Found(overlay);
            }
            lookup_remote_panel_overlay(host_pid, sheet_wid, overlay_windows, scan_deadline)
        },
        || read_window_id_within(element, scan_deadline),
        || {
            let Some(timeout) = ax_timeout_within(scan_deadline) else {
                return TopLevelRead::TimedOut;
            };
            element.set_timeout(timeout);
            match read_optional_attr(**element, "AXTopLevelUIElement") {
                Ok(Some(value)) => {
                    let Some(top) = element_of(&value) else {
                        return TopLevelRead::Other;
                    };
                    if top == *sheet_el {
                        return TopLevelRead::SameAsSheet;
                    }
                    if sheet_wid.is_some() {
                        match read_window_id_within(&top, scan_deadline) {
                            AxWidRead::Known(id) => TopLevelRead::WindowId(id),
                            AxWidRead::Absent => TopLevelRead::Other,
                            AxWidRead::TimedOut => TopLevelRead::TimedOut,
                        }
                    } else {
                        let Some(timeout) = ax_timeout_within(scan_deadline) else {
                            return TopLevelRead::TimedOut;
                        };
                        let _top_reset = ElementTimeoutReset::new(&top);
                        top.set_timeout(timeout);
                        match read_optional_attr(*top, "AXRole") {
                            Ok(Some(role)) if string_of(&role).as_deref() == Some("AXWindow") => {
                                TopLevelRead::WindowRoleWithoutId
                            }
                            Ok(_) => TopLevelRead::Other,
                            Err(_) => TopLevelRead::TimedOut,
                        }
                    }
                }
                Ok(None) => TopLevelRead::Other,
                Err(_) => TopLevelRead::TimedOut,
            }
        },
        || {
            if ax_timeout_within(scan_deadline).is_none() {
                return AxWidRead::TimedOut;
            }
            match crate::ax::exact_target::element_window_id_within(
                **element,
                Some(scan_deadline),
                None,
            ) {
                Ok(Some(owner)) if owner.own != 0 => AxWidRead::Known(owner.own),
                Ok(_) => AxWidRead::Absent,
                Err(_) => AxWidRead::TimedOut,
            }
        },
    )
}

unsafe fn focused_element_location_in_sheet(
    host_pid: pid_t,
    app: &crate::ax::bindings::Ax,
    sheet_el: &crate::ax::bindings::Ax,
    sheet_wid: Option<u32>,
    overlay_windows: &OnceCell<crate::windows::PanelOverlayWindows>,
    scan_deadline: Instant,
) -> FocusedElementInSheet {
    use crate::ax::bindings::{element_of, read_optional_attr, Ax};
    use crate::ax::responsiveness::ElementTimeoutReset;

    let sheet_wid = sheet_wid.filter(|&id| id != 0);
    let Some(timeout) = ax_timeout_within(scan_deadline) else {
        return FocusedElementInSheet::TimedOut;
    };
    let _app_reset = ElementTimeoutReset::new(app);
    app.set_timeout(timeout);
    let host_state = match read_optional_attr(**app, "AXFocusedUIElement") {
        Ok(Some(value)) => match element_of(&value) {
            Some(el) => HostFocusedElement::Present(el),
            None => HostFocusedElement::Absent,
        },
        Ok(None) => HostFocusedElement::Absent,
        Err(_) => HostFocusedElement::TimedOut,
    };
    resolve_focused_element_location_in_sheet_with(
        host_state,
        || lookup_remote_panel_overlay(host_pid, sheet_wid, overlay_windows, scan_deadline),
        |element| {
            classify_single_element_in_sheet(
                host_pid,
                &element,
                sheet_el,
                sheet_wid,
                None,
                overlay_windows,
                scan_deadline,
            )
        },
        |overlay| {
            if ax_timeout_within(scan_deadline).is_none() {
                return FocusedElementInSheet::TimedOut;
            }
            let Some(service_app) = Ax::app(overlay.pid) else {
                return FocusedElementInSheet::AbsentOrUnknown;
            };
            let _svc_reset = ElementTimeoutReset::new(&service_app);
            classify_remote_service_focus_with(
                &overlay,
                || {
                    let Some(timeout) = ax_timeout_within(scan_deadline) else {
                        return Some(AxWidRead::TimedOut);
                    };
                    service_app.set_timeout(timeout);
                    match read_optional_attr(*service_app, "AXFocusedWindow") {
                        Ok(Some(value)) => {
                            element_of(&value).map(|win| read_window_id_within(&win, scan_deadline))
                        }
                        Ok(None) => None,
                        Err(_) => Some(AxWidRead::TimedOut),
                    }
                },
                || {
                    let Some(timeout) = ax_timeout_within(scan_deadline) else {
                        return HostFocusedElement::TimedOut;
                    };
                    service_app.set_timeout(timeout);
                    match read_optional_attr(*service_app, "AXFocusedUIElement") {
                        Ok(Some(value)) => match element_of(&value) {
                            Some(el) => HostFocusedElement::Present(el),
                            None => HostFocusedElement::Absent,
                        },
                        Ok(None) => HostFocusedElement::Absent,
                        Err(_) => HostFocusedElement::TimedOut,
                    }
                },
                |remote_el| {
                    classify_single_element_in_sheet(
                        host_pid,
                        &remote_el,
                        sheet_el,
                        sheet_wid,
                        Some(overlay.clone()),
                        overlay_windows,
                        scan_deadline,
                    )
                },
            )
        },
    )
}

fn probe_foreground_focus(
    pid: pid_t,
    wid: u32,
    poll_deadline: Option<Instant>,
    scan_budget: Duration,
    scan_cap: Option<Instant>,
) -> ForegroundTargetReadiness {
    use crate::ax::bindings::{
        ax_get_window_id_checked, element_of, inline_editor_open_within, read_optional_attr,
        string_of, Ax,
    };
    use crate::ax::exact_target::{owning_window_id, owning_window_id_with_timeout, AxWindowId};
    use crate::ax::responsiveness::{
        classify_ipc_error, ElementTimeoutReset, AX_MESSAGING_TIMEOUT_SECONDS,
    };

    let context = Dispatch::current();
    let strict_errors = poll_deadline.is_some();
    let indeterminate = || ForegroundTargetReadiness::Indeterminate {
        focused: None,
        sheet_wid: None,
    };
    let on_screen = OnceCell::new();
    let overlay_windows = OnceCell::new();

    if strict_errors && context.check().is_err() {
        return indeterminate();
    }
    let app = match poll_deadline {
        Some(deadline) => {
            let Some(timeout) = ax_timeout_within(deadline) else {
                return indeterminate();
            };
            Ax::app_within(pid, timeout)
        }
        None => Ax::app(pid),
    };
    let Some(app) = app else {
        return ForegroundTargetReadiness::NotFocused { focused: None };
    };
    let _app_reset = ElementTimeoutReset::new(&app);
    let applied_app = match poll_deadline {
        Some(deadline) => {
            let Some(timeout) = ax_timeout_within(deadline) else {
                return indeterminate();
            };
            app.set_timeout(timeout);
            timeout
        }
        None => AX_MESSAGING_TIMEOUT_SECONDS,
    };
    let started = Instant::now();
    let focused_el = match unsafe { read_optional_attr(*app, "AXFocusedWindow") } {
        Ok(value) => value.and_then(|v| unsafe { element_of(&v) }),
        Err(error) => {
            if strict_errors
                || classify_ipc_error(
                    error,
                    started.elapsed(),
                    applied_app,
                    poll_deadline,
                    Instant::now(),
                )
                .is_some()
                || poll_deadline.is_some_and(|d| Instant::now() >= d)
            {
                return indeterminate();
            }
            None
        }
    };
    if let Some(focused_el) = focused_el {
        let _focused_reset = ElementTimeoutReset::new(&focused_el);
        let applied_focused = match poll_deadline {
            Some(deadline) => {
                let Some(timeout) = ax_timeout_within(deadline) else {
                    return indeterminate();
                };
                focused_el.set_timeout(timeout);
                timeout
            }
            None => AX_MESSAGING_TIMEOUT_SECONDS,
        };
        let started = Instant::now();
        let role = match unsafe { read_optional_attr(*focused_el, "AXRole") } {
            Ok(value) => value.and_then(|v| string_of(&v)),
            Err(error) => {
                if strict_errors
                    || classify_ipc_error(
                        error,
                        started.elapsed(),
                        applied_focused,
                        poll_deadline,
                        Instant::now(),
                    )
                    .is_some()
                    || poll_deadline.is_some_and(|d| Instant::now() >= d)
                {
                    return indeterminate();
                }
                None
            }
        };
        let (focused_id, focused_is_sheet) = match role.as_deref() {
            Some("AXWindow") => {
                let applied_wid = match poll_deadline {
                    Some(deadline) => {
                        let Some(timeout) = ax_timeout_within(deadline) else {
                            return indeterminate();
                        };
                        focused_el.set_timeout(timeout);
                        timeout
                    }
                    None => AX_MESSAGING_TIMEOUT_SECONDS,
                };
                let started = Instant::now();
                let id = match unsafe { ax_get_window_id_checked(*focused_el) } {
                    Ok(id) => id,
                    Err(error) => {
                        if strict_errors
                            || classify_ipc_error(
                                error,
                                started.elapsed(),
                                applied_wid,
                                poll_deadline,
                                Instant::now(),
                            )
                            .is_some()
                            || poll_deadline.is_some_and(|d| Instant::now() >= d)
                        {
                            return indeterminate();
                        }
                        None
                    }
                };
                (id.map(AxWindowId::window), false)
            }
            other => {
                let id = match poll_deadline {
                    Some(deadline) => {
                        let Some(timeout) = ax_timeout_within(deadline) else {
                            return indeterminate();
                        };
                        let resolved =
                            unsafe { owning_window_id_with_timeout(*focused_el, timeout) };
                        if resolved.is_none()
                            && (Instant::now() >= deadline || other == Some("AXSheet"))
                        {
                            return indeterminate();
                        }
                        resolved
                    }
                    None => unsafe { owning_window_id(*focused_el) },
                };
                let is_sheet =
                    other == Some("AXSheet") || id.is_some_and(|window| window.own != window.root);
                (id, is_sheet)
            }
        };
        if let Some(id) = focused_id {
            // Compute the sheet scan deadline fresh after `AXFocusedWindow` and
            // `AXRole` (so slow initial reads do not silently exhaust the scan
            // budget), while still clamping to `scan_cap` and `poll_deadline`.
            let scan_deadline = fresh_scan_deadline(
                Instant::now(),
                scan_budget,
                scan_cap,
                poll_deadline,
                context.check().is_err(),
                |d| context.limit(d),
            );
            let focused_sheet_wid = if !focused_is_sheet {
                None
            } else if id.own != id.root {
                Some(id.own).filter(|&s| s != 0)
            } else {
                let Some(timeout) = ax_timeout_within(scan_deadline) else {
                    return ForegroundTargetReadiness::Indeterminate {
                        focused: Some(id),
                        sheet_wid: None,
                    };
                };
                focused_el.set_timeout(timeout);
                let started = Instant::now();
                match unsafe { ax_get_window_id_checked(*focused_el) } {
                    Ok(sheet_id) => sheet_id.filter(|&s| s != 0),
                    Err(error)
                        if classify_ipc_error(
                            error,
                            started.elapsed(),
                            timeout,
                            Some(scan_deadline),
                            Instant::now(),
                        )
                        .is_some()
                            || Instant::now() >= scan_deadline =>
                    {
                        return ForegroundTargetReadiness::Indeterminate {
                            focused: Some(id),
                            sheet_wid: None,
                        };
                    }
                    Err(_) => None,
                }
            };
            return classify_foreground_focus(
                wid,
                Some(id),
                focused_is_sheet,
                focused_sheet_wid,
                |match_wid| {
                    let gate = if !focused_is_sheet {
                        let snapshot = cached_on_screen(&on_screen);
                        match match_wid {
                            Some(target) => target_may_be_sheet_attached_to(
                                pid,
                                target,
                                id.own,
                                snapshot,
                                &overlay_windows,
                                scan_deadline,
                            ),
                            None => window_may_have_attached_sheet(
                                pid,
                                id.own,
                                snapshot,
                                &overlay_windows,
                                scan_deadline,
                            ),
                        }
                    } else if let Some(target) = match_wid {
                        let snapshot = cached_on_screen(&on_screen);
                        target_may_be_sheet_attached_to(
                            pid,
                            target,
                            id.own,
                            snapshot,
                            &overlay_windows,
                            scan_deadline,
                        )
                    } else {
                        SheetGate::MayHaveSheet
                    };
                    match gate {
                        SheetGate::Clear => return SheetScan::Clear,
                        SheetGate::Incomplete => return SheetScan::Incomplete,
                        SheetGate::MayHaveSheet => {}
                    }
                    unsafe { attached_sheet_id_within(*focused_el, match_wid, scan_deadline) }
                },
                || unsafe { read_optional_bool_within(&app, "AXFrontmost", scan_deadline) },
                || unsafe { read_optional_bool_within(&focused_el, "AXFocused", scan_deadline) },
                || unsafe {
                    focused_element_location_in_sheet(
                        pid,
                        &app,
                        &focused_el,
                        focused_sheet_wid,
                        &overlay_windows,
                        scan_deadline,
                    )
                },
                || SheetScan::Clear,
            );
        }
    }
    if poll_deadline.is_some_and(|d| Instant::now() >= d || context.check().is_err()) {
        return indeterminate();
    }
    // Finder's inline rename editor belongs to this window even when the
    // app omits AXFocusedWindow. Keep the lookup bounded to `poll_deadline`
    // (or `scan_cap`) so an expired probe never falls through to an unbounded
    // read.
    let inline_deadline = poll_deadline.or(scan_cap).map(|d| {
        if poll_deadline.is_some() {
            d
        } else {
            context.limit(d)
        }
    });
    match inline_editor_open_within(pid, wid, inline_deadline) {
        Ok(true) => {
            return ForegroundTargetReadiness::Ready {
                focused: AxWindowId::window(wid),
            };
        }
        Ok(false) => {}
        Err(_) => return indeterminate(),
    }
    let scan_deadline = fresh_scan_deadline(
        Instant::now(),
        scan_budget,
        scan_cap,
        poll_deadline,
        context.check().is_err(),
        |d| context.limit(d),
    );
    classify_foreground_focus(
        wid,
        None,
        false,
        None,
        |_| SheetScan::Clear,
        || SheetFocusedRead::Absent,
        || SheetFocusedRead::Absent,
        || FocusedElementInSheet::AbsentOrUnknown,
        || unsafe {
            attached_sheet_for_unfocused_target(
                pid,
                &app,
                wid,
                &on_screen,
                &overlay_windows,
                scan_deadline,
                strict_errors,
            )
        },
    )
}

fn await_attached_sheet_ready(
    initial: ForegroundTargetReadiness,
    initial_epoch: u64,
    pid: pid_t,
    wid: u32,
    context: &Dispatch,
    is_front: impl FnMut() -> bool,
) -> anyhow::Result<SheetWaitOutcome> {
    let now = Instant::now();
    let deadline = context.limit(now + ATTACHED_SHEET_SETTLE_TIMEOUT);
    let timeout = deadline.saturating_duration_since(now);
    let before_epoch = Cell::new(initial_epoch);
    await_attached_sheet_ready_with(
        initial,
        timeout,
        ATTACHED_SHEET_ELEMENT_GRACE,
        ATTACHED_SHEET_POLL_INTERVAL,
        || context.check(),
        is_front,
        || {
            before_epoch.set(desktop().snapshot().epoch);
            let now = Instant::now();
            if context.check().is_err() {
                return ForegroundTargetReadiness::Indeterminate {
                    focused: None,
                    sheet_wid: None,
                };
            }
            // Ensure the final probe executed at `deadline` still gets one
            // minimum-bounded AX read; any timeout or incomplete scan inside it
            // returns `Indeterminate` rather than false `Ready` or `NotFocused`.
            let final_grace = Duration::from_secs_f32(
                crate::ax::responsiveness::MIN_AX_MESSAGING_TIMEOUT_SECONDS,
            );
            let read_deadline = deadline.max(now + final_grace);
            probe_foreground_focus(
                pid,
                wid,
                Some(read_deadline),
                FOREGROUND_SHEET_SCAN_BUDGET,
                None,
            )
        },
        Instant::now,
        |step_deadline, step_tick| {
            let started = Instant::now();
            let wake_limit = step_deadline.min(started + step_tick);
            let floor = attached_sheet_wait_floor(started, wake_limit, ATTACHED_SHEET_MIN_POLL_GAP);
            desktop().changed_after(before_epoch.get(), wake_limit);
            if context.check().is_ok() {
                let after = Instant::now();
                if after < floor {
                    std::thread::sleep(floor - after);
                }
            }
        },
    )
}

fn read_foreground_focus(
    pid: pid_t,
    wid: u32,
    poll_deadline: Option<Instant>,
    scan_cap: Option<Instant>,
) -> (ForegroundTargetReadiness, u64) {
    let epoch = desktop().snapshot().epoch;
    (
        probe_foreground_focus(
            pid,
            wid,
            poll_deadline,
            FOREGROUND_SHEET_SCAN_BUDGET,
            scan_cap,
        ),
        epoch,
    )
}

/// One exact window to bring in front for one delivery.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ForegroundTarget {
    pub(crate) pid: pid_t,
    pub(crate) window: u32,
    /// Input goes out on the global HID queue, which carries no pid: both the
    /// front process and its exact key window must be proven, or nothing is
    /// sent. Otherwise fronting only assists a pid-addressed delivery.
    pub(crate) hid: bool,
    /// The same request already read that `pid` owns the window, so only the
    /// PSN lookup confirms it again.
    pub(crate) owner_verified: bool,
}

impl ForegroundTarget {
    /// The window comes forward to help input that is addressed to its pid.
    pub(crate) fn assist(pid: pid_t, window: u32) -> Self {
        Self {
            pid,
            window,
            hid: false,
            owner_verified: false,
        }
    }

    /// The window comes forward to take global HID input.
    pub(crate) fn hid(pid: pid_t, window: u32) -> Self {
        Self {
            hid: true,
            ..Self::assist(pid, window)
        }
    }
}

/// The exact window in front, for as long as one call needs it. Dropping it
/// hands the previous front process and key window back.
pub(crate) struct ForegroundHold {
    target: ForegroundTarget,
    held: Held,
}

enum Held {
    /// Without the private SPI a pid-addressed delivery still reaches the app.
    Unassisted,
    /// The desktop is the agent's: nothing is handed back.
    Direct {
        exact: bool,
        psn: Psn,
        allow_key_without_element: Option<u32>,
    },
    /// Inside another hold of the same window.
    Nested,
    /// Dropped in this order: the handback, then the turn.
    Borrowed {
        worker: Worker,
        psn: Psn,
        allow_key_without_element: Option<u32>,
        _turn: Option<Turn>,
    },
}

impl ForegroundHold {
    pub(crate) fn acquire(target: ForegroundTarget) -> anyhow::Result<Self> {
        let ForegroundTarget { pid, window, .. } = target;
        Self::acquire_with(target, || crate::windows::resolve_window_owner(pid, window))
    }

    fn acquire_with(
        target: ForegroundTarget,
        owner_of: impl Fn() -> crate::windows::WindowOwner,
    ) -> anyhow::Result<Self> {
        let ForegroundTarget {
            pid,
            window: wid,
            hid,
            owner_verified,
        } = target;
        let hold = |held| Self { target, held };
        let context = Dispatch::current();
        context.check()?;
        if hid && !owner_verified {
            check_window_owner_from(pid, wid, owner_of())?;
        }
        let direct = cua_driver_core::desktop_state::DesktopMode::foreground();
        let turn = (!direct).then(Turn::take);
        let (Some(set), Some(previous)) = (set_front_process_fn(), front_psn()) else {
            if hid && owner_verified {
                check_window_owner_from(pid, wid, owner_of())?;
            }
            anyhow::ensure!(!hid, "foreground HID delivery is unavailable");
            return Ok(hold(Held::Unassisted));
        };
        let psn = resolve_activation_psn_with(
            pid,
            wid,
            hid,
            owner_verified,
            lookup_window_psn(wid),
            pid_of,
            &owner_of,
            || process_psn_for_pid(pid),
        )?;
        let Some(psn) = psn else {
            anyhow::ensure!(!hid, "foreground HID delivery is unavailable");
            return Ok(hold(Held::Unassisted));
        };
        // Never front an already exact Chromium renderer again, as that discards
        // its current text responder. When an attached sheet is still attaching
        // (AXSheet already present before it takes key focus), wait for it to
        // settle before starting a focus loan or posting input so an
        // AXFocusedWindowChanged transition neither drops input nor revokes the loan.
        let (mut readiness, initial_epoch) = read_foreground_focus(pid, wid, None, None);
        let mut allow_key_without_element = None;
        if previous == psn && readiness.needs_sheet_wait() {
            match await_attached_sheet_ready(readiness, initial_epoch, pid, wid, &context, || {
                front_psn() == Some(psn)
            })? {
                SheetWaitOutcome::Ready {
                    focused,
                    key_without_element,
                } => {
                    readiness = ForegroundTargetReadiness::Ready { focused };
                    allow_key_without_element = key_without_element;
                }
                SheetWaitOutcome::NotFocused { focused } => {
                    readiness = ForegroundTargetReadiness::NotFocused { focused };
                }
                SheetWaitOutcome::FocusLost => {
                    anyhow::bail!(Refusal::new(
                        RefusalCode::ForegroundUnavailable,
                        "focus changed before activation",
                    ));
                }
                SheetWaitOutcome::TimedOut { sheet_wid } => {
                    anyhow::bail!(Refusal::new(
                        RefusalCode::ForegroundUnavailable,
                        sheet_not_ready_message(sheet_wid),
                    ));
                }
            }
        }
        let current_key = readiness.focused_window();
        let exact = readiness.is_ready() && keeps_exact_focus(previous, psn, current_key, wid);
        let key_wid = readiness.preferred_key_wid(wid);
        if direct {
            // No handback, process inventory, or previous key-window query. A global
            // HID event still needs an exact destination, and only polls when an
            // attached sheet is actively transitioning.
            if !exact {
                anyhow::ensure!(
                    return_key_to(pid, key_wid),
                    "WindowServer rejected foreground activation"
                );
            }
            return Ok(hold(Held::Direct {
                exact,
                psn,
                allow_key_without_element,
            }));
        }
        if turn.as_ref().is_some_and(|turn| turn.nested) {
            anyhow::ensure!(exact, "nested foreground action changed window");
            return Ok(hold(Held::Nested));
        }
        let previous_pid =
            pid_of(previous).ok_or_else(|| anyhow::anyhow!("unknown prior front process"))?;
        let previous_key = if previous_pid == pid {
            current_key
        } else {
            crate::ax::bindings::focused_window_id_of_pid(previous_pid)
        };
        let prior = Window {
            pid: previous_pid as u32,
            id: previous_key.map_or(0, |w| w.own.into()),
        };
        let target = loan_target_window(pid, wid, key_wid, context.focus_guard());
        let worker = Worker::begin(
            target,
            prior,
            if exact { Mode::Active } else { Mode::Borrowed },
            move |_| {
                if exact || front_psn() != Some(psn) {
                    return Ok(());
                }
                // A menu can be posted on the following run-loop turn. Returning
                // focus would dismiss it. The final check shares both loan limits.
                let menu =
                    || crate::windows::menu_window_ids(pid).is_some_and(|ids| !ids.is_empty());
                if desktop().confirm(desktop().guard_until(Duration::from_millis(75)), menu)
                    || front_psn() != Some(psn)
                {
                    return Ok(());
                }
                invalidate_primed_key_windows();
                let status = unsafe { set(&previous, prior.id as u32, 0x400) };
                invalidate_primed_key_windows();
                crate::apps::invalidate_frontmost_pid_cache();
                // `_SLPSSetFrontProcessWithOptions` moves the front process, not
                // AppKit's key window; restoring a sibling window of the same app
                // must explicitly make and raise the prior window key again.
                if status == 0 && prior.id != 0 && previous_pid == pid {
                    make_exact_window_key(previous_pid, prior.id as u32);
                    crate::ax::bindings::raise_exact_window_of_pid(previous_pid, prior.id as u32);
                }
                let restored = status == 0
                    && settles(Instant::now() + Duration::from_millis(250), || {
                        front_psn() == Some(previous)
                            && (prior.id == 0 || window_focused(previous_pid, prior.id as u32))
                    });
                anyhow::ensure!(
                    restored,
                    "WindowServer did not confirm the prior foreground window"
                );
                Ok(())
            },
        )?;
        if !exact && worker.first {
            context.check()?;
            anyhow::ensure!(
                front_psn() == Some(previous),
                "focus changed before activation"
            );
            // `key_wid` already names the innermost attached sheet when one is
            // present on `wid`, so we don't steal key status back to the blocked
            // parent window.
            let front = || {
                invalidate_primed_key_windows();
                let status = unsafe { set(&psn, key_wid, 0x400) };
                invalidate_primed_key_windows();
                crate::apps::invalidate_frontmost_pid_cache();
                make_exact_window_key(pid, key_wid);
                crate::ax::bindings::raise_exact_window_of_pid(pid, key_wid);
                status == 0
            };
            let last_state = Cell::new(readiness);
            let last_epoch = Cell::new(initial_epoch);
            let known_sheet_wid = Cell::new(readiness.sheet_window_id());
            let settle_cap = Cell::new(activation_end());
            let fronted = || {
                if front_psn() != Some(psn) {
                    return false;
                }
                let (state, epoch) = read_foreground_focus(pid, wid, None, Some(settle_cap.get()));
                if let Some(id) = state.sheet_window_id() {
                    known_sheet_wid.set(Some(id));
                }
                last_state.set(state);
                last_epoch.set(epoch);
                state.is_ready() || state.needs_sheet_wait()
            };
            anyhow::ensure!(front(), "WindowServer rejected foreground activation");
            let mut observed = settles(settle_cap.get(), fronted);
            if !observed {
                if hid {
                    check_window_owner_from(pid, wid, owner_of())?;
                }
                front();
                settle_cap.set(activation_end());
                observed = settles(settle_cap.get(), fronted);
            }
            if observed && last_state.get().needs_sheet_wait() {
                match await_attached_sheet_ready(
                    last_state
                        .get()
                        .with_fallback_sheet_wid(known_sheet_wid.get()),
                    last_epoch.get(),
                    pid,
                    wid,
                    &context,
                    || front_psn() == Some(psn),
                )? {
                    SheetWaitOutcome::Ready {
                        key_without_element,
                        ..
                    } => {
                        allow_key_without_element = key_without_element;
                    }
                    SheetWaitOutcome::TimedOut { sheet_wid } => {
                        anyhow::bail!(Refusal::new(
                            RefusalCode::ForegroundUnavailable,
                            sheet_not_ready_message(sheet_wid),
                        ));
                    }
                    SheetWaitOutcome::FocusLost => {
                        anyhow::bail!(Refusal::new(
                            RefusalCode::ForegroundUnavailable,
                            "focus changed before foreground delivery",
                        ));
                    }
                    SheetWaitOutcome::NotFocused { .. } => {}
                }
            }
        }
        context.check()?;
        Ok(hold(Held::Borrowed {
            worker,
            psn,
            allow_key_without_element,
            _turn: turn,
        }))
    }

    /// Whether the window was fronted. `false` leaves the delivery to the pid.
    pub(crate) fn assisted(&self) -> bool {
        !matches!(self.held, Held::Unassisted)
    }

    /// Prove once more that the target has the focus, and run `action`. What
    /// the target needs first (enablement, element focus, a settle) belongs
    /// before this call, while the loan is still being acquired.
    pub(crate) fn send<T>(&self, action: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        let ForegroundTarget {
            pid, window, hid, ..
        } = self.target;
        let context = Dispatch::current();
        match &self.held {
            Held::Unassisted => action(),
            Held::Direct {
                exact,
                psn,
                allow_key_without_element,
            } => {
                if !exact && hid {
                    let (mut final_state, epoch) = read_foreground_focus(pid, window, None, None);
                    if front_psn() == Some(*psn) && final_state.needs_sheet_wait() {
                        match await_attached_sheet_ready(
                            final_state,
                            epoch,
                            pid,
                            window,
                            &context,
                            || front_psn() == Some(*psn),
                        )? {
                            SheetWaitOutcome::Ready { focused, .. } => {
                                final_state = ForegroundTargetReadiness::Ready { focused };
                            }
                            SheetWaitOutcome::NotFocused { focused } => {
                                final_state = ForegroundTargetReadiness::NotFocused { focused };
                            }
                            SheetWaitOutcome::FocusLost => {
                                anyhow::bail!(not_focused(String::new()));
                            }
                            SheetWaitOutcome::TimedOut { sheet_wid } => {
                                anyhow::bail!(Refusal::new(
                                    RefusalCode::ForegroundUnavailable,
                                    sheet_not_ready_message(sheet_wid),
                                ));
                            }
                        }
                    }
                    let focused_ok = foreground_readiness_allows_delivery(
                        window,
                        hid,
                        final_state,
                        *allow_key_without_element,
                    )
                    .map_err(|msg| Refusal::new(RefusalCode::ForegroundUnavailable, msg))?;
                    anyhow::ensure!(
                        front_psn() == Some(*psn) && focused_ok,
                        not_focused(String::new())
                    );
                }
                context.admit()?;
                deliver_then_repin_overlay(action)
            }
            Held::Nested => {
                context.admit()?;
                action()
            }
            Held::Borrowed {
                worker,
                psn,
                allow_key_without_element,
                ..
            } => {
                context.check()?;
                // Keep any attached-sheet scan inside `worker.validate` strictly within
                // `VALIDATE_LIMIT` across retries.
                let validate_deadline = Instant::now() + VALIDATE_LIMIT;
                deliver_then_repin_overlay(|| {
                    worker
                        .validate(|| {
                            let (state, _) =
                                read_foreground_focus(pid, window, None, Some(validate_deadline));
                            let focused_ok = foreground_readiness_allows_delivery(
                                window,
                                hid,
                                state,
                                *allow_key_without_element,
                            )
                            .map_err(|msg| Refusal::new(RefusalCode::ForegroundUnavailable, msg))?;
                            anyhow::ensure!(
                                front_psn() == Some(*psn) && focused_ok,
                                not_focused(focus_failure_hint(pid, window))
                            );
                            Ok(())
                        })
                        .and_then(|()| worker.run(action))
                })
            }
        }
    }
}

/// No input was sent: the window isn't the one that would take it.
fn not_focused(hint: String) -> Refusal {
    let detail = format!("the window did not get the focus{hint}");
    Refusal::new(RefusalCode::ForegroundUnavailable, detail)
}

fn deliver_then_repin_overlay<T>(action: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
    let result = action();
    crate::cursor::overlay::request_repin();
    result
}

/// The target's exact window already has focus, so fronting it would only
/// disturb it.
fn keeps_exact_focus(
    front: Psn,
    target: Psn,
    focused: Option<crate::ax::exact_target::AxWindowId>,
    wid: u32,
) -> bool {
    front == target && focused.is_some_and(|focused| focused.is(wid))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax::exact_target::AxWindowId;

    #[test]
    fn exact_existing_focus_avoids_reactivation() {
        let psn = [1, 2, 3, 4, 5, 6, 7, 8];
        assert!(keeps_exact_focus(
            psn,
            psn,
            Some(AxWindowId::window(42)),
            42
        ));
    }

    #[test]
    fn a_focused_sheet_avoids_reactivation_for_the_sheet_and_its_window() {
        let psn = [1, 2, 3, 4, 5, 6, 7, 8];
        let sheet = Some(AxWindowId::sheet(43, 42));
        assert!(keeps_exact_focus(psn, psn, sheet, 42));
        assert!(keeps_exact_focus(psn, psn, sheet, 43));
        assert!(!keeps_exact_focus(psn, psn, sheet, 41));
    }

    #[test]
    fn process_or_window_uncertainty_requires_guarded_activation() {
        let target = [1, 2, 3, 4, 5, 6, 7, 8];
        let other = [8, 7, 6, 5, 4, 3, 2, 1];
        let window = |id| Some(AxWindowId::window(id));
        assert!(!keeps_exact_focus(other, target, window(42), 42));
        assert!(!keeps_exact_focus(target, target, window(41), 42));
        assert!(!keeps_exact_focus(target, target, None, 42));
    }

    fn sheet_test_desc(
        window_id: u32,
        pid: i32,
        layer: i32,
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
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        }
    }

    #[test]
    fn non_sheet_focused_window_is_ready_with_zero_extra_sheet_probes() {
        let mut sheet_checks = 0usize;
        let state = classify_foreground_focus(
            42,
            Some(AxWindowId::window(42)),
            false,
            None,
            |match_wid| {
                assert_eq!(match_wid, None);
                sheet_checks += 1;
                SheetScan::Clear
            },
            || panic!("must not read AXFrontmost on a non-sheet window"),
            || panic!("must not read AXFocused on a non-sheet window"),
            || panic!("must not read AXFocusedUIElement on a non-sheet window"),
            || panic!("must not scan AXWindows when AXFocusedWindow is already clear"),
        );
        assert_eq!(sheet_checks, 1);
        assert_eq!(
            state,
            ForegroundTargetReadiness::Ready {
                focused: AxWindowId::window(42),
            }
        );
        assert_eq!(state.preferred_key_wid(42), 42);
        assert!(!state.needs_sheet_wait());

        let outcome = await_attached_sheet_ready_with(
            state,
            ATTACHED_SHEET_SETTLE_TIMEOUT,
            ATTACHED_SHEET_ELEMENT_GRACE,
            ATTACHED_SHEET_POLL_INTERVAL,
            || panic!("ready non-sheet window must not check cancellation inside wait"),
            || panic!("ready non-sheet window must not poll front process"),
            || panic!("ready non-sheet window must not re-read AX"),
            || panic!("ready non-sheet window must not read clock"),
            |_, _| panic!("ready non-sheet window must not wait"),
        )
        .expect("ready without waiting");
        assert_eq!(
            outcome,
            SheetWaitOutcome::Ready {
                focused: AxWindowId::window(42),
                key_without_element: None,
            }
        );
    }

    #[test]
    fn attached_sheet_readiness_classifies_transition_incomplete_and_nested_states() {
        let parent = AxWindowId::window(42);
        let sheet = AxWindowId::sheet(43, 42);

        // Parent still holds AXFocusedWindow while sheet 43 is already attached.
        let parent_blocked = classify_foreground_focus(
            42,
            Some(parent),
            false,
            None,
            |_| SheetScan::Found(Some(43)),
            || panic!("must not read AXFrontmost on blocked parent"),
            || panic!("must not read AXFocused on blocked parent"),
            || panic!("must not read AXFocusedUIElement on blocked parent"),
            || panic!("must not run unfocused target scan"),
        );
        assert_eq!(
            parent_blocked,
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(parent),
                sheet_wid: Some(43),
            }
        );
        assert_eq!(parent_blocked.preferred_key_wid(42), 43);

        // Incomplete scan on focused parent stays Indeterminate, never false Ready.
        let parent_incomplete = classify_foreground_focus(
            42,
            Some(parent),
            false,
            None,
            |_| SheetScan::Incomplete,
            || panic!("must not read AXFrontmost on non-sheet parent"),
            || panic!("must not read AXFocused on non-sheet parent"),
            || panic!("must not read AXFocusedUIElement on non-sheet parent"),
            || panic!("must not run unfocused target scan"),
        );
        assert_eq!(
            parent_incomplete,
            ForegroundTargetReadiness::Indeterminate {
                focused: Some(parent),
                sheet_wid: None,
            }
        );
        assert!(parent_incomplete.needs_sheet_wait());
        assert!(foreground_readiness_allows_delivery(42, true, parent_incomplete, None).is_err());

        // Sheet holds AXFocusedWindow while app has not finished activating
        // (`AXFrontmost == false`): still checks nested sheets, skips
        // AXFocusedUIElement and AXFocused.
        let mut nested_checked = false;
        let inactive = classify_foreground_focus(
            42,
            Some(sheet),
            true,
            Some(43),
            |_| {
                nested_checked = true;
                SheetScan::Clear
            },
            || SheetFocusedRead::Known(false),
            || panic!("must skip AXFocused while app reports AXFrontmost=false"),
            || panic!("must skip AXFocusedUIElement while app reports AXFrontmost=false"),
            || SheetScan::Clear,
        );
        assert!(nested_checked);
        assert_eq!(
            inactive,
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(sheet),
                sheet_wid: Some(43),
            }
        );

        // Outer sheet while app is inactive and deeper nested sheet 44 is
        // attached: preferred_key_wid must target innermost sheet 44.
        let grey_nested = classify_foreground_focus(
            42,
            Some(sheet),
            true,
            Some(43),
            |_| SheetScan::Found(Some(44)),
            || SheetFocusedRead::Known(false),
            || SheetFocusedRead::Known(false),
            || panic!("must skip AXFocusedUIElement while nested sheet is attached"),
            || SheetScan::Clear,
        );
        assert_eq!(
            grey_nested,
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(sheet),
                sheet_wid: Some(44),
            }
        );
        assert_eq!(grey_nested.preferred_key_wid(42), 44);

        // Active sheet with a focused descendant (child control or NSRemoteView)
        // is Ready without reading AXFocused on the AXSheet (AppKit sets
        // AXFocused == false on an AXSheet whenever a descendant is first
        // responder), whether addressed by parent or sheet window_id.
        for target_wid in [42, 43] {
            let child_focused = classify_foreground_focus(
                target_wid,
                Some(sheet),
                true,
                Some(43),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Known(true),
                || panic!("must not fail on AXSheet AXFocused when AXFocusedUIElement is inside"),
                || FocusedElementInSheet::Inside,
                || SheetScan::Clear,
            );
            assert_eq!(
                child_focused,
                ForegroundTargetReadiness::Ready { focused: sheet }
            );
        }

        // Toolkit omitting AXFrontmost still succeeds when AXFocusedUIElement is inside.
        assert_eq!(
            classify_foreground_focus(
                42,
                Some(sheet),
                true,
                Some(43),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Absent,
                || SheetFocusedRead::Known(false),
                || FocusedElementInSheet::Inside,
                || SheetScan::Clear,
            ),
            ForegroundTargetReadiness::Ready { focused: sheet }
        );

        // Active sheet with no focused element AND AXFocused == false stays in transition.
        assert_eq!(
            classify_foreground_focus(
                42,
                Some(sheet),
                true,
                Some(43),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Known(true),
                || SheetFocusedRead::Known(false),
                || FocusedElementInSheet::AbsentOrUnknown,
                || SheetScan::Clear,
            ),
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(sheet),
                sheet_wid: Some(43),
            }
        );

        // AXFrontmost read timeout returns Indeterminate without probing focus.
        let frontmost_timeout = classify_foreground_focus(
            42,
            Some(sheet),
            true,
            Some(43),
            |_| SheetScan::Clear,
            || SheetFocusedRead::TimedOut,
            || panic!("must stop after AXFrontmost timed out"),
            || panic!("must stop after AXFrontmost timed out"),
            || SheetScan::Clear,
        );
        assert_eq!(
            frontmost_timeout,
            ForegroundTargetReadiness::Indeterminate {
                focused: Some(sheet),
                sheet_wid: Some(43),
            }
        );

        // AXFocused read timeout (when AXFocusedUIElement is absent) returns Indeterminate.
        let focused_timeout = classify_foreground_focus(
            42,
            Some(sheet),
            true,
            Some(43),
            |_| SheetScan::Clear,
            || SheetFocusedRead::Known(true),
            || SheetFocusedRead::TimedOut,
            || FocusedElementInSheet::AbsentOrUnknown,
            || SheetScan::Clear,
        );
        assert_eq!(
            focused_timeout,
            ForegroundTargetReadiness::Indeterminate {
                focused: Some(sheet),
                sheet_wid: Some(43),
            }
        );

        // Incomplete nested-sheet scan on a key sheet stays Indeterminate, never Ready.
        let nested_incomplete = classify_foreground_focus(
            42,
            Some(sheet),
            true,
            Some(43),
            |_| SheetScan::Incomplete,
            || SheetFocusedRead::Known(true),
            || SheetFocusedRead::Known(true),
            || panic!("must not read AXFocusedUIElement after incomplete nested scan"),
            || SheetScan::Clear,
        );
        assert_eq!(
            nested_incomplete,
            ForegroundTargetReadiness::Indeterminate {
                focused: Some(sheet),
                sheet_wid: Some(43),
            }
        );

        // Deeper nested sheet 44 attached to sheet 43 blocks sheet 43.
        let nested = classify_foreground_focus(
            42,
            Some(sheet),
            true,
            Some(43),
            |_| SheetScan::Found(Some(44)),
            || SheetFocusedRead::Known(true),
            || SheetFocusedRead::Known(true),
            || FocusedElementInSheet::Inside,
            || SheetScan::Clear,
        );
        assert_eq!(
            nested,
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(sheet),
                sheet_wid: Some(44),
            }
        );
        assert_eq!(nested.preferred_key_wid(42), 44);

        // AXFocusedUIElement timeout never collapses into SheetKeyWithoutElement or Ready.
        let element_timeout = classify_foreground_focus(
            42,
            Some(sheet),
            true,
            Some(43),
            |_| SheetScan::Clear,
            || SheetFocusedRead::Known(true),
            || SheetFocusedRead::Known(true),
            || FocusedElementInSheet::TimedOut,
            || SheetScan::Clear,
        );
        assert_eq!(
            element_timeout,
            ForegroundTargetReadiness::Indeterminate {
                focused: Some(sheet),
                sheet_wid: Some(43),
            }
        );

        // AXFocusedUIElement still resides outside the sheet (on the parent).
        let outside = classify_foreground_focus(
            42,
            Some(sheet),
            true,
            Some(43),
            |_| SheetScan::Clear,
            || SheetFocusedRead::Known(true),
            || SheetFocusedRead::Known(true),
            || FocusedElementInSheet::Outside,
            || SheetScan::Clear,
        );
        assert_eq!(
            outside,
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(sheet),
                sheet_wid: Some(43),
            }
        );

        // Settled sheet is ready whether addressed by parent id or sheet id.
        for target_wid in [42, 43] {
            let ready = classify_foreground_focus(
                target_wid,
                Some(sheet),
                true,
                Some(43),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Known(true),
                || SheetFocusedRead::Known(true),
                || FocusedElementInSheet::Inside,
                || SheetScan::Clear,
            );
            assert_eq!(ready, ForegroundTargetReadiness::Ready { focused: sheet });
            assert_eq!(ready.preferred_key_wid(target_wid), 43);
        }

        // Toolkit omitting AXFocused still succeeds when AXFocusedUIElement is inside.
        assert_eq!(
            classify_foreground_focus(
                42,
                Some(sheet),
                true,
                Some(43),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Known(true),
                || SheetFocusedRead::Absent,
                || FocusedElementInSheet::Inside,
                || SheetScan::Clear,
            ),
            ForegroundTargetReadiness::Ready { focused: sheet }
        );

        // Neither AXFocused nor AXFocusedUIElement confirmed -> still in transition.
        assert_eq!(
            classify_foreground_focus(
                42,
                Some(sheet),
                true,
                Some(43),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Known(true),
                || SheetFocusedRead::Absent,
                || FocusedElementInSheet::AbsentOrUnknown,
                || SheetScan::Clear,
            ),
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(sheet),
                sheet_wid: Some(43),
            }
        );

        // Confirmed-key sheet without AXFocusedUIElement enters grace state.
        assert_eq!(
            classify_foreground_focus(
                42,
                Some(sheet),
                true,
                Some(43),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Known(true),
                || SheetFocusedRead::Known(true),
                || FocusedElementInSheet::AbsentOrUnknown,
                || SheetScan::Clear,
            ),
            ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet }
        );

        // Targeting middle sheet 43 directly while parent 42 is focused and
        // inner sheet 44 is attached to 43 passes match_wid=Some(43) and yields
        // innermost sheet 44.
        let middle_direct = classify_foreground_focus(
            43,
            Some(parent),
            false,
            None,
            |match_wid| {
                assert_eq!(match_wid, Some(43));
                SheetScan::Found(Some(44))
            },
            || SheetFocusedRead::Absent,
            || SheetFocusedRead::Absent,
            || FocusedElementInSheet::AbsentOrUnknown,
            || SheetScan::Clear,
        );
        assert_eq!(
            middle_direct,
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(parent),
                sheet_wid: Some(44),
            }
        );
        assert_eq!(middle_direct.preferred_key_wid(43), 44);

        // Incomplete scan on focused parent while targeting sheet 43 directly
        // yields Indeterminate instead of aborting as NotFocused.
        assert_eq!(
            classify_foreground_focus(
                43,
                Some(parent),
                false,
                None,
                |_| SheetScan::Incomplete,
                || SheetFocusedRead::Absent,
                || SheetFocusedRead::Absent,
                || FocusedElementInSheet::AbsentOrUnknown,
                || SheetScan::Clear,
            ),
            ForegroundTargetReadiness::Indeterminate {
                focused: Some(parent),
                sheet_wid: None,
            }
        );

        // Unrelated sibling window stays NotFocused.
        assert_eq!(
            classify_foreground_focus(
                100,
                Some(AxWindowId::window(200)),
                false,
                None,
                |_| SheetScan::Clear,
                || SheetFocusedRead::Absent,
                || SheetFocusedRead::Absent,
                || FocusedElementInSheet::AbsentOrUnknown,
                || SheetScan::Clear,
            ),
            ForegroundTargetReadiness::NotFocused {
                focused: Some(AxWindowId::window(200)),
            }
        );

        // Brief AXFocusedWindow == None gap while sheet 43 is attached to parent 42.
        let gap = classify_foreground_focus(
            42,
            None,
            false,
            None,
            |_| SheetScan::Clear,
            || SheetFocusedRead::Absent,
            || SheetFocusedRead::Absent,
            || FocusedElementInSheet::AbsentOrUnknown,
            || SheetScan::Found(Some(43)),
        );
        assert_eq!(
            gap,
            ForegroundTargetReadiness::SheetInTransition {
                focused: None,
                sheet_wid: Some(43),
            }
        );
        assert_eq!(gap.preferred_key_wid(42), 43);

        // Incomplete unfocused-target scan stays Indeterminate.
        assert_eq!(
            classify_foreground_focus(
                42,
                None,
                false,
                None,
                |_| SheetScan::Clear,
                || SheetFocusedRead::Absent,
                || SheetFocusedRead::Absent,
                || FocusedElementInSheet::AbsentOrUnknown,
                || SheetScan::Incomplete,
            ),
            ForegroundTargetReadiness::Indeterminate {
                focused: None,
                sheet_wid: None,
            }
        );

        // Zero sheet id is ignored when selecting preferred key window.
        let zero_sheet = ForegroundTargetReadiness::SheetInTransition {
            focused: Some(parent),
            sheet_wid: Some(0),
        };
        assert_eq!(zero_sheet.sheet_window_id(), None);
        assert_eq!(zero_sheet.preferred_key_wid(42), 42);
    }

    #[test]
    fn await_attached_sheet_ready_polls_until_key_without_sleeping() {
        let parent = AxWindowId::window(42);
        let sheet = AxWindowId::sheet(43, 42);
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let polls = Cell::new(0usize);
        let sequence = [
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(sheet),
                sheet_wid: Some(43),
            },
            ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet },
            ForegroundTargetReadiness::Ready { focused: sheet },
        ];
        let outcome = await_attached_sheet_ready_with(
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(parent),
                sheet_wid: Some(43),
            },
            Duration::from_millis(1_000),
            Duration::from_millis(200),
            Duration::from_millis(15),
            || Ok(()),
            || true,
            || {
                let idx = polls.get();
                polls.set(idx + 1);
                sequence[idx]
            },
            || clock.get(),
            |_, step| clock.set(clock.get() + step),
        )
        .expect("sheet settled");
        assert_eq!(
            outcome,
            SheetWaitOutcome::Ready {
                focused: sheet,
                key_without_element: None,
            }
        );
        assert_eq!(polls.get(), 3);
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(45));
    }

    #[test]
    fn await_attached_sheet_ready_element_grace_resets_on_flicker_and_gates_validation() {
        let sheet = AxWindowId::sheet(43, 42);
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let polls = Cell::new(0usize);
        let outcome = await_attached_sheet_ready_with(
            ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet },
            Duration::from_millis(1_000),
            Duration::from_millis(200),
            Duration::from_millis(50),
            || Ok(()),
            || true,
            || {
                let idx = polls.get();
                polls.set(idx + 1);
                if idx == 0 {
                    // Revert to in-transition at +50 ms; grace must reset.
                    ForegroundTargetReadiness::SheetInTransition {
                        focused: Some(sheet),
                        sheet_wid: Some(43),
                    }
                } else {
                    ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet }
                }
            },
            || clock.get(),
            |_, step| clock.set(clock.get() + step),
        )
        .expect("grace completed");
        assert_eq!(
            outcome,
            SheetWaitOutcome::Ready {
                focused: sheet,
                key_without_element: Some(43),
            }
        );
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(300));

        // Validation accepts SheetKeyWithoutElement only for the exact sheet
        // whose grace expired, and rejects SheetInTransition with its id.
        let key_no_el = ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet };
        assert_eq!(
            foreground_readiness_allows_delivery(42, true, key_no_el, Some(43)),
            Ok(true)
        );
        assert!(foreground_readiness_allows_delivery(42, true, key_no_el, None).is_err());
        assert!(foreground_readiness_allows_delivery(42, true, key_no_el, Some(44)).is_err());
        let err = foreground_readiness_allows_delivery(
            42,
            true,
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(sheet),
                sheet_wid: Some(43),
            },
            Some(43),
        )
        .unwrap_err();
        assert!(err.contains("window_id 43"), "{err}");
        let indet_err = foreground_readiness_allows_delivery(
            42,
            true,
            ForegroundTargetReadiness::Indeterminate {
                focused: Some(sheet),
                sheet_wid: Some(43),
            },
            Some(43),
        )
        .unwrap_err();
        assert!(indet_err.contains("window_id 43"), "{indet_err}");
        assert_eq!(
            foreground_readiness_allows_delivery(
                42,
                true,
                ForegroundTargetReadiness::NotFocused { focused: None },
                None,
            ),
            Ok(false)
        );
        assert_eq!(
            foreground_readiness_allows_delivery(
                42,
                false,
                ForegroundTargetReadiness::NotFocused { focused: None },
                None,
            ),
            Ok(true)
        );
    }

    #[test]
    fn await_attached_sheet_ready_fails_closed_when_expired_before_grace_and_keys_grace_by_sheet() {
        let sheet43 = AxWindowId::sheet(43, 42);
        let sheet44 = AxWindowId::nested_sheet(44, 43, 42);
        let t0 = Instant::now();

        // Zero timeout on SheetKeyWithoutElement with non-zero grace must fail
        // closed as TimedOut instead of failing open as Ready.
        let expired_early = await_attached_sheet_ready_with(
            ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet43 },
            Duration::ZERO,
            Duration::from_millis(200),
            Duration::from_millis(15),
            || Ok(()),
            || true,
            || panic!("must not re-read on zero timeout"),
            || t0,
            |_, _| panic!("must not wait on zero timeout"),
        )
        .expect("fail-closed timeout");
        assert_eq!(
            expired_early,
            SheetWaitOutcome::TimedOut {
                sheet_wid: Some(43)
            }
        );

        // Entering SheetKeyWithoutElement with only 50 ms left of a 100 ms
        // budget (grace 200 ms) must also fail closed at 100 ms.
        let clock = Cell::new(t0);
        let polls = Cell::new(0usize);
        let partial_grace = await_attached_sheet_ready_with(
            ForegroundTargetReadiness::SheetInTransition {
                focused: Some(sheet43),
                sheet_wid: Some(43),
            },
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(50),
            || Ok(()),
            || true,
            || {
                polls.set(polls.get() + 1);
                ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet43 }
            },
            || clock.get(),
            |_, step| clock.set(clock.get() + step),
        )
        .expect("partial grace timeout");
        assert_eq!(
            partial_grace,
            SheetWaitOutcome::TimedOut {
                sheet_wid: Some(43)
            }
        );
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(100));

        // Switching directly from SheetKeyWithoutElement(43) to
        // SheetKeyWithoutElement(44) resets the grace clock for sheet 44.
        let clock = Cell::new(t0);
        let polls = Cell::new(0usize);
        let switched = await_attached_sheet_ready_with(
            ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet43 },
            Duration::from_millis(1_000),
            Duration::from_millis(200),
            Duration::from_millis(50),
            || Ok(()),
            || true,
            || {
                let idx = polls.get();
                polls.set(idx + 1);
                if idx < 2 {
                    ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet43 }
                } else {
                    ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet44 }
                }
            },
            || clock.get(),
            |_, step| clock.set(clock.get() + step),
        )
        .expect("sheet 44 grace completed");
        assert_eq!(
            switched,
            SheetWaitOutcome::Ready {
                focused: sheet44,
                key_without_element: Some(44),
            }
        );
        // idx 0 at +50 (43), idx 1 at +100 (43), idx 2 at +150 (44 -> reset),
        // then 200 ms grace -> +350 ms.
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(350));

        // When deadline == grace_end exactly, Ready wins.
        let clock = Cell::new(t0);
        let exact_boundary = await_attached_sheet_ready_with(
            ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet43 },
            Duration::from_millis(200),
            Duration::from_millis(200),
            Duration::from_millis(100),
            || Ok(()),
            || true,
            || ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet43 },
            || clock.get(),
            |_, step| clock.set(clock.get() + step),
        )
        .expect("exact grace boundary");
        assert_eq!(
            exact_boundary,
            SheetWaitOutcome::Ready {
                focused: sheet43,
                key_without_element: Some(43),
            }
        );
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(200));
    }

    #[test]
    fn await_attached_sheet_ready_handles_indeterminate_timeout_focus_loss_dismissal_and_cancel() {
        let sheet = AxWindowId::sheet(43, 42);
        let in_transition = ForegroundTargetReadiness::SheetInTransition {
            focused: Some(sheet),
            sheet_wid: Some(43),
        };

        // Timeout clamps exactly at deadline without hanging.
        let t0 = Instant::now();
        let clock = Cell::new(t0);
        let waits = Cell::new(0usize);
        let timed_out = await_attached_sheet_ready_with(
            in_transition,
            Duration::from_millis(100),
            Duration::from_millis(200),
            Duration::from_millis(30),
            || Ok(()),
            || true,
            || in_transition,
            || clock.get(),
            |_, step| {
                waits.set(waits.get() + 1);
                clock.set(clock.get() + step);
            },
        )
        .expect("timeout outcome");
        assert_eq!(
            timed_out,
            SheetWaitOutcome::TimedOut {
                sheet_wid: Some(43)
            }
        );
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(100));
        assert_eq!(waits.get(), 4);

        // Mid-wait Indeterminate { focused: None, sheet_wid: None } keeps
        // waiting instead of aborting as NotFocused, and preserves sheet_wid 43
        // on timeout.
        let clock = Cell::new(t0);
        let indet_timeout = await_attached_sheet_ready_with(
            in_transition,
            Duration::from_millis(90),
            Duration::from_millis(200),
            Duration::from_millis(30),
            || Ok(()),
            || true,
            || ForegroundTargetReadiness::Indeterminate {
                focused: None,
                sheet_wid: None,
            },
            || clock.get(),
            |_, step| clock.set(clock.get() + step),
        )
        .expect("indeterminate timeout");
        assert_eq!(
            indet_timeout,
            SheetWaitOutcome::TimedOut {
                sheet_wid: Some(43)
            }
        );
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(90));

        // Indeterminate recovers cleanly if a later probe returns Ready, and
        // resets any accumulated SheetKeyWithoutElement grace in between.
        let clock = Cell::new(t0);
        let polls = Cell::new(0usize);
        let recovered = await_attached_sheet_ready_with(
            ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet },
            Duration::from_millis(1_000),
            Duration::from_millis(200),
            Duration::from_millis(50),
            || Ok(()),
            || true,
            || {
                let idx = polls.get();
                polls.set(idx + 1);
                if idx == 0 {
                    ForegroundTargetReadiness::Indeterminate {
                        focused: None,
                        sheet_wid: None,
                    }
                } else {
                    ForegroundTargetReadiness::SheetKeyWithoutElement { focused: sheet }
                }
            },
            || clock.get(),
            |_, step| clock.set(clock.get() + step),
        )
        .expect("recovered after indeterminate");
        assert_eq!(
            recovered,
            SheetWaitOutcome::Ready {
                focused: sheet,
                key_without_element: Some(43),
            }
        );
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(300));

        // Zero timeout performs no wait.
        let immediate_timeout = await_attached_sheet_ready_with(
            in_transition,
            Duration::ZERO,
            Duration::from_millis(200),
            Duration::from_millis(15),
            || Ok(()),
            || true,
            || panic!("must not re-read on zero timeout"),
            || t0,
            |_, _| panic!("must not wait on zero timeout"),
        )
        .expect("immediate timeout");
        assert_eq!(
            immediate_timeout,
            SheetWaitOutcome::TimedOut {
                sheet_wid: Some(43)
            }
        );

        // Focus loss stops immediately.
        let clock = Cell::new(t0);
        let front_checks = Cell::new(0usize);
        let lost = await_attached_sheet_ready_with(
            in_transition,
            Duration::from_millis(1_000),
            Duration::from_millis(200),
            Duration::from_millis(15),
            || Ok(()),
            || {
                let n = front_checks.get();
                front_checks.set(n + 1);
                n == 0
            },
            || in_transition,
            || clock.get(),
            |_, step| clock.set(clock.get() + step),
        )
        .expect("focus lost outcome");
        assert_eq!(lost, SheetWaitOutcome::FocusLost);
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(15));

        // Dismissed sheet stops immediately as NotFocused.
        let clock = Cell::new(t0);
        let dismissed = await_attached_sheet_ready_with(
            in_transition,
            Duration::from_millis(1_000),
            Duration::from_millis(200),
            Duration::from_millis(15),
            || Ok(()),
            || true,
            || ForegroundTargetReadiness::NotFocused {
                focused: Some(AxWindowId::window(42)),
            },
            || clock.get(),
            |_, step| clock.set(clock.get() + step),
        )
        .expect("dismissed outcome");
        assert_eq!(
            dismissed,
            SheetWaitOutcome::NotFocused {
                focused: Some(AxWindowId::window(42)),
            }
        );
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(15));

        // A sheet that becomes ready on the very final read at `deadline` still succeeds.
        let clock = Cell::new(t0);
        let polls = Cell::new(0usize);
        let at_deadline = await_attached_sheet_ready_with(
            in_transition,
            Duration::from_millis(30),
            Duration::from_millis(200),
            Duration::from_millis(30),
            || Ok(()),
            || true,
            || {
                polls.set(polls.get() + 1);
                ForegroundTargetReadiness::Ready { focused: sheet }
            },
            || clock.get(),
            |_, step| clock.set(clock.get() + step),
        )
        .expect("settled at deadline");
        assert_eq!(
            at_deadline,
            SheetWaitOutcome::Ready {
                focused: sheet,
                key_without_element: None,
            }
        );
        assert_eq!(polls.get(), 1);
        assert_eq!(clock.get().duration_since(t0), Duration::from_millis(30));

        // Cancellation propagates without waiting or reading, including when it
        // fires while parked inside `wait`.
        let cancelled = await_attached_sheet_ready_with(
            in_transition,
            Duration::from_millis(1_000),
            Duration::from_millis(200),
            Duration::from_millis(15),
            || anyhow::bail!("cancelled"),
            || panic!("must not check front process when cancelled"),
            || panic!("must not read when cancelled"),
            || t0,
            |_, _| panic!("must not wait when cancelled"),
        )
        .unwrap_err();
        assert!(cancelled.to_string().contains("cancelled"), "{cancelled}");

        let cancel_flag = Cell::new(false);
        let cancelled_during_wait = await_attached_sheet_ready_with(
            in_transition,
            Duration::from_millis(1_000),
            Duration::from_millis(200),
            Duration::from_millis(15),
            || {
                if cancel_flag.get() {
                    anyhow::bail!("cancelled mid-wait")
                } else {
                    Ok(())
                }
            },
            || true,
            || panic!("must not issue read after cancellation during wait"),
            || t0,
            |_, _| cancel_flag.set(true),
        )
        .unwrap_err();
        assert!(
            cancelled_during_wait
                .to_string()
                .contains("cancelled mid-wait"),
            "{cancelled_during_wait}"
        );
    }

    #[test]
    fn windowserver_sheet_gate_skips_unrelated_windows_and_fails_closed() {
        let w42 = sheet_test_desc(42, 100, 0, true);
        let w99 = sheet_test_desc(99, 100, 0, true);
        let s43 = sheet_test_desc(43, 100, 0, true);
        let s44 = sheet_test_desc(44, 100, 0, true);
        let s100 = sheet_test_desc(100, 100, crate::windows::MODAL_PANEL_LAYER, true);
        let modal = sheet_test_desc(55, 100, crate::windows::MODAL_PANEL_LAYER, true);
        let other_pid = sheet_test_desc(77, 200, 0, true);
        let neg_layer = sheet_test_desc(88, 100, -10, true);
        let tiny = crate::windows::WindowDescription {
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 1.0,
                height: 1.0,
            },
            ..sheet_test_desc(89, 100, 0, true)
        };

        // Null WindowServer snapshot or missing parent window fails closed.
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                None,
                |_| panic!("must not query parent on null snapshot"),
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::MayHaveSheet
        );
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(std::slice::from_ref(&w99)),
                |_| Some(None),
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::MayHaveSheet
        );
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                0,
                Some(std::slice::from_ref(&w42)),
                |_| Some(None),
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::MayHaveSheet
        );

        // Single-window app (plus other-pid, negative-layer, 1x1 helpers): 0 parent queries.
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), other_pid, neg_layer, tiny]),
                |_| panic!("single-window fast path must not query window parents"),
                |_| panic!("single-window fast path must not check panel overlays"),
            ),
            SheetGate::Clear
        );

        // Two independent layer-0 sibling windows and a modal sheet attached to sibling 99.
        let list = [w42.clone(), w99.clone(), s100];
        let parents = |w: &crate::windows::WindowDescription| match w.window_id {
            100 => Some(Some(99)),
            _ => Some(None),
        };
        assert_eq!(
            window_may_have_attached_sheet_with(100, 42, Some(&list), parents, |_| {
                PanelOverlapCheck::No
            },),
            SheetGate::Clear
        );
        // Unrelated sibling 99 cannot be a sheet attached to 42.
        assert_eq!(
            target_may_be_sheet_attached_to_with(100, 99, 42, Some(&list), parents, |_| {
                PanelOverlapCheck::No
            },),
            SheetGate::Clear
        );
        // Sheet 100 attached to 99 cannot be a sheet attached to 42.
        assert_eq!(
            target_may_be_sheet_attached_to_with(100, 100, 42, Some(&list), parents, |_| {
                PanelOverlapCheck::No
            },),
            SheetGate::Clear
        );
        // Sheet 100 CAN be attached to 99.
        assert_eq!(
            target_may_be_sheet_attached_to_with(100, 100, 99, Some(&list), parents, |_| {
                PanelOverlapCheck::No
            },),
            SheetGate::MayHaveSheet
        );

        // Nested sheet chain 44 -> 43 -> 42 triggers scan for 42.
        let nested = [w42.clone(), s43.clone(), s44.clone()];
        let nested_parents = |w: &crate::windows::WindowDescription| match w.window_id {
            44 => Some(Some(43)),
            43 => Some(Some(42)),
            _ => Some(None),
        };
        assert_eq!(
            window_may_have_attached_sheet_with(100, 42, Some(&nested), nested_parents, |_| {
                PanelOverlapCheck::No
            },),
            SheetGate::MayHaveSheet
        );
        assert_eq!(
            target_may_be_sheet_attached_to_with(
                100,
                44,
                42,
                Some(&nested),
                nested_parents,
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::MayHaveSheet
        );

        // Unparented modal-layer window, panel-service overlay, or unavailable
        // parent query all fail closed; unavailable overlay returns Incomplete.
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), modal]),
                |_| Some(None),
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::MayHaveSheet
        );
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), w99.clone()]),
                |_| Some(None),
                |w| {
                    if w.window_id == 99 {
                        PanelOverlapCheck::Yes
                    } else {
                        PanelOverlapCheck::No
                    }
                },
            ),
            SheetGate::MayHaveSheet
        );
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), w99.clone()]),
                |_| Some(None),
                |_| PanelOverlapCheck::Unavailable,
            ),
            SheetGate::Incomplete
        );
        // A definite sheet candidate dominates an earlier Incomplete sibling.
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), w99.clone(), s43.clone()]),
                |w| if w.window_id == 43 {
                    Some(Some(42))
                } else {
                    Some(None)
                },
                |_| PanelOverlapCheck::Unavailable,
            ),
            SheetGate::MayHaveSheet
        );
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), w99.clone()]),
                |_| None,
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::MayHaveSheet
        );

        // Standalone 1-window app cannot be an attached sheet of another window.
        assert_eq!(
            target_may_be_any_attached_sheet_with(
                100,
                42,
                Some(std::slice::from_ref(&w42)),
                |_| panic!("sole window cannot be an attached sheet"),
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::Clear
        );
        // Ordinary sibling in a 2-window app is not an attached sheet either.
        assert_eq!(
            target_may_be_any_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), w99.clone()]),
                |_| Some(None),
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::Clear
        );
        // Unavailable overlay on unparented candidate yields Incomplete.
        assert_eq!(
            target_may_be_any_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), w99]),
                |_| Some(None),
                |_| PanelOverlapCheck::Unavailable,
            ),
            SheetGate::Incomplete
        );
        // Child sheet IS a candidate.
        assert_eq!(
            target_may_be_any_attached_sheet_with(
                100,
                43,
                Some(&[w42, s43]),
                |w| if w.window_id == 43 {
                    Some(Some(42))
                } else {
                    Some(None)
                },
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::MayHaveSheet
        );
    }

    #[test]
    fn scan_attached_sheet_chain_handles_middle_targets_and_incomplete_steps() {
        let next_sheet = |node: &u32| match *node {
            42 => SheetChildStep::Found(43),
            43 => SheetChildStep::Found(44),
            _ => SheetChildStep::None,
        };
        let wid_of = |node: &u32| SheetIdStep::Id(Some(*node));

        // Unfiltered returns deepest sheet 44.
        assert_eq!(
            scan_attached_sheet_chain_with(42, 8, None, next_sheet, wid_of),
            SheetScan::Found(Some(44))
        );
        // Middle-sheet direct target 43 matches and returns innermost sheet 44.
        assert_eq!(
            scan_attached_sheet_chain_with(42, 8, Some(43), next_sheet, wid_of),
            SheetScan::Found(Some(44))
        );
        // Innermost target 44 matches.
        assert_eq!(
            scan_attached_sheet_chain_with(42, 8, Some(44), next_sheet, wid_of),
            SheetScan::Found(Some(44))
        );
        // Unrelated target 99 finishes as Clear.
        assert_eq!(
            scan_attached_sheet_chain_with(42, 8, Some(99), next_sheet, wid_of),
            SheetScan::Clear
        );
        // Incomplete child scan before finding any sheet returns Incomplete.
        assert_eq!(
            scan_attached_sheet_chain_with(42, 8, None, |_| SheetChildStep::Incomplete, wid_of),
            SheetScan::Incomplete
        );
        // Incomplete id read on first sheet returns Found(None) for unfiltered
        // (never calling ax_get_window_id past deadline or flipping to Clear),
        // and Incomplete when searching for a specific target wid.
        assert_eq!(
            scan_attached_sheet_chain_with(42, 8, None, next_sheet, |_| SheetIdStep::Incomplete,),
            SheetScan::Found(None)
        );
        assert_eq!(
            scan_attached_sheet_chain_with(42, 8, Some(43), next_sheet, |_| {
                SheetIdStep::Incomplete
            },),
            SheetScan::Incomplete
        );
        // Incomplete deeper scan after matching 43 keeps Found(Some(43)); when
        // still searching for 44, returns Incomplete.
        let stop_at_43 = |node: &u32| match *node {
            42 => SheetChildStep::Found(43),
            43 => SheetChildStep::Incomplete,
            _ => SheetChildStep::None,
        };
        assert_eq!(
            scan_attached_sheet_chain_with(42, 8, Some(43), stop_at_43, wid_of),
            SheetScan::Found(Some(43))
        );
        assert_eq!(
            scan_attached_sheet_chain_with(42, 8, Some(44), stop_at_43, wid_of),
            SheetScan::Incomplete
        );
    }

    #[test]
    fn sheet_scan_deadline_wait_floor_and_loan_target_invariants() {
        let t0 = Instant::now();
        let after_role = t0 + Duration::from_millis(120);
        // Fresh scan deadline starts from `after_role`, not an earlier instant.
        assert_eq!(
            fresh_scan_deadline(
                after_role,
                Duration::from_millis(150),
                None,
                None,
                false,
                |d| d,
            ),
            after_role + Duration::from_millis(150)
        );
        // Clamped to `scan_cap` (e.g. VALIDATE_LIMIT) and `poll_deadline`.
        let cap = after_role + VALIDATE_LIMIT;
        assert_eq!(
            fresh_scan_deadline(
                after_role,
                Duration::from_millis(150),
                Some(cap),
                None,
                false,
                |d| d,
            ),
            cap
        );
        let poll = after_role + Duration::from_millis(20);
        assert_eq!(
            fresh_scan_deadline(
                after_role,
                Duration::from_millis(150),
                Some(cap),
                Some(poll),
                false,
                |_| panic!("poll_deadline final probe must not be truncated by loan limit"),
            ),
            poll
        );
        // Cancelled collapses immediately to `now`.
        assert_eq!(
            fresh_scan_deadline(
                after_role,
                Duration::from_millis(150),
                None,
                Some(poll),
                true,
                |d| d,
            ),
            after_role
        );

        // Wait floor clamps to wake_limit and enforces min_gap otherwise.
        assert_eq!(
            attached_sheet_wait_floor(t0, t0 + Duration::from_millis(15), Duration::from_millis(5)),
            t0 + Duration::from_millis(5)
        );
        assert_eq!(
            attached_sheet_wait_floor(t0, t0 + Duration::from_millis(2), Duration::from_millis(5)),
            t0 + Duration::from_millis(2)
        );

        // Loan target guards `key_wid` unless a foreground loan on `wid` is
        // already retained by `Dispatch::prepare`.
        assert_eq!(
            loan_target_window(7, 42, 43, None),
            Window { pid: 7, id: 43 }
        );
        assert_eq!(
            loan_target_window(7, 42, 43, Some((Mode::Borrowed, Window { pid: 7, id: 42 }))),
            Window { pid: 7, id: 42 }
        );
        assert_eq!(
            loan_target_window(
                7,
                42,
                43,
                Some((Mode::Background, Window { pid: 7, id: 42 }))
            ),
            Window { pid: 7, id: 43 }
        );
        assert_eq!(
            loan_target_window(7, 43, 43, Some((Mode::Active, Window { pid: 7, id: 43 }))),
            Window { pid: 7, id: 43 }
        );
    }

    #[test]
    fn expired_deadlines_and_window_parent_edge_cases_fail_closed() {
        let past = Instant::now() - Duration::from_millis(1);
        let far = Instant::now() + Duration::from_secs(10);

        // `ax_timeout_within` returns None once expired and caps at the probe ceiling.
        assert_eq!(ax_timeout_within(past), None);
        let capped = ax_timeout_within(far).expect("future deadline yields timeout");
        assert!(
            (crate::ax::responsiveness::MIN_AX_MESSAGING_TIMEOUT_SECONDS
                ..=FOREGROUND_SHEET_PROBE_TIMEOUT_SECONDS)
                .contains(&capped),
            "unexpected timeout {capped}"
        );

        // Expired `poll_deadline` returns Indeterminate without falling through
        // to `NotFocused` or `inline_editor_open`.
        assert_eq!(
            probe_foreground_focus(999_999, 42, Some(past), FOREGROUND_SHEET_SCAN_BUDGET, None,),
            ForegroundTargetReadiness::Indeterminate {
                focused: None,
                sheet_wid: None,
            }
        );

        // `inline_editor_open_within`, `focused_element_location_in_sheet`, and
        // `element_window_id_within` all return Timeout immediately when expired.
        assert_eq!(
            crate::ax::bindings::inline_editor_open_within(999_999, 42, Some(past)),
            Err(crate::ax::responsiveness::AxIpcStop::Timeout)
        );
        if let Some(app) = crate::ax::bindings::Ax::app(std::process::id() as i32) {
            assert_eq!(
                unsafe {
                    focused_element_location_in_sheet(
                        std::process::id() as pid_t,
                        &app,
                        &app,
                        Some(43),
                        &OnceCell::new(),
                        past,
                    )
                },
                FocusedElementInSheet::TimedOut
            );
            assert_eq!(
                unsafe {
                    crate::ax::exact_target::element_window_id_within(*app, Some(past), None)
                },
                Err(crate::ax::responsiveness::AxIpcStop::Timeout)
            );
        }

        // `with_fallback_sheet_wid` preserves previously observed sheet id on
        // Indeterminate without overriding an explicit id or mutating Ready.
        let indet = ForegroundTargetReadiness::Indeterminate {
            focused: None,
            sheet_wid: None,
        };
        assert_eq!(
            indet.with_fallback_sheet_wid(Some(43)),
            ForegroundTargetReadiness::Indeterminate {
                focused: None,
                sheet_wid: Some(43),
            }
        );
        assert_eq!(
            indet
                .with_fallback_sheet_wid(Some(43))
                .with_fallback_sheet_wid(Some(99)),
            ForegroundTargetReadiness::Indeterminate {
                focused: None,
                sheet_wid: Some(43),
            }
        );

        // `candidate_may_be_attached_to` handles self-cycles, foreign-pid
        // parents, and off-screen/missing intermediate parents cleanly.
        let w42 = sheet_test_desc(42, 100, 0, true);
        let c50 = sheet_test_desc(50, 100, 0, true);
        let c51 = sheet_test_desc(51, 100, 0, true);
        let foreign = sheet_test_desc(60, 200, 0, true);
        // Self-cycle 50 -> 50 returns Clear without looping forever.
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), c50.clone()]),
                |_| Some(Some(50)),
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::Clear
        );
        // 2-cycle 50 -> 51 -> 50 returns Clear.
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), c50.clone(), c51]),
                |w| match w.window_id {
                    50 => Some(Some(51)),
                    51 => Some(Some(50)),
                    _ => Some(None),
                },
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::Clear
        );
        // Foreign-pid parent returns Clear.
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(&[w42.clone(), c50.clone(), foreign]),
                |w| if w.window_id == 50 {
                    Some(Some(60))
                } else {
                    Some(None)
                },
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::Clear
        );
        // Missing/off-screen intermediate parent 77 fails closed (MayHaveSheet).
        assert_eq!(
            window_may_have_attached_sheet_with(
                100,
                42,
                Some(&[w42, c50]),
                |w| if w.window_id == 50 {
                    Some(Some(77))
                } else {
                    Some(None)
                },
                |_| PanelOverlapCheck::No,
            ),
            SheetGate::MayHaveSheet
        );

        // Expired `scan_deadline` skips `proc_listpids` and WindowServer completely
        // and leaves the `OnceCell` uninitialized while returning `Unavailable`.
        crate::windows::reset_thread_ipc_counters_for_test();
        let slot = OnceCell::new();
        assert!(matches!(
            cached_overlay_windows(&slot, 1200, past),
            crate::windows::PanelOverlayWindows::Unavailable
        ));
        assert!(slot.get().is_none());
        assert_eq!(
            lookup_remote_panel_overlay(1200, Some(43), &slot, past),
            crate::windows::PanelOverlayLookup::Unavailable
        );
        assert_eq!(crate::windows::thread_ipc_counters_for_test().0, 0);

        // `window_may_have_attached_sheet` on a 2-window app with no matching panel
        // service (`pid = 1`) or an expired deadline triggers zero full WindowServer
        // list calls.
        let w_a = sheet_test_desc(900_001, 1, 0, true);
        let w_b = sheet_test_desc(900_002, 1, 0, true);
        crate::windows::reset_thread_ipc_counters_for_test();
        let gate = window_may_have_attached_sheet(
            1,
            900_001,
            Some(&[w_a.clone(), w_b.clone()]),
            &slot,
            far,
        );
        assert!(matches!(gate, SheetGate::Clear | SheetGate::MayHaveSheet));
        assert_eq!(
            window_overlaps_panel_service(&w_b, &[w_a, w_b.clone()], &slot, past),
            PanelOverlapCheck::Unavailable
        );
        assert_eq!(crate::windows::thread_ipc_counters_for_test().0, 0);
        // Zero sheet_wid resolves to `None` even when expired.
        assert_eq!(
            lookup_remote_panel_overlay(1200, Some(0), &slot, past),
            crate::windows::PanelOverlayLookup::None
        );
    }

    #[test]
    fn remote_open_save_panel_sheet_focus_is_accepted_only_for_verified_overlay() {
        const HOST_PID: pid_t = 1200;
        const SERVICE_PID: pid_t = 1300;
        const OTHER_APP_PID: pid_t = 1400;
        const PARENT_WID: u32 = 972;
        const SHEET_WID: u32 = 975;
        const SERVICE_WID: u32 = 976;
        const HELPER_WID: u32 = 980;

        let strict_overlay_val = crate::windows::PanelServiceOverlay {
            pid: SERVICE_PID,
            window_ids: vec![SERVICE_WID],
            strictly_responsible: true,
        };
        let strict_overlay = || {
            crate::windows::PanelOverlayLookup::Found(crate::windows::PanelServiceOverlay {
                pid: SERVICE_PID,
                window_ids: vec![SERVICE_WID],
                strictly_responsible: true,
            })
        };
        let shared_ancestor_overlay = || {
            crate::windows::PanelOverlayLookup::Found(crate::windows::PanelServiceOverlay {
                pid: SERVICE_PID,
                window_ids: vec![SERVICE_WID],
                strictly_responsible: false,
            })
        };

        // 1. In-process element never queries remote_overlay.
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(HOST_PID),
                || panic!("must not query panel service overlay for in-process element"),
                || panic!("must not read direct element wid for in-process element"),
                || TopLevelRead::WindowId(SHEET_WID),
                || panic!("must stop once AXTopLevelUIElement matches sheet"),
            ),
            FocusedElementInSheet::Inside
        );

        // 2. Host AXFocusedUIElement pointing to a remote OpenAndSavePanelService
        //    control whose own window_id matches the verified overlay (both
        //    strict and shared-ancestor responsibility).
        for overlay_fn in [strict_overlay, shared_ancestor_overlay] {
            let loc = classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(SERVICE_PID),
                overlay_fn,
                || AxWidRead::Known(SERVICE_WID),
                || panic!("must return Inside once verified remote element wid matches"),
                || panic!("must not walk ancestry after verified remote element wid matches"),
            );
            assert_eq!(loc, FocusedElementInSheet::Inside);
        }

        // 3. Remote control with absent direct window_id matching via
        //    AXTopLevelUIElement or element_window_id_within.
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(SERVICE_PID),
                strict_overlay,
                || AxWidRead::Absent,
                || TopLevelRead::WindowId(SERVICE_WID),
                || panic!("must stop after AXTopLevelUIElement matches overlay"),
            ),
            FocusedElementInSheet::Inside
        );
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(SERVICE_PID),
                strict_overlay,
                || AxWidRead::Absent,
                || TopLevelRead::Other,
                || AxWidRead::Known(SERVICE_WID),
            ),
            FocusedElementInSheet::Inside
        );

        // 4. End-to-end classification for both parent_wid and sheet_wid when
        //    AXSheet reports AXFocused == false (NSRemoteView is first responder)
        //    and the remote field lives in SERVICE_WID.
        let sheet = AxWindowId::sheet(SHEET_WID, PARENT_WID);
        for target_wid in [PARENT_WID, SHEET_WID] {
            let loc = classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(SERVICE_PID),
                strict_overlay,
                || AxWidRead::Known(SERVICE_WID),
                || TopLevelRead::Other,
                || AxWidRead::Known(SERVICE_WID),
            );
            assert_eq!(
                classify_foreground_focus(
                    target_wid,
                    Some(sheet),
                    true,
                    Some(SHEET_WID),
                    |_| SheetScan::Clear,
                    || SheetFocusedRead::Known(true),
                    || SheetFocusedRead::Known(false),
                    || loc,
                    || SheetScan::Clear,
                ),
                ForegroundTargetReadiness::Ready { focused: sheet }
            );
        }

        // 5. Negative fail-closed: same service PID but unrelated window
        //    (e.g. off-screen helper or sibling sheet) -> Outside, even if
        //    AXTopLevelUIElement and AXWindow are absent.
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(SERVICE_PID),
                strict_overlay,
                || AxWidRead::Known(HELPER_WID),
                || TopLevelRead::Other,
                || AxWidRead::Absent,
            ),
            FocusedElementInSheet::Outside
        );

        // 6. Negative fail-closed: unrelated third-party PID (even if its
        //    window_id equals SERVICE_WID) is rejected.
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(OTHER_APP_PID),
                strict_overlay,
                || panic!("must not trust direct wid for unverified foreign pid"),
                || TopLevelRead::WindowId(SERVICE_WID),
                || AxWidRead::Known(SERVICE_WID),
            ),
            FocusedElementInSheet::Outside
        );

        // 7. Negative fail-closed: no matching overlay (None / ambiguous) ->
        //    remote SERVICE_WID is rejected as Outside (both when owner_window
        //    is Known and when it is Absent).
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(SERVICE_PID),
                || crate::windows::PanelOverlayLookup::None,
                || panic!("must not trust direct wid without overlay"),
                || TopLevelRead::WindowId(SERVICE_WID),
                || AxWidRead::Known(SERVICE_WID),
            ),
            FocusedElementInSheet::Outside
        );
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(SERVICE_PID),
                || crate::windows::PanelOverlayLookup::None,
                || panic!("must not trust direct wid without overlay"),
                || TopLevelRead::WindowId(SERVICE_WID),
                || AxWidRead::Absent,
            ),
            FocusedElementInSheet::Outside
        );

        // 8. Negative fail-closed: remote direct wid timeout -> TimedOut.
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(SERVICE_PID),
                strict_overlay,
                || AxWidRead::TimedOut,
                || panic!("must stop on remote wid timeout"),
                || panic!("must stop on remote wid timeout"),
            ),
            FocusedElementInSheet::TimedOut
        );

        // 9. Negative fail-closed: host AXFocusedUIElement still in parent
        //    document (or sibling window) -> Outside, never bypassed.
        assert_eq!(
            resolve_focused_element_location_in_sheet_with(
                HostFocusedElement::Present(77u32),
                || panic!(
                    "must not fall back to remote service when host reports a focused element"
                ),
                |el| {
                    assert_eq!(el, 77u32);
                    FocusedElementInSheet::Outside
                },
                |_| panic!("must not classify remote service when host element is present"),
            ),
            FocusedElementInSheet::Outside
        );
        for target_wid in [PARENT_WID, SHEET_WID] {
            let state = classify_foreground_focus(
                target_wid,
                Some(sheet),
                true,
                Some(SHEET_WID),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Known(true),
                || SheetFocusedRead::Known(false),
                || FocusedElementInSheet::Outside,
                || SheetScan::Clear,
            );
            assert_eq!(
                state,
                ForegroundTargetReadiness::SheetInTransition {
                    focused: Some(sheet),
                    sheet_wid: Some(SHEET_WID),
                }
            );
            assert!(foreground_readiness_allows_delivery(target_wid, true, state, None).is_err());
        }

        // 10. Negative fail-closed: sheet not yet key while activating
        //     (`AXFrontmost == false`) or while parent still holds
        //     `AXFocusedWindow` is rejected for both parent and sheet targets.
        for target_wid in [PARENT_WID, SHEET_WID] {
            let inactive = classify_foreground_focus(
                target_wid,
                Some(sheet),
                true,
                Some(SHEET_WID),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Known(false),
                || SheetFocusedRead::Known(true),
                || FocusedElementInSheet::Inside,
                || SheetScan::Clear,
            );
            assert_eq!(
                inactive,
                ForegroundTargetReadiness::SheetInTransition {
                    focused: Some(sheet),
                    sheet_wid: Some(SHEET_WID),
                }
            );
            assert!(
                foreground_readiness_allows_delivery(target_wid, true, inactive, None).is_err()
            );
        }

        // 11. Host AXFocusedUIElement absent -> falls back only for strictly
        //     responsible overlay, never for shared-ancestor or missing overlay;
        //     Unavailable maps to TimedOut (-> Indeterminate).
        assert_eq!(
            resolve_focused_element_location_in_sheet_with(
                HostFocusedElement::<()>::Absent,
                strict_overlay,
                |()| panic!("host element is absent"),
                |ov| {
                    assert_eq!(ov.pid, SERVICE_PID);
                    FocusedElementInSheet::Inside
                },
            ),
            FocusedElementInSheet::Inside
        );
        assert_eq!(
            resolve_focused_element_location_in_sheet_with(
                HostFocusedElement::<()>::Absent,
                shared_ancestor_overlay,
                |()| panic!("host element is absent"),
                |_| panic!(
                    "must not query non-strictly-responsible overlay when host focus is absent"
                ),
            ),
            FocusedElementInSheet::AbsentOrUnknown
        );
        assert_eq!(
            resolve_focused_element_location_in_sheet_with(
                HostFocusedElement::<()>::Absent,
                strict_overlay,
                |()| panic!("host element is absent"),
                |_| FocusedElementInSheet::Outside,
            ),
            FocusedElementInSheet::Outside
        );
        assert_eq!(
            resolve_focused_element_location_in_sheet_with(
                HostFocusedElement::<()>::Absent,
                || crate::windows::PanelOverlayLookup::Unavailable,
                |()| panic!("host element is absent"),
                |_| panic!("must not classify remote service when overlay snapshot is unavailable"),
            ),
            FocusedElementInSheet::TimedOut
        );
        assert_eq!(
            resolve_focused_element_location_in_sheet_with(
                HostFocusedElement::<()>::TimedOut,
                || panic!("must not query overlay after host timeout"),
                |()| panic!("host element timed out"),
                |_| panic!("host element timed out"),
            ),
            FocusedElementInSheet::TimedOut
        );

        // 12. Different parent/sibling window remains NotFocused even with a
        //     key remote sheet on PARENT_WID.
        assert_eq!(
            classify_foreground_focus(
                999,
                Some(sheet),
                true,
                Some(SHEET_WID),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Known(true),
                || SheetFocusedRead::Known(false),
                || FocusedElementInSheet::Inside,
                || SheetScan::Clear,
            ),
            ForegroundTargetReadiness::NotFocused {
                focused: Some(sheet),
            }
        );

        // 13. PanelOverlayWindows gate: NoServiceRunning -> No,
        //     Unavailable -> fail-closed Unavailable, missing window in T2 -> Yes.
        let desc = sheet_test_desc(SHEET_WID, HOST_PID, 0, true);
        assert_eq!(
            window_overlaps_panel_service_from(
                &desc,
                &crate::windows::PanelOverlayWindows::NoServiceRunning,
            ),
            PanelOverlapCheck::No
        );
        assert_eq!(
            window_overlaps_panel_service_from(
                &desc,
                &crate::windows::PanelOverlayWindows::Unavailable,
            ),
            PanelOverlapCheck::Unavailable
        );
        assert_eq!(
            window_overlaps_panel_service_from(
                &desc,
                &crate::windows::PanelOverlayWindows::Windows(Arc::from([])),
            ),
            PanelOverlapCheck::Yes
        );

        // 14. P1-1 fail-closed: foreign PID with overlay == None and Absent
        //     owner_window returns Outside (never AbsentOrUnknown -> SheetKeyWithoutElement),
        //     both when top_level is a non-matching WindowId and when top_level is Other.
        for top in [TopLevelRead::WindowId(PARENT_WID), TopLevelRead::Other] {
            let loc = classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(OTHER_APP_PID),
                || crate::windows::PanelOverlayLookup::None,
                || panic!("must not trust direct wid for unverified foreign pid"),
                || top,
                || AxWidRead::Absent,
            );
            assert_eq!(loc, FocusedElementInSheet::Outside);
            assert_eq!(
                classify_foreground_focus(
                    PARENT_WID,
                    Some(sheet),
                    true,
                    Some(SHEET_WID),
                    |_| SheetScan::Clear,
                    || SheetFocusedRead::Known(true),
                    || panic!("Outside must not consult AXFocused for SheetKeyWithoutElement"),
                    || loc,
                    || SheetScan::Clear,
                ),
                ForegroundTargetReadiness::SheetInTransition {
                    focused: Some(sheet),
                    sheet_wid: Some(SHEET_WID),
                }
            );
        }
        // Foreign PID when sheet_wid is None also fails closed as Outside.
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                None,
                false,
                Some(OTHER_APP_PID),
                || panic!("must not query overlay when sheet_wid is None"),
                || panic!("must not trust direct wid without overlay"),
                || TopLevelRead::Other,
                || panic!("must not read owner_window when sheet_wid is None"),
            ),
            FocusedElementInSheet::Outside
        );

        // 15. P1-1 fail-closed: in-process non-matching TopLevelRead::WindowId
        //     with Absent owner_window returns Outside (and still returns Inside
        //     when owner_window explicitly proves sheet_wid).
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(HOST_PID),
                || panic!("must not query overlay for in-process element"),
                || panic!("must not read direct element wid for in-process element"),
                || TopLevelRead::WindowId(PARENT_WID),
                || AxWidRead::Absent,
            ),
            FocusedElementInSheet::Outside
        );
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                Some(SHEET_WID),
                false,
                Some(HOST_PID),
                || panic!("must not query overlay for in-process element"),
                || panic!("must not read direct element wid for in-process element"),
                || TopLevelRead::WindowId(PARENT_WID),
                || AxWidRead::Known(SHEET_WID),
            ),
            FocusedElementInSheet::Inside
        );
        // In-process non-matching TopLevelRead::WindowId when sheet_wid is None -> Outside.
        assert_eq!(
            classify_focused_element_in_sheet_with(
                HOST_PID,
                None,
                false,
                Some(HOST_PID),
                || panic!("must not query overlay for in-process element"),
                || panic!("must not read direct element wid for in-process element"),
                || TopLevelRead::WindowId(PARENT_WID),
                || panic!("must not read owner_window when sheet_wid is None"),
            ),
            FocusedElementInSheet::Outside
        );

        // 16. P1-1 / P2-3: PanelOverlayLookup::Unavailable on a foreign PID
        //     returns TimedOut (-> Indeterminate) without issuing extra AX reads.
        let unavail_loc = classify_focused_element_in_sheet_with(
            HOST_PID,
            Some(SHEET_WID),
            false,
            Some(SERVICE_PID),
            || crate::windows::PanelOverlayLookup::Unavailable,
            || panic!("must stop on unavailable overlay"),
            || panic!("must stop on unavailable overlay"),
            || panic!("must stop on unavailable overlay"),
        );
        assert_eq!(unavail_loc, FocusedElementInSheet::TimedOut);
        assert_eq!(
            classify_foreground_focus(
                PARENT_WID,
                Some(sheet),
                true,
                Some(SHEET_WID),
                |_| SheetScan::Clear,
                || SheetFocusedRead::Known(true),
                || panic!("TimedOut must not consult AXFocused"),
                || unavail_loc,
                || SheetScan::Clear,
            ),
            ForegroundTargetReadiness::Indeterminate {
                focused: Some(sheet),
                sheet_wid: Some(SHEET_WID),
            }
        );

        // 17. P2-2: remote-service `HostFocusedElement::Absent` fallback checks
        //     `service_app`'s `AXFocusedWindow` before reading `AXFocusedUIElement`.
        assert_eq!(
            classify_remote_service_focus_with(
                &strict_overlay_val,
                || Some(AxWidRead::Known(SERVICE_WID)),
                || HostFocusedElement::Present(5u32),
                |el| {
                    assert_eq!(el, 5u32);
                    FocusedElementInSheet::Inside
                },
            ),
            FocusedElementInSheet::Inside
        );
        assert_eq!(
            classify_remote_service_focus_with(
                &strict_overlay_val,
                || Some(AxWidRead::Known(HELPER_WID)),
                || panic!(
                    "must not read remote AXFocusedUIElement when AXFocusedWindow mismatches"
                ),
                |()| panic!("unreachable"),
            ),
            FocusedElementInSheet::Outside
        );
        assert_eq!(
            classify_remote_service_focus_with(
                &strict_overlay_val,
                || Some(AxWidRead::Absent),
                || panic!("must not read remote AXFocusedUIElement when AXFocusedWindow has no id"),
                |()| panic!("unreachable"),
            ),
            FocusedElementInSheet::Outside
        );
        assert_eq!(
            classify_remote_service_focus_with(
                &strict_overlay_val,
                || None,
                || panic!("must not read remote AXFocusedUIElement when AXFocusedWindow is absent"),
                |()| panic!("unreachable"),
            ),
            FocusedElementInSheet::AbsentOrUnknown
        );
        assert_eq!(
            classify_remote_service_focus_with(
                &strict_overlay_val,
                || Some(AxWidRead::TimedOut),
                || panic!("must not read remote AXFocusedUIElement after AXFocusedWindow timeout"),
                |()| panic!("unreachable"),
            ),
            FocusedElementInSheet::TimedOut
        );
    }

    #[test]
    fn a_scope_without_a_lease_reports_no_activation() {
        let scope = WindowKeyScope {
            pid: 1,
            target: 42,
            previous: None,
            order_before: Vec::new(),
            primed: KeyPrime::AlreadyKey,
            dismissed_blocker: false,
            activation: None,
        };
        assert!(!scope.has_activation());
        assert!(!scope.posted_records());
    }

    #[test]
    fn a_1002_post_status_is_remembered_and_other_failures_are_not() {
        reset_windowserver_connection_invalid_for_test();
        assert!(note_post_status(0));
        assert!(!note_post_status(-1));
        assert!(!windowserver_connection_invalid());
        assert!(!note_post_status(WINDOWSERVER_INVALID_CONNECTION));
        assert!(windowserver_connection_invalid());
        reset_windowserver_connection_invalid_for_test();
    }

    #[test]
    fn focus_failure_names_the_dialog_that_holds_focus() {
        let hint =
            focus_failure_hint_from(3990, Some(true), Some((3991, "Delete Contents".into())));
        assert!(hint.contains("window_id 3991"), "{hint}");
        assert!(hint.contains("Delete Contents"), "{hint}");
    }

    #[test]
    fn focus_failure_on_an_invisible_target_says_it_cannot_be_key() {
        let hint = focus_failure_hint_from(2496, Some(false), Some((2497, "Morrowglass".into())));
        assert!(hint.contains("not a visible window"), "{hint}");
        assert!(hint.contains("window_id 2497"), "{hint}");
        assert_eq!(focus_failure_hint_from(2496, Some(true), None), "");
    }

    #[test]
    fn focus_failure_on_a_missing_target_names_the_closed_window() {
        let alone = focus_failure_hint_from(122, None, None);
        assert!(alone.contains("window_id 122"), "{alone}");
        assert!(alone.contains("no longer exists"), "{alone}");
        assert!(alone.contains("closed"), "{alone}");

        let with_other = focus_failure_hint_from(122, None, Some((130, "Other Window".into())));
        assert!(with_other.contains("window_id 122"), "{with_other}");
        assert!(with_other.contains("no longer exists"), "{with_other}");
        assert!(with_other.contains("window_id 130"), "{with_other}");
        assert!(with_other.contains("Other Window"), "{with_other}");
    }

    #[test]
    fn psn_of_window_only_falls_back_to_pid_when_skylight_symbols_are_absent() {
        let window_psn = [1, 2, 3, 4, 5, 6, 7, 8];
        let pid_psn = [8, 7, 6, 5, 4, 3, 2, 1];
        assert_eq!(
            resolve_psn_of_window(WindowPsnLookup::Found(window_psn), || {
                panic!("must not fall back when SkyLight resolved the window")
            }),
            Some(window_psn)
        );
        assert_eq!(
            resolve_psn_of_window(WindowPsnLookup::Missing, || {
                panic!("must not fall back when SkyLight reported the window missing")
            }),
            None
        );
        assert_eq!(
            resolve_psn_of_window(WindowPsnLookup::Unavailable, || Some(pid_psn)),
            Some(pid_psn)
        );
        assert_eq!(
            resolve_psn_of_window(WindowPsnLookup::Unavailable, || None),
            None
        );
    }

    #[test]
    fn foreground_hid_activation_fails_fast_on_missing_or_foreign_window() {
        use crate::windows::WindowOwner;

        let start = Instant::now();
        let target = ForegroundTarget {
            pid: 42,
            window: 122,
            hid: true,
            owner_verified: false,
        };
        let refused = |owner: WindowOwner| {
            let hold = ForegroundHold::acquire_with(target, || owner.clone());
            hold.err().expect("nothing may be fronted")
        };
        let err = refused(WindowOwner::Unknown);
        assert!(
            start.elapsed() < Duration::from_millis(200),
            "closed window must fail fast without waiting for focus settle"
        );
        let structured = crate::os::testing::published(err.into());
        assert_eq!(structured["code"], "window_not_found");
        assert_eq!(structured["pid"], 42);
        assert_eq!(structured["window_id"], 122);
        assert_eq!(structured["effect"], "refused");

        let foreign_err = refused(WindowOwner::ForeignPid {
            owner_pid: 99,
            owner_app_name: "OtherApp".into(),
        });
        let foreign = crate::os::testing::published(foreign_err.into());
        assert_eq!(foreign["code"], "window_pid_mismatch");
        assert_eq!(foreign["pid"], 42);
        assert_eq!(foreign["window_id"], 122);
        assert!(foreign["refusal"]["message"]
            .as_str()
            .unwrap()
            .contains("window 122 is owned by pid 99 (OtherApp), not pid 42"));

        assert!(check_window_owner_from(42, 122, WindowOwner::SamePid).is_ok());
    }

    /// A live process serial number proves the owner without a window read;
    /// anything else reads the window again.
    #[test]
    fn a_preverified_activation_still_fails_closed_when_the_window_changed_hands() {
        use crate::windows::WindowOwner;
        let psn = [0, 0, 0, 0, 0, 0, 0, 1];
        let resolve = |lookup, live, owner: Option<WindowOwner>| {
            resolve_activation_psn_with(
                42,
                100,
                true,
                true,
                lookup,
                |_| live,
                || owner.expect("the owner is not read"),
                || Some(psn),
            )
        };
        let found = || WindowPsnLookup::Found(psn);
        assert_eq!(resolve(found(), Some(42), None).unwrap(), Some(psn));
        let foreign = WindowOwner::ForeignPid {
            owner_pid: 99,
            owner_app_name: "OtherApp".into(),
        };
        let same = Some(WindowOwner::SamePid);
        for (lookup, live, owner, code) in [
            (
                found(),
                Some(99),
                Some(foreign),
                RefusalCode::WindowPidMismatch,
            ),
            (found(), None, same.clone(), RefusalCode::WindowNotFound),
            (
                WindowPsnLookup::Missing,
                None,
                Some(WindowOwner::Unknown),
                RefusalCode::WindowNotFound,
            ),
        ] {
            let refused = resolve(lookup, live, owner).unwrap_err();
            assert!(refused.is(code), "{refused}");
        }
        let unavailable = resolve(WindowPsnLookup::Unavailable, None, same);
        assert_eq!(unavailable.unwrap(), Some(psn));
    }

    #[test]
    fn keys_are_refused_only_while_a_sibling_window_holds_focus() {
        assert!(sibling_holds_focus(Some(AxWindowId::window(237)), 235));
        assert!(!sibling_holds_focus(Some(AxWindowId::window(235)), 235));
        // A sheet attached to the target answers to the target's id.
        let sheet = AxWindowId::sheet(240, 235);
        assert!(!sibling_holds_focus(Some(sheet), 235));
        assert!(!sibling_holds_focus(None, 235));
    }

    #[test]
    fn make_key_records_address_only_the_exact_window() {
        let [press, release] = make_key_window_records(0x7856_3412);
        assert_eq!(press[0x04], 0xF8);
        assert_eq!(press[0x08], 0x01);
        assert_eq!(release[0x08], 0x02);
        assert_eq!(&press[0x3C..0x40], &[0x12, 0x34, 0x56, 0x78]);
        assert_eq!(press[0x3A], 0x10);
        assert!(press[0x20..0x30].iter().all(|byte| *byte == 0xFF));
    }

    #[test]
    fn app_activation_records_are_appkit_application_events_for_the_window() {
        let activated = app_activation_record(0x7856_3412, true);
        let deactivated = app_activation_record(0x7856_3412, false);
        for record in [&activated, &deactivated] {
            assert_eq!(record[0x04], 0xF8);
            // NSEventTypeAppKitDefined.
            assert_eq!(record[0x08], 0x0D);
            assert_eq!(&record[0x3C..0x40], &[0x12, 0x34, 0x56, 0x78]);
        }
        // NSEventSubtypeApplicationActivated / ...Deactivated.
        assert_eq!(activated[0x8A], 0x01);
        assert_eq!(deactivated[0x8A], 0x02);
    }

    #[test]
    fn window_at_point_below_rejects_non_finite_coordinates_and_picks_order_op() {
        assert_eq!(super::find_window_order_op(0), 1);
        assert_eq!(super::find_window_order_op(42), -1);
        assert_eq!(super::window_at_point_below(f64::NAN, 0.0, 0), None);
        assert_eq!(super::window_at_point_below(0.0, f64::INFINITY, 0), None);
        assert_eq!(
            super::window_at_point_below(f64::NEG_INFINITY, 0.0, 42),
            None
        );
    }

    #[test]
    fn parse_managed_display_spaces_reads_valid_maps_and_rejects_malformed_inputs() {
        use core_foundation::{
            array::CFArray,
            base::{CFType, TCFType},
            dictionary::CFDictionary,
            number::CFNumber,
            string::CFString,
        };

        let space_dict = |key: &str, id: i64| -> CFType {
            CFDictionary::from_CFType_pairs(&[(
                CFString::new(key).as_CFType(),
                CFNumber::from(id).as_CFType(),
            )])
            .as_CFType()
        };
        let display_dict = |id: &str, current: CFType, spaces: Vec<CFType>| -> CFType {
            let spaces_arr = CFArray::from_CFTypes(&spaces);
            CFDictionary::from_CFType_pairs(&[
                (
                    CFString::new("Display Identifier").as_CFType(),
                    CFString::new(id).as_CFType(),
                ),
                (CFString::new("Current Space").as_CFType(), current),
                (CFString::new("Spaces").as_CFType(), spaces_arr.as_CFType()),
            ])
            .as_CFType()
        };
        let wrap_displays = |items: &[CFType]| -> CFArray<CFType> { CFArray::from_CFTypes(items) };

        // Valid multi-display array, including ManagedSpaceID fallback when id64 is absent.
        let disp_a = display_dict(
            "UUID-A",
            space_dict("id64", 1),
            vec![space_dict("id64", 1), space_dict("ManagedSpaceID", 2)],
        );
        let disp_b = display_dict(
            "UUID-B",
            space_dict("ManagedSpaceID", 3),
            vec![space_dict("id64", 3), space_dict("id64", 4)],
        );
        let valid = wrap_displays(&[disp_a.clone(), disp_b.clone()]);
        let parsed = parse_managed_display_spaces(valid.as_CFTypeRef()).expect("valid map");
        assert_eq!(
            parsed.space_to_display_current_space,
            HashMap::from([(1, 1), (2, 1), (3, 3), (4, 3)])
        );
        assert_eq!(
            parsed.display_current_space,
            HashMap::from([("UUID-A".to_owned(), 1), ("UUID-B".to_owned(), 3)])
        );

        // Empty array parses to empty maps (every lookup falls back).
        let empty = wrap_displays(&[]);
        assert_eq!(
            parse_managed_display_spaces(empty.as_CFTypeRef()),
            Some(ManagedDisplaySpaces::default())
        );

        // Null and wrong root type fail closed.
        assert_eq!(parse_managed_display_spaces(std::ptr::null()), None);
        let not_array = CFString::new("oops");
        assert_eq!(parse_managed_display_spaces(not_array.as_CFTypeRef()), None);

        // Malformed entries fail closed.
        let corrupt_id64 = CFDictionary::from_CFType_pairs(&[
            (
                CFString::new("id64").as_CFType(),
                CFString::new("bad").as_CFType(),
            ),
            (
                CFString::new("ManagedSpaceID").as_CFType(),
                CFNumber::from(1i64).as_CFType(),
            ),
        ])
        .as_CFType();
        let bad_cases = [
            wrap_displays(&[CFString::new("not-a-dict").as_CFType()]),
            wrap_displays(&[display_dict(
                "",
                space_dict("id64", 1),
                vec![space_dict("id64", 1)],
            )]),
            wrap_displays(&[display_dict(
                "UUID-A",
                space_dict("id64", 0),
                vec![space_dict("id64", 1)],
            )]),
            wrap_displays(&[display_dict(
                "UUID-A",
                space_dict("id64", -1),
                vec![space_dict("id64", 1)],
            )]),
            wrap_displays(&[display_dict(
                "UUID-A",
                corrupt_id64,
                vec![space_dict("id64", 1)],
            )]),
            wrap_displays(&[display_dict(
                "UUID-A",
                space_dict("id64", 1),
                vec![space_dict("id64", 0)],
            )]),
            // Conflicting duplicate display identifier.
            wrap_displays(&[
                disp_a.clone(),
                display_dict("UUID-A", space_dict("id64", 9), vec![space_dict("id64", 9)]),
            ]),
            // Same space ID mapped under two displays with different current Spaces.
            wrap_displays(&[
                disp_a,
                display_dict("UUID-B", space_dict("id64", 3), vec![space_dict("id64", 2)]),
            ]),
        ];
        for bad in bad_cases {
            assert_eq!(parse_managed_display_spaces(bad.as_CFTypeRef()), None);
        }
    }

    #[test]
    fn space_query_maps_single_display_and_fails_closed_for_multi_display_or_missing() {
        let managed = ManagedDisplaySpaces {
            space_to_display_current_space: HashMap::from([(1, 1), (2, 1), (3, 3), (4, 3)]),
            display_current_space: HashMap::from([
                ("UUID-A".to_owned(), 1),
                ("UUID-B".to_owned(), 3),
            ]),
            all_displays_single_space: false,
        };
        let query = SpaceQuery::from_managed_for_test(managed);

        // Single-display and multi-display independent Spaces resolve with 0 fallback calls.
        assert_eq!(
            query.current_space_for_window_with(
                &[2],
                || panic!("must not query display for single-display Space"),
                |_: &()| panic!("must not query live display Space"),
            ),
            Some(1)
        );
        assert_eq!(
            query.current_space_for_window_with(
                &[1, 2],
                || panic!("must not query display for same-display Spaces"),
                |_: &()| panic!("must not query live display Space"),
            ),
            Some(1)
        );
        assert_eq!(
            query.current_space_for_window_with(
                &[4],
                || panic!("must not query display for secondary-display Space"),
                |_: &()| panic!("must not query live display Space"),
            ),
            Some(3)
        );

        // Sticky window spanning displays resolves display then uses snapshot without live IPC.
        let mut display_calls = 0usize;
        assert_eq!(
            query.current_space_for_window_with(
                &[2, 4],
                || {
                    display_calls += 1;
                    Some(("UUID-B".to_owned(), ()))
                },
                |_: &()| panic!("sticky window with known Spaces must reuse snapshot display map"),
            ),
            Some(3)
        );
        assert_eq!(display_calls, 1);

        // Spanning window that also contains an unmapped Space fails closed to live IPC
        // instead of trusting the snapshot, then caches the live result per display UUID.
        let mut live_calls = 0usize;
        assert_eq!(
            query.current_space_for_window_with(
                &[2, 99, 4],
                || Some(("UUID-A".to_owned(), ())),
                |_: &()| {
                    live_calls += 1;
                    Some(99)
                },
            ),
            Some(99)
        );
        assert_eq!(live_calls, 1);

        // Subsequent unmapped lookup on the same display reuses the per-enumeration live cache.
        assert_eq!(
            query.current_space_for_window_with(
                &[100],
                || Some(("UUID-A".to_owned(), ())),
                |_: &()| panic!("live display Space must be cached within one SpaceQuery"),
            ),
            Some(99)
        );

        // Empty slice and missing/malformed snapshot fall back and cache 0/None per display UUID.
        let empty_query = SpaceQuery::from_managed_for_test(ManagedDisplaySpaces::default());
        let mut empty_live_calls = 0usize;
        assert_eq!(
            empty_query.current_space_for_window_with(
                &[],
                || Some(("Main".to_owned(), ())),
                |_: &()| {
                    empty_live_calls += 1;
                    Some(0)
                },
            ),
            None
        );
        assert_eq!(empty_live_calls, 1);
        assert_eq!(
            empty_query.current_space_for_window_with(
                &[1],
                || Some(("Main".to_owned(), ())),
                |_: &()| panic!("cached None/0 must not re-query within one SpaceQuery"),
            ),
            None
        );
        assert_eq!(
            empty_query.current_space_for_window_with(
                &[1],
                || None::<(String, ())>,
                |_: &()| panic!("missing display must return None without querying current Space"),
            ),
            None
        );

        // A new SpaceQuery starts with a fresh cache (no cross-enumeration sharing).
        let fresh_query = SpaceQuery::from_managed_for_test(ManagedDisplaySpaces::default());
        assert_eq!(
            fresh_query.current_space_for_window_with(
                &[1],
                || Some(("Main".to_owned(), ())),
                |_: &()| Some(7),
            ),
            Some(7)
        );
    }

    #[test]
    fn app_window_order_in_preserves_front_to_back_layer0_on_screen_windows() {
        let desc = |window_id, pid, layer, is_on_screen| crate::windows::WindowDescription {
            window_id,
            pid,
            app_name: "App".into(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        };
        let windows = [
            desc(10, 99, 0, true),
            desc(11, 42, 3, true),
            desc(12, 42, 0, false),
            desc(13, 42, 0, true),
            desc(14, 42, 0, true),
        ];
        assert_eq!(app_window_order_in(&windows, 42), vec![13, 14]);
        assert!(app_window_order_in(&windows, 7).is_empty());
    }
}

#[cfg(test)]
mod key_prime_tests {
    use super::{
        defocused, has_restore_candidate, prime_exact_window_key, restore_target, KeyFocus,
        KeyPrime, WindowKeyScope,
    };
    use crate::ax::exact_target::AxWindowId;
    use std::cell::Cell;

    fn at(window: Option<u32>, element_window: Option<u32>) -> KeyFocus {
        KeyFocus {
            window: window.map(AxWindowId::window),
            element_window,
        }
    }

    /// Sheet 15304 attached to window 167 is the app's focused window.
    fn sheet_focused() -> KeyFocus {
        KeyFocus {
            window: Some(AxWindowId::sheet(15304, 167)),
            element_window: Some(15304),
        }
    }

    /// Keys addressed to the window go to its open sheet, and keys addressed
    /// to the sheet itself are confirmed by the same focus read.
    #[test]
    fn a_focused_sheet_is_key_for_the_sheet_and_its_window() {
        for target in [167, 15304] {
            let r =
                prime_exact_window_key(target, sheet_focused, || panic!("record"), || panic!("ax"));
            assert_eq!(r, Ok(KeyPrime::AlreadyKey), "target {target}");
        }
        // A sibling window of the app is still refused.
        let r = prime_exact_window_key(200, sheet_focused, || true, || true);
        assert!(r.unwrap_err().contains("no keys were sent"));
    }

    /// The parent window focused does not prove keys reach its sheet.
    #[test]
    fn a_focused_parent_does_not_confirm_its_sheet() {
        let r = prime_exact_window_key(15304, || at(Some(167), Some(167)), || true, || true);
        assert!(r.unwrap_err().contains("no keys were sent"));
    }

    #[test]
    fn a_refused_key_names_the_window_that_holds_focus() {
        let base = "window 5 could not be confirmed".to_string();
        let named = super::with_blocker_hint(base.clone(), Some((9, "Tip of the Day")));
        assert!(
            named.contains("\"Tip of the Day\" (window_id 9)"),
            "{named}"
        );
        assert!(named.contains("answer it"), "{named}");
        let untitled = super::with_blocker_hint(base.clone(), Some((9, "")));
        assert!(
            untitled.contains("untitled window (window_id 9)"),
            "{untitled}"
        );
        assert_eq!(super::with_blocker_hint(base.clone(), None), base);
    }

    #[test]
    fn already_key_sends_nothing() {
        let r = prime_exact_window_key(
            7,
            || at(Some(7), Some(7)),
            || panic!("record"),
            || panic!("ax"),
        );
        assert_eq!(r, Ok(KeyPrime::AlreadyKey));
    }

    /// An app that was never active (LibreOffice/VCL, Electron or WebKit web
    /// views) names the window in AX but has no focused element, and drops or
    /// mis-routes keys. It must be primed for every toolkit, not trusted.
    #[test]
    fn focused_window_without_focused_element_is_primed() {
        let focus = Cell::new(at(Some(7), None));
        let records = Cell::new(0);
        let r = prime_exact_window_key(
            7,
            || focus.get(),
            || {
                records.set(records.get() + 1);
                focus.set(at(Some(7), Some(7)));
                true
            },
            || panic!("ax"),
        );
        assert_eq!(r, Ok(KeyPrime::KeyRecords));
        assert_eq!(records.get(), 1);
    }

    /// `settled_on` needs both the routed window and a focused element, so a
    /// window-only match is never treated as already key.
    #[test]
    fn settled_on_requires_a_focused_element_window() {
        assert!(!at(Some(7), None).settled_on(7));
        assert!(at(Some(7), Some(7)).settled_on(7));
        assert!(at(Some(7), Some(9)).settled_on(7));
        assert!(!at(Some(8), Some(7)).settled_on(7));
        assert!(!at(None, Some(7)).settled_on(7));
    }

    /// `enter_exact_window_key_with` checks `settled_on` before reading
    /// `app_window_order` (`CGWindowListCopyWindowInfo`), so an already-key
    /// window costs no WindowServer IPC, but a window without a focused element
    /// still posts the key records and reads the order.
    #[test]
    fn enter_exact_window_key_checks_settled_before_window_order() {
        let order_reads = Cell::new(0);
        let scope = super::enter_exact_window_key_with(
            42,
            7,
            || at(Some(7), Some(7)),
            || {
                order_reads.set(order_reads.get() + 1);
                vec![7]
            },
            |_| panic!("must not post key records when already settled"),
            || panic!("must not set AXFocusedWindow when already settled"),
            |_| panic!("must not describe blocker"),
        )
        .expect("already settled");
        assert!(!scope.posted_records());
        assert_eq!(
            order_reads.get(),
            0,
            "must skip app_window_order when settled"
        );
        drop(scope);

        // Window matches but no element is focused (never-active Electron/WebKit
        // or LibreOffice window): must prime and read order.
        let focus = Cell::new(at(Some(7), None));
        let orders = Cell::new(0);
        let posts = Cell::new(0);
        let scope = super::enter_exact_window_key_with(
            42,
            7,
            || focus.get(),
            || {
                orders.set(orders.get() + 1);
                vec![7]
            },
            |_| {
                posts.set(posts.get() + 1);
                focus.set(at(Some(7), Some(7)));
                true
            },
            || panic!("ax"),
            |_| String::new(),
        )
        .expect("primed");
        assert!(scope.posted_records());
        assert_eq!(orders.get(), 1);
        assert_eq!(posts.get(), 1);
        scope.keep();
    }

    #[test]
    fn a_space_map_is_kept_unless_it_names_no_display() {
        use super::{managed_spaces, ManagedDisplaySpaces, MANAGED_SPACES};
        use crate::event_cache::EventCache;
        use std::collections::HashMap;

        let single = ManagedDisplaySpaces {
            space_to_display_current_space: HashMap::from([(1, 1)]),
            display_current_space: HashMap::from([("A".to_owned(), 1)]),
            all_displays_single_space: true,
        };
        assert_eq!(single.sole_space_id(), Some(1));

        let dual_single = ManagedDisplaySpaces {
            space_to_display_current_space: HashMap::from([(1, 1), (2, 2)]),
            display_current_space: HashMap::from([("A".to_owned(), 1), ("B".to_owned(), 2)]),
            all_displays_single_space: true,
        };
        assert_eq!(dual_single.sole_space_id(), None);
        assert!(dual_single.all_displays_single_space);

        let multi = ManagedDisplaySpaces {
            space_to_display_current_space: HashMap::from([(1, 1), (2, 1)]),
            display_current_space: HashMap::from([("A".to_owned(), 1)]),
            all_displays_single_space: false,
        };
        assert_eq!(multi.sole_space_id(), None);

        let cache = EventCache::new();
        cache.observe();
        let empty = managed_spaces(&cache, || (Some(9), ManagedDisplaySpaces::default()));
        assert_eq!(empty.0, Some(9));
        assert_eq!(managed_spaces(&cache, || (Some(1), single)).0, Some(1));
        let kept = managed_spaces(&cache, || panic!("kept"));
        assert!(kept.1.all_displays_single_space);

        let before = MANAGED_SPACES.generation();
        crate::os::screen::report_display_change_for_test();
        assert_ne!(MANAGED_SPACES.generation(), before);
    }

    #[test]
    fn key_records_are_accepted_only_after_the_reread_names_the_target() {
        let focus = Cell::new(at(Some(9), Some(9)));
        let r = prime_exact_window_key(
            7,
            || focus.get(),
            || {
                focus.set(at(Some(7), Some(7)));
                true
            },
            || panic!("ax"),
        );
        assert_eq!(r, Ok(KeyPrime::KeyRecords));
    }

    /// The records are delivered asynchronously; a second pass is allowed.
    #[test]
    fn a_late_switch_is_caught_by_the_second_pass() {
        let focus = Cell::new(at(Some(9), Some(9)));
        let passes = Cell::new(0);
        let r = prime_exact_window_key(
            7,
            || focus.get(),
            || {
                passes.set(passes.get() + 1);
                if passes.get() == 2 {
                    focus.set(at(Some(7), Some(7)));
                }
                true
            },
            || panic!("ax"),
        );
        assert_eq!(r, Ok(KeyPrime::KeyRecords));
        assert_eq!(passes.get(), 2);
    }

    #[test]
    fn ignored_records_fall_back_to_ax_then_confirm() {
        let focus = Cell::new(at(Some(9), Some(9)));
        let r = prime_exact_window_key(
            7,
            || focus.get(),
            || true, // records posted but the app ignored them
            || {
                focus.set(at(Some(7), None));
                true
            },
        );
        assert_eq!(r, Ok(KeyPrime::AxFocusedWindow));
    }

    /// After the switch VCL can keep naming a Find & Replace field as the
    /// focused element while the document window is key and gets the keys.
    #[test]
    fn a_stale_dialog_element_does_not_block_a_confirmed_switch() {
        let focus = Cell::new(at(Some(9), Some(9)));
        let r = prime_exact_window_key(
            7,
            || focus.get(),
            || {
                focus.set(at(Some(7), Some(9)));
                true
            },
            || panic!("ax"),
        );
        assert_eq!(r, Ok(KeyPrime::KeyRecords));
    }

    #[test]
    fn key_goes_back_to_the_previous_window() {
        assert_eq!(restore_target(7, Some(9), &[9, 7, 5], &[7, 9, 5]), Some(9));
    }

    /// LibreOffice hid the Find & Replace dialog (9) of document 5 when
    /// document 7 became key: hand key to 5, which re-shows the dialog.
    #[test]
    fn a_hidden_previous_dialog_hands_key_to_the_frontmost_remaining_window() {
        assert_eq!(restore_target(7, Some(9), &[9, 5, 7], &[7, 5]), Some(5));
    }

    #[test]
    fn the_key_records_never_defocus_the_window_they_make_key() {
        assert_eq!(defocused(Some(7), 7), None);
        assert_eq!(defocused(Some(9), 7), Some(9));
        assert_eq!(defocused(None, 7), None);
    }

    #[test]
    fn nothing_to_restore_when_only_the_target_is_left() {
        assert_eq!(restore_target(7, Some(7), &[7], &[7]), None);
        assert_eq!(restore_target(7, None, &[], &[7]), None);
    }

    #[test]
    fn drop_short_circuits_before_reading_window_order_without_other_candidates() {
        for (previous, order_before) in [
            (None, &[][..]),
            (Some(7), &[][..]),
            (None, &[7][..]),
            (Some(7), &[7][..]),
            (Some(7), &[7, 7][..]),
        ] {
            assert!(!has_restore_candidate(7, previous, order_before));
            for primed in [KeyPrime::KeyRecords, KeyPrime::AxFocusedWindow] {
                let scope = WindowKeyScope {
                    pid: 1,
                    target: 7,
                    previous,
                    order_before: order_before.to_vec(),
                    primed,
                    dismissed_blocker: false,
                    activation: None,
                };
                scope.restore_on_drop_with(
                    || panic!("must not query app_window_order when only target is present"),
                    |_, _| panic!("must not restore when only target is present"),
                );
            }
        }

        // `AlreadyKey` skips querying even when another window was previously front.
        let already = WindowKeyScope {
            pid: 1,
            target: 7,
            previous: Some(9),
            order_before: vec![9, 7],
            primed: KeyPrime::AlreadyKey,
            dismissed_blocker: false,
            activation: None,
        };
        already.restore_on_drop_with(
            || panic!("must not query app_window_order when already key"),
            |_, _| panic!("must not restore when already key"),
        );
    }

    #[test]
    fn drop_restores_when_another_window_was_front_or_ordered() {
        struct Case<'a> {
            label: &'a str,
            previous: Option<u32>,
            order_before: &'a [u32],
            primed: KeyPrime,
            on_screen_now: &'a [u32],
            expected: Option<u32>,
        }
        let cases = [
            Case {
                label: "previous other window still on screen",
                previous: Some(9),
                order_before: &[7],
                primed: KeyPrime::KeyRecords,
                on_screen_now: &[7, 9],
                expected: Some(9),
            },
            Case {
                label: "previous hidden falls back to remaining ordered window",
                previous: Some(9),
                order_before: &[9, 5, 7],
                primed: KeyPrime::AxFocusedWindow,
                on_screen_now: &[7, 5],
                expected: Some(5),
            },
            Case {
                label: "previous matches target but another window was ordered",
                previous: Some(7),
                order_before: &[7, 5],
                primed: KeyPrime::KeyRecords,
                on_screen_now: &[7, 5],
                expected: Some(5),
            },
            Case {
                label: "previous is none but another window was ordered",
                previous: None,
                order_before: &[5],
                primed: KeyPrime::KeyRecords,
                on_screen_now: &[5, 7],
                expected: Some(5),
            },
            Case {
                label: "candidate existed before but is no longer on screen",
                previous: Some(9),
                order_before: &[9, 7],
                primed: KeyPrime::KeyRecords,
                on_screen_now: &[7],
                expected: None,
            },
        ];
        for Case {
            label,
            previous,
            order_before,
            primed,
            on_screen_now,
            expected,
        } in cases
        {
            assert!(has_restore_candidate(7, previous, order_before), "{label}");
            let scope = WindowKeyScope {
                pid: 1,
                target: 7,
                previous,
                order_before: order_before.to_vec(),
                primed,
                dismissed_blocker: false,
                activation: None,
            };
            let queried = Cell::new(false);
            let restored = Cell::new(None);
            scope.restore_on_drop_with(
                || {
                    queried.set(true);
                    on_screen_now.to_vec()
                },
                |kind, wid| restored.set(Some((kind, wid))),
            );
            // Disarm `Drop` before `scope` leaves the loop so the test stays
            // independent of WindowServer.
            scope.keep();
            assert!(queried.get(), "{label}");
            assert_eq!(restored.get(), expected.map(|wid| (primed, wid)), "{label}");
        }
    }

    /// Only an app's own first-run windows are closed for the caller. A
    /// question about the caller's work (Delete Contents, a Save prompt) and
    /// a document window must never be.
    #[test]
    fn only_first_run_windows_are_dismissed() {
        for title in [
            "Welcome to LibreOffice!",
            "welcome to GnuCash",
            "Tip of the Day",
            "GnuCash Tip Of The Day",
        ] {
            assert!(super::is_first_run_window_title(title), "{title}");
        }
        for title in [
            "Delete Contents",
            "Save changes?",
            "Welcome.ods",
            "kestrel-wharf-reconciliation.ods",
            "Open",
            "",
        ] {
            assert!(!super::is_first_run_window_title(title), "{title}");
        }
    }

    /// The Find & Replace leak: the dialog keeps key, nothing redirects. Must
    /// refuse, never post.
    #[test]
    fn unconfirmed_key_window_refuses_instead_of_leaking() {
        for focused in [at(Some(9), Some(9)), at(None, None), at(Some(9), Some(7))] {
            let r = prime_exact_window_key(7, || focused, || true, || true);
            assert!(r.unwrap_err().contains("no keys were sent"));
        }
    }
}

#[cfg(test)]
mod repin_tests {
    use super::*;

    #[test]
    fn delivering_to_an_already_front_window_re_pins_the_overlay_after_the_event() {
        use crate::cursor::overlay::REPINS;
        let before = REPINS.get();
        let mut delivered = false;
        let result = deliver_then_repin_overlay(|| {
            delivered = true;
            // Not requested before the event has been delivered.
            assert_eq!(REPINS.get(), before);
            Ok(())
        });
        assert!(result.is_ok() && delivered);
        assert_eq!(REPINS.get(), before + 1);
    }
}

#[cfg(test)]
mod press_key_ipc_tests {
    use super::*;
    use crate::ax::exact_target::AxWindowId;
    use std::cell::Cell;

    fn focus_at(window: Option<AxWindowId>, element_window: Option<u32>) -> KeyFocus {
        KeyFocus {
            window,
            element_window,
        }
    }

    #[test]
    fn resolve_initial_key_focus_reuses_cached_values_and_skips_element_read_when_unmatched() {
        // Both cached (including `Some(None)`): zero live reads.
        let got = resolve_initial_key_focus(
            7,
            Some(AxWindowId::window(7)),
            Some(None),
            || panic!("must reuse cached window"),
            || panic!("must reuse cached element_window = None"),
        );
        assert_eq!(got, focus_at(Some(AxWindowId::window(7)), None));

        let got = resolve_initial_key_focus(
            7,
            Some(AxWindowId::window(7)),
            Some(Some(7)),
            || panic!("must reuse cached window"),
            || panic!("must reuse cached element_window = Some(7)"),
        );
        assert_eq!(got, focus_at(Some(AxWindowId::window(7)), Some(7)));

        // Cached window does not match target: skip reading element_window.
        let got = resolve_initial_key_focus(
            7,
            Some(AxWindowId::window(9)),
            None,
            || panic!("must reuse cached window"),
            || panic!("must not read element_window when another window is focused"),
        );
        assert_eq!(got, focus_at(Some(AxWindowId::window(9)), None));

        // Live window is None: skip reading element_window.
        let got = resolve_initial_key_focus(
            7,
            None,
            None,
            || None,
            || panic!("must not read element_window when no window is focused"),
        );
        assert_eq!(got, focus_at(None, None));

        // Cached window matches target, element_window absent: reads element_window live.
        let elem_reads = Cell::new(0);
        let got = resolve_initial_key_focus(
            7,
            Some(AxWindowId::window(7)),
            None,
            || panic!("must reuse cached window"),
            || {
                elem_reads.set(elem_reads.get() + 1);
                Some(7)
            },
        );
        assert_eq!(elem_reads.get(), 1);
        assert_eq!(got, focus_at(Some(AxWindowId::window(7)), Some(7)));
    }

    fn sample_window_desc(
        window_id: u32,
        pid: i32,
        layer: i32,
        is_on_screen: bool,
    ) -> crate::windows::WindowDescription {
        crate::windows::WindowDescription {
            window_id,
            pid,
            app_name: "Demo".into(),
            title: "Win".into(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width: 400.0,
                height: 300.0,
            },
            layer,
            is_on_screen,
            alpha: 1.0,
        }
    }

    #[test]
    fn resolve_order_before_skips_window_list_only_with_fresh_on_screen_slice() {
        let single_with_other_pid = [
            sample_window_desc(7, 42, 0, true),
            sample_window_desc(100, 99, 0, true),
            sample_window_desc(101, 42, 25, true),
            sample_window_desc(102, 42, 0, false),
        ];
        for previous in [None, Some(7)] {
            assert_eq!(
                resolve_order_before(42, 7, previous, Some(&single_with_other_pid), || {
                    panic!("must skip app_window_order when on_screen confirms sole layer-0 target")
                }),
                vec![7]
            );
            assert_eq!(
                resolve_order_before(42, 7, previous, Some(&[]), || {
                    panic!(
                        "must skip app_window_order when on_screen confirms zero layer-0 windows"
                    )
                }),
                Vec::<u32>::new()
            );
        }

        // Absent on_screen slice MUST query live even when previous matches target.
        let reads = Cell::new(0);
        let order = resolve_order_before(42, 7, Some(7), None, || {
            reads.set(reads.get() + 1);
            vec![7, 8]
        });
        assert_eq!(reads.get(), 1);
        assert_eq!(order, vec![7, 8]);

        // Two layer-0 on-screen windows for pid (e.g. a second window omitted from AXWindows)
        // or a single non-target layer-0 window or mismatched previous MUST query live.
        let two = [
            sample_window_desc(7, 42, 0, true),
            sample_window_desc(8, 42, 0, true),
        ];
        let order = resolve_order_before(42, 7, Some(7), Some(&two), || {
            reads.set(reads.get() + 1);
            vec![7, 8]
        });
        assert_eq!(reads.get(), 2);
        assert_eq!(order, vec![7, 8]);

        let other = [sample_window_desc(8, 42, 0, true)];
        let order = resolve_order_before(42, 7, Some(7), Some(&other), || {
            reads.set(reads.get() + 1);
            vec![8, 7]
        });
        assert_eq!(reads.get(), 3);
        assert_eq!(order, vec![8, 7]);

        let order = resolve_order_before(42, 7, Some(9), Some(&single_with_other_pid), || {
            reads.set(reads.get() + 1);
            vec![9, 7]
        });
        assert_eq!(reads.get(), 4);
        assert_eq!(order, vec![9, 7]);
    }

    #[test]
    fn primed_key_windows_enforces_stamp_observer_lru_and_generation_fence() {
        let mut cache = PrimedKeyWindows::with_capacity(2);
        let stamp_a = (100, 1);
        let stamp_reused = (100, 2);

        let g0 = cache.generation();
        assert!(cache.record(10, 7, stamp_a, 1, g0));
        assert!(cache.is_primed(10, 7, stamp_a, 1));

        // Stale generation fence rejects record (e.g. invalidated mid-prime).
        assert!(!cache.record(10, 8, stamp_a, 1, g0.wrapping_sub(1)));
        assert!(!cache.is_primed(10, 8, stamp_a, 1));

        // LRU eviction: add (20, 1), touch (10, 7), add (30, 2) -> (20, 1) evicted.
        assert!(cache.record(20, 1, stamp_a, 1, g0));
        assert!(cache.is_primed(10, 7, stamp_a, 1));
        assert!(cache.record(30, 2, stamp_a, 1, g0));
        assert!(cache.is_primed(10, 7, stamp_a, 1));
        assert!(cache.is_primed(30, 2, stamp_a, 1));
        assert!(!cache.is_primed(20, 1, stamp_a, 1));

        // PID reuse (start stamp mismatch) misses and evicts.
        assert!(!cache.is_primed(10, 7, stamp_reused, 1));
        assert!(!cache.is_primed(10, 7, stamp_a, 1));

        // Observer generation mismatch (disconnect/reconnect) misses and evicts.
        assert!(!cache.is_primed(30, 2, stamp_a, 2));
        assert!(!cache.is_primed(30, 2, stamp_a, 1));

        // `invalidate_pid` drops only matching pid and bumps generation.
        let g1 = cache.generation();
        assert!(cache.record(10, 7, stamp_a, 3, g1));
        assert!(cache.record(20, 9, stamp_a, 3, g1));
        cache.invalidate_pid(10);
        assert_ne!(cache.generation(), g1);
        assert!(!cache.is_primed(10, 7, stamp_a, 3));
        assert!(cache.is_primed(20, 9, stamp_a, 3));
        assert!(!cache.record(10, 7, stamp_a, 3, g1));

        // `invalidate_all` clears all entries and bumps generation.
        let g2 = cache.generation();
        cache.invalidate_all();
        assert_ne!(cache.generation(), g2);
        assert!(!cache.is_primed(20, 9, stamp_a, 3));
    }

    #[test]
    fn enter_exact_window_key_primes_once_and_preserves_initial_prime_for_elementless_window() {
        let mut cache = PrimedKeyWindows::with_capacity(8);
        let stamp = (42, 9);
        let obs_gen = 5;

        // First call: focused window matches 7, element_window is None -> must prime,
        // skips app_window_order using fresh on_screen slice, and records primed.
        let on_screen_single = [sample_window_desc(7, 42, 0, true)];
        let posts = Cell::new(0);
        let recorded_token = Cell::new(None);
        let initial_gen = cache.generation();
        let scope = enter_exact_window_key_with_policy(
            42,
            7,
            Some(&on_screen_single),
            || cache.is_primed(42, 7, stamp, obs_gen),
            |tok| recorded_token.set(Some(tok)),
            || focus_at(Some(AxWindowId::window(7)), None),
            || panic!("must skip app_window_order when fresh on_screen confirms sole window"),
            |_| {
                posts.set(posts.get() + 1);
                (true, Some(initial_gen))
            },
            || panic!("ax_focus must not run"),
            |_| String::new(),
        )
        .expect("first prime succeeds");
        assert!(scope.posted_records());
        assert!(!scope.needs_blocking_release());
        assert_eq!(posts.get(), 1);
        let tok = recorded_token.get().expect("must emit prime token");
        assert!(cache.record(42, 7, stamp, obs_gen, tok));
        drop(scope);

        // Second call while still primed: returns AlreadyKey with zero order reads or posts.
        let scope = enter_exact_window_key_with_policy::<u64>(
            42,
            7,
            None,
            || cache.is_primed(42, 7, stamp, obs_gen),
            |_| panic!("must not re-record when already primed"),
            || focus_at(Some(AxWindowId::window(7)), None),
            || panic!("must skip app_window_order when already primed"),
            |_| panic!("must not re-post key records when already primed"),
            || panic!("must not call ax_focus when already primed"),
            |_| String::new(),
        )
        .expect("second call hits primed cache");
        assert!(!scope.posted_records());
        drop(scope);

        // When settled_on is true, is_already_primed is not even queried.
        let scope = enter_exact_window_key_with_policy::<u64>(
            42,
            7,
            None,
            || panic!("must not consult primed cache when already settled"),
            |_| panic!("must not record"),
            || focus_at(Some(AxWindowId::window(7)), Some(7)),
            || panic!("must not read order"),
            |_| panic!("must not post"),
            || panic!("must not ax_focus"),
            |_| String::new(),
        )
        .expect("settled");
        assert!(!scope.posted_records());
        drop(scope);

        // When focused window is a sheet (own != root), do NOT bypass via primed cache
        // whether targeting the parent (7) or the sheet directly (99) with empty order_before.
        for (target_wid, order) in [(7, vec![7]), (99, Vec::new())] {
            let sheet_posts = Cell::new(0);
            let sheet_recorded = Cell::new(false);
            let scope = enter_exact_window_key_with_policy(
                42,
                target_wid,
                None,
                || panic!("must not consult primed cache for sheet (target {target_wid})"),
                |_| sheet_recorded.set(true),
                || focus_at(Some(AxWindowId::sheet(99, 7)), None),
                || order.clone(),
                |_| {
                    sheet_posts.set(sheet_posts.get() + 1);
                    (true, Some(1u64))
                },
                || panic!("ax_focus"),
                |_| String::new(),
            )
            .expect("sheet primed");
            assert_eq!(sheet_posts.get(), 1);
            assert!(
                !sheet_recorded.get(),
                "must not record sheet in PrimedKeyWindows (target {target_wid})"
            );
            scope.keep();
        }

        // When another restore candidate exists, do NOT record primed.
        let multi_recorded = Cell::new(false);
        let scope = enter_exact_window_key_with_policy(
            42,
            7,
            None,
            || false,
            |_| multi_recorded.set(true),
            || focus_at(Some(AxWindowId::window(7)), None),
            || vec![7, 8],
            |_| (true, Some(1u64)),
            || panic!("ax_focus"),
            |_| String::new(),
        )
        .expect("multi-window primed");
        assert!(scope.needs_blocking_release());
        assert!(!multi_recorded.get());
        scope.keep();

        // When prime fell back to AxFocusedWindow, do NOT record primed.
        let ax_recorded = Cell::new(false);
        let scope = enter_exact_window_key_with_policy::<u64>(
            42,
            7,
            None,
            || false,
            |_| ax_recorded.set(true),
            || focus_at(Some(AxWindowId::window(7)), None),
            || vec![7],
            |_| (false, None),
            || true,
            |_| String::new(),
        )
        .expect("ax_focus primed");
        assert_eq!(scope.primed, KeyPrime::AxFocusedWindow);
        assert!(!ax_recorded.get());
        drop(scope);

        // When post succeeded without confirmation (token == None), do NOT record primed.
        let unconfirmed_recorded = Cell::new(false);
        let scope = enter_exact_window_key_with_policy::<u64>(
            42,
            7,
            Some(&on_screen_single),
            || false,
            |_| unconfirmed_recorded.set(true),
            || focus_at(Some(AxWindowId::window(7)), None),
            || panic!("must skip order"),
            |_| (true, None),
            || panic!("ax_focus"),
            |_| String::new(),
        )
        .expect("unconfirmed post still routes_to target");
        assert_eq!(scope.primed, KeyPrime::KeyRecords);
        assert!(!unconfirmed_recorded.get());
        drop(scope);
    }

    #[test]
    fn primed_key_windows_enforces_ttl_and_confirmation_and_observer_gates() {
        let t0 = Instant::now();
        let ttl = Duration::from_secs(10);
        let mut cache = PrimedKeyWindows::with_capacity_and_ttl(4, ttl);
        let stamp = (7, 1);
        let g = cache.generation();
        assert!(cache.record_at(42, 7, stamp, 1, g, t0));
        assert!(cache.is_primed_at(42, 7, stamp, 1, t0 + ttl - Duration::from_millis(1)));
        // Absolute safety TTL: prior hit must not extend expiry past `t0 + ttl`.
        assert!(!cache.is_primed_at(42, 7, stamp, 1, t0 + ttl));
        // Expired entry is evicted.
        assert!(!cache.is_primed_at(42, 7, stamp, 1, t0));

        // Confirmation helper: settled skips AXFrontmost; timeout requires AXFrontmost == Some(true).
        assert!(prime_is_confirmed(true, || {
            panic!("must not read AXFrontmost when settled")
        }));
        assert!(prime_is_confirmed(false, || Some(true)));
        assert!(!prime_is_confirmed(false, || Some(false)));
        assert!(!prime_is_confirmed(false, || None));

        // `primed_observer_context_with` requires every observer gate.
        assert_eq!(
            primed_observer_context_with(
                42,
                true,
                || true,
                || true,
                || true,
                |_| Some(9),
                |_| Some(stamp),
            ),
            Some((9, stamp))
        );
        for (pid, conn, ws, space, lock, obs, st) in [
            (0, true, true, true, true, Some(9), Some(stamp)),
            (42, false, true, true, true, Some(9), Some(stamp)),
            (42, true, false, true, true, Some(9), Some(stamp)),
            (42, true, true, false, true, Some(9), Some(stamp)),
            (42, true, true, true, false, Some(9), Some(stamp)),
            (42, true, true, true, true, None, Some(stamp)),
            (42, true, true, true, true, Some(9), None),
        ] {
            assert_eq!(
                primed_observer_context_with(pid, conn, || ws, || space, || lock, |_| obs, |_| st),
                None
            );
        }
    }

    #[test]
    fn dismissing_first_run_blocker_marks_scope_mutated_even_when_retry_is_already_key() {
        let scope = enter_exact_window_key_retry_with(
            || Err("blocked".into()),
            || true,
            || {
                Ok(WindowKeyScope {
                    pid: 42,
                    target: 7,
                    previous: Some(7),
                    order_before: Vec::new(),
                    primed: KeyPrime::AlreadyKey,
                    dismissed_blocker: false,
                    activation: None,
                })
            },
        )
        .expect("retry succeeds");
        assert!(!scope.posted_records());
        assert!(!scope.has_activation());
        assert!(scope.mutated_focus());
    }

    #[tokio::test]
    async fn window_key_scope_release_async_is_inline_without_restore_candidate() {
        let already = WindowKeyScope {
            pid: 1,
            target: 7,
            previous: Some(9),
            order_before: vec![9, 7],
            primed: KeyPrime::AlreadyKey,
            dismissed_blocker: false,
            activation: None,
        };
        assert!(!already.needs_blocking_release());
        assert!(!already.mutated_focus());
        already.release_async().await;

        let single = WindowKeyScope {
            pid: 1,
            target: 7,
            previous: Some(7),
            order_before: vec![7],
            primed: KeyPrime::KeyRecords,
            dismissed_blocker: false,
            activation: None,
        };
        assert!(!single.needs_blocking_release());
        assert!(single.mutated_focus());
        single.release_async().await;

        let multi = WindowKeyScope {
            pid: 1,
            target: 7,
            previous: Some(9),
            order_before: vec![9, 7],
            primed: KeyPrime::KeyRecords,
            dismissed_blocker: false,
            activation: None,
        };
        assert!(multi.needs_blocking_release());
        multi.keep();
    }

    #[test]
    fn workspace_space_and_screen_lock_invalidation_clear_primed_key_windows() {
        let before = thread_primed_invalidations_for_test();
        crate::apps::handle_workspace_invalidation_notification();
        assert_eq!(thread_primed_invalidations_for_test(), before + 1);

        let before = thread_primed_invalidations_for_test();
        invalidate_space_cache();
        assert_eq!(thread_primed_invalidations_for_test(), before + 1);

        let before = thread_primed_invalidations_for_test();
        crate::session::handle_screen_lock_invalidation();
        assert_eq!(thread_primed_invalidations_for_test(), before + 1);
    }
}
