// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! UI Automation (UIA) tree walking for Windows.
//!
//! Produces the same Markdown format as the macOS AX tree:
//!   `INDENT- [N] ControlType "Name" [value="..." id=... selected=true actions=[...]]`
//!   `INDENT- ControlType "Name" = "Value" [id=... enabled=false]` (non-indexed read-only elements)
//!
//! `selected=true|false` appears when the element exposes a toggle or
//! selection state (TogglePattern or SelectionItemPattern), matching the
//! `selected` field of the structured `elements` entry.
//!
//! Uses IUIAutomation COM interface (available Windows 7+).
//! Uses IUIAutomationCacheRequest to batch-fetch each element's properties in
//! one RPC (avoids per-property cross-process calls that make Chrome's
//! 5000-node tree take >4s when reading each property individually). See
//! [`nav`] for which children may arrive together.

use cua_driver_core::accessibility::walk::{anonymous_wrapper, child_depths, Walk};
use cua_driver_core::accessibility::{Frame, Node};
use cua_driver_core::desktop_state::{desktop, DesktopState};
use cua_driver_core::walk_budget::WalkBudget;
use std::time::{Duration, Instant};
use windows::core::Interface;
use windows::Win32::Foundation::{HWND, TRUE};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_BSTR, VT_I4};
use windows::Win32::UI::Accessibility::{
    IUIAutomationElement, IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationSelectionItemPattern, ToggleState_Off, ToggleState_On, TreeScope_Children,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
    UIA_ExpandCollapsePatternId, UIA_HelpTextPropertyId, UIA_InvokePatternId,
    UIA_IsEnabledPropertyId, UIA_IsExpandCollapsePatternAvailablePropertyId,
    UIA_IsInvokePatternAvailablePropertyId, UIA_IsPasswordPropertyId,
    UIA_IsRangeValuePatternAvailablePropertyId, UIA_IsScrollPatternAvailablePropertyId,
    UIA_IsSelectionItemPatternAvailablePropertyId, UIA_IsTextPatternAvailablePropertyId,
    UIA_IsTogglePatternAvailablePropertyId, UIA_IsValuePatternAvailablePropertyId,
    UIA_NamePropertyId, UIA_NativeWindowHandlePropertyId, UIA_SelectionItemIsSelectedPropertyId,
    UIA_SelectionItemPatternId, UIA_ToggleToggleStatePropertyId, UIA_ValueValuePropertyId,
    UIA_PROPERTY_ID,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongW, IsChild, IsWindow, IsWindowVisible, BS_3STATE, BS_AUTO3STATE, BS_AUTOCHECKBOX,
    BS_AUTORADIOBUTTON, BS_CHECKBOX, BS_GROUPBOX, BS_RADIOBUTTON, BS_TYPEMASK, GWL_STYLE,
};

pub(crate) mod click;
pub mod fg_bypass;
pub(crate) mod focused_document;
pub(crate) mod focused_element;
pub(crate) mod nav;
#[cfg(test)]
mod row_tests;
pub mod scroll;
pub mod snapshot;
pub(crate) mod text;
mod tooltip;
pub mod windows_enum;
pub use snapshot::Snapshots;

/// Default cap; callers can override via [`walk_tree_bounded`].
pub const DEFAULT_MAX_DEPTH: usize = 25;
/// Default cap; callers can override via [`walk_tree_bounded`].
pub const DEFAULT_MAX_TOTAL_ELEMENTS: usize = 5000;

/// A single node in the accessibility tree.
///
/// Same shape for the UIA primary path AND the MSAA fallback (used for
/// SAL/VCL window classes — see `msaa.rs`). MSAA-only fields use the
/// `_ptr is IAccessible` / `msaa_role = Some(...)` discriminator.
#[derive(Clone)]
pub struct UiaNode {
    pub element_index: Option<usize>,
    pub control_type: String,
    pub name: Option<String>,
    pub value: Option<String>,
    pub automation_id: Option<String>,
    pub help_text: Option<String>,
    pub actions: Vec<String>,
    /// Enabled state reported by UIA. `None` is reserved for fallback
    /// backends that cannot establish it.
    pub enabled: Option<bool>,
    /// Toggle/selection state when the element exposes one of those patterns.
    pub selected: Option<bool>,
    /// UIA `IsPassword`: `Some(true)` for a password field, `Some(false)` for
    /// an `Edit` control that is not one, `None` when unknown or
    /// not applicable (non-text elements, MSAA fallback).
    pub is_password: Option<bool>,
    /// Raw COM pointer (IUIAutomationElement for UIA path, IAccessible for
    /// MSAA path) as usize. Retained — `Snapshots` Drop releases it via
    /// the `kind`-appropriate vtable.
    pub element_ptr: usize,
    /// Screen-coordinate center, captured at walk time to avoid later COM calls.
    pub center_x: i32,
    pub center_y: i32,
    /// Full screen-coord rect (left, top, right, bottom). Available for
    /// elements that report a meaningful bounding box. Used by the click
    /// tool when `action:"expand"` needs the right-edge offset.
    pub rect: Option<(i32, i32, i32, i32)>,
    /// MSAA role code (e.g. 0x38 = `ROLE_SYSTEM_BUTTONDROPDOWN`). `Some`
    /// iff this node came from the MSAA walker — the click tool checks
    /// this to route `action:"expand"` to a right-edge SendInput click
    /// instead of an unsupported UIA pattern lookup.
    pub msaa_role: Option<i32>,
    /// Depth in the rendered markdown tree (matches the `lines` indent
    /// level). Defaults to 0 when the node came from a builder that
    /// doesn't track depth.
    pub depth: usize,
    /// `element_index` of the nearest actionable ancestor, if any.
    /// Mirrors the markdown's parent-of-this-row.
    pub parent_element_index: Option<usize>,
    /// True when this node is below a UIA Document control. Browser-owned
    /// consent chrome must never match renderer-controlled descendants.
    pub in_web_content: bool,
}

impl UiaNode {
    pub(crate) fn row(&self) -> Node<'_> {
        Node {
            index: self.element_index,
            role: &self.control_type,
            depth: self.depth,
            parent: self.parent_element_index,
            in_web_content: self.in_web_content,
            label: self
                .name
                .as_deref()
                .or(self.value.as_deref())
                .or(self.automation_id.as_deref())
                .or(self.help_text.as_deref()),
            automation_id: self.automation_id.as_deref(),
            value: self.value.as_deref(),
            enabled: self.enabled,
            selected: self.selected,
            is_password: self.is_password,
            actions: &self.actions,
            frame: self.rect.map(|(l, t, r, b)| {
                Frame::Pixels(
                    l,
                    t,
                    r.saturating_sub(l).max(0) as u32,
                    b.saturating_sub(t).max(0) as u32,
                )
            }),
            ..Default::default()
        }
    }
}

