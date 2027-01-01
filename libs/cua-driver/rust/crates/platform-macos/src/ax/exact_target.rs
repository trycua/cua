// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Fresh exact-target acquisition for background input decisions.
//!
//! Gathers the facts [`cua_driver_core::background_input`] needs about one
//! requested `(pid, CGWindowID)` immediately before a background mutation:
//! WindowServer ownership, fresh `AXWindows` membership (mapped through
//! `_AXUIElementGetWindow`), minimized/hidden state, competing same-pid AX
//! top-level keyboard destinations, and addressed-element ancestry. All reads are
//! bounded and fail closed — an unreadable fact never unlocks a route.

use cua_driver_core::background_input::{
    BackgroundTargetFacts, ElementAncestry, WindowServerOwnership,
};

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::time::{Duration, Instant};

use super::batch::read_window_minimized_and_frame;
use super::bindings::{
    attr_is_absent, ax_get_window_id, ax_get_window_id_checked, bool_of,
    copy_ax_window_union_from_listed_within, copy_ax_windows_or_error, copy_children,
    copy_children_checked, copy_children_limited, copy_element_attr, copy_string_attr, element_of,
    focused_element_of_pid, read_attr, AXError, AXUIElementRef, Ax,
};
use super::enablement::{
    ensure_chromium_ax_enabled_within, ChromiumEnablement, WebContentWaitBudget,
};
use super::responsiveness::{
    apply_messaging_timeout, classify_ipc_error, AxIpcStop, ElementTimeoutReset, RawTimeoutReset,
    AX_MESSAGING_TIMEOUT_SECONDS,
};
use crate::windows::{describe_window, describe_window_coalesced_within, WindowOwner};

/// Shared phase tags recorded while a bounded background gate worker runs so a
/// hard timeout reports an accurate `app_unresponsive` vs `windowserver_busy`
/// refusal.
pub(crate) const GATE_PHASE_INIT: u8 = 0;
pub(crate) const GATE_PHASE_AX: u8 = 1;
pub(crate) const GATE_PHASE_WINDOWSERVER: u8 = 2;
pub(crate) const GATE_PHASE_SESSION_LOCK: u8 = 3;
pub(crate) const GATE_PHASE_PANEL_SERVICE: u8 = 4;

const DEFAULT_SCREEN_LOCK_BOUND: Duration = Duration::from_millis(5_000);
const DEGRADED_SCREEN_LOCK_BOUND: Duration = Duration::from_millis(1_000);
const OPTIONAL_FOCUSED_WINDOW_HEADROOM: Duration = Duration::from_millis(200);
const SHEETS_PROBE_CAP: Duration = Duration::from_millis(300);
const AX_FRAME_MATCH_TOLERANCE_PT: f64 = 0.5;

/// Whether a live AX window frame `[x, y, width, height]` agrees with cached
/// WindowServer `bounds` within `0.5 pt` on all four components.
pub(crate) fn ax_frame_matches_bounds(
    ax_frame: [f64; 4],
    bounds: &crate::windows::WindowBounds,
) -> bool {
    let [ax_x, ax_y, ax_w, ax_h] = ax_frame;
    [
        ax_x,
        ax_y,
        ax_w,
        ax_h,
        bounds.x,
        bounds.y,
        bounds.width,
        bounds.height,
    ]
    .iter()
    .all(|v| v.is_finite())
        && ax_w > 0.0
        && ax_h > 0.0
        && bounds.width > 0.0
        && bounds.height > 0.0
        && (ax_x - bounds.x).abs() <= AX_FRAME_MATCH_TOLERANCE_PT
        && (ax_y - bounds.y).abs() <= AX_FRAME_MATCH_TOLERANCE_PT
        && (ax_w - bounds.width).abs() <= AX_FRAME_MATCH_TOLERANCE_PT
        && (ax_h - bounds.height).abs() <= AX_FRAME_MATCH_TOLERANCE_PT
}

fn set_phase(phase: Option<&AtomicU8>, value: u8) {
    if let Some(phase) = phase {
        phase.store(value, Ordering::Release);
    }
}

fn is_cancelled(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::Acquire))
}

fn cancelled_or_expired(
    cancel: Option<&AtomicBool>,
    deadline: Option<Instant>,
    now: Instant,
) -> bool {
    is_cancelled(cancel) || deadline.is_some_and(|d| now >= d)
}

/// Bounded `AXParent` ascent used when an element does not expose `AXWindow`.
const MAX_ANCESTRY_DEPTH: usize = 40;

/// Bounded sheet chain followed when mapping a sheet to its parent window.
const MAX_SHEET_NESTING: usize = 8;

/// Elements a search of the target window's subtree for a detached menu may
/// visit (see [`in_menu_listed_by_window_within`]).
const MAX_MENU_SEARCH_NODES: usize = 4096;

/// How long the sheet check may look for the element that lists a menu (see
/// [`menu_lister`]).
const MENU_LISTER_BUDGET: Duration = Duration::from_millis(500);

