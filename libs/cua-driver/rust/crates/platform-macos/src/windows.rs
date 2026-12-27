// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Windows as WindowServer describes them.
//!
//! WindowServer is the only record: every function here asks it and keeps
//! nothing. A caller that needs several answers about one moment holds the
//! list it read ([`OnScreenWindows`], [`ActionWindowSnapshot`]) for as long as
//! the call runs.

use cua_driver_contract::WindowKind;
use cua_driver_core::desktop_state::Window;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowBounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

/// Whether a window can receive a screen-point click at a point of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Cover {
    /// On screen, holds the point, and no other interactive window covers it.
    Uncovered,
    /// This other window, not the driver's, is in front and would receive the
    /// click (or pass-through could not be confirmed).
    Covered(Window),
    /// The target is not on screen.
    TargetMissing,
    /// The target is on screen, but does not hold the point.
    PointOutsideTarget,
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
#[derive(Default)]
pub(crate) struct WindowEnumeration {
    /// The windows the caller asked for.
    pub(crate) windows: Vec<WindowInfo>,
    pub(crate) current_space_id: Option<u64>,
    /// Everything the same read listed, before any filter: on-screen windows
    /// only when the caller asked for those.
    pub(crate) descriptions: Vec<WindowDescription>,
    pub(crate) on_screen_only: bool,
}

// Names as in the Apple headers.
#[allow(non_upper_case_globals)]
const kCGWindowListExcludeDesktopElements: u32 = 16;
#[allow(non_upper_case_globals)]
const kCGWindowListOptionOnScreenOnly: u32 = 1;
#[allow(non_upper_case_globals)]
const kCGNullWindowID: u32 = 0;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGWindowListCopyWindowInfo(
        option: u32,
        relativeToWindow: u32,
    ) -> core_foundation::array::CFArrayRef;
    fn CGWindowListCreateDescriptionFromArray(
        windowArray: core_foundation::array::CFArrayRef,
    ) -> core_foundation::array::CFArrayRef;
}

/// The windows with these ids, in one WindowServer lookup. `None` when the
/// lookup itself fails.
///
/// It answers for every live window: off screen, minimized, on another Space
/// or covered alike. Only a destroyed window is missing.
fn describe_ids(ids: &[u32]) -> Option<Vec<WindowDescription>> {
    use core_foundation::{
        array::{CFArray, CFArrayCreate, CFIndex},
        base::{kCFAllocatorDefault, CFTypeRef, TCFType},
    };
    use std::os::raw::c_void;

    // A CGWindowID array holds the ids themselves, not CFNumbers.
    let mut ids: Vec<*const c_void> = ids
        .iter()
        .filter(|&&id| id != kCGNullWindowID)
        .map(|&id| id as usize as *const c_void)
        .collect();
    if ids.is_empty() {
        return Some(Vec::new());
    }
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
    let listed = unsafe { CGWindowListCreateDescriptionFromArray(request.as_concrete_TypeRef()) };
    if listed.is_null() {
        return None;
    }
    let listed: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(listed as _) };
    Some(
        listed
            .iter()
            .filter_map(|item| parse_description(*item))
            .collect(),
    )
}

/// Which of `ids` WindowServer still has. `None` when the lookup fails.
pub(crate) fn windows_present_in_window_server(ids: &[u32]) -> Option<HashSet<u32>> {
    let described = describe_ids(ids)?;
    let present = described.iter().map(|window| window.window_id);
    Some(present.filter(|id| ids.contains(id)).collect())
}

/// `window_id` as the window list would show it, without describing every
/// window in the session (over a thousand on a busy desktop).
///
/// Desktop elements (wallpaper, desktop icons and the layers around them) all
/// sit far below the normal window level, so a window below it is checked
/// against the list to apply the same exclusion.
pub(crate) fn describe_window(window_id: u32) -> Option<WindowDescription> {
    let window = describe_ids(&[window_id])?
        .into_iter()
        .find(|window| window.window_id == window_id)?;
    let listed = window.layer >= 0
        || all_descriptions()
            .iter()
            .any(|listed| listed.window_id == window_id);
    listed.then_some(window)
}

/// Every window outside the desktop, front to back, or only those on screen.
/// `None` when the list could not be read.
fn descriptions(on_screen_only: bool) -> Option<Vec<WindowDescription>> {
    use core_foundation::{
        array::CFArray,
        base::{CFTypeRef, TCFType},
    };
    let options = kCGWindowListExcludeDesktopElements
        | if on_screen_only {
            kCGWindowListOptionOnScreenOnly
        } else {
            0
        };
    let listed = unsafe { CGWindowListCopyWindowInfo(options, kCGNullWindowID) };
    if listed.is_null() {
        return None;
    }
    let listed: CFArray<CFTypeRef> = unsafe { CFArray::wrap_under_create_rule(listed as _) };
    Some(
        listed
            .iter()
            .filter_map(|item| parse_description(*item))
            .collect(),
    )
}

fn all_descriptions() -> Vec<WindowDescription> {
    descriptions(false).unwrap_or_default()
}