pub struct UiaTreeResult {
    pub tree_markdown: String,
    pub nodes: Vec<UiaNode>,
    /// True when the unprojected native walk visited every node exposed by
    /// the selected root without a bound or enumeration failure skipping a
    /// node/subtree. A `query` only projects the response and does not change
    /// this underlying snapshot property.
    pub elements_complete: bool,
}

type WalkState<'a> = Walk<'a, UiaNode, DEFAULT_MAX_DEPTH>;

/// A generic container UIA reports with nothing of its own: no name, value,
/// automation id, help text or action. Chromium and Electron expose every
/// nested `<div>` this way, so counting each one against `max_depth` spent
/// the depth budget before the walk reached the panes and toolbars inside
/// (#6270). Such a node has no row, as before; it also spends no `max_depth`.
/// The macOS walker collapses unnamed `AXGroup`/`AXScrollArea` the same way.
pub(crate) fn is_anonymous_wrapper(
    control_type: &str,
    name: Option<&str>,
    value: Option<&str>,
    automation_id: Option<&str>,
    help_text: Option<&str>,
    has_actions: bool,
) -> bool {
    anonymous_wrapper(
        matches!(control_type, "Group" | "Pane" | "Custom"),
        [name, value, automation_id, help_text],
        || has_actions,
    )
}

/// Walk the UIA tree for the window with the given HWND.
pub fn walk_tree(hwnd: u64, query: Option<&str>) -> UiaTreeResult {
    walk_tree_bounded(hwnd, query, DEFAULT_MAX_TOTAL_ELEMENTS, DEFAULT_MAX_DEPTH)
}

fn exact_menu_path_matches(nodes: &[UiaNode], path: &[String]) -> Vec<usize> {
    let mut positions = std::collections::HashMap::new();
    cua_driver_core::accessibility::menu_matches(
        path,
        nodes.iter().enumerate().map(|(i, n)| {
            let parent = n
                .parent_element_index
                .and_then(|index| positions.get(&index).copied());
            if let Some(index) = n.element_index {
                positions.insert(index, i);
            }
            let name = n
                .name
                .as_deref()
                .filter(|_| matches!(n.control_type.as_str(), "Menu" | "MenuBar" | "MenuItem"));
            (parent, name, n.enabled)
        }),
    )
}

/// Short-lived menus and browser reads keep the walk's references until
/// the exact native action finishes. This also covers a cancelled waiter.
#[derive(Default)]
pub(crate) struct WalkNodes(pub(crate) Vec<UiaNode>);

impl WalkNodes {
    pub(crate) fn read(hwnd: u64) -> Self {
        Self(walk_tree(hwnd, None).nodes)
    }
}

impl std::ops::Deref for WalkNodes {
    type Target = [UiaNode];

    fn deref(&self) -> &[UiaNode] {
        &self.0
    }
}

impl Drop for WalkNodes {
    fn drop(&mut self) {
        unsafe { release_walk_nodes(std::mem::take(&mut self.0)) }
    }
}

unsafe fn release_walk_nodes(nodes: Vec<UiaNode>) {
    use windows::Win32::UI::Accessibility::IAccessible;
    for node in nodes {
        if node.element_ptr == 0 {
            continue;
        }
        if node.msaa_role.is_some() {
            drop(IAccessible::from_raw(node.element_ptr as *mut _));
        } else {
            drop(IUIAutomationElement::from_raw(node.element_ptr as *mut _));
        }
    }
}

unsafe fn invoke_menu_element(element_ptr: usize, final_segment: bool) -> Result<(), String> {
    let element =
        std::mem::ManuallyDrop::new(IUIAutomationElement::from_raw(element_ptr as *mut _));
    if !final_segment {
        if let Ok(pattern) = element.GetCurrentPattern(UIA_ExpandCollapsePatternId) {
            if let Ok(expand) = pattern.cast::<IUIAutomationExpandCollapsePattern>() {
                return expand
                    .Expand()
                    .map_err(|error| format!("ExpandCollapse.Expand failed: {error}"));
            }
        }
    }
    if let Ok(pattern) = element.GetCurrentPattern(UIA_InvokePatternId) {
        if let Ok(invoke) = pattern.cast::<IUIAutomationInvokePattern>() {
            return invoke
                .Invoke()
                .map_err(|error| format!("InvokePattern.Invoke failed: {error}"));
        }
    }
    if final_segment {
        if let Ok(pattern) = element.GetCurrentPattern(UIA_SelectionItemPatternId) {
            if let Ok(selection) = pattern.cast::<IUIAutomationSelectionItemPattern>() {
                return selection
                    .Select()
                    .map_err(|error| format!("SelectionItem.Select failed: {error}"));
            }
        }
    }
    Err("element exposes no usable native menu pattern".into())
}

/// The one enabled node that `path` names at `depth`.
fn usable_menu_segment(nodes: &[UiaNode], path: &[String], depth: usize) -> Result<usize, String> {
    let index = match exact_menu_path_matches(nodes, &path[..=depth]).as_slice() {
        [index] => *index,
        matches => {
            let problem = if matches.is_empty() {
                "was not found"
            } else {
                "is ambiguous"
            };
            return Err(format!(
                "menu path segment {depth} {problem}; read the window with get_window_state for \
                 the exact menu titles"
            ));
        }
    };
    if nodes[index].enabled == Some(false) {
        return Err(format!(
            "menu path segment {depth}: menu path segment {depth} is disabled"
        ));
    }
    if nodes[index].msaa_role.is_some() {
        return Err(format!(
            "menu path segment {depth}: menu path segment {depth} is exposed only through MSAA, \
             not UI Automation"
        ));
    }
    Ok(index)
}

/// How long an opened menu gets to show the next segment.
const MENU_HOP: Duration = Duration::from_millis(80);
/// Pause between two reads of a menu that announced nothing. Menus drawn inside
/// their window (WPF, WinUI) raise no window event when they open.
const MENU_RETRY: Duration = Duration::from_millis(20);

