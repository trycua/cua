// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows as WindowServer describes them, backed by a generation-fenced
//! process-local description cache and single-flight coalescing. Direct reads
//! and `list_windows` stay strictly 0-TTL; the latest on-screen scan may be
//! retained in an observer-fenced cache solely for contiguous
//! `list_windows` -> action pairs.

mod action;
mod cache;
mod covering;
mod services;

pub(crate) use action::{ActionWindowSnapshot, FocusedElementStamp, OnScreenWindows};
pub(crate) use cache::{
    cached_descriptions_for_pid, cached_window_description, describe_window_coalesced,
    describe_window_coalesced_within, invalidate_window_description,
    invalidate_window_description_cache, observer_backed_cached_window_description,
    try_cached_preflight_window_owner, window_description_invalidation_token,
    InvalidateWindowCacheGuard,
};
#[cfg(test)]
pub(crate) use cache::{
    record_window_description_for_test, reset_thread_ipc_counters_for_test,
    thread_ipc_counters_for_test, thread_presence_lookups_for_test, WINDOW_CACHE_TEST_LOCK,
};
pub(crate) use covering::{
    bounds_contain_point, front_window_at, is_visible_window, outside_own_surfaces, press_cover,
    same_app_surface_over_in, same_app_surface_over_targeted, window_covering, Cover,
    TargetedPopupCheck, DOCK_WINDOW_LAYER,
};
#[cfg(test)]
pub(crate) use services::{
    has_cached_panel_negative_for_test, has_cached_panel_service_windows_for_test,
    seed_panel_negative_for_test, seed_panel_service_windows_for_test, PanelCheckSource,
    PanelPrewarmOutcome, TestPanelServiceGate,
};
pub(crate) use services::{
    invalidate_panel_negative_cache, invalidate_panel_negative_for_pid,
    invalidate_panel_negative_window, is_bounds_indicator_shaped, is_description_indicator_shaped,
    is_indicator_shaped, is_open_save_panel_for_request_within, is_open_save_panel_within,
    panel_key_recipient, prewarm_panel_classification, prewarm_panel_service_cache,
    prewarm_panel_service_for_pid, prewarm_panel_service_if_single, window_sharing_indicator_ids,
    window_sharing_indicator_ids_in, PanelCheckMeta, PanelRoute,
};

use crate::input::skylight::SpaceQuery;
use core_foundation::{
    array::{CFArray, CFArrayCreate, CFArrayRef, CFIndex},
    base::{kCFAllocatorDefault, CFGetTypeID, CFTypeRef, TCFType},
    boolean::CFBoolean,
    dictionary::CFDictionary,
    number::CFNumber,
    string::CFString,
};
use cua_driver_contract::WindowKind;
use cua_driver_core::os::{Refusal, RefusalCode};
use cua_driver_core::{desktop_state::desktop, window_target::z_index_from_front_to_back};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    os::raw::c_void,
    sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock},
    time::{Duration, Instant},
};

/// Safety TTL for the observer-fenced cross-call `OnScreenWindows` snapshot
/// retained for strictly contiguous `list_windows` -> action pairs.
pub(crate) const ON_SCREEN_CACHE_TTL: Duration = cache::WINDOW_DESCRIPTION_CACHE_TTL;
/// Upper bound on cached WindowServer connection-id -> POSIX pid mappings.
const CONNECTION_PID_CACHE_CAPACITY: usize = 64;

#[cfg(test)]
thread_local! {
    static THREAD_ON_SCREEN_LIST_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// The area two window bounds share; zero when they only touch or are apart.
pub(crate) fn overlap_area(left: &WindowBounds, right: &WindowBounds) -> f64 {
    let width = (left.x + left.width).min(right.x + right.width) - left.x.max(right.x);
    let height = (left.y + left.height).min(right.y + right.height) - left.y.max(right.y);
    if width > 0.0 && height > 0.0 {
        width * height
    } else {
        0.0
    }
}

/// One window as WindowServer describes it, before Space membership and
/// stacking order are attached.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct WindowDescription {
    pub(crate) window_id: u32,
    pub(crate) pid: i32,
    pub(crate) app_name: String,
    pub(crate) title: String,
    pub(crate) bounds: WindowBounds,
    pub(crate) layer: i32,
    pub(crate) is_on_screen: bool,
    /// `kCGWindowAlpha`: 0 is fully transparent.
    pub(crate) alpha: f64,
}

impl WindowDescription {
    /// Whether this is an invisible helper such as the one UserNotificationCenter
    /// keeps next to its alerts: fully transparent and too small for any alert.
    /// Either one alone does not count (an alert may be fading in).
    pub(crate) fn is_invisible_helper(&self) -> bool {
        self.alpha <= 0.0
            && self.bounds.width < MIN_MODAL_PANEL_EDGE_PT
            && self.bounds.height < MIN_MODAL_PANEL_EDGE_PT
    }
}

/// An opaque window on screen, for tests.
#[cfg(test)]
pub(crate) fn fixture(window_id: u32, pid: i32, layer: i32, frame: [f64; 4]) -> WindowDescription {
    let [x, y, width, height] = frame;
    WindowDescription {
        window_id,
        pid,
        app_name: format!("App{pid}"),
        title: String::new(),
        bounds: WindowBounds {
            x,
            y,
            width,
            height,
        },
        layer,
        is_on_screen: true,
        alpha: 1.0,
    }
}

/// The same window as the window list gives it, for tests.
#[cfg(test)]
pub(crate) fn listed(window: WindowDescription) -> WindowInfo {
    WindowInfo {
        window_id: window.window_id,
        pid: window.pid,
        app_name: window.app_name,
        title: window.title,
        bounds: window.bounds,
        layer: window.layer,
        z_index: None,
        is_on_screen: window.is_on_screen,
        current_space_id: None,
        on_current_space: None,
        space_ids: None,
        kind: Default::default(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WindowInfo {
    pub window_id: u32,
    pub pid: i32,
    pub app_name: String,
    pub title: String,
    pub bounds: WindowBounds,
    pub layer: i32,
    pub z_index: Option<usize>,
    pub is_on_screen: bool,
    /// Active Space on the display WindowServer associates with this window.
    /// This can differ between windows when displays use independent Spaces.
    pub current_space_id: Option<u64>,
    pub on_current_space: Option<bool>,
    pub space_ids: Option<Vec<u64>>,
    /// [`WindowKind::Normal`] until [`crate::window_kind::classify`] ran.
    #[serde(skip)]
    pub kind: WindowKind,
}

/// One read of the window list.
pub(crate) struct WindowEnumeration {
    pub(crate) windows: Vec<WindowInfo>,
    pub(crate) current_space_id: Option<u64>,
    /// Every window of the read, whatever its layer or owner.
    pub(crate) described: Vec<WindowDescription>,
}

// ── CGWindow option flags ─────────────────────────────────────────────────────
// Apple-canonical kCG* naming preserved to match the public Apple headers — the
// upper-case-globals lint would rename them to KCG_..., which would silently
// shadow the Apple-namespaced constant references in any future code that
// re-introduces them. Mirrors platform-windows::uia/windows_enum.rs which uses
// the same allow for UIA_* constants.
#[allow(non_upper_case_globals)]
const kCGWindowListExcludeDesktopElements: u32 = 16;
#[allow(non_upper_case_globals)]
const kCGWindowListOptionOnScreenOnly: u32 = 1;
#[allow(non_upper_case_globals)]
const kCGWindowListOptionOnScreenAboveWindow: u32 = 2;
#[allow(non_upper_case_globals)]
const kCGWindowListOptionIncludingWindow: u32 = 8;
#[allow(non_upper_case_globals)]
const kCGNullWindowID: u32 = 0;
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCreate(option: u32, relativeToWindow: u32) -> CFArrayRef;
    fn CGWindowListCopyWindowInfo(option: u32, relativeToWindow: u32) -> CFArrayRef;
    fn CGWindowListCreateDescriptionFromArray(windowArray: CFArrayRef) -> CFArrayRef;
}

/// Parse the list `raw`, a +1 reference.
fn parse_list(raw: CFArrayRef) -> Option<Vec<WindowDescription>> {
    if raw.is_null() {
        return None;
    }
    let raw: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw as _) };
    Some(raw.iter().filter_map(|item| parse(*item)).collect())
}

/// Every window but the desktop's own, front to back; `None` when WindowServer
/// does not answer. The list of all windows does not follow a raise (#3471);
/// the one of on-screen windows does.
fn read_list_raw(on_screen_only: bool) -> Option<Vec<WindowDescription>> {
    #[cfg(test)]
    {
        cache::note_full_window_list_call();
        if on_screen_only {
            THREAD_ON_SCREEN_LIST_CALLS.with(|c| c.set(c.get() + 1));
        }
    }
    let on_screen = if on_screen_only {
        kCGWindowListOptionOnScreenOnly
    } else {
        0
    };
    let options = kCGWindowListExcludeDesktopElements | on_screen;
    parse_list(unsafe { CGWindowListCopyWindowInfo(options, kCGNullWindowID) })
}

/// IDs of every on-screen non-desktop window, ordered front to back, without
/// materializing window description dictionaries.
pub(crate) fn on_screen_window_ids() -> Option<Vec<u32>> {
    let options = kCGWindowListOptionOnScreenOnly | kCGWindowListExcludeDesktopElements;
    let raw = unsafe { CGWindowListCreate(options, kCGNullWindowID) };
    if raw.is_null() {
        return None;
    }
    let array: CFArray<*const c_void> = unsafe { CFArray::wrap_under_create_rule(raw as _) };
    Some(
        array
            .iter()
            .filter_map(|ptr| u32::try_from(*ptr as usize).ok())
            .filter(|&id| id != kCGNullWindowID)
            .collect(),
    )
}

/// On-screen non-desktop windows at or above `window_id`, ordered front to back.
/// Returns `None` for `kCGNullWindowID` or when WindowServer does not answer.
pub(crate) fn on_screen_above_including(window_id: u32) -> Option<Vec<WindowDescription>> {
    if window_id == kCGNullWindowID {
        return None;
    }
    let options = kCGWindowListOptionOnScreenAboveWindow
        | kCGWindowListOptionIncludingWindow
        | kCGWindowListExcludeDesktopElements;
    parse_list(unsafe { CGWindowListCopyWindowInfo(options, window_id) })
}

/// A fresh, complete WindowServer snapshot. Filtered pixels must never use
/// the best-effort list (which skips malformed rows) or a cached snapshot.
pub(crate) fn visible_surfaces(include_desktop: bool) -> Option<Vec<WindowDescription>> {
    let mut options = kCGWindowListOptionOnScreenOnly;
    if !include_desktop {
        options |= kCGWindowListExcludeDesktopElements;
    }
    // SAFETY: a successful Copy returns an owned array of window dictionaries.
    let raw = unsafe { CGWindowListCopyWindowInfo(options, kCGNullWindowID) };
    if raw.is_null() {
        return None;
    }
    let rows: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(raw as _) };
    rows.iter()
        .map(|item| {
            let window = parse(*item)?;
            let row = dictionary(*item)?;
            (has_finite_bounds(&row) && window.pid > 0 && window.window_id != 0).then_some(window)
        })
        .collect()
}

fn read_all_list() -> Option<Vec<WindowDescription>> {
    let _ = cache::ensure_window_description_observers();
    let cache_fence = cache::window_description_cache_fence();
    let list = read_list_raw(false)?;
    let full_snapshot_ids: HashSet<u32> = list
        .iter()
        .filter(|window| cache::is_cacheable_description(window))
        .map(|window| window.window_id)
        .collect();
    cache::record_window_descriptions(list.clone(), cache_fence, Some(&full_snapshot_ids));
    Some(list)
}