/// Every on-screen window, front to back.
pub(crate) fn on_screen_descriptions() -> Vec<WindowDescription> {
    descriptions(true).unwrap_or_default()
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

/// Which windows to list and how much to say about them. Space membership and
/// stacking order each cost further WindowServer calls.
#[derive(Clone, Copy)]
struct Query {
    layers: LayerFilter,
    pid: Option<i32>,
    on_screen_only: bool,
    spaces: bool,
    z_order: bool,
}

impl Query {
    const fn new(layers: LayerFilter, pid: Option<i32>) -> Self {
        Self {
            layers,
            pid,
            on_screen_only: false,
            spaces: false,
            z_order: false,
        }
    }

    const fn on_screen(mut self, only: bool) -> Self {
        self.on_screen_only = only;
        self
    }

    const fn with_spaces(mut self) -> Self {
        self.spaces = true;
        self
    }

    const fn with_z_order(mut self) -> Self {
        self.z_order = true;
        self
    }

    fn read(self) -> WindowEnumeration {
        let space_query = self
            .spaces
            .then(crate::input::skylight::SpaceQuery::new)
            .flatten();
        let mut found = WindowEnumeration {
            current_space_id: space_query
                .as_ref()
                .and_then(|query| query.current_space_id()),
            on_screen_only: self.on_screen_only,
            ..Default::default()
        };
        let desktop = cua_driver_core::desktop_state::desktop().snapshot();
        let Some(listed) = descriptions(self.on_screen_only) else {
            return found;
        };
        if desktop.connected {
            let shown = listed.iter().filter(|w| w.layer == 0 && w.is_on_screen);
            let shown = shown.map(|w| w.window_id);
            crate::window_change_detector::record_known_windows_if_unchanged(
                desktop.windows_epoch,
                &shown
                    .filter(|&id| !crate::cursor::overlay::is_overlay_window(id))
                    .collect(),
            );
        }
        found.windows = listed
            .iter()
            .filter(|w| self.layers.admits(w) && self.pid.is_none_or(|pid| pid == w.pid))
            .cloned()
            .map(window_info_from_description)
            .collect();
        found.descriptions = listed;
        if self.z_order {
            // The list of all windows does not follow a raise (#3471); the
            // on-screen one does.
            let shown = found.windows.iter().filter(|w| w.is_on_screen);
            let front_to_back: Vec<u32> = if !self.on_screen_only && shown.clone().count() > 1 {
                let live = on_screen_descriptions();
                live.iter().map(|w| w.window_id).collect()
            } else {
                shown.map(|w| w.window_id).collect()
            };
            apply_live_z_order(&mut found.windows, &front_to_back);
            normalize_z_indices(&mut found.windows);
        }
        if let Some(query) = &space_query {
            let sole_space = query.sole_space_id();
            for window in &mut found.windows {
                let (space_ids, current) = match sole_space {
                    Some(space) if window.is_on_screen => (Some(vec![space]), Some(space)),
                    _ => query.membership(window.window_id),
                };
                window.on_current_space = window_on_current_space(space_ids.as_deref(), current);
                window.current_space_id = current;
                window.space_ids = space_ids;
            }
        }
        found
    }
}

/// The layer-0 windows of every app, off screen too.
pub(crate) fn all_windows_without_spaces() -> Vec<WindowInfo> {
    Query::new(LayerFilter::ZeroOnly, None).read().windows
}

/// The layer-0 windows of `pid`, off screen too.
pub(crate) fn pid_layer0_windows_without_spaces(pid: i32) -> Vec<WindowInfo> {
    Query::new(LayerFilter::ZeroOnly, Some(pid)).read().windows
}

pub(crate) fn pid_layer0_windows_with_space_snapshot(pid: i32) -> WindowEnumeration {
    Query::new(LayerFilter::ZeroOnly, Some(pid))
        .with_spaces()
        .read()
}

/// The layer-0 windows on screen, front to back.
pub(crate) fn visible_windows_without_spaces() -> Vec<WindowInfo> {
    Query::new(LayerFilter::ZeroOnly, None)
        .on_screen(true)
        .with_z_order()
        .read()
        .windows
}

/// The windows `list_windows` reports for a pid: every layer.
pub(crate) fn pid_windows_with_space_snapshot(pid: i32, on_screen_only: bool) -> WindowEnumeration {
    Query::new(LayerFilter::AnyLayer, Some(pid))
        .on_screen(on_screen_only)
        .with_spaces()
        .with_z_order()
        .read()
}

/// The windows `list_windows` reports without a pid: normal windows and
/// modal panels.
pub(crate) fn listed_windows_with_space_snapshot(on_screen_only: bool) -> WindowEnumeration {
    Query::new(LayerFilter::ZeroAndModalPanels, None)
        .on_screen(on_screen_only)
        .with_spaces()
        .with_z_order()
        .read()
}

/// On-screen windows of `pid` on every layer. Cheap enough to poll during a
/// gesture (the drag tool watches for a drag-image window).
pub(crate) fn pid_on_screen_windows_any_layer(pid: i32) -> Vec<WindowInfo> {
    Query::new(LayerFilter::AnyLayer, Some(pid))
        .on_screen(true)
        .with_z_order()
        .read()
        .windows
}

/// Whether `pid` has a window that `list_windows({"on_screen_only": true})`
/// would list and that is larger than 1×1 pt.
pub(crate) fn pid_has_on_screen_window(pid: i32) -> bool {
    on_screen_descriptions().iter().any(|window| {
        window.pid == pid
            && window.is_on_screen
            && LayerFilter::ZeroAndModalPanels.admits(window)
            && window.bounds.width > 1.0
            && window.bounds.height > 1.0
    })
}

pub(crate) fn prefer_layer0(windows: &mut Vec<WindowInfo>) {
    if windows.iter().any(|w| w.layer == 0) {
        windows.retain(|w| w.layer == 0);
    }
}

/// Frontmost on-screen layer-0 window of `pid` in a front-to-back list.
pub(crate) fn frontmost_visible_layer0_window_id(
    windows: &[WindowDescription],
    pid: i32,
) -> Option<u32> {
    windows
        .iter()
        .find(|w| w.pid == pid && w.layer == 0 && w.is_on_screen)
        .map(|w| w.window_id)
}

/// The popup or menu of `pid` drawn over `target` at screen point `(x, y)`,
/// if one is. `windows` is the on-screen list, front to back.
///
/// A background pointer event is routed to `target` by window number, so it
/// lands on `target` even where another window covers the point. For another
/// app's window, or a titled sibling window, that is the point of background
/// input. A popup or menu of the same app is different: the user sees it on
/// top (Chrome's omnibox dropdown, a context menu), and the click goes to the
/// window underneath it instead (issue #4242). Such a surface is untitled or
/// above the normal window layer.
pub(crate) fn same_app_surface_over_in(
    windows: &[WindowDescription],
    pid: i32,
    target: u32,
    x: f64,
    y: f64,
) -> Option<WindowDescription> {
    let popup = move |window: &WindowDescription| popup_candidate_at(window, pid, x, y);
    let at = windows.iter().position(|w| w.window_id == target)?;
    let front = windows[..at].iter().find(|w| popup(w))?.clone();
    receives_hit(
        windows,
        target,
        front,
        popup,
        || appkit_hit(windows, target, x, y, popup),
        |below| crate::input::skylight::window_at_point_below(x, y, below),
    )
}

/// Whether `target` is uncovered at screen point `(x, y)`.
///
/// Considers visible, non-driver windows in front of `target` on every layer
/// (floating palettes, modal panels, alerts, popup menus) and hit-tests them
/// to ignore click-through surfaces such as screen dimmers. Fails closed when
/// `target` is missing, `(x, y)` is outside it, or the hit test cannot confirm
/// that the click passes through.
pub(crate) fn window_covering(target: u32, x: f64, y: f64) -> Cover {
    let windows = on_screen_descriptions();
    let own_pid = std::process::id() as i32;
    covering_in(
        &windows,
        target,
        (x, y),
        own_pid,
        || {
            appkit_hit(&windows, target, x, y, move |window| {
                is_visible_other_window(window, own_pid)
            })
        },
        |below| crate::input::skylight::window_at_point_below(x, y, below),
    )
}

fn covering_in(
    windows: &[WindowDescription],
    target: u32,
    (x, y): (f64, f64),
    own_pid: i32,
    appkit: impl FnOnce() -> Option<Option<WindowDescription>>,
    skylight: impl FnMut(u32) -> Option<u32>,
) -> Cover {
    let Some(at) = windows
        .iter()
        .position(|window| window.window_id == target && window.is_on_screen)
    else {
        return Cover::TargetMissing;
    };
    if !bounds_contain_point(&windows[at].bounds, x, y) {
        return Cover::PointOutsideTarget;
    }
    let other = |window: &WindowDescription| is_visible_other_window(window, own_pid);
    let front = windows[..at]
        .iter()
        .find(|window| other(window) && bounds_contain_point(&window.bounds, x, y))
        .cloned();
    match front.and_then(|front| receives_hit(windows, target, front, other, appkit, skylight)) {
        Some(cover) => Cover::Covered(Window {
            pid: cover.pid as u32,
            id: u64::from(cover.window_id),
        }),
        None => Cover::Uncovered,
    }
}

/// The window over `target` that a click would reach. `front` is what the
/// geometry says; it stands whenever the hit test cannot show that the click
/// passes through it.
///
/// AppKit's public hit test runs where it can (`Some`); SkyLight's needs no
/// main thread.
fn receives_hit(
    windows: &[WindowDescription],
    target: u32,
    front: WindowDescription,
    matches: impl Fn(&WindowDescription) -> bool,
    appkit: impl FnOnce() -> Option<Option<WindowDescription>>,
    skylight: impl FnMut(u32) -> Option<u32>,
) -> Option<WindowDescription> {
    let hit = match appkit() {
        Some(hit) => hit,
        None => first_hit(windows, target, matches, skylight).cloned(),
    }
    .unwrap_or(front);
    (hit.window_id != target).then_some(hit)
}

/// Walk mouse hits down the snapshot's z-order to `target` or a window that
/// `matches`.
fn first_hit(
    windows: &[WindowDescription],
    target: u32,
    matches: impl Fn(&WindowDescription) -> bool,
    mut hit_below: impl FnMut(u32) -> Option<u32>,
) -> Option<&WindowDescription> {
    let at = windows
        .iter()
        .position(|window| window.window_id == target)?;
    let mut remaining = windows[..=at].iter();
    let mut below = kCGNullWindowID;
    loop {
        let hit = hit_below(below)?;
        let window = remaining.find(|window| window.window_id == hit)?;
        if hit == target || matches(window) {
            return Some(window);
        }
        below = hit;
    }
}

/// AppKit's `windowNumberAtPoint:belowWindowWithWindowNumber:`. `None` when it
/// could not run: it needs `NSApp` and a pumped main thread. Without a graphic
/// session no hit test can answer, which is `Some(None)`.
fn appkit_hit(
    windows: &[WindowDescription],
    target: u32,
    x: f64,
    y: f64,
    matches: impl Fn(&WindowDescription) -> bool + Send + 'static,
) -> Option<Option<WindowDescription>> {
    use objc2_foundation::MainThreadMarker;
    if !crate::session::has_graphic_access() {
        return Some(None);
    }
    if !crate::ax::main_thread::can_run_appkit_on_main_thread() {
        return None;
    }
    if let Some(mtm) = MainThreadMarker::new() {
        return Some(appkit_hit_on_main(windows, target, x, y, mtm, &matches));
    }
    let Some(at) = windows.iter().position(|window| window.window_id == target) else {
        return Some(None);
    };
    let snapshot = windows[..=at].to_vec();
    // The selector runs in the driver process, whoever owns the hit window.
    crate::ax::main_thread::run_ax_mutation(
        std::process::id() as i32,
        Duration::from_millis(100),
        move || {
            let mtm = MainThreadMarker::new()?;
            appkit_hit_on_main(&snapshot, target, x, y, mtm, &matches)
        },
    )
    .ok()
}

fn appkit_hit_on_main(
    windows: &[WindowDescription],
    target: u32,
    x: f64,
    y: f64,
    mtm: objc2_foundation::MainThreadMarker,
    matches: impl Fn(&WindowDescription) -> bool,
) -> Option<WindowDescription> {
    use core_graphics::display::CGDisplay;
    use objc2_app_kit::NSWindow;
    use objc2_foundation::NSPoint;

    let height = CGDisplay::main().bounds().size.height;
    if !height.is_finite() || height <= 0.0 {
        return None;
    }
    // Both coordinate spaces use global points, with opposite y axes.
    let point = NSPoint::new(x, height - y);
    first_hit(windows, target, matches, |below| {
        // SAFETY: the marker proves this runs on the AppKit main thread.
        let number = unsafe {
            NSWindow::windowNumberAtPoint_belowWindowWithWindowNumber(point, below as isize, mtm)
        };
        u32::try_from(number)
            .ok()
            .filter(|&id| id != kCGNullWindowID)
    })
    .cloned()
}

fn popup_candidate_at(window: &WindowDescription, pid: i32, x: f64, y: f64) -> bool {
    let b = &window.bounds;
    window.pid == pid
        && window.is_on_screen
        && window.alpha > 0.0
        && (window.layer != 0 || window.title.trim().is_empty())
        && b.width >= 2.0
        && b.height >= 2.0
        && x >= b.x
        && x < b.x + b.width
        && y >= b.y
        && y < b.y + b.height
}

fn bounds_contain_point(bounds: &WindowBounds, x: f64, y: f64) -> bool {
    x.is_finite()
        && y.is_finite()
        && x >= bounds.x
        && x < bounds.x + bounds.width
        && y >= bounds.y
        && y < bounds.y + bounds.height
}

fn is_visible_other_window(window: &WindowDescription, own_pid: i32) -> bool {
    window.pid != own_pid && window.is_on_screen && window.alpha > 0.0
}

/// The on-screen window list of one tool call, read once on first use.
///
/// Consecutive checks before an action share it. It is never kept across
/// calls, nor reused after a sleep, an activation or a dispatch.
#[derive(Clone, Default)]
pub(crate) struct OnScreenWindows {
    windows: Option<Arc<[WindowDescription]>>,
    /// `(windows_epoch, epoch)` of the desktop just before the read.
    captured_at: Option<(u64, u64)>,
}

impl OnScreenWindows {
    #[cfg(test)]
    pub(crate) fn from_captured(windows: Vec<WindowDescription>, captured_at: (u64, u64)) -> Self {
        Self {
            windows: Some(windows.into()),
            captured_at: Some(captured_at),
        }
    }

    /// The list if it was read already.
    pub(crate) fn as_deref(&self) -> Option<&[WindowDescription]> {
        self.windows.as_deref()
    }

    pub(crate) fn get_or_capture_with(
        &mut self,
        capture: impl FnOnce() -> Vec<WindowDescription>,
    ) -> &[WindowDescription] {
        self.windows.get_or_insert_with(|| capture().into())
    }

    pub(crate) fn get_or_capture(&mut self) -> &[WindowDescription] {
        if self.windows.is_none() {
            let desktop = cua_driver_core::desktop_state::desktop().snapshot();
            self.captured_at = Some((desktop.windows_epoch, desktop.epoch));
        }
        self.get_or_capture_with(on_screen_descriptions)
    }

    /// Drop a list that was read at another desktop epoch.
    pub(crate) fn clear_if_stale(&mut self, current: (u64, u64)) {
        if self.captured_at != Some(current) {
            self.clear();
        }
    }

    pub(crate) fn clear(&mut self) {
        *self = Self::default();
    }
}

/// When an `AXFocusedUIElement` read is still valid: the same attached
/// observer, and no focus notice since.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct FocusedElementStamp {
    pub(crate) pid: u32,
    pub(crate) observer_generation: u64,
    pub(crate) epoch: u64,
    pub(crate) focus_epoch: u64,
}

