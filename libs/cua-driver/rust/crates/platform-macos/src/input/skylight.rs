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
use core_graphics::geometry::{CGPoint, CGRect};
use cua_driver_core::{
    desktop_state::{desktop, Dispatch, Mode, Window, Worker},
    os::{Refusal, RefusalCode},
};
use libc::pid_t;
use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::{c_void, CStr};
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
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
    /// `(cid)`, a +1 identifier string of the display with the active menu bar.
    fn copy_active_menu_bar_display_fn(u32) -> *mut c_void
        = c"SLSCopyActiveMenuBarDisplayIdentifier" | c"CGSCopyActiveMenuBarDisplayIdentifier";
    fn managed_display_get_current_space_fn(u32, *const c_void) -> u64
        = c"SLSManagedDisplayGetCurrentSpace" | c"CGSManagedDisplayGetCurrentSpace";
    /// `(psn, window, options)`
    fn set_front_process_fn(*const Psn, u32, u32) -> i32 = c"SLPSSetFrontProcessWithOptions";
    fn window_owner_fn(u32, u32, *mut u32) -> i32 = c"SLSGetWindowOwner";
    fn connection_psn_fn(u32, *mut Psn) -> i32 = c"SLSGetConnectionPSN";
    fn connection_pid_fn(u32, *mut pid_t) -> i32 = c"SLSConnectionGetPID" | c"CGSConnectionGetPID";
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
    fn iterator_pid_fn(*const c_void) -> pid_t = c"SLSWindowIteratorGetPID";
    fn iterator_level_fn(*const c_void) -> i32 = c"SLSWindowIteratorGetLevel";
    fn iterator_bounds_fn(*const c_void) -> CGRect = c"SLSWindowIteratorGetBounds";
    /// `(cid, psn, out connection)`: the WindowServer connection of a process.
    fn connection_for_psn_fn(u32, *const Psn, *mut u32) -> i32
        = c"SLSGetConnectionIDForPSN" | c"CGSGetConnectionIDForPSN";
    /// `(cid, owner connection, out count)`: how many windows `owner` has.
    fn window_count_fn(u32, u32, *mut c_int) -> i32 = c"SLSGetWindowCount" | c"CGSGetWindowCount";
    /// `(cid, owner connection, capacity, out ids, out count)`: the ids of
    /// every window `owner` has, on screen or not.
    fn window_list_fn(u32, u32, c_int, *mut u32, *mut c_int) -> i32
        = c"SLSGetWindowList" | c"CGSGetWindowList";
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

/// Outcome of one priming step (`key_records` or `ax_focus`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct PrimeAttempt {
    posted: bool,
    /// Focus already observed while waiting for the step to settle. When
    /// `Some`, callers reuse it directly instead of re-reading AX.
    observed: Option<KeyFocus>,
}

#[derive(Debug, PartialEq, Eq)]
enum KeyPrimeFailure {
    /// Entry was cancelled or its deadline expired before confirmation.
    Stopped(String),
    /// Priming completed without proving `target` receives keys.
    Unconfirmed {
        message: String,
        blocker: Option<u32>,
    },
}

impl KeyPrimeFailure {
    fn into_message(self) -> String {
        match self {
            Self::Stopped(message) | Self::Unconfirmed { message, .. } => message,
        }
    }
}

/// Typed error returned by [`enter_exact_window_key_with_hints`] so callers
/// can distinguish cooperative deadline/cancellation stops (which must fail
/// closed via `gate::stalled_refusal` without advising foreground delivery)
/// from genuine unconfirmed-key-window refusals.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyScopeError {
    Stopped,
    Unconfirmed(String),
}

fn scope_stopped_message(target: u32) -> String {
    format!(
        "window {target} could not be confirmed as the app's key window before the deadline, so no keys were sent"
    )
}

fn scope_cancelled_or_expired(cancel: Option<&AtomicBool>, deadline: Option<Instant>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Acquire))
        || deadline.is_some_and(|d| Instant::now() >= d)
}

fn set_scope_phase(phase: Option<&AtomicU8>, value: u8) {
    if let Some(phase) = phase {
        phase.store(value, Ordering::Release);
    }
}

fn prime_exact_window_key_with(
    target: u32,
    mut focus: impl FnMut() -> KeyFocus,
    mut focus_window_only: impl FnMut() -> KeyFocus,
    mut key_records: impl FnMut() -> PrimeAttempt,
    mut ax_focus: impl FnMut() -> PrimeAttempt,
    should_stop: impl Fn() -> bool,
) -> Result<(KeyPrime, Option<KeyFocus>), KeyPrimeFailure> {
    if should_stop() {
        return Err(KeyPrimeFailure::Stopped(scope_stopped_message(target)));
    }
    let initial = focus();
    if initial.settled_on(target) {
        return Ok((KeyPrime::AlreadyKey, Some(initial)));
    }
    let mut last_observed: Option<KeyFocus> = None;
    let mut observed_after = |attempt: PrimeAttempt| -> Result<Option<KeyFocus>, KeyPrimeFailure> {
        if !attempt.posted {
            return Ok(None);
        }
        if let Some(observed) = attempt.observed {
            return Ok(Some(observed));
        }
        if should_stop() {
            return Err(KeyPrimeFailure::Stopped(scope_stopped_message(target)));
        }
        Ok(Some(focus_window_only()))
    };
    // The records go out at most twice: WindowServer delivers them
    // asynchronously, and the second pass catches an app that was still
    // handling the first.
    for _ in 0..2 {
        if should_stop() {
            return Err(KeyPrimeFailure::Stopped(scope_stopped_message(target)));
        }
        let attempt = key_records();
        if let Some(observed) = observed_after(attempt)? {
            last_observed = Some(observed);
            if observed.routes_to(target) {
                return Ok((KeyPrime::KeyRecords, Some(observed)));
            }
        }
    }
    if should_stop() {
        return Err(KeyPrimeFailure::Stopped(scope_stopped_message(target)));
    }
    let attempt = ax_focus();
    if let Some(observed) = observed_after(attempt)? {
        last_observed = Some(observed);
        if observed.routes_to(target) {
            return Ok((KeyPrime::AxFocusedWindow, Some(observed)));
        }
    }
    if should_stop() {
        return Err(KeyPrimeFailure::Stopped(scope_stopped_message(target)));
    }
    let now = last_observed.unwrap_or_else(focus);
    let blocker = now.window.map(|window| window.own);
    Err(KeyPrimeFailure::Unconfirmed {
        message: format!(
            "window {target} could not be confirmed as the app's key window (the app's focused window is {:?}, its focused element is in window {:?}), so no keys were sent: they could have gone to another window of the same app. Close the other window, or use delivery_mode:\"foreground\"",
            now.window.map(|window| window.own),
            now.element_window
        ),
        blocker,
    })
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
    focus: impl FnMut() -> KeyFocus,
    mut key_records: impl FnMut() -> bool,
    mut ax_focus: impl FnMut() -> bool,
) -> Result<KeyPrime, String> {
    let focus = RefCell::new(focus);
    prime_exact_window_key_with(
        target,
        || (focus.borrow_mut())(),
        || (focus.borrow_mut())(),
        || PrimeAttempt {
            posted: key_records(),
            observed: None,
        },
        || PrimeAttempt {
            posted: ax_focus(),
            observed: None,
        },
        || false,
    )
    .map(|(primed, _)| primed)
    .map_err(KeyPrimeFailure::into_message)
}

/// Maximum time [`WindowKeyScope::drop`] / [`WindowKeyScope::release_async`]
/// may spend restoring the app's previous key window.
const KEY_SCOPE_RESTORE_DEADLINE: Duration = Duration::from_secs(2);
/// Tighter rollback budget used when entry fails or stops after posting key
/// records, sized to stay inside the 500 ms cooperative gate margin.
const KEY_SCOPE_ROLLBACK_DEADLINE: Duration = Duration::from_millis(400);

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
    /// The confirming `AXFocusedWindow` read on entry paired with the connected
    /// `DesktopState::epoch` captured immediately before that read.
    focused_window: Option<(crate::ax::exact_target::AxWindowId, u64)>,
    /// Cached PSN verified to belong to `pid`, reused across priming retries
    /// and restore on drop.
    cached_psn: Option<Psn>,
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

    /// The `AXFocusedWindow` proven when entering this scope and the connected
    /// `DesktopState::epoch` sampled immediately before that read.
    pub(crate) fn confirmed_focused_window(
        &self,
    ) -> Option<(crate::ax::exact_target::AxWindowId, u64)> {
        self.focused_window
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

/// Distinct candidate window IDs that [`restore_target`] might hand key back
/// to, excluding `0` and `target`, preserving `previous` before `order_before`.
fn restore_candidate_ids(target: u32, previous: Option<u32>, order_before: &[u32]) -> Vec<u32> {
    let mut out = Vec::new();
    for id in previous.into_iter().chain(order_before.iter().copied()) {
        if id != 0 && id != target && !out.contains(&id) {
            out.push(id);
        }
    }
    out
}

fn is_keyable_window_candidate(w: &crate::windows::WindowDescription, pid: pid_t) -> bool {
    is_keyable_window_candidate_with_previous(w, pid, None)
}

/// Like [`is_keyable_window_candidate`], exempting `previous` from the geometry
/// indicator-shape heuristic because `previous` came from `AXFocusedWindow` (a
/// real accessibility window, never a sharing-indicator pill).
fn is_keyable_window_candidate_with_previous(
    w: &crate::windows::WindowDescription,
    pid: pid_t,
    previous: Option<u32>,
) -> bool {
    w.pid == pid
        && w.layer == 0
        && w.is_on_screen
        && w.alpha.is_finite()
        && w.alpha > 0.0
        && w.bounds.width.is_finite()
        && w.bounds.height.is_finite()
        && w.bounds.width > 1.0
        && w.bounds.height > 1.0
        && (previous == Some(w.window_id) || !crate::windows::is_description_indicator_shaped(w))
}

fn app_window_order_in(windows: &[crate::windows::WindowDescription], pid: pid_t) -> Vec<u32> {
    windows
        .iter()
        .filter(|w| is_keyable_window_candidate(w, pid))
        .map(|w| w.window_id)
        .collect()
}

#[allow(clippy::too_many_arguments)]
fn app_window_order_for_entry_with(
    pid: pid_t,
    target_wid: u32,
    previous: Option<u32>,
    list_ids: impl FnOnce(pid_t) -> Option<Vec<u32>>,
    query_geoms: impl FnOnce(&[u32]) -> Option<Vec<QueriedWindowGeometry>>,
    describe_ids: impl FnOnce(&[u32]) -> Option<Vec<crate::windows::WindowDescription>>,
    on_screen_ids: impl FnOnce() -> Option<Vec<u32>>,
    fallback_on_screen: impl FnOnce() -> Vec<u32>,
) -> Vec<u32> {
    if let Some(raw_ids) = list_ids(pid) {
        let mut ids = Vec::with_capacity(raw_ids.len());
        for id in raw_ids {
            if id != 0 && !ids.contains(&id) {
                ids.push(id);
            }
        }
        if ids.is_empty() {
            return Vec::new();
        }
        let candidates = match query_geoms(&ids) {
            Some(geoms) => {
                let mut by_id = HashMap::with_capacity(geoms.len());
                let mut unique = true;
                for geom in geoms {
                    if by_id.insert(geom.window_id, geom).is_some() {
                        unique = false;
                        break;
                    }
                }
                if unique && ids.iter().all(|id| by_id.contains_key(id)) {
                    ids.iter()
                        .copied()
                        .filter(|id| {
                            let g = &by_id[id];
                            g.pid == pid
                                && g.layer == 0
                                && g.bounds.width.is_finite()
                                && g.bounds.height.is_finite()
                                && g.bounds.width > 1.0
                                && g.bounds.height > 1.0
                                && !crate::windows::is_bounds_indicator_shaped(g.layer, &g.bounds)
                        })
                        .collect()
                } else {
                    ids
                }
            }
            None => ids,
        };
        if candidates.is_empty() {
            return Vec::new();
        }
        if candidates.len() == 1
            && candidates[0] == target_wid
            && previous.is_none_or(|prev| prev == target_wid)
        {
            return candidates;
        }
        if let Some(described) = describe_ids(&candidates) {
            let mut keyable = app_window_order_in(&described, pid);
            if keyable.len() <= 1 {
                return keyable;
            }
            // `SLSGetWindowList` is not guaranteed to reflect recent raises;
            // rank 2+ candidates by the lightweight ID-only on-screen z-order.
            if let Some(z_order) = on_screen_ids() {
                let rank: HashMap<u32, usize> = z_order
                    .into_iter()
                    .enumerate()
                    .map(|(idx, id)| (id, idx))
                    .collect();
                keyable.retain(|id| rank.contains_key(id));
                keyable.sort_by_key(|id| rank[id]);
                return keyable;
            }
        }
    }
    fallback_on_screen()
}

/// `pid`'s keyable on-screen layer-0 windows, front to back, scoped to `pid`'s
/// own window IDs via `window_ids_of_pid` + `query_window_geometries` /
/// `describe_window_ids` instead of a full-desktop `CGWindowListCopyWindowInfo`.
fn app_window_order_for_entry(
    pid: pid_t,
    target_wid: u32,
    previous: Option<u32>,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
) -> Vec<u32> {
    if scope_cancelled_or_expired(cancel, deadline) {
        return Vec::new();
    }
    set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_WINDOWSERVER);
    app_window_order_for_entry_with(
        pid,
        target_wid,
        previous,
        window_ids_of_pid,
        query_window_geometries,
        |candidates| {
            if scope_cancelled_or_expired(cancel, deadline) {
                return Some(Vec::new());
            }
            crate::windows::describe_window_ids(candidates)
        },
        || {
            if scope_cancelled_or_expired(cancel, deadline) {
                return Some(Vec::new());
            }
            crate::windows::on_screen_window_ids()
        },
        || {
            if scope_cancelled_or_expired(cancel, deadline) {
                return Vec::new();
            }
            match crate::windows::on_screen_descriptions_shared_within(deadline) {
                crate::event_cache::Bounded::Ready(windows) => app_window_order_in(&windows, pid),
                crate::event_cache::Bounded::TimedOut => Vec::new(),
            }
        },
    )
}

