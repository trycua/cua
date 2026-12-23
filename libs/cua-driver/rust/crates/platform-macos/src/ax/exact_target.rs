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

use core_foundation::base::{CFRelease, CFTypeRef};
use cua_driver_core::background_input::{
    BackgroundTargetFacts, ElementAncestry, WindowServerOwnership,
};

use super::bindings::{
    attr_is_absent, ax_get_window_id, copy_ax_window_union, copy_bool_attr, copy_children,
    copy_children_limited, copy_element_attr, copy_string_attr, focused_element_of_pid,
    AXUIElementCreateApplication, AXUIElementRef,
};
use super::snapshot::RetainedElement;
use crate::windows::{describe_window, resolve_window_owner, WindowOwner};

/// Bounded `AXParent` ascent used when an element does not expose `AXWindow`.
const MAX_ANCESTRY_DEPTH: usize = 40;

/// Bounded sheet chain followed when mapping a sheet to its parent window.
const MAX_SHEET_NESTING: usize = 8;

/// Elements a search of the target window's subtree for a detached menu may
/// visit (see [`in_menu_listed_by_window`]).
const MAX_MENU_SEARCH_NODES: usize = 4096;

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
    if let Some(window) = copy_element_attr(element, "AXWindow") {
        let mut window_id = owning_window_id(window);
        if has_sheet(window) {
            window_id = nearest_window_ancestor(element).or(window_id);
        }
        CFRelease(window as CFTypeRef);
        if window_id.is_some() {
            return window_id;
        }
    }
    nearest_window_ancestor(element)
}

/// Whether one of `window`'s children is an `AXSheet`.
///
/// # Safety
///
/// `window` must be a valid `AXUIElementRef`.
unsafe fn has_sheet(window: AXUIElementRef) -> bool {
    let mut found = false;
    for child in copy_children(window) {
        found = found || copy_string_attr(child, "AXRole").as_deref() == Some("AXSheet");
        CFRelease(child as CFTypeRef);
    }
    found
}

/// Ascend `AXParent` from `element` to the nearest window or sheet and map it.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef`.
unsafe fn nearest_window_ancestor(element: AXUIElementRef) -> Option<AxWindowId> {
    let mut current: AXUIElementRef = element;
    let mut owned = false;
    let mut resolved = None;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        match copy_string_attr(current, "AXRole").as_deref() {
            Some("AXWindow") | Some("AXSheet") => {
                resolved = owning_window_id(current);
                break;
            }
            Some("AXApplication") | None => break,
            _ => {}
        }
        let parent = copy_element_attr(current, "AXParent");
        if owned {
            CFRelease(current as CFTypeRef);
        }
        {
            let parent = parent?;
            current = parent;
            owned = true;
        }
    }
    if owned {
        CFRelease(current as CFTypeRef);
    }
    resolved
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
unsafe fn element_in_app_menu_bar(app: AXUIElementRef, element: AXUIElementRef) -> bool {
    let Some(menu_bar) = copy_element_attr(app, "AXMenuBar") else {
        return false;
    };
    let mut current = element;
    let mut owned = false;
    let mut found = false;
    for _ in 0..MAX_ANCESTRY_DEPTH {
        if core_foundation::base::CFEqual(current as CFTypeRef, menu_bar as CFTypeRef) != 0 {
            found = true;
            break;
        }
        if matches!(
            copy_string_attr(current, "AXRole").as_deref(),
            Some("AXWindow") | Some("AXSheet") | Some("AXApplication") | None
        ) {
            break;
        }
        let parent = copy_element_attr(current, "AXParent");
        if owned {
            CFRelease(current as CFTypeRef);
        }
        match parent {
            Some(parent) => {
                current = parent;
                owned = true;
            }
            None => {
                owned = false;
                break;
            }
        }
    }
    if owned {
        CFRelease(current as CFTypeRef);
    }
    CFRelease(menu_bar as CFTypeRef);
    found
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

    #[cfg(test)]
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
        RetainedElement::retain(window as usize),
        MAX_SHEET_NESTING,
        role_of,
        parent_of,
        |element| ax_get_window_id(element.as_ptr() as AXUIElementRef),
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
    let _ = super::bindings::AXUIElementSetMessagingTimeout(window, timeout_seconds);
    resolve_owning_window(
        RetainedElement::retain(window as usize),
        MAX_SHEET_NESTING,
        role_of,
        |element| {
            let parent = parent_of(element)?;
            let _ = super::bindings::AXUIElementSetMessagingTimeout(
                parent.as_ptr() as AXUIElementRef,
                timeout_seconds,
            );
            Some(parent)
        },
        |element| ax_get_window_id(element.as_ptr() as AXUIElementRef),
    )
}