impl FocusedElementStamp {
    pub(crate) fn matches(
        self,
        pid: i32,
        connected: bool,
        epoch: u64,
        observer_state: Option<(u64, u64)>,
    ) -> bool {
        connected
            && u32::try_from(pid).ok() == Some(self.pid)
            && self.epoch == epoch
            && observer_state == Some((self.observer_generation, self.focus_epoch))
    }

    fn holds(self, pid: i32) -> bool {
        let desktop = cua_driver_core::desktop_state::desktop().snapshot();
        let observer = u32::try_from(pid)
            .ok()
            .and_then(crate::events::active_focused_element_observer_state);
        self.matches(pid, desktop.connected, desktop.epoch, observer)
    }
}

/// What one tool call already read about the desktop, for the consecutive
/// checks before its dispatch. The call owns it and drops it on return; a step
/// that sleeps or changes the desktop clears it.
#[derive(Clone, Default)]
pub(crate) struct ActionWindowSnapshot {
    described: Option<WindowDescription>,
    front_process: Option<Option<i32>>,
    on_screen: OnScreenWindows,
    /// With the desktop epoch it was read at.
    focused_window: Option<(crate::ax::exact_target::AxWindowId, u64)>,
    /// `(window_id, element in that window, window of the element, stamp)`.
    focused_element: Option<(
        u32,
        Option<crate::ax::bindings::Ax>,
        Option<u32>,
        FocusedElementStamp,
    )>,
}