/// Read until `read` succeeds: at once, on every change of the desktop, each
/// `retry` without one, and once more when `deadline` has come. The last miss
/// is the answer then.
fn read_until_usable<T>(
    desktop: &DesktopState,
    deadline: Instant,
    retry: Duration,
    mut read: impl FnMut() -> Result<T, String>,
) -> Result<T, String> {
    let mut miss = String::new();
    let found = desktop.await_fact(deadline, retry, retry, || {
        read().map_err(|error| miss = error).ok()
    });
    found.ok_or(miss)
}

/// Resolve and invoke an exact application menu path from fresh UIA state at
/// every hop. No cached element index survives a menu mutation. A segment that
/// cannot be used yet is read again until `settled_by`, since a window that
/// just came forward may still be enabling its commands, and for [`MENU_HOP`]
/// after the menu that holds it was opened.
pub fn invoke_menu_path(hwnd: u64, path: &[String], settled_by: Instant) -> Result<(), String> {
    let mut deadline = settled_by;
    for depth in 0..path.len() {
        let (nodes, index) = read_until_usable(desktop(), deadline, MENU_RETRY, || {
            let nodes = WalkNodes::read(hwnd);
            usable_menu_segment(&nodes, path, depth).map(|index| (nodes, index))
        })?;
        let invoked =
            unsafe { invoke_menu_element(nodes[index].element_ptr, depth + 1 == path.len()) };
        invoked.map_err(|error| format!("menu path segment {depth}: {error}"))?;
        deadline = settled_by.max(Instant::now() + MENU_HOP);
    }
    Ok(())
}

/// Walk the UIA tree with caller-supplied caps. `max_elements`/`max_depth`
/// truncate the walk and the rendered markdown identically. These caps
/// protect against Electron / large web apps that produce 10k+
/// element trees and blow context windows.
pub fn walk_tree_bounded(
    hwnd: u64,
    query: Option<&str>,
    max_elements: usize,
    max_depth: usize,
) -> UiaTreeResult {
    let mut budget = WalkBudget::nodes_only(max_elements);
    walk_tree_budgeted(hwnd, query, max_depth, &mut budget)
}

/// [`walk_tree_bounded`] under a caller's [`WalkBudget`], checked per node of
/// the UIA (and MSAA) walk. Each UIA node is fetched by its own call, so the
/// budget also bounds the work the target does; a single slow call is still
/// bounded only by the caller's backstop. Read the outcome from `budget`
/// afterwards.
pub fn walk_tree_budgeted(
    hwnd: u64,
    query: Option<&str>,
    max_depth: usize,
    budget: &mut WalkBudget,
) -> UiaTreeResult {
    unsafe { walk_tree_unsafe(hwnd, query, max_depth, budget, None) }
}

/// Only an authorized window-state read can supplement UIA with a popup
/// outside this window's native subtree. Keep recording and action walks local.
pub(crate) fn walk_window_state(
    pid: u32,
    hwnd: u64,
    query: Option<&str>,
    max_depth: usize,
    budget: &mut WalkBudget,
) -> UiaTreeResult {
    unsafe { walk_tree_unsafe(hwnd, query, max_depth, budget, Some(pid)) }
}

#[derive(Debug, PartialEq, Eq)]
enum TreeReader {
    Msaa,
    Uia,
    Refused(String),
}

/// Refuse only a UIA walk: walking a higher-integrity window's tree has crashed
/// uiautomationcore.dll inside the Driver (#3656). A window read through MSAA
/// never enters that DLL's walk, so it needs no integrity check.
fn tree_reader(msaa: bool, refusal: impl FnOnce() -> Option<String>) -> TreeReader {
    if msaa {
        return TreeReader::Msaa;
    }
    refusal().map_or(TreeReader::Uia, TreeReader::Refused)
}

unsafe fn walk_tree_unsafe(
    hwnd: u64,
    query: Option<&str>,
    max_depth: usize,
    budget: &mut WalkBudget,
    popup_pid: Option<u32>,
) -> UiaTreeResult {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
    };
    let hwnd_win = HWND(hwnd as *mut _);
    // Layered + noactivate + toolwindow overlays (the Wails floating ball in
    // #5783) have been seen to crash uiautomationcore.dll during the subtree
    // walk, taking the daemon down. Walk them through MSAA, like SAL windows.
    let mask = WS_EX_LAYERED.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0;
    let floating_overlay = GetWindowLongPtrW(hwnd_win, GWL_EXSTYLE) as u32 & mask == mask;

    // SAL (LibreOffice / OpenOffice) fallback: ALL SAL-class windows go
    // through the MSAA walker.
    //
    // Two reasons:
    //   1. **Hang avoidance** for SALSUBFRAME / SALMENU / SALTMPSUBFRAME —
    //      VCL's UIA provider hangs on cached reads under the daemon's MTA
    //      pool, wasting the timeout_ms walk budget.
    //   2. **Role fidelity** for SALFRAME (main document window, Recovery
    //      dialog) — UIA technically walks fine, but the built-in
    //      MSAA→UIA proxy collapses `ROLE_SYSTEM_BUTTONDROPDOWN` (0x38) to
    //      a featureless `SplitButton` with no separable dropdown
    //      affordance. MSAA via oleacc.dll preserves the role, letting
    //      the click tool route `action:"expand"` to a right-edge
    //      SendInput click that opens the dropdown half (e.g. LO Writer
    //      "Font Color" → SALTMPSUBFRAME color picker).
    //
    // The UIA pattern dispatches we lose for SALFRAME (Toggle / Select /
    // ExpandCollapse) only matter for WinUI3 controls, which VCL doesn't
    // host. Net win.
    let msaa =
        floating_overlay || crate::win32::combo::class_name(hwnd as isize).starts_with("SAL");
    match tree_reader(msaa, || crate::input::uia_walk_blocked_by_uipi(hwnd)) {
        TreeReader::Msaa => {
            return crate::msaa::walk_msaa_tree_budgeted(hwnd, query, max_depth, budget)
        }
        TreeReader::Refused(refusal) => return unread_tree(refusal),
        TreeReader::Uia => {}
    }

    nav::with_client(|client| walk_client(client, hwnd_win, query, max_depth, budget, popup_pid))
        .unwrap_or_else(unread_tree)
}

fn unread_tree(why: String) -> UiaTreeResult {
    UiaTreeResult {
        tree_markdown: why,
        nodes: Vec::new(),
        elements_complete: false,
    }
}

