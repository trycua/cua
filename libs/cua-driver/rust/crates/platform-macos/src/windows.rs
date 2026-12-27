// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows as WindowServer describes them now. Every answer is one read of the
//! CGWindowList; nothing is kept between calls.

mod action;
mod covering;
mod services;

pub(crate) use action::{ActionWindowSnapshot, FocusedElementStamp, OnScreenWindows};
pub(crate) use covering::{
    same_app_surface_over_in, same_app_surface_over_targeted, window_covering, Cover,
    TargetedPopupCheck,
};
pub(crate) use services::{
    is_description_indicator_shaped, is_indicator_shaped, is_open_save_panel, panel_key_recipient,
    panel_overlay_windows_for_host_checked, panel_service_overlay_from,
    window_has_open_save_panel_service_overlay,
    window_has_open_save_panel_service_overlay_in_snapshot, window_sharing_indicator_ids,
    window_sharing_indicator_ids_in, PanelOverlayLookup, PanelOverlayWindows, PanelRoute,
    PanelServiceOverlay,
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
use cua_driver_core::os_backend::{Refusal, RefusalCode};
use cua_driver_core::{desktop_state::desktop, window_target::z_index_from_front_to_back};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet},
    os::raw::c_void,
    sync::{Arc, Condvar, Mutex},
    time::{Duration, Instant},
};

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
const kCGNullWindowID: u32 = 0;
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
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