impl ActionWindowSnapshot {
    pub(crate) fn seed_window_description(&mut self, description: WindowDescription) {
        self.described = Some(description);
    }

    /// `window_id` as this call already saw it.
    pub(crate) fn cached_window_description(&self, window_id: u32) -> Option<&WindowDescription> {
        let listed = self.on_screen.as_deref().unwrap_or_default().iter();
        self.described
            .iter()
            .chain(listed.filter(|w| w.layer >= 0))
            .find(|w| w.window_id == window_id)
    }

    /// The frontmost pid if this call read it already, even as "none".
    pub(crate) fn cached_front_process_pid(&self) -> Option<Option<i32>> {
        self.front_process
    }

    /// The app to give the front back to after a background action.
    pub(crate) fn prior_front(&mut self) -> Option<i32> {
        cua_driver_core::desktop_state::DesktopMode::prior(|| {
            *self
                .front_process
                .get_or_insert_with(crate::apps::frontmost_pid)
        })
    }

    pub(crate) fn seed_on_screen(&mut self, on_screen: OnScreenWindows) {
        self.on_screen = on_screen;
    }

    pub(crate) fn invalidate_on_screen_if_epoch_changed(&mut self) {
        let desktop = cua_driver_core::desktop_state::desktop().snapshot();
        self.on_screen
            .clear_if_stale((desktop.windows_epoch, desktop.epoch));
    }