fn on_screen_restore_candidates_in(
    windows: &[crate::windows::WindowDescription],
    pid: pid_t,
    previous: Option<u32>,
) -> Vec<u32> {
    windows
        .iter()
        .filter(|w| is_keyable_window_candidate_with_previous(w, pid, previous))
        .map(|w| w.window_id)
        .collect()
}

fn on_screen_restore_candidates(
    pid: pid_t,
    previous: Option<u32>,
    candidates: &[u32],
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Vec<u32> {
    if candidates.is_empty() || scope_cancelled_or_expired(cancel, deadline) {
        return Vec::new();
    }
    crate::windows::describe_window_ids(candidates)
        .map(|described| on_screen_restore_candidates_in(&described, pid, previous))
        .unwrap_or_default()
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
    /// (querying restore candidates and restoring another window as key).
    pub(crate) fn needs_blocking_release(&self) -> bool {
        self.primed != KeyPrime::AlreadyKey
            && has_restore_candidate(self.target, self.previous, &self.order_before)
    }

    /// Release this scope off the Tokio async executor whenever a blocking
    /// restore is required, bounded by [`KEY_SCOPE_RESTORE_DEADLINE`]. Returns
    /// inline without spawning when already key or when no restore candidate
    /// exists. `Drop` remains the synchronous fallback for cancellation and unwind.
    pub(crate) async fn release_async(mut self) {
        if !self.needs_blocking_release() {
            return;
        }
        // Bound the worker by `KEY_SCOPE_RESTORE_DEADLINE` without cancelling
        // it when the caller future is dropped so client disconnect still hands
        // key focus back to the previous window within the budget.
        let deadline = Instant::now() + KEY_SCOPE_RESTORE_DEADLINE;
        let worker = cua_driver_core::desktop_state::spawn_blocking(move || {
            self.release_with_budget(Some(deadline), None);
        });
        let _ = tokio::time::timeout(KEY_SCOPE_RESTORE_DEADLINE, worker).await;
    }

    fn release_with_budget(&mut self, deadline: Option<Instant>, cancel: Option<&AtomicBool>) {
        let primed = self.primed;
        if primed == KeyPrime::AlreadyKey
            || !has_restore_candidate(self.target, self.previous, &self.order_before)
        {
            self.primed = KeyPrime::AlreadyKey;
            return;
        }
        if scope_cancelled_or_expired(cancel, deadline) {
            self.primed = KeyPrime::AlreadyKey;
            return;
        }
        let candidates = restore_candidate_ids(self.target, self.previous, &self.order_before);
        let on_screen =
            on_screen_restore_candidates(self.pid, self.previous, &candidates, deadline, cancel);
        let Some(previous) =
            restore_target(self.target, self.previous, &self.order_before, &on_screen)
        else {
            self.primed = KeyPrime::AlreadyKey;
            return;
        };
        if scope_cancelled_or_expired(cancel, deadline) {
            self.primed = KeyPrime::AlreadyKey;
            return;
        }
        let mut cached_psn = self.cached_psn;
        match primed {
            KeyPrime::AlreadyKey => {}
            KeyPrime::KeyRecords => {
                post_window_key_records_inner(
                    self.pid,
                    Some(self.target),
                    previous,
                    &mut cached_psn,
                    deadline,
                    cancel,
                    None,
                    || None,
                );
            }
            KeyPrime::AxFocusedWindow => {
                set_app_focused_window_within(self.pid, previous, deadline, cancel);
            }
        }
        self.primed = KeyPrime::AlreadyKey;
    }
}

impl WindowKeyScope {
    #[cfg(test)]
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
        self.release_with_budget(Some(Instant::now() + KEY_SCOPE_RESTORE_DEADLINE), None);
    }
}

fn set_app_focused_window_within(
    pid: pid_t,
    wid: u32,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> bool {
    use crate::ax::{
        bindings::{listed_window_within, set_element_attr, Ax},
        responsiveness::{
            apply_messaging_timeout, ElementTimeoutReset, AX_MESSAGING_TIMEOUT_SECONDS,
        },
    };
    if scope_cancelled_or_expired(cancel, deadline) {
        return false;
    }
    invalidate_primed_key_windows_for_pid(pid);
    let ok = Ax::app(pid).is_some_and(|app| unsafe {
        let _reset = deadline.map(|_| ElementTimeoutReset::new(&app));
        let Some(window) = listed_window_within(*app, wid, deadline, cancel) else {
            return false;
        };
        if scope_cancelled_or_expired(cancel, deadline) {
            return false;
        }
        if apply_messaging_timeout(*app, deadline, AX_MESSAGING_TIMEOUT_SECONDS).is_none() {
            return false;
        }
        set_element_attr(*app, "AXFocusedWindow", &window) == 0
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
    /// Optional cooperative deadline bounding every AX and WindowServer call.
    pub(crate) deadline: Option<Instant>,
    /// Optional cancellation flag raised by the caller's outer timeout.
    pub(crate) cancel: Option<&'a AtomicBool>,
    /// Optional phase tag updated before AX and WindowServer calls.
    pub(crate) phase: Option<&'a AtomicU8>,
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
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
) -> KeyFocus {
    resolve_initial_key_focus(
        target_wid,
        cached_window,
        cached_element_window,
        || {
            set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_AX);
            crate::ax::bindings::focused_window_id_of_pid_within(pid, deadline, cancel)
        },
        || {
            set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_AX);
            crate::ax::bindings::focused_element_window_id_of_pid_within(pid, deadline, cancel)
        },
    )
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
    ax_frontmost_of_pid_within(pid, None, None)
}

fn ax_frontmost_of_pid_within(
    pid: pid_t,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Option<bool> {
    use crate::ax::responsiveness::{
        apply_messaging_timeout, ElementTimeoutReset, AX_MESSAGING_TIMEOUT_SECONDS,
    };
    if scope_cancelled_or_expired(cancel, deadline) {
        return None;
    }
    let app = crate::ax::bindings::Ax::app(pid)?;
    let _reset = deadline.map(|_| ElementTimeoutReset::new(&app));
    unsafe { apply_messaging_timeout(*app, deadline, AX_MESSAGING_TIMEOUT_SECONDS)? };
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
/// for, at most [`KEY_RECORD_SETTLE`], clamped to `deadline` and respecting
/// `cancel`.
fn await_record_taken_within(
    pid: pid_t,
    taken: &AxWait,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
) {
    if scope_cancelled_or_expired(cancel, deadline) {
        return;
    }
    let cap = match deadline {
        Some(d) => d
            .saturating_duration_since(Instant::now())
            .min(KEY_RECORD_SETTLE),
        None => KEY_RECORD_SETTLE,
    };
    if cap.is_zero() {
        return;
    }
    if taken.arrived(cap) {
        if scope_cancelled_or_expired(cancel, deadline) {
            return;
        }
        let turn_cap = match deadline {
            Some(d) => d
                .saturating_duration_since(Instant::now())
                .min(KEY_RECORD_SETTLE),
            None => KEY_RECORD_SETTLE,
        };
        if !turn_cap.is_zero() {
            // The notice goes out from inside the app's handler; let it finish.
            set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_AX);
            main_thread_turn(pid, turn_cap);
        }
    }
}

fn resolve_cached_psn_for_pid(pid: pid_t, wid: u32, cached_psn: &mut Option<Psn>) -> Option<Psn> {
    if let Some(psn) = *cached_psn {
        return Some(psn);
    }
    let psn = psn_of_window(wid, pid)?;
    if pid_of(psn) == Some(pid) {
        *cached_psn = Some(psn);
    }
    Some(psn)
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
    let mut cached = None;
    post_window_key_records_inner(pid, current, target, &mut cached, None, None, None, || None).0
}

/// Returns `(primed, posted_any, valid_token)`. Checks `cancel` / `deadline`
/// only before the very first record is posted; once any record is sent, the
/// remaining records are posted unconditionally (with only settle waits
/// clamped) so the app is never left defocused without a follow-up key record.
#[allow(clippy::too_many_arguments)]
fn post_window_key_records_inner(
    pid: pid_t,
    current: Option<u32>,
    target: u32,
    cached_psn: &mut Option<Psn>,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
    capture_token: impl FnOnce() -> Option<PrimeToken>,
) -> (bool, bool, Option<PrimeToken>) {
    if scope_cancelled_or_expired(cancel, deadline) {
        return (false, false, None);
    }
    KEY_FOCUS.end_detached();
    invalidate_primed_key_windows_for_pid(pid);
    let token = capture_token();
    set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_WINDOWSERVER);
    let Some(psn) = resolve_cached_psn_for_pid(pid, target, cached_psn) else {
        invalidate_primed_key_windows_for_pid(pid);
        crate::apps::invalidate_frontmost_pid_cache();
        return (false, false, None);
    };
    if scope_cancelled_or_expired(cancel, deadline) {
        invalidate_primed_key_windows_for_pid(pid);
        return (false, false, None);
    }
    let mut ok = true;
    let mut posted_any = false;
    // Key-window notices of the defocus can still trail in after it, so then
    // only the activation itself shows that the focus record was taken.
    let mut focus_shown_by = ACTIVATION_SIGNALS;
    if let Some(current) = defocused(current, target) {
        let taken = AxWait::arm(pid, &[AxSignal::Deactivated]);
        set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_WINDOWSERVER);
        let sent = post_records_to_psn(&psn, &[app_activation_record(current, false)]);
        posted_any |= sent;
        ok &= sent;
        await_record_taken_within(pid, &taken, deadline, cancel, phase);
        focus_shown_by = &[AxSignal::Activated];
    }
    if ok {
        let taken = AxWait::arm(pid, focus_shown_by);
        set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_WINDOWSERVER);
        let sent = post_records_to_psn(&psn, &[app_activation_record(target, true)]);
        posted_any |= sent;
        ok &= sent;
        await_record_taken_within(pid, &taken, deadline, cancel, phase);
    }
    let primed = ok && {
        set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_WINDOWSERVER);
        let sent = post_records_to_psn(&psn, &make_key_window_records(target));
        posted_any |= sent;
        sent
    };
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
    (primed, posted_any, valid_token)
}