/// The sheets attached to `window`: its `AXSheet` children, and theirs, up
/// to [`MAX_SHEET_NESTING`] levels. Each is retained; the caller releases.
///
/// # Safety
///
/// `window` must be a valid `AXUIElementRef` for the duration of the call.
pub(crate) unsafe fn attached_sheets(window: AXUIElementRef) -> Vec<AXUIElementRef> {
    let mut sheets = Vec::new();
    let mut level = 0;
    for depth in 0..MAX_SHEET_NESTING {
        let parents = if depth == 0 {
            vec![window]
        } else {
            sheets[level..].to_vec()
        };
        level = sheets.len();
        for parent in parents {
            for child in copy_children(parent) {
                if copy_string_attr(child, "AXRole").as_deref() == Some("AXSheet") {
                    sheets.push(child);
                } else {
                    CFRelease(child as CFTypeRef);
                }
            }
        }
        if sheets.len() == level {
            break;
        }
    }
    sheets
}

/// The CGWindowIDs of the sheets attached to `window` (see [`attached_sheets`]).
///
/// # Safety
///
/// `window` must be a valid `AXUIElementRef` for the duration of the call.
unsafe fn attached_sheet_ids(window: AXUIElementRef) -> Vec<u32> {
    attached_sheets(window)
        .into_iter()
        .filter_map(|sheet| {
            let id = ax_get_window_id(sheet);
            CFRelease(sheet as CFTypeRef);
            id
        })
        .collect()
}

/// Each of the application's windows with the sheets attached to it. The
/// windows are `AXWindows` ∪ `AXChildren` ∪ the focused and main window (see
/// [`copy_ax_window_union`]), so a sheet attached to a window the app leaves
/// out of `AXWindows` still maps to that window.
///
/// # Safety
///
/// `app` must be the valid application `AXUIElementRef` of `pid`.
unsafe fn windows_with_sheets(app: AXUIElementRef, pid: i32) -> Vec<(u32, Vec<u32>)> {
    copy_ax_window_union(app, pid, None)
        .0
        .into_iter()
        .filter_map(|window| {
            let row = ax_get_window_id(window).map(|id| (id, attached_sheet_ids(window)));
            CFRelease(window as CFTypeRef);
            row
        })
        .collect()
}

fn role_of(element: &RetainedElement) -> Option<String> {
    // SAFETY: a RetainedElement holds a +1 reference on a live element.
    unsafe { copy_string_attr(element.as_ptr() as AXUIElementRef, "AXRole") }
}

fn parent_of(element: &RetainedElement) -> Option<RetainedElement> {
    // SAFETY: as above; copy_element_attr returned +1, handed over here.
    unsafe {
        copy_element_attr(element.as_ptr() as AXUIElementRef, "AXParent").map(|parent| {
            let retained = RetainedElement::retain(parent as usize);
            CFRelease(parent as CFTypeRef);
            retained
        })
    }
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
    parentless_menu(
        RetainedElement::retain(element as usize),
        role_of,
        parent_of,
    )
    .is_some()
}

/// [`parentless_menu`], kept only when the menu answers both `AXParent` and
/// `AXWindow` as absent. A failed read of either is not proof the menu names
/// no window.
fn detached_menu<E>(
    item: E,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
    absent: impl Fn(&E, &str) -> bool,
) -> Option<E> {
    parentless_menu(item, role, parent)
        .filter(|menu| absent(menu, "AXParent") && absent(menu, "AXWindow"))
}

fn is_absent(element: &RetainedElement, attr: &str) -> bool {
    // SAFETY: a RetainedElement holds a +1 reference on a live element.
    unsafe { attr_is_absent(element.as_ptr() as AXUIElementRef, attr) }
}