    pub(crate) fn seed_focused_window(
        &mut self,
        focused: Option<crate::ax::exact_target::AxWindowId>,
        epoch: u64,
    ) {
        self.focused_window = focused.map(|window| (window, epoch));
    }

    /// The target app's `AXFocusedWindow`, unless anything happened on the
    /// desktop since it was read.
    pub(crate) fn cached_focused_window(&self) -> Option<crate::ax::exact_target::AxWindowId> {
        self.cached_focused_window_with_epoch()
            .map(|(window, _)| window)
    }

    /// [`Self::cached_focused_window`] with its epoch, to check again after a
    /// thread hop.
    pub(crate) fn cached_focused_window_with_epoch(
        &self,
    ) -> Option<(crate::ax::exact_target::AxWindowId, u64)> {
        let desktop = cua_driver_core::desktop_state::desktop().snapshot();
        self.focused_window
            .filter(|&(_, epoch)| desktop.connected && desktop.epoch == epoch)
    }

    pub(crate) fn seed_focused_element(
        &mut self,
        window_id: u32,
        in_target_window: Option<crate::ax::bindings::Ax>,
        element_window: Option<u32>,
        stamp: FocusedElementStamp,
    ) {
        self.focused_element = Some((window_id, in_target_window, element_window, stamp));
    }

    /// The window of the focused element, while the read for `window_id` holds.
    pub(crate) fn cached_focused_element_window_with_stamp(
        &self,
        pid: i32,
        window_id: u32,
    ) -> Option<(Option<u32>, FocusedElementStamp)> {
        let (read_for, _, window, stamp) = self.focused_element.as_ref()?;
        (*read_for == window_id && stamp.holds(pid)).then_some((*window, *stamp))
    }

    /// The focused element in `window_id`, while the read for it holds.
    pub(crate) fn cached_focused_element_in_window_with_stamp(
        &self,
        pid: i32,
        window_id: u32,
    ) -> Option<(Option<crate::ax::bindings::Ax>, FocusedElementStamp)> {
        let (read_for, element, _, stamp) = self.focused_element.as_ref()?;
        (*read_for == window_id && stamp.holds(pid)).then(|| (element.clone(), *stamp))
    }

    pub(crate) fn on_screen(&self) -> &OnScreenWindows {
        &self.on_screen
    }

    pub(crate) fn on_screen_mut(&mut self) -> &mut OnScreenWindows {
        &mut self.on_screen
    }

    /// After a key-window prime or an activation: focus and stacking changed,
    /// the target's geometry did not.
    pub(crate) fn clear_focus_after_scope_mutation(&mut self) {
        let described = self.described.take();
        *self = Self {
            described,
            ..Self::default()
        };
    }

    /// After a step that slept or changed the desktop.
    pub(crate) fn invalidate_after_mutation(&mut self) {
        *self = Self::default();
    }
}

/// AppKit's theme-widget XPC service. While something holds a window-sharing
/// capture on an app, macOS attaches a small indicator window to that app,
/// and this service draws the indicator's only control in its own window on
/// top of it.
const THEME_WIDGET_SERVICE_PATH: &str = "/System/Library/Frameworks/AppKit.framework/Versions/C/XPCServices/ThemeWidgetControlViewService.xpc/Contents/MacOS/ThemeWidgetControlViewService";

/// The size class of the window-sharing indicator, in points (66 x 20
/// measured on macOS 26). The theme-widget service also hosts controls
/// inside full-size app windows, which this keeps unclassified.
const INDICATOR_WIDTH: std::ops::RangeInclusive<f64> = 32.0..=200.0;
const INDICATOR_HEIGHT: std::ops::RangeInclusive<f64> = 12.0..=40.0;

/// Ids of the window-sharing indicators, on screen or retained off screen
/// (issue #3909).
///
/// WindowServer describes an indicator exactly like an ordinary layer-0
/// window owned by the captured app. What sets it apart: it is
/// indicator-sized, and a window of AppKit's theme-widget service lies inside
/// its bounds. The service's window belongs to another process, so `windows`
/// must be unfiltered.
pub(crate) fn window_sharing_indicator_ids_in(windows: &[WindowDescription]) -> HashSet<u32> {
    sharing_indicators_in(windows, is_theme_widget_service)
}