/// The window the key records defocus first: none when it is `target`, since a
/// Qt app that loses and regains key resets the focus to its default field.
fn defocused(current: Option<u32>, target: u32) -> Option<u32> {
    current.filter(|&c| c != target)
}

/// Wait until the app's focus has reached `target`, polling for at most
/// `budget` clamped to `deadline`, and return the last observed `KeyFocus`
/// paired with the connected `DesktopState::epoch` captured before that read.
///
/// `budget` governs only how long to wait between reads; each individual AX
/// read is clamped to the overall `deadline` (and `AX_MESSAGING_TIMEOUT_SECONDS`)
/// so a slow but healthy app is not falsely rejected by a truncated slice. If
/// `deadline` or `cancel` expires mid-read, returns `None` (unproven) rather
/// than reporting "no focused window".
fn await_key_focus_within(
    pid: pid_t,
    target: u32,
    budget: Duration,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
    need_element: bool,
) -> Option<(KeyFocus, Option<u64>)> {
    if scope_cancelled_or_expired(cancel, deadline) {
        return None;
    }
    let step_deadline = match deadline {
        Some(d) => (Instant::now() + budget).min(d),
        None => Instant::now() + budget,
    };
    let mut last: Option<(KeyFocus, Option<u64>, Instant)> = None;
    desktop().poll(step_deadline, Duration::MAX, || {
        if scope_cancelled_or_expired(cancel, deadline) {
            return Some(());
        }
        let now = Instant::now();
        if now >= step_deadline
            && last
                .as_ref()
                .is_some_and(|(_, _, at)| at.elapsed() < Duration::from_millis(50))
        {
            return Some(());
        }
        let snap_before = desktop().snapshot();
        set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_AX);
        let window = crate::ax::bindings::focused_window_id_of_pid_within(pid, deadline, cancel);
        if scope_cancelled_or_expired(cancel, deadline) {
            last = None;
            return Some(());
        }
        let element_window = if need_element && window.is_some_and(|w| w.is(target)) {
            crate::ax::bindings::focused_element_window_id_of_pid_within(pid, deadline, cancel)
        } else {
            None
        };
        let focus = KeyFocus {
            window,
            element_window,
        };
        let epoch = snap_before.connected.then_some(snap_before.epoch);
        last = Some((focus, epoch, Instant::now()));
        let done = if need_element {
            focus.settled_on(target)
        } else {
            focus.routes_to(target)
        };
        if done || scope_cancelled_or_expired(cancel, deadline) || now >= step_deadline {
            Some(())
        } else {
            None
        }
    });
    if scope_cancelled_or_expired(cancel, deadline) {
        return None;
    }
    last.map(|(focus, epoch, _)| (focus, epoch))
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
fn first_run_blocker_within(
    pid: pid_t,
    target_wid: u32,
    known_blocker: Option<u32>,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
) -> Option<u32> {
    // Skip work when the last focus read already showed `target_wid` itself
    // (no competing blocker); otherwise re-read `AXFocusedWindow` live before
    // classifying so neither a transient failed read nor a late-landing key
    // record causes a wrong decision.
    if known_blocker == Some(target_wid) || scope_cancelled_or_expired(cancel, deadline) {
        return None;
    }
    set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_AX);
    let own = crate::ax::bindings::focused_window_id_of_pid_within(pid, deadline, cancel)?.own;
    if own == target_wid || scope_cancelled_or_expired(cancel, deadline) {
        return None;
    }
    set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_WINDOWSERVER);
    let crate::event_cache::Bounded::Ready(Some(info)) =
        crate::windows::describe_window_coalesced_within(own, deadline)
    else {
        return None;
    };
    (info.pid == pid && info.is_on_screen && is_first_run_window_title(&info.title)).then_some(own)
}

/// Close a first-run window that holds the app's key, so a key for another
/// window of the same app can be confirmed instead of refused. The window gets
/// the Escape key it already has focus for: no activation, no raise, no
/// pointer. Returns whether the window is gone.
fn dismiss_first_run_blocker_within(
    pid: pid_t,
    blocker: u32,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
) -> bool {
    if scope_cancelled_or_expired(cancel, deadline) {
        return false;
    }
    set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_AX);
    let still_focused = crate::ax::bindings::focused_window_id_of_pid_within(pid, deadline, cancel)
        .is_some_and(|window| window.own == blocker);
    if !still_focused || scope_cancelled_or_expired(cancel, deadline) {
        return false;
    }
    invalidate_primed_key_windows_for_pid(pid);
    set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_WINDOWSERVER);
    if Dispatch::current().check().is_err()
        || crate::input::keyboard::press_key(pid, "escape", &[]).is_err()
    {
        invalidate_primed_key_windows_for_pid(pid);
        return false;
    }
    let dismiss_deadline = {
        let cap = Instant::now() + Duration::from_millis(1500);
        deadline.map_or(cap, |d| d.min(cap))
    };
    let dismissed = desktop()
        .poll(dismiss_deadline, Duration::from_millis(50), || {
            if scope_cancelled_or_expired(cancel, deadline) {
                return Some(false);
            }
            set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_WINDOWSERVER);
            match crate::windows::describe_window_coalesced_within(blocker, Some(dismiss_deadline))
            {
                crate::event_cache::Bounded::Ready(info)
                    if info.as_ref().is_none_or(|info| !info.is_on_screen) =>
                {
                    Some(true)
                }
                crate::event_cache::Bounded::Ready(_) => None,
                crate::event_cache::Bounded::TimedOut => Some(false),
            }
        })
        .unwrap_or(false);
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
) -> Result<WindowKeyScope, KeyScopeError> {
    let deadline = hints.deadline;
    let cancel = hints.cancel;
    let phase = hints.phase;
    let last_blocker = std::cell::Cell::new(None);
    let stopped = std::cell::Cell::new(false);
    let result = enter_exact_window_key_retry_with(
        || match enter_exact_window_key_once(pid, target_wid, hints) {
            Ok(scope) => Ok(scope),
            Err(KeyPrimeFailure::Stopped(message)) => {
                stopped.set(true);
                Err(message)
            }
            Err(KeyPrimeFailure::Unconfirmed { message, blocker }) => {
                last_blocker.set(blocker);
                Err(message)
            }
        },
        || {
            !stopped.get()
                && !scope_cancelled_or_expired(cancel, deadline)
                && first_run_blocker_within(
                    pid,
                    target_wid,
                    last_blocker.get(),
                    deadline,
                    cancel,
                    phase,
                )
                .is_some_and(|b| dismiss_first_run_blocker_within(pid, b, deadline, cancel, phase))
        },
        || match enter_exact_window_key_once(
            pid,
            target_wid,
            KeyScopeEntryHints {
                deadline,
                cancel,
                phase,
                ..KeyScopeEntryHints::default()
            },
        ) {
            Ok(scope) => Ok(scope),
            Err(KeyPrimeFailure::Stopped(message)) => {
                stopped.set(true);
                Err(message)
            }
            Err(KeyPrimeFailure::Unconfirmed { message, .. }) => Err(message),
        },
    );
    result.map_err(|message| {
        if stopped.get() {
            KeyScopeError::Stopped
        } else {
            KeyScopeError::Unconfirmed(message)
        }
    })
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

#[cfg(test)]
#[allow(clippy::too_many_arguments)]
fn enter_exact_window_key_with_policy<T>(
    pid: pid_t,
    target_wid: u32,
    on_screen: Option<&[crate::windows::WindowDescription]>,
    is_already_primed: impl FnOnce() -> bool,
    record_primed: impl FnOnce(T),
    read_focus: impl FnMut() -> KeyFocus,
    read_order: impl FnOnce() -> Vec<u32>,
    mut post_records_for: impl FnMut(Option<u32>) -> (bool, Option<T>),
    mut ax_focus: impl FnMut() -> bool,
    describe_blocker: impl FnOnce(u32) -> String,
) -> Result<WindowKeyScope, String> {
    let read_focus = RefCell::new(read_focus);
    let mut read_order = Some(read_order);
    enter_exact_window_key_bounded(
        pid,
        target_wid,
        on_screen,
        is_already_primed,
        record_primed,
        || (read_focus.borrow_mut())(),
        || (read_focus.borrow_mut())(),
        |_| read_order.take().map_or_else(Vec::new, |f| f()),
        |previous| {
            let (posted, token) = post_records_for(previous);
            (
                PrimeAttempt {
                    posted,
                    observed: None,
                },
                token,
            )
        },
        || PrimeAttempt {
            posted: ax_focus(),
            observed: None,
        },
        describe_blocker,
        |_, _, _| {},
        || false,
    )
    .map_err(KeyPrimeFailure::into_message)
}

#[allow(clippy::too_many_arguments)]
fn enter_exact_window_key_bounded<T>(
    pid: pid_t,
    target_wid: u32,
    on_screen: Option<&[crate::windows::WindowDescription]>,
    is_already_primed: impl FnOnce() -> bool,
    record_primed: impl FnOnce(T),
    mut read_focus: impl FnMut() -> KeyFocus,
    mut read_focus_window_only: impl FnMut() -> KeyFocus,
    read_order: impl FnOnce(Option<u32>) -> Vec<u32>,
    mut post_records_for: impl FnMut(Option<u32>) -> (PrimeAttempt, Option<T>),
    mut ax_focus: impl FnMut() -> PrimeAttempt,
    describe_blocker: impl FnOnce(u32) -> String,
    on_rollback: impl FnOnce(KeyPrime, Option<u32>, Vec<u32>),
    should_stop: impl Fn() -> bool,
) -> Result<WindowKeyScope, KeyPrimeFailure> {
    if should_stop() {
        return Err(KeyPrimeFailure::Stopped(scope_stopped_message(target_wid)));
    }
    let before = read_focus();
    let previous = before.window.map(|window| window.own);
    // Check whether the target window is already settled (or was already primed
    // without an intervening deactivation/focus change/disconnect while still
    // the exact focused window) BEFORE querying `app_window_order`, so
    // steady-state windows perform zero WindowServer IPCs on entry and drop.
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
            focused_window: None,
            cached_psn: None,
        });
    }
    if should_stop() {
        return Err(KeyPrimeFailure::Stopped(scope_stopped_message(target_wid)));
    }
    let order_before = resolve_order_before(pid, target_wid, previous, on_screen, || {
        read_order(previous)
    });
    let mut initial = Some(before);
    let mut last_token: Option<T> = None;
    let mutated_method: std::cell::Cell<Option<KeyPrime>> = std::cell::Cell::new(None);
    let primed_result = prime_exact_window_key_with(
        target_wid,
        || initial.take().unwrap_or_else(&mut read_focus),
        &mut read_focus_window_only,
        || {
            let (attempt, token) = post_records_for(previous);
            if attempt.posted {
                mutated_method.set(Some(KeyPrime::KeyRecords));
            }
            last_token = token;
            attempt
        },
        || {
            let attempt = ax_focus();
            if attempt.posted {
                mutated_method.set(Some(KeyPrime::AxFocusedWindow));
            }
            attempt
        },
        &should_stop,
    );
    let (primed, last_focus) = match primed_result {
        Ok(ok) => ok,
        Err(failure) => {
            if let Some(method) = mutated_method.get() {
                // Only hand key back on failed entry when another window was
                // previously focused (or focus was unknown with another candidate);
                // never move key away from `target_wid` when it was already focused.
                if previous != Some(target_wid)
                    && has_restore_candidate(target_wid, previous, &order_before)
                {
                    on_rollback(method, previous, order_before);
                }
            }
            return Err(match failure {
                KeyPrimeFailure::Stopped(message) => KeyPrimeFailure::Stopped(message),
                KeyPrimeFailure::Unconfirmed { message, blocker } => {
                    if should_stop() {
                        KeyPrimeFailure::Stopped(scope_stopped_message(target_wid))
                    } else {
                        let described = blocker
                            .filter(|&own| own != target_wid)
                            .map(|own| (own, describe_blocker(own)));
                        KeyPrimeFailure::Unconfirmed {
                            message: with_blocker_hint(
                                message,
                                described.as_ref().map(|(id, t)| (*id, t.as_str())),
                            ),
                            blocker,
                        }
                    }
                }
            });
        }
    };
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
        focused_window: None,
        cached_psn: None,
    })
}