/// Whether `element` is an item of a menu that names no window (see
/// [`detached_menu`]) and that window `window_id`'s own AX subtree lists.
/// A Mac Catalyst pop-up's menu is reachable only downward: the window's root
/// group lists it among its children (issue #4619). The search is breadth
/// first and reads at most [`MAX_MENU_SEARCH_NODES`] elements; a menu not
/// found within that budget stays unproven. The window is looked up among
/// the same windows as the target itself (see [`copy_ax_window_union`]).
///
/// # Safety
///
/// `app` must be the valid application `AXUIElementRef` of `pid`, and
/// `element` a valid `AXUIElementRef`.
unsafe fn in_menu_listed_by_window(
    app: AXUIElementRef,
    pid: i32,
    window_id: u32,
    element: AXUIElementRef,
) -> bool {
    let Some(menu) = detached_menu(
        RetainedElement::retain(element as usize),
        role_of,
        parent_of,
        is_absent,
    ) else {
        return false;
    };
    let mut listed = false;
    for window in copy_ax_window_union(app, pid, Some(window_id)).0 {
        if !listed && ax_get_window_id(window) == Some(window_id) {
            listed = subtree_contains(
                RetainedElement::retain(window as usize),
                &menu,
                children_of,
                |a, b| {
                    core_foundation::base::CFEqual(a.as_ptr() as CFTypeRef, b.as_ptr() as CFTypeRef)
                        != 0
                },
                MAX_MENU_SEARCH_NODES,
            );
        }
        CFRelease(window as CFTypeRef);
    }
    listed
}

fn children_of(element: &RetainedElement, max: usize) -> Vec<RetainedElement> {
    // SAFETY: as in parent_of; copy_children_limited returns +1 references.
    unsafe {
        copy_children_limited(element.as_ptr() as AXUIElementRef, max)
            .into_iter()
            .map(|child| {
                let retained = RetainedElement::retain(child as usize);
                CFRelease(child as CFTypeRef);
                retained
            })
            .collect()
    }
}

/// Whether `target` is `root` or one of its descendants, searched breadth
/// first. At most `max_nodes` elements are taken in, and `children` is asked
/// for no more than the room left; past that the answer is `false`, never a
/// guess.
fn subtree_contains<E>(
    root: E,
    target: &E,
    children: impl Fn(&E, usize) -> Vec<E>,
    same: impl Fn(&E, &E) -> bool,
    max_nodes: usize,
) -> bool {
    let mut queue = std::collections::VecDeque::from([root]);
    let mut taken = 1;
    while let Some(node) = queue.pop_front() {
        if same(&node, target) {
            return true;
        }
        let room = max_nodes.saturating_sub(taken);
        if room == 0 {
            continue;
        }
        let next = children(&node, room).into_iter().take(room);
        let before = queue.len();
        queue.extend(next);
        taken += queue.len() - before;
    }
    false
}

/// Pure sheet-to-parent resolution behind [`owning_window_id`].
///
/// A sheet whose parent is not a window (or a sheet attached to another
/// sheet) is followed up to `max_nesting` levels. When no parent window is
/// proven, the sheet is its own root: that never names a different window
/// than before, so it can only stay refused, never widen.
fn resolve_owning_window<E>(
    start: E,
    max_nesting: usize,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
    window_id: impl Fn(&E) -> Option<u32>,
) -> Option<AxWindowId> {
    let own = window_id(&start);
    let mut current = start;
    let mut root = None;
    // A Go-to-Folder field belongs to the Open panel between it and the
    // document window. Keep those ids only if we reach a real AXWindow.
    let mut enclosing_sheets = [0; MAX_SHEET_NESTING];
    for depth in 0..=max_nesting.min(MAX_SHEET_NESTING) {
        match role(&current).as_deref() {
            Some("AXSheet") => {
                if depth > 0 {
                    enclosing_sheets[depth - 1] = window_id(&current).unwrap_or_default();
                }
            }
            Some("AXWindow") => {
                root = window_id(&current);
                break;
            }
            _ => break,
        }
        match parent(&current) {
            Some(next) => current = next,
            None => break,
        }
    }
    match (own, root) {
        (Some(own), Some(root)) if own != root => Some(AxWindowId {
            own,
            root,
            enclosing_sheets,
        }),
        (Some(id), _) | (None, Some(id)) => Some(AxWindowId::window(id)),
        (None, None) => None,
    }
}

/// The same parent chain proves sheet coverage and whether a press can
/// affect a web page. Keep the window only for a live AXWebArea ancestor.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum SheetTarget<E> {
    Blocked,
    Clear,
    Web(E),
}