/// The windows `ids`, read in one lookup however many are asked about. It
/// answers for every live window: off screen, minimized, on another Space or
/// covered alike.
fn read_ids(ids: impl IntoIterator<Item = u32>) -> Option<Vec<WindowDescription>> {
    // A CGWindowID array holds the ids themselves, not CFNumbers.
    let mut ids: Vec<*const c_void> = ids
        .into_iter()
        .map(|id| id as usize as *const c_void)
        .collect();
    let count = CFIndex::try_from(ids.len()).ok()?;
    let request = unsafe {
        CFArrayCreate(
            kCFAllocatorDefault,
            ids.as_mut_ptr(),
            count,
            std::ptr::null(),
        )
    };
    if request.is_null() {
        return None;
    }
    let request: CFArray<*const c_void> = unsafe { CFArray::wrap_under_create_rule(request) };
    parse_list(unsafe { CGWindowListCreateDescriptionFromArray(request.as_concrete_TypeRef()) })
}

/// The dictionary keys a window is parsed with, kept because creating a
/// CFString costs more than the lookup it is for, and each window needs twelve.
struct WindowKeys {
    number: CFString,
    owner_pid: CFString,
    owner_name: CFString,
    name: CFString,
    bounds: CFString,
    layer: CFString,
    is_on_screen: CFString,
    alpha: CFString,
    /// X, Y, width and height within `bounds`.
    edges: [CFString; 4],
}

thread_local! {
    static WINDOW_KEYS: WindowKeys = {
        use core_graphics::window as cg;
        // SAFETY: the constants are CFStrings that live as long as the process.
        // The get rule takes a reference of our own on each.
        unsafe {
            WindowKeys {
                number: CFString::wrap_under_get_rule(cg::kCGWindowNumber),
                owner_pid: CFString::wrap_under_get_rule(cg::kCGWindowOwnerPID),
                owner_name: CFString::wrap_under_get_rule(cg::kCGWindowOwnerName),
                name: CFString::wrap_under_get_rule(cg::kCGWindowName),
                bounds: CFString::wrap_under_get_rule(cg::kCGWindowBounds),
                layer: CFString::wrap_under_get_rule(cg::kCGWindowLayer),
                is_on_screen: CFString::wrap_under_get_rule(cg::kCGWindowIsOnscreen),
                alpha: CFString::wrap_under_get_rule(cg::kCGWindowAlpha),
                edges: ["X", "Y", "Width", "Height"].map(CFString::from_static_string),
            }
        }
    };
}

/// Parse one window's dictionary. An absent or mistyped value reads as zero,
/// false or empty.
fn parse(item: CFTypeRef) -> Option<WindowDescription> {
    let row = dictionary(item)?;
    WINDOW_KEYS.with(|keys| {
        let bounds = value(&row, &keys.bounds).and_then(dictionary);
        let [x, y, width, height] = keys
            .edges
            .each_ref()
            .map(|key| bounds.as_ref().map_or(0.0, |bounds| real(bounds, key)));
        Some(WindowDescription {
            window_id: integer(&row, &keys.number) as u32,
            pid: integer(&row, &keys.owner_pid) as i32,
            app_name: text(&row, &keys.owner_name),
            title: text(&row, &keys.name),
            bounds: WindowBounds {
                x,
                y,
                width,
                height,
            },
            layer: integer(&row, &keys.layer) as i32,
            is_on_screen: cast::<CFBoolean>(&row, &keys.is_on_screen).is_some_and(bool::from),
            alpha: real(&row, &keys.alpha),
        })
    })
}

/// Whether every edge of the window's bounds is there as a finite number,
/// where [`parse`] would read a bad one as zero.
fn has_finite_bounds(row: &Row) -> bool {
    WINDOW_KEYS.with(|keys| {
        value(row, &keys.bounds)
            .and_then(dictionary)
            .is_some_and(|bounds| {
                keys.edges.iter().all(|key| {
                    cast::<CFNumber>(&bounds, key)
                        .and_then(|number| number.to_f64())
                        .is_some_and(f64::is_finite)
                })
            })
    })
}

type Row = CFDictionary<*const c_void, *const c_void>;

fn dictionary(item: CFTypeRef) -> Option<Row> {
    (!item.is_null() && unsafe { CFGetTypeID(item) } == Row::type_id())
        .then(|| unsafe { Row::wrap_under_get_rule(item as _) })
}

fn value(row: &Row, key: &CFString) -> Option<CFTypeRef> {
    row.find(key.as_concrete_TypeRef() as *const c_void)
        .map(|value| *value)
        .filter(|value| !value.is_null())
}

fn cast<T: core_foundation::ConcreteCFType>(row: &Row, key: &CFString) -> Option<T> {
    unsafe { core_foundation::base::CFType::wrap_under_get_rule(value(row, key)?) }
        .downcast_into::<T>()
}

fn integer(row: &Row, key: &CFString) -> i64 {
    cast::<CFNumber>(row, key)
        .and_then(|number| number.to_i64())
        .unwrap_or(0)
}

fn real(row: &Row, key: &CFString) -> f64 {
    cast::<CFNumber>(row, key)
        .and_then(|number| number.to_f64())
        .filter(|number| number.is_finite())
        .unwrap_or(0.0)
}