fn enter_exact_window_key_once(
    pid: pid_t,
    target_wid: u32,
    hints: KeyScopeEntryHints<'_>,
) -> Result<WindowKeyScope, KeyPrimeFailure> {
    let KeyScopeEntryHints {
        mut focused_window,
        mut focused_element_window,
        on_screen,
        allow_primed_cache,
        deadline,
        cancel,
        phase,
    } = hints;
    let initial_read = std::cell::Cell::new(true);
    let cached_psn = RefCell::new(None);
    let posted_any_record = std::cell::Cell::new(false);
    let rolled_back = std::cell::Cell::new(false);
    let recorded_order: RefCell<Option<(Option<u32>, Vec<u32>)>> = RefCell::new(None);
    let confirmed_focus = RefCell::new(None);
    let record_live_focus = |focus: KeyFocus, epoch: Option<u64>| {
        if let (Some(window), Some(epoch)) = (focus.window, epoch) {
            if window.is(target_wid) {
                *confirmed_focus.borrow_mut() = Some((window, epoch));
            }
        }
    };
    let scope = enter_exact_window_key_bounded(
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
            if initial_read.replace(false) {
                key_focus_of_pid_with_cached(
                    pid,
                    target_wid,
                    focused_window.take(),
                    focused_element_window.take(),
                    deadline,
                    cancel,
                    phase,
                )
            } else {
                let snap_before = desktop().snapshot();
                set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_AX);
                let window =
                    crate::ax::bindings::focused_window_id_of_pid_within(pid, deadline, cancel);
                let element_window = if window.is_some_and(|w| w.is(target_wid)) {
                    crate::ax::bindings::focused_element_window_id_of_pid_within(
                        pid, deadline, cancel,
                    )
                } else {
                    None
                };
                let focus = KeyFocus {
                    window,
                    element_window,
                };
                record_live_focus(focus, snap_before.connected.then_some(snap_before.epoch));
                focus
            }
        },
        || {
            let snap_before = desktop().snapshot();
            set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_AX);
            let window =
                crate::ax::bindings::focused_window_id_of_pid_within(pid, deadline, cancel);
            let focus = KeyFocus {
                window,
                element_window: None,
            };
            record_live_focus(focus, snap_before.connected.then_some(snap_before.epoch));
            focus
        },
        |previous| {
            let order =
                app_window_order_for_entry(pid, target_wid, previous, deadline, cancel, phase);
            *recorded_order.borrow_mut() = Some((previous, order.clone()));
            order
        },
        |previous| {
            let mut psn = *cached_psn.borrow();
            let (ok, posted_any, token) = post_window_key_records_inner(
                pid,
                previous,
                target_wid,
                &mut psn,
                deadline,
                cancel,
                phase,
                || {
                    allow_primed_cache
                        .then(|| capture_prime_token(pid))
                        .flatten()
                },
            );
            if posted_any {
                posted_any_record.set(true);
            }
            *cached_psn.borrow_mut() = psn;
            if ok {
                let observed = await_key_focus_within(
                    pid,
                    target_wid,
                    Duration::from_millis(400),
                    deadline,
                    cancel,
                    phase,
                    true,
                );
                let observed_focus = observed.map(|(focus, epoch)| {
                    record_live_focus(focus, epoch);
                    focus
                });
                let settled = observed_focus.is_some_and(|f| f.settled_on(target_wid));
                let confirmed = token.is_some()
                    && prime_is_confirmed(settled, || {
                        set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_AX);
                        ax_frontmost_of_pid_within(pid, deadline, cancel)
                    });
                if !confirmed && token.is_some() {
                    invalidate_primed_key_windows_for_pid(pid);
                }
                (
                    PrimeAttempt {
                        posted: true,
                        observed: observed_focus,
                    },
                    confirmed.then_some(token).flatten(),
                )
            } else {
                (
                    PrimeAttempt {
                        posted: false,
                        observed: None,
                    },
                    None,
                )
            }
        },
        || {
            set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_AX);
            let ok = set_app_focused_window_within(pid, target_wid, deadline, cancel);
            let observed = if ok {
                await_key_focus_within(
                    pid,
                    target_wid,
                    Duration::from_millis(200),
                    deadline,
                    cancel,
                    phase,
                    false,
                )
                .map(|(focus, epoch)| {
                    record_live_focus(focus, epoch);
                    focus
                })
            } else {
                None
            };
            PrimeAttempt {
                posted: ok,
                observed,
            }
        },
        |own| {
            if scope_cancelled_or_expired(cancel, deadline) {
                return String::new();
            }
            set_scope_phase(phase, crate::ax::exact_target::GATE_PHASE_WINDOWSERVER);
            match crate::windows::describe_window_coalesced_within(own, deadline) {
                crate::event_cache::Bounded::Ready(Some(info)) => info.title,
                _ => String::new(),
            }
        },
        |primed, previous, order_before| {
            rolled_back.set(true);
            let mut rollback = WindowKeyScope {
                pid,
                target: target_wid,
                previous,
                order_before,
                primed,
                dismissed_blocker: false,
                activation: None,
                focused_window: None,
                cached_psn: *cached_psn.borrow(),
            };
            rollback.release_with_budget(Some(Instant::now() + KEY_SCOPE_ROLLBACK_DEADLINE), None);
        },
        || scope_cancelled_or_expired(cancel, deadline),
    );
    let mut scope = match scope {
        Ok(scope) => scope,
        Err(err) => {
            if posted_any_record.get() && !rolled_back.get() {
                if let Some((previous, order_before)) = recorded_order.borrow_mut().take() {
                    if previous != Some(target_wid)
                        && has_restore_candidate(target_wid, previous, &order_before)
                    {
                        let mut rollback = WindowKeyScope {
                            pid,
                            target: target_wid,
                            previous,
                            order_before,
                            primed: KeyPrime::KeyRecords,
                            dismissed_blocker: false,
                            activation: None,
                            focused_window: None,
                            cached_psn: *cached_psn.borrow(),
                        };
                        rollback.release_with_budget(
                            Some(Instant::now() + KEY_SCOPE_ROLLBACK_DEADLINE),
                            None,
                        );
                    }
                }
                invalidate_primed_key_windows_for_pid(pid);
            }
            return Err(err);
        }
    };
    scope.cached_psn = *cached_psn.borrow();
    scope.focused_window = *confirmed_focus.borrow();
    if scope_cancelled_or_expired(cancel, deadline) {
        if scope.previous == Some(target_wid) {
            scope.keep();
        } else {
            scope.release_with_budget(Some(Instant::now() + KEY_SCOPE_ROLLBACK_DEADLINE), None);
        }
        return Err(KeyPrimeFailure::Stopped(scope_stopped_message(target_wid)));
    }
    Ok(scope)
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

/// Pay the one-time main WindowServer connection and `GetProcessForPID`
/// LaunchServices check-in off the critical capture path.
pub(crate) fn warm_process_lookup() {
    let _ = main_connection_id();
    if let Ok(pid) = pid_t::try_from(std::process::id()) {
        let _ = process_psn_for_pid(pid);
    }
}