unsafe fn walk_client(
    client: &nav::Client,
    hwnd: HWND,
    query: Option<&str>,
    max_depth: usize,
    budget: &mut WalkBudget,
    popup_pid: Option<u32>,
) -> UiaTreeResult {
    // A single transient provider error (commonly E_FAIL / 0x80004005 from a
    // control rebuilding its automation subtree mid-walk) must not take down
    // the whole snapshot — the same call usually succeeds a beat later. Retry
    // the root a few times with a short backoff before giving up, so one
    // misbehaving provider doesn't force the agent down to pixel mode. See
    // #1881. A later node that fails is skipped and marks the tree incomplete.
    const MAX_ATTEMPTS: u32 = 3;
    let mut attempt = 1;
    let root_elem = loop {
        match client
            .automation
            .ElementFromHandleBuildCache(hwnd, &client.one)
        {
            Ok(root) => break root,
            Err(e) if attempt == MAX_ATTEMPTS || !IsWindow(Some(hwnd)).as_bool() => {
                return unread_tree(format!(
                    "ElementFromHandle failed after {attempt} attempts: {e}"
                ))
            }
            Err(_) => attempt += 1,
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    };

    let mut state = WalkState::new(budget, max_depth);
    if let Some(q) = query {
        state.budget.count_matches(q);
    }
    state.complete = client.complete;
    let whole_window = Walker { client };
    whole_window.walk_root(&root_elem, &mut state);

    // A hosted CoreWindow can expose its XAML controls under a separate
    // desktop root. Only a replacement tree can restart its query count.
    if state.indexed == 0 {
        state.mark_incomplete();
        if (state.budget.counts_matches() || !state.exhausted())
            && !state.budget.expired()
            && IsWindow(Some(hwnd)).as_bool()
        {
            state.budget.restart_matches();
            let mut fallback = WalkState::new(state.budget, max_depth);
            whole_window.walk_window_roots(hwnd, &mut fallback);
            if fallback.indexed > 0 {
                release_walk_nodes(std::mem::replace(&mut state.nodes, fallback.nodes));
                state.indexed = fallback.indexed;
                state.lines = fallback.lines;
            } else {
                release_walk_nodes(fallback.nodes);
            }
        }
    }

    if let Some(pid) = popup_pid {
        if state.can_fetch() && !state.nodes.iter().any(|n| n.control_type == "ToolTip") {
            if let Some(text) = tooltip::text(pid, hwnd) {
                tooltip::append(text, &mut state);
            }
        }
    }
    UiaTreeResult {
        tree_markdown: state.render(query),
        nodes: state.nodes,
        elements_complete: state.complete,
    }
}

// ApplicationFrameHost can own multiple unrelated frames. A hosted
// CoreWindow can also run in a different process from its parent frame.
// Only native window ancestry establishes membership in either case.
fn root_belongs_to_window(
    target: HWND,
    native: Option<HWND>,
    is_child: impl FnOnce(HWND, HWND) -> bool,
) -> bool {
    native.is_some_and(|hwnd| !hwnd.0.is_null() && (hwnd == target || is_child(target, hwnd)))
}

/// One element's place in the walk.
struct Place {
    depth: usize,
    logical_depth: usize,
    parent_index: Option<usize>,
    in_web_content: bool,
    /// Fetched together with its descendants (see [`nav::Client::visit_children`]).
    loaded: bool,
}

struct Walker<'a> {
    client: &'a nav::Client,
}

impl Walker<'_> {
    unsafe fn walk_root(&self, element: &IUIAutomationElement, state: &mut WalkState<'_>) {
        let root = Place {
            depth: 0,
            logical_depth: 0,
            parent_index: None,
            in_web_content: false,
            loaded: false,
        };
        self.walk(element, root, state);
    }

    /// Walk the desktop's other roots that belong to `target`.
    unsafe fn walk_window_roots(&self, target: HWND, state: &mut WalkState<'_>) {
        let automation = &self.client.automation;
        let roots = automation
            .GetRootElement()
            .and_then(|root| root.FindAll(TreeScope_Children, &automation.CreateTrueCondition()?))
            .and_then(|roots| Ok((0..roots.Length()?).map(move |i| roots.GetElement(i))));
        let roots = match roots {
            Ok(roots) => roots,
            Err(e) => {
                tracing::debug!(target: "uia", "desktop roots unavailable: {e}");
                state.mark_incomplete();
                return;
            }
        };
        for root in roots {
            if !state.can_fetch() {
                break;
            }
            let cached = root.and_then(|root| {
                let ours = root_belongs_to_window(
                    target,
                    root.CurrentNativeWindowHandle().ok(),
                    |parent, child| IsChild(parent, child).as_bool(),
                );
                ours.then(|| root.BuildUpdatedCache(&self.client.one))
                    .transpose()
            });
            match cached {
                Ok(Some(root)) => self.walk_root(&root, state),
                Ok(None) => {}
                Err(e) => {
                    tracing::debug!(target: "uia", "desktop root fetch failed: {e}");
                    state.mark_incomplete();
                }
            }
        }
    }

    /// Walk `element` and its descendants. Returns `false` when no sibling
    /// after `element` can be visited: the walk refused `element` itself, or
    /// the budget ran out below it.
    unsafe fn walk(
        &self,
        element: &IUIAutomationElement,
        place: Place,
        state: &mut WalkState<'_>,
    ) -> bool {
        if !state.enter(place.depth, place.logical_depth) {
            return false;
        }
        let emitted = emit_cached_node(
            element,
            place.depth,
            place.parent_index,
            place.in_web_content,
            state,
        );
        if !state.can_fetch() {
            return false;
        }
        let (depth, logical_depth) =
            child_depths(place.depth, place.logical_depth, emitted.anonymous_wrapper);
        let in_web_content = place.in_web_content || emitted.document;
        let walked = self
            .client
            .visit_children(element, place.loaded, |child, loaded| {
                let child_place = Place {
                    depth,
                    logical_depth,
                    parent_index: emitted.parent,
                    in_web_content,
                    loaded,
                };
                self.walk(child, child_place, state)
            });
        if walked.is_err() {
            state.mark_incomplete();
        }
        state.can_fetch()
    }
}

/// The properties the node projection reads, besides [`ACTIONS`].
const NODE_PROPERTIES: &[UIA_PROPERTY_ID] = &[
    UIA_ControlTypePropertyId,
    UIA_NamePropertyId,
    UIA_ValueValuePropertyId,
    UIA_AutomationIdPropertyId,
    UIA_HelpTextPropertyId,
    UIA_IsEnabledPropertyId,
    UIA_IsPasswordPropertyId,
    UIA_BoundingRectanglePropertyId,
    UIA_NativeWindowHandlePropertyId,
    UIA_ToggleToggleStatePropertyId,
    UIA_SelectionItemIsSelectedPropertyId,
];