/// Whether an attached sheet blocks `element` from input.
///
/// Element ownership maps a sheet's controls to the window it is attached to
/// (issue #4392), so a token taken from that window before a sheet opened
/// still passes the ownership checks while the sheet is modal over it (issue
/// #4697). This walks `AXParent` from the element and reports a block when a
/// window or sheet on the way has an `AXSheet` child the element is not
/// inside. An `AXMenu` that answers `AXParent` as absent ends the walk clear;
/// a failed read of it does not. Which window the element belongs to is the
/// exact-target gate's question, not this one. `None` means a role, parent or
/// child list could not be read; callers refuse.
pub(crate) fn sheet_target(element: &RetainedElement) -> Option<SheetTarget<RetainedElement>> {
    inspect_ancestry(
        unsafe { RetainedElement::retain(element.as_ptr()) },
        role_of,
        parent_of,
        is_absent,
        |element| unsafe {
            let children =
                super::bindings::copy_children_checked(element.as_ptr() as AXUIElementRef).ok()?;
            Some(
                children
                    .into_iter()
                    .map(|child| {
                        let retained = RetainedElement::retain(child as usize);
                        CFRelease(child as CFTypeRef);
                        retained
                    })
                    .collect(),
            )
        },
        |a, b| unsafe {
            core_foundation::base::CFEqual(a.as_ptr() as CFTypeRef, b.as_ptr() as CFTypeRef) != 0
        },
    )
}

/// The ancestry walk behind [`sheet_target`], over any element
/// type so tests can drive it with a fake tree.
fn inspect_ancestry<E>(
    start: E,
    role: impl Fn(&E) -> Option<String>,
    parent: impl Fn(&E) -> Option<E>,
    absent: impl Fn(&E, &str) -> bool,
    children: impl Fn(&E) -> Option<Vec<E>>,
    same: impl Fn(&E, &E) -> bool,
) -> Option<SheetTarget<E>> {
    let mut web = false;
    let mut ancestry = vec![start];
    for _ in 0..MAX_ANCESTRY_DEPTH {
        let current = ancestry.last()?;
        let current_role = role(current)?;
        web |= current_role == "AXWebArea";
        if matches!(current_role.as_str(), "AXWindow" | "AXSheet") {
            for child in children(current)? {
                if role(&child)? == "AXSheet" && !ancestry.iter().any(|a| same(a, &child)) {
                    return Some(SheetTarget::Blocked);
                }
            }
        }
        if matches!(current_role.as_str(), "AXWindow" | "AXApplication") {
            return Some(if web && current_role == "AXWindow" {
                SheetTarget::Web(ancestry.pop()?)
            } else {
                SheetTarget::Clear
            });
        }
        let Some(next) = parent(current) else {
            // A context or Catalyst menu has no parent and draws above every
            // window, so no sheet can cover it.
            return (current_role == "AXMenu" && absent(current, "AXParent"))
                .then_some(SheetTarget::Clear);
        };
        if ancestry.iter().any(|a| same(a, &next)) {
            return None;
        }
        ancestry.push(next);
    }
    None
}

/// The process's focused AX element, but only when it provably belongs to the
/// requested window. Returns a retained element the caller must release.
///
/// This is the only focused-element reader background window-scoped keyboard
/// paths may use: a PID-global focused element can belong to a sibling window,
/// and sibling state must never address or confirm the requested target.
///
/// # Safety
///
/// Caller must `CFRelease` the returned element.
pub unsafe fn focused_element_in_window(pid: i32, window_id: u32) -> Option<AXUIElementRef> {
    let element = focused_element_of_pid(pid)?;
    if element_window_id(element).is_some_and(|window| window.is(window_id)) {
        Some(element)
    } else {
        CFRelease(element as CFTypeRef);
        None
    }
}

/// One fresh `AXWindows` row: the mapped CGWindowID plus its minimized state.
/// `minimized: None` means the attribute could not be read — unknown, not
/// "not minimized".
struct AxWindowRecord {
    window_id: u32,
    minimized: Option<bool>,
}