/// [`window_sharing_indicator_ids_in`] over every window there is.
pub(crate) fn window_sharing_indicator_ids() -> HashSet<u32> {
    if !any_user_process(is_theme_widget_service) {
        return HashSet::new();
    }
    window_sharing_indicator_ids_in(&all_descriptions())
}

fn is_theme_widget_service(pid: i32) -> bool {
    executable_for_pid(pid).as_deref() == Some(THEME_WIDGET_SERVICE_PATH)
}

fn sharing_indicators_in(
    windows: &[WindowDescription],
    mut is_theme_widget_service: impl FnMut(i32) -> bool,
) -> HashSet<u32> {
    let mut service_pids = HashMap::new();
    windows
        .iter()
        .filter(|host| indicator_shaped(host.layer, &host.bounds))
        .filter(|host| {
            windows.iter().any(|widget| {
                widget.pid != host.pid
                    && widget.window_id != host.window_id
                    && contains(&host.bounds, &widget.bounds)
                    && *service_pids
                        .entry(widget.pid)
                        .or_insert_with(|| is_theme_widget_service(widget.pid))
            })
        })
        .map(|host| host.window_id)
        .collect()
}

pub(crate) fn is_indicator_shaped(window: &WindowInfo) -> bool {
    indicator_shaped(window.layer, &window.bounds)
}

pub(crate) fn is_description_indicator_shaped(window: &WindowDescription) -> bool {
    indicator_shaped(window.layer, &window.bounds)
}

fn indicator_shaped(layer: i32, bounds: &WindowBounds) -> bool {
    layer == 0
        && INDICATOR_WIDTH.contains(&bounds.width)
        && INDICATOR_HEIGHT.contains(&bounds.height)
}

fn contains(outer: &WindowBounds, inner: &WindowBounds) -> bool {
    inner.x >= outer.x
        && inner.y >= outer.y
        && inner.x + inner.width <= outer.x + outer.width
        && inner.y + inner.height <= outer.y + outer.height
}

/// The executable path of `pid`, as `proc_pidpath` reports it.
pub(crate) fn executable_for_pid(pid: i32) -> Option<String> {
    let mut buffer = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    let len = unsafe { libc::proc_pidpath(pid, buffer.as_mut_ptr().cast(), buffer.len() as u32) };
    if len <= 0 {
        return None;
    }
    buffer.truncate(len as usize);
    String::from_utf8(buffer).ok()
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

/// Parse one CGWindowList description dictionary.
fn parse_description(item: core_foundation::base::CFTypeRef) -> Option<WindowDescription> {
    use core_foundation::{
        base::{CFGetTypeID, TCFType},
        boolean::CFBoolean,
        dictionary::CFDictionary,
        number::CFNumber,
        string::CFString,
    };
    use std::os::raw::c_void;

    // Each item should be a CFDictionary.
    let dict_type = CFDictionary::<*const c_void, *const c_void>::type_id();
    if unsafe { CFGetTypeID(item) } != dict_type {
        return None;
    }

    let dict: CFDictionary<*const c_void, *const c_void> =
        unsafe { CFDictionary::wrap_under_get_rule(item as _) };

    // Helper: get number from dict by key string.
    let get_num = |key: &str| -> i64 {
        let k = CFString::new(key);
        dict.find(k.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFNumber::type_id() {
                    CFNumber::wrap_under_get_rule(v as _).to_i64()
                } else {
                    None
                }
            })
            .unwrap_or(0)
    };

    let get_str = |key: &str| -> String {
        let k = CFString::new(key);
        dict.find(k.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFString::type_id() {
                    Some(crate::ax::bindings::lossy_string(
                        &CFString::wrap_under_get_rule(v as _),
                    ))
                } else {
                    None
                }
            })
            .unwrap_or_default()
    };

    let get_bool = |key: &str| -> bool {
        let k = CFString::new(key);
        dict.find(k.as_concrete_TypeRef() as *const c_void)
            .map(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFBoolean::type_id() {
                    bool::from(CFBoolean::wrap_under_get_rule(v as _))
                } else {
                    false
                }
            })
            .unwrap_or(false)
    };

    let window_id = get_num("kCGWindowNumber") as u32;
    let pid = get_num("kCGWindowOwnerPID") as i32;
    let app_name = get_str("kCGWindowOwnerName");
    let title = get_str("kCGWindowName");
    let layer = get_num("kCGWindowLayer") as i32;
    let is_on_screen = get_bool("kCGWindowIsOnscreen");
    let alpha = get_bounds_num(&dict, "kCGWindowAlpha");

    // Parse bounds dict.
    let bounds = {
        let bk = CFString::new("kCGWindowBounds");
        dict.find(bk.as_concrete_TypeRef() as *const c_void)
            .and_then(|v| unsafe {
                let v = *v;
                if CFGetTypeID(v) == CFDictionary::<*const c_void, *const c_void>::type_id() {
                    let bd: CFDictionary<*const c_void, *const c_void> =
                        CFDictionary::wrap_under_get_rule(v as _);
                    let x = get_bounds_num(&bd, "X");
                    let y = get_bounds_num(&bd, "Y");
                    let w = get_bounds_num(&bd, "Width");
                    let h = get_bounds_num(&bd, "Height");
                    Some(WindowBounds {
                        x,
                        y,
                        width: w,
                        height: h,
                    })
                } else {
                    None
                }
            })
            .unwrap_or(WindowBounds {
                x: 0.,
                y: 0.,
                width: 0.,
                height: 0.,
            })
    };

    Some(WindowDescription {
        window_id,
        pid,
        app_name,
        title,
        bounds,
        layer,
        is_on_screen,
        alpha,
    })
}