/// The display whose menu bar belongs to the frontmost app: its UUID, or
/// `"Main"` when all displays share one Space.
pub(crate) fn active_menu_bar_display() -> Option<String> {
    use core_foundation::{
        base::{CFType, TCFType},
        string::CFString,
    };
    let raw = unsafe { copy_active_menu_bar_display_fn()?(main_connection_id()?) };
    if raw.is_null() {
        return None;
    }
    // SAFETY: a successful Copy returns an owned CoreFoundation object.
    let owned = unsafe { CFType::wrap_under_create_rule(raw as _) };
    owned.downcast::<CFString>().map(|id| id.to_string())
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

/// Frontmost mouse-receiving `(window_id, owner_connection_id)` at
/// CoreGraphics global point `(x, y)` strictly below `below_window` (or from
/// the front when `below_window == 0`), skipping click-through windows.
///
/// Used when AppKit's public `windowNumberAtPoint:belowWindowWithWindowNumber:`
/// cannot run (for example `--no-overlay`, direct MCP, or SDK
/// embedders without `NSApp` or a pumped main queue). Returns `None` on
/// non-finite coordinates, missing SPI/connection, error status, or no hit.
/// `owner_connection_id` may be `0` when WindowServer omits an owner
/// connection; callers must fail closed when resolving it via
/// [`connection_pid`].
pub(crate) fn window_at_point_and_owner_below(
    x: f64,
    y: f64,
    below_window: u32,
) -> Option<(u32, u32)> {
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
    (status == 0 && out_window != 0).then_some((out_window, out_owner))
}

/// Frontmost mouse-receiving window id at CoreGraphics global point `(x, y)`
/// strictly below `below_window` (or from the front when `below_window == 0`).
pub(crate) fn window_at_point_below(x: f64, y: f64, below_window: u32) -> Option<u32> {
    window_at_point_and_owner_below(x, y, below_window).map(|(window_id, _)| window_id)
}

/// Resolve a WindowServer connection id to its owning POSIX pid via
/// `SLSConnectionGetPID`. Returns `None` when `cid == 0`, the SPI is
/// unavailable, the lookup fails, or the returned pid is not positive.
pub(crate) fn connection_pid(cid: u32) -> Option<i32> {
    if cid == 0 {
        return None;
    }
    let lookup = connection_pid_fn()?;
    let mut pid: pid_t = 0;
    // SAFETY: `pid` is a valid initialized stack local matching SkyLight's
    // `SLSConnectionGetPID(CGSConnectionID, pid_t *)` ABI.
    let status = unsafe { lookup(cid, &mut pid) };
    (status == 0 && pid > 0).then_some(pid)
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

/// The ids of every window process `pid` owns, on screen or not, read from
/// that process's own WindowServer connection.
///
/// It costs a few small queries about one process, where the full window list
/// describes every window in the session and can take seconds on a busy
/// desktop. `None` when the process has no WindowServer connection, its
/// connection now belongs to another process, or a query fails.
const MAX_PID_CONNECTION_CACHE_ENTRIES: usize = 256;

#[derive(Clone, Copy)]
struct CachedPidConnection {
    stamp: crate::ax::enablement::ProcessStartStamp,
    connection_id: u32,
    last_used: u64,
}

#[derive(Default)]
struct PidConnectionCache {
    clock: u64,
    entries: HashMap<pid_t, CachedPidConnection>,
}

impl PidConnectionCache {
    fn lookup(
        &mut self,
        pid: pid_t,
        stamp: crate::ax::enablement::ProcessStartStamp,
    ) -> Option<u32> {
        let entry = self.entries.get_mut(&pid)?;
        if entry.stamp != stamp {
            self.entries.remove(&pid);
            return None;
        }
        self.clock = self.clock.wrapping_add(1);
        entry.last_used = self.clock;
        Some(entry.connection_id)
    }

    fn remember(
        &mut self,
        pid: pid_t,
        stamp: crate::ax::enablement::ProcessStartStamp,
        connection_id: u32,
    ) {
        if pid <= 0 || connection_id == 0 {
            return;
        }
        if !self.entries.contains_key(&pid)
            && self.entries.len() >= MAX_PID_CONNECTION_CACHE_ENTRIES
        {
            if let Some((&oldest, _)) = self.entries.iter().min_by_key(|(_, entry)| entry.last_used)
            {
                self.entries.remove(&oldest);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        self.entries.insert(
            pid,
            CachedPidConnection {
                stamp,
                connection_id,
                last_used: self.clock,
            },
        );
    }

    fn evict_if_matches(
        &mut self,
        pid: pid_t,
        stamp: crate::ax::enablement::ProcessStartStamp,
        connection_id: u32,
    ) {
        if self
            .entries
            .get(&pid)
            .is_some_and(|entry| entry.stamp == stamp && entry.connection_id == connection_id)
        {
            self.entries.remove(&pid);
        }
    }
}

fn pid_connection_cache() -> &'static Mutex<PidConnectionCache> {
    static CACHE: OnceLock<Mutex<PidConnectionCache>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(PidConnectionCache::default()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WindowIdsReadError {
    QueryFailed,
    Overflow,
}

fn resolve_connection_id_for_pid(cid: u32, pid: pid_t) -> Option<u32> {
    let psn = process_psn_for_pid(pid)?;
    let mut owner = 0u32;
    // SAFETY: `psn` and `owner` are valid initialized locals matching
    // `SLSGetConnectionIDForPSN(CGSConnectionID, const ProcessSerialNumber *,
    // CGSConnectionID *)`.
    let status = unsafe { connection_for_psn_fn()?(cid, &psn, &mut owner) };
    (status == 0 && owner != 0 && connection_pid(owner) == Some(pid)).then_some(owner)
}

fn window_ids_of_pid_with(
    cache: &Mutex<PidConnectionCache>,
    pid: pid_t,
    get_stamp: impl Fn(pid_t) -> Option<crate::ax::enablement::ProcessStartStamp>,
    mut resolve_owner: impl FnMut(pid_t) -> Option<u32>,
    mut read_windows: impl FnMut(u32) -> Result<Vec<u32>, WindowIdsReadError>,
) -> Option<Vec<u32>> {
    if pid <= 0 {
        return None;
    }
    let stamp = get_stamp(pid);
    if let Some(stamp) = stamp {
        let cached_owner = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .lookup(pid, stamp);
        if let Some(owner) = cached_owner {
            match read_windows(owner) {
                Ok(ids) => return Some(ids),
                Err(WindowIdsReadError::Overflow) => return None,
                Err(WindowIdsReadError::QueryFailed) => {
                    // Evict stale connection id and fall through to one fresh resolution.
                    cache
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .evict_if_matches(pid, stamp, owner);
                }
            }
        }
    }
    let owner = resolve_owner(pid)?;
    if owner == 0 {
        return None;
    }
    let ids = read_windows(owner).ok()?;
    if let Some(stamp) = stamp {
        if get_stamp(pid) == Some(stamp) {
            cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .remember(pid, stamp, owner);
        }
    }
    Some(ids)
}

pub(crate) fn window_ids_of_pid(pid: pid_t) -> Option<Vec<u32>> {
    if pid <= 0 {
        return None;
    }
    let cid = main_connection_id()?;
    let count = window_count_fn()?;
    let list = window_list_fn()?;
    window_ids_of_pid_with(
        pid_connection_cache(),
        pid,
        crate::ax::enablement::process_start_stamp,
        |target_pid| resolve_connection_id_for_pid(cid, target_pid),
        |owner| {
            window_ids_result_with(
                || {
                    let mut n: c_int = 0;
                    // SAFETY: `n` is a valid initialized local.
                    let status = unsafe { count(cid, owner, &mut n) };
                    (status == 0).then(|| usize::try_from(n).ok()).flatten()
                },
                |buffer| {
                    let capacity = c_int::try_from(buffer.len()).ok()?;
                    let mut n: c_int = 0;
                    // SAFETY: `buffer` holds `capacity` writable ids.
                    let status = unsafe { list(cid, owner, capacity, buffer.as_mut_ptr(), &mut n) };
                    (status == 0).then(|| usize::try_from(n).ok()).flatten()
                },
            )
        },
    )
}

/// Initial buffer size for `window_ids_result_with`. Reading
/// directly into 64 slots avoids the separate `SLSGetWindowCount` round trip
/// for processes with fewer than 64 windows (including idle panel services with
/// 0–4 windows); larger lists still size via `count` and retry once with slack.
const INITIAL_WINDOW_IDS_CAPACITY: usize = 64;

/// Read a window id list via `list`, calling `count` only if the initial
/// buffer fills. A list that still fills the retry buffer is refused
/// (`Err(WindowIdsReadError::Overflow)`) rather than truncated.
fn window_ids_result_with(
    mut count: impl FnMut() -> Option<usize>,
    mut list: impl FnMut(&mut [u32]) -> Option<usize>,
) -> Result<Vec<u32>, WindowIdsReadError> {
    let mut ids = vec![0u32; INITIAL_WINDOW_IDS_CAPACITY];
    let written = list(&mut ids).ok_or(WindowIdsReadError::QueryFailed)?;
    if written < INITIAL_WINDOW_IDS_CAPACITY {
        ids.truncate(written);
        ids.retain(|id| *id != 0);
        return Ok(ids);
    }
    let capacity = count()
        .and_then(|n| n.checked_add(256))
        .ok_or(WindowIdsReadError::QueryFailed)?;
    ids.clear();
    ids.resize(capacity, 0);
    let written = list(&mut ids).ok_or(WindowIdsReadError::QueryFailed)?;
    if written >= capacity {
        return Err(WindowIdsReadError::Overflow);
    }
    ids.truncate(written);
    ids.retain(|id| *id != 0);
    Ok(ids)
}

#[cfg(test)]
fn window_ids_with(
    count: impl FnMut() -> Option<usize>,
    list: impl FnMut(&mut [u32]) -> Option<usize>,
) -> Option<Vec<u32>> {
    window_ids_result_with(count, list).ok()
}

/// Minimal per-window geometry record read directly from `SLSWindowQueryWindows`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct QueriedWindowGeometry {
    pub(crate) window_id: u32,
    pub(crate) pid: i32,
    pub(crate) layer: i32,
    pub(crate) bounds: crate::windows::WindowBounds,
}

/// Read `(window_id, pid, layer, bounds)` for `ids` via `SLSWindowQueryWindows`
/// without requesting names, titles, or `CGWindowList` dictionary payloads.
///
/// Returns `None` if any SkyLight symbol is unavailable, the query fails, or
/// any returned entry has a non-positive PID or non-finite/negative size so
/// callers can fall back cleanly to `CGWindowListCreateDescriptionFromArray`.
pub(crate) fn query_window_geometries(ids: &[u32]) -> Option<Vec<QueriedWindowGeometry>> {
    use core_foundation::{array::CFArray, base::TCFType, number::CFNumber};

    if ids.is_empty() {
        return Some(Vec::new());
    }
    let cid = main_connection_id().filter(|&id| id != 0)?;
    let query_windows = window_query_fn()?;
    let copy_windows = query_result_windows_fn()?;
    let advance = iterator_advance_fn()?;
    let window_of = iterator_window_id_fn()?;
    let pid_of = iterator_pid_fn()?;
    let level_of = iterator_level_fn()?;
    let bounds_of = iterator_bounds_fn()?;

    let numbers: Vec<CFNumber> = ids
        .iter()
        .map(|&id| CFNumber::from(i64::from(id)))
        .collect();
    let cf_ids = CFArray::from_CFTypes(&numbers);
    // SAFETY: `cf_ids` is a valid CFArray of CFNumber window ids; the returned
    // query and iterator follow CoreFoundation create/copy ownership rules and
    // are both released before returning.
    unsafe {
        let query = query_windows(cid, cf_ids.as_concrete_TypeRef() as *const c_void, 0);
        if query.is_null() {
            return None;
        }
        let iterator = copy_windows(query);
        core_foundation::base::CFRelease(query as _);
        if iterator.is_null() {
            return None;
        }
        let mut out = Vec::with_capacity(ids.len());
        let mut ok = true;
        while advance(iterator) {
            let window_id = window_of(iterator);
            let pid = pid_of(iterator);
            let layer = level_of(iterator);
            let rect = bounds_of(iterator);
            if window_id == 0
                || pid <= 0
                || !rect.origin.x.is_finite()
                || !rect.origin.y.is_finite()
                || !rect.size.width.is_finite()
                || !rect.size.height.is_finite()
                || rect.size.width < 0.0
                || rect.size.height < 0.0
            {
                ok = false;
                break;
            }
            out.push(QueriedWindowGeometry {
                window_id,
                pid,
                layer,
                bounds: crate::windows::WindowBounds {
                    x: rect.origin.x,
                    y: rect.origin.y,
                    width: rect.size.width,
                    height: rect.size.height,
                },
            });
        }
        core_foundation::base::CFRelease(iterator as _);
        ok.then_some(out)
    }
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
const MANAGED_SPACE_CACHE_TTL: Duration = Duration::from_secs(300);

fn managed_space_cache_ttl() -> Duration {
    crate::event_cache::jittered_observer_ttl(MANAGED_SPACE_CACHE_TTL)
}

/// The active Space and the Space map of the displays.
type ManagedSpaces = (Option<u64>, Arc<ManagedDisplaySpaces>);

static MANAGED_SPACES: EventCache<ManagedSpaces> = EventCache::new();

/// Monotonic counter bumped whenever the managed-display Space cache is
/// invalidated (Space change, display reconfiguration, session activation, or
/// observer installation).
pub(crate) fn space_cache_generation() -> u64 {
    MANAGED_SPACES.generation()
}

/// Invalidate the cached managed-display Space map immediately (called on
/// `NSWorkspaceActiveSpaceDidChangeNotification`, display reconfiguration, and
/// session activation).
pub(crate) fn invalidate_space_cache() {
    MANAGED_SPACES.invalidate();
    invalidate_primed_key_windows();
    crate::windows::invalidate_window_description_cache();
    crate::windows::invalidate_panel_negative_cache();
    crate::capture::invalidate_window_parent_cache();
    crate::capture::invalidate_visible_frame_cache();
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
    let mapped = cache.get(managed_space_cache_ttl(), || {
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

    /// True when every managed display has exactly one Space and it matches
    /// that display's active Space, read strictly from the observer-fenced
    /// cache with zero IPC (`false` when cold or expired).
    pub(crate) fn cached_all_displays_single_space() -> bool {
        MANAGED_SPACES
            .peek(managed_space_cache_ttl())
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
    counts_itself_active(pid)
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
        .poll(end, Duration::from_millis(5), || ready().then_some(()))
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

    /// Refuse unless the window can take the input now (see [`in_front`]). An
    /// app that names no focused window still gets input addressed to its pid.
    fn prove_in_front(self, psn: Psn) -> anyhow::Result<()> {
        let Self {
            pid, window, hid, ..
        } = self;
        let key = focused_window(pid, window);
        anyhow::ensure!(
            front_psn() == Some(psn) && key.map_or(!hid, |w| w.is(window)),
            not_focused(focus_failure_hint(pid, window))
        );
        anyhow::ensure!(
            !hid || counts_itself_active(pid),
            not_focused(": its app has not become active".to_owned())
        );
        Ok(())
    }

    /// The window comes forward to take global HID input.
    pub(crate) fn hid(pid: pid_t, window: u32) -> Self {
        Self {
            hid: true,
            ..Self::assist(pid, window)
        }
    }
}

/// A worker for one delivery. Its request retains the original front process
/// and key window across a contiguous run, and owns the handback on drop.
pub(crate) struct ForegroundHold {
    target: ForegroundTarget,
    held: Held,
}

enum Held {
    /// Without the private SPI a pid-addressed delivery still reaches the app.
    Unassisted,
    /// The desktop is the agent's: nothing is handed back.
    Direct { exact: bool, psn: Psn },
    /// Inside another hold of the same window.
    Nested,
    /// Dropped in this order: the handback, then the turn.
    Borrowed {
        worker: Worker,
        psn: Psn,
        _turn: Option<Turn>,
    },
}

/// Tell a front app that has not taken its activation that it is active, with
/// AppKit's own event (see [`app_activation_record`]).
fn tell_active(pid: pid_t, psn: Psn, wid: u32) {
    if counts_itself_active(pid) {
        return;
    }
    invalidate_primed_key_windows_for_pid(pid);
    post_records_to_psn(&psn, &[app_activation_record(wid, true)]);
    invalidate_primed_key_windows_for_pid(pid);
}

/// Whether the target can take the input now. WindowServer names a front process
/// as soon as it is asked to, and an app that is still inactive already names
/// its main window as the focused one, so neither shows that the app took the
/// activation. Until it did, AppKit spends a mouse-down on activating it and the
/// view under the pointer never gets the press. Global input therefore also
/// needs the app to count itself active.
fn in_front(
    process: bool,
    focused: impl FnOnce() -> bool,
    hid: bool,
    active: impl FnOnce() -> bool,
) -> bool {
    process && focused() && (!hid || active())
}

/// Whether `pid` counts itself active (its `NSApp.isActive`).
fn counts_itself_active(pid: pid_t) -> bool {
    ax_frontmost_of_pid(pid) == Some(true)
}

fn focused_window(pid: pid_t, wid: u32) -> Option<crate::ax::exact_target::AxWindowId> {
    use crate::ax::bindings::{focused_window_id_of_pid, inline_editor_open};
    // Finder's inline rename editor belongs to this window even when the
    // app omits AXFocusedWindow. Never front an already exact Chromium
    // renderer again, as that discards its current text responder.
    focused_window_id_of_pid(pid).or_else(|| {
        inline_editor_open(pid, wid).then(|| crate::ax::exact_target::AxWindowId::window(wid))
    })
}

impl ForegroundHold {
    pub(crate) fn acquire(
        target: ForegroundTarget,
        activate: Option<fn(i32, u32)>,
    ) -> anyhow::Result<Self> {
        let ForegroundTarget { pid, window, .. } = target;
        Self::acquire_with(target, activate, || {
            crate::windows::resolve_window_owner(pid, window)
        })
    }

    fn acquire_with(
        target: ForegroundTarget,
        activate: Option<fn(i32, u32)>,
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
        let current_key = focused_window(pid, wid);
        let exact = keeps_exact_focus(previous, psn, current_key, wid);
        // When an attached sheet already holds key focus on `wid`, make/raise
        // the sheet itself so we don't steal key status back to the blocked
        // parent window.
        let key_wid = current_key.filter(|w| w.is(wid)).map_or(wid, |w| w.own);
        let fronted = || {
            in_front(
                front_psn() == Some(psn),
                || window_focused(pid, wid),
                hid,
                || counts_itself_active(pid),
            )
        };
        // Nothing to bring forward, unless global input would find the app
        // still inactive.
        let ready = exact && (!hid || counts_itself_active(pid));
        if direct {
            // No handback, process inventory or previous key-window query. A
            // global HID event still needs an exact destination that takes it.
            if !ready {
                anyhow::ensure!(
                    return_key_to(pid, key_wid),
                    "WindowServer rejected foreground activation"
                );
                if hid && !settles(activation_end(), fronted) {
                    tell_active(pid, psn, key_wid);
                    settles(activation_end(), fronted);
                }
            }
            return Ok(hold(Held::Direct { exact: ready, psn }));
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
        let target = Window {
            pid: pid as u32,
            id: wid.into(),
        };
        let worker = Worker::begin(
            target,
            prior,
            if exact { Mode::Active } else { Mode::Borrowed },
            move |_| {
                if exact
                    || front_psn() != Some(psn)
                    || !crate::focus_steal::can_restore(previous_pid, previous_key.map(|w| w.own))
                {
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
        if !ready && worker.first {
            context.check()?;
            anyhow::ensure!(
                front_psn() == Some(previous),
                "focus changed before activation"
            );
            let front = || {
                invalidate_primed_key_windows();
                let status = unsafe { set(&psn, key_wid, 0x400) };
                invalidate_primed_key_windows();
                crate::apps::invalidate_frontmost_pid_cache();
                make_exact_window_key(pid, key_wid);
                crate::ax::bindings::raise_exact_window_of_pid(pid, key_wid);
                status == 0
            };
            if let Some(activate) = activate {
                activate(pid, wid);
            } else {
                anyhow::ensure!(front(), "WindowServer rejected foreground activation");
            }
            if !settles(activation_end(), fronted) {
                if hid {
                    check_window_owner_from(pid, wid, owner_of())?;
                }
                front();
                if hid {
                    tell_active(pid, psn, key_wid);
                }
                settles(activation_end(), fronted);
            }
        }
        context.check()?;
        Ok(hold(Held::Borrowed {
            worker,
            psn,
            _turn: turn,
        }))
    }

    /// The window that was brought forward, and its process.
    pub(crate) fn window(&self) -> (pid_t, u32) {
        (self.target.pid, self.target.window)
    }

    /// Order the window to the front again. One that had the focus already was
    /// not raised for this delivery, and another app's window can lie over it.
    pub(crate) fn raise(&self) {
        let (pid, wid) = self.window();
        let key = focused_window(pid, wid).filter(|w| w.is(wid));
        crate::ax::bindings::raise_exact_window_of_pid(pid, key.map_or(wid, |w| w.own));
    }

    /// Whether the window was fronted. `false` leaves the delivery to the pid.
    pub(crate) fn assisted(&self) -> bool {
        !matches!(self.held, Held::Unassisted)
    }

    /// Prove once more that the target has the focus, and run `action`. What
    /// the target needs first (enablement, element focus, a settle) belongs
    /// before this call, while the loan is still being acquired.
    pub(crate) fn send<T>(&self, action: impl FnOnce() -> anyhow::Result<T>) -> anyhow::Result<T> {
        let context = Dispatch::current();
        match &self.held {
            Held::Unassisted => action(),
            Held::Direct { exact, psn } => {
                context.admit()?;
                if !exact && self.target.hid {
                    self.target.prove_in_front(*psn)?;
                }
                deliver_then_repin_overlay(action)
            }
            Held::Nested => {
                context.admit()?;
                action()
            }
            Held::Borrowed { worker, psn, .. } => {
                context.check()?;
                deliver_then_repin_overlay(|| {
                    worker
                        .validate(|| self.target.prove_in_front(*psn))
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

    /// A click was sent as soon as WindowServer had named the front process,
    /// while Chrome was still inactive and dropped the press.
    #[test]
    fn global_input_waits_for_an_app_that_counts_itself_active() {
        let unread = || -> bool { panic!("one fact already decides") };
        assert!(!in_front(true, || true, true, || false));
        assert!(in_front(true, || true, true, || true));
        assert!(!in_front(true, || false, true, unread));
        assert!(!in_front(false, unread, true, unread));
        assert!(
            in_front(true, || true, false, unread),
            "input addressed to a pid does not depend on it"
        );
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
            focused_window: None,
            cached_psn: None,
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
            let hold = ForegroundHold::acquire_with(target, None, || owner.clone());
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
        assert_eq!(
            super::window_at_point_and_owner_below(f64::NAN, 0.0, 0),
            None
        );
        assert_eq!(super::connection_pid(0), None);
        let _guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = super::space_cache_generation();
        super::invalidate_space_cache();
        assert_ne!(super::space_cache_generation(), before);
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

    #[test]
    fn app_window_order_in_excludes_non_keyable_and_indicator_windows() {
        let make = |window_id, alpha, width, height| crate::windows::WindowDescription {
            window_id,
            pid: 42,
            app_name: "App".into(),
            title: String::new(),
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width,
                height,
            },
            layer: 0,
            is_on_screen: true,
            alpha,
        };
        let windows = [
            make(1, 0.0, 400.0, 300.0),      // transparent
            make(2, f64::NAN, 400.0, 300.0), // NaN alpha
            make(3, 1.0, 1.0, 300.0),        // 1px helper
            make(4, 1.0, 400.0, 1.0),        // 1px helper
            make(5, 1.0, f64::NAN, 300.0),   // non-finite width
            make(6, 1.0, 66.0, 20.0),        // sharing-indicator shaped
            make(7, 1.0, 400.0, 300.0),      // real keyable window
        ];
        assert_eq!(app_window_order_in(&windows, 42), vec![7]);
    }

    #[test]
    fn app_window_order_for_entry_scopes_to_pid_and_skips_describe_when_sole_target() {
        let geom = |window_id, pid, layer, width, height| QueriedWindowGeometry {
            window_id,
            pid,
            layer,
            bounds: crate::windows::WindowBounds {
                x: 0.0,
                y: 0.0,
                width,
                height,
            },
        };
        // Only target 10 survives after excluding layer-3, 1x1 helper, and 66x20 indicator.
        let order = app_window_order_for_entry_with(
            42,
            10,
            Some(10),
            |_| Some(vec![10, 11, 12, 13, 10]),
            |ids| {
                assert_eq!(ids, &[10, 11, 12, 13]);
                Some(vec![
                    geom(10, 42, 0, 800.0, 600.0),
                    geom(11, 42, 3, 200.0, 200.0),
                    geom(12, 42, 0, 1.0, 1.0),
                    geom(13, 42, 0, 66.0, 20.0),
                ])
            },
            |_| panic!("must skip describe_ids when only target survives geometry filter"),
            || panic!("must skip on_screen_ids when only target survives"),
            || panic!("must not fall back to full-desktop scan"),
        );
        assert_eq!(order, vec![10]);

        // Two keyable windows -> describe_ids only called for those two, then
        // reordered front-to-back using the lightweight ID-only on-screen list.
        let described_ids = RefCell::new(Vec::new());
        let order = app_window_order_for_entry_with(
            42,
            10,
            Some(10),
            |_| Some(vec![20, 10, 12]),
            |_| {
                Some(vec![
                    geom(20, 42, 0, 500.0, 400.0),
                    geom(10, 42, 0, 800.0, 600.0),
                    geom(12, 42, 0, 1.0, 1.0),
                ])
            },
            |ids| {
                *described_ids.borrow_mut() = ids.to_vec();
                Some(vec![
                    crate::windows::fixture(20, 42, 0, [0.0, 0.0, 500.0, 400.0]),
                    crate::windows::fixture(10, 42, 0, [0.0, 0.0, 800.0, 600.0]),
                ])
            },
            || Some(vec![999, 10, 888, 20]),
            || panic!("must not fall back to full-desktop scan"),
        );
        assert_eq!(*described_ids.borrow(), vec![20, 10]);
        assert_eq!(order, vec![10, 20]);

        // If on_screen_ids is unavailable with 2+ candidates, fall back.
        let fell_back_rank = std::cell::Cell::new(false);
        let order = app_window_order_for_entry_with(
            42,
            10,
            Some(10),
            |_| Some(vec![20, 10]),
            |_| None,
            |_| {
                Some(vec![
                    crate::windows::fixture(20, 42, 0, [0.0, 0.0, 500.0, 400.0]),
                    crate::windows::fixture(10, 42, 0, [0.0, 0.0, 800.0, 600.0]),
                ])
            },
            || None,
            || {
                fell_back_rank.set(true);
                vec![10, 20]
            },
        );
        assert!(fell_back_rank.get());
        assert_eq!(order, vec![10, 20]);

        // Unavailable pid window list -> falls back.
        let fell_back = std::cell::Cell::new(false);
        let order = app_window_order_for_entry_with(
            42,
            10,
            None,
            |_| None,
            |_| panic!("must not query geometries without ids"),
            |_| panic!("must not describe without ids"),
            || panic!("must not read on_screen_ids without ids"),
            || {
                fell_back.set(true);
                vec![10]
            },
        );
        assert!(fell_back.get());
        assert_eq!(order, vec![10]);
    }

    #[test]
    fn on_screen_restore_candidates_preserves_indicator_shaped_previous_window() {
        let windows = [
            crate::windows::fixture(9, 42, 0, [0.0, 0.0, 100.0, 30.0]),
            crate::windows::fixture(11, 42, 0, [0.0, 0.0, 66.0, 20.0]),
            crate::windows::fixture(12, 42, 0, [0.0, 0.0, 500.0, 400.0]),
        ];
        // Window 9 came from AXFocusedWindow (`previous`), so it is kept even
        // though it is indicator-shaped; non-previous window 11 is filtered out.
        assert_eq!(
            on_screen_restore_candidates_in(&windows, 42, Some(9)),
            vec![9, 12]
        );
        assert_eq!(
            on_screen_restore_candidates_in(&windows, 42, None),
            vec![12]
        );
    }

    #[test]
    fn restore_candidate_ids_deduplicates_and_excludes_target_and_zero() {
        assert_eq!(
            restore_candidate_ids(7, Some(9), &[0, 7, 9, 5, 9, 3]),
            vec![9, 5, 3]
        );
        assert_eq!(
            restore_candidate_ids(7, Some(7), &[7, 0]),
            Vec::<u32>::new()
        );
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
        use super::{
            managed_space_cache_ttl, managed_spaces, ManagedDisplaySpaces, MANAGED_SPACES,
            MANAGED_SPACE_CACHE_TTL,
        };
        use crate::event_cache::EventCache;
        use std::collections::HashMap;
        use std::time::Duration;

        assert_eq!(MANAGED_SPACE_CACHE_TTL, Duration::from_secs(300));
        let jittered = managed_space_cache_ttl();
        assert!(jittered >= Duration::from_secs(255) && jittered <= Duration::from_secs(345));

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
                    focused_window: None,
                    cached_psn: None,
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
            focused_window: None,
            cached_psn: None,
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
                focused_window: None,
                cached_psn: None,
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
                    focused_window: None,
                    cached_psn: None,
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
            focused_window: None,
            cached_psn: None,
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
            focused_window: None,
            cached_psn: None,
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
            focused_window: None,
            cached_psn: None,
        };
        assert!(multi.needs_blocking_release());
        multi.keep();
    }

    #[test]
    fn prime_reuses_observed_focus_and_fails_closed_on_stop() {
        let at = |window: Option<u32>, element_window: Option<u32>| {
            focus_at(window.map(AxWindowId::window), element_window)
        };
        let full_reads = Cell::new(0);
        let window_only_reads = Cell::new(0);
        let target_focus = at(Some(7), None);
        let (primed, observed) = super::prime_exact_window_key_with(
            7,
            || {
                full_reads.set(full_reads.get() + 1);
                at(Some(9), Some(9))
            },
            || {
                window_only_reads.set(window_only_reads.get() + 1);
                panic!("must reuse observed focus instead of re-reading AX")
            },
            || super::PrimeAttempt {
                posted: true,
                observed: Some(target_focus),
            },
            || panic!("ax_focus must not run after key_records confirmed target"),
            || false,
        )
        .expect("primed using observed focus");
        assert_eq!(primed, KeyPrime::KeyRecords);
        assert_eq!(observed, Some(target_focus));
        assert_eq!(full_reads.get(), 1);
        assert_eq!(window_only_reads.get(), 0);

        // When observed is None, post-step check uses window-only reader (not full reader).
        let full_reads2 = Cell::new(0);
        let window_only_reads2 = Cell::new(0);
        let (primed2, _) = super::prime_exact_window_key_with(
            7,
            || {
                full_reads2.set(full_reads2.get() + 1);
                at(Some(9), None)
            },
            || {
                window_only_reads2.set(window_only_reads2.get() + 1);
                at(Some(7), None)
            },
            || super::PrimeAttempt {
                posted: true,
                observed: None,
            },
            || panic!("ax_focus"),
            || false,
        )
        .expect("primed using window-only fallback");
        assert_eq!(primed2, KeyPrime::KeyRecords);
        assert_eq!(full_reads2.get(), 1);
        assert_eq!(window_only_reads2.get(), 1);

        // When stopped, fail closed without invoking any step.
        let err = super::prime_exact_window_key_with(
            7,
            || panic!("must not read focus once stopped"),
            || panic!("must not read window once stopped"),
            || panic!("must not post key records once stopped"),
            || panic!("must not set ax focus once stopped"),
            || true,
        )
        .expect_err("must fail closed when stopped");
        assert!(matches!(err, super::KeyPrimeFailure::Stopped(_)));
    }

    #[test]
    fn key_scope_entry_and_release_fail_closed_and_skip_work_when_expired() {
        let cancel = std::sync::atomic::AtomicBool::new(true);
        let expired = std::time::Instant::now() - std::time::Duration::from_millis(1);
        for (deadline, cancel_flag) in [(Some(expired), None), (None, Some(&cancel))] {
            let err = super::enter_exact_window_key_with_hints(
                42,
                7,
                super::KeyScopeEntryHints {
                    deadline,
                    cancel: cancel_flag,
                    ..super::KeyScopeEntryHints::default()
                },
            )
            .err()
            .expect("expired or cancelled entry must fail closed");
            assert_eq!(err, super::KeyScopeError::Stopped);
        }

        let mut scope = super::WindowKeyScope {
            pid: 42,
            target: 7,
            previous: Some(9),
            order_before: vec![9, 7],
            primed: KeyPrime::KeyRecords,
            dismissed_blocker: false,
            activation: None,
            focused_window: Some((crate::ax::exact_target::AxWindowId::window(7), 55)),
            cached_psn: None,
        };
        assert_eq!(
            scope.confirmed_focused_window(),
            Some((crate::ax::exact_target::AxWindowId::window(7), 55))
        );
        scope.release_with_budget(Some(expired), None);
        assert!(!scope.needs_blocking_release());

        // When entry stops after posting key records, rollback runs with previous window.
        let stop = Cell::new(false);
        let rolled = RefCell::new(None);
        let err = super::enter_exact_window_key_bounded::<()>(
            42,
            7,
            None,
            || false,
            |_| {},
            || focus_at(Some(AxWindowId::window(9)), Some(9)),
            || panic!("must not re-read after stop"),
            |_| vec![9, 7],
            |_| {
                stop.set(true);
                (
                    super::PrimeAttempt {
                        posted: true,
                        observed: None,
                    },
                    None,
                )
            },
            || panic!("ax_focus must not run after stop"),
            |_| panic!("describe_blocker must not run after stop"),
            |method, prev, order| *rolled.borrow_mut() = Some((method, prev, order)),
            || stop.get(),
        )
        .err()
        .expect("must stop");
        assert!(matches!(err, super::KeyPrimeFailure::Stopped(_)));
        assert_eq!(
            *rolled.borrow(),
            Some((KeyPrime::KeyRecords, Some(9), vec![9, 7]))
        );

        // When target 7 was already AXFocusedWindow, failed entry must not roll back to sibling 9.
        let stop2 = Cell::new(false);
        let rolled2 = Cell::new(false);
        let err2 = super::enter_exact_window_key_bounded::<()>(
            42,
            7,
            None,
            || false,
            |_| {},
            || focus_at(Some(AxWindowId::window(7)), None),
            || panic!("must not re-read after stop"),
            |_| vec![7, 9],
            |_| {
                stop2.set(true);
                (
                    super::PrimeAttempt {
                        posted: true,
                        observed: None,
                    },
                    None,
                )
            },
            || panic!("ax_focus"),
            |_| panic!("describe_blocker"),
            |_, _, _| rolled2.set(true),
            || stop2.get(),
        )
        .err()
        .expect("must stop");
        assert!(matches!(err2, super::KeyPrimeFailure::Stopped(_)));
        assert!(!rolled2.get());
    }

    #[test]
    fn workspace_space_and_screen_lock_invalidation_clear_primed_key_windows() {
        let _guard = crate::windows::WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = thread_primed_invalidations_for_test();
        crate::apps::handle_workspace_invalidation_notification(
            "NSWorkspaceDidHideApplicationNotification",
        );
        assert_eq!(thread_primed_invalidations_for_test(), before + 1);

        let before = thread_primed_invalidations_for_test();
        invalidate_space_cache();
        assert_eq!(thread_primed_invalidations_for_test(), before + 1);

        let before = thread_primed_invalidations_for_test();
        crate::session::handle_screen_lock_invalidation();
        assert_eq!(thread_primed_invalidations_for_test(), before + 1);
    }
}

#[cfg(test)]
mod window_ids_tests {
    use super::{
        window_ids_of_pid_with, window_ids_with, PidConnectionCache, WindowIdsReadError,
        MAX_PID_CONNECTION_CACHE_ENTRIES,
    };
    use std::cell::Cell;
    use std::sync::Mutex;

    #[test]
    fn window_ids_of_pid_caches_connection_and_evicts_on_stamp_or_query_error() {
        let cache = Mutex::new(PidConnectionCache::default());
        let resolves = Cell::new(0usize);
        let stamp = Cell::new(Some((100u64, 1u64)));

        // First call resolves and caches the verified connection id.
        let ids = window_ids_of_pid_with(
            &cache,
            500,
            |_| stamp.get(),
            |_| {
                resolves.set(resolves.get() + 1);
                Some(42)
            },
            |owner| {
                assert_eq!(owner, 42);
                Ok(vec![10, 20])
            },
        );
        assert_eq!(ids, Some(vec![10, 20]));
        assert_eq!(resolves.get(), 1);

        // Second call with matching (pid, start_stamp) reuses cached connection id
        // without calling `resolve_owner` (skipping GetProcessForPID / PSN / ConnectionGetPID).
        let ids = window_ids_of_pid_with(
            &cache,
            500,
            |_| stamp.get(),
            |_| panic!("cache hit must not re-resolve connection id"),
            |owner| {
                assert_eq!(owner, 42);
                Ok(vec![10, 21])
            },
        );
        assert_eq!(ids, Some(vec![10, 21]));
        assert_eq!(resolves.get(), 1);

        // Start stamp change (PID reuse) evicts and re-resolves immediately.
        stamp.set(Some((100u64, 2u64)));
        let ids = window_ids_of_pid_with(
            &cache,
            500,
            |_| stamp.get(),
            |_| {
                resolves.set(resolves.get() + 1);
                Some(43)
            },
            |owner| {
                assert_eq!(owner, 43);
                Ok(vec![30])
            },
        );
        assert_eq!(ids, Some(vec![30]));
        assert_eq!(resolves.get(), 2);

        // Query failure on a cached connection id evicts and re-resolves once.
        let read_attempts = Cell::new(0usize);
        let ids = window_ids_of_pid_with(
            &cache,
            500,
            |_| stamp.get(),
            |_| {
                resolves.set(resolves.get() + 1);
                Some(44)
            },
            |owner| {
                read_attempts.set(read_attempts.get() + 1);
                if owner == 43 {
                    Err(WindowIdsReadError::QueryFailed)
                } else {
                    assert_eq!(owner, 44);
                    Ok(vec![40])
                }
            },
        );
        assert_eq!(ids, Some(vec![40]));
        assert_eq!(resolves.get(), 3);
        assert_eq!(read_attempts.get(), 2);

        // Repeated query failure after one fresh resolution fails closed (`None`)
        // and does not leave a broken connection id cached.
        let ids = window_ids_of_pid_with(
            &cache,
            500,
            |_| stamp.get(),
            |_| {
                resolves.set(resolves.get() + 1);
                Some(45)
            },
            |_| Err(WindowIdsReadError::QueryFailed),
        );
        assert_eq!(ids, None);
        assert_eq!(resolves.get(), 4);
        assert!(!cache.lock().unwrap().entries.contains_key(&500));

        // Overflow on a cached connection returns `None` without discarding or
        // retrying resolution.
        assert_eq!(
            window_ids_of_pid_with(&cache, 500, |_| stamp.get(), |_| Some(46), |_| Ok(vec![1]),),
            Some(vec![1])
        );
        assert_eq!(
            window_ids_of_pid_with(
                &cache,
                500,
                |_| stamp.get(),
                |_| panic!("overflow must not re-resolve connection"),
                |owner| {
                    assert_eq!(owner, 46);
                    Err(WindowIdsReadError::Overflow)
                },
            ),
            None
        );

        // Missing start stamp bypasses the cache without inserting.
        assert_eq!(
            window_ids_of_pid_with(&cache, 600, |_| None, |_| Some(66), |_| Ok(vec![6])),
            Some(vec![6])
        );
        assert!(!cache.lock().unwrap().entries.contains_key(&600));

        // Capacity stays bounded at MAX_PID_CONNECTION_CACHE_ENTRIES.
        let cap_cache = Mutex::new(PidConnectionCache::default());
        for pid in 1..=(MAX_PID_CONNECTION_CACHE_ENTRIES as i32 + 5) {
            let _ = window_ids_of_pid_with(
                &cap_cache,
                pid,
                |p| Some((p as u64, 1)),
                |p| Some(p as u32 + 1000),
                |_| Ok(vec![]),
            );
        }
        assert_eq!(
            cap_cache.lock().unwrap().entries.len(),
            MAX_PID_CONNECTION_CACHE_ENTRIES
        );
    }

    #[test]
    fn window_ids_are_read_whole_or_not_at_all() {
        // A small list fits in the initial buffer in one RPC without calling `count`.
        let mut lists = 0;
        let ids = window_ids_with(
            || panic!("count must be skipped when initial list buffer fits"),
            |buffer| {
                lists += 1;
                buffer[..2].copy_from_slice(&[28053, 28059]);
                Some(2)
            },
        );
        assert_eq!(ids, Some(vec![28053, 28059]));
        assert_eq!(lists, 1);

        // Filling the initial buffer triggers `count` and one retry with slack.
        let mut lists = 0;
        let mut counts = 0;
        let ids = window_ids_with(
            || {
                counts += 1;
                Some(80)
            },
            |buffer| {
                lists += 1;
                if lists == 1 {
                    buffer.fill(7);
                    return Some(buffer.len());
                }
                assert_eq!(buffer.len(), 80 + 256);
                buffer[..3].copy_from_slice(&[7, 8, 9]);
                Some(3)
            },
        );
        assert_eq!(ids, Some(vec![7, 8, 9]));
        assert_eq!(lists, 2);
        assert_eq!(counts, 1);

        // A list that keeps filling the buffer is refused, never truncated.
        assert_eq!(
            window_ids_with(|| Some(1), |buffer| Some(buffer.len())),
            None
        );
        // A failed list or a failed `count` after overflow is refused.
        assert_eq!(window_ids_with(|| panic!("no count"), |_| None), None);
        assert_eq!(window_ids_with(|| None, |buffer| Some(buffer.len())), None);
        // A process without windows finishes in one RPC without calling `count`.
        assert_eq!(
            window_ids_with(|| panic!("no count"), |_| Some(0)),
            Some(vec![])
        );
        // `INITIAL_WINDOW_IDS_CAPACITY - 1` still fits without calling `count`.
        let max_inline = super::INITIAL_WINDOW_IDS_CAPACITY - 1;
        let ids = window_ids_with(
            || panic!("no count at capacity - 1"),
            |buffer| {
                for (i, slot) in buffer[..max_inline].iter_mut().enumerate() {
                    *slot = (i as u32) + 1;
                }
                Some(max_inline)
            },
        )
        .unwrap();
        assert_eq!(ids.len(), max_inline);
        // Retry path strips embedded zeros and clears prior buffer entries.
        let mut lists = 0;
        let ids = window_ids_with(
            || Some(4),
            |buffer| {
                lists += 1;
                if lists == 1 {
                    buffer.fill(99);
                    return Some(buffer.len());
                }
                assert!(buffer.iter().all(|&v| v == 0));
                buffer[..3].copy_from_slice(&[7, 0, 9]);
                Some(3)
            },
        );
        assert_eq!(ids, Some(vec![7, 9]));
        // Retry `list` failure and `count` arithmetic overflow are refused.
        let mut lists = 0;
        assert_eq!(
            window_ids_with(
                || Some(4),
                |buffer| {
                    lists += 1;
                    (lists == 1).then_some(buffer.len())
                },
            ),
            None
        );
        assert_eq!(
            window_ids_with(|| Some(usize::MAX), |buffer| Some(buffer.len())),
            None
        );
    }
}