/// What [`emit_cached_node`] tells the walker about one element.
struct Emitted {
    document: bool,
    /// The parent index its descendants inherit.
    parent: Option<usize>,
    /// See [`is_anonymous_wrapper`].
    anonymous_wrapper: bool,
}

/// Project one cached element into `nodes`/`lines`.
fn emit_cached_node(
    element: &IUIAutomationElement,
    depth: usize,
    parent_index: Option<usize>,
    in_web_content: bool,
    state: &mut WalkState<'_>,
) -> Emitted {
    let raw_control_type = read_cached_control_type(element);
    let projected_hwnd = (!in_web_content
        && matches!(raw_control_type.as_str(), "Pane" | "Unknown"))
    .then(|| unsafe { element.CachedNativeWindowHandle() }.ok())
    .flatten()
    .map(|h| h.0 as isize)
    .filter(|&raw| raw != 0);
    let projected_role = projected_hwnd.and_then(inspect_win32_control_role);
    let control_type = projected_role.map_or(raw_control_type, str::to_owned);
    let name = read_cached_bstr_name(element);
    let value = read_cached_bstr_value(element);
    let automation_id = read_cached_bstr(element, UIA_AutomationIdPropertyId);
    let help_text = read_cached_bstr(element, UIA_HelpTextPropertyId);
    let enabled = read_cached_bool(element, UIA_IsEnabledPropertyId);
    // A disabled control is indexed and published with `enabled: false`, as on
    // macOS: enablement is state the caller needs to read, not a reason to hide
    // the row. The token writers refuse it (`os::target::refuse_if_disabled`).
    let (mut actions, selected, has_value) = cached_actions(element, &control_type);
    if actions.is_empty() {
        if let Some((role, raw)) = projected_role.zip(projected_hwnd) {
            if let Some(action) = win32_fallback_action(role, raw) {
                actions.push(action.to_owned());
            }
        }
    }
    let win32_password = projected_role == Some("Edit")
        && projected_hwnd.is_some_and(|raw| crate::win32::edit::edit_for_window(raw).is_none());
    let is_password = text_entry_is_password(
        if win32_password {
            Some(true)
        } else {
            read_cached_is_password(element)
        },
        &control_type,
    );
    let value = if value.is_none()
        && is_password != Some(true)
        && projected_role == Some("Edit")
        && !has_value
    {
        projected_hwnd
            .and_then(read_win32_edit_text)
            .filter(|s| !s.trim().is_empty())
    } else {
        value
    };
    // Providers are expected to blank Value on password fields, but that is a
    // convention, not something UIA enforces. Never echo it once the element
    // says it is a password field.
    let value = redact_password_value(value, is_password);
    let is_actionable = !actions.is_empty();
    let anonymous_wrapper = is_anonymous_wrapper(
        &control_type,
        name.as_deref(),
        value.as_deref(),
        automation_id.as_deref(),
        help_text.as_deref(),
        is_actionable,
    );
    let has_content = name
        .as_deref()
        .map(|s| !s.trim().is_empty())
        .unwrap_or(false)
        || value
            .as_deref()
            .map(|s| !s.trim().is_empty())
            .unwrap_or(false);

    let document = control_type.eq_ignore_ascii_case("Document");
    let mut emitted_parent: Option<usize> = parent_index;
    if is_actionable || has_content {
        let element_index = is_actionable.then_some(state.indexed);
        emitted_parent = element_index.or(parent_index);
        let (center_x, center_y, rect) = if is_actionable {
            read_cached_bounding_rect_full(element)
        } else {
            (0, 0, None)
        };
        let node = UiaNode {
            element_index,
            control_type,
            name,
            value,
            automation_id,
            help_text,
            actions,
            enabled,
            selected,
            is_password,
            element_ptr: element.clone().into_raw() as usize,
            center_x,
            center_y,
            rect,
            msaa_role: None,
            depth,
            parent_element_index: parent_index,
            in_web_content,
        };
        let line = Some(format_node_line(&node));
        state.push(node, depth, element_index, line);
    }
    Emitted {
        document,
        parent: emitted_parent,
        anonymous_wrapper,
    }
}

const EM_GETPASSWORDCHAR: u32 = 0x00D2;

/// Map a standard Win32 child control class/style to its semantic UIA role when
/// UIA degrades the control to a bare-HWND `Pane`/`Unknown` (e.g. `#32770` file
/// dialogs). `ComboBoxEx32`, `ComboLBox`, and `BS_GROUPBOX` stay unmapped.
fn win32_control_role(class: &str, style: i32) -> Option<&'static str> {
    if crate::win32::edit::is_edit_class(class) {
        Some("Edit")
    } else if crate::win32::combo::is_combo_class(class) {
        Some("ComboBox")
    } else if class.eq_ignore_ascii_case("Button") {
        match style & BS_TYPEMASK {
            BS_CHECKBOX | BS_AUTOCHECKBOX | BS_3STATE | BS_AUTO3STATE => Some("CheckBox"),
            BS_RADIOBUTTON | BS_AUTORADIOBUTTON => Some("RadioButton"),
            BS_GROUPBOX => None,
            _ => Some("Button"),
        }
    } else {
        None
    }
}

pub(crate) fn inspect_win32_control_role(raw_hwnd: isize) -> Option<&'static str> {
    let class = crate::win32::combo::class_name(raw_hwnd);
    if class.is_empty() {
        return None;
    }
    let style = unsafe { GetWindowLongW(HWND(raw_hwnd as *mut _), GWL_STYLE) };
    win32_control_role(&class, style)
}

fn win32_fallback_action(role: &str, raw_hwnd: isize) -> Option<&'static str> {
    if !unsafe { IsWindowVisible(HWND(raw_hwnd as *mut _)) }.as_bool() {
        return None;
    }
    match role {
        "Edit" if crate::win32::edit::edit_for_window(raw_hwnd).is_some_and(|e| !e.read_only) => {
            Some("set_value")
        }
        "Button" => Some("invoke"),
        "CheckBox" => Some("toggle"),
        "RadioButton" => Some("select"),
        "ComboBox" => Some("set_value"),
        _ => None,
    }
}