/// Rank windows by their place in the live on-screen order. A window missing
/// from it is off-screen, so its stacking is unknown and `z_index` is null.
fn apply_live_z_order(windows: &mut [WindowInfo], on_screen_front_to_back: &[u32]) {
    let total = on_screen_front_to_back.len();
    let positions: HashMap<u32, usize> = on_screen_front_to_back
        .iter()
        .enumerate()
        .map(|(position, &window_id)| (window_id, position))
        .collect();
    for window in windows {
        window.z_index = positions.get(&window.window_id).map(|&position| {
            cua_driver_core::window_target::z_index_from_front_to_back(total, position)
        });
    }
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
        windows[slot].z_index = Some(cua_driver_core::window_target::z_index_from_front_to_back(
            total, position,
        ));
    }
}

fn window_on_current_space(
    space_ids: Option<&[u64]>,
    current_space_id: Option<u64>,
) -> Option<bool> {
    Some(space_ids?.contains(&current_space_id?))
}

fn get_bounds_num(
    dict: &core_foundation::dictionary::CFDictionary<
        *const std::os::raw::c_void,
        *const std::os::raw::c_void,
    >,
    key: &str,
) -> f64 {
    use core_foundation::{
        base::{CFGetTypeID, TCFType},
        number::CFNumber,
        string::CFString,
    };
    use std::os::raw::c_void;

    let k = CFString::new(key);
    dict.find(k.as_concrete_TypeRef() as *const c_void)
        .and_then(|v| unsafe {
            let v = *v;
            if CFGetTypeID(v) == CFNumber::type_id() {
                CFNumber::wrap_under_get_rule(v as _).to_f64()
            } else {
                None
            }
        })
        .filter(|v| v.is_finite())
        .unwrap_or(0.0)
}

fn window_info_from_description(description: WindowDescription) -> WindowInfo {
    let WindowDescription {
        window_id,
        pid,
        app_name,
        title,
        bounds,
        layer,
        is_on_screen,
        ..
    } = description;
    WindowInfo {
        window_id,
        pid,
        app_name,
        title,
        bounds,
        layer,
        z_index: None,
        is_on_screen,
        current_space_id: None,
        on_current_space: None,
        space_ids: None,
        kind: WindowKind::Normal,
    }
}

/// Look up a window by its CGWindowID across every layer.
///
/// `None` only when WindowServer has no record of the id: a closed or made-up
/// window. `z_index` and the Space fields stay `None`.
pub fn window_info_by_id(window_id: u32) -> Option<WindowInfo> {
    describe_window(window_id).map(window_info_from_description)
}

pub fn window_bounds_by_id(window_id: u32) -> Option<WindowBounds> {
    describe_window(window_id).map(|w| w.bounds)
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

/// Whether a layer-0 window sits on the active Space of its display. `None`
/// for other layers and when Space membership is unreadable.
pub(crate) fn on_current_space_for_description(window: &WindowDescription) -> Option<bool> {
    if window.layer != 0 {
        return None;
    }
    let query = crate::input::skylight::SpaceQuery::new()?;
    if window.is_on_screen && query.all_displays_single_space() {
        return Some(true);
    }
    let (space_ids, current) = query.membership(window.window_id);
    window_on_current_space(space_ids.as_deref(), current)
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

/// A window and the Space it is on, as `pid`'s own.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OwnedWindow {
    pub(crate) description: WindowDescription,
    pub(crate) on_current_space: Option<bool>,
}

/// `window_id` if `pid` owns it, or who does.
pub(crate) fn owned_window(pid: i32, window_id: u32) -> Result<OwnedWindow, WindowOwner> {
    owned(
        describe_window(window_id),
        pid,
        on_current_space_for_description,
    )
}

fn owned(
    window: Option<WindowDescription>,
    pid: i32,
    space: impl FnOnce(&WindowDescription) -> Option<bool>,
) -> Result<OwnedWindow, WindowOwner> {
    match window {
        Some(description) if description.pid == pid => Ok(OwnedWindow {
            on_current_space: space(&description),
            description,
        }),
        other => Err(window_owner(other, pid)),
    }
}

unsafe extern "C" {
    fn responsibility_get_pid_responsible_for_pid(pid: libc::pid_t) -> libc::pid_t;
}

/// Chrome can own the frame while AppKit's Open and Save Panel Service
/// draws the field and receives its keys. Match the focused frame only.
///
/// The service's windows are read from the full window list: WindowServer
/// does not report them as on screen even while the panel is showing (seen on
/// a macOS 26.5 guest), so an on-screen-only list never finds them.
pub(crate) fn panel_key_recipient(pid: i32, window: u32) -> Option<i32> {
    if !any_user_process(is_open_save_panel_service) {
        return None;
    }
    panel_key_recipient_in(&all_windows_without_spaces(), pid, window, |candidate| {
        let app = unsafe { responsibility_get_pid_responsible_for_pid(candidate) };
        app == pid && is_open_save_panel_service(candidate)
    })
}

fn path_is_open_save_panel_service(path: &str) -> bool {
    path.starts_with("/System/Library/")
        && path.contains("/com.apple.appkit.xpc.openAndSavePanelService.xpc/")
}

fn is_open_save_panel_service(pid: i32) -> bool {
    executable_for_pid(pid).is_some_and(|path| path_is_open_save_panel_service(&path))
}

/// Whether `matches` holds for a process of this user, or the process list
/// could not be read. Describing every window costs far more, so callers ask
/// first whether the service they look for runs at all.
fn any_user_process(matches: impl Fn(i32) -> bool) -> bool {
    current_user_pids().is_none_or(|pids| pids.into_iter().any(matches))
}

fn current_user_pids() -> Option<Vec<i32>> {
    // `<sys/proc_info.h>`: `#define PROC_UID_ONLY 4`.
    const PROC_UID_ONLY: u32 = 4;
    /// Room for processes that start between the two calls.
    const SLACK: usize = 256;
    extern "C" {
        fn proc_listpids(
            kind: u32,
            typeinfo: u32,
            buffer: *mut std::ffi::c_void,
            buffersize: libc::c_int,
        ) -> libc::c_int;
    }
    let uid = unsafe { libc::geteuid() };
    let needed = unsafe { proc_listpids(PROC_UID_ONLY, uid, std::ptr::null_mut(), 0) };
    let mut pids = vec![0i32; usize::try_from(needed).ok()?.div_ceil(size_of::<i32>()) + SLACK];
    let size = libc::c_int::try_from(size_of_val(pids.as_slice())).ok()?;
    let written = unsafe { proc_listpids(PROC_UID_ONLY, uid, pids.as_mut_ptr().cast(), size) };
    // A full buffer may have dropped processes.
    if written < 0 || written >= size {
        return None;
    }
    pids.truncate(written as usize / size_of::<i32>());
    pids.retain(|&pid| pid > 0);
    Some(pids)
}

/// Whether `window` is an Open or Save panel: owned by AppKit's panel service,
/// or an app's own panel frame, which the service shadows with a window of the
/// same bounds.
pub(crate) fn is_open_save_panel(window: &WindowDescription) -> bool {
    is_open_save_panel_service(window.pid)
        || (any_user_process(is_open_save_panel_service)
            && is_open_save_panel_in(&all_descriptions(), window, is_open_save_panel_service))
}

fn is_open_save_panel_in(
    windows: &[WindowDescription],
    window: &WindowDescription,
    is_panel_service: impl Fn(i32) -> bool,
) -> bool {
    is_panel_service(window.pid)
        || windows.iter().any(|other| {
            other.pid != window.pid && other.bounds == window.bounds && is_panel_service(other.pid)
        })
}

/// Where the keys for a sheet of `pid` really go: the Open and Save Panel
/// Service drawing it over the app's own frame.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct PanelRoute {
    pub(crate) recipient: i32,
    sheet: u32,
}