fn text(row: &Row, key: &CFString) -> String {
    cast::<CFString>(row, key)
        .map(|text| crate::ax::bindings::lossy_string(&text))
        .unwrap_or_default()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct OnScreenFence {
    pub(super) all_generation: u64,
    pub(super) window_event_seq: u64,
    pub(super) windows_epoch: u64,
    pub(super) epoch: u64,
    pub(super) frontmost_gen: u64,
    pub(super) display_gen: u64,
    pub(super) space_gen: u64,
    pub(super) ax_callback_epoch: u64,
}

#[derive(Clone)]
struct CachedOnScreen {
    descriptions: Arc<[WindowDescription]>,
    fence: Arc<OnScreenFence>,
    started_at: Instant,
}

struct OnScreenCache {
    clear_seq: u64,
    entry: Option<CachedOnScreen>,
}

impl OnScreenCache {
    const fn new() -> Self {
        Self {
            clear_seq: 0,
            entry: None,
        }
    }

    fn clear(&mut self) {
        self.clear_seq = self.clear_seq.wrapping_add(1);
        self.entry = None;
    }

    fn store_if_unchanged(
        &mut self,
        expected_clear_seq: u64,
        descriptions: Arc<[WindowDescription]>,
        fence: OnScreenFence,
        started_at: Instant,
    ) {
        if self.clear_seq != expected_clear_seq {
            return;
        }
        if self
            .entry
            .as_ref()
            .is_some_and(|existing| existing.started_at > started_at)
        {
            return;
        }
        self.entry = Some(CachedOnScreen {
            descriptions,
            fence: Arc::new(fence),
            started_at,
        });
    }
}

static ON_SCREEN_CACHE: Mutex<OnScreenCache> = Mutex::new(OnScreenCache::new());

fn lock_on_screen_cache() -> MutexGuard<'static, OnScreenCache> {
    ON_SCREEN_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

fn clear_on_screen_cache_slot(cache: &Mutex<OnScreenCache>) {
    cache
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clear();
}

/// Immediately discard any retained observer-fenced on-screen snapshot and
/// advance its clear sequence so an in-flight scan cannot write back a stale
/// snapshot.
pub(crate) fn clear_on_screen_cache() {
    clear_on_screen_cache_slot(&ON_SCREEN_CACHE);
    services::invalidate_panel_service_windows_cache();
}

fn current_on_screen_fence_with_generations(
    snap: cua_driver_core::desktop_state::DesktopSnapshot,
    (all_generation, window_event_seq): (u64, u64),
) -> OnScreenFence {
    OnScreenFence {
        all_generation,
        window_event_seq,
        windows_epoch: snap.windows_epoch,
        epoch: snap.epoch,
        frontmost_gen: crate::apps::frontmost_pid_cache_generation(),
        display_gen: crate::os::screen::display_changes(),
        space_gen: crate::input::skylight::space_cache_generation(),
        ax_callback_epoch: crate::events::ax_callback_epoch(),
    }
}

pub(super) fn current_on_screen_fence_for_snapshot(
    snap: cua_driver_core::desktop_state::DesktopSnapshot,
) -> OnScreenFence {
    current_on_screen_fence_with_generations(snap, cache::window_cache_generations())
}

fn current_on_screen_fence() -> OnScreenFence {
    current_on_screen_fence_for_snapshot(desktop().snapshot())
}

#[allow(clippy::too_many_arguments)]
fn record_on_screen_snapshot_with(
    cache: &Mutex<OnScreenCache>,
    observers_ok: bool,
    clear_seq: u64,
    fence_before: OnScreenFence,
    fence_after: impl FnOnce() -> OnScreenFence,
    descriptions: Arc<[WindowDescription]>,
    started_at: Instant,
) {
    if observers_ok && fence_after() == fence_before {
        cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .store_if_unchanged(clear_seq, descriptions, fence_before, started_at);
    }
}

#[derive(Clone)]
struct OnScreenSnapshot {
    descriptions: Arc<[WindowDescription]>,
    snap: cua_driver_core::desktop_state::DesktopSnapshot,
    is_null: bool,
    /// When the scan behind this snapshot started.
    started_at: Instant,
}

impl OnScreenSnapshot {
    fn into_descriptions(self) -> Option<Arc<[WindowDescription]>> {
        (!self.is_null).then_some(self.descriptions)
    }
}

#[allow(clippy::too_many_arguments)]
fn finish_on_screen_scan_with(
    cache: &Mutex<OnScreenCache>,
    observers_ok: bool,
    clear_seq: u64,
    fence_before: OnScreenFence,
    fence_after: impl FnOnce() -> OnScreenFence,
    snap: cua_driver_core::desktop_state::DesktopSnapshot,
    started_at: Instant,
    raw: Option<Vec<WindowDescription>>,
) -> OnScreenSnapshot {
    match raw {
        Some(parsed) => {
            let descriptions: Arc<[WindowDescription]> = Arc::from(parsed.into_boxed_slice());
            record_on_screen_snapshot_with(
                cache,
                observers_ok,
                clear_seq,
                fence_before,
                fence_after,
                Arc::clone(&descriptions),
                started_at,
            );
            OnScreenSnapshot {
                descriptions,
                snap,
                is_null: false,
                started_at,
            }
        }
        None => {
            clear_on_screen_cache_slot(cache);
            OnScreenSnapshot {
                descriptions: Arc::from([]),
                snap,
                is_null: true,
                started_at,
            }
        }
    }
}

type OnScreenFlightSlot<K, T> = Mutex<Option<Arc<OnScreenFlight<K, T>>>>;

struct OnScreenFlight<K, T> {
    fence_key: K,
    /// `None` while running, `Some(Some(val))` on success, `Some(None)` if the
    /// leader panicked so waiters retry and elect a new leader.
    result: Mutex<Option<Option<T>>>,
    done: Condvar,
}

#[cfg(test)]
fn run_on_screen_single_flight<K, T>(
    slot: &OnScreenFlightSlot<K, T>,
    current_fence: impl FnMut() -> K,
    fetch: impl FnMut() -> T,
) -> T
where
    K: Copy + Eq,
    T: Clone,
{
    match run_on_screen_single_flight_within(slot, None, current_fence, fetch) {
        crate::event_cache::Bounded::Ready(value) => value,
        crate::event_cache::Bounded::TimedOut => {
            unreachable!("unbounded on-screen single-flight cannot time out")
        }
    }
}

fn run_on_screen_single_flight_within<K, T>(
    slot: &OnScreenFlightSlot<K, T>,
    deadline: Option<Instant>,
    mut current_fence: impl FnMut() -> K,
    mut fetch: impl FnMut() -> T,
) -> crate::event_cache::Bounded<T>
where
    K: Copy + Eq,
    T: Clone,
{
    struct PanicCleanup<'a, K, T> {
        slot: &'a OnScreenFlightSlot<K, T>,
        flight: Arc<OnScreenFlight<K, T>>,
        completed: bool,
    }
    impl<K, T> Drop for PanicCleanup<'_, K, T> {
        fn drop(&mut self) {
            if self.completed {
                return;
            }
            {
                let mut guard = self.slot.lock().unwrap_or_else(|e| e.into_inner());
                if guard
                    .as_ref()
                    .is_some_and(|cur| Arc::ptr_eq(cur, &self.flight))
                {
                    *guard = None;
                }
            }
            let mut res = self.flight.result.lock().unwrap_or_else(|e| e.into_inner());
            if res.is_none() {
                *res = Some(None);
            }
            self.flight.done.notify_all();
        }
    }

    loop {
        if deadline.is_some_and(|d| Instant::now() >= d) {
            return crate::event_cache::Bounded::TimedOut;
        }
        let fence_key = current_fence();
        let (flight, is_leader) = {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.as_ref().filter(|f| f.fence_key == fence_key) {
                (Arc::clone(existing), false)
            } else {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return crate::event_cache::Bounded::TimedOut;
                }
                let created = Arc::new(OnScreenFlight {
                    fence_key,
                    result: Mutex::new(None),
                    done: Condvar::new(),
                });
                *guard = Some(Arc::clone(&created));
                (created, true)
            }
        };
        if is_leader {
            let mut cleanup = PanicCleanup {
                slot,
                flight: Arc::clone(&flight),
                completed: false,
            };
            let value = fetch();
            {
                let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
                if guard.as_ref().is_some_and(|cur| Arc::ptr_eq(cur, &flight)) {
                    *guard = None;
                }
            }
            {
                let mut res = flight.result.lock().unwrap_or_else(|e| e.into_inner());
                *res = Some(Some(value.clone()));
            }
            cleanup.completed = true;
            flight.done.notify_all();
            return crate::event_cache::Bounded::Ready(value);
        }
        let mut res = flight.result.lock().unwrap_or_else(|e| e.into_inner());
        while res.is_none() {
            match deadline {
                Some(d) => {
                    let Some(remaining) = d.checked_duration_since(Instant::now()) else {
                        return crate::event_cache::Bounded::TimedOut;
                    };
                    if remaining.is_zero() {
                        return crate::event_cache::Bounded::TimedOut;
                    }
                    let (next, timeout) = flight
                        .done
                        .wait_timeout(res, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    res = next;
                    if res.is_none() && timeout.timed_out() {
                        return crate::event_cache::Bounded::TimedOut;
                    }
                }
                None => {
                    res = flight.done.wait(res).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        if let Some(Some(value)) = res.as_ref() {
            return crate::event_cache::Bounded::Ready(value.clone());
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct OnScreenFlightKey {
    fence: OnScreenFence,
    clear_seq: u64,
    connected: bool,
}

static ON_SCREEN_FLIGHT: OnScreenFlightSlot<OnScreenFlightKey, OnScreenSnapshot> = Mutex::new(None);

fn on_screen_fence_key() -> OnScreenFlightKey {
    let clear_seq = lock_on_screen_cache().clear_seq;
    let snap = desktop().snapshot();
    OnScreenFlightKey {
        fence: current_on_screen_fence_for_snapshot(snap),
        clear_seq,
        connected: snap.connected,
    }
}

#[allow(clippy::too_many_arguments)]
fn cached_on_screen_with(
    pid: u32,
    cache: &Mutex<OnScreenCache>,
    ttl: Duration,
    observers_installed: impl FnOnce() -> bool,
    desktop_snapshot: impl FnOnce() -> cua_driver_core::desktop_state::DesktopSnapshot,
    primed_observer_gen: impl FnOnce(u32) -> Option<u64>,
    geometry_observer_gen: impl FnOnce(u32) -> Option<u64>,
    fence_for_snapshot: impl FnOnce(cua_driver_core::desktop_state::DesktopSnapshot) -> OnScreenFence,
    now: impl FnOnce() -> Instant,
) -> Option<OnScreenWindows> {
    if pid == 0 {
        return None;
    }
    let entry = {
        let guard = cache
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.entry.clone()?
    };
    if !observers_installed() {
        return None;
    }
    let snap = desktop_snapshot();
    if !snap.connected {
        return None;
    }
    let primed_gen = primed_observer_gen(pid)?;
    let geometry_gen = geometry_observer_gen(pid)?;
    if primed_gen != geometry_gen {
        return None;
    }
    let age = now().checked_duration_since(entry.started_at)?;
    if age >= ttl {
        return None;
    }
    if fence_for_snapshot(snap) != *entry.fence {
        return None;
    }
    Some(OnScreenWindows::from_shared_fenced(
        entry.descriptions,
        entry.fence,
    ))
}

/// Return the latest retained `OnScreenWindows` snapshot when all lifecycle
/// observers are installed, `DesktopState` is connected, `pid` has an active
/// primed and geometry-registered (`AXMoved` and `AXResized`) `AXObserver` of
/// the same generation, the snapshot's pre-scan age is strictly less than
/// [`ON_SCREEN_CACHE_TTL`], and every field of [`OnScreenFence`] is unchanged
/// since before the scan.
pub(crate) fn cached_on_screen_for_observed_pid(pid: u32) -> Option<OnScreenWindows> {
    cached_on_screen_with(
        pid,
        &ON_SCREEN_CACHE,
        ON_SCREEN_CACHE_TTL,
        cache::ensure_window_description_observers,
        || desktop().snapshot(),
        crate::events::active_primed_observer_generation,
        crate::events::active_geometry_observer_generation,
        current_on_screen_fence_for_snapshot,
        Instant::now,
    )
}

fn on_screen_descriptions_shared_inner() -> OnScreenSnapshot {
    match on_screen_descriptions_shared_inner_within(None) {
        crate::event_cache::Bounded::Ready(snapshot) => snapshot,
        crate::event_cache::Bounded::TimedOut => {
            unreachable!("unbounded on-screen scan cannot time out")
        }
    }
}

fn on_screen_descriptions_shared_inner_within(
    deadline: Option<Instant>,
) -> crate::event_cache::Bounded<OnScreenSnapshot> {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return crate::event_cache::Bounded::TimedOut;
    }
    let _ = cache::ensure_window_description_observers();
    run_on_screen_single_flight_within(&ON_SCREEN_FLIGHT, deadline, on_screen_fence_key, || {
        let observers_ok = cache::ensure_window_description_observers();
        let clear_seq = lock_on_screen_cache().clear_seq;
        let snap = desktop().snapshot();
        let cache_fence = cache::window_description_cache_fence();
        let fence_before =
            current_on_screen_fence_with_generations(snap, cache_fence.generations());
        let started_at = Instant::now();
        let (raw, effective_fence) = match read_list_raw(true) {
            Some(parsed) => {
                let updated_seq = cache::record_window_descriptions_and_track_seq(
                    parsed.clone(),
                    cache_fence,
                    cache_fence.generations(),
                );
                let effective = updated_seq.map(|window_event_seq| OnScreenFence {
                    window_event_seq,
                    ..fence_before
                });
                (Some(parsed), effective)
            }
            None => (None, None),
        };
        finish_on_screen_scan_with(
            &ON_SCREEN_CACHE,
            observers_ok && effective_fence.is_some(),
            clear_seq,
            effective_fence.unwrap_or(fence_before),
            current_on_screen_fence,
            snap,
            started_at,
            raw,
        )
    })
}

/// Every on-screen window, front to back, coalescing strictly concurrent
/// callers that share the same `(OnScreenFence, clear_seq, connected)` key
/// (0-TTL: a fresh live scan always starts when no matching flight is active,
/// and any invalidation starts a new flight). Also updates `ON_SCREEN_CACHE`
/// consumed only by [`cached_on_screen_for_observed_pid`] if the fence still
/// matches on completion.
pub(crate) fn on_screen_descriptions_shared() -> Arc<[WindowDescription]> {
    on_screen_descriptions_shared_inner().descriptions
}

/// Like [`on_screen_descriptions_shared`], returning [`Bounded::TimedOut`] when
/// `deadline` is reached before starting a scan or while waiting on an in-flight
/// leader.
pub(crate) fn on_screen_descriptions_shared_within(
    deadline: Option<Instant>,
) -> crate::event_cache::Bounded<Arc<[WindowDescription]>> {
    match on_screen_descriptions_shared_inner_within(deadline) {
        crate::event_cache::Bounded::Ready(snapshot) => {
            crate::event_cache::Bounded::Ready(snapshot.descriptions)
        }
        crate::event_cache::Bounded::TimedOut => crate::event_cache::Bounded::TimedOut,
    }
}

/// Describe only the requested `ids` via `CGWindowListCreateDescriptionFromArray`,
/// preserving their order (omitting windows WindowServer no longer lists).
pub(crate) fn describe_window_ids(ids: &[u32]) -> Option<Vec<WindowDescription>> {
    if ids.is_empty() {
        return Some(Vec::new());
    }
    read_ids(ids.iter().copied())
}

/// Like [`on_screen_descriptions_shared`], but distinguish a failed read
/// from a successful scan with no windows.
pub(crate) fn try_on_screen_descriptions_shared() -> Option<Arc<[WindowDescription]>> {
    on_screen_descriptions_shared_inner().into_descriptions()
}

/// Like [`on_screen_descriptions_shared`], from a scan that started at or
/// after `not_before`, returning [`Bounded::TimedOut`] when `deadline` is
/// reached before starting a scan or while waiting on an in-flight leader.
///
/// A caller that needs the window list as it is after some step (for example
/// after cropping a staged display frame) must not be answered by an in-flight
/// scan that started earlier. Such a scan is waited out and a new one is
/// joined or started; that one always starts after the earlier scan ended,
/// so at most one extra scan is needed.
pub(crate) fn on_screen_descriptions_since_within(
    not_before: Instant,
    deadline: Option<Instant>,
) -> crate::event_cache::Bounded<Arc<[WindowDescription]>> {
    first_scan_since(
        not_before,
        || match on_screen_descriptions_shared_inner_within(deadline) {
            crate::event_cache::Bounded::Ready(snapshot) => {
                crate::event_cache::Bounded::Ready((snapshot.started_at, snapshot.descriptions))
            }
            crate::event_cache::Bounded::TimedOut => crate::event_cache::Bounded::TimedOut,
        },
    )
}

/// The first `scan` result whose scan started at or after `not_before`.
/// `scan` is responsible for honoring its deadline.
fn first_scan_since<T>(
    not_before: Instant,
    mut scan: impl FnMut() -> crate::event_cache::Bounded<(Instant, T)>,
) -> crate::event_cache::Bounded<T> {
    loop {
        match scan() {
            crate::event_cache::Bounded::Ready((started_at, value)) if started_at >= not_before => {
                return crate::event_cache::Bounded::Ready(value);
            }
            crate::event_cache::Bounded::Ready(_) => continue,
            crate::event_cache::Bounded::TimedOut => return crate::event_cache::Bounded::TimedOut,
        }
    }
}

/// Every on-screen window, front to back.
pub(crate) fn on_screen_descriptions() -> Vec<WindowDescription> {
    on_screen_descriptions_shared().to_vec()
}

/// Every window, off screen and on other Spaces too.
pub(crate) fn all_descriptions() -> Vec<WindowDescription> {
    read_all_list().unwrap_or_default()
}

/// Which of `ids` WindowServer still has; only a destroyed window is missing.
/// `None` when the lookup itself fails.
pub(crate) fn windows_present_in_window_server(ids: &[u32]) -> Option<HashSet<u32>> {
    let asked: HashSet<u32> = ids
        .iter()
        .copied()
        .filter(|&id| id != kCGNullWindowID)
        .collect();
    if asked.is_empty() {
        return Some(asked);
    }
    #[cfg(test)]
    cache::note_presence_lookup();
    let found = read_ids(asked.iter().copied())?;
    let ids = found.iter().map(|window| window.window_id);
    Some(ids.filter(|id| asked.contains(id)).collect())
}

/// The refusal for a window WindowServer no longer lists.
pub(crate) fn gone(window_id: u32) -> Refusal {
    Refusal::new(
        RefusalCode::WindowNotFound,
        format!("window {window_id} is closed, stale or unknown"),
    )
    .target(None, u64::from(window_id))
}

/// `window_id` as a list would describe it, read without describing every
/// window in the session, which takes milliseconds on a busy desktop.
///
/// Desktop elements (wallpaper, desktop icons and the layers around them) all
/// sit far below the normal window level, so a window below it is checked
/// against the list to apply exactly the same exclusion.
pub(crate) fn describe_window(window_id: u32) -> Option<WindowDescription> {
    if window_id == kCGNullWindowID {
        return None;
    }
    cache::ensure_window_description_observers();
    let cache_fence = cache::window_description_cache_fence();
    #[cfg(test)]
    cache::note_describe_window_call();
    let is_it = |window: &WindowDescription| window.window_id == window_id;
    let Some(window) = read_ids([window_id]).and_then(|rows| rows.into_iter().find(is_it)) else {
        invalidate_window_description(window_id);
        return None;
    };
    if window.layer >= 0 {
        if cache::has_valid_bounds(&window) {
            cache::record_window_description(&window, cache_fence);
        } else {
            invalidate_window_description(window_id);
        }
        return Some(window);
    }
    invalidate_window_description(window_id);
    all_descriptions().iter().any(is_it).then_some(window)
}

/// `kCGModalPanelWindowLevel`: the layer of an app's alerts, open and save
/// panels and other app-modal dialogs.
const MODAL_PANEL_LAYER: i32 = 8;

/// Smallest edge, in points, of a layer-8 window that counts as a modal panel.
/// The system keeps invisible helpers on that layer too (UserNotificationCenter
/// holds an untitled 4×4 pt window at alpha 0 that WindowServer reports on
/// screen and frontmost); a real alert or open/save panel is far larger.
const MIN_MODAL_PANEL_EDGE_PT: f64 = 40.0;

/// Which CGWindow layers an enumeration admits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LayerFilter {
    /// Normal application windows only.
    ZeroOnly,
    /// Normal windows and modal panels — what `list_windows` reports without
    /// a pid. A modal panel holds its app's key focus, so a caller that
    /// cannot see it cannot answer it. A layer-8 window counts only when it
    /// is visible (alpha above 0) and panel-sized; titles are not required,
    /// since alerts are often untitled.
    ZeroAndModalPanels,
    /// Every layer, accessory windows included.
    AnyLayer,
}

impl LayerFilter {
    fn admits(self, window: &WindowDescription) -> bool {
        match self {
            LayerFilter::ZeroOnly => window.layer == 0,
            LayerFilter::ZeroAndModalPanels => {
                window.layer == 0
                    || (window.layer == MODAL_PANEL_LAYER
                        && window.alpha > 0.0
                        && window.bounds.width >= MIN_MODAL_PANEL_EDGE_PT
                        && window.bounds.height >= MIN_MODAL_PANEL_EDGE_PT)
            }
            LayerFilter::AnyLayer => true,
        }
    }
}

impl From<&WindowDescription> for WindowInfo {
    fn from(window: &WindowDescription) -> Self {
        Self {
            window_id: window.window_id,
            pid: window.pid,
            app_name: window.app_name.clone(),
            title: window.title.clone(),
            bounds: window.bounds.clone(),
            layer: window.layer,
            z_index: None,
            is_on_screen: window.is_on_screen,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
            kind: WindowKind::Normal,
        }
    }
}

fn admitted(
    windows: &[WindowDescription],
    layers: LayerFilter,
    pid: Option<i32>,
) -> Vec<WindowInfo> {
    let wanted = |window: &&WindowDescription| {
        layers.admits(window) && pid.is_none_or(|pid| window.pid == pid)
    };
    windows.iter().filter(wanted).map(Into::into).collect()
}

/// The windows `list_windows` reports: every layer of one app, or the normal
/// windows and modal panels of all apps.
pub(crate) fn listed_windows(pid: Option<i32>, on_screen_only: bool) -> WindowEnumeration {
    let layers = match pid {
        Some(_) => LayerFilter::AnyLayer,
        None => LayerFilter::ZeroAndModalPanels,
    };
    let mut found = with_spaces(pid, layers, on_screen_only);
    let shown = found.windows.iter().filter(|window| window.is_on_screen);
    if on_screen_only || shown.count() < 2 {
        rank(&mut found.windows, &found.described);
    } else {
        rank(&mut found.windows, &on_screen_descriptions());
    }
    found
}

/// The normal windows of `pid`, unranked.
pub(crate) fn pid_layer0_windows(pid: i32) -> WindowEnumeration {
    with_spaces(Some(pid), LayerFilter::ZeroOnly, false)
}

fn with_spaces(pid: Option<i32>, layers: LayerFilter, on_screen_only: bool) -> WindowEnumeration {
    let spaces = SpaceQuery::new();
    let (seen, described) = if on_screen_only {
        let shared = on_screen_descriptions_shared_inner();
        (
            shared.snap,
            shared.into_descriptions().map(|rows| rows.to_vec()),
        )
    } else {
        (desktop().snapshot(), read_all_list())
    };
    if let Some(described) = described.as_ref().filter(|_| seen.connected) {
        let normal = described.iter().filter(|window| {
            window.layer == 0
                && window.is_on_screen
                && !crate::cursor::overlay::is_overlay_window(window.window_id)
        });
        desktop().list(
            seen.windows_epoch,
            normal.map(|window| window.window_id.into()),
        );
    }
    let described = described.unwrap_or_default();
    let mut windows = admitted(&described, layers, pid);
    if let Some(spaces) = &spaces {
        for window in &mut windows {
            place(window, spaces);
        }
    }
    WindowEnumeration {
        windows,
        current_space_id: spaces.and_then(|spaces| spaces.current_space_id()),
        described,
    }
}

/// The normal windows of every app, off-screen ones included, unranked and
/// without their Spaces. `cua-spacesd-desktop` lists what it can stream.
pub fn all_windows() -> Vec<WindowInfo> {
    let described = read_all_list().unwrap_or_default();
    admitted(&described, LayerFilter::ZeroOnly, None)
}

/// The on-screen normal windows, ranked.
pub fn visible_windows() -> Vec<WindowInfo> {
    on_screen(LayerFilter::ZeroOnly, None)
}

/// On-screen windows of `pid` on every layer. Cheap enough to poll during a
/// gesture (the drag tool watches for a drag-image window at the dragging
/// level).
pub(crate) fn pid_on_screen_windows_any_layer(pid: i32) -> Vec<WindowInfo> {
    on_screen(LayerFilter::AnyLayer, Some(pid))
}

fn on_screen(layers: LayerFilter, pid: Option<i32>) -> Vec<WindowInfo> {
    let described = on_screen_descriptions();
    let mut windows = admitted(&described, layers, pid);
    rank(&mut windows, &described);
    windows
}

/// Whether `pid` currently owns at least one on-screen normal window or modal
/// panel larger than 1×1 pt.
pub(crate) fn pid_has_on_screen_window(pid: i32) -> bool {
    has_listed_on_screen_window(&on_screen_descriptions(), pid)
}

pub(crate) fn has_listed_on_screen_window(windows: &[WindowDescription], pid: i32) -> bool {
    windows.iter().any(|window| {
        window.pid == pid
            && window.is_on_screen
            && LayerFilter::ZeroAndModalPanels.admits(window)
            && window.bounds.width > 1.0
            && window.bounds.height > 1.0
    })
}

/// Frontmost on-screen layer-0 window id of `pid` from a front-to-back
/// on-screen description list.
pub(crate) fn frontmost_visible_layer0_window_id(
    windows: &[WindowDescription],
    pid: i32,
) -> Option<u32> {
    windows
        .iter()
        .find(|w| w.pid == pid && w.layer == 0 && w.is_on_screen)
        .map(|w| w.window_id)
}

pub(crate) fn prefer_layer0(windows: &mut Vec<WindowInfo>) {
    if windows.iter().any(|w| w.layer == 0) {
        windows.retain(|w| w.layer == 0);
    }
}

/// Rank windows by their place among the on-screen ones, front to back. A
/// window missing there is off screen, so its stacking is unknown and
/// `z_index` is null.
fn rank(windows: &mut [WindowInfo], front_to_back: &[WindowDescription]) {
    let shown = front_to_back.iter().filter(|window| window.is_on_screen);
    let total = front_to_back.len();
    let places: HashMap<u32, usize> = shown
        .enumerate()
        .map(|(place, window)| (window.window_id, z_index_from_front_to_back(total, place)))
        .collect();
    for window in windows.iter_mut() {
        window.z_index = places.get(&window.window_id).copied();
    }
    normalize_z_indices(windows);
}

/// Whether `target` is the top window of the frontmost app `front`, with no window of another app
/// over it. `front_to_back` lists the normal windows on screen as id, app and frame.
pub(crate) fn is_front_window<'a>(
    front_to_back: impl Iterator<Item = (u32, i32, &'a WindowBounds)>,
    target: u32,
    front: i32,
) -> bool {
    let real = |bounds: &WindowBounds| bounds.width > 1.0 && bounds.height > 1.0;
    let mut above = Vec::new();
    for (id, pid, bounds) in front_to_back {
        if id == target {
            let covers = |over: &&WindowBounds| overlap_area(over, bounds) > 0.0;
            return pid == front && real(bounds) && !above.iter().any(covers);
        }
        if pid != front {
            above.push(bounds);
        } else if real(bounds) {
            return false;
        }
    }
    false
}

/// Renumber the windows with a known `z_index` to the shared contract:
/// zero-based and contiguous, highest in front, relative order kept. Null
/// stays null. Run it after every filter so the returned values stay
/// contiguous.
pub(crate) fn normalize_z_indices(windows: &mut [WindowInfo]) {
    let mut ranked: Vec<(usize, usize)> = windows
        .iter()
        .enumerate()
        .filter_map(|(slot, window)| Some((window.z_index?, slot)))
        .collect();
    // Highest first; equal values keep array order, which is front to back.
    ranked.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let total = ranked.len();
    for (position, (_, slot)) in ranked.into_iter().enumerate() {
        windows[slot].z_index = Some(z_index_from_front_to_back(total, position));
    }
}

/// The Space `window` is on, and whether that is its display's current one.
fn place(window: &mut WindowInfo, spaces: &SpaceQuery) {
    let (ids, current) = match spaces.sole_space_id() {
        Some(space) if window.is_on_screen => (Some(vec![space]), Some(space)),
        _ => spaces_of(window.window_id, spaces),
    };
    window.on_current_space = is_current(ids.as_deref(), current);
    window.current_space_id = current;
    window.space_ids = ids;
}

/// The Spaces a window is on, and the current one of its display.
fn spaces_of(window_id: u32, spaces: &SpaceQuery) -> (Option<Vec<u64>>, Option<u64>) {
    let ids = spaces.window_space_ids(window_id);
    let current = ids
        .as_deref()
        .and_then(|ids| spaces.current_space_for_window(window_id, ids));
    (ids, current)
}

fn is_current(ids: Option<&[u64]>, current: Option<u64>) -> Option<bool> {
    Some(ids?.contains(&current?))
}

/// Whether `window_id` is on the current Space of its display. `None` when
/// WindowServer does not know the window or Space membership is unreadable.
pub fn window_on_current_space_by_id(window_id: u32) -> Option<bool> {
    window_space_view_by_id(window_id)?.on_current_space
}

/// WindowServer's Space and on-screen view of one layer-0 window.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WindowSpaceView {
    /// See [`WindowInfo::on_current_space`].
    pub(crate) on_current_space: Option<bool>,
    /// `kCGWindowIsOnscreen`.
    pub(crate) is_on_screen: bool,
}

/// Whether a `WindowDescription` sits on the active Space of its display.
/// Returns `None` for non-layer-0 windows or when Space membership is unreadable.
pub(crate) fn on_current_space_for_description(window: &WindowDescription) -> Option<bool> {
    if window.layer != 0 {
        return None;
    }
    let spaces = SpaceQuery::new()?;
    if window.is_on_screen && spaces.all_displays_single_space() {
        return Some(true);
    }
    let (ids, current) = spaces_of(window.window_id, &spaces);
    is_current(ids.as_deref(), current)
}

/// [`WindowSpaceView`] of `window_id`, or `None` when WindowServer does not
/// list it as a layer-0 window.
pub(crate) fn window_space_view_by_id(window_id: u32) -> Option<WindowSpaceView> {
    let window = describe_window(window_id).filter(|window| window.layer == 0)?;
    Some(WindowSpaceView {
        on_current_space: on_current_space_for_description(&window),
        is_on_screen: window.is_on_screen,
    })
}

/// Look up a window's bounds by its CGWindowID.
///
/// Returns `None` if the window is not currently known to WindowServer
/// (e.g. it was closed or the window_id is stale).
pub fn window_bounds_by_id(window_id: u32) -> Option<WindowBounds> {
    describe_window(window_id).map(|w| w.bounds)
}

/// Who owns a requested CGWindowID, as seen by a caller that asked about `pid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WindowOwner {
    /// The window exists and `pid` owns it.
    SamePid,
    /// The window exists, but a different process owns it. macOS hosts a
    /// sandboxed app's Open/Save panel in
    /// `com.apple.appkit.xpc.openAndSavePanelService`, so the panel's
    /// CGWindowID belongs to that service and not to the app that opened it
    /// (issue #2237).
    ForeignPid {
        owner_pid: i32,
        owner_app_name: String,
    },
    /// WindowServer has no record of the id — closed, stale, or fabricated.
    Unknown,
}

/// Resolve whether `pid` really owns `window_id`. Blocking (one WindowServer
/// lookup of that window).
pub fn resolve_window_owner(pid: i32, window_id: u32) -> WindowOwner {
    window_owner(describe_window(window_id), pid)
}

pub(crate) fn window_owner(window: Option<WindowDescription>, pid: i32) -> WindowOwner {
    match window {
        None => WindowOwner::Unknown,
        Some(w) if w.pid == pid => WindowOwner::SamePid,
        Some(w) => WindowOwner::ForeignPid {
            owner_pid: w.pid,
            owner_app_name: w.app_name,
        },
    }
}

/// The executable path of `pid`, as `proc_pidpath` reports it.
pub(crate) fn executable_for_pid(pid: i32) -> Option<String> {
    let mut buffer = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    let path = buffer.get(..usize::try_from(len).ok()?)?;
    let path = std::str::from_utf8(path).ok()?;
    (!path.is_empty()).then(|| path.to_owned())
}

/// The window a call about `pid` means: its frontmost one, else its largest.
pub fn resolve_main_window_id(pid: i32) -> anyhow::Result<u32> {
    let mut windows = admitted(&all_descriptions(), LayerFilter::AnyLayer, Some(pid));
    prefer_layer0(&mut windows);
    rank(&mut windows, &on_screen_descriptions());
    let shown = windows.iter().filter(|window| window.is_on_screen);
    let area = |window: &&WindowInfo| window.bounds.width * window.bounds.height;
    shown
        .max_by_key(|window| window.z_index)
        .or_else(|| windows.iter().max_by(|a, b| area(a).total_cmp(&area(b))))
        .map(|window| window.window_id)
        .ok_or_else(|| anyhow::anyhow!("pid {pid} has no windows"))
}

/// kCGPopUpMenuWindowLevel: the WindowServer layer of an open menu's window.
const MENU_WINDOW_LAYER: i32 = 101;

/// The ids of the menu windows `pid` has on screen; `None` when
/// WindowServer's window list could not be read (unknown, never "no menu").
pub(crate) fn menu_window_ids(pid: i32) -> Option<Vec<u32>> {
    menu_window_ids_in(&on_screen_descriptions(), pid)
}

fn menu_window_ids_in(windows: &[WindowDescription], pid: i32) -> Option<Vec<u32>> {
    (!windows.is_empty()).then(|| {
        windows
            .iter()
            .filter(|w| w.pid == pid && w.is_on_screen && w.layer == MENU_WINDOW_LAYER)
            .map(|w| w.window_id)
            .collect()
    })
}

/// How many menu windows of `pid` are on screen that were not in `before`;
/// `None` when unknown.
pub(crate) fn new_menu_windows(pid: i32, before: &[u32]) -> Option<usize> {
    new_menu_windows_within(pid, before, None)
}

/// Don't wait past the action's deadline for another reader's window scan.
pub(crate) fn new_menu_windows_within(
    pid: i32,
    before: &[u32],
    deadline: Option<Instant>,
) -> Option<usize> {
    let crate::event_cache::Bounded::Ready(scan) =
        on_screen_descriptions_shared_inner_within(deadline)
    else {
        return None;
    };
    let menus = menu_window_ids_in(&scan.descriptions, pid)?;
    Some(menus.iter().filter(|id| !before.contains(id)).count())
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(super) fn cover_window(
        window_id: u32,
        pid: i32,
        layer: i32,
        alpha: f64,
        x: f64,
    ) -> WindowDescription {
        WindowDescription {
            window_id,
            pid,
            app_name: "App".into(),
            title: String::new(),
            bounds: WindowBounds {
                x,
                y: 0.0,
                width: 100.0,
                height: 100.0,
            },
            layer,
            is_on_screen: true,
            alpha,
        }
    }

    #[test]
    fn the_window_list_admits_modal_panels_and_no_other_accessory_layer() {
        let window =
            |layer: i32, alpha: f64, width: f64, height: f64, title: &str| WindowDescription {
                window_id: 1,
                pid: 1,
                app_name: "App".into(),
                title: title.into(),
                bounds: WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width,
                    height,
                },
                layer,
                is_on_screen: true,
                alpha,
            };
        let panel = |layer| window(layer, 1.0, 420.0, 180.0, "");
        // Floating panels, the Dock, the menu bar, status items, pop-up menus.
        for accessory in [-1, 3, 20, 24, 25, 101] {
            assert!(!LayerFilter::ZeroAndModalPanels.admits(&panel(accessory)));
        }
        assert!(LayerFilter::ZeroAndModalPanels.admits(&panel(0)));
        // An untitled alert is still a modal panel.
        assert!(LayerFilter::ZeroAndModalPanels.admits(&panel(MODAL_PANEL_LAYER)));
        // UserNotificationCenter's invisible helper: layer 8, alpha 0, 4×4, untitled.
        let helper = window(MODAL_PANEL_LAYER, 0.0, 4.0, 4.0, "");
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&helper));
        assert!(helper.is_invisible_helper());
        for shown in [
            window(MODAL_PANEL_LAYER, 0.0, 420.0, 180.0, ""),
            window(MODAL_PANEL_LAYER, 0.0, 420.0, 4.0, ""),
            window(MODAL_PANEL_LAYER, 0.01, 4.0, 4.0, ""),
        ] {
            assert!(!shown.is_invisible_helper(), "{shown:?}");
        }
        // Each condition alone excludes a layer-8 window.
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&window(
            MODAL_PANEL_LAYER,
            0.0,
            420.0,
            180.0,
            ""
        )));
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&window(
            MODAL_PANEL_LAYER,
            1.0,
            4.0,
            180.0,
            ""
        )));
        assert!(!LayerFilter::ZeroAndModalPanels.admits(&window(
            MODAL_PANEL_LAYER,
            1.0,
            420.0,
            4.0,
            ""
        )));
        // Normal windows are not size- or alpha-filtered here.
        assert!(LayerFilter::ZeroAndModalPanels.admits(&window(0, 0.0, 4.0, 4.0, "")));
        assert!(!LayerFilter::ZeroOnly.admits(&panel(MODAL_PANEL_LAYER)));
        assert!(LayerFilter::AnyLayer.admits(&panel(101)));
    }

    #[test]
    fn bounds_numbers_preserve_finite_values_and_default_non_finite_or_missing_values() {
        use core_foundation::{
            base::TCFType, dictionary::CFDictionary, number::CFNumber, string::CFString,
        };

        let bounds = CFDictionary::from_CFType_pairs(&[
            (
                CFString::new("X").as_CFType(),
                CFNumber::from(12.5).as_CFType(),
            ),
            (
                CFString::new("Y").as_CFType(),
                CFNumber::from(f64::INFINITY).as_CFType(),
            ),
            (
                CFString::new("Width").as_CFType(),
                CFNumber::from(f64::NAN).as_CFType(),
            ),
            (
                CFString::new("Height").as_CFType(),
                CFNumber::from(f64::NEG_INFINITY).as_CFType(),
            ),
        ]);
        let bounds = unsafe { CFDictionary::wrap_under_get_rule(bounds.as_concrete_TypeRef()) };

        assert_eq!(real(&bounds, &CFString::new("X")), 12.5);
        assert_eq!(real(&bounds, &CFString::new("Y")), 0.0);
        assert_eq!(real(&bounds, &CFString::new("Width")), 0.0);
        assert_eq!(real(&bounds, &CFString::new("Height")), 0.0);
        assert_eq!(real(&bounds, &CFString::new("Missing")), 0.0);
    }

    fn window(window_id: u32, pid: i32, app_name: &str) -> WindowInfo {
        WindowInfo {
            window_id,
            pid,
            app_name: app_name.into(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.,
                y: 580.,
                width: 500.,
                height: 500.,
            },
            layer: 0,
            z_index: Some(1),
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
            kind: Default::default(),
        }
    }

    #[test]
    fn normalizing_keeps_null_and_renumbers_the_rest_contiguously() {
        let mut windows = [1, 2, 3, 4].map(|id| window(id, 800, "TextEdit"));
        for (window, z) in windows.iter_mut().zip([Some(5), None, Some(2), Some(9)]) {
            window.z_index = z;
        }
        normalize_z_indices(&mut windows);
        assert_eq!(
            windows.map(|w| w.z_index),
            [Some(1), None, Some(0), Some(2)]
        );
    }

    #[test]
    fn layer0_windows_win_over_accessory_windows() {
        let accessory = WindowInfo {
            layer: 3,
            ..window(41, 800, "TextEdit")
        };
        let mut windows = vec![accessory, window(42, 800, "TextEdit")];
        prefer_layer0(&mut windows);
        assert_eq!(
            windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
            [42]
        );
    }

    #[test]
    fn accessory_only_app_keeps_its_accessory_windows() {
        let mut windows = vec![WindowInfo {
            layer: 3,
            ..window(194, 800, "OnboardingApp")
        }];
        prefer_layer0(&mut windows);
        assert_eq!(
            windows.iter().map(|w| w.window_id).collect::<Vec<_>>(),
            [194]
        );
    }

    /// Issue #2237: TextEdit's Open panel is a layer-0 CGWindow owned by
    /// `com.apple.appkit.xpc.openAndSavePanelService`, not by TextEdit. The
    /// caller must be told the real owner pid, not handed TextEdit's menu bar.
    #[test]
    fn owner_detects_out_of_process_panel_host() {
        let panel = WindowDescription {
            app_name: "Open and Save Panel Service".into(),
            ..cover_window(42, 900, 0, 1.0, 0.0)
        };
        assert_eq!(
            window_owner(Some(panel.clone()), 800),
            WindowOwner::ForeignPid {
                owner_pid: 900,
                owner_app_name: "Open and Save Panel Service".into(),
            }
        );
        assert_eq!(window_owner(Some(panel), 900), WindowOwner::SamePid);
        // A stale id: the panel was dismissed.
        assert_eq!(window_owner(None, 900), WindowOwner::Unknown);
    }

    #[test]
    fn has_listed_on_screen_window_ignores_offscreen_helpers_and_non_panel_layers() {
        let desc = |pid, layer, is_on_screen, alpha, width, height| WindowDescription {
            window_id: 1,
            pid,
            app_name: "TextEdit".into(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width,
                height,
            },
            layer,
            is_on_screen,
            alpha,
        };

        // Off-screen 500x500 helper (#4525), 1x1 shim, transparent modal layer,
        // status-bar layer, and another pid's window do not count as visible.
        assert!(!has_listed_on_screen_window(
            &[
                desc(100, 0, false, 1.0, 500.0, 500.0),
                desc(100, 0, true, 1.0, 1.0, 1.0),
                desc(100, MODAL_PANEL_LAYER, true, 0.0, 400.0, 300.0),
                desc(100, MODAL_PANEL_LAYER, true, 1.0, 20.0, 20.0),
                desc(100, 25, true, 1.0, 100.0, 24.0),
                desc(200, 0, true, 1.0, 586.0, 488.0),
            ],
            100,
        ));
        assert!(has_listed_on_screen_window(
            &[desc(100, 0, true, 1.0, 586.0, 488.0)],
            100,
        ));
        assert!(has_listed_on_screen_window(
            &[desc(100, MODAL_PANEL_LAYER, true, 1.0, 400.0, 300.0)],
            100,
        ));
    }

    #[test]
    fn frontmost_visible_layer0_window_id_picks_first_on_screen_layer0() {
        let mut off_screen = cover_window(1, 42, 0, 1.0, 0.0);
        off_screen.is_on_screen = false;
        let windows = vec![
            cover_window(2, 99, 0, 1.0, 0.0),
            cover_window(3, 42, 101, 1.0, 0.0),
            off_screen,
            cover_window(4, 42, 0, 1.0, 0.0),
            cover_window(5, 42, 0, 1.0, 0.0),
        ];
        assert_eq!(frontmost_visible_layer0_window_id(&windows, 42), Some(4));
        assert_eq!(frontmost_visible_layer0_window_id(&windows, 7), None);
    }

    #[test]
    fn menu_window_ids_in_filters_on_screen_menus_and_treats_empty_as_unknown() {
        assert_eq!(menu_window_ids_in(&[], 42), None);
        let mut off_screen_menu = cover_window(12, 42, MENU_WINDOW_LAYER, 1.0, 0.0);
        off_screen_menu.is_on_screen = false;
        let windows = vec![
            cover_window(10, 42, 0, 1.0, 0.0),
            cover_window(11, 42, MENU_WINDOW_LAYER, 1.0, 0.0),
            off_screen_menu,
            cover_window(13, 99, MENU_WINDOW_LAYER, 1.0, 0.0),
        ];
        assert_eq!(menu_window_ids_in(&windows, 42), Some(vec![11]));
        assert_eq!(menu_window_ids_in(&windows, 7), Some(vec![]));
    }

    type Pairs = Vec<(CFString, core_foundation::base::CFType)>;

    /// A window as WindowServer describes it, under freshly made keys, with
    /// the keys the parser leaves alone.
    fn described_pairs() -> Pairs {
        let bounds = CFDictionary::from_CFType_pairs(&edge_pairs());
        vec![
            (
                CFString::new("kCGWindowNumber"),
                CFNumber::from(7i64).as_CFType(),
            ),
            (
                CFString::new("kCGWindowOwnerPID"),
                CFNumber::from(42i64).as_CFType(),
            ),
            (
                CFString::new("kCGWindowOwnerName"),
                CFString::new("Café").as_CFType(),
            ),
            (
                CFString::new("kCGWindowName"),
                CFString::new("Plan – draft").as_CFType(),
            ),
            (CFString::new("kCGWindowBounds"), bounds.as_CFType()),
            (
                CFString::new("kCGWindowLayer"),
                CFNumber::from(-3i64).as_CFType(),
            ),
            (
                CFString::new("kCGWindowIsOnscreen"),
                CFBoolean::true_value().as_CFType(),
            ),
            (
                CFString::new("kCGWindowAlpha"),
                CFNumber::from(0.5).as_CFType(),
            ),
            (
                CFString::new("kCGWindowMemoryUsage"),
                CFNumber::from(2288i64).as_CFType(),
            ),
            (
                CFString::new("kCGWindowSharingState"),
                CFNumber::from(1i64).as_CFType(),
            ),
        ]
    }

    fn edge_pairs() -> Pairs {
        [
            ("X", -1440.5),
            ("Y", 25.0),
            ("Width", 1280.0),
            ("Height", 800.0),
        ]
        .map(|(key, edge)| (CFString::new(key), CFNumber::from(edge).as_CFType()))
        .into()
    }

    fn described() -> WindowDescription {
        WindowDescription {
            window_id: 7,
            pid: 42,
            app_name: "Café".into(),
            title: "Plan – draft".into(),
            bounds: WindowBounds {
                x: -1440.5,
                y: 25.0,
                width: 1280.0,
                height: 800.0,
            },
            layer: -3,
            is_on_screen: true,
            alpha: 0.5,
        }
    }

    /// What `field` reads as when the window does not say.
    fn without(field: &str) -> WindowDescription {
        let mut window = described();
        match field {
            "kCGWindowNumber" => window.window_id = 0,
            "kCGWindowOwnerPID" => window.pid = 0,
            "kCGWindowOwnerName" => window.app_name.clear(),
            "kCGWindowName" => window.title.clear(),
            "kCGWindowBounds" => {
                window.bounds = WindowBounds {
                    x: 0.0,
                    y: 0.0,
                    width: 0.0,
                    height: 0.0,
                }
            }
            "kCGWindowLayer" => window.layer = 0,
            "kCGWindowIsOnscreen" => window.is_on_screen = false,
            "kCGWindowAlpha" => window.alpha = 0.0,
            "X" => window.bounds.x = 0.0,
            "Y" => window.bounds.y = 0.0,
            "Width" => window.bounds.width = 0.0,
            "Height" => window.bounds.height = 0.0,
            _ => {}
        }
        window
    }

    /// `pairs` with each value in turn missing, null and of another type.
    fn spoiled(pairs: &Pairs) -> Vec<(String, Pairs)> {
        let null = unsafe {
            core_foundation::base::CFType::wrap_under_get_rule(core_foundation::base::kCFNull as _)
        };
        let mistyped = CFArray::<CFString>::from_CFTypes(&[]).as_CFType();
        let mut out = Vec::new();
        for at in 0..pairs.len() {
            let field = pairs[at].0.to_string();
            let mut missing = pairs.clone();
            missing.remove(at);
            out.push((field.clone(), missing));
            for bad in [&null, &mistyped] {
                let mut replaced = pairs.clone();
                replaced[at].1 = bad.clone();
                out.push((field.clone(), replaced));
            }
        }
        out
    }

    #[test]
    fn a_window_reads_every_field_and_defaults_each_bad_one_alone() {
        let whole = CFDictionary::from_CFType_pairs(&described_pairs());
        assert_eq!(parse(whole.as_CFTypeRef()), Some(described()));
        assert!(has_finite_bounds(
            &dictionary(whole.as_CFTypeRef()).unwrap()
        ));

        for (field, pairs) in spoiled(&described_pairs()) {
            let row = CFDictionary::from_CFType_pairs(&pairs);
            assert_eq!(parse(row.as_CFTypeRef()), Some(without(&field)), "{field}");
            assert_eq!(
                has_finite_bounds(&dictionary(row.as_CFTypeRef()).unwrap()),
                field != "kCGWindowBounds",
                "{field}"
            );
        }

        let mut bad_edges = spoiled(&edge_pairs());
        for (at, (field, _)) in edge_pairs().iter().enumerate() {
            for edge in [f64::NAN, f64::INFINITY] {
                let mut edges = edge_pairs();
                edges[at].1 = CFNumber::from(edge).as_CFType();
                bad_edges.push((field.to_string(), edges));
            }
        }
        for (field, edges) in bad_edges {
            let mut pairs = described_pairs();
            pairs[4].1 = CFDictionary::from_CFType_pairs(&edges).as_CFType();
            let row = CFDictionary::from_CFType_pairs(&pairs);
            assert_eq!(parse(row.as_CFTypeRef()), Some(without(&field)), "{field}");
            assert!(
                !has_finite_bounds(&dictionary(row.as_CFTypeRef()).unwrap()),
                "{field}"
            );
        }
    }

    #[test]
    fn a_list_keeps_order_skips_non_windows_and_owns_nothing_after() {
        use core_foundation::base::CFGetRetainCount;

        assert_eq!(parse_list(std::ptr::null()), None);
        assert_eq!(parse(std::ptr::null()), None);

        let window = CFDictionary::from_CFType_pairs(&described_pairs());
        let empty = CFDictionary::<CFString, CFString>::from_CFType_pairs(&[]);
        let list = |items: &[core_foundation::base::CFType]| {
            let items = CFArray::from_CFTypes(items);
            let raw = items.as_concrete_TypeRef();
            // `parse_list` releases the reference it is given.
            std::mem::forget(items);
            parse_list(raw)
        };
        assert_eq!(list(&[]), Some(vec![]));

        let blank = WindowDescription {
            window_id: 0,
            pid: 0,
            layer: 0,
            is_on_screen: false,
            alpha: 0.0,
            app_name: String::new(),
            title: String::new(),
            ..without("kCGWindowBounds")
        };
        let retained = |item: CFTypeRef| unsafe { CFGetRetainCount(item) };
        let before = retained(window.as_CFTypeRef());
        for _ in 0..3 {
            let items = [
                empty.as_CFType(),
                CFString::new("not a window").as_CFType(),
                window.as_CFType(),
            ];
            assert_eq!(list(&items), Some(vec![blank.clone(), described()]));
        }
        assert_eq!(retained(window.as_CFTypeRef()), before);
    }

    #[test]
    fn a_title_with_half_an_emoji_still_parses() {
        use core_foundation::{
            base::{CFType, TCFType},
            dictionary::CFDictionary,
            number::CFNumber,
            string::{CFString, CFStringCreateWithCharacters},
        };

        let cut = [0x48u16, 0x69, 0xD83D];
        let title = unsafe {
            CFString::wrap_under_create_rule(CFStringCreateWithCharacters(
                std::ptr::null(),
                cut.as_ptr(),
                cut.len() as _,
            ))
        };
        let window: CFDictionary<CFString, CFType> = CFDictionary::from_CFType_pairs(&[
            (
                CFString::new("kCGWindowNumber"),
                CFNumber::from(7i64).as_CFType(),
            ),
            (CFString::new("kCGWindowName"), title.as_CFType()),
        ]);

        let parsed = parse(window.as_CFTypeRef()).unwrap();
        assert_eq!((parsed.window_id, parsed.title.as_str()), (7, "Hi\u{FFFD}"));
    }

    #[test]
    fn windows_rank_by_the_on_screen_order_and_off_screen_ones_do_not() {
        let mut windows = [30, 20, 40, 10].map(|id| window(id, 800, "TextEdit"));
        let shown = [10, 20].map(|id| cover_window(id, 800, 0, 1.0, 0.0));
        rank(&mut windows, &shown);
        let z: Vec<_> = windows.iter().map(|w| (w.window_id, w.z_index)).collect();
        assert_eq!(z, [(30, None), (20, Some(0)), (40, None), (10, Some(1))]);
    }

    #[test]
    fn space_membership_stays_unknown_without_either_side() {
        assert_eq!(is_current(None, Some(4)), None);
        assert_eq!(is_current(Some(&[4]), None), None);
        assert_eq!(is_current(Some(&[2, 4]), Some(4)), Some(true));
        assert_eq!(is_current(Some(&[2]), Some(4)), Some(false));
    }

    /// Every per-window lookup must agree with the list, for every window in
    /// the live session.
    #[test]
    #[ignore = "reads the live WindowServer; run with --ignored on a macOS desktop"]
    fn single_window_lookups_match_the_list() {
        let listed = all_descriptions();
        assert!(!listed.is_empty());
        for window in listed {
            assert_eq!(describe_window(window.window_id), Some(window));
        }
        assert_eq!(describe_window(u32::MAX), None);
    }

    #[test]
    fn on_screen_single_flight_coalesces_fences_invalidation_and_recovers_from_panic() {
        use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
        use std::sync::mpsc;

        type TestSlot = Arc<OnScreenFlightSlot<(u64, u64), Arc<[u32]>>>;
        let slot: TestSlot = Arc::new(Mutex::new(None));
        let fence = Arc::new(AtomicU64::new(1));
        let calls = Arc::new(AtomicUsize::new(0));
        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let release_rx = Arc::new(Mutex::new(release_rx));

        let spawn_caller = |slot: TestSlot,
                            fence: Arc<AtomicU64>,
                            calls: Arc<AtomicUsize>,
                            entered_tx: Option<mpsc::Sender<()>>,
                            release_rx: Arc<Mutex<mpsc::Receiver<()>>>,
                            block: bool| {
            std::thread::spawn(move || {
                run_on_screen_single_flight(
                    &slot,
                    || (fence.load(Ordering::Acquire), 0),
                    || {
                        let n = calls.fetch_add(1, Ordering::SeqCst) + 1;
                        if let Some(ref tx) = entered_tx {
                            let _ = tx.send(());
                        }
                        if block {
                            let _ = release_rx.lock().unwrap().recv();
                        }
                        Arc::from([n as u32])
                    },
                )
            })
        };

        // Two callers at fence 1 share a single scan.
        let t1 = spawn_caller(
            Arc::clone(&slot),
            Arc::clone(&fence),
            Arc::clone(&calls),
            Some(entered_tx),
            Arc::clone(&release_rx),
            true,
        );
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let t2 = spawn_caller(
            Arc::clone(&slot),
            Arc::clone(&fence),
            Arc::clone(&calls),
            None,
            Arc::clone(&release_rx),
            false,
        );
        let deadline = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(slot.lock().unwrap().as_ref().unwrap()) < 4 {
            assert!(Instant::now() < deadline, "waiter did not join flight 1");
            std::thread::yield_now();
        }
        // A third caller arriving after an invalidation (fence 2) runs its own scan.
        fence.store(2, Ordering::Release);
        let r3 = spawn_caller(
            Arc::clone(&slot),
            Arc::clone(&fence),
            Arc::clone(&calls),
            None,
            Arc::clone(&release_rx),
            false,
        )
        .join()
        .unwrap();
        assert_eq!(&*r3, &[2]);

        let _ = release_tx.send(());
        assert_eq!(&*t1.join().unwrap(), &[1]);
        assert_eq!(&*t2.join().unwrap(), &[1]);
        assert_eq!(calls.load(Ordering::SeqCst), 2);

        // 0-TTL: a caller arriving after completion starts a fresh scan.
        let r4 = spawn_caller(
            Arc::clone(&slot),
            Arc::clone(&fence),
            Arc::clone(&calls),
            None,
            Arc::clone(&release_rx),
            false,
        )
        .join()
        .unwrap();
        assert_eq!(&*r4, &[3]);
        assert_eq!(calls.load(Ordering::SeqCst), 3);

        // Panicking leader clears the slot and wakes the waiter to run a fresh flight.
        let (p_entered_tx, p_entered_rx) = mpsc::channel();
        let (p_release_tx, p_release_rx) = mpsc::channel();
        let slot_p = Arc::clone(&slot);
        let leader = std::thread::spawn(move || {
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                run_on_screen_single_flight(
                    &slot_p,
                    || (9, 0),
                    || -> Arc<[u32]> {
                        let _ = p_entered_tx.send(());
                        let _ = p_release_rx.recv();
                        panic!("simulated scan panic");
                    },
                )
            }))
        });
        p_entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();
        let slot_w = Arc::clone(&slot);
        let waiter = std::thread::spawn(move || {
            run_on_screen_single_flight(&slot_w, || (9, 0), || Arc::from([42u32]))
        });
        let deadline = Instant::now() + Duration::from_secs(2);
        while Arc::strong_count(slot.lock().unwrap().as_ref().unwrap()) < 4 {
            assert!(
                Instant::now() < deadline,
                "waiter did not join panicking flight"
            );
            std::thread::yield_now();
        }
        let _ = p_release_tx.send(());
        assert!(leader.join().unwrap().is_err());
        assert_eq!(&*waiter.join().unwrap(), &[42]);
        assert!(slot.lock().unwrap().is_none());

        // Live cache invalidation and clear_on_screen_cache advance the flight key.
        let _lock = WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let before = on_screen_fence_key();
        invalidate_window_description_cache();
        assert_ne!(on_screen_fence_key(), before);
        let before_clear = on_screen_fence_key();
        clear_on_screen_cache();
        assert_ne!(on_screen_fence_key(), before_clear);
    }

    #[test]
    fn cached_on_screen_enforces_every_fence_field_ttl_connection_and_observer() {
        let base_fence = OnScreenFence {
            all_generation: 1,
            window_event_seq: 2,
            windows_epoch: 3,
            epoch: 4,
            frontmost_gen: 5,
            display_gen: 6,
            space_gen: 7,
            ax_callback_epoch: 8,
        };
        let t0 = Instant::now();
        let cache = Mutex::new(OnScreenCache::new());
        let window = cover_window(10, 42, 0, 1.0, 0.0);
        let snap = |connected: bool, windows_epoch: u64, epoch: u64| {
            cua_driver_core::desktop_state::DesktopSnapshot {
                connected,
                windows_epoch,
                epoch,
                ..Default::default()
            }
        };

        // Empty cache misses before sampling `now()`.
        assert!(cached_on_screen_with(
            42,
            &cache,
            ON_SCREEN_CACHE_TTL,
            || true,
            || snap(true, 3, 4),
            |_| Some(99),
            |_| Some(99),
            |_| base_fence,
            || panic!("now() must not be called when cache is empty"),
        )
        .is_none());

        cache
            .lock()
            .unwrap()
            .store_if_unchanged(0, Arc::from([window.clone()]), base_fence, t0);

        // Hits within TTL when all guards and fence fields match, and samples
        // `now()` after releasing the cache lock (entry already cloned out).
        let mut lock_released_before_now = false;
        let hit = cached_on_screen_with(
            42,
            &cache,
            ON_SCREEN_CACHE_TTL,
            || true,
            || snap(true, 3, 4),
            |pid| (pid == 42).then_some(99),
            |pid| (pid == 42).then_some(99),
            |_| base_fence,
            || {
                lock_released_before_now = cache.try_lock().is_ok();
                t0 + ON_SCREEN_CACHE_TTL - Duration::from_millis(1)
            },
        )
        .expect("fresh fenced snapshot must hit");
        assert!(
            lock_released_before_now,
            "now() must be sampled after cloning entry and dropping ON_SCREEN_CACHE lock"
        );
        assert_eq!(hit.as_deref().map(|w| w.len()), Some(1));
        assert_eq!(hit.as_deref().unwrap()[0].window_id, 10);

        // Stamp preserves (windows_epoch, epoch) for clear_if_stale.
        let mut stale_check = hit.clone();
        stale_check.clear_if_stale((3, 4));
        assert!(stale_check.as_deref().is_some());
        stale_check.clear_if_stale((3, 5));
        assert!(stale_check.as_deref().is_none());

        // Changing any single one of the 8 fence fields misses.
        let mutations: &[(&str, OnScreenFence)] = &[
            (
                "all_generation",
                OnScreenFence {
                    all_generation: base_fence.all_generation + 1,
                    ..base_fence
                },
            ),
            (
                "window_event_seq",
                OnScreenFence {
                    window_event_seq: base_fence.window_event_seq + 1,
                    ..base_fence
                },
            ),
            (
                "windows_epoch",
                OnScreenFence {
                    windows_epoch: base_fence.windows_epoch + 1,
                    ..base_fence
                },
            ),
            (
                "epoch",
                OnScreenFence {
                    epoch: base_fence.epoch + 1,
                    ..base_fence
                },
            ),
            (
                "frontmost_gen",
                OnScreenFence {
                    frontmost_gen: base_fence.frontmost_gen + 1,
                    ..base_fence
                },
            ),
            (
                "display_gen",
                OnScreenFence {
                    display_gen: base_fence.display_gen + 1,
                    ..base_fence
                },
            ),
            (
                "space_gen",
                OnScreenFence {
                    space_gen: base_fence.space_gen + 1,
                    ..base_fence
                },
            ),
            (
                "ax_callback_epoch",
                OnScreenFence {
                    ax_callback_epoch: base_fence.ax_callback_epoch + 1,
                    ..base_fence
                },
            ),
        ];
        for (name, mutated) in mutations {
            assert!(
                cached_on_screen_with(
                    42,
                    &cache,
                    ON_SCREEN_CACHE_TTL,
                    || true,
                    || snap(true, mutated.windows_epoch, mutated.epoch),
                    |_| Some(99),
                    |_| Some(99),
                    |_| *mutated,
                    || t0,
                )
                .is_none(),
                "changing fence field {name} must miss ON_SCREEN_CACHE"
            );
            let mut fenced = hit.clone();
            fenced.clear_if_stale_with_fence(
                snap(true, mutated.windows_epoch, mutated.epoch),
                |_| *mutated,
            );
            assert!(
                fenced.as_deref().is_none(),
                "changing fence field {name} must clear fenced OnScreenWindows"
            );
        }
        let mut retained = hit.clone();
        retained.clear_if_stale_with_fence(snap(true, 3, 4), |_| base_fence);
        assert!(retained.as_deref().is_some());
        retained.clear_if_stale_with_fence(snap(false, 3, 4), |_| base_fence);
        assert!(retained.as_deref().is_none());

        // Exact TTL expiry and past TTL miss (measured from pre-scan started_at).
        for age in [
            ON_SCREEN_CACHE_TTL,
            ON_SCREEN_CACHE_TTL + Duration::from_secs(1),
        ] {
            assert!(cached_on_screen_with(
                42,
                &cache,
                ON_SCREEN_CACHE_TTL,
                || true,
                || snap(true, 3, 4),
                |_| Some(99),
                |_| Some(99),
                |_| base_fence,
                || t0 + age,
            )
            .is_none());
        }

        // Negative clock delta (now < entry.started_at) strictly fails closed.
        let future_cache = Mutex::new(OnScreenCache::new());
        let future_started = t0 + Duration::from_millis(50);
        future_cache.lock().unwrap().store_if_unchanged(
            0,
            Arc::from([window.clone()]),
            base_fence,
            future_started,
        );
        assert!(
            cached_on_screen_with(
                42,
                &future_cache,
                ON_SCREEN_CACHE_TTL,
                || true,
                || snap(true, 3, 4),
                |_| Some(99),
                |_| Some(99),
                |_| base_fence,
                || t0,
            )
            .is_none(),
            "now < entry.started_at must fail closed"
        );

        // Disconnected, missing lifecycle observers, missing primed observer,
        // missing geometry observer, mismatched observer generations, and
        // pid == 0 all miss.
        assert!(cached_on_screen_with(
            42,
            &cache,
            ON_SCREEN_CACHE_TTL,
            || true,
            || snap(false, 3, 4),
            |_| Some(99),
            |_| Some(99),
            |_| base_fence,
            || t0,
        )
        .is_none());
        assert!(cached_on_screen_with(
            42,
            &cache,
            ON_SCREEN_CACHE_TTL,
            || false,
            || snap(true, 3, 4),
            |_| Some(99),
            |_| Some(99),
            |_| base_fence,
            || t0,
        )
        .is_none());
        assert!(cached_on_screen_with(
            42,
            &cache,
            ON_SCREEN_CACHE_TTL,
            || true,
            || snap(true, 3, 4),
            |_| None,
            |_| Some(99),
            |_| base_fence,
            || t0,
        )
        .is_none());
        assert!(
            cached_on_screen_with(
                42,
                &cache,
                ON_SCREEN_CACHE_TTL,
                || true,
                || snap(true, 3, 4),
                |_| Some(99),
                |_| None,
                |_| base_fence,
                || t0,
            )
            .is_none(),
            "missing geometry observer (AXMoved/AXResized) must miss"
        );
        assert!(
            cached_on_screen_with(
                42,
                &cache,
                ON_SCREEN_CACHE_TTL,
                || true,
                || snap(true, 3, 4),
                |_| Some(99),
                |_| Some(100),
                |_| base_fence,
                || t0,
            )
            .is_none(),
            "mismatched primed and geometry observer generations must miss"
        );
        assert!(cached_on_screen_with(
            0,
            &cache,
            ON_SCREEN_CACHE_TTL,
            || true,
            || snap(true, 3, 4),
            |_| Some(99),
            |_| Some(99),
            |_| base_fence,
            || panic!("pid == 0 must not sample now()"),
        )
        .is_none());

        // Clearing drops the entry and bumps clear_seq so stale writebacks lose.
        cache.lock().unwrap().clear();
        assert!(cache.lock().unwrap().entry.is_none());
        cache
            .lock()
            .unwrap()
            .store_if_unchanged(0, Arc::from([window.clone()]), base_fence, t0);
        assert!(cache.lock().unwrap().entry.is_none());

        // Fence-seeded OnScreenWindows does not surface through
        // ActionWindowSnapshot::cached_window_description(), while still
        // serving on_screen() consumers and returning live-seeded descriptions.
        let mut fenced_snap = ActionWindowSnapshot::default();
        fenced_snap.seed_on_screen(hit.clone());
        assert_eq!(fenced_snap.on_screen().as_deref().map(<[_]>::len), Some(1));
        assert!(fenced_snap.cached_window_description(10).is_none());
        fenced_snap.seed_window_description(cover_window(10, 42, 0, 1.0, 0.0));
        assert!(fenced_snap.cached_window_description(10).is_some());

        // Global invalidation hooks advance the live fence and clear ON_SCREEN_CACHE.
        let _serial = WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        assert!((0..50).any(|_| {
            let f0 = current_on_screen_fence();
            let seq = lock_on_screen_cache().clear_seq;
            lock_on_screen_cache().store_if_unchanged(seq, Arc::from([window.clone()]), f0, t0);
            if lock_on_screen_cache().entry.is_none() {
                return false;
            }
            invalidate_window_description_cache();
            lock_on_screen_cache().entry.is_none()
                && current_on_screen_fence().all_generation != f0.all_generation
        }));

        assert!((0..50).any(|_| {
            let f1 = current_on_screen_fence();
            let seq = lock_on_screen_cache().clear_seq;
            lock_on_screen_cache().store_if_unchanged(seq, Arc::from([window.clone()]), f1, t0);
            if lock_on_screen_cache().entry.is_none() {
                return false;
            }
            invalidate_window_description(10);
            lock_on_screen_cache().entry.is_none()
                && current_on_screen_fence().window_event_seq != f1.window_event_seq
        }));

        assert!((0..50).any(|_| {
            let f_guard = current_on_screen_fence();
            let seq = lock_on_screen_cache().clear_seq;
            lock_on_screen_cache().store_if_unchanged(
                seq,
                Arc::from([window.clone()]),
                f_guard,
                t0,
            );
            let deferred = InvalidateWindowCacheGuard::on_drop();
            if lock_on_screen_cache().entry.is_none()
                || current_on_screen_fence().all_generation != f_guard.all_generation
            {
                return false;
            }
            drop(deferred);
            let after_deferred = current_on_screen_fence().all_generation;
            if lock_on_screen_cache().entry.is_some() || after_deferred == f_guard.all_generation {
                return false;
            }
            let eager = InvalidateWindowCacheGuard::new();
            let during_eager = current_on_screen_fence().all_generation;
            drop(eager);
            let after_eager = current_on_screen_fence().all_generation;
            during_eager != after_deferred && after_eager != during_eager
        }));

        // Workspace activation clears ON_SCREEN_CACHE immediately while keeping
        // WindowDescriptionCache warm (tested in windows::cache).
        assert!((0..50).any(|_| {
            let f_ws = current_on_screen_fence();
            let seq = lock_on_screen_cache().clear_seq;
            lock_on_screen_cache().store_if_unchanged(seq, Arc::from([window.clone()]), f_ws, t0);
            if lock_on_screen_cache().entry.is_none() {
                return false;
            }
            crate::apps::handle_workspace_invalidation_notification(
                "NSWorkspaceDidActivateApplicationNotification",
            );
            lock_on_screen_cache().entry.is_none()
                && current_on_screen_fence().frontmost_gen != f_ws.frontmost_gen
        }));

        let f2 = current_on_screen_fence();
        crate::apps::invalidate_frontmost_pid_cache();
        assert_ne!(current_on_screen_fence().frontmost_gen, f2.frontmost_gen);

        let f3 = current_on_screen_fence();
        crate::os::screen::report_display_change_for_test();
        assert_ne!(current_on_screen_fence().display_gen, f3.display_gen);

        let f4 = current_on_screen_fence();
        crate::input::skylight::invalidate_space_cache();
        assert_ne!(current_on_screen_fence().space_gen, f4.space_gen);

        let f5 = current_on_screen_fence();
        crate::events::bump_ax_callback_epoch();
        assert_ne!(
            current_on_screen_fence().ax_callback_epoch,
            f5.ax_callback_epoch
        );

        let mut req_snap = ActionWindowSnapshot::default();
        let f6 = current_on_screen_fence();
        req_snap.seed_on_screen(OnScreenWindows::from_shared_fenced(
            Arc::from([cover_window(10, 42, 0, 1.0, 0.0)]),
            Arc::new(f6),
        ));
        crate::events::bump_ax_callback_epoch();
        req_snap.invalidate_on_screen_if_epoch_changed();
        assert!(req_snap.on_screen().as_deref().is_none());
    }

    #[test]
    fn first_scan_since_skips_scans_that_started_too_early() {
        use crate::event_cache::Bounded;

        let t0 = Instant::now();
        let early = t0 - Duration::from_millis(5);
        let late = t0 + Duration::from_millis(5);
        let mut scans = vec![
            Bounded::Ready((late, "fresh")),
            Bounded::Ready((early, "joined an older scan")),
        ];
        assert_eq!(
            first_scan_since(t0, || scans.pop().unwrap()),
            Bounded::Ready("fresh")
        );
        assert!(scans.is_empty(), "exactly one extra scan");

        let mut calls = 0;
        assert_eq!(
            first_scan_since(t0, || {
                calls += 1;
                Bounded::Ready((t0, calls))
            }),
            Bounded::Ready(1),
            "a scan that starts exactly at the bound counts"
        );
        assert_eq!(
            first_scan_since::<u32>(t0, || Bounded::TimedOut),
            Bounded::TimedOut
        );
    }

    #[test]
    fn on_screen_descriptions_shared_inner_stays_zero_ttl_while_cache_is_warm() {
        let _serial = WINDOW_CACHE_TEST_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let t0 = Instant::now();
        let fence = current_on_screen_fence();
        let synthetic = cover_window(0x7FFF_0A01, 42, 0, 1.0, 0.0);

        // Retry across any unrelated parallel test thread that might momentarily
        // share `ON_SCREEN_FLIGHT` on the same fence.
        let mut observed_two_live_scans = false;
        for _ in 0..20 {
            invalidate_window_description_cache();
            let f = current_on_screen_fence();
            let seq = lock_on_screen_cache().clear_seq;
            lock_on_screen_cache().store_if_unchanged(seq, Arc::from([synthetic.clone()]), f, t0);
            THREAD_ON_SCREEN_LIST_CALLS.with(|c| c.set(0));
            let _ = on_screen_descriptions_shared_inner();
            let first = THREAD_ON_SCREEN_LIST_CALLS.with(std::cell::Cell::get);
            let _ = on_screen_descriptions_shared_inner();
            let second = THREAD_ON_SCREEN_LIST_CALLS.with(std::cell::Cell::get);
            if first == 1 && second == 2 {
                observed_two_live_scans = true;
                break;
            }
        }
        assert!(
            observed_two_live_scans,
            "on_screen_descriptions_shared_inner must remain 0-TTL even when ON_SCREEN_CACHE is warm"
        );
        clear_on_screen_cache();

        // Writeback stores only when observers are installed and the fence matches.
        let local = Mutex::new(OnScreenCache::new());
        record_on_screen_snapshot_with(
            &local,
            false,
            0,
            fence,
            || fence,
            Arc::from([synthetic.clone()]),
            t0,
        );
        assert!(local.lock().unwrap().entry.is_none());

        let drifted = OnScreenFence {
            ax_callback_epoch: fence.ax_callback_epoch + 1,
            ..fence
        };
        record_on_screen_snapshot_with(
            &local,
            true,
            0,
            fence,
            || drifted,
            Arc::from([synthetic.clone()]),
            t0,
        );
        assert!(local.lock().unwrap().entry.is_none());

        record_on_screen_snapshot_with(
            &local,
            true,
            0,
            fence,
            || fence,
            Arc::from([synthetic.clone()]),
            t0,
        );
        assert_eq!(
            local
                .lock()
                .unwrap()
                .entry
                .as_ref()
                .map(|e| e.descriptions.len()),
            Some(1)
        );
        // An older scan that started earlier must not overwrite a newer snapshot.
        let newer_t = t0 + Duration::from_millis(10);
        let newer_win = cover_window(0x7FFF_0A02, 42, 0, 1.0, 0.0);
        record_on_screen_snapshot_with(
            &local,
            true,
            0,
            fence,
            || fence,
            Arc::from([newer_win]),
            newer_t,
        );
        record_on_screen_snapshot_with(
            &local,
            true,
            0,
            fence,
            || fence,
            Arc::from([synthetic.clone()]),
            t0,
        );
        assert_eq!(
            local.lock().unwrap().entry.as_ref().unwrap().descriptions[0].window_id,
            0x7FFF_0A02
        );
        // A null scan (`read_list_raw` -> `None`) clears ON_SCREEN_CACHE and
        // bumps clear_seq so a stale entry cannot survive a WindowServer failure.
        let seq_before_null = local.lock().unwrap().clear_seq;
        let null_out = finish_on_screen_scan_with(
            &local,
            true,
            seq_before_null,
            fence,
            || panic!("null scan must not re-read fence"),
            cua_driver_core::desktop_state::DesktopSnapshot {
                connected: true,
                windows_epoch: fence.windows_epoch,
                epoch: fence.epoch,
                ..Default::default()
            },
            newer_t,
            None,
        );
        assert!(null_out.descriptions.is_empty());
        let empty = OnScreenSnapshot {
            is_null: false,
            ..null_out.clone()
        };
        assert!(empty.into_descriptions().unwrap().is_empty());
        assert!(null_out.into_descriptions().is_none());
        assert!(local.lock().unwrap().entry.is_none());
        assert_ne!(local.lock().unwrap().clear_seq, seq_before_null);

        // A clear mid-fetch prevents writeback even if the fence matches.
        let seq_after_null = local.lock().unwrap().clear_seq;
        record_on_screen_snapshot_with(
            &local,
            true,
            seq_after_null,
            fence,
            || fence,
            Arc::from([synthetic]),
            newer_t,
        );
        assert!(local.lock().unwrap().entry.is_some());
        local.lock().unwrap().clear();
        record_on_screen_snapshot_with(
            &local,
            true,
            seq_after_null,
            fence,
            || fence,
            Arc::from([cover_window(0x7FFF_0A03, 42, 0, 1.0, 0.0)]),
            newer_t,
        );
        assert!(local.lock().unwrap().entry.is_none());
    }

    #[test]
    fn on_screen_single_flight_within_honors_expired_and_follower_deadlines() {
        use crate::event_cache::Bounded;
        use std::sync::mpsc;

        let slot: Arc<OnScreenFlightSlot<u64, u32>> = Arc::new(Mutex::new(None));
        // Expired deadline returns TimedOut without invoking fence or fetch.
        assert_eq!(
            run_on_screen_single_flight_within(
                &slot,
                Some(Instant::now() - Duration::from_millis(1)),
                || panic!("expired caller must not read fence"),
                || panic!("expired caller must not start scan"),
            ),
            Bounded::TimedOut
        );
        assert_eq!(
            on_screen_descriptions_since_within(
                Instant::now(),
                Some(Instant::now() - Duration::from_millis(1))
            ),
            Bounded::TimedOut
        );

        let (entered_tx, entered_rx) = mpsc::channel();
        let (release_tx, release_rx) = mpsc::channel();
        let leader_slot = Arc::clone(&slot);
        let leader = std::thread::spawn(move || {
            let _ = run_on_screen_single_flight_within(
                &leader_slot,
                None,
                || 7,
                || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv_timeout(Duration::from_secs(2)).unwrap();
                    99
                },
            );
        });
        entered_rx.recv_timeout(Duration::from_secs(2)).unwrap();

        let timed_out = run_on_screen_single_flight_within(
            &slot,
            Some(Instant::now() + Duration::from_millis(20)),
            || 7,
            || panic!("coalesced follower must not start scan on timeout"),
        );
        assert_eq!(timed_out, Bounded::TimedOut);

        release_tx.send(()).unwrap();
        leader.join().unwrap();
        assert!(slot.lock().unwrap().is_none());
    }
}