/// Read text from a non-password native Win32 `Edit` control via `WM_GETTEXT`
/// when UIA `ValuePattern` is unavailable.
pub(crate) fn read_win32_edit_text(raw_hwnd: isize) -> Option<String> {
    let edit = crate::win32::edit::edit_for_window(raw_hwnd)?;
    if crate::win32::combo::send(edit.hwnd, EM_GETPASSWORDCHAR, 0, 0) != Some(0) {
        return None;
    }
    crate::win32::combo::window_text(edit.hwnd)
}

/// Keep `IsPassword` where it carries information: always when it is true,
/// and as an explicit `false` only on `Edit` controls, the control type UIA
/// gives a password field. Action names are no guide here: a slider's
/// RangeValuePattern also maps to `set_value`, and a read-only text surface's
/// TextPattern to `text`.
pub(crate) fn text_entry_is_password(
    is_password: Option<bool>,
    control_type: &str,
) -> Option<bool> {
    match is_password {
        Some(true) => Some(true),
        Some(false) if control_type == "Edit" => Some(false),
        _ => None,
    }
}

/// Drop an element's value when it reports itself as a password field, so a
/// provider that does not blank Value cannot leak the secret through `value`,
/// the label fallback, or the Markdown row.
pub(crate) fn redact_password_value(
    value: Option<String>,
    is_password: Option<bool>,
) -> Option<String> {
    if is_password == Some(true) {
        None
    } else {
        value
    }
}

fn read_cached_control_type(element: &IUIAutomationElement) -> String {
    unsafe {
        element
            .CachedControlType()
            .ok()
            .map(|ct| control_type_name(ct.0))
            .unwrap_or_else(|| "Unknown".into())
    }
}