/// The sheet whose service may take the keys: the app's focused window, when
/// it is the addressed `window` (or none was addressed), and, with
/// `sheet_only`, when it is a sheet of another window. The last check keeps an
/// ordinary window from paying for a window-list read on every key.
fn panel_sheet(
    focused: crate::ax::exact_target::AxWindowId,
    window: Option<u32>,
    sheet_only: bool,
) -> Option<u32> {
    if window.is_some_and(|w| !focused.is(w)) || (sheet_only && focused.own == focused.root) {
        return None;
    }
    Some(focused.own)
}

impl PanelRoute {
    pub(crate) fn find(pid: i32, window: Option<u32>, sheet_only: bool) -> Option<Self> {
        Self::find_with_focused(pid, window, sheet_only, None)
    }

    /// Like [`Self::find`], for a caller that just read `AXFocusedWindow`.
    pub(crate) fn find_with_focused(
        pid: i32,
        window: Option<u32>,
        sheet_only: bool,
        focused: Option<crate::ax::exact_target::AxWindowId>,
    ) -> Option<Self> {
        let focused = focused.or_else(|| crate::ax::bindings::focused_window_id_of_pid(pid))?;
        let sheet = panel_sheet(focused, window, sheet_only)?;
        panel_key_recipient(pid, sheet).map(|recipient| Self { recipient, sheet })
    }

    /// The same sheet is still the app's focused window. Checked before each
    /// key, so a panel that closed mid-send stops the send.
    pub(crate) fn holds(&self, pid: i32, window: Option<u32>) -> bool {
        crate::ax::bindings::focused_window_id_of_pid(pid).is_some_and(|focused| {
            focused.own == self.sheet && window.is_none_or(|w| focused.is(w))
        })
    }
}

fn panel_key_recipient_in(
    windows: &[WindowInfo],
    pid: i32,
    window: u32,
    is_panel_for_app: impl Fn(i32) -> bool,
) -> Option<i32> {
    let host = windows
        .iter()
        .find(|w| w.window_id == window && w.pid == pid)?;
    let mut matches = windows.iter().filter(|w| {
        w.pid != pid && w.layer == host.layer && w.bounds == host.bounds && is_panel_for_app(w.pid)
    });
    let recipient = matches.next()?.pid;
    matches.all(|w| w.pid == recipient).then_some(recipient)
}

/// Select the best window_id for a pid: its frontmost window on screen, else
/// its largest one.
pub fn resolve_main_window_id(pid: i32) -> anyhow::Result<u32> {
    let mut windows = Query::new(LayerFilter::AnyLayer, Some(pid))
        .with_z_order()
        .read()
        .windows;
    prefer_layer0(&mut windows);
    main_window_in(&windows).ok_or_else(|| anyhow::anyhow!("pid {pid} has no windows"))
}

fn main_window_in(windows: &[WindowInfo]) -> Option<u32> {
    let area = |window: &WindowInfo| window.bounds.width * window.bounds.height;
    let on_screen = windows.iter().filter(|w| w.is_on_screen);
    on_screen
        .min_by_key(|window| std::cmp::Reverse(window.z_index))
        .or_else(|| windows.iter().max_by(|a, b| area(a).total_cmp(&area(b))))
        .map(|window| window.window_id)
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
    cua_driver_core::desktop_state::desktop()
        .poll(deadline, poll, || match open_menus() {
            Some(0) => Some(Some(true)),
            Some(_) => None,
            None => Some(None),
        })
        .unwrap_or(Some(false))
}

#[cfg(test)]
#[path = "windows_tests.rs"]
mod tests;