unsafe fn check_and_clamp_element(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<f32, AxIpcStop> {
    if is_cancelled(cancel) {
        return Err(AxIpcStop::Timeout);
    }
    match deadline {
        Some(_) => apply_messaging_timeout(element, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            .ok_or(AxIpcStop::Timeout),
        None => Ok(AX_MESSAGING_TIMEOUT_SECONDS),
    }
}

/// Resolve the CGWindowID of the top-level AX window that owns `element`.
///
/// Prefers the element's `AXWindow` attribute and falls back to a bounded
/// `AXParent` walk. `None` means ancestry could not be proven — callers must
/// treat that as "not the requested window", never as a wildcard.
///
/// A sheet is its own WindowServer window (and a remote Open/Save panel's
/// content lives in yet another, service-owned one), but it is modal to the
/// window it is attached to and is observed inside that window's snapshot.
/// An element under an `AXSheet` therefore answers to the sheet and to the
/// sheet's parent window when AX proves that parent (issue #4392). AppKit
/// reports such an element's `AXWindow` as the parent window, so while that
/// window has a sheet the `AXParent` chain decides.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef` for the duration of the call.
pub unsafe fn element_window_id(element: AXUIElementRef) -> Option<AxWindowId> {
    element_window_id_within(element, None, None).ok().flatten()
}

unsafe fn element_window_id_within(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<AxWindowId>, AxIpcStop> {
    let _reset = deadline.map(|_| RawTimeoutReset::new(element));
    let _ = check_and_clamp_element(element, deadline, cancel)?;
    if let Some(window) = copy_element_attr(element, "AXWindow") {
        let _reset_win = deadline.map(|_| ElementTimeoutReset::new(&window));
        let mut window_id = owning_window_id_within(*window, deadline, cancel)?;
        let _ = check_and_clamp_element(*window, deadline, cancel)?;
        let mut has_sheet = false;
        for child in copy_children(*window) {
            let _reset_child = deadline.map(|_| ElementTimeoutReset::new(&child));
            let _ = check_and_clamp_element(*child, deadline, cancel)?;
            if is_sheet(&child) {
                has_sheet = true;
                break;
            }
        }
        if has_sheet {
            window_id = nearest_window_ancestor_within(element, deadline, cancel)?.or(window_id);
        }
        if window_id.is_some() {
            return Ok(window_id);
        }
    }
    if cancelled_or_expired(cancel, deadline, Instant::now()) {
        return Err(AxIpcStop::Timeout);
    }
    nearest_window_ancestor_within(element, deadline, cancel)
}

fn is_sheet(element: &Ax) -> bool {
    role_of(element).as_deref() == Some("AXSheet")
}

fn nearest_window_ancestor_with<E, R, P, O>(
    start: E,
    max_depth: usize,
    mut read_role: R,
    mut read_parent: P,
    mut read_owning_window: O,
) -> Result<Option<AxWindowId>, AxIpcStop>
where
    R: FnMut(&E) -> Result<Option<String>, AxIpcStop>,
    P: FnMut(&E) -> Result<Option<E>, AxIpcStop>,
    O: FnMut(&E) -> Result<Option<AxWindowId>, AxIpcStop>,
{
    let mut current = Some(start);
    for depth in 0..max_depth {
        let Some(node) = current else {
            break;
        };
        let Some(role) = read_role(&node)? else {
            return Ok(None);
        };
        match role.as_str() {
            "AXWindow" | "AXSheet" => return read_owning_window(&node),
            "AXApplication" => return Ok(None),
            _ => {}
        }
        current = if depth + 1 < max_depth {
            read_parent(&node)?
        } else {
            None
        };
    }
    Ok(None)
}

/// Ascend `AXParent` from `element` to the nearest window or sheet and map it,
/// re-clamping each hop's messaging timeout to `deadline`, respecting `cancel`,
/// and propagating [`AxIpcStop`] instead of collapsing timeouts to `None`.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef`.
unsafe fn nearest_window_ancestor_within(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<AxWindowId>, AxIpcStop> {
    if cancelled_or_expired(cancel, deadline, Instant::now()) {
        return Err(AxIpcStop::Timeout);
    }
    let Some(start) = Ax::retain(element) else {
        return Ok(None);
    };
    nearest_window_ancestor_with(
        start,
        MAX_ANCESTRY_DEPTH,
        |node| read_role_within(**node, deadline, cancel),
        |node| read_parent_within(**node, deadline, cancel),
        |node| owning_window_id_within(**node, deadline, cancel),
    )
}

/// Decide an addressed element's ancestry from what was read about it.
fn element_ancestry(
    window: Option<AxWindowId>,
    in_app_menu_bar: bool,
    in_listed_menu: bool,
    requested: u32,
) -> ElementAncestry {
    match window {
        Some(id) if id.is(requested) => ElementAncestry::ProvenDescendant,
        Some(_) => ElementAncestry::OutsideTargetWindow,
        None if in_app_menu_bar => ElementAncestry::ProvenDescendant,
        None if in_listed_menu => ElementAncestry::ProvenSemanticOnly,
        None => ElementAncestry::Unproven,
    }
}

/// Whether `element` sits under the application's own `AXMenuBar`: a bounded
/// `AXParent` ascent that must end at the same menu bar element the
/// application reports.
///
/// # Safety
///
/// `app` and `element` must be valid `AXUIElementRef`s.
unsafe fn element_in_app_menu_bar_within(
    app: AXUIElementRef,
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, AxIpcStop> {
    let _ = check_and_clamp_element(app, deadline, cancel)?;
    let Some(menu_bar) = copy_element_attr(app, "AXMenuBar") else {
        if cancelled_or_expired(cancel, deadline, Instant::now()) {
            return Err(AxIpcStop::Timeout);
        }
        return Ok(false);
    };
    let mut current = Ax::retain(element);
    for _ in 0..MAX_ANCESTRY_DEPTH {
        let Some(node) = current else {
            break;
        };
        if node == menu_bar {
            return Ok(true);
        }
        let _reset = deadline.map(|_| ElementTimeoutReset::new(&node));
        let _ = check_and_clamp_element(*node, deadline, cancel)?;
        let role = role_of(&node);
        if matches!(
            role.as_deref(),
            Some("AXWindow" | "AXSheet" | "AXApplication") | None
        ) {
            if role.is_none() && cancelled_or_expired(cancel, deadline, Instant::now()) {
                return Err(AxIpcStop::Timeout);
            }
            return Ok(false);
        }
        let _ = check_and_clamp_element(*node, deadline, cancel)?;
        current = parent_of(&node);
    }
    Ok(false)
}

/// The window ids an AX window or sheet answers to: its own CGWindowID and
/// each enclosing sheet up to the top-level window. A sheet is its
/// own WindowServer window but is modal to its parent, so input addressed to
/// the parent reaches it, while input addressed to the sheet must not reach
/// the parent (issue #4392).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AxWindowId {
    pub own: u32,
    pub root: u32,
    enclosing_sheets: [u32; MAX_SHEET_NESTING],
}

impl AxWindowId {
    pub fn window(id: u32) -> Self {
        Self {
            own: id,
            root: id,
            enclosing_sheets: [0; MAX_SHEET_NESTING],
        }
    }

    /// A sheet attached to the window `root`.
    pub(crate) fn sheet(own: u32, root: u32) -> Self {
        Self {
            own,
            ..Self::window(root)
        }
    }

    #[cfg(test)]
    pub(crate) fn nested_sheet(own: u32, enclosing: u32, root: u32) -> Self {
        let mut id = Self::sheet(own, root);
        id.enclosing_sheets[0] = enclosing;
        id
    }

    /// Whether a request addressed to `window_id` covers this window.
    pub fn is(self, window_id: u32) -> bool {
        self.own == window_id
            || self.root == window_id
            || (window_id != 0 && self.enclosing_sheets.contains(&window_id))
    }
}

/// Map a window-role AX element to the ids it answers to: an `AXWindow` to
/// itself, an `AXSheet` to itself and the window it is attached to (see
/// [`element_window_id`]).
///
/// # Safety
///
/// `window` must be a valid `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn owning_window_id(window: AXUIElementRef) -> Option<AxWindowId> {
    resolve_owning_window(
        Ax::retain(window)?,
        MAX_SHEET_NESTING,
        role_of,
        parent_of,
        window_id_of,
    )
}

/// Like [`owning_window_id`], applying `timeout_seconds` to `window` and each
/// freshly copied `AXParent` along the sheet chain so direct callers remain
/// bounded without altering a process-wide timeout.
///
/// # Safety
///
/// `window` must be a valid `AXUIElementRef` for the duration of the call and
/// owned exclusively by the caller (its messaging timeout is updated in place).
pub(crate) unsafe fn owning_window_id_with_timeout(
    window: AXUIElementRef,
    timeout_seconds: f32,
) -> Option<AxWindowId> {
    let window = Ax::retain(window)?;
    window.set_timeout(timeout_seconds);
    resolve_owning_window(
        window,
        MAX_SHEET_NESTING,
        role_of,
        |element| {
            let parent = parent_of(element)?;
            parent.set_timeout(timeout_seconds);
            Some(parent)
        },
        window_id_of,
    )
}

/// The sheets attached to `window`: its `AXSheet` children, and theirs, up
/// to [`MAX_SHEET_NESTING`] levels. Each is retained; the caller releases.
///
/// # Safety
///
/// `window` must be a valid `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn attached_sheets(window: AXUIElementRef) -> Vec<Ax> {
    attached_sheets_within(window, None)
}

unsafe fn attached_sheets_within(window: AXUIElementRef, deadline: Option<Instant>) -> Vec<Ax> {
    let mut sheets = Vec::new();
    let mut parents: Vec<Ax> = Ax::retain(window).into_iter().collect();
    for _ in 0..MAX_SHEET_NESTING {
        let mut next_parents = Vec::new();
        for parent in &parents {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return sheets;
            }
            if apply_messaging_timeout(**parent, deadline, AX_MESSAGING_TIMEOUT_SECONDS).is_none() {
                return sheets;
            }
            let _reset = deadline.map(|_| RawTimeoutReset::new(**parent));
            for child in copy_children(**parent) {
                if deadline.is_some_and(|d| Instant::now() >= d) {
                    return sheets;
                }
                if apply_messaging_timeout(*child, deadline, AX_MESSAGING_TIMEOUT_SECONDS).is_none()
                {
                    return sheets;
                }
                let sheet = {
                    let _reset = deadline.map(|_| ElementTimeoutReset::new(&child));
                    is_sheet(&child)
                };
                if sheet {
                    next_parents.push(child);
                }
            }
        }
        if next_parents.is_empty() {
            break;
        }
        sheets.extend(next_parents.iter().cloned());
        parents = next_parents;
    }
    sheets
}

/// `(window, sheets attached to it)` for every window of the app, capped to
/// `caller_deadline.min(now + 300 ms)`.
unsafe fn windows_with_sheets_within(
    app: AXUIElementRef,
    pid: i32,
    caller_deadline: Option<Instant>,
) -> Vec<(u32, Vec<u32>)> {
    let now = Instant::now();
    let cap = now + SHEETS_PROBE_CAP;
    let deadline = caller_deadline.map_or(cap, |d| d.min(cap));
    if now >= deadline {
        return Vec::new();
    }
    let listed = {
        if apply_messaging_timeout(app, Some(deadline), AX_MESSAGING_TIMEOUT_SECONDS).is_none() {
            return Vec::new();
        }
        let _reset = RawTimeoutReset::new(app);
        copy_ax_windows_or_error(app)
            .map(|windows| windows.into_iter().map(|window| (window, None)).collect())
    };
    let union = copy_ax_window_union_from_listed_within(pid, listed, None, Some(deadline));
    let mut out = Vec::new();
    for (window, cached_id) in union.windows {
        if Instant::now() >= deadline {
            break;
        }
        let sheets = attached_sheets_within(*window, Some(deadline));
        let wid = match cached_id {
            Some(id) => id,
            None => {
                if apply_messaging_timeout(*window, Some(deadline), AX_MESSAGING_TIMEOUT_SECONDS)
                    .is_none()
                {
                    break;
                }
                let _reset = ElementTimeoutReset::new(&window);
                let Some(id) = window_id_of(&window) else {
                    continue;
                };
                id
            }
        };
        let mut sheet_ids = Vec::new();
        for sheet in &sheets {
            if apply_messaging_timeout(**sheet, Some(deadline), AX_MESSAGING_TIMEOUT_SECONDS)
                .is_none()
            {
                break;
            }
            let _reset = ElementTimeoutReset::new(sheet);
            if let Some(sid) = window_id_of(sheet) {
                sheet_ids.push(sid);
            }
        }
        out.push((wid, sheet_ids));
    }
    out
}

fn role_of(element: &Ax) -> Option<String> {
    unsafe { copy_string_attr(**element, "AXRole") }
}

fn parent_of(element: &Ax) -> Option<Ax> {
    unsafe { copy_element_attr(**element, "AXParent") }
}

fn window_id_of(element: &Ax) -> Option<u32> {
    unsafe { ax_get_window_id(**element) }
}

/// The menu of a menu item whose `AXMenu` parent has no readable `AXParent`.
/// A Mac Catalyst pop-up's menu has this shape: it is its own WindowServer
/// window and names no window upward. Anything else, including an unreadable
/// role, is `None`.
fn parentless_menu<E>(
    item: E,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
) -> Option<E> {
    if role(&item)? != "AXMenuItem" {
        return None;
    }
    let menu = parent(&item)?;
    (role(&menu)? == "AXMenu" && parent(&menu).is_none()).then_some(menu)
}

/// Whether `element` is an item of a menu that names no window (see
/// [`parentless_menu`]).
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef` for the duration of the call.
pub unsafe fn in_parentless_menu(element: AXUIElementRef) -> bool {
    Ax::retain(element).is_some_and(|item| parentless_menu(item, role_of, parent_of).is_some())
}

/// [`parentless_menu`], kept unless the menu itself names a window that is not
/// the requested one. A failed read names nothing: Chrome's native menu of a
/// `<select>` gives no `AXParent`, yet does not answer it as absent. That proves
/// no owner either, so the caller must still find the menu listed by the
/// requested window.
fn detached_menu<E>(
    item: E,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
    names_other_window: impl Fn(&E) -> bool,
) -> Option<E> {
    parentless_menu(item, role, parent).filter(|menu| !names_other_window(menu))
}

fn is_absent(element: &Ax, attr: &str) -> bool {
    unsafe { attr_is_absent(**element, attr) }
}

/// Whether `element` is an item of a menu that names no window (see
/// [`detached_menu`]) and that window `window_id`'s own AX subtree lists.
/// A Mac Catalyst pop-up's menu is reachable only downward: the window's root
/// group lists it among its children (issue #4619). So is the native menu
/// Chrome opens for a `<select>`. The search is breadth
/// first and reads at most [`MAX_MENU_SEARCH_NODES`] elements; a menu not
/// found within that budget stays unproven. The window is looked up among
/// the same windows as the target itself (see [`copy_ax_window_union_from_listed_within`]).
///
/// # Safety
///
/// `app` must be the valid application `AXUIElementRef` of `pid`, and
/// `element` a valid `AXUIElementRef`.
unsafe fn in_menu_listed_by_window_within(
    app: AXUIElementRef,
    pid: i32,
    window_id: u32,
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, AxIpcStop> {
    let _ = check_and_clamp_element(element, deadline, cancel)?;
    let Some(item) = Ax::retain(element) else {
        return Ok(false);
    };
    let stopped = std::cell::Cell::new(false);
    let menu = detached_menu(
        item,
        |el| {
            if stopped.get() {
                return None;
            }
            let _reset = deadline.map(|_| ElementTimeoutReset::new(el));
            if check_and_clamp_element(**el, deadline, cancel).is_err() {
                stopped.set(true);
                return None;
            }
            let res = role_of(el);
            if res.is_none() && cancelled_or_expired(cancel, deadline, Instant::now()) {
                stopped.set(true);
            }
            res
        },
        |el| {
            if stopped.get() {
                return None;
            }
            let _reset = deadline.map(|_| ElementTimeoutReset::new(el));
            if check_and_clamp_element(**el, deadline, cancel).is_err() {
                stopped.set(true);
                return None;
            }
            let res = parent_of(el);
            if res.is_none() && cancelled_or_expired(cancel, deadline, Instant::now()) {
                stopped.set(true);
            }
            res
        },
        |el| {
            if stopped.get() {
                return true;
            }
            let _reset = deadline.map(|_| ElementTimeoutReset::new(el));
            if check_and_clamp_element(**el, deadline, cancel).is_err() {
                stopped.set(true);
                return true;
            }
            let Some(named) = copy_element_attr(**el, "AXWindow") else {
                return false;
            };
            match owning_window_id_within(*named, deadline, cancel) {
                Ok(id) => id.is_none_or(|id| !id.is(window_id)),
                Err(_) => {
                    stopped.set(true);
                    true
                }
            }
        },
    );
    if stopped.get() || cancelled_or_expired(cancel, deadline, Instant::now()) {
        return Err(AxIpcStop::Timeout);
    }
    let Some(menu) = menu else {
        return Ok(false);
    };
    let _ = check_and_clamp_element(app, deadline, cancel)?;
    let listed = copy_ax_windows_or_error(app)
        .map(|windows| windows.into_iter().map(|window| (window, None)).collect());
    if cancelled_or_expired(cancel, deadline, Instant::now()) {
        return Err(AxIpcStop::Timeout);
    }
    let union = copy_ax_window_union_from_listed_within(pid, listed, Some(window_id), deadline);
    if cancelled_or_expired(cancel, deadline, Instant::now()) {
        return Err(AxIpcStop::Timeout);
    }
    let target_window = union.windows.into_iter().find_map(|(window, cached_id)| {
        let wid = cached_id.or_else(|| {
            if stopped.get() || check_and_clamp_element(*window, deadline, cancel).is_err() {
                stopped.set(true);
                return None;
            }
            let _reset = deadline.map(|_| ElementTimeoutReset::new(&window));
            window_id_of(&window)
        });
        (wid == Some(window_id)).then_some(window)
    });
    if stopped.get() || cancelled_or_expired(cancel, deadline, Instant::now()) {
        return Err(AxIpcStop::Timeout);
    }
    let Some(window) = target_window else {
        return Ok(false);
    };
    let found = find_lister(
        [window],
        &menu,
        |el, max| {
            if stopped.get() {
                return Vec::new();
            }
            let _reset = deadline.map(|_| ElementTimeoutReset::new(el));
            if check_and_clamp_element(**el, deadline, cancel).is_err() {
                stopped.set(true);
                return Vec::new();
            }
            let children = copy_children_limited(**el, max);
            if children.is_empty() && cancelled_or_expired(cancel, deadline, Instant::now()) {
                stopped.set(true);
            }
            children
        },
        MAX_MENU_SEARCH_NODES,
    )
    .is_some();
    if !found && (stopped.get() || cancelled_or_expired(cancel, deadline, Instant::now())) {
        return Err(AxIpcStop::Timeout);
    }
    Ok(found)
}

/// The element under `roots` that lists `target` among its children, searched
/// breadth first across all of them. At most `max_nodes` elements are taken in,
/// and `children` is asked for no more than the room left; past that the answer
/// is `None`, never a guess.
fn find_lister<E: PartialEq>(
    roots: impl IntoIterator<Item = E>,
    target: &E,
    children: impl Fn(&E, usize) -> Vec<E>,
    max_nodes: usize,
) -> Option<E> {
    let mut queue: std::collections::VecDeque<E> = roots.into_iter().take(max_nodes).collect();
    let mut taken = queue.len();
    while let Some(node) = queue.pop_front() {
        let room = max_nodes.saturating_sub(taken);
        if room == 0 {
            break;
        }
        for child in children(&node, room).into_iter().take(room) {
            if &child == target {
                return Some(node);
            }
            queue.push_back(child);
            taken += 1;
        }
    }
    None
}

/// The element of `menu`'s app that lists it, looked for from every window of
/// the app at once and for at most [`MENU_LISTER_BUDGET`]. For a menu that
/// cannot say what it hangs off.
fn menu_lister(menu: &Ax) -> Option<Ax> {
    let deadline = Some(Instant::now() + MENU_LISTER_BUDGET);
    let pid = menu.pid()?;
    let app = Ax::app(pid)?;
    let union = unsafe {
        apply_messaging_timeout(*app, deadline, AX_MESSAGING_TIMEOUT_SECONDS)?;
        let listed = copy_ax_windows_or_error(*app)
            .map(|windows| windows.into_iter().map(|window| (window, None)).collect());
        copy_ax_window_union_from_listed_within(pid, listed, None, deadline)
    };
    find_lister(
        union.windows.into_iter().map(|(window, _)| window),
        menu,
        |element, max| unsafe {
            let _reset = ElementTimeoutReset::new(element);
            match check_and_clamp_element(**element, deadline, None) {
                Ok(_) => copy_children_limited(**element, max),
                Err(_) => Vec::new(),
            }
        },
        MAX_MENU_SEARCH_NODES,
    )
}

/// Pure sheet-to-parent resolution behind [`owning_window_id`].
///
/// A sheet whose parent is not a window (or a sheet attached to another
/// sheet) is followed up to `max_nesting` levels. When no parent window is
/// proven, the sheet is its own root: that never names a different window
/// than before, so it can only stay refused, never widen.
fn resolve_owning_window_try<E, R, P, W, Err>(
    start: E,
    max_nesting: usize,
    mut role: R,
    mut parent: P,
    mut window_id: W,
) -> Result<Option<AxWindowId>, Err>
where
    R: FnMut(&E) -> Result<Option<String>, Err>,
    P: FnMut(&E) -> Result<Option<E>, Err>,
    W: FnMut(&E) -> Result<Option<u32>, Err>,
{
    let own = window_id(&start)?;
    let mut current = start;
    let mut root = None;
    // A Go-to-Folder field belongs to the Open panel between it and the
    // document window. Keep those ids only if we reach a real AXWindow.
    let mut enclosing_sheets = [0; MAX_SHEET_NESTING];
    let limit = max_nesting.min(MAX_SHEET_NESTING);
    for depth in 0..=limit {
        match role(&current)?.as_deref() {
            Some("AXSheet") => {
                if depth > 0 {
                    enclosing_sheets[depth - 1] = window_id(&current)?.unwrap_or_default();
                }
            }
            Some("AXWindow") => {
                root = if depth == 0 {
                    own
                } else {
                    window_id(&current)?
                };
                break;
            }
            _ => break,
        }
        if depth == limit {
            break;
        }
        match parent(&current)? {
            Some(next) => current = next,
            None => break,
        }
    }
    Ok(match (own, root) {
        (Some(own), Some(root)) if own != root => Some(AxWindowId {
            own,
            root,
            enclosing_sheets,
        }),
        (Some(id), _) | (None, Some(id)) => Some(AxWindowId::window(id)),
        (None, None) => None,
    })
}

fn resolve_owning_window<E>(
    start: E,
    max_nesting: usize,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
    window_id: impl Fn(&E) -> Option<u32>,
) -> Option<AxWindowId> {
    let Ok(id) = resolve_owning_window_try::<_, _, _, _, std::convert::Infallible>(
        start,
        max_nesting,
        |e| Ok(role(e)),
        |e| Ok(parent(e)),
        |e| Ok(window_id(e)),
    );
    id
}

/// Whether an attached sheet covers an element, and what holds one that is
/// clear.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SheetTarget<E> {
    Blocked,
    Clear(Host<E>),
}

/// What the walk that proved an element clear of sheets passed on its way up.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Host<E> {
    /// The window, when the element sits in its web page (a live
    /// `AXWebArea`), so a press on it can change the page.
    pub(crate) web_window: Option<E>,
    /// The nearest sheet around the element: the one its buttons close.
    pub(crate) sheet: Option<E>,
}

impl Host<Ax> {
    pub(crate) fn sheet_window_id(&self) -> Option<u32> {
        self.sheet.as_ref().and_then(window_id_of)
    }
}

/// Whether an attached sheet blocks `element` from input.
///
/// Element ownership maps a sheet's controls to the window it is attached to
/// (issue #4392), so a token taken from that window before a sheet opened
/// still passes the ownership checks while the sheet is modal over it (issue
/// #4697). This walks `AXParent` from the element and reports a block when a
/// window or sheet on the way has an `AXSheet` child the element is not
/// inside. An `AXMenu` that answers `AXParent` as absent ends the walk clear.
/// One whose `AXParent` read fails (Chrome's native `<select>` menu) is walked
/// on from the element that lists it. Which window the element belongs to is the
/// exact-target gate's question, not this one. `None` means a role, parent or
/// child list could not be read; callers refuse.
pub(crate) fn sheet_target(element: &Ax) -> Option<SheetTarget<Ax>> {
    inspect_ancestry(
        element.clone(),
        role_of,
        parent_of,
        is_absent,
        menu_lister,
        |element| unsafe { copy_children_checked(**element) }.ok(),
    )
}

/// The ancestry walk behind [`sheet_target`], over any element
/// type so tests can drive it with a fake tree.
fn inspect_ancestry<E: PartialEq + Clone>(
    start: E,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
    absent: impl Fn(&E, &str) -> bool,
    lister: impl Fn(&E) -> Option<E>,
    children: impl Fn(&E) -> Option<Vec<E>>,
) -> Option<SheetTarget<E>> {
    let mut web = false;
    let mut sheet = None;
    let mut ancestry = vec![start];
    for _ in 0..MAX_ANCESTRY_DEPTH {
        let current = ancestry.last()?;
        let current_role = role(current)?;
        web |= current_role == "AXWebArea";
        if matches!(current_role.as_str(), "AXWindow" | "AXSheet") {
            for child in children(current)? {
                if role(&child)? == "AXSheet" && !ancestry.contains(&child) {
                    return Some(SheetTarget::Blocked);
                }
            }
        }
        if matches!(current_role.as_str(), "AXWindow" | "AXApplication") {
            let web_window = (web && current_role == "AXWindow").then(|| current.clone());
            return Some(SheetTarget::Clear(Host { web_window, sheet }));
        }
        if current_role == "AXSheet" {
            sheet.get_or_insert_with(|| current.clone());
        }
        let next = match parent(current) {
            Some(next) => next,
            None if current_role != "AXMenu" => return None,
            // A context or Catalyst menu has no parent and draws above every
            // window, so no sheet can cover it.
            None if absent(current, "AXParent") => {
                let web_window = None;
                return Some(SheetTarget::Clear(Host { web_window, sheet }));
            }
            None => lister(current)?,
        };
        if ancestry.contains(&next) {
            return None;
        }
        ancestry.push(next);
    }
    None
}

/// Probe `pid`'s `AXFocusedUIElement` once and resolve both:
/// - the retained element when it provably belongs to `window_id`, and
/// - the owning window id reported by [`element_window_id`] (even when it is a
///   sibling window, so key-focus settlement can preserve the app-wide element
///   window without issuing a second `AXFocusedUIElement` read).
pub(crate) fn probe_focused_element_in_window(
    pid: i32,
    window_id: u32,
) -> (Option<Ax>, Option<u32>) {
    let Some(element) = focused_element_of_pid(pid) else {
        return (None, None);
    };
    let window = unsafe { element_window_id(*element) };
    let element_window = window.map(|w| w.own);
    let in_window = window.is_some_and(|w| w.is(window_id)).then_some(element);
    (in_window, element_window)
}

/// Outcome of reading an application's `AXFocusedUIElement` without collapsing
/// IPC failures into authoritative absence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FocusedProbe<E = Ax> {
    /// The application authoritatively reported no focused element
    /// (`kAXErrorNoValue`, `kAXErrorAttributeUnsupported`, or `kAXErrorSuccess`
    /// with `NULL`). Safe to cache as `None`.
    Absent,
    /// The application returned a focused AX element.
    Element(E),
    /// The read failed immediately with a non-absent `AXError` (or returned a
    /// non-element value) without waiting out the messaging timeout or
    /// exhausting the shared deadline. Callers must not seed `None` into
    /// intra-request focus caches from this outcome.
    Unresolved,
}

/// Classify a raw `AXFocusedUIElement` read using its `AXError`, elapsed wait,
/// applied messaging timeout, deadline, and cancel flag.
pub(crate) fn classify_focused_attr_read<E>(
    read: Result<Option<E>, AXError>,
    waited: Duration,
    applied_timeout_s: f32,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    now: Instant,
) -> Result<FocusedProbe<E>, AxIpcStop> {
    match read {
        Ok(Some(element)) => Ok(FocusedProbe::Element(element)),
        Ok(None) => {
            if cancelled_or_expired(cancel, deadline, now) {
                Err(AxIpcStop::Timeout)
            } else {
                Ok(FocusedProbe::Absent)
            }
        }
        Err(error) if super::bindings::is_absent_value_error(error) => Ok(FocusedProbe::Absent),
        Err(error) => {
            if let Some(stop) = classify_ipc_error(error, waited, applied_timeout_s, deadline, now)
            {
                Err(stop)
            } else if cancelled_or_expired(cancel, deadline, now) {
                Err(AxIpcStop::Timeout)
            } else {
                Ok(FocusedProbe::Unresolved)
            }
        }
    }
}

/// Deadline-clamped, `AXError`-preserving read of `pid`'s `AXFocusedUIElement`.
pub(crate) fn probe_focused_element_of_pid_within(
    pid: i32,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<FocusedProbe<Ax>, AxIpcStop> {
    if cancelled_or_expired(cancel, deadline, Instant::now()) {
        return Err(AxIpcStop::Timeout);
    }
    let Some(app) = (pid > 0).then(|| Ax::app(pid)).flatten() else {
        return Ok(FocusedProbe::Unresolved);
    };
    let _reset = deadline.map(|_| ElementTimeoutReset::new(&app));
    let applied = unsafe { check_and_clamp_element(*app, deadline, cancel)? };
    let started = Instant::now();
    let read = match unsafe { read_attr(*app, "AXFocusedUIElement") } {
        Ok(Some(value)) => match unsafe { element_of(&value) } {
            Some(element) => Ok(Some(element)),
            None => return Ok(FocusedProbe::Unresolved),
        },
        Ok(None) => Ok(None),
        Err(error) => Err(error),
    };
    classify_focused_attr_read(
        read,
        started.elapsed(),
        applied,
        deadline,
        cancel,
        Instant::now(),
    )
}

fn classify_checked_read<T>(
    read: Result<Option<T>, AXError>,
    waited: Duration,
    applied: f32,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    now: Instant,
) -> Result<Option<T>, AxIpcStop> {
    match read {
        Ok(Some(value)) => Ok(Some(value)),
        Ok(None) => {
            if cancelled_or_expired(cancel, deadline, now) {
                Err(AxIpcStop::Timeout)
            } else {
                Ok(None)
            }
        }
        Err(error) => {
            if let Some(stop) = classify_ipc_error(error, waited, applied, deadline, now) {
                Err(stop)
            } else if cancelled_or_expired(cancel, deadline, now) {
                Err(AxIpcStop::Timeout)
            } else {
                Ok(None)
            }
        }
    }
}

/// Read `element`'s `AXRole` clamped to `deadline` and respecting `cancel`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn read_role_within(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<String>, AxIpcStop> {
    let applied = check_and_clamp_element(element, deadline, cancel)?;
    let _reset = deadline.map(|_| RawTimeoutReset::new(element));
    let started = Instant::now();
    let read = super::bindings::read_optional_attr(element, "AXRole")
        .map(|value| value.as_ref().and_then(super::bindings::string_of));
    let now = Instant::now();
    classify_checked_read(
        read,
        now.saturating_duration_since(started),
        applied,
        deadline,
        cancel,
        now,
    )
}

/// Read `element`'s `AXParent` clamped to `deadline` and respecting `cancel`.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn read_parent_within(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<Ax>, AxIpcStop> {
    let applied = check_and_clamp_element(element, deadline, cancel)?;
    let _reset = deadline.map(|_| RawTimeoutReset::new(element));
    let started = Instant::now();
    let read = super::bindings::read_optional_attr(element, "AXParent")
        .map(|value| value.as_ref().and_then(|v| element_of(v)));
    let now = Instant::now();
    classify_checked_read(
        read,
        now.saturating_duration_since(started),
        applied,
        deadline,
        cancel,
        now,
    )
}

/// Read `window`'s `CGWindowID` via `_AXUIElementGetWindow`, clamped to
/// `deadline` and returning `Err(AxIpcStop)` on expiry, cancellation, or timeout.
///
/// # Safety
///
/// `window` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn window_id_checked_within(
    window: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<u32>, AxIpcStop> {
    let applied = check_and_clamp_element(window, deadline, cancel)?;
    let _reset = deadline.map(|_| RawTimeoutReset::new(window));
    let started = Instant::now();
    let read = ax_get_window_id_checked(window);
    let now = Instant::now();
    classify_checked_read(
        read,
        now.saturating_duration_since(started),
        applied,
        deadline,
        cancel,
        now,
    )
}

/// Resolve `window`'s owning [`AxWindowId`], re-clamping every hop's messaging
/// timeout to `deadline`, restoring timeouts on drop, respecting `cancel`, and
/// propagating [`AxIpcStop`] instead of collapsing timeouts to `None`.
///
/// # Safety
///
/// `window` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn owning_window_id_within(
    window: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<AxWindowId>, AxIpcStop> {
    if cancelled_or_expired(cancel, deadline, Instant::now()) {
        return Err(AxIpcStop::Timeout);
    }
    let Some(start) = Ax::retain(window) else {
        return Ok(None);
    };
    resolve_owning_window_try(
        start,
        MAX_SHEET_NESTING,
        |node| read_role_within(**node, deadline, cancel),
        |node| read_parent_within(**node, deadline, cancel),
        |node| window_id_checked_within(**node, deadline, cancel),
    )
}

/// Whether `window` has a direct `AXSheet` child, clamping `AXChildren` and
/// each child's `AXRole` read to `deadline` and propagating [`AxIpcStop`] on
/// cancellation, expiry, or waited-out timeouts instead of swallowing errors.
///
/// # Safety
///
/// `window` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn window_has_sheet_child_within(
    window: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<bool, AxIpcStop> {
    let _reset = deadline.map(|_| RawTimeoutReset::new(window));
    let applied = check_and_clamp_element(window, deadline, cancel)?;
    let started = Instant::now();
    let children = match copy_children_checked(window) {
        Ok(children) => children,
        Err(error) => {
            if let Some(stop) =
                classify_ipc_error(error, started.elapsed(), applied, deadline, Instant::now())
            {
                return Err(stop);
            }
            if cancelled_or_expired(cancel, deadline, Instant::now()) {
                return Err(AxIpcStop::Timeout);
            }
            return Ok(false);
        }
    };
    for child in children {
        if read_role_within(*child, deadline, cancel)?.as_deref() == Some("AXSheet") {
            return Ok(true);
        }
    }
    if cancelled_or_expired(cancel, deadline, Instant::now()) {
        return Err(AxIpcStop::Timeout);
    }
    Ok(false)
}

/// Crate-internal wrapper over `nearest_window_ancestor_within` for bounded
/// sheet ancestry checks.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn nearest_window_ancestor_bounded(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
) -> Result<Option<AxWindowId>, AxIpcStop> {
    nearest_window_ancestor_within(element, deadline, cancel)
}

/// The process's focused AX element, but only when it provably belongs to the
/// requested window. Returns an owned [`Ax`] wrapper that releases the element
/// on drop.
///
/// This is the only focused-element reader background window-scoped keyboard
/// paths may use: a PID-global focused element can belong to a sibling window,
/// and sibling state must never address or confirm the requested target.
pub fn focused_element_in_window(pid: i32, window_id: u32) -> Option<Ax> {
    probe_focused_element_in_window(pid, window_id).0
}

/// The addressed element, or without one the focused element: the window's own
/// when a window is addressed, else the app's.
pub(crate) fn addressed_or_focused(
    pid: i32,
    window_id: Option<u32>,
    element_ptr: Option<usize>,
) -> Option<Ax> {
    match (element_ptr, window_id) {
        (Some(ptr), _) => unsafe { Ax::retain(ptr as AXUIElementRef) },
        (None, Some(window_id)) => focused_element_in_window(pid, window_id),
        (None, None) => super::bindings::focused_element_of_pid(pid),
    }
}

/// One fresh `AXWindows` row: the mapped CGWindowID plus its minimized state.
/// `minimized: None` means the attribute could not be read — unknown, not
/// "not minimized".
struct AxWindowRecord {
    window_id: u32,
    minimized: Option<bool>,
}

/// Outcome of resolving AX window records for [`gather_ax_background_facts_within`].
struct AxWindowRecordsRead<W, F = W> {
    records: Vec<AxWindowRecord>,
    complete: bool,
    /// `AXFocusedWindow` returned by `full_union`, when the union ran and read
    /// it, so the caller can reuse it instead of issuing a second IPC.
    focused_window: Option<F>,
    /// The matched target `AXWindow` handle (when found), enabling zero-IPC
    /// `CFEqual` comparison against `AXFocusedWindow`.
    target_window: Option<W>,
    /// Batched live `[x, y, width, height]` frame read alongside `AXMinimized`
    /// on the direct `AXWindows` target-only fast path when requested.
    target_frame: Option<[f64; 4]>,
    stop: Option<AxIpcStop>,
}

/// Pure core of target-only vs full-union AX window record collection,
/// stopping immediately whenever an IPC hits a deadline or unresponsive timeout.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn resolve_ax_window_records_within<C, W, F>(
    ctx: &mut C,
    listed: Result<Vec<W>, AXError>,
    window_id: u32,
    count_competing_keyboard: bool,
    read_target_frame: bool,
    mut should_stop: impl FnMut(&mut C) -> bool,
    mut read_window_id: impl FnMut(&mut C, &W) -> Result<Option<u32>, AxIpcStop>,
    mut read_minimized: impl FnMut(&mut C, &W) -> Result<Option<bool>, AxIpcStop>,
    mut read_minimized_and_frame: impl FnMut(
        &mut C,
        &W,
    ) -> Result<(Option<bool>, Option<[f64; 4]>), AxIpcStop>,
    full_union: impl FnOnce(
        &mut C,
        Result<Vec<(W, Option<Option<u32>>)>, AXError>,
    ) -> (Vec<(W, Option<u32>)>, bool, Option<F>),
) -> AxWindowRecordsRead<W, F> {
    let stopped = |stop| AxWindowRecordsRead {
        records: Vec::new(),
        complete: false,
        focused_window: None,
        target_window: None,
        target_frame: None,
        stop: Some(stop),
    };
    let forwarded = if !count_competing_keyboard {
        match listed {
            Ok(windows) => {
                let mut mapped = Vec::with_capacity(windows.len());
                for window in windows {
                    if should_stop(ctx) {
                        return stopped(AxIpcStop::Timeout);
                    }
                    let id = match read_window_id(ctx, &window) {
                        Ok(id) => id,
                        Err(stop) => return stopped(stop),
                    };
                    if id == Some(window_id) {
                        if should_stop(ctx) {
                            return stopped(AxIpcStop::Timeout);
                        }
                        let (minimized, target_frame) = if read_target_frame {
                            match read_minimized_and_frame(ctx, &window) {
                                Ok(pair) => pair,
                                Err(stop) => return stopped(stop),
                            }
                        } else {
                            match read_minimized(ctx, &window) {
                                Ok(minimized) => (minimized, None),
                                Err(stop) => return stopped(stop),
                            }
                        };
                        return AxWindowRecordsRead {
                            records: vec![AxWindowRecord {
                                window_id,
                                minimized,
                            }],
                            complete: false,
                            focused_window: None,
                            target_window: Some(window),
                            target_frame,
                            stop: None,
                        };
                    }
                    mapped.push((window, Some(id)));
                }
                Ok(mapped)
            }
            Err(err) => Err(err),
        }
    } else {
        listed.map(|windows| windows.into_iter().map(|w| (w, None)).collect())
    };

    if should_stop(ctx) {
        return stopped(AxIpcStop::Timeout);
    }
    let (union_windows, complete, focused_window) = full_union(ctx, forwarded);
    let target_in_union = union_windows.iter().any(|(_, id)| *id == Some(window_id));
    let mut records = Vec::new();
    let mut target_window = None;
    for (window, id) in union_windows {
        let Some(id) = id else {
            continue;
        };
        let minimized = if count_competing_keyboard || !target_in_union || id == window_id {
            if should_stop(ctx) {
                return stopped(AxIpcStop::Timeout);
            }
            match read_minimized(ctx, &window) {
                Ok(minimized) => minimized,
                Err(stop) => return stopped(stop),
            }
        } else {
            None
        };
        if id == window_id && target_window.is_none() {
            target_window = Some(window);
        }
        records.push(AxWindowRecord {
            window_id: id,
            minimized,
        });
    }
    AxWindowRecordsRead {
        records,
        complete,
        focused_window,
        target_window,
        target_frame: None,
        stop: None,
    }
}

#[cfg(test)]
#[allow(clippy::type_complexity)]
fn resolve_ax_window_records_with<W, F>(
    listed: Result<Vec<W>, AXError>,
    window_id: u32,
    count_competing_keyboard: bool,
    mut read_window_id: impl FnMut(&W) -> Option<u32>,
    mut read_minimized: impl FnMut(&W) -> Option<bool>,
    full_union: impl FnOnce(
        Result<Vec<(W, Option<Option<u32>>)>, AXError>,
    ) -> (Vec<(W, Option<u32>)>, bool, Option<F>),
) -> AxWindowRecordsRead<W, F> {
    resolve_ax_window_records_within(
        &mut (),
        listed,
        window_id,
        count_competing_keyboard,
        false,
        |()| false,
        |(), w| Ok(read_window_id(w)),
        |(), w| Ok(read_minimized(w)),
        |(), _| unreachable!("read_target_frame is false"),
        |(), forwarded| full_union(forwarded),
    )
}

/// The AX window the requested CGWindowID is judged as: itself when AX lists
/// it, else the window it is attached to as a sheet. A sheet's own id never
/// appears in `AXWindows`, and its elements resolve to that window. The sheet
/// rows are read only when the id is not a listed window.
fn ax_target_window(
    requested: u32,
    records: &[AxWindowRecord],
    windows_with_sheets: impl FnOnce() -> Vec<(u32, Vec<u32>)>,
) -> u32 {
    if records.iter().any(|record| record.window_id == requested) {
        return requested;
    }
    let windows = windows_with_sheets();
    let mut owners = windows
        .iter()
        .filter(|(_, sheets)| sheets.contains(&requested))
        .map(|(window, _)| *window);
    // Two windows claiming one sheet prove nothing.
    match (owners.next(), owners.next()) {
        (Some(owner), None) => owner,
        _ => requested,
    }
}

/// One same-session WindowServer row as the keyboard-ambiguity count sees it.
struct WindowServerRow {
    pid: i32,
    window_id: u32,
    /// On screen and of real size. An ordered-out window (LibreOffice's
    /// `VCL ImplGetDefaultWindow`, a closed Chrome omnibox popup) cannot be
    /// the key window, so process-scoped keys can never reach it.
    visible: bool,
}

/// Count independently AX-mapped, visible, non-minimized sibling top-level
/// windows that could receive process-scoped key events instead of the target.
///
/// WindowServer may expose several layer-0 compositor surfaces for one native
/// Electron, Tauri, or WebKit window. A raw same-pid CGWindow row is therefore
/// not enough to prove another process-scoped keyboard destination. Requiring a
/// fresh `AXWindows` mapping preserves the fail-closed two-window guard while
/// ignoring render surfaces that cannot independently become the AX key window.
///
/// AppKit sends a process's key events to its key window. When AX proves the
/// target is that window (`target_is_key`), no sibling can receive them, so a
/// sibling such as an open omnibox popup does not make the target ambiguous.
fn count_competing_keyboard_destinations(
    pid: i32,
    target_window_id: u32,
    window_server_rows: impl IntoIterator<Item = WindowServerRow>,
    ax_records: &[AxWindowRecord],
    target_is_key: bool,
) -> usize {
    if target_is_key {
        return 0;
    }
    window_server_rows
        .into_iter()
        .filter(|row| {
            row.pid == pid
                && row.window_id != target_window_id
                && row.visible
                && ax_records.iter().any(|record| {
                    record.window_id == row.window_id && record.minimized != Some(true)
                })
        })
        .count()
}

/// The competing keyboard destinations to report: the `counted` ones, or at
/// least one when the window set may be missing a sibling
/// (`all_windows_read` false) and the target is not proven key. A window AX
/// could not list in time is unproven, and an unproven fact never unlocks
/// keyboard input.
fn competing_destinations_or_unproven(
    counted: usize,
    all_windows_read: bool,
    target_is_key: bool,
) -> usize {
    if all_windows_read || target_is_key {
        counted
    } else {
        counted.max(1)
    }
}

/// The layer-0 WindowServer rows the keyboard-ambiguity count can match: only
/// windows `AXWindows` maps can count, so describe those few by id rather than
/// enumerating every window in the session. Lazy, so a key target, which
/// counts nothing, reads no row at all.
fn ax_mapped_window_rows(
    records: &[AxWindowRecord],
    target_window_id: u32,
) -> impl Iterator<Item = WindowServerRow> + '_ {
    let mut seen = std::collections::HashSet::new();
    records
        .iter()
        .map(|record| record.window_id)
        .filter(move |id| *id != target_window_id && seen.insert(*id))
        .filter_map(describe_window)
        .filter(|window| window.layer == 0)
        .map(|window| WindowServerRow {
            pid: window.pid,
            window_id: window.window_id,
            visible: window.is_on_screen
                && window.bounds.width >= 2.0
                && window.bounds.height >= 2.0,
        })
}

/// AX-side portion of [`BackgroundTargetFacts`], gathered without querying
/// `describe_window` so `aim_at_pixel` can overlap it with WindowServer's
/// `px_frame` resolution when window ownership is already cached.
#[derive(Debug, Clone)]
pub(crate) struct AxBackgroundFacts {
    pub(crate) ax_window_present: bool,
    pub(crate) target_minimized: Option<bool>,
    pub(crate) app_hidden: Option<bool>,
    pub(crate) competing_keyboard_destinations: usize,
    pub(crate) element: ElementAncestry,
    pub(crate) screen_locked: bool,
    pub(crate) locked_on_screen_siblings: Option<usize>,
    pub(crate) app_unresponsive: bool,
}

/// Combine a WindowServer description (for `pid` ownership) with AX facts from
/// [`gather_ax_background_facts`].
pub(crate) fn assemble_background_facts(
    pid: i32,
    described: Option<&crate::windows::WindowDescription>,
    ax: AxBackgroundFacts,
) -> BackgroundTargetFacts {
    let window_server = match crate::windows::window_owner(described.cloned(), pid) {
        WindowOwner::SamePid => WindowServerOwnership::SamePid,
        WindowOwner::Unknown => WindowServerOwnership::NotFound,
        WindowOwner::ForeignPid { owner_pid, .. } => WindowServerOwnership::ForeignPid {
            owner_pid: owner_pid as u32,
        },
    };
    BackgroundTargetFacts {
        window_server,
        ax_window_present: ax.ax_window_present,
        target_minimized: ax.target_minimized,
        app_hidden: ax.app_hidden,
        competing_keyboard_destinations: ax.competing_keyboard_destinations,
        element: ax.element,
        screen_locked: ax.screen_locked,
        locked_on_screen_siblings: ax.locked_on_screen_siblings,
        app_unresponsive: ax.app_unresponsive,
    }
}

/// Full result of [`gather_ax_background_facts_within`].
#[derive(Debug, Clone)]
pub(crate) struct AxGatherOutcome {
    pub(crate) ax: AxBackgroundFacts,
    pub(crate) focused_window: Option<AxWindowId>,
    /// `true` when the matched AX window is `window_id` itself (not remapped
    /// onto an owning sheet parent) and no IPC stop occurred.
    pub(crate) ax_target_exact: bool,
    /// Live `[x, y, width, height]` frame read alongside `AXMinimized` when
    /// `read_target_frame` was requested and `window_id` matched in `AXWindows`.
    pub(crate) target_frame: Option<[f64; 4]>,
    pub(crate) ipc_stop: Option<AxIpcStop>,
    pub(crate) lock_probe_timed_out: bool,
    pub(crate) ax_ms: u64,
    pub(crate) lock_ms: u64,
}

enum AxListError {
    Stop(AxIpcStop),
    Other(AXError),
}

trait AxGatherOps {
    type Window: PartialEq;
    fn now(&self) -> Instant;
    fn has_app(&self) -> bool;
    fn ensure_chromium(&mut self, deadline: Option<Instant>) -> ChromiumEnablement;
    fn list_windows(&mut self, deadline: Option<Instant>)
        -> Result<Vec<Self::Window>, AxListError>;
    fn read_window_id(
        &mut self,
        window: &Self::Window,
        deadline: Option<Instant>,
    ) -> Result<Option<u32>, AxIpcStop>;
    fn read_minimized(
        &mut self,
        window: &Self::Window,
        deadline: Option<Instant>,
    ) -> Result<Option<bool>, AxIpcStop>;
    fn read_minimized_and_frame(
        &mut self,
        window: &Self::Window,
        deadline: Option<Instant>,
    ) -> Result<(Option<bool>, Option<[f64; 4]>), AxIpcStop>;
    #[allow(clippy::type_complexity)]
    fn full_union(
        &mut self,
        listed: Result<Vec<(Self::Window, Option<Option<u32>>)>, AXError>,
        deadline: Option<Instant>,
    ) -> (Vec<(Self::Window, Option<u32>)>, bool, Option<Self::Window>);
    fn windows_with_sheets(&mut self, deadline: Option<Instant>) -> Vec<(u32, Vec<u32>)>;
    fn read_app_hidden(&mut self, deadline: Option<Instant>) -> Result<Option<bool>, AxIpcStop>;
    fn read_element_ancestry(
        &mut self,
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<ElementAncestry, AxIpcStop>;
    fn read_focused_window(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Option<Self::Window>, AxIpcStop>;
    fn owning_window_id(
        &mut self,
        window: &Self::Window,
        deadline: Option<Instant>,
    ) -> Result<Option<AxWindowId>, AxIpcStop>;
    fn ax_mapped_window_rows(
        &mut self,
        records: &[AxWindowRecord],
        ax_target: u32,
    ) -> Vec<WindowServerRow>;
    fn screen_locked_cached_bounded(&mut self, timeout: Duration) -> Option<bool>;
    fn screen_locked_if_cached(&mut self) -> Option<bool>;
    fn screen_locked_fresh_bounded(&mut self, timeout: Duration) -> Option<bool>;
    fn locked_on_screen_siblings(&mut self, window_id: u32) -> Option<usize>;
}

struct LiveAxGatherOps<'a> {
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    app: Option<AXUIElementRef>,
    cancel: Option<&'a AtomicBool>,
}

impl AxGatherOps for LiveAxGatherOps<'_> {
    type Window = Ax;

    fn now(&self) -> Instant {
        Instant::now()
    }

    fn has_app(&self) -> bool {
        self.app.is_some()
    }

    fn ensure_chromium(&mut self, deadline: Option<Instant>) -> ChromiumEnablement {
        let Some(app) = self.app else {
            return ChromiumEnablement::Immediate;
        };
        unsafe {
            ensure_chromium_ax_enabled_within(
                self.pid,
                app,
                deadline,
                WebContentWaitBudget::CallerDeadline,
            )
        }
    }

    fn list_windows(&mut self, deadline: Option<Instant>) -> Result<Vec<Ax>, AxListError> {
        let Some(app) = self.app else {
            return Ok(Vec::new());
        };
        unsafe {
            let Some(applied) =
                apply_messaging_timeout(app, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                return Err(AxListError::Stop(AxIpcStop::Timeout));
            };
            let started = Instant::now();
            match copy_ax_windows_or_error(app) {
                Ok(windows) => Ok(windows),
                Err(err) => {
                    if let Some(ipc_stop) = classify_ipc_error(
                        err,
                        started.elapsed(),
                        applied,
                        deadline,
                        Instant::now(),
                    ) {
                        Err(AxListError::Stop(ipc_stop))
                    } else {
                        Err(AxListError::Other(err))
                    }
                }
            }
        }
    }

    fn read_window_id(
        &mut self,
        window: &Ax,
        deadline: Option<Instant>,
    ) -> Result<Option<u32>, AxIpcStop> {
        unsafe {
            let Some(applied) =
                apply_messaging_timeout(**window, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                return Err(AxIpcStop::Timeout);
            };
            let _reset = deadline.map(|_| RawTimeoutReset::new(**window));
            let started = Instant::now();
            match ax_get_window_id_checked(**window) {
                Ok(id) => Ok(id),
                Err(err) => {
                    if let Some(ipc_stop) = classify_ipc_error(
                        err,
                        started.elapsed(),
                        applied,
                        deadline,
                        Instant::now(),
                    ) {
                        Err(ipc_stop)
                    } else {
                        Ok(None)
                    }
                }
            }
        }
    }

    fn read_minimized(
        &mut self,
        window: &Ax,
        deadline: Option<Instant>,
    ) -> Result<Option<bool>, AxIpcStop> {
        unsafe {
            let Some(applied) =
                apply_messaging_timeout(**window, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                return Err(AxIpcStop::Timeout);
            };
            let _reset = deadline.map(|_| RawTimeoutReset::new(**window));
            let started = Instant::now();
            match read_attr(**window, "AXMinimized") {
                Ok(value) => Ok(value.as_ref().and_then(bool_of)),
                Err(err) => {
                    if let Some(ipc_stop) = classify_ipc_error(
                        err,
                        started.elapsed(),
                        applied,
                        deadline,
                        Instant::now(),
                    ) {
                        Err(ipc_stop)
                    } else {
                        Ok(None)
                    }
                }
            }
        }
    }

    fn read_minimized_and_frame(
        &mut self,
        window: &Ax,
        deadline: Option<Instant>,
    ) -> Result<(Option<bool>, Option<[f64; 4]>), AxIpcStop> {
        let mut stop = None;
        let pair = unsafe { read_window_minimized_and_frame(**window, deadline, &mut stop) };
        match stop {
            Some(ipc_stop) => Err(ipc_stop),
            None => Ok(pair),
        }
    }

    fn full_union(
        &mut self,
        listed: Result<Vec<(Ax, Option<Option<u32>>)>, AXError>,
        deadline: Option<Instant>,
    ) -> (Vec<(Ax, Option<u32>)>, bool, Option<Ax>) {
        let union = unsafe {
            copy_ax_window_union_from_listed_within(
                self.pid,
                listed,
                Some(self.window_id),
                deadline,
            )
        };
        (union.windows, union.complete, union.focused_window)
    }

    fn windows_with_sheets(&mut self, deadline: Option<Instant>) -> Vec<(u32, Vec<u32>)> {
        let Some(app) = self.app else {
            return Vec::new();
        };
        unsafe { windows_with_sheets_within(app, self.pid, deadline) }
    }

    fn read_app_hidden(&mut self, deadline: Option<Instant>) -> Result<Option<bool>, AxIpcStop> {
        let Some(app) = self.app else {
            return Ok(None);
        };
        unsafe {
            let Some(applied) =
                apply_messaging_timeout(app, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                return Err(AxIpcStop::Timeout);
            };
            let started = Instant::now();
            match read_attr(app, "AXHidden") {
                Ok(value) => Ok(value.as_ref().and_then(bool_of)),
                Err(err) => {
                    if let Some(ipc_stop) = classify_ipc_error(
                        err,
                        started.elapsed(),
                        applied,
                        deadline,
                        Instant::now(),
                    ) {
                        Err(ipc_stop)
                    } else {
                        Ok(None)
                    }
                }
            }
        }
    }

    fn read_element_ancestry(
        &mut self,
        deadline: Option<Instant>,
        cancel: Option<&AtomicBool>,
    ) -> Result<ElementAncestry, AxIpcStop> {
        let (Some(app), Some(ptr)) = (self.app, self.element_ptr) else {
            return Ok(ElementAncestry::Unproven);
        };
        if cancelled_or_expired(cancel, deadline, Instant::now()) {
            return Err(AxIpcStop::Timeout);
        }
        unsafe {
            let element = ptr as AXUIElementRef;
            let _reset_element = deadline.map(|_| RawTimeoutReset::new(element));
            let window = element_window_id_within(element, deadline, cancel)?;
            let in_menu_bar = if window.is_none() {
                element_in_app_menu_bar_within(app, element, deadline, cancel)?
            } else {
                false
            };
            let in_listed_menu = if window.is_none() && !in_menu_bar {
                in_menu_listed_by_window_within(
                    app,
                    self.pid,
                    self.window_id,
                    element,
                    deadline,
                    cancel,
                )?
            } else {
                false
            };
            Ok(element_ancestry(
                window,
                in_menu_bar,
                in_listed_menu,
                self.window_id,
            ))
        }
    }

    fn read_focused_window(&mut self, deadline: Option<Instant>) -> Result<Option<Ax>, AxIpcStop> {
        let Some(app) = self.app else {
            return Ok(None);
        };
        unsafe {
            let Some(applied) =
                apply_messaging_timeout(app, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                return Err(AxIpcStop::Timeout);
            };
            let started = Instant::now();
            match read_attr(app, "AXFocusedWindow") {
                Ok(value) => Ok(value.as_ref().and_then(|v| element_of(v))),
                Err(err) => {
                    if let Some(ipc_stop) = classify_ipc_error(
                        err,
                        started.elapsed(),
                        applied,
                        deadline,
                        Instant::now(),
                    ) {
                        Err(ipc_stop)
                    } else {
                        Ok(None)
                    }
                }
            }
        }
    }

    fn owning_window_id(
        &mut self,
        window: &Ax,
        deadline: Option<Instant>,
    ) -> Result<Option<AxWindowId>, AxIpcStop> {
        unsafe {
            let _reset = deadline.map(|_| RawTimeoutReset::new(**window));
            owning_window_id_within(**window, deadline, self.cancel)
        }
    }

    fn ax_mapped_window_rows(
        &mut self,
        records: &[AxWindowRecord],
        ax_target: u32,
    ) -> Vec<WindowServerRow> {
        ax_mapped_window_rows(records, ax_target).collect()
    }

    fn screen_locked_cached_bounded(&mut self, timeout: Duration) -> Option<bool> {
        crate::session::screen_locked_cached_bounded(timeout)
    }

    fn screen_locked_if_cached(&mut self) -> Option<bool> {
        crate::session::screen_locked_if_cached()
    }

    fn screen_locked_fresh_bounded(&mut self, timeout: Duration) -> Option<bool> {
        crate::session::screen_locked_fresh_bounded(timeout)
    }

    fn locked_on_screen_siblings(&mut self, window_id: u32) -> Option<usize> {
        locked_on_screen_siblings(
            window_id,
            crate::windows::pid_on_screen_windows_any_layer(self.pid),
        )
    }
}

#[allow(clippy::too_many_arguments)]
fn gather_ax_background_facts_with<O: AxGatherOps>(
    ops: &mut O,
    pid: i32,
    window_id: u32,
    has_element: bool,
    count_competing_keyboard: bool,
    count_locked_siblings: bool,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
    read_target_frame: bool,
) -> AxGatherOutcome {
    let ax_started = ops.now();
    let mut app_unresponsive = false;
    let mut stop: Option<AxIpcStop> = None;
    let mut records = Vec::new();
    let mut all_windows_read = false;
    let mut ax_target = window_id;
    let mut app_hidden = None;
    let mut element = has_element.then_some(ElementAncestry::Unproven);
    let mut focused_window_id = None;
    let mut target_frame = None;

    if ops.has_app() {
        set_phase(phase, GATE_PHASE_AX);
        if cancelled_or_expired(cancel, deadline, ops.now()) {
            stop = Some(AxIpcStop::Timeout);
        }
        if stop.is_none() {
            match ops.ensure_chromium(deadline) {
                ChromiumEnablement::Stopped(AxIpcStop::AppUnresponsive) => {
                    app_unresponsive = true;
                    stop = Some(AxIpcStop::AppUnresponsive);
                }
                ChromiumEnablement::Stopped(AxIpcStop::Timeout) => {
                    stop = Some(AxIpcStop::Timeout);
                }
                _ => {}
            }
        }
        let listed = if stop.is_none() {
            if cancelled_or_expired(cancel, deadline, ops.now()) {
                stop = Some(AxIpcStop::Timeout);
                None
            } else {
                match ops.list_windows(deadline) {
                    Ok(windows) => Some(Ok(windows)),
                    Err(AxListError::Stop(ipc_stop)) => {
                        if ipc_stop == AxIpcStop::AppUnresponsive {
                            app_unresponsive = true;
                        }
                        stop = Some(ipc_stop);
                        None
                    }
                    Err(AxListError::Other(err)) => Some(Err(err)),
                }
            }
        } else {
            None
        };

        if let Some(listed) = listed {
            let read = resolve_ax_window_records_within(
                ops,
                listed,
                window_id,
                count_competing_keyboard,
                read_target_frame,
                |ops| cancelled_or_expired(cancel, deadline, ops.now()),
                |ops, w| ops.read_window_id(w, deadline),
                |ops, w| ops.read_minimized(w, deadline),
                |ops, w| ops.read_minimized_and_frame(w, deadline),
                |ops, forwarded| ops.full_union(forwarded, deadline),
            );
            if let Some(ipc_stop) = read.stop {
                if ipc_stop == AxIpcStop::AppUnresponsive {
                    app_unresponsive = true;
                }
                stop = Some(ipc_stop);
            } else if cancelled_or_expired(cancel, deadline, ops.now())
                && !read.complete
                && read.records.is_empty()
            {
                stop = Some(AxIpcStop::Timeout);
            } else {
                records = read.records;
                all_windows_read = read.complete;
                let reused_focused = read.focused_window;
                let matched_target = read.target_window;
                target_frame = read.target_frame;

                if records.iter().all(|record| record.window_id != window_id) {
                    if cancelled_or_expired(cancel, deadline, ops.now()) {
                        stop = Some(AxIpcStop::Timeout);
                    } else {
                        ax_target = ax_target_window(window_id, &records, || {
                            ops.windows_with_sheets(deadline)
                        });
                    }
                }
                if stop.is_none() {
                    if cancelled_or_expired(cancel, deadline, ops.now()) {
                        stop = Some(AxIpcStop::Timeout);
                    } else {
                        match ops.read_app_hidden(deadline) {
                            Ok(hidden) => app_hidden = hidden,
                            Err(ipc_stop) => {
                                if ipc_stop == AxIpcStop::AppUnresponsive {
                                    app_unresponsive = true;
                                }
                                stop = Some(ipc_stop);
                            }
                        }
                    }
                }
                if stop.is_none() && has_element {
                    if cancelled_or_expired(cancel, deadline, ops.now()) {
                        stop = Some(AxIpcStop::Timeout);
                    } else {
                        match ops.read_element_ancestry(deadline, cancel) {
                            Ok(ancestry) => element = Some(ancestry),
                            Err(ipc_stop) => {
                                if ipc_stop == AxIpcStop::AppUnresponsive {
                                    app_unresponsive = true;
                                }
                                stop = Some(ipc_stop);
                            }
                        }
                    }
                }
                if stop.is_none() {
                    let focused_el = if let Some(reused) = reused_focused {
                        Some(reused)
                    } else if !count_competing_keyboard {
                        let has_headroom = !is_cancelled(cancel)
                            && deadline.is_none_or(|d| {
                                d.saturating_duration_since(ops.now())
                                    >= OPTIONAL_FOCUSED_WINDOW_HEADROOM
                            });
                        if has_headroom {
                            match ops.read_focused_window(deadline) {
                                Ok(win) => win,
                                Err(AxIpcStop::AppUnresponsive) => {
                                    app_unresponsive = true;
                                    stop = Some(AxIpcStop::AppUnresponsive);
                                    None
                                }
                                Err(AxIpcStop::Timeout) => None,
                            }
                        } else {
                            None
                        }
                    } else if cancelled_or_expired(cancel, deadline, ops.now()) {
                        stop = Some(AxIpcStop::Timeout);
                        None
                    } else {
                        match ops.read_focused_window(deadline) {
                            Ok(win) => win,
                            Err(ipc_stop) => {
                                if ipc_stop == AxIpcStop::AppUnresponsive {
                                    app_unresponsive = true;
                                }
                                stop = Some(ipc_stop);
                                None
                            }
                        }
                    };
                    if stop.is_none() {
                        if let Some(focused) = focused_el {
                            if matched_target.as_ref().is_some_and(|t| t == &focused) {
                                focused_window_id = Some(AxWindowId::window(window_id));
                            } else if !cancelled_or_expired(cancel, deadline, ops.now()) {
                                match ops.owning_window_id(&focused, deadline) {
                                    Ok(id) => focused_window_id = id,
                                    Err(AxIpcStop::AppUnresponsive) => {
                                        app_unresponsive = true;
                                        stop = Some(AxIpcStop::AppUnresponsive);
                                    }
                                    Err(AxIpcStop::Timeout) if count_competing_keyboard => {
                                        stop = Some(AxIpcStop::Timeout);
                                    }
                                    Err(AxIpcStop::Timeout) => {}
                                }
                            } else if count_competing_keyboard {
                                stop = Some(AxIpcStop::Timeout);
                            }
                        }
                    }
                }
            }
        }
    }

    if stop.is_some() {
        // Fail closed on any early stop so an unproven target is never admitted.
        records.clear();
        app_hidden = None;
        target_frame = None;
        focused_window_id = None;
        if has_element {
            element = Some(ElementAncestry::Unproven);
        }
    }

    let ax_ms = ops
        .now()
        .saturating_duration_since(ax_started)
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;

    let target = records.iter().find(|record| record.window_id == ax_target);
    let ax_target_exact = target.is_some() && ax_target == window_id && stop.is_none();
    let target_is_key =
        target.is_some() && focused_window_id.is_some_and(|focused| focused.is(window_id));
    let competing_keyboard_destinations = if count_competing_keyboard && stop.is_none() {
        let rows = if target_is_key {
            Vec::new()
        } else {
            set_phase(phase, GATE_PHASE_WINDOWSERVER);
            ops.ax_mapped_window_rows(&records, ax_target)
        };
        competing_destinations_or_unproven(
            count_competing_keyboard_destinations(pid, ax_target, rows, &records, target_is_key),
            all_windows_read,
            target_is_key,
        )
    } else {
        0
    };

    let lock_started = ops.now();
    let mut lock_probe_timed_out = false;
    let remaining_for_lock = |now: Instant| {
        deadline.map_or(DEFAULT_SCREEN_LOCK_BOUND, |d| {
            d.saturating_duration_since(now)
        })
    };
    let probe_bounded = |ops: &mut O, budget: Duration| {
        if budget.is_zero() {
            None
        } else {
            ops.screen_locked_fresh_bounded(budget)
        }
    };
    let ax_timed_out = stop == Some(AxIpcStop::Timeout);
    let screen_locked = if is_cancelled(cancel) {
        lock_probe_timed_out =
            !app_unresponsive && !ax_timed_out && (count_locked_siblings || target.is_none());
        false
    } else if count_locked_siblings {
        let cached = (!app_unresponsive && target.is_some())
            .then(|| ops.screen_locked_if_cached())
            .flatten();
        if let Some(locked) = cached {
            // Reuse a fresh, notification-backed unlocked observation or an
            // active lock/screen-saver signal when AX confirmed the target
            // window is present and responsive, avoiding an uncached
            // `CGSessionCopyCurrentDictionary` probe on a tight post-AX
            // deadline under WindowServer contention.
            locked
        } else {
            let budget = remaining_for_lock(ops.now());
            if budget.is_zero() && ax_timed_out {
                // AX already exhausted the shared deadline; leave `lock_probe_timed_out`
                // false so callers attribute the fail-closed refusal to `ax_timeout`
                // (with `advice: None`) rather than an unattempted lock probe.
                false
            } else {
                set_phase(phase, GATE_PHASE_SESSION_LOCK);
                match probe_bounded(ops, budget) {
                    Some(locked) => locked,
                    None => {
                        lock_probe_timed_out = true;
                        false
                    }
                }
            }
        }
    } else if app_unresponsive {
        set_phase(phase, GATE_PHASE_SESSION_LOCK);
        let budget = remaining_for_lock(ops.now()).min(DEGRADED_SCREEN_LOCK_BOUND);
        probe_bounded(ops, budget).unwrap_or(false)
    } else if target.is_none() {
        let budget = remaining_for_lock(ops.now()).min(DEGRADED_SCREEN_LOCK_BOUND);
        if budget.is_zero() && ax_timed_out {
            // AX already exhausted the shared deadline; do not misattribute the
            // skipped lock probe to `hard_timeout_lock`. Callers still refuse
            // fail-closed on `ipc_stop == Some(AxIpcStop::Timeout)` with `advice: None`.
            false
        } else {
            set_phase(phase, GATE_PHASE_SESSION_LOCK);
            match probe_bounded(ops, budget) {
                Some(locked) => locked,
                None => {
                    lock_probe_timed_out = true;
                    false
                }
            }
        }
    } else {
        set_phase(phase, GATE_PHASE_SESSION_LOCK);
        match ops.screen_locked_cached_bounded(remaining_for_lock(ops.now())) {
            Some(locked) => locked,
            None => {
                lock_probe_timed_out = true;
                false
            }
        }
    };
    let lock_ms = ops
        .now()
        .saturating_duration_since(lock_started)
        .as_millis()
        .min(u128::from(u64::MAX)) as u64;

    let locked_on_screen_siblings = if screen_locked && count_locked_siblings {
        set_phase(phase, GATE_PHASE_WINDOWSERVER);
        ops.locked_on_screen_siblings(window_id)
    } else {
        None
    };

    AxGatherOutcome {
        ax: AxBackgroundFacts {
            ax_window_present: target.is_some(),
            target_minimized: target.and_then(|record| record.minimized),
            app_hidden,
            competing_keyboard_destinations,
            element: element.unwrap_or(ElementAncestry::NotAddressed),
            screen_locked,
            locked_on_screen_siblings,
            app_unresponsive,
        },
        focused_window: focused_window_id,
        ax_target_exact,
        target_frame,
        ipc_stop: stop,
        lock_probe_timed_out,
        ax_ms,
        lock_ms,
    }
}

/// Gather the AX and screen-lock facts for `(pid, window_id)` cooperatively
/// bounded by `deadline` and `cancel`, optionally batching `AXPosition` and
/// `AXSize` alongside `AXMinimized` when `read_target_frame` is `true`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gather_ax_background_facts_within(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    count_competing_keyboard: bool,
    count_locked_siblings: bool,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
    read_target_frame: bool,
) -> AxGatherOutcome {
    super::responsiveness::install_default_messaging_timeout();
    let app_ax = (pid > 0).then(|| Ax::app(pid)).flatten();
    let _reset = app_ax
        .as_ref()
        .filter(|_| deadline.is_some())
        .map(ElementTimeoutReset::new);
    let mut ops = LiveAxGatherOps {
        pid,
        window_id,
        element_ptr,
        app: app_ax.as_ref().map(|ax| **ax),
        cancel,
    };
    gather_ax_background_facts_with(
        &mut ops,
        pid,
        window_id,
        element_ptr.is_some(),
        count_competing_keyboard,
        count_locked_siblings,
        deadline,
        cancel,
        phase,
        read_target_frame,
    )
}

/// Gather the AX and screen-lock facts for `(pid, window_id)` without issuing
/// `describe_window`. Delegates to [`gather_ax_background_facts_within`].
#[cfg(test)]
pub(crate) fn gather_ax_background_facts(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    count_competing_keyboard: bool,
    count_locked_siblings: bool,
) -> (AxBackgroundFacts, Option<AxWindowId>) {
    let outcome = gather_ax_background_facts_within(
        pid,
        window_id,
        element_ptr,
        count_competing_keyboard,
        count_locked_siblings,
        None,
        None,
        None,
        false,
    );
    (outcome.ax, outcome.focused_window)
}

/// Candidate observer-backed `WindowDescription` paired with its cache
/// invalidation token. Accepted only after live AX facts confirm `window_id`
/// belongs to `pid` while the observer stayed connected with unchanged epochs
/// and invalidation token.
struct SpeculativeWindowDescription {
    description: crate::windows::WindowDescription,
    token: (u64, u64),
}

#[allow(clippy::too_many_arguments)]
fn resolve_background_window_with<AxMeta>(
    pid: i32,
    window_id: u32,
    initial_window: Option<crate::windows::WindowDescription>,
    speculative: Option<SpeculativeWindowDescription>,
    gather_ax: impl FnOnce() -> (AxBackgroundFacts, AxMeta),
    still_valid: impl FnOnce((u64, u64)) -> bool,
    invalidate_cached: impl FnOnce(),
    fetch_live: impl FnOnce() -> Option<crate::windows::WindowDescription>,
) -> (
    Option<crate::windows::WindowDescription>,
    AxBackgroundFacts,
    AxMeta,
    bool,
) {
    if let Some(window) = initial_window.filter(|w| w.window_id == window_id) {
        let (ax, meta) = gather_ax();
        return (Some(window), ax, meta, false);
    }
    if let Some(spec) = speculative.filter(|s| {
        s.description.window_id == window_id && s.description.pid == pid && s.description.layer >= 0
    }) {
        let (ax, meta) = gather_ax();
        if ax.ax_window_present
            && !ax.app_unresponsive
            && !ax.screen_locked
            && still_valid(spec.token)
        {
            return (Some(spec.description), ax, meta, true);
        }
        invalidate_cached();
        let described = fetch_live();
        return (described, ax, meta, false);
    }
    let described = fetch_live();
    let (ax, meta) = gather_ax();
    (described, ax, meta, false)
}

/// Outcome of [`gather_background_facts_within`].
pub(crate) struct GatheredBackgroundFacts {
    pub(crate) facts: BackgroundTargetFacts,
    pub(crate) window: Option<crate::windows::WindowDescription>,
    pub(crate) focused_window: Option<AxWindowId>,
    pub(crate) ax_target_exact: bool,
    pub(crate) ipc_stop: Option<AxIpcStop>,
    pub(crate) ws_timed_out: bool,
    pub(crate) lock_probe_timed_out: bool,
    pub(crate) ax_ms: u64,
    pub(crate) lock_ms: u64,
}

/// Gather background-input facts cooperatively bounded by `deadline`, `cancel`,
/// and `phase`, coalescing concurrent live `describe_window` lookups on miss.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gather_background_facts_within(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    count_competing_keyboard: bool,
    count_locked_siblings: bool,
    initial_window: Option<crate::windows::WindowDescription>,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
) -> GatheredBackgroundFacts {
    gather_background_facts_with_cache_within(
        pid,
        window_id,
        element_ptr,
        count_competing_keyboard,
        count_locked_siblings,
        initial_window,
        false,
        deadline,
        cancel,
        phase,
    )
}

/// Like [`gather_background_facts_within`], optionally reusing a fresh
/// observer-backed `WindowDescriptionCache` entry when `allow_cached_window` is
/// `true`, lifecycle observers and the target `pid`'s geometry `AXObserver` are
/// installed and connected, `cached.pid == pid`, and live `AXWindows` in the
/// same call confirms `window_id` belongs to `pid` with unchanged epochs and
/// cache invalidation token. On a miss, uses `describe_window_coalesced` so
/// concurrent `px_frame` and `gate` lookups share one WindowServer IPC.
#[allow(clippy::too_many_arguments)]
pub(crate) fn gather_background_facts_with_cache_within(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
    count_competing_keyboard: bool,
    count_locked_siblings: bool,
    initial_window: Option<crate::windows::WindowDescription>,
    allow_cached_window: bool,
    deadline: Option<Instant>,
    cancel: Option<&AtomicBool>,
    phase: Option<&AtomicU8>,
) -> GatheredBackgroundFacts {
    let mut snap_before = None;
    let mut expected_obs_gen = None;
    let speculative = if allow_cached_window
        && initial_window
            .as_ref()
            .is_none_or(|w| w.window_id != window_id)
        && pid > 0
        && !count_locked_siblings
    {
        let snap = cua_driver_core::desktop_state::desktop().snapshot();
        if snap.connected {
            crate::events::active_geometry_observer_generation(pid as u32).and_then(
                |observer_gen| {
                    crate::windows::observer_backed_cached_window_description(
                        window_id,
                        pid as u32,
                        observer_gen,
                    )
                    .filter(|(desc, _)| {
                        desc.window_id == window_id && desc.pid == pid && desc.layer >= 0
                    })
                    .map(|(description, token)| {
                        snap_before = Some(snap);
                        expected_obs_gen = Some(observer_gen);
                        SpeculativeWindowDescription { description, token }
                    })
                },
            )
        } else {
            None
        }
    } else {
        None
    };

    let ws_timed_out = std::cell::Cell::new(false);
    let (window, ax, meta, _window_from_cache) = resolve_background_window_with(
        pid,
        window_id,
        initial_window,
        speculative,
        || {
            if ws_timed_out.get() {
                return (
                    AxBackgroundFacts {
                        ax_window_present: false,
                        target_minimized: None,
                        app_hidden: None,
                        competing_keyboard_destinations: 0,
                        element: if element_ptr.is_some() {
                            ElementAncestry::Unproven
                        } else {
                            ElementAncestry::NotAddressed
                        },
                        screen_locked: false,
                        locked_on_screen_siblings: None,
                        app_unresponsive: false,
                    },
                    (None, false, None, false, 0, 0),
                );
            }
            let outcome = gather_ax_background_facts_within(
                pid,
                window_id,
                element_ptr,
                count_competing_keyboard,
                count_locked_siblings,
                deadline,
                cancel,
                phase,
                false,
            );
            (
                outcome.ax,
                (
                    outcome.focused_window,
                    outcome.ax_target_exact,
                    outcome.ipc_stop,
                    outcome.lock_probe_timed_out,
                    outcome.ax_ms,
                    outcome.lock_ms,
                ),
            )
        },
        |token| {
            let (Some(before), Some(observer_gen)) = (snap_before, expected_obs_gen) else {
                return false;
            };
            let after = cua_driver_core::desktop_state::desktop().snapshot();
            after.connected
                && after.epoch == before.epoch
                && after.windows_epoch == before.windows_epoch
                && crate::events::active_geometry_observer_generation(pid as u32)
                    == Some(observer_gen)
                && crate::windows::window_description_invalidation_token(window_id) == token
        },
        || crate::windows::invalidate_window_description(window_id),
        || {
            set_phase(phase, GATE_PHASE_WINDOWSERVER);
            if cancelled_or_expired(cancel, deadline, Instant::now()) {
                ws_timed_out.set(true);
                return None;
            }
            match describe_window_coalesced_within(window_id, deadline) {
                crate::event_cache::Bounded::Ready(desc) => desc,
                crate::event_cache::Bounded::TimedOut => {
                    ws_timed_out.set(true);
                    None
                }
            }
        },
    );
    let (focused_window, ax_target_exact, ipc_stop, lock_probe_timed_out, ax_ms, lock_ms) = meta;
    GatheredBackgroundFacts {
        facts: assemble_background_facts(pid, window.as_ref(), ax),
        window,
        focused_window,
        ax_target_exact,
        ipc_stop,
        ws_timed_out: ws_timed_out.get(),
        lock_probe_timed_out,
        ax_ms,
        lock_ms,
    }
}

/// The pid's on-screen windows other than the target, on every layer and of
/// any size, from
/// WindowServer alone; `None` when the target itself is not among them. A
/// floating panel or other raised surface can be the key window, and under a
/// lock nothing tells which surfaces can take keys, so each one counts.
pub(crate) fn locked_on_screen_siblings(
    window_id: u32,
    on_screen: impl IntoIterator<Item = crate::windows::WindowInfo>,
) -> Option<usize> {
    let mut target_on_screen = false;
    let mut siblings = 0;
    for window in on_screen {
        if window.window_id == window_id {
            target_on_screen = true;
        } else {
            siblings += 1;
        }
    }
    target_on_screen.then_some(siblings)
}

#[cfg(test)]
mod tests {
    use super::{
        ax_target_window, competing_destinations_or_unproven,
        count_competing_keyboard_destinations, detached_menu, find_lister, parentless_menu,
        resolve_ax_window_records_with, resolve_owning_window, AxWindowId, AxWindowRecord,
        WindowServerRow,
    };

    #[test]
    fn target_only_ax_fast_path_skips_union_and_sibling_minimized_reads() {
        use std::cell::RefCell;

        let id_reads = RefCell::new(Vec::new());
        let minimized_reads = RefCell::new(Vec::new());
        let read = resolve_ax_window_records_with::<u32, &'static str>(
            Ok(vec![10, 20, 30]),
            20,
            false,
            |&w| {
                id_reads.borrow_mut().push(w);
                Some(w)
            },
            |&w| {
                minimized_reads.borrow_mut().push(w);
                Some(false)
            },
            |_| panic!("full union (AXChildren/etc.) must not run when target is in AXWindows"),
        );
        assert_eq!(read.records.len(), 1);
        assert_eq!(read.records[0].window_id, 20);
        assert_eq!(read.records[0].minimized, Some(false));
        assert!(read.focused_window.is_none());
        // Stops as soon as target 20 is matched (never inspects trailing sibling 30)
        // and reads AXMinimized only for target 20.
        assert_eq!(*id_reads.borrow(), vec![10, 20]);
        assert_eq!(*minimized_reads.borrow(), vec![20]);

        // When target is absent from AXWindows, falls back to full union with
        // already-resolved ids forwarded and reuses `AXFocusedWindow`.
        let fallback_minimized = RefCell::new(Vec::new());
        let mut union_called = false;
        let fallback = resolve_ax_window_records_with::<u32, &'static str>(
            Ok(vec![10, 30]),
            99,
            false,
            |&w| Some(w),
            |&w| {
                fallback_minimized.borrow_mut().push(w);
                Some(false)
            },
            |forwarded| {
                union_called = true;
                assert_eq!(
                    forwarded,
                    Ok(vec![(10, Some(Some(10))), (30, Some(Some(30)))])
                );
                (vec![(10, Some(10)), (99, Some(99))], true, Some("focused"))
            },
        );
        assert!(union_called);
        assert_eq!(fallback.focused_window, Some("focused"));
        assert!(fallback.complete);
        assert_eq!(*fallback_minimized.borrow(), vec![99]);

        // When `count_competing_keyboard` is true, always runs full union and
        // reads `AXMinimized` for every mapped window without re-calling
        // `_AXUIElementGetWindow`.
        let mut comp_union_called = false;
        let comp_minimized = RefCell::new(Vec::new());
        let comp = resolve_ax_window_records_with::<u32, &'static str>(
            Ok(vec![10, 20]),
            20,
            true,
            |_| panic!("must not pre-scan window ids when count_competing_keyboard is true"),
            |&w| {
                comp_minimized.borrow_mut().push(w);
                Some(w == 10)
            },
            |forwarded| {
                comp_union_called = true;
                assert_eq!(forwarded, Ok(vec![(10, None), (20, None)]));
                (
                    vec![(10, Some(10)), (20, Some(20))],
                    true,
                    Some("focused-20"),
                )
            },
        );
        assert!(comp_union_called);
        assert_eq!(comp.records.len(), 2);
        assert_eq!(*comp_minimized.borrow(), vec![10, 20]);
        assert_eq!(comp.focused_window, Some("focused-20"));
    }
    use crate::ax::bindings::union_ax_windows;
    use cua_driver_core::background_input::{
        decide_background_input, refusal_codes, BackgroundAction, BackgroundInputDecision,
        BackgroundTargetFacts, ElementAncestry, ExactWindowTarget, WindowServerOwnership,
    };

    /// A fake AX window element: (AXRole, `_AXUIElementGetWindow`).
    type FakeWindow = (&'static str, Option<u32>);

    /// The background-input decision for `requested` when `AXWindows` lists
    /// `listed` and the app's `AXChildren` / `AXFocusedWindow` / `AXMainWindow`
    /// expose `exposed`, on the current Space, with `focused` as the app's
    /// focused window. Mirrors the record and facts path of
    /// `gather_background_facts`.
    fn decide_for(
        requested: u32,
        listed: &[u32],
        exposed: Vec<FakeWindow>,
        focused: u32,
        action: BackgroundAction,
    ) -> BackgroundInputDecision {
        // On the current Space the off-Space probe declines.
        let windows = union_ax_windows(
            listed.iter().map(|&id| ("AXWindow", Some(id))).collect(),
            exposed.into_iter(),
            |w: &FakeWindow| w.1,
            |w: &FakeWindow| (w.0 == "AXWindow").then_some(w.1).flatten(),
            Some(requested),
            |_| None,
        );
        let records: Vec<AxWindowRecord> = windows
            .iter()
            .filter_map(|w| w.1)
            .map(|window_id| AxWindowRecord {
                window_id,
                minimized: Some(false),
            })
            .collect();
        let ax_target = ax_target_window(requested, &records, Vec::new);
        let target = records.iter().find(|r| r.window_id == ax_target);
        let facts = BackgroundTargetFacts {
            window_server: WindowServerOwnership::SamePid,
            ax_window_present: target.is_some(),
            target_minimized: target.and_then(|r| r.minimized),
            app_hidden: Some(false),
            // Every AX-mapped window is a visible layer-0 WindowServer row of
            // the same app; the requested window is key only when focused.
            competing_keyboard_destinations: count_competing_keyboard_destinations(
                42,
                ax_target,
                records.iter().map(|r| WindowServerRow {
                    pid: 42,
                    window_id: r.window_id,
                    visible: true,
                }),
                &records,
                target.is_some() && focused == requested,
            ),
            element: ElementAncestry::NotAddressed,
            screen_locked: false,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
        };
        decide_background_input(
            ExactWindowTarget {
                pid: 42,
                window_id: requested.into(),
            },
            &facts,
            action,
        )
    }

    const KEYBOARD_ACTIONS: [BackgroundAction; 2] =
        [BackgroundAction::InsertText, BackgroundAction::GenericKey];

    /// Some apps (LibreOffice's reused document frame) expose an on-screen
    /// window through `AXChildren` / `AXFocusedWindow` / `AXMainWindow` with an
    /// exact CGWindowID match while leaving it out of `AXWindows`. The snapshot
    /// sees that window, so keyboard input to it must not be refused as
    /// `off_space_or_ax_unresolved`.
    #[test]
    fn a_window_exposed_outside_ax_windows_with_its_exact_id_is_allowed() {
        for action in KEYBOARD_ACTIONS {
            let decision = decide_for(7, &[], vec![("AXWindow", Some(7))], 7, action);
            assert!(decision.is_execute(), "{action:?}: {decision:?}");
            let decision = decide_for(
                7,
                &[],
                vec![("AXMenuBar", None), ("AXWindow", Some(7))],
                7,
                action,
            );
            assert!(decision.is_execute(), "{action:?}: {decision:?}");
        }
    }

    /// A different window of the same app never stands in for the requested
    /// one, wherever AX exposes it.
    #[test]
    fn a_sibling_window_still_refuses_as_off_space_or_ax_unresolved() {
        for action in KEYBOARD_ACTIONS {
            for (listed, exposed) in [
                (&[][..], vec![("AXWindow", Some(8))]),
                (&[8][..], vec![("AXWindow", Some(8)), ("AXGroup", Some(7))]),
                (&[8][..], vec![]),
            ] {
                let decision = decide_for(7, listed, exposed, 8, action);
                let BackgroundInputDecision::Refuse(refusal) = decision else {
                    panic!("{action:?}: a sibling must not unlock input, got {decision:?}");
                };
                assert_eq!(refusal.code, refusal_codes::OFF_SPACE_OR_AX_UNRESOLVED);
            }
        }
    }

    /// An app may leave several on-screen windows out of `AXWindows` and
    /// expose them only through `AXChildren` / `AXFocusedWindow`. Keyboard
    /// input to the unfocused one must still see the focused sibling as a
    /// competing key destination instead of executing.
    #[test]
    fn an_unlisted_focused_sibling_makes_an_unlisted_target_ambiguous() {
        for action in KEYBOARD_ACTIONS {
            let decision = decide_for(
                7,
                &[],
                vec![("AXWindow", Some(7)), ("AXWindow", Some(8))],
                8,
                action,
            );
            let BackgroundInputDecision::Refuse(refusal) = decision else {
                panic!("{action:?}: an unlisted focused sibling must refuse, got {decision:?}");
            };
            assert_eq!(refusal.code, refusal_codes::SAME_PID_KEYBOARD_AMBIGUITY);
            // The same windows, focused on the target, are unambiguous.
            let decision = decide_for(
                7,
                &[],
                vec![("AXWindow", Some(8)), ("AXWindow", Some(7))],
                7,
                action,
            );
            assert!(decision.is_execute(), "{action:?}: {decision:?}");
        }
    }

    /// A window set AX could not read in full may be missing a sibling, so
    /// it counts as one competing destination unless the target is key.
    #[test]
    fn an_incomplete_window_set_is_ambiguous_unless_the_target_is_key() {
        assert_eq!(competing_destinations_or_unproven(0, true, false), 0);
        assert_eq!(competing_destinations_or_unproven(2, true, false), 2);
        assert_eq!(competing_destinations_or_unproven(0, false, false), 1);
        assert_eq!(competing_destinations_or_unproven(3, false, false), 3);
        assert_eq!(competing_destinations_or_unproven(0, false, true), 0);
    }

    /// A fake AX node: (role, AXParent index, CGWindowID).
    type FakeNode = (&'static str, Option<usize>, Option<u32>);

    fn ids(tree: &[FakeNode], start: usize) -> Option<AxWindowId> {
        resolve_owning_window(
            start,
            8,
            |&index| Some(tree[index].0.to_owned()),
            |&index| tree[index].1,
            |&index| tree[index].2,
        )
    }

    fn resolve(tree: &[FakeNode], start: usize) -> Option<u32> {
        ids(tree, start).map(|window| window.root)
    }

    #[test]
    fn locked_siblings_count_every_window_beside_an_on_screen_target() {
        use crate::windows::{WindowBounds, WindowInfo};
        let window = |window_id, layer, size| WindowInfo {
            window_id,
            pid: 42,
            app_name: String::new(),
            title: String::new(),
            bounds: WindowBounds {
                x: 0.0,
                y: 0.0,
                width: size,
                height: size,
            },
            layer,
            z_index: None,
            is_on_screen: true,
            current_space_id: None,
            on_current_space: None,
            space_ids: None,
            kind: Default::default(),
        };
        let sole = [window(7, 0, 400.0)];
        assert_eq!(super::locked_on_screen_siblings(7, sole.clone()), Some(0));
        let mut tiny = sole.to_vec();
        tiny.push(window(9, 0, 1.0));
        assert_eq!(super::locked_on_screen_siblings(7, tiny), Some(1));
        let mut panel = sole.to_vec();
        panel.push(window(8, 3, 400.0));
        assert_eq!(super::locked_on_screen_siblings(7, panel), Some(1));
        let mut two = sole.to_vec();
        two.push(window(10, 0, 400.0));
        assert_eq!(super::locked_on_screen_siblings(7, two), Some(1));
        assert_eq!(super::locked_on_screen_siblings(11, sole), None);
    }

    #[test]
    fn menu_bar_item_is_proven_only_through_the_app_menu_bar() {
        use super::element_ancestry;
        use cua_driver_core::background_input::ElementAncestry::*;
        assert_eq!(element_ancestry(None, true, false, 7), ProvenDescendant);
        assert_eq!(element_ancestry(None, false, false, 7), Unproven);
        let window = |id| Some(AxWindowId::window(id));
        assert_eq!(
            element_ancestry(window(7), false, false, 7),
            ProvenDescendant
        );
        assert_eq!(
            element_ancestry(window(8), true, false, 7),
            OutsideTargetWindow
        );
    }

    #[test]
    fn a_listed_detached_menu_item_is_proven_for_semantic_actions_only() {
        use super::element_ancestry;
        use cua_driver_core::background_input::ElementAncestry::*;
        assert_eq!(element_ancestry(None, false, true, 7), ProvenSemanticOnly);
        let window = |id| Some(AxWindowId::window(id));
        assert_eq!(
            element_ancestry(window(7), false, true, 7),
            ProvenDescendant
        );
        assert_eq!(
            element_ancestry(window(8), false, true, 7),
            OutsideTargetWindow
        );
    }

    /// A fake AX tree for the subtree search: each node's children. Panics if
    /// the search asks for children with no room left for them.
    fn listed(tree: &[&[usize]], target: usize, max_nodes: usize) -> bool {
        find_lister(
            [0],
            &target,
            |&i, max| {
                assert!(max > 0, "children read after the budget is full");
                tree[i].iter().copied().take(max).collect()
            },
            max_nodes,
        )
        .is_some()
    }

    #[test]
    fn a_menu_is_found_only_under_the_window_within_the_budget() {
        // CatalystProfile as measured: window 0 > root group 1 > the menu 3,
        // beside the form 2 and its button 4. Node 5 is another window's menu.
        let tree: &[&[usize]] = &[&[1], &[2, 3], &[4], &[], &[], &[]];
        assert!(listed(tree, 3, 4096));
        assert!(!listed(tree, 5, 4096), "a menu the window does not list");
        assert!(
            listed(tree, 3, 4),
            "the budget counts every element taken in"
        );
        assert!(!listed(tree, 3, 3), "an exhausted budget is not a proof");
        let cycle: &[&[usize]] = &[&[1], &[0]];
        assert!(!listed(cycle, 2, 16), "a cycle ends at the budget");
        let wide: &[&[usize]] = &[&[1, 2, 3, 4, 5]];
        let asked = std::cell::Cell::new(0);
        let found = find_lister(
            [0],
            &5,
            |&i: &usize, max| {
                asked.set(asked.get().max(max));
                wide.get(i)
                    .map_or(vec![], |c| c.iter().copied().take(max).collect())
            },
            3,
        );
        assert_eq!(found, None, "a child past the budget is never read");
        assert_eq!(asked.get(), 2, "children are read only up to the room left");
    }

    /// Windows 0 and 1 of one app: the search names the element that lists the
    /// menu, and takes in both windows level by level.
    #[test]
    fn the_lister_of_a_menu_is_found_across_windows() {
        let tree: &[&[usize]] = &[&[2, 3], &[4], &[5, 6], &[], &[7], &[], &[], &[]];
        let lister = |target, max| {
            let children = |&i: &usize, max| tree[i].iter().copied().take(max).collect();
            find_lister([0, 1], &target, children, max)
        };
        assert_eq!(lister(4, 4096), Some(1));
        assert_eq!(lister(7, 4096), Some(4));
        assert_eq!(lister(9, 4096), None);
        assert_eq!(lister(4, 5), Some(1), "a shallow menu precedes deep pages");
        assert_eq!(lister(4, 4), None);
    }

    #[test]
    fn a_menu_that_names_another_window_is_not_detached() {
        // (role, AXParent, the window the menu's own AXWindow names)
        let nodes = [
            ("AXMenuItem", Some(1), None),
            // Absent or unreadable: names nothing.
            ("AXMenu", None, None),
            ("AXMenuItem", Some(3), None),
            ("AXMenu", None, Some(7)),
            ("AXMenuItem", Some(5), None),
            ("AXMenu", None, Some(8)),
            // An AppKit pop-up or menu bar menu hangs off a parent.
            ("AXMenuItem", Some(7), None),
            ("AXMenu", Some(8), None),
            ("AXMenuBarItem", None, None),
        ];
        let detached = |item: usize| {
            detached_menu(
                item,
                |&i| Some(nodes[i].0.to_owned()),
                |&i| nodes[i].1,
                |&i| nodes[i].2.is_some_and(|window| window != 7),
            )
        };
        assert_eq!(detached(0), Some(1));
        assert_eq!(detached(2), Some(3), "a menu that names the target");
        assert_eq!(detached(4), None, "a menu that names a sibling window");
        assert_eq!(detached(6), None, "a menu under a menu bar item");
    }

    #[test]
    fn a_sheets_own_id_is_judged_as_the_window_it_is_attached_to() {
        use super::ax_target_window;
        let records = [ax_window(167, Some(false)), ax_window(200, Some(false))];
        let sheets = || vec![(167, vec![15304]), (200, vec![])];
        // Finder's Go to Folder sheet 15304 on window 167.
        assert_eq!(ax_target_window(15304, &records, sheets), 167);
        // A listed window never reads sheets; an unknown id stays itself.
        assert_eq!(
            ax_target_window(200, &records, || panic!("no sheet read")),
            200
        );
        assert_eq!(ax_target_window(999, &records, sheets), 999);
        // Two windows claiming one sheet prove nothing.
        let shared = || vec![(167, vec![15304]), (200, vec![15304])];
        assert_eq!(ax_target_window(15304, &records, shared), 15304);
    }

    #[test]
    fn a_sheet_request_proves_only_sheet_elements() {
        use super::element_ancestry;
        use cua_driver_core::background_input::ElementAncestry::*;
        // Window 167, its sheet 15304, and a button in each.
        let tree = [
            ("AXWindow", None, Some(167)),
            ("AXSheet", Some(0), Some(15304)),
        ];
        let in_sheet = ids(&tree, 1);
        let in_parent = ids(&tree, 0);
        assert_eq!(in_sheet, Some(AxWindowId::sheet(15304, 167)));
        // Addressed to the sheet: its own controls only, never the parent's.
        assert_eq!(
            element_ancestry(in_sheet, false, false, 15304),
            ProvenDescendant
        );
        assert_eq!(
            element_ancestry(in_parent, false, false, 15304),
            OutsideTargetWindow
        );
        // Addressed to the parent: the sheet is modal to it and counts.
        assert_eq!(
            element_ancestry(in_sheet, false, false, 167),
            ProvenDescendant
        );
        assert_eq!(
            element_ancestry(in_parent, false, false, 167),
            ProvenDescendant
        );
        // Another window is outside both.
        assert_eq!(
            element_ancestry(Some(AxWindowId::window(200)), false, false, 15304),
            OutsideTargetWindow
        );
    }

    /// A fake AX node for the sheet-block checks: (role, AXParent index).
    type SheetNode = (&'static str, Option<usize>);

    fn blocked(tree: &[SheetNode], start: usize) -> Option<bool> {
        blocked_with_absent_parent(tree, start, |&i| tree[i].1.is_none())
    }

    fn blocked_with_absent_parent(
        tree: &[SheetNode],
        start: usize,
        parent_absent: impl Fn(&usize) -> bool,
    ) -> Option<bool> {
        inspect(tree, start, parent_absent).map(|target| target == super::SheetTarget::Blocked)
    }

    fn inspect(
        tree: &[SheetNode],
        start: usize,
        parent_absent: impl Fn(&usize) -> bool,
    ) -> Option<super::SheetTarget<usize>> {
        inspect_listed(tree, start, parent_absent, |_| None)
    }

    fn inspect_listed(
        tree: &[SheetNode],
        start: usize,
        parent_absent: impl Fn(&usize) -> bool,
        lister: impl Fn(&usize) -> Option<usize>,
    ) -> Option<super::SheetTarget<usize>> {
        super::inspect_ancestry(
            start,
            |&i| (tree[i].0 != "?").then(|| tree[i].0.to_owned()),
            |&i| tree[i].1,
            |i, attr| attr == "AXParent" && parent_absent(i),
            lister,
            |&i| Some((0..tree.len()).filter(|&c| tree[c].1 == Some(i)).collect()),
        )
    }

    #[test]
    fn only_an_unblocked_web_descendant_supplies_a_page_window() {
        let clear = |web_window| {
            let sheet = None;
            super::SheetTarget::Clear(super::Host { web_window, sheet })
        };
        let tree = [
            ("AXWindow", None),
            ("AXWebArea", Some(0)),
            ("AXButton", Some(1)),
            ("AXButton", Some(0)),
            ("AXSheet", Some(0)),
        ];
        assert_eq!(inspect(&tree[..4], 2, |_| false), Some(clear(Some(0))));
        // A web sibling is not an ancestor of a browser toolbar button.
        assert_eq!(inspect(&tree[..4], 3, |_| false), Some(clear(None)));
        assert_eq!(blocked(&tree, 2), Some(true));
    }

    /// #10318: an alert button addressed through the window, or through the
    /// sheet the alert is attached to, closes the alert's own sheet.
    #[test]
    fn a_clear_element_names_the_nearest_sheet_around_it() {
        let tree = [
            ("AXWindow", None),
            ("AXSheet", Some(0)),
            ("AXButton", Some(0)),
            ("AXSheet", Some(1)),
            ("AXGroup", Some(3)),
            ("AXButton", Some(4)),
        ];
        let sheet_of = |tree, start| match inspect(tree, start, |_| false) {
            Some(super::SheetTarget::Clear(host)) => host.sheet,
            other => panic!("{other:?}"),
        };
        assert_eq!(sheet_of(&tree, 5), Some(3));
        assert_eq!(sheet_of(&[tree[0], ("AXButton", Some(0))], 1), None);
    }

    #[test]
    fn a_sheet_blocks_the_parent_windows_controls_but_not_its_own() {
        let tree = [
            ("AXWindow", None),
            ("AXButton", Some(0)),
            ("AXSheet", Some(0)),
            ("AXButton", Some(2)),
        ];
        assert_eq!(blocked(&tree, 1), Some(true));
        assert_eq!(blocked(&tree, 3), Some(false));
    }

    #[test]
    fn a_window_without_a_sheet_blocks_nothing() {
        let tree = [
            ("AXWindow", None),
            ("AXGroup", Some(0)),
            ("AXButton", Some(1)),
        ];
        assert_eq!(blocked(&tree, 2), Some(false));
    }

    #[test]
    fn a_nested_sheet_blocks_the_sheet_under_it() {
        let tree = [
            ("AXWindow", None),
            ("AXSheet", Some(0)),
            ("AXButton", Some(1)),
            ("AXSheet", Some(1)),
            ("AXButton", Some(3)),
        ];
        assert_eq!(blocked(&tree, 2), Some(true));
        assert_eq!(blocked(&tree, 4), Some(false));
    }

    #[test]
    fn app_menu_items_are_not_behind_a_window_sheet() {
        let tree = [
            ("AXApplication", None),
            ("AXMenuBar", Some(0)),
            ("AXMenuBarItem", Some(1)),
            ("AXMenu", Some(2)),
            ("AXMenuItem", Some(3)),
            ("AXWindow", Some(0)),
            ("AXSheet", Some(5)),
        ];
        assert_eq!(blocked(&tree, 4), Some(false));
        let context_menu = [("AXMenu", None), ("AXMenuItem", Some(0))];
        assert_eq!(blocked(&context_menu, 1), Some(false));
    }

    #[test]
    fn unreadable_or_cyclic_ancestry_is_not_proven_clear() {
        let unreadable = [("AXWindow", None), ("?", Some(0)), ("AXButton", Some(1))];
        assert_eq!(blocked(&unreadable, 2), None);
        let orphan = [("AXButton", None)];
        assert_eq!(blocked(&orphan, 0), None);
        let cycle = [("AXGroup", Some(1)), ("AXGroup", Some(0))];
        assert_eq!(blocked(&cycle, 0), None);
        // A menu whose AXParent read failed and that no window lists may
        // belong to the blocked window.
        let menu = [("AXMenu", None), ("AXMenuItem", Some(0))];
        assert_eq!(blocked_with_absent_parent(&menu, 1, |_| false), None);
    }

    /// Chrome's native `<select>` menu: its `AXParent` read fails, and the
    /// window lists it.
    #[test]
    fn a_menu_with_an_unreadable_parent_is_judged_where_it_is_listed() {
        let tree = [
            ("AXWindow", None),
            ("AXMenu", None),
            ("AXMenuItem", Some(1)),
            ("AXSheet", Some(0)),
        ];
        let at = |nodes: &[SheetNode], lister: usize| {
            inspect_listed(nodes, 2, |_| false, |&menu| (menu == 1).then_some(lister))
        };
        let clear = |sheet| {
            let web_window = None;
            Some(super::SheetTarget::Clear(super::Host { web_window, sheet }))
        };
        assert_eq!(at(&tree[..3], 0), clear(None));
        // A sheet over the listing window covers it, but not a sheet's own menu.
        assert_eq!(at(&tree, 0), Some(super::SheetTarget::Blocked));
        assert_eq!(at(&tree, 3), clear(Some(3)));
        // Only a menu is looked up by what lists it.
        let button = [("AXWindow", None), ("AXGroup", None), ("AXButton", Some(1))];
        assert_eq!(at(&button, 0), None);
    }

    #[test]
    fn window_maps_to_itself() {
        assert_eq!(resolve(&[("AXWindow", None, Some(167))], 0), Some(167));
    }

    #[test]
    fn sheet_maps_to_the_window_it_is_attached_to() {
        // Open panel sheet 172 attached to window 167 (issue #4392).
        let tree = [
            ("AXWindow", None, Some(167)),
            ("AXSheet", Some(0), Some(172)),
        ];
        assert_eq!(resolve(&tree, 1), Some(167));
    }

    #[test]
    fn go_to_folder_field_belongs_to_its_open_panel_and_root() {
        use super::element_ancestry;
        use cua_driver_core::background_input::ElementAncestry::*;
        let tree = [
            ("AXWindow", None, Some(167)),
            ("AXSheet", Some(0), Some(172)),
            ("AXSheet", Some(1), Some(180)),
        ];
        assert_eq!(resolve(&tree, 2), Some(167));
        let field = ids(&tree, 2);
        assert_eq!(field.map(|window| window.own), Some(180));
        for target in [180, 172, 167] {
            assert_eq!(
                element_ancestry(field, false, false, target),
                ProvenDescendant
            );
        }
        assert_eq!(
            element_ancestry(field, false, false, 181),
            OutsideTargetWindow
        );
        assert_eq!(
            element_ancestry(ids(&tree, 1), false, false, 180),
            OutsideTargetWindow
        );
        let orphan = [
            ("AXSheet", None, Some(172)),
            ("AXSheet", Some(0), Some(180)),
        ];
        assert_eq!(
            element_ancestry(ids(&orphan, 1), false, false, 172),
            OutsideTargetWindow
        );
    }

    #[test]
    fn sheet_without_a_proven_parent_window_keeps_its_own_id() {
        // A top-level consent sheet whose parent is the application, and a
        // sheet whose parent cannot be read, never resolve to another window.
        let tree = [
            ("AXApplication", None, None),
            ("AXSheet", Some(0), Some(172)),
        ];
        assert_eq!(resolve(&tree, 1), Some(172));
        assert_eq!(resolve(&[("AXSheet", None, Some(172))], 0), Some(172));
    }

    #[test]
    fn sheet_chain_is_bounded() {
        let tree = [
            ("AXSheet", Some(1), Some(172)),
            ("AXSheet", Some(0), Some(173)),
        ];
        assert_eq!(resolve(&tree, 0), Some(172));
    }

    /// A fake AX node for the menu checks: (role, AXParent index).
    type MenuNode = (&'static str, Option<usize>);

    fn menu_of(tree: &[MenuNode], item: usize) -> Option<usize> {
        parentless_menu(item, |&i| Some(tree[i].0.to_owned()), |&i| tree[i].1)
    }

    #[test]
    fn only_items_of_a_menu_with_no_parent_qualify() {
        let tree: &[MenuNode] = &[
            // CatalystProfile as measured: the menu has no AXParent.
            ("AXMenu", None),
            ("AXMenuItem", Some(0)),
            // An AppKit pop-up: the menu's parent is the button.
            ("AXPopUpButton", None),
            ("AXMenu", Some(2)),
            ("AXMenuItem", Some(3)),
            // A menu under the application.
            ("AXApplication", None),
            ("AXMenu", Some(5)),
            ("AXMenuItem", Some(6)),
            ("AXButton", Some(0)),
        ];
        assert_eq!(menu_of(tree, 1), Some(0));
        assert_eq!(menu_of(tree, 4), None, "AppKit pop-up");
        assert_eq!(menu_of(tree, 7), None, "a menu under the application");
        assert_eq!(menu_of(tree, 0), None, "the menu itself is not an item");
        assert_eq!(menu_of(tree, 8), None, "not a menu item");
        assert_eq!(
            parentless_menu(1, |_| None, |&i| tree[i].1),
            None,
            "unreadable role"
        );
    }

    fn ax_window(window_id: u32, minimized: Option<bool>) -> AxWindowRecord {
        AxWindowRecord {
            window_id,
            minimized,
        }
    }

    fn rows<const N: usize>(rows: [(i32, u32); N]) -> Vec<WindowServerRow> {
        rows.into_iter()
            .map(|(pid, window_id)| WindowServerRow {
                pid,
                window_id,
                visible: true,
            })
            .collect()
    }

    #[test]
    fn compositor_surfaces_do_not_create_keyboard_ambiguity() {
        let rows = rows([(42, 10), (42, 11), (42, 12), (42, 13), (42, 14), (42, 15)]);
        let records = [ax_window(10, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, false),
            0
        );
    }

    #[test]
    fn independently_mapped_sibling_remains_ambiguous() {
        let rows = rows([(42, 10), (42, 11)]);
        let records = [ax_window(10, Some(false)), ax_window(11, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, false),
            1
        );
    }

    #[test]
    fn minimized_mapped_sibling_is_not_a_keyboard_destination() {
        let rows = rows([(42, 10), (42, 11)]);
        let records = [ax_window(10, Some(false)), ax_window(11, Some(true))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, false),
            0
        );
    }

    #[test]
    fn unmapped_window_server_sibling_is_not_a_keyboard_destination() {
        let rows = rows([(42, 10), (42, 99), (7, 11)]);
        let records = [ax_window(10, Some(false)), ax_window(11, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, false),
            0
        );
    }

    #[test]
    fn off_screen_mapped_sibling_is_not_a_keyboard_destination() {
        // LibreOffice lists `VCL ImplGetDefaultWindow` in AXWindows, but it is
        // ordered out and can never be the key window (bench CDB-S02).
        let mut rows = rows([(42, 10), (42, 11)]);
        rows[1].visible = false;
        let records = [ax_window(10, Some(false)), ax_window(11, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, false),
            0
        );
    }

    #[test]
    fn a_proven_key_target_has_no_competing_destination() {
        // Chrome with its omnibox popup open: the popup is visible and
        // AX-mapped, but the browser window stays key (bench CDB-G04).
        let rows = rows([(42, 10), (42, 11)]);
        let records = [ax_window(10, Some(false)), ax_window(11, Some(false))];

        assert_eq!(
            count_competing_keyboard_destinations(42, 10, rows, &records, true),
            0
        );
    }

    #[test]
    fn gather_ax_within_enforces_deadline_cfequal_and_bounded_lock_probe() {
        use super::{
            gather_ax_background_facts_with, AxGatherOps, AxListError, AxWindowId, AxWindowRecord,
            ChromiumEnablement, WindowServerRow,
        };
        use crate::ax::responsiveness::AxIpcStop;
        use std::time::{Duration, Instant};

        struct FakeOps {
            now: Instant,
            chromium: ChromiumEnablement,
            chromium_calls: usize,
            list_result: Option<Result<Vec<u32>, AxListError>>,
            list_calls: usize,
            id_stop: Option<AxIpcStop>,
            ancestry_stop: Option<AxIpcStop>,
            advance_on_hidden: Duration,
            hidden_calls: usize,
            focused_calls: usize,
            focused: Option<u32>,
            cancel_on_focused: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
            owning_calls: usize,
            lock_fresh: Option<bool>,
            lock_fresh_calls: usize,
            lock_cached: Option<bool>,
            lock_cached_calls: usize,
            last_lock_cached_timeout: Option<Duration>,
            lock_if_cached_calls: usize,
            lock_if_cached_override: Option<Option<bool>>,
            lock_cache: crate::event_cache::EventCache<()>,
            sheets: Vec<(u32, Vec<u32>)>,
        }

        impl FakeOps {
            fn new(now: Instant) -> Self {
                Self {
                    now,
                    chromium: ChromiumEnablement::Immediate,
                    chromium_calls: 0,
                    list_result: Some(Ok(vec![10])),
                    list_calls: 0,
                    id_stop: None,
                    ancestry_stop: None,
                    advance_on_hidden: Duration::ZERO,
                    hidden_calls: 0,
                    focused_calls: 0,
                    focused: Some(10),
                    cancel_on_focused: None,
                    owning_calls: 0,
                    lock_fresh: Some(false),
                    lock_fresh_calls: 0,
                    lock_cached: Some(false),
                    lock_cached_calls: 0,
                    last_lock_cached_timeout: None,
                    lock_if_cached_calls: 0,
                    lock_if_cached_override: None,
                    lock_cache: crate::event_cache::EventCache::new(),
                    sheets: Vec::new(),
                }
            }
        }

        impl AxGatherOps for FakeOps {
            type Window = u32;
            fn now(&self) -> Instant {
                self.now
            }
            fn has_app(&self) -> bool {
                true
            }
            fn ensure_chromium(&mut self, _: Option<Instant>) -> ChromiumEnablement {
                self.chromium_calls += 1;
                match &self.chromium {
                    ChromiumEnablement::Stopped(s) => ChromiumEnablement::Stopped(*s),
                    _ => ChromiumEnablement::Immediate,
                }
            }
            fn list_windows(&mut self, _: Option<Instant>) -> Result<Vec<u32>, AxListError> {
                self.list_calls += 1;
                self.list_result.take().unwrap_or_else(|| Ok(Vec::new()))
            }
            fn read_window_id(
                &mut self,
                w: &u32,
                _: Option<Instant>,
            ) -> Result<Option<u32>, AxIpcStop> {
                if let Some(s) = self.id_stop {
                    return Err(s);
                }
                Ok(Some(*w))
            }
            fn read_minimized(
                &mut self,
                _: &u32,
                _: Option<Instant>,
            ) -> Result<Option<bool>, AxIpcStop> {
                Ok(Some(false))
            }
            fn read_minimized_and_frame(
                &mut self,
                _: &u32,
                _: Option<Instant>,
            ) -> Result<(Option<bool>, Option<[f64; 4]>), AxIpcStop> {
                Ok((Some(false), Some([10.0, 20.0, 300.0, 200.0])))
            }
            fn full_union(
                &mut self,
                _: Result<Vec<(u32, Option<Option<u32>>)>, crate::ax::bindings::AXError>,
                _: Option<Instant>,
            ) -> (Vec<(u32, Option<u32>)>, bool, Option<u32>) {
                (Vec::new(), true, None)
            }
            fn windows_with_sheets(&mut self, _: Option<Instant>) -> Vec<(u32, Vec<u32>)> {
                self.sheets.clone()
            }
            fn read_app_hidden(&mut self, _: Option<Instant>) -> Result<Option<bool>, AxIpcStop> {
                self.hidden_calls += 1;
                self.now += self.advance_on_hidden;
                Ok(Some(false))
            }
            fn read_element_ancestry(
                &mut self,
                _: Option<Instant>,
                cancel: Option<&std::sync::atomic::AtomicBool>,
            ) -> Result<ElementAncestry, AxIpcStop> {
                if cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire)) {
                    return Err(AxIpcStop::Timeout);
                }
                if let Some(stop) = self.ancestry_stop {
                    return Err(stop);
                }
                Ok(ElementAncestry::ProvenDescendant)
            }
            fn read_focused_window(
                &mut self,
                _: Option<Instant>,
            ) -> Result<Option<u32>, AxIpcStop> {
                self.focused_calls += 1;
                if let Some(cancel) = &self.cancel_on_focused {
                    cancel.store(true, std::sync::atomic::Ordering::Release);
                }
                Ok(self.focused)
            }
            fn owning_window_id(
                &mut self,
                w: &u32,
                _: Option<Instant>,
            ) -> Result<Option<AxWindowId>, AxIpcStop> {
                self.owning_calls += 1;
                Ok(Some(AxWindowId::window(*w)))
            }
            fn ax_mapped_window_rows(
                &mut self,
                _: &[AxWindowRecord],
                _: u32,
            ) -> Vec<WindowServerRow> {
                Vec::new()
            }
            fn screen_locked_cached_bounded(&mut self, timeout: Duration) -> Option<bool> {
                self.lock_cached_calls += 1;
                self.last_lock_cached_timeout = Some(timeout);
                self.lock_cached
            }
            fn screen_locked_if_cached(&mut self) -> Option<bool> {
                self.lock_if_cached_calls += 1;
                if let Some(override_value) = self.lock_if_cached_override {
                    return override_value;
                }
                let now = self.now;
                crate::session::screen_locked_if_cached_with(
                    &self.lock_cache,
                    crate::session::SCREEN_LOCK_CACHE_TTL,
                    || now,
                )
            }
            fn screen_locked_fresh_bounded(&mut self, _: Duration) -> Option<bool> {
                self.lock_fresh_calls += 1;
                self.lock_fresh
            }
            fn locked_on_screen_siblings(&mut self, _: u32) -> Option<usize> {
                Some(0)
            }
        }

        // Legacy wrapper returns fail-closed facts for an invalid pid.
        let (invalid_ax, invalid_focus) =
            super::gather_ax_background_facts(-1, 10, None, false, false);
        assert!(!invalid_ax.ax_window_present);
        assert_eq!(invalid_focus, None);

        let t0 = Instant::now();

        // 1. Already-elapsed deadline: 0 AX IPCs, lock probe skipped without
        //    attributing the stop to `lock_probe_timed_out`, and phase stays AX.
        let mut ops = FakeOps::new(t0);
        let phase = std::sync::atomic::AtomicU8::new(super::GATE_PHASE_INIT);
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            false,
            Some(t0),
            None,
            Some(&phase),
            false,
        );
        assert_eq!(ops.chromium_calls, 0);
        assert_eq!(ops.list_calls, 0);
        assert_eq!(ops.lock_fresh_calls, 0);
        assert!(!out.ax.ax_window_present);
        assert!(!out.ax.app_unresponsive);
        assert_eq!(out.ipc_stop, Some(AxIpcStop::Timeout));
        assert!(!out.lock_probe_timed_out);
        assert_eq!(
            phase.load(std::sync::atomic::Ordering::Acquire),
            super::GATE_PHASE_AX
        );

        // 2. Chromium enablement Stopped(Timeout) stops before AXWindows without marking unresponsive.
        let mut ops = FakeOps::new(t0);
        ops.chromium = ChromiumEnablement::Stopped(AxIpcStop::Timeout);
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            false,
            Some(t0 + Duration::from_secs(2)),
            None,
            None,
            false,
        );
        assert_eq!(ops.list_calls, 0);
        assert!(!out.ax.app_unresponsive);
        assert!(!out.ax.ax_window_present);
        assert_eq!(out.ipc_stop, Some(AxIpcStop::Timeout));

        // 3. _AXUIElementGetWindow AppUnresponsive skips AXHidden and AXFocusedWindow;
        //    timed-out lock probe keeps app_unresponsive without lock_probe_timed_out.
        let mut ops = FakeOps::new(t0);
        ops.id_stop = Some(AxIpcStop::AppUnresponsive);
        ops.lock_fresh = None;
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            false,
            Some(t0 + Duration::from_secs(2)),
            None,
            None,
            false,
        );
        assert!(out.ax.app_unresponsive);
        assert!(!out.ax.ax_window_present);
        assert_eq!(ops.hidden_calls, 0);
        assert_eq!(ops.focused_calls, 0);
        assert!(!out.lock_probe_timed_out);
        assert!(!out.ax.screen_locked);

        // 4. Optional AXFocusedWindow skipped when remaining < 200 ms.
        let mut ops = FakeOps::new(t0);
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            false,
            Some(t0 + Duration::from_millis(100)),
            None,
            None,
            false,
        );
        assert!(out.ax.ax_window_present);
        assert!(out.ax_target_exact);
        assert_eq!(ops.focused_calls, 0);
        assert_eq!(ops.owning_calls, 0);
        assert_eq!(out.focused_window, None);

        // 5. Focused == matched target short-circuits owning_window_id (CFEqual).
        let mut ops = FakeOps::new(t0);
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            false,
            Some(t0 + Duration::from_secs(2)),
            None,
            None,
            false,
        );
        assert_eq!(ops.focused_calls, 1);
        assert_eq!(ops.owning_calls, 0);
        assert_eq!(out.focused_window, Some(AxWindowId::window(10)));
        assert_eq!(ops.lock_cached_calls, 1);
        assert_eq!(ops.lock_fresh_calls, 0);

        // 6. Lock probe timeout with target.is_none() or count_locked_siblings sets lock_probe_timed_out.
        for (list, locked_siblings) in [(vec![], false), (vec![10], true)] {
            let mut ops = FakeOps::new(t0);
            ops.list_result = Some(Ok(list));
            ops.lock_fresh = None;
            let out = gather_ax_background_facts_with(
                &mut ops,
                42,
                10,
                false,
                false,
                locked_siblings,
                Some(t0 + Duration::from_secs(2)),
                None,
                None,
                false,
            );
            assert!(out.lock_probe_timed_out);
            assert!(!out.ax.screen_locked);
        }

        // 7. AX finished without `ipc_stop` right at deadline (`budget == 0`) with
        //    `target.is_none()` still marks `lock_probe_timed_out` so callers refuse
        //    fail-closed without advising foreground.
        let mut ops = FakeOps::new(t0);
        ops.list_result = Some(Ok(vec![]));
        ops.advance_on_hidden = Duration::from_secs(2);
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            false,
            Some(t0 + Duration::from_secs(2)),
            None,
            None,
            false,
        );
        assert_eq!(out.ipc_stop, None);
        assert_eq!(ops.lock_fresh_calls, 0);
        assert!(out.lock_probe_timed_out);

        // 8. `read_element_ancestry` returning `Timeout` clears `records`, skips
        //    `AXFocusedWindow`, leaves element `Unproven`, and propagates `Timeout`.
        let mut ops = FakeOps::new(t0);
        ops.ancestry_stop = Some(AxIpcStop::Timeout);
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            true,
            false,
            false,
            Some(t0 + Duration::from_secs(2)),
            None,
            None,
            false,
        );
        assert_eq!(out.ipc_stop, Some(AxIpcStop::Timeout));
        assert!(!out.ax.app_unresponsive);
        assert!(!out.ax.ax_window_present);
        assert_eq!(out.ax.element, ElementAncestry::Unproven);
        assert_eq!(ops.focused_calls, 0);
        assert!(!out.lock_probe_timed_out);

        // 9. Chromium `Stopped(Timeout)` with remaining budget and `lock_fresh = Some(true)`
        //    still reports `screen_locked = true` (and `lock_probe_timed_out = false`).
        let mut ops = FakeOps::new(t0);
        ops.chromium = ChromiumEnablement::Stopped(AxIpcStop::Timeout);
        ops.lock_fresh = Some(true);
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            false,
            Some(t0 + Duration::from_secs(2)),
            None,
            None,
            false,
        );
        assert_eq!(ops.lock_fresh_calls, 1);
        assert_eq!(out.ipc_stop, Some(AxIpcStop::Timeout));
        assert!(out.ax.screen_locked);

        // 10. `read_target_frame = true` returns batched frame and marks `ax_target_exact`.
        let mut ops = FakeOps::new(t0);
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            false,
            Some(t0 + Duration::from_secs(2)),
            None,
            None,
            true,
        );
        assert!(out.ax_target_exact);
        assert_eq!(out.target_frame, Some([10.0, 20.0, 300.0, 200.0]));
        assert!(!out.lock_probe_timed_out);

        // 11. Present unlocked target: `None` from `screen_locked_cached_bounded`
        //     (timeout or zero budget) sets `lock_probe_timed_out = true` and
        //     refuses fail-closed with `windowserver_busy`.
        let asked = crate::os::gate::Asked::new(
            42,
            10,
            cua_driver_core::background_input::BackgroundAction::AxSemantic,
        );
        for (advance, expected_budget) in [
            (Duration::ZERO, Duration::from_secs(2)),
            (Duration::from_secs(2), Duration::ZERO),
        ] {
            let mut ops = FakeOps::new(t0);
            ops.advance_on_hidden = advance;
            ops.lock_cached = None;
            let phase = std::sync::atomic::AtomicU8::new(super::GATE_PHASE_INIT);
            let out = gather_ax_background_facts_with(
                &mut ops,
                42,
                10,
                false,
                false,
                false,
                Some(t0 + Duration::from_secs(2)),
                None,
                Some(&phase),
                false,
            );
            assert!(out.ax.ax_window_present);
            assert_eq!(ops.lock_cached_calls, 1);
            assert_eq!(ops.lock_fresh_calls, 0);
            assert_eq!(ops.last_lock_cached_timeout, Some(expected_budget));
            assert!(out.lock_probe_timed_out);
            assert!(!out.ax.screen_locked);
            assert_eq!(
                phase.load(std::sync::atomic::Ordering::Acquire),
                super::GATE_PHASE_SESSION_LOCK
            );
            let facts = cua_driver_core::background_input::BackgroundTargetFacts {
                window_server: cua_driver_core::background_input::WindowServerOwnership::SamePid,
                ax_window_present: out.ax.ax_window_present,
                target_minimized: out.ax.target_minimized,
                app_hidden: out.ax.app_hidden,
                competing_keyboard_destinations: out.ax.competing_keyboard_destinations,
                element: out.ax.element,
                screen_locked: out.ax.screen_locked,
                locked_on_screen_siblings: out.ax.locked_on_screen_siblings,
                app_unresponsive: out.ax.app_unresponsive,
            };
            match asked.judge_incomplete(
                &facts,
                out.lock_probe_timed_out,
                out.ipc_stop == Some(AxIpcStop::Timeout),
                || panic!("menu lookup must be skipped when lock probe timed out"),
            ) {
                cua_driver_core::background_input::BackgroundInputDecision::Refuse(refusal) => {
                    assert_eq!(refusal.code, crate::os::gate::WINDOWSERVER_BUSY);
                    assert_eq!(refusal.advice, None);
                }
                cua_driver_core::background_input::BackgroundInputDecision::Execute { .. } => {
                    panic!("timed-out cached lock probe must refuse fail-closed");
                }
            }
        }

        // `Some(true)` reports locked; `deadline = None` passes `DEFAULT_SCREEN_LOCK_BOUND`.
        let mut ops = FakeOps::new(t0);
        ops.lock_cached = Some(true);
        let out = gather_ax_background_facts_with(
            &mut ops, 42, 10, false, false, false, None, None, None, false,
        );
        assert_eq!(ops.lock_cached_calls, 1);
        assert_eq!(
            ops.last_lock_cached_timeout,
            Some(super::DEFAULT_SCREEN_LOCK_BOUND)
        );
        assert!(out.ax.screen_locked);
        assert!(!out.lock_probe_timed_out);

        // 12. `count_locked_siblings == true` reuses a fresh, observed unlocked
        //     cache when AX is healthy (even at zero remaining budget), and falls
        //     back to `screen_locked_fresh_bounded` on invalidation, expiry,
        //     unobserved cache, clock regression, degraded AX, or cancellation.
        let seeded_at = t0;
        let ttl = crate::session::SCREEN_LOCK_CACHE_TTL;
        let mut ops = FakeOps::new(seeded_at + Duration::from_secs(10));
        ops.lock_cache.seed_for_test(true, Some(((), seeded_at)));
        ops.advance_on_hidden = Duration::from_secs(2);
        ops.lock_fresh = None;
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            true,
            Some(seeded_at + Duration::from_secs(12)),
            None,
            None,
            false,
        );
        assert_eq!(ops.lock_if_cached_calls, 1);
        assert_eq!(ops.lock_fresh_calls, 0);
        assert!(!out.ax.screen_locked);
        assert!(!out.lock_probe_timed_out);

        // Active lock/screen-saver signal (`Some(true)`) short-circuits without probing live.
        let mut ops = FakeOps::new(seeded_at + Duration::from_secs(10));
        ops.lock_if_cached_override = Some(Some(true));
        ops.lock_fresh = Some(false);
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            true,
            Some(seeded_at + Duration::from_secs(12)),
            None,
            None,
            false,
        );
        assert_eq!(ops.lock_if_cached_calls, 1);
        assert_eq!(ops.lock_fresh_calls, 0);
        assert!(out.ax.screen_locked);
        assert!(!out.lock_probe_timed_out);

        // Invalidated / expired / unobserved / regressed cache must probe live.
        for (observed, stamp, now) in [
            (false, Some(seeded_at), seeded_at + Duration::from_secs(10)),
            (true, Some(seeded_at), seeded_at + ttl),
            (true, Some(seeded_at + Duration::from_secs(1)), seeded_at),
            (true, None, seeded_at + Duration::from_secs(10)),
        ] {
            let mut ops = FakeOps::new(now);
            ops.lock_cache
                .seed_for_test(observed, stamp.map(|ts| ((), ts)));
            ops.lock_fresh = None;
            let out = gather_ax_background_facts_with(
                &mut ops,
                42,
                10,
                false,
                false,
                true,
                Some(now + Duration::from_secs(2)),
                None,
                None,
                false,
            );
            assert_eq!(ops.lock_if_cached_calls, 1);
            assert_eq!(ops.lock_fresh_calls, 1);
            assert!(out.lock_probe_timed_out);
        }

        // Degraded AX (`target.is_none()` / `app_unresponsive`) bypasses the cache.
        for (list, id_stop) in [(vec![], None), (vec![10], Some(AxIpcStop::AppUnresponsive))] {
            let mut ops = FakeOps::new(seeded_at + Duration::from_secs(10));
            ops.lock_cache.seed_for_test(true, Some(((), seeded_at)));
            ops.list_result = Some(Ok(list));
            ops.id_stop = id_stop;
            ops.lock_fresh = Some(true);
            let out = gather_ax_background_facts_with(
                &mut ops,
                42,
                10,
                false,
                false,
                true,
                Some(seeded_at + Duration::from_secs(12)),
                None,
                None,
                false,
            );
            assert_eq!(ops.lock_if_cached_calls, 0);
            assert_eq!(ops.lock_fresh_calls, 1);
            assert!(out.ax.screen_locked);
        }

        // Post-AX cancellation skips both cache and live probe and fails closed.
        let mut ops = FakeOps::new(seeded_at + Duration::from_secs(10));
        ops.lock_cache.seed_for_test(true, Some(((), seeded_at)));
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        ops.cancel_on_focused = Some(std::sync::Arc::clone(&cancel));
        let out = gather_ax_background_facts_with(
            &mut ops,
            42,
            10,
            false,
            false,
            true,
            Some(seeded_at + Duration::from_secs(12)),
            Some(&cancel),
            None,
            false,
        );
        assert_eq!(ops.lock_if_cached_calls, 0);
        assert_eq!(ops.lock_fresh_calls, 0);
        assert!(out.lock_probe_timed_out);
    }

    #[test]
    fn ax_frame_matches_bounds_enforces_half_point_tolerance_and_finiteness() {
        let bounds = crate::windows::WindowBounds {
            x: 100.0,
            y: 200.0,
            width: 800.0,
            height: 600.0,
        };
        assert!(super::ax_frame_matches_bounds(
            [100.0, 200.0, 800.0, 600.0],
            &bounds
        ));
        assert!(super::ax_frame_matches_bounds(
            [100.5, 199.5, 800.5, 599.5],
            &bounds
        ));
        assert!(!super::ax_frame_matches_bounds(
            [100.51, 200.0, 800.0, 600.0],
            &bounds
        ));
        assert!(!super::ax_frame_matches_bounds(
            [100.0, 200.0, 0.0, 600.0],
            &bounds
        ));
        assert!(!super::ax_frame_matches_bounds(
            [f64::NAN, 200.0, 800.0, 600.0],
            &bounds
        ));
    }

    #[test]
    fn resolve_background_window_reuses_speculative_cache_only_when_ax_and_token_hold() {
        use super::{
            resolve_background_window_with, AxBackgroundFacts, SpeculativeWindowDescription,
        };
        use std::cell::Cell;

        let desc = crate::windows::fixture(10, 42, 0, [0.0, 0.0, 400.0, 300.0]);
        let ax_ok = AxBackgroundFacts {
            ax_window_present: true,
            target_minimized: Some(false),
            app_hidden: Some(false),
            competing_keyboard_destinations: 0,
            element: ElementAncestry::NotAddressed,
            screen_locked: false,
            locked_on_screen_siblings: None,
            app_unresponsive: false,
        };

        let (got, _, _, from_cache) = resolve_background_window_with(
            42,
            10,
            None,
            Some(SpeculativeWindowDescription {
                description: desc.clone(),
                token: (1, 2),
            }),
            || (ax_ok.clone(), ()),
            |tok| tok == (1, 2),
            || panic!("valid hit must not invalidate"),
            || panic!("valid hit must not fetch live"),
        );
        assert_eq!(got, Some(desc.clone()));
        assert!(from_cache);

        let invalidated = Cell::new(false);
        let live_desc = crate::windows::fixture(10, 42, 0, [5.0, 5.0, 400.0, 300.0]);
        let (got, _, _, from_cache) = resolve_background_window_with(
            42,
            10,
            None,
            Some(SpeculativeWindowDescription {
                description: desc,
                token: (1, 2),
            }),
            || (ax_ok, ()),
            |_| false,
            || invalidated.set(true),
            || Some(live_desc.clone()),
        );
        assert!(invalidated.get());
        assert_eq!(got, Some(live_desc));
        assert!(!from_cache);
    }

    #[test]
    fn owning_window_and_nearest_ancestor_propagate_app_unresponsive_with_budget_remaining() {
        use super::super::bindings::kAXErrorCannotComplete;
        use super::super::responsiveness::{clamped_timeout_seconds, AX_MESSAGING_TIMEOUT_SECONDS};
        use super::{
            classify_checked_read, nearest_window_ancestor_bounded, nearest_window_ancestor_with,
            owning_window_id_within, resolve_owning_window_try, Ax, AxIpcStop, MAX_ANCESTRY_DEPTH,
            MAX_SHEET_NESTING,
        };
        use std::sync::atomic::AtomicBool;
        use std::time::{Duration, Instant};

        // A 2.0 s `kAXErrorCannotComplete` stall while > 2.0 s of hard deadline
        // remains must classify as `AppUnresponsive` rather than `Ok(None)`.
        let start = Instant::now();
        let deadline = start + Duration::from_millis(5_500);
        let after_stall = start + Duration::from_secs(2);
        let active = AtomicBool::new(false);
        let stall = classify_checked_read::<u32>(
            Err(kAXErrorCannotComplete),
            Duration::from_secs(2),
            AX_MESSAGING_TIMEOUT_SECONDS,
            Some(deadline),
            Some(&active),
            after_stall,
        );
        assert_eq!(stall, Err(AxIpcStop::AppUnresponsive));

        // 1. `resolve_owning_window_try`: stall on initial `window_id`, sheet
        //    `AXParent`, enclosing-sheet `window_id`, parent `AXRole`, or
        //    parent `window_id` propagates `AppUnresponsive` immediately.
        assert_eq!(
            resolve_owning_window_try::<usize, _, _, _, AxIpcStop>(
                0,
                MAX_SHEET_NESTING,
                |_| Ok(Some("AXSheet".into())),
                |_| Ok(Some(1)),
                |_| Err(AxIpcStop::AppUnresponsive),
            ),
            Err(AxIpcStop::AppUnresponsive)
        );
        assert_eq!(
            resolve_owning_window_try::<usize, _, _, _, AxIpcStop>(
                0,
                MAX_SHEET_NESTING,
                |&n| Ok(Some(if n == 0 { "AXSheet" } else { "AXWindow" }.into())),
                |_| Err(AxIpcStop::AppUnresponsive),
                |&n| Ok(Some(if n == 0 { 200 } else { 7 })),
            ),
            Err(AxIpcStop::AppUnresponsive)
        );
        assert_eq!(
            resolve_owning_window_try::<usize, _, _, _, AxIpcStop>(
                0,
                MAX_SHEET_NESTING,
                |&n| {
                    if n == 0 {
                        Ok(Some("AXSheet".into()))
                    } else {
                        Err(AxIpcStop::AppUnresponsive)
                    }
                },
                |&n| Ok((n == 0).then_some(1)),
                |&n| Ok((n == 0).then_some(200)),
            ),
            Err(AxIpcStop::AppUnresponsive)
        );
        assert_eq!(
            resolve_owning_window_try::<usize, _, _, _, AxIpcStop>(
                0,
                MAX_SHEET_NESTING,
                |&n| Ok(Some(if n < 2 { "AXSheet" } else { "AXWindow" }.into())),
                |&n| Ok((n < 2).then_some(n + 1)),
                |&n| match n {
                    0 => Ok(Some(201)),
                    1 => Err(AxIpcStop::AppUnresponsive),
                    _ => Ok(Some(7)),
                },
            ),
            Err(AxIpcStop::AppUnresponsive)
        );
        assert_eq!(
            resolve_owning_window_try::<usize, _, _, _, AxIpcStop>(
                0,
                MAX_SHEET_NESTING,
                |&n| Ok(Some(if n == 0 { "AXSheet" } else { "AXWindow" }.into())),
                |&n| Ok((n == 0).then_some(1)),
                |&n| match n {
                    0 => Ok(Some(200)),
                    _ => Err(AxIpcStop::AppUnresponsive),
                },
            ),
            Err(AxIpcStop::AppUnresponsive)
        );

        // Per-hop re-clamp simulation: a 1.5 s hop 0 out of a 3.0 s deadline
        // clamps hop 1 to 1.5 s, and exhausting the deadline stops before hop 2.
        let short_deadline = start + Duration::from_secs(3);
        let mut clock = start;
        let mut applied_per_hop = Vec::new();
        let res = resolve_owning_window_try::<usize, _, _, _, AxIpcStop>(
            0,
            MAX_SHEET_NESTING,
            |&n| {
                let applied =
                    clamped_timeout_seconds(short_deadline, clock, AX_MESSAGING_TIMEOUT_SECONDS)
                        .ok_or(AxIpcStop::Timeout)?;
                applied_per_hop.push((n, applied));
                clock += Duration::from_millis(1_500);
                Ok(Some("AXSheet".into()))
            },
            |&n| Ok(Some(n + 1)),
            |_| Ok(Some(200)),
        );
        assert_eq!(res, Err(AxIpcStop::Timeout));
        assert_eq!(applied_per_hop.len(), 2);
        assert!((applied_per_hop[0].1 - 2.0).abs() < 0.01);
        assert!((applied_per_hop[1].1 - 1.5).abs() < 0.01);

        // 2. `nearest_window_ancestor_with`: stall on `AXRole`, `AXParent`, or
        //    `owning_window_id` propagates `AppUnresponsive` and stops walking.
        let mut visited = 0usize;
        assert_eq!(
            nearest_window_ancestor_with(
                0usize,
                MAX_ANCESTRY_DEPTH,
                |&n| {
                    visited += 1;
                    if n == 1 {
                        Err(AxIpcStop::AppUnresponsive)
                    } else {
                        Ok(Some("AXGroup".into()))
                    }
                },
                |&n| Ok(Some(n + 1)),
                |_| panic!("must not resolve owning window after role stall"),
            ),
            Err(AxIpcStop::AppUnresponsive)
        );
        assert_eq!(visited, 2);

        assert_eq!(
            nearest_window_ancestor_with(
                0usize,
                MAX_ANCESTRY_DEPTH,
                |_| Ok(Some("AXGroup".into())),
                |_| Err(AxIpcStop::AppUnresponsive),
                |_| panic!("must not resolve owning window after parent stall"),
            ),
            Err(AxIpcStop::AppUnresponsive)
        );

        assert_eq!(
            nearest_window_ancestor_with(
                0usize,
                MAX_ANCESTRY_DEPTH,
                |&n| Ok(Some(
                    if n == 0 { "AXPopUpButton" } else { "AXSheet" }.into()
                )),
                |&n| Ok(Some(n + 1)),
                |_| Err(AxIpcStop::AppUnresponsive),
            ),
            Err(AxIpcStop::AppUnresponsive)
        );

        // 3. Live helpers short-circuit immediately on cancel or expired deadline.
        let self_ax = Ax::app(std::process::id() as i32).expect("self AXUIElement");
        let cancelled = AtomicBool::new(true);
        let expired = Instant::now() - Duration::from_millis(10);
        assert_eq!(
            unsafe { owning_window_id_within(*self_ax, None, Some(&cancelled)) },
            Err(AxIpcStop::Timeout)
        );
        assert_eq!(
            unsafe { owning_window_id_within(*self_ax, Some(expired), Some(&active)) },
            Err(AxIpcStop::Timeout)
        );
        assert_eq!(
            unsafe { nearest_window_ancestor_bounded(*self_ax, None, Some(&cancelled)) },
            Err(AxIpcStop::Timeout)
        );
        assert_eq!(
            unsafe { nearest_window_ancestor_bounded(*self_ax, Some(expired), Some(&active)) },
            Err(AxIpcStop::Timeout)
        );
    }

    #[test]
    fn gather_background_facts_with_expired_deadline_sets_ws_timed_out_and_skips_ax() {
        use super::{gather_background_facts_within, GATE_PHASE_INIT, GATE_PHASE_WINDOWSERVER};
        use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
        use std::time::{Duration, Instant};

        let cancel = AtomicBool::new(false);
        let phase = AtomicU8::new(GATE_PHASE_INIT);
        let expired = Instant::now() - Duration::from_millis(1);
        let gathered = gather_background_facts_within(
            std::process::id() as i32,
            1,
            None,
            false,
            false,
            None,
            Some(expired),
            Some(&cancel),
            Some(&phase),
        );
        assert!(gathered.ws_timed_out);
        assert_eq!(phase.load(Ordering::Acquire), GATE_PHASE_WINDOWSERVER);
        assert_eq!(gathered.ax_ms, 0);
        assert!(!gathered.facts.app_unresponsive);
    }
}