#[cfg(test)]
thread_local! {
    static THREAD_FULL_WINDOW_LIST_CALLS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
pub(crate) fn reset_thread_ipc_counters_for_test() {
    THREAD_FULL_WINDOW_LIST_CALLS.with(|c| c.set(0));
}

#[cfg(test)]
pub(crate) fn thread_ipc_counters_for_test() -> (usize, usize) {
    (THREAD_FULL_WINDOW_LIST_CALLS.with(|c| c.get()), 0)
}

/// Every window but the desktop's own, front to back; `None` when WindowServer
/// does not answer. The list of all windows does not follow a raise (#3471);
/// the one of on-screen windows does.
fn read_list(on_screen_only: bool) -> Option<Vec<WindowDescription>> {
    #[cfg(test)]
    THREAD_FULL_WINDOW_LIST_CALLS.with(|c| c.set(c.get() + 1));
    let on_screen = if on_screen_only {
        kCGWindowListOptionOnScreenOnly
    } else {
        0
    };
    let options = kCGWindowListExcludeDesktopElements | on_screen;
    parse_list(unsafe { CGWindowListCopyWindowInfo(options, kCGNullWindowID) })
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

/// Parse one window's dictionary. An absent or mistyped value reads as zero,
/// false or empty.
fn parse(item: CFTypeRef) -> Option<WindowDescription> {
    let row = dictionary(item)?;
    let bounds = value(&row, "kCGWindowBounds").and_then(dictionary);
    let edge = |key| bounds.as_ref().map_or(0.0, |bounds| real(bounds, key));
    Some(WindowDescription {
        window_id: integer(&row, "kCGWindowNumber") as u32,
        pid: integer(&row, "kCGWindowOwnerPID") as i32,
        app_name: text(&row, "kCGWindowOwnerName"),
        title: text(&row, "kCGWindowName"),
        bounds: WindowBounds {
            x: edge("X"),
            y: edge("Y"),
            width: edge("Width"),
            height: edge("Height"),
        },
        layer: integer(&row, "kCGWindowLayer") as i32,
        is_on_screen: cast::<CFBoolean>(&row, "kCGWindowIsOnscreen").is_some_and(bool::from),
        alpha: real(&row, "kCGWindowAlpha"),
    })
}

type Row = CFDictionary<*const c_void, *const c_void>;

fn dictionary(item: CFTypeRef) -> Option<Row> {
    (!item.is_null() && unsafe { CFGetTypeID(item) } == Row::type_id())
        .then(|| unsafe { Row::wrap_under_get_rule(item as _) })
}

fn value(row: &Row, key: &str) -> Option<CFTypeRef> {
    let key = CFString::new(key);
    row.find(key.as_concrete_TypeRef() as *const c_void)
        .map(|value| *value)
        .filter(|value| !value.is_null())
}

fn cast<T: core_foundation::ConcreteCFType>(row: &Row, key: &str) -> Option<T> {
    unsafe { core_foundation::base::CFType::wrap_under_get_rule(value(row, key)?) }
        .downcast_into::<T>()
}

fn integer(row: &Row, key: &str) -> i64 {
    cast::<CFNumber>(row, key)
        .and_then(|number| number.to_i64())
        .unwrap_or(0)
}

fn real(row: &Row, key: &str) -> f64 {
    cast::<CFNumber>(row, key)
        .and_then(|number| number.to_f64())
        .filter(|number| number.is_finite())
        .unwrap_or(0.0)
}

fn text(row: &Row, key: &str) -> String {
    cast::<CFString>(row, key)
        .map(|text| crate::ax::bindings::lossy_string(&text))
        .unwrap_or_default()
}

type OnScreenFlightSlot<K, T> = Mutex<Option<Arc<OnScreenFlight<K, T>>>>;

struct OnScreenFlight<K, T> {
    fence_key: K,
    /// `None` while running, `Some(Some(val))` on success, `Some(None)` if the
    /// leader panicked so waiters retry and elect a new leader.
    result: Mutex<Option<Option<T>>>,
    done: Condvar,
}

fn run_single_flight_until<K, T>(
    slot: &OnScreenFlightSlot<K, T>,
    deadline: Option<Instant>,
    mut current_fence: impl FnMut() -> K,
    mut fetch: impl FnMut() -> T,
) -> Option<T>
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
            return None;
        }
        let fence_key = current_fence();
        let (flight, is_leader) = {
            let mut guard = slot.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(existing) = guard.as_ref().filter(|f| f.fence_key == fence_key) {
                (Arc::clone(existing), false)
            } else {
                // Re-check deadline before electing ourselves leader so an
                // already-expired caller does not start a new IPC.
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return None;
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
            return Some(value);
        }
        let mut res = flight.result.lock().unwrap_or_else(|e| e.into_inner());
        while res.is_none() {
            match deadline {
                Some(d) => {
                    let remaining = d.checked_duration_since(Instant::now())?;
                    if remaining.is_zero() {
                        return None;
                    }
                    let (guard, timeout) = flight
                        .done
                        .wait_timeout(res, remaining)
                        .unwrap_or_else(|e| e.into_inner());
                    res = guard;
                    if res.is_none() && timeout.timed_out() {
                        return None;
                    }
                }
                None => {
                    res = flight.done.wait(res).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
        if let Some(Some(value)) = res.as_ref() {
            return Some(value.clone());
        }
    }
}

type PanelOverlayFlightSlot =
    OnScreenFlightSlot<(u64, u64, u64, u64), Option<Arc<[WindowDescription]>>>;

static PANEL_OVERLAY_FLIGHT: PanelOverlayFlightSlot = Mutex::new(None);

fn overlay_fence_key() -> (u64, u64, u64, u64) {
    let snap = desktop().snapshot();
    // When structural notifications are disconnected, never coalesce across
    // threads behind a static epoch: give each caller a distinct monotonic key.
    let unconnected = if snap.connected {
        0
    } else {
        static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    };
    (
        unconnected,
        snap.windows_epoch,
        snap.epoch,
        crate::os::screen::display_changes(),
    )
}

fn all_non_desktop_descriptions_shared(
    deadline: Option<Instant>,
) -> Option<Arc<[WindowDescription]>> {
    if deadline.is_some_and(|d| Instant::now() >= d) {
        return None;
    }
    run_single_flight_until(&PANEL_OVERLAY_FLIGHT, deadline, overlay_fence_key, || {
        read_list(false).map(|parsed| Arc::from(parsed.into_boxed_slice()))
    })
    .flatten()
}

/// Like [`on_screen_descriptions`], returning `None` when
/// `CGWindowListCopyWindowInfo` returned null so callers that gate AX scans on
/// WindowServer visibility fail closed instead of treating a null reply as an
/// empty window list.
pub(crate) fn on_screen_descriptions_checked() -> Option<Arc<[WindowDescription]>> {
    read_list(true).map(|parsed| Arc::from(parsed.into_boxed_slice()))
}

/// Every on-screen window, front to back.
pub(crate) fn on_screen_descriptions() -> Vec<WindowDescription> {
    read_list(true).unwrap_or_default()
}

/// Every window, off screen and on other Spaces too.
pub(crate) fn all_descriptions() -> Vec<WindowDescription> {
    read_list(false).unwrap_or_default()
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
    let is_it = |window: &WindowDescription| window.window_id == window_id;
    let window = read_ids([window_id])?.into_iter().find(is_it)?;
    (window.layer >= 0 || all_descriptions().iter().any(is_it)).then_some(window)
}

/// `kCGModalPanelWindowLevel`: the layer of an app's alerts, open and save
/// panels and other app-modal dialogs.
pub(crate) const MODAL_PANEL_LAYER: i32 = 8;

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
    let seen = desktop().snapshot();
    let described = read_list(on_screen_only);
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
    let described = read_list(false).unwrap_or_default();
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

fn has_listed_on_screen_window(windows: &[WindowDescription], pid: i32) -> bool {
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
    menu_window_ids(pid).map(|ids| ids.iter().filter(|id| !before.contains(id)).count())
}

/// `Some(true)` once no menu window of `pid` outside `before` is on screen
/// (within 400 ms), `Some(false)` when one still is, `None` when
/// that could not be read.
pub(crate) fn wait_for_new_menus_closed(pid: i32, before: &[u32]) -> Option<bool> {
    poll_until_no_menu(|| new_menu_windows(pid, before), Duration::from_millis(400))
}

fn poll_until_no_menu(
    mut open_menus: impl FnMut() -> Option<usize>,
    timeout: Duration,
) -> Option<bool> {
    let poll = Duration::from_millis(40);
    let deadline = Instant::now() + timeout;
    desktop()
        .poll(deadline, poll, || match open_menus() {
            Some(0) => Some(Some(true)),
            Some(_) => None,
            None => Some(None),
        })
        .unwrap_or(Some(false))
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

        assert_eq!(real(&bounds, "X"), 12.5);
        assert_eq!(real(&bounds, "Y"), 0.0);
        assert_eq!(real(&bounds, "Width"), 0.0);
        assert_eq!(real(&bounds, "Height"), 0.0);
        assert_eq!(real(&bounds, "Missing"), 0.0);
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

    #[test]
    fn menu_close_polling_keeps_an_unreadable_window_list_unknown() {
        let timeout = Duration::from_millis(100);
        assert_eq!(poll_until_no_menu(|| Some(0), timeout), Some(true));
        assert_eq!(poll_until_no_menu(|| None, timeout), None);
        assert_eq!(poll_until_no_menu(|| Some(1), timeout), Some(false));
        let mut reads = [Some(1), Some(0)].into_iter();
        assert_eq!(
            poll_until_no_menu(|| reads.next().flatten(), timeout),
            Some(true)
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
    fn single_flight_until_honors_expired_and_waiter_deadlines() {
        let slot: OnScreenFlightSlot<u64, u32> = Mutex::new(None);
        let past = Instant::now() - Duration::from_millis(1);
        assert_eq!(
            run_single_flight_until(
                &slot,
                Some(past),
                || panic!("must not read fence when expired"),
                || panic!("must not fetch when expired"),
            ),
            None
        );

        // Concurrent waiter with tight deadline times out without blocking on slow leader.
        let slot = Arc::new(Mutex::new(None));
        let (entered_tx, entered_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let leader_slot = Arc::clone(&slot);
        let leader = std::thread::spawn(move || {
            run_single_flight_until(
                &leader_slot,
                None,
                || 1u64,
                || {
                    entered_tx.send(()).unwrap();
                    release_rx.recv().unwrap();
                    42u32
                },
            )
        });
        entered_rx.recv().unwrap();
        let timed_out = run_single_flight_until(
            &slot,
            Some(Instant::now() + Duration::from_millis(10)),
            || 1u64,
            || panic!("waiter must join leader instead of running fetch"),
        );
        assert_eq!(timed_out, None);
        release_tx.send(()).unwrap();
        assert_eq!(leader.join().unwrap(), Some(42));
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
}