/// Map every window of the application — `AXWindows` ∪ `AXChildren` ∪
/// `AXFocusedWindow` ∪ `AXMainWindow` ∪ the focused element's window, plus
/// the requested window when only the off-Space remote-token probe finds it —
/// through `_AXUIElementGetWindow` (see [`copy_ax_window_union`]). The
/// snapshot walks the same top-level set, so a window `get_window_state`
/// shows is the window input can address, and every sibling the app exposes
/// outside `AXWindows` still counts as a competing keyboard destination.
/// Windows whose id the SPI cannot resolve are omitted: an unmappable window
/// can never satisfy an exact-target requirement. The flag is false when the
/// set may be missing a window (see [`copy_ax_window_union`]).
unsafe fn ax_window_records(
    app: AXUIElementRef,
    pid: i32,
    window_id: u32,
) -> (Vec<AxWindowRecord>, bool) {
    let (windows, complete) = copy_ax_window_union(app, pid, Some(window_id));
    let records = windows
        .into_iter()
        .filter_map(|window| {
            let record = ax_get_window_id(window).map(|window_id| AxWindowRecord {
                window_id,
                minimized: copy_bool_attr(window, "AXMinimized"),
            });
            CFRelease(window as CFTypeRef);
            record
        })
        .collect();
    (records, complete)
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

/// Gather fresh background-input facts for one `(pid, window_id)` target.
///
/// `element_ptr` is an optional retained `AXUIElementRef` (as `usize`) for an
/// explicitly addressed element; the caller must keep it retained for the
/// duration of this call. Blocking: performs WindowServer lookups of the
/// target and its AX-mapped sibling windows and bounded AX reads. Call from a blocking context immediately
/// before deciding.
pub fn gather_background_facts(
    pid: i32,
    window_id: u32,
    element_ptr: Option<usize>,
) -> BackgroundTargetFacts {
    super::responsiveness::install_default_messaging_timeout();
    let window_server = match resolve_window_owner(pid, window_id) {
        WindowOwner::SamePid => WindowServerOwnership::SamePid,
        WindowOwner::Unknown => WindowServerOwnership::NotFound,
        WindowOwner::ForeignPid { owner_pid, .. } => {
            WindowServerOwnership::ForeignPid { owner_pid }
        }
    };

    // SAFETY: the application element is created and released here; window
    // elements are released inside ax_window_records; the caller guarantees
    // element_ptr stays retained.
    let mut app_unresponsive = false;
    let (records, all_windows_read, ax_target, app_hidden, element, focused_window_id) = unsafe {
        let app = AXUIElementCreateApplication(pid);
        if app.is_null() {
            (
                Vec::new(),
                false,
                window_id,
                None,
                element_ptr.map(|_| ElementAncestry::Unproven),
                None,
            )
        } else if super::responsiveness::app_unresponsive(app) {
            // A blocked app would wait out the messaging timeout on each read
            // below, and every fact would come back missing. Say so instead.
            CFRelease(app as CFTypeRef);
            app_unresponsive = true;
            (
                Vec::new(),
                false,
                window_id,
                None,
                element_ptr.map(|_| ElementAncestry::Unproven),
                None,
            )
        } else {
            // Electron/Chromium apps may need per-process-lifetime enablement
            // before their AX windows and subtrees are materialized.
            super::enablement::ensure_chromium_ax_enabled(pid, app);
            let (records, all_windows_read) = ax_window_records(app, pid, window_id);
            // A sheet's own id stands for the window it is attached to: AX
            // lists only that window, and the sheet's elements resolve to it.
            let ax_target = ax_target_window(window_id, &records, || windows_with_sheets(app, pid));
            let app_hidden = copy_bool_attr(app, "AXHidden");
            let element = element_ptr.map(|ptr| {
                let element = ptr as AXUIElementRef;
                let window = element_window_id(element);
                // A menu-bar item has no window ancestor: the menu bar hangs
                // off the application. It still belongs to this app.
                let in_menu_bar = window.is_none() && element_in_app_menu_bar(app, element);
                // A Catalyst pop-up's menu draws in a window of its own and
                // names none; the target window still lists it.
                let in_listed_menu = window.is_none()
                    && !in_menu_bar
                    && in_menu_listed_by_window(app, pid, window_id, element);
                element_ancestry(window, in_menu_bar, in_listed_menu, window_id)
            });
            let focused_window_id = copy_element_attr(app, "AXFocusedWindow").and_then(|window| {
                let window_id = owning_window_id(window);
                CFRelease(window as CFTypeRef);
                window_id
            });
            CFRelease(app as CFTypeRef);
            (
                records,
                all_windows_read,
                ax_target,
                app_hidden,
                element,
                focused_window_id,
            )
        }
    };

    let target = records.iter().find(|record| record.window_id == ax_target);
    let target_is_key =
        target.is_some() && focused_window_id.is_some_and(|focused| focused.is(window_id));
    let competing_keyboard_destinations = competing_destinations_or_unproven(
        count_competing_keyboard_destinations(
            pid,
            ax_target,
            ax_mapped_window_rows(&records, ax_target),
            &records,
            target_is_key,
        ),
        all_windows_read,
        target_is_key,
    );

    let screen_locked = crate::session::screen_locked();
    let locked_on_screen_siblings = if screen_locked {
        locked_on_screen_siblings(
            window_id,
            crate::windows::pid_on_screen_windows_any_layer(pid),
        )
    } else {
        None
    };

    BackgroundTargetFacts {
        window_server,
        ax_window_present: target.is_some(),
        target_minimized: target.and_then(|record| record.minimized),
        app_hidden,
        competing_keyboard_destinations,
        element: element.unwrap_or(ElementAncestry::NotAddressed),
        screen_locked,
        locked_on_screen_siblings,
        app_unresponsive,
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
        count_competing_keyboard_destinations, detached_menu, parentless_menu,
        resolve_owning_window, subtree_contains, AxWindowId, AxWindowRecord, WindowServerRow,
    };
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
            drop,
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
                window_id: requested,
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
        subtree_contains(
            0,
            &target,
            |&i, max| {
                assert!(max > 0, "children read after the budget is full");
                tree[i].iter().copied().take(max).collect()
            },
            |a, b| a == b,
            max_nodes,
        )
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
        let found = subtree_contains(
            0,
            &5,
            |&i: &usize, max| {
                asked.set(asked.get().max(max));
                wide.get(i)
                    .map_or(vec![], |c| c.iter().copied().take(max).collect())
            },
            |a, b| a == b,
            3,
        );
        assert!(!found, "a child past the budget is never read");
        assert_eq!(asked.get(), 2, "children are read only up to the room left");
    }

    #[test]
    fn a_menu_is_detached_only_when_it_answers_no_parent_and_no_window() {
        // (role, AXParent, AXParent absent, AXWindow absent)
        let nodes = [
            ("AXMenuItem", Some(1), false, false),
            ("AXMenu", None, true, true),
            ("AXMenuItem", Some(3), false, false),
            ("AXMenu", None, true, false),
            ("AXMenuItem", Some(5), false, false),
            ("AXMenu", None, false, true),
        ];
        let detached = |item: usize| {
            detached_menu(
                item,
                |&i| Some(nodes[i].0.to_owned()),
                |&i| nodes[i].1,
                |&i, attr| match attr {
                    "AXParent" => nodes[i].2,
                    "AXWindow" => nodes[i].3,
                    _ => false,
                },
            )
        };
        assert_eq!(detached(0), Some(1));
        assert_eq!(detached(2), None, "a menu whose AXWindow read failed");
        assert_eq!(detached(4), None, "a menu whose AXParent read failed");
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
        super::inspect_ancestry(
            start,
            |&i| (tree[i].0 != "?").then(|| tree[i].0.to_owned()),
            |&i| tree[i].1,
            |i, attr| attr == "AXParent" && parent_absent(i),
            |&i| Some((0..tree.len()).filter(|&c| tree[c].1 == Some(i)).collect()),
            |a, b| a == b,
        )
    }

    #[test]
    fn only_an_unblocked_web_descendant_supplies_a_page_window() {
        use super::SheetTarget::*;
        let tree = [
            ("AXWindow", None),
            ("AXWebArea", Some(0)),
            ("AXButton", Some(1)),
            ("AXButton", Some(0)),
            ("AXSheet", Some(0)),
        ];
        assert_eq!(inspect(&tree[..4], 2, |_| false), Some(Web(0)));
        // A web sibling is not an ancestor of a browser toolbar button.
        assert_eq!(inspect(&tree[..4], 3, |_| false), Some(Clear));
        assert_eq!(inspect(&tree, 2, |_| false), Some(Blocked));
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
        // A menu whose AXParent read failed may belong to the blocked window.
        let menu = [("AXMenu", None), ("AXMenuItem", Some(0))];
        assert_eq!(blocked_with_absent_parent(&menu, 1, |_| false), None);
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
}