fn read_cached_bstr_name(element: &IUIAutomationElement) -> Option<String> {
    unsafe {
        let bstr = element.CachedName().ok()?;
        let s = bstr.to_string();
        if s.trim().is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

fn read_cached_bstr_value(element: &IUIAutomationElement) -> Option<String> {
    read_cached_bstr(element, UIA_ValueValuePropertyId)
}

fn read_cached_bstr(
    element: &IUIAutomationElement,
    property_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<String> {
    unsafe {
        let variant = element.GetCachedPropertyValue(property_id).ok()?;
        if variant.vt() == VT_BSTR {
            let s = variant.Anonymous.Anonymous.Anonymous.bstrVal.to_string();
            if s.trim().is_empty() {
                None
            } else {
                Some(s)
            }
        } else {
            None
        }
    }
}

fn read_cached_bool(
    element: &IUIAutomationElement,
    property_id: windows::Win32::UI::Accessibility::UIA_PROPERTY_ID,
) -> Option<bool> {
    unsafe { variant_bool(&element.GetCachedPropertyValue(property_id).ok()?) }
}

/// UIA `IsPassword`, or `None` when the provider does not support it. The
/// plain `GetCachedPropertyValue` substitutes the property's default `false`
/// for an unsupported property, which would report an unknown field as known
/// not to be a password field.
fn read_cached_is_password(element: &IUIAutomationElement) -> Option<bool> {
    unsafe {
        variant_bool(
            &element
                .GetCachedPropertyValueEx(UIA_IsPasswordPropertyId, TRUE.as_bool())
                .ok()?,
        )
    }
}

/// A `VT_BOOL` variant's value; `None` for any other type, including the
/// not-supported sentinel.
unsafe fn variant_bool(variant: &VARIANT) -> Option<bool> {
    if variant.vt() == VT_BOOL {
        Some(variant.Anonymous.Anonymous.Anonymous.boolVal.as_bool())
    } else {
        None
    }
}

/// Read bounding rect as (center_x, center_y, Some((l,t,r,b))). Returns
/// rect=None when the element has no meaningful BoundingRectangle (offscreen
/// containers, structure-only elements).
type BoundingRect = (i32, i32, i32, i32);

fn read_cached_bounding_rect_full(
    element: &IUIAutomationElement,
) -> (i32, i32, Option<BoundingRect>) {
    unsafe {
        match element.CachedBoundingRectangle() {
            Ok(r) if r.right > r.left && r.bottom > r.top => (
                (r.left + r.right) / 2,
                (r.top + r.bottom) / 2,
                Some((r.left, r.top, r.right, r.bottom)),
            ),
            _ => (0, 0, None),
        }
    }
}

// Projection needs capabilities, not eight COM pattern objects per node.
// Keep their order (including both numeric and text value patterns). Actions
// still resolve the live pattern on the retained element immediately before use.
const ACTIONS: &[(UIA_PROPERTY_ID, &str)] = &[
    (UIA_IsInvokePatternAvailablePropertyId, "invoke"),
    (UIA_IsTogglePatternAvailablePropertyId, "toggle"),
    (UIA_IsSelectionItemPatternAvailablePropertyId, "select"),
    (UIA_IsExpandCollapsePatternAvailablePropertyId, "expand"),
    (UIA_IsValuePatternAvailablePropertyId, "set_value"),
    (UIA_IsRangeValuePatternAvailablePropertyId, "set_value"),
    (UIA_IsTextPatternAvailablePropertyId, "text"),
    (UIA_IsScrollPatternAvailablePropertyId, "scroll"),
];

fn cached_actions(
    element: &IUIAutomationElement,
    control_type: &str,
) -> (Vec<String>, Option<bool>, bool) {
    let mut actions = Vec::new();
    let mut selected = None;
    let mut has_value = false;
    let mut toggle = false;
    for &(id, action) in ACTIONS {
        if read_cached_bool(element, id) != Some(true) {
            continue;
        }
        actions.push(action.to_owned());
        if id == UIA_IsExpandCollapsePatternAvailablePropertyId {
            actions.push("collapse".into());
        }
        if id == UIA_IsTogglePatternAvailablePropertyId {
            toggle = true;
            selected = cached_toggle(element);
        } else if id == UIA_IsSelectionItemPatternAvailablePropertyId && !toggle {
            selected = read_cached_bool(element, UIA_SelectionItemIsSelectedPropertyId);
        } else if id == UIA_IsValuePatternAvailablePropertyId {
            has_value = true;
        }
    }
    // WPF menu peers without an advertised pattern can still be invoked
    // by point or by retrying the live pattern at action time.
    if actions.is_empty() && control_type == "MenuItem" {
        actions.push("invoke".into());
    }
    (actions, selected, has_value)
}

fn cached_toggle(element: &IUIAutomationElement) -> Option<bool> {
    unsafe {
        let state = element
            .GetCachedPropertyValueEx(UIA_ToggleToggleStatePropertyId, true)
            .ok()?;
        if state.vt() != VT_I4 {
            return None;
        }
        match state.Anonymous.Anonymous.Anonymous.lVal {
            value if value == ToggleState_On.0 => Some(true),
            value if value == ToggleState_Off.0 => Some(false),
            _ => None,
        }
    }
}

fn control_type_name(id: i32) -> String {
    match id {
        50000 => "Button",
        50001 => "Calendar",
        50002 => "CheckBox",
        50003 => "ComboBox",
        50004 => "Edit",
        50005 => "Hyperlink",
        50006 => "Image",
        50007 => "ListItem",
        50008 => "List",
        50009 => "Menu",
        50010 => "MenuBar",
        50011 => "MenuItem",
        50012 => "ProgressBar",
        50013 => "RadioButton",
        50014 => "ScrollBar",
        50015 => "Slider",
        50016 => "Spinner",
        50017 => "StatusBar",
        50018 => "Tab",
        50019 => "TabItem",
        50020 => "Text",
        50021 => "ToolBar",
        50022 => "ToolTip",
        50023 => "Tree",
        50024 => "TreeItem",
        50025 => "Custom",
        50026 => "Group",
        50027 => "Thumb",
        50028 => "DataGrid",
        50029 => "DataItem",
        50030 => "Document",
        50031 => "SplitButton",
        50032 => "Window",
        50033 => "Pane",
        50034 => "Header",
        50035 => "HeaderItem",
        50036 => "Table",
        50037 => "TitleBar",
        50038 => "Separator",
        50039 => "SemanticZoom",
        50040 => "AppBar",
        _ => "Unknown",
    }
    .into()
}

pub(crate) fn format_node_line(node: &UiaNode) -> String {
    node.row().markdown(
        cua_driver_contract::Platform::Windows,
        node.name.as_deref(),
        node.help_text.as_deref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_uia_refusal_does_not_stop_an_msaa_read() {
        let refused = || Some("uia_integrity_unknown: denied".to_owned());
        assert_eq!(tree_reader(true, refused), TreeReader::Msaa);
        assert_eq!(
            tree_reader(false, refused),
            TreeReader::Refused("uia_integrity_unknown: denied".into())
        );
        assert_eq!(tree_reader(false, || None), TreeReader::Uia);
    }

    #[test]
    fn desktop_fallback_excludes_other_frames_in_the_same_host_process() {
        let settings = HWND(101 as *mut _);
        let calculator = HWND(102 as *mut _);
        let settings_core = HWND(103 as *mut _);
        let calculator_core = HWND(104 as *mut _);
        let is_child = |parent, child| {
            (parent, child) == (settings, settings_core)
                || (parent, child) == (calculator, calculator_core)
        };
        let accepts = |native| root_belongs_to_window(settings, native, is_child);

        assert!(!accepts(Some(calculator)));
        assert!(!accepts(Some(calculator_core)));
        assert!(!accepts(None));
        assert!(!accepts(Some(HWND::default())));
        assert!(accepts(Some(settings)));
        assert!(accepts(Some(settings_core)));
    }

    #[test]
    fn a_menu_segment_is_read_at_once_on_a_change_and_at_the_deadline() {
        use cua_driver_core::desktop_state::{Event, Window};
        let desktop = DesktopState::default();
        let hour = Duration::from_secs(3600);
        // Shown already: the hop costs one read and no pause, even when its
        // time is over.
        for deadline in [Instant::now() + hour, Instant::now()] {
            assert_eq!(
                read_until_usable(&desktop, deadline, hour, || Ok("Save")),
                Ok("Save")
            );
        }

        // The menu opens during the first read. Its notice leads to the second.
        let mut reads = 0;
        let shown = read_until_usable(&desktop, Instant::now() + hour, hour, || {
            reads += 1;
            if reads == 2 {
                return Ok("Save");
            }
            desktop.publish(Event::Open(Window::default()));
            Err("was not found".into())
        });
        assert_eq!((shown, reads), (Ok("Save"), 2));

        // Never shown: the last read's own reason, once the time is up.
        let (mut reads, started) = (0, Instant::now());
        let missed = read_until_usable(&desktop, started + MENU_HOP, MENU_RETRY, || {
            reads += 1;
            Err::<(), _>(format!("miss {reads}"))
        });
        assert!(started.elapsed() >= MENU_HOP && reads >= 2);
        assert_eq!(missed, Err(format!("miss {reads}")));
    }

    #[test]
    fn a_disabled_control_row_says_so() {
        let node = UiaNode {
            element_index: Some(7),
            control_type: "CheckBox".into(),
            name: Some("Reset".into()),
            value: None,
            automation_id: Some("chk-reset".into()),
            help_text: None,
            actions: vec!["toggle".into()],
            enabled: Some(false),
            selected: Some(false),
            is_password: None,
            element_ptr: 0,
            center_x: 0,
            center_y: 0,
            rect: None,
            msaa_role: None,
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
        };
        assert_eq!(
            format_node_line(&node),
            "- [7] CheckBox \"Reset\" [id=chk-reset enabled=false selected=false actions=[toggle]]"
        );
        let enabled = UiaNode {
            enabled: Some(true),
            ..node
        };
        assert_eq!(
            format_node_line(&enabled),
            "- [7] CheckBox \"Reset\" [id=chk-reset selected=false actions=[toggle]]"
        );
    }

    #[test]
    fn a_row_shows_its_toggle_or_selection_state() {
        // A toggle's on/off state and a radio item's selection appear on the
        // same row as its automation ID, so a caller holding the ID can read
        // the state without matching an `elements` entry by label (#6385).
        let toggle = UiaNode {
            element_index: Some(115),
            control_type: "Button".into(),
            name: Some("Rapid charge".into()),
            value: None,
            automation_id: Some("rapid-charge-checkbox".into()),
            help_text: None,
            actions: vec!["toggle".into(), "set_value".into()],
            enabled: Some(true),
            selected: Some(true),
            is_password: None,
            element_ptr: 0,
            center_x: 0,
            center_y: 0,
            rect: None,
            msaa_role: None,
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
        };
        assert_eq!(
            format_node_line(&toggle),
            "- [115] Button \"Rapid charge\" [id=rapid-charge-checkbox selected=true actions=[toggle,set_value]]"
        );
        let off = UiaNode {
            selected: Some(false),
            ..toggle
        };
        assert_eq!(
            format_node_line(&off),
            "- [115] Button \"Rapid charge\" [id=rapid-charge-checkbox selected=false actions=[toggle,set_value]]"
        );
        // No toggle or selection pattern: no state is claimed.
        let plain = UiaNode {
            selected: None,
            ..off
        };
        assert_eq!(
            format_node_line(&plain),
            "- [115] Button \"Rapid charge\" [id=rapid-charge-checkbox actions=[toggle,set_value]]"
        );

        // A read-only row with a state shows it too.
        let mut item = display_only("ListItem", "Archived", "itmArchived");
        item.selected = Some(true);
        assert_eq!(
            format_node_line(&item),
            "- ListItem \"Archived\" [id=itmArchived selected=true]"
        );
    }

    #[test]
    fn only_generic_containers_with_nothing_of_their_own_are_wrappers() {
        assert!(is_anonymous_wrapper("Group", None, None, None, None, false));
        assert!(is_anonymous_wrapper(
            "Pane",
            Some(" "),
            None,
            Some(""),
            None,
            false
        ));
        assert!(is_anonymous_wrapper(
            "Custom", None, None, None, None, false
        ));
        assert!(!is_anonymous_wrapper(
            "Group",
            Some("Toolbar"),
            None,
            None,
            None,
            false
        ));
        assert!(!is_anonymous_wrapper(
            "Group",
            None,
            Some("3"),
            None,
            None,
            false
        ));
        assert!(!is_anonymous_wrapper(
            "Pane",
            None,
            None,
            Some("sidebar"),
            None,
            false
        ));
        assert!(!is_anonymous_wrapper(
            "Group",
            None,
            None,
            None,
            Some("tip"),
            false
        ));
        assert!(!is_anonymous_wrapper("Group", None, None, None, None, true));
        assert!(!is_anonymous_wrapper("List", None, None, None, None, false));
        assert!(!is_anonymous_wrapper(
            "Document", None, None, None, None, false
        ));
    }

    /// Nested anonymous `<div>` wrappers (Electron, Chromium) spend no
    /// `max_depth`, so a shallow read reaches the pane inside them (#6270);
    /// the platform cap still bounds the raw depth.
    fn display_only(control_type: &str, name: &str, automation_id: &str) -> UiaNode {
        UiaNode {
            element_index: None,
            control_type: control_type.to_owned(),
            name: Some(name.to_owned()),
            value: None,
            automation_id: Some(automation_id.to_owned()),
            help_text: None,
            actions: vec![],
            enabled: Some(true),
            selected: None,
            is_password: None,
            element_ptr: 0,
            center_x: 0,
            center_y: 0,
            rect: None,
            msaa_role: None,
            depth: 2,
            parent_element_index: None,
            in_web_content: false,
        }
    }

    #[test]
    fn display_only_rows_keep_their_automation_id() {
        // A read-only label: the text alone cannot say which label it is.
        let label = display_only("Text", "RP-20417", "lblAgent");
        assert_eq!(
            format_node_line(&label),
            "- Text \"RP-20417\" [id=lblAgent]"
        );

        // A disabled read-only row says so, as an indexed row does.
        let mut status = display_only("Text", "Offline", "lblStatus");
        status.value = Some("since 10:15".to_owned());
        status.enabled = Some(false);
        assert_eq!(
            format_node_line(&status),
            "- Text \"Offline\" = \"since 10:15\" [id=lblStatus enabled=false]"
        );

        let mut secret = display_only("Edit", "PIN", "txtPin");
        secret.is_password = Some(true);
        assert_eq!(
            format_node_line(&secret),
            "- Edit \"PIN\" [id=txtPin password]"
        );

        let mut bare = display_only("Text", "Agent:", "");
        bare.automation_id = None;
        bare.enabled = None;
        assert_eq!(format_node_line(&bare), "- Text \"Agent:\"");
    }

    #[test]
    fn win32_control_role_maps_standard_classes() {
        use windows::Win32::UI::WindowsAndMessaging::{BS_DEFPUSHBUTTON, BS_PUSHBUTTON};
        for (class, style, expected) in [
            ("Edit", 0, Some("Edit")),
            ("ComboBox", 0, Some("ComboBox")),
            ("ComboBoxEx32", 0, None),
            ("Button", BS_PUSHBUTTON, Some("Button")),
            ("Button", BS_DEFPUSHBUTTON, Some("Button")),
            ("Button", BS_AUTOCHECKBOX, Some("CheckBox")),
            ("Button", BS_AUTORADIOBUTTON, Some("RadioButton")),
            ("Button", BS_GROUPBOX, None),
        ] {
            assert_eq!(win32_control_role(class, style), expected, "{class}");
        }
    }

    #[test]
    fn win32_edit_readback_handles_plain_and_password_controls() {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::{LPARAM, WPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SendMessageW, WINDOW_EX_STYLE, WINDOW_STYLE,
            WM_SETTEXT, WS_CHILD,
        };
        struct OwnedHwnd(HWND);
        impl Drop for OwnedHwnd {
            fn drop(&mut self) {
                let _ = unsafe { DestroyWindow(self.0) };
            }
        }
        let wide = crate::win32::combo::wide;
        let create = |class: &str, style: u32, parent: Option<HWND>| {
            let (cls, empty) = (wide(class), wide(""));
            unsafe {
                CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(cls.as_ptr()),
                    PCWSTR(empty.as_ptr()),
                    WINDOW_STYLE(style),
                    0,
                    0,
                    100,
                    24,
                    parent,
                    None,
                    None,
                    None,
                )
            }
            .expect("create hidden test control")
        };

        let dialog = OwnedHwnd(create("#32770", 0, None));
        let edit = create("Edit", WS_CHILD.0, Some(dialog.0));
        let style_pw = create("Edit", WS_CHILD.0 | 0x0020, Some(dialog.0));
        let msg_pw = create("Edit", WS_CHILD.0, Some(dialog.0));
        unsafe { SendMessageW(msg_pw, 0x00CC, Some(WPARAM('*' as usize)), None) };

        let path = wide(r"C:\work\extension.zip");
        for hwnd in [edit, style_pw, msg_pw] {
            unsafe { SendMessageW(hwnd, WM_SETTEXT, None, Some(LPARAM(path.as_ptr() as isize))) };
        }
        assert_eq!(
            read_win32_edit_text(edit.0 as isize).as_deref(),
            Some(r"C:\work\extension.zip")
        );
        assert_eq!(read_win32_edit_text(style_pw.0 as isize), None);
        assert_eq!(read_win32_edit_text(msg_pw.0 as isize), None);
    }
}
