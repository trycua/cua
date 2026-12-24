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
//! 5000-node tree take >4s when reading each property individually). The
//! walk fetches one element per call, never a cached subtree: the target
//! builds a cached subtree on its own UI thread and cannot be told to stop.

use cua_driver_core::walk_budget::WalkBudget;
use windows::core::{Interface, HRESULT};
use windows::Win32::Foundation::{HWND, RPC_E_CHANGED_MODE, TRUE};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED,
};
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_BSTR};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationCacheRequest, IUIAutomationElement,
    IUIAutomationExpandCollapsePattern, IUIAutomationInvokePattern,
    IUIAutomationSelectionItemPattern, IUIAutomationTogglePattern, IUIAutomationTreeWalker,
    ToggleState_Off, ToggleState_On, TreeScope, TreeScope_Children, TreeScope_Element,
    UIA_AutomationIdPropertyId, UIA_BoundingRectanglePropertyId, UIA_ControlTypePropertyId,
    UIA_ExpandCollapsePatternId, UIA_HelpTextPropertyId, UIA_InvokePatternId,
    UIA_IsEnabledPropertyId, UIA_IsOffscreenPropertyId, UIA_IsPasswordPropertyId,
    UIA_NamePropertyId, UIA_NativeWindowHandlePropertyId, UIA_RangeValuePatternId,
    UIA_ScrollPatternId, UIA_SelectionItemIsSelectedPropertyId, UIA_SelectionItemPatternId,
    UIA_TextPatternId, UIA_TogglePatternId, UIA_ToggleToggleStatePropertyId, UIA_ValuePatternId,
    UIA_ValueValuePropertyId,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowLongW, IsChild, IsWindow, IsWindowVisible, BS_3STATE, BS_AUTO3STATE, BS_AUTOCHECKBOX,
    BS_AUTORADIOBUTTON, BS_CHECKBOX, BS_GROUPBOX, BS_RADIOBUTTON, BS_TYPEMASK, GWL_STYLE,
};

pub mod fg_bypass;
pub(crate) mod focused_document;
pub mod scroll;
pub mod snapshot;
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

pub struct UiaTreeResult {
    pub tree_markdown: String,
    pub nodes: Vec<UiaNode>,
    /// True when the unprojected native walk visited every node exposed by
    /// the selected root without a bound or enumeration failure skipping a
    /// node/subtree. A `query` only projects the response and does not change
    /// this underlying snapshot property.
    pub elements_complete: bool,
}

#[derive(Debug)]
struct WalkState<'a> {
    budget: &'a mut WalkBudget,
    max_depth: usize,
    complete: bool,
}

impl<'a> WalkState<'a> {
    fn new(budget: &'a mut WalkBudget, max_depth: usize) -> Self {
        Self {
            budget,
            max_depth,
            complete: true,
        }
    }

    /// Admit one node to the walk. Reaching a bound exactly is not itself
    /// truncation; completeness changes only when a node beyond that bound is
    /// actually encountered and skipped.
    ///
    /// `max_depth` bounds `logical_depth`, which anonymous wrappers do not
    /// spend (see [`child_depths`]); the raw `depth` stays bounded by the
    /// platform cap, or by `max_depth` when the caller asked for more.
    fn enter(&mut self, depth: usize, logical_depth: usize) -> bool {
        if logical_depth > self.max_depth
            || depth > self.max_depth.max(DEFAULT_MAX_DEPTH)
            || !self.budget.admit()
        {
            self.complete = false;
            return false;
        }
        true
    }

    fn mark_incomplete(&mut self) {
        self.complete = false;
    }

    /// Whether the budget has refused a node, so it will refuse every later
    /// one at any depth. A node refused for depth alone does not count: its
    /// parent's siblings may still be walked.
    fn exhausted(&self) -> bool {
        self.budget.outcome().truncated()
    }
}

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
    let blank = |text: Option<&str>| text.is_none_or(|text| text.trim().is_empty());
    matches!(control_type, "Group" | "Pane" | "Custom")
        && !has_actions
        && blank(name)
        && blank(value)
        && blank(automation_id)
        && blank(help_text)
}

/// Raw and logical depth of a node's children. The rendered indent follows
/// the raw depth; `max_depth` bounds the logical depth, which an anonymous
/// wrapper passes through unchanged.
pub(crate) fn child_depths(
    depth: usize,
    logical_depth: usize,
    anonymous_wrapper: bool,
) -> (usize, usize) {
    let logical = if anonymous_wrapper {
        logical_depth
    } else {
        logical_depth + 1
    };
    (depth + 1, logical)
}

/// Walk the UIA tree for the window with the given HWND.
pub fn walk_tree(hwnd: u64, query: Option<&str>) -> UiaTreeResult {
    walk_tree_bounded(hwnd, query, DEFAULT_MAX_TOTAL_ELEMENTS, DEFAULT_MAX_DEPTH)
}

fn is_menu_control(control_type: &str) -> bool {
    matches!(control_type, "Menu" | "MenuBar" | "MenuItem")
}

fn exact_menu_path_matches(nodes: &[UiaNode], path: &[String]) -> Vec<usize> {
    let by_element_index: std::collections::HashMap<usize, usize> = nodes
        .iter()
        .enumerate()
        .filter_map(|(node_index, node)| node.element_index.map(|index| (index, node_index)))
        .collect();

    nodes
        .iter()
        .enumerate()
        .filter_map(|(node_index, node)| {
            if !is_menu_control(&node.control_type)
                || node.enabled == Some(false)
                || node.name.as_deref().map(str::trim) != path.last().map(String::as_str)
            {
                return None;
            }
            let mut lineage = Vec::new();
            let mut cursor = Some(node_index);
            while let Some(current) = cursor {
                let ancestor = &nodes[current];
                if is_menu_control(&ancestor.control_type) {
                    if let Some(name) = ancestor.name.as_deref().map(str::trim) {
                        if !name.is_empty() {
                            lineage.push(name);
                        }
                    }
                }
                cursor = ancestor
                    .parent_element_index
                    .and_then(|index| by_element_index.get(&index).copied());
            }
            lineage.reverse();
            lineage.dedup();
            (lineage == path.iter().map(String::as_str).collect::<Vec<_>>()).then_some(node_index)
        })
        .collect()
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

/// Resolve and invoke an exact application menu path from fresh UIA state at
/// every hop. No cached element index survives a menu mutation.
pub fn invoke_menu_path(hwnd: u64, path: &[String]) -> Result<(), String> {
    for depth in 0..path.len() {
        let result = walk_tree(hwnd, None);
        let matches = exact_menu_path_matches(&result.nodes, &path[..=depth]);
        let target_index = match matches.as_slice() {
            [index] => *index,
            [] => {
                unsafe { release_walk_nodes(result.nodes) };
                return Err(format!("menu path segment {depth} was not found"));
            }
            _ => {
                unsafe { release_walk_nodes(result.nodes) };
                return Err(format!("menu path segment {depth} is ambiguous"));
            }
        };
        let target = &result.nodes[target_index];
        let error = if target.enabled == Some(false) {
            Some(format!("menu path segment {depth} is disabled"))
        } else if target.msaa_role.is_some() {
            Some(format!(
                "menu path segment {depth} is exposed only through MSAA, not UI Automation"
            ))
        } else {
            unsafe { invoke_menu_element(target.element_ptr, depth + 1 == path.len()) }.err()
        };
        unsafe { release_walk_nodes(result.nodes) };
        if let Some(error) = error {
            return Err(format!("menu path segment {depth}: {error}"));
        }
        if depth + 1 != path.len() {
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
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

/// Join this thread to the MTA unless COM is already up on it, and pin the
/// process-wide MTA so direct `uia::*` callers stay protected when worker
/// threads retire. The init is never paired with `CoUninitialize`: retained
/// element pointers in the walk result outlive the call. `RPC_E_CHANGED_MODE`
/// means the thread is already an STA, where UIA works and the init took no
/// reference to release.
unsafe fn ensure_com() -> Result<(), String> {
    com_init_result(CoInitializeEx(None, COINIT_MULTITHREADED))?;
    crate::pin_mta_or_warn();
    Ok(())
}

fn com_init_result(hr: HRESULT) -> Result<(), String> {
    if hr.is_ok() || hr == RPC_E_CHANGED_MODE {
        Ok(())
    } else {
        Err(format!(
            "COM init failed: {}",
            windows::core::Error::from(hr)
        ))
    }
}

unsafe fn walk_tree_unsafe(
    hwnd: u64,
    query: Option<&str>,
    max_depth: usize,
    budget: &mut WalkBudget,
    popup_pid: Option<u32>,
) -> UiaTreeResult {
    // Layered + noactivate + toolwindow overlays (the Wails floating ball in
    // #5783) have been seen to crash uiautomationcore.dll during the subtree
    // walk, taking the daemon down. Walk them through MSAA, like SAL windows.
    {
        use windows::Win32::UI::WindowsAndMessaging::{
            GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW,
        };
        let hwnd_win = windows::Win32::Foundation::HWND(hwnd as *mut _);
        let style = GetWindowLongPtrW(hwnd_win, GWL_EXSTYLE) as u32;
        let mask = WS_EX_LAYERED.0 | WS_EX_NOACTIVATE.0 | WS_EX_TOOLWINDOW.0;
        if style & mask == mask {
            return crate::msaa::walk_msaa_tree_budgeted(hwnd, query, max_depth, budget);
        }
    }

    if let Err(e) = ensure_com() {
        return UiaTreeResult {
            tree_markdown: e,
            nodes: Vec::new(),
            elements_complete: false,
        };
    }

    let automation: IUIAutomation =
        match CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) {
            Ok(a) => a,
            Err(e) => {
                return UiaTreeResult {
                    tree_markdown: format!("UIA init failed: {e}"),
                    nodes: Vec::new(),
                    elements_complete: false,
                }
            }
        };

    // A cache request that fetches one element's properties and patterns in
    // one RPC.
    let (cache_req, mut cache_request_complete) = match node_cache_request(&automation) {
        Ok(r) => r,
        Err(e) => {
            return UiaTreeResult {
                tree_markdown: format!("CreateCacheRequest failed: {e}"),
                nodes: Vec::new(),
                elements_complete: false,
            }
        }
    };

    // One element per call. A subtree (or children) scope makes the target
    // build every descendant inside one call on its UI thread. A provider
    // whose children never end (the list in Paint's "Edit colours" dialog)
    // then spins there for good, and the target stays hung after the driver
    // gives up or exits. Fetched one at a time, the walk budget stops it.
    cache_request_complete &= cache_req.SetTreeScope(TreeScope_Element).is_ok();
    let walker = match automation.ControlViewWalker() {
        Ok(w) => w,
        Err(e) => {
            return UiaTreeResult {
                tree_markdown: format!("ControlViewWalker failed: {e}"),
                nodes: Vec::new(),
                elements_complete: false,
            }
        }
    };
    let nav = CachedNav {
        walker: &walker,
        cache_req: &cache_req,
    };

    let hwnd_win = windows::Win32::Foundation::HWND(hwnd as *mut _);

    // SAL (LibreOffice / OpenOffice) fallback: ALL SAL-class windows go
    // through the MSAA walker.
    //
    // Two reasons:
    //   1. **Hang avoidance** for SALSUBFRAME / SALMENU / SALTMPSUBFRAME —
    //      VCL's UIA provider hangs on `BuildUpdatedCache(TreeScope.Subtree)`
    //      under the daemon's MTA pool, wasting the timeout_ms walk budget.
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
    let sal_class: bool = {
        use windows::Win32::UI::WindowsAndMessaging::GetClassNameW;
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd_win, &mut buf);
        n > 0 && String::from_utf16_lossy(&buf[..n as usize]).starts_with("SAL")
    };
    if sal_class {
        return crate::msaa::walk_msaa_tree_budgeted(hwnd, query, max_depth, budget);
    }

    // Two-call sequence (ElementFromHandle + BuildUpdatedCache) instead of
    // the atomic ElementFromHandleBuildCache. Empirically, the single-call
    // batched variant hangs against SAL even in CLI in-process tests;
    // the two-call path works in-process. Kept for non-SAL targets where
    // the difference matters for performance-sensitive providers.
    let uncached = match automation.ElementFromHandle(hwnd_win) {
        Ok(e) => e,
        Err(e) => {
            return UiaTreeResult {
                tree_markdown: format!("ElementFromHandle failed: {e}"),
                nodes: Vec::new(),
                elements_complete: false,
            }
        }
    };
    // A single transient provider error (commonly E_FAIL / 0x80004005 from a
    // control rebuilding its automation subtree mid-walk) must not take down
    // the whole snapshot — the same call usually succeeds a beat later. Retry
    // the root's cache build a few times with a short backoff before giving up,
    // so one misbehaving provider doesn't force the agent down to pixel mode.
    // See #1881. A later node that fails is skipped and marks the tree
    // incomplete.
    let root_elem = {
        const MAX_ATTEMPTS: u32 = 3;
        let mut attempt = 0u32;
        loop {
            match uncached.BuildUpdatedCache(&cache_req) {
                Ok(e) => break e,
                Err(e) => {
                    attempt += 1;
                    if attempt >= MAX_ATTEMPTS {
                        return UiaTreeResult {
                            tree_markdown: format!(
                                "BuildUpdatedCache failed after {attempt} attempts: {e}"
                            ),
                            nodes: Vec::new(),
                            elements_complete: false,
                        };
                    }
                    std::thread::sleep(std::time::Duration::from_millis(40));
                }
            }
        }
    };

    let mut nodes: Vec<UiaNode> = Vec::new();
    let mut lines: Vec<(usize, String)> = Vec::new();
    let mut counter = 0usize;
    let mut walk_state = WalkState::new(budget, max_depth);
    // A query read spends `max_elements` on matching rows only, so a match
    // past a long run of other rows is still reached within `timeout_ms`.
    if let Some(q) = query {
        walk_state.budget.count_matches(q);
    }
    if !cache_request_complete {
        walk_state.mark_incomplete();
    }

    walk_cached_bounded(
        &nav,
        &root_elem,
        0,
        0,
        None,
        false,
        &mut nodes,
        &mut lines,
        &mut counter,
        &mut walk_state,
    );

    // A CoreWindow can expose only a wrapper via ElementFromHandle and
    // register its XAML tree separately under the desktop. Keep the wrapper
    // unless a root tied to this window supplies actionable controls.
    if !nodes.iter().any(|n| n.element_index.is_some()) {
        walk_state.mark_incomplete();
        if !walk_state.budget.expired() && IsWindow(Some(hwnd_win)).as_bool() {
            let mut fallback_nodes: Vec<UiaNode> = Vec::new();
            let mut fallback_lines: Vec<(usize, String)> = Vec::new();
            let mut fallback_counter = 0usize;
            // The fallback's rows replace the primary walk's, so its
            // matches start from a full `max_elements`.
            walk_state.budget.restart_matches();

            tracing::debug!(
                target: "uia",
                "ElementFromHandle returned empty tree for hwnd 0x{hwnd:x}; \
                 falling back to GetRootElement + filter by native window"
            );
            walk_window_roots(
                &automation,
                &nav,
                hwnd_win,
                &mut fallback_nodes,
                &mut fallback_lines,
                &mut fallback_counter,
                &mut walk_state,
            );

            if fallback_nodes.iter().any(|n| n.element_index.is_some()) {
                release_walk_nodes(std::mem::replace(&mut nodes, fallback_nodes));
                lines = fallback_lines;
            } else {
                release_walk_nodes(fallback_nodes);
            }
        }
    }

    if let Some(pid) = popup_pid {
        if !walk_state.budget.expired() && !nodes.iter().any(|n| n.control_type == "ToolTip") {
            if let Some(text) = tooltip::text(pid, hwnd_win) {
                tooltip::append(text, &mut nodes, &mut lines, &mut walk_state);
            }
        }
    }

    let tree_markdown = if let Some(q) = query {
        walk_state.budget.filter_query_rows(&lines, q)
    } else {
        render_lines(&lines)
    };

    UiaTreeResult {
        tree_markdown,
        nodes,
        elements_complete: walk_state.complete,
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

#[allow(clippy::too_many_arguments)]
unsafe fn walk_window_roots(
    automation: &IUIAutomation,
    nav: &CachedNav<'_>,
    target: HWND,
    nodes: &mut Vec<UiaNode>,
    lines: &mut Vec<(usize, String)>,
    counter: &mut usize,
    walk_state: &mut WalkState<'_>,
) {
    let root = match automation.GetRootElement() {
        Ok(r) => r,
        Err(e) => {
            tracing::debug!(target: "uia", "GetRootElement failed: {e}");
            walk_state.mark_incomplete();
            return;
        }
    };
    let true_cond = match automation.CreateTrueCondition() {
        Ok(c) => c,
        Err(e) => {
            tracing::debug!(target: "uia", "CreateTrueCondition failed: {e}");
            walk_state.mark_incomplete();
            return;
        }
    };
    let kids = match root.FindAll(TreeScope_Children, &true_cond) {
        Ok(a) => a,
        Err(e) => {
            tracing::debug!(target: "uia", "root.FindAll(Children) failed: {e}");
            walk_state.mark_incomplete();
            return;
        }
    };
    let count = match kids.Length() {
        Ok(count) => count,
        Err(e) => {
            tracing::debug!(target: "uia", "root child count failed: {e}");
            walk_state.mark_incomplete();
            return;
        }
    };
    for i in 0..count {
        let elem = match kids.GetElement(i) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(target: "uia", "root child {i} fetch failed: {e}");
                walk_state.mark_incomplete();
                continue;
            }
        };
        if !root_belongs_to_window(
            target,
            elem.CurrentNativeWindowHandle().ok(),
            |parent, child| IsChild(parent, child).as_bool(),
        ) {
            continue;
        }
        let cached = match elem.BuildUpdatedCache(nav.cache_req) {
            Ok(e) => e,
            Err(e) => {
                tracing::debug!(target: "uia", "BuildUpdatedCache on root child {i} failed: {e}");
                walk_state.mark_incomplete();
                continue;
            }
        };
        walk_cached_bounded(
            nav, &cached, 0, 0, None, false, nodes, lines, counter, walk_state,
        );
    }
}

/// Walk `element` and its descendants. Returns `false` when no sibling after
/// `element` can be visited (see [`visit_siblings`]): the walk refused
/// `element` itself, or the budget ran out below it.
#[allow(clippy::too_many_arguments)]
unsafe fn walk_cached_bounded(
    nav: &CachedNav<'_>,
    element: &IUIAutomationElement,
    depth: usize,
    logical_depth: usize,
    parent_index: Option<usize>,
    in_web_content: bool,
    nodes: &mut Vec<UiaNode>,
    lines: &mut Vec<(usize, String)>,
    counter: &mut usize,
    walk_state: &mut WalkState<'_>,
) -> bool {
    if !walk_state.enter(depth, logical_depth) {
        return false;
    }

    let rows_before = lines.len();
    let emitted = emit_cached_node(
        element,
        depth,
        parent_index,
        in_web_content,
        nodes,
        lines,
        counter,
    );
    if lines.len() > rows_before {
        if let Some((_, row)) = lines.last() {
            walk_state.budget.observe_row(row);
        }
    }
    let control_type = emitted.control_type;
    let (child_depth, child_logical_depth) =
        child_depths(depth, logical_depth, emitted.anonymous_wrapper);
    let child_in_web_content = in_web_content || control_type.eq_ignore_ascii_case("Document");

    let walked = visit_siblings(
        nav.first_child(element),
        |child| nav.next_sibling(child),
        |child| {
            walk_cached_bounded(
                nav,
                child,
                child_depth,
                child_logical_depth,
                emitted.parent,
                child_in_web_content,
                nodes,
                lines,
                counter,
                walk_state,
            )
        },
    );
    if walked.is_err() {
        walk_state.mark_incomplete();
    }
    !walk_state.exhausted()
}

/// Visit `first` and each sibling `next` returns after it, in order, and stop
/// at the first one for which `visit` returns `false`. A node refused for
/// depth or budget means every later sibling would be refused too, so the
/// target is never asked for a sibling the walk cannot use. That bounds a provider whose children never
/// end. `Err` means a sibling could not be fetched; the siblings after it are
/// not reached.
fn visit_siblings<T, E>(
    first: Result<Option<T>, E>,
    mut next: impl FnMut(&T) -> Result<Option<T>, E>,
    mut visit: impl FnMut(&T) -> bool,
) -> Result<(), E> {
    let mut current = first?;
    while let Some(node) = current {
        if !visit(&node) {
            return Ok(());
        }
        current = next(&node)?;
    }
    Ok(())
}

/// Fetches control-view elements one call each, with the node properties and
/// patterns cached on each (see [`node_cache_request`]).
struct CachedNav<'a> {
    walker: &'a IUIAutomationTreeWalker,
    cache_req: &'a IUIAutomationCacheRequest,
}

impl CachedNav<'_> {
    unsafe fn first_child(
        &self,
        element: &IUIAutomationElement,
    ) -> windows::core::Result<Option<IUIAutomationElement>> {
        let mut raw = std::ptr::null_mut();
        (Interface::vtable(self.walker).GetFirstChildElementBuildCache)(
            Interface::as_raw(self.walker),
            Interface::as_raw(element),
            Interface::as_raw(self.cache_req),
            &mut raw,
        )
        .ok()?;
        Ok((!raw.is_null()).then(|| IUIAutomationElement::from_raw(raw)))
    }

    unsafe fn next_sibling(
        &self,
        element: &IUIAutomationElement,
    ) -> windows::core::Result<Option<IUIAutomationElement>> {
        let mut raw = std::ptr::null_mut();
        (Interface::vtable(self.walker).GetNextSiblingElementBuildCache)(
            Interface::as_raw(self.walker),
            Interface::as_raw(element),
            Interface::as_raw(self.cache_req),
            &mut raw,
        )
        .ok()?;
        Ok((!raw.is_null()).then(|| IUIAutomationElement::from_raw(raw)))
    }
}

/// Cache request carrying every property and pattern the node projection
/// reads. Callers choose the tree scope and filter.
unsafe fn node_cache_request(
    automation: &IUIAutomation,
) -> windows::core::Result<(IUIAutomationCacheRequest, bool)> {
    let cache_req = automation.CreateCacheRequest()?;
    let mut complete = true;
    for prop in &[
        UIA_ControlTypePropertyId,
        UIA_NamePropertyId,
        UIA_ValueValuePropertyId,
        UIA_AutomationIdPropertyId,
        UIA_HelpTextPropertyId,
        UIA_IsEnabledPropertyId,
        UIA_IsOffscreenPropertyId,
        UIA_IsPasswordPropertyId,
        UIA_BoundingRectanglePropertyId,
        UIA_NativeWindowHandlePropertyId,
        UIA_ToggleToggleStatePropertyId,
        UIA_SelectionItemIsSelectedPropertyId,
    ] {
        complete &= cache_req.AddProperty(*prop).is_ok();
    }
    for pat in &[
        UIA_InvokePatternId,
        UIA_TogglePatternId,
        UIA_SelectionItemPatternId,
        UIA_ExpandCollapsePatternId,
        UIA_ValuePatternId,
        UIA_RangeValuePatternId,
        UIA_TextPatternId,
        UIA_ScrollPatternId,
    ] {
        complete &= cache_req.AddPattern(*pat).is_ok();
    }
    Ok((cache_req, complete))
}

/// Walk only a window's native (non-renderer) accessibility tree.
///
/// [`walk_tree`] descends into the active tab's web document. When a Chromium
/// renderer stops answering UIA, a call into that document blocks until it
/// times out, even though the browser's own tab strip, toolbar and omnibox
/// are still live (#4121: Edge 153 after a CDP session, about 10 s per
/// walk). This walker fetches one level per call and never descends
/// below a `Document`, so browser chrome stays observable. The `Document`
/// node itself is still reported, so callers can prove which page is
/// committed without trusting any renderer-owned descendant.
///
/// Returns `Err` when any native level cannot be read. A partial native tree
/// would misstate tab topology, so callers must treat it as unavailable.
pub fn walk_native_tree(hwnd: u64) -> Result<Vec<UiaNode>, String> {
    unsafe {
        ensure_com()?;
        let automation: IUIAutomation =
            CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| format!("UIA init failed: {e}"))?;
        let (cache_req, _) = node_cache_request(&automation)
            .map_err(|e| format!("CreateCacheRequest failed: {e}"))?;
        let _ = cache_req.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0));
        if let Ok(ctrl_cond) = automation.ControlViewCondition() {
            let _ = cache_req.SetTreeFilter(&ctrl_cond);
        }
        let root = automation
            .ElementFromHandle(windows::Win32::Foundation::HWND(hwnd as *mut _))
            .and_then(|element| element.BuildUpdatedCache(&cache_req))
            .map_err(|e| format!("native UIA root could not be read: {e}"))?;
        let mut nodes = Vec::new();
        let mut lines = Vec::new();
        let mut counter = 0usize;
        let mut budget = WalkBudget::nodes_only(DEFAULT_MAX_TOTAL_ELEMENTS);
        let walked = walk_native_level(
            &root,
            &cache_req,
            0,
            None,
            &mut nodes,
            &mut lines,
            &mut counter,
            &mut budget,
        );
        match walked {
            Ok(()) => Ok(nodes),
            Err(error) => {
                release_walk_nodes(nodes);
                Err(error)
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_native_level(
    element: &IUIAutomationElement,
    cache_req: &IUIAutomationCacheRequest,
    depth: usize,
    parent_index: Option<usize>,
    nodes: &mut Vec<UiaNode>,
    lines: &mut Vec<(usize, String)>,
    counter: &mut usize,
    budget: &mut WalkBudget,
) -> Result<(), String> {
    if depth > DEFAULT_MAX_DEPTH {
        return Ok(());
    }
    if !budget.admit() {
        return Err("the native UIA tree exceeded the element budget".to_owned());
    }
    let Emitted {
        control_type,
        parent: emitted_parent,
        ..
    } = emit_cached_node(element, depth, parent_index, false, nodes, lines, counter);
    if control_type.eq_ignore_ascii_case("Document") {
        return Ok(());
    }
    let Ok(children) = element.GetCachedChildren() else {
        return Ok(());
    };
    for i in 0..children.Length().unwrap_or(0) {
        let child = children
            .GetElement(i)
            .and_then(|child| child.BuildUpdatedCache(cache_req))
            .map_err(|e| format!("a native UIA level could not be read: {e}"))?;
        walk_native_level(
            &child,
            cache_req,
            depth + 1,
            emitted_parent,
            nodes,
            lines,
            counter,
            budget,
        )?;
    }
    Ok(())
}

/// What [`emit_cached_node`] tells the walker about one element.
struct Emitted {
    control_type: String,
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
    nodes: &mut Vec<UiaNode>,
    lines: &mut Vec<(usize, String)>,
    counter: &mut usize,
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
    let selected = read_cached_selected(element);
    // A disabled control is indexed and published with `enabled: false`, as on
    // macOS: enablement is state the caller needs to read, not a reason to hide
    // the row. The token writers refuse it (`tools::impl_::refuse_if_disabled`).
    let mut actions = detect_cached_actions(element, &control_type);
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
        && unsafe { element.GetCachedPattern(UIA_ValuePatternId) }.is_err()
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

    let mut emitted_parent: Option<usize> = parent_index;
    if is_actionable || has_content {
        let retained: IUIAutomationElement = element.clone();
        let ptr = retained.as_raw() as usize;
        std::mem::forget(retained);

        let node = if is_actionable {
            let idx = *counter;
            *counter += 1;
            let (center_x, center_y, rect) = read_cached_bounding_rect_full(element);
            emitted_parent = Some(idx);
            UiaNode {
                element_index: Some(idx),
                control_type: control_type.clone(),
                name: name.clone(),
                value: value.clone(),
                automation_id: automation_id.clone(),
                help_text: help_text.clone(),
                actions: actions.clone(),
                enabled,
                selected,
                is_password,
                element_ptr: ptr,
                center_x,
                center_y,
                rect,
                msaa_role: None,
                depth,
                parent_element_index: parent_index,
                in_web_content,
            }
        } else {
            UiaNode {
                element_index: None,
                control_type: control_type.clone(),
                name: name.clone(),
                value: value.clone(),
                automation_id: automation_id.clone(),
                help_text: help_text.clone(),
                actions: vec![],
                enabled,
                selected,
                is_password,
                element_ptr: ptr,
                center_x: 0,
                center_y: 0,
                rect: None,
                msaa_role: None,
                depth,
                parent_element_index: parent_index,
                in_web_content,
            }
        };

        lines.push((depth, format_node_line(&node)));
        nodes.push(node);
    }
    Emitted {
        control_type,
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

fn inspect_win32_control_role(raw_hwnd: isize) -> Option<&'static str> {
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

fn detect_cached_actions(element: &IUIAutomationElement, control_type: &str) -> Vec<String> {
    let mut actions = Vec::new();
    unsafe {
        if element.GetCachedPattern(UIA_InvokePatternId).is_ok() {
            actions.push("invoke".into());
        }
        if element.GetCachedPattern(UIA_TogglePatternId).is_ok() {
            actions.push("toggle".into());
        }
        if element.GetCachedPattern(UIA_SelectionItemPatternId).is_ok() {
            actions.push("select".into());
        }
        if element
            .GetCachedPattern(UIA_ExpandCollapsePatternId)
            .is_ok()
        {
            actions.push("expand".into());
        }
        if element.GetCachedPattern(UIA_ValuePatternId).is_ok() {
            actions.push("set_value".into());
        }
        // RangeValuePattern is exposed by Sliders, ProgressBars, and other
        // numeric-range controls. Without this entry the slider parent
        // gets actions=[] → marked non-actionable → no `[N]` index in the
        // flat tree, making the slider unaddressable by AutomationId.
        if element.GetCachedPattern(UIA_RangeValuePatternId).is_ok() {
            actions.push("set_value".into());
        }
        if element.GetCachedPattern(UIA_TextPatternId).is_ok() {
            actions.push("text".into());
        }
        if element.GetCachedPattern(UIA_ScrollPatternId).is_ok() {
            actions.push("scroll".into());
        }
    }
    if actions.is_empty() && control_type == "MenuItem" {
        // Some WPF MenuItem peers show up in ControlView with a usable name
        // and bounding rectangle, but without cached Invoke/ExpandCollapse
        // patterns. Index them anyway so click can retry live patterns and then
        // fall back to the coordinate injector if UIA still reports no pattern.
        actions.push("invoke".into());
    }
    actions
}

fn read_cached_selected(element: &IUIAutomationElement) -> Option<bool> {
    unsafe {
        if let Ok(pattern) = element.GetCachedPattern(UIA_TogglePatternId) {
            if let Ok(toggle) = pattern.cast::<IUIAutomationTogglePattern>() {
                return match toggle.CachedToggleState() {
                    Ok(state) if state == ToggleState_On => Some(true),
                    Ok(state) if state == ToggleState_Off => Some(false),
                    _ => None,
                };
            }
        }
        if let Ok(pattern) = element.GetCachedPattern(UIA_SelectionItemPatternId) {
            if let Ok(selection) = pattern.cast::<IUIAutomationSelectionItemPattern>() {
                return selection
                    .CachedIsSelected()
                    .ok()
                    .map(|selected| selected.as_bool());
            }
        }
    }
    None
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
    let mut s = String::new();
    if let Some(idx) = node.element_index {
        s.push_str(&format!("- [{}] {}", idx, node.control_type));
        if let Some(n) = &node.name {
            s.push_str(&format!(" \"{}\"", n));
        }
        let mut attrs = Vec::new();
        if let Some(v) = &node.value {
            attrs.push(format!("value=\"{}\"", v));
        }
        if let Some(id) = &node.automation_id {
            attrs.push(format!("id={}", id));
        }
        if let Some(h) = &node.help_text {
            attrs.push(format!("help=\"{}\"", h));
        }
        if node.enabled == Some(false) {
            attrs.push("enabled=false".to_owned());
        }
        if let Some(selected) = node.selected {
            attrs.push(format!("selected={selected}"));
        }
        if node.is_password == Some(true) {
            attrs.push("password".to_owned());
        }
        if !node.actions.is_empty() {
            attrs.push(format!("actions=[{}]", node.actions.join(",")));
        }
        if !attrs.is_empty() {
            s.push_str(&format!(" [{}]", attrs.join(" ")));
        }
    } else {
        s.push_str(&format!("- {}", node.control_type));
        if let Some(n) = &node.name {
            s.push_str(&format!(" \"{}\"", n));
        }
        if let Some(v) = &node.value {
            s.push_str(&format!(" = \"{}\"", v));
        }
        let mut attrs = Vec::new();
        if let Some(id) = &node.automation_id {
            attrs.push(format!("id={}", id));
        }
        if node.enabled == Some(false) {
            attrs.push("enabled=false".to_owned());
        }
        if let Some(selected) = node.selected {
            attrs.push(format!("selected={selected}"));
        }
        if node.is_password == Some(true) {
            attrs.push("password".to_owned());
        }
        if !attrs.is_empty() {
            s.push_str(&format!(" [{}]", attrs.join(" ")));
        }
    }
    s
}

fn render_lines(lines: &[(usize, String)]) -> String {
    let mut out = String::new();
    for (depth, line) in lines {
        for _ in 0..*depth {
            out.push_str("  ");
        }
        out.push_str(line);
        out.push('\n');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn com_init_accepts_an_existing_apartment_of_either_mode() {
        use windows::Win32::Foundation::{E_OUTOFMEMORY, S_FALSE, S_OK};
        assert!(com_init_result(S_OK).is_ok());
        assert!(com_init_result(S_FALSE).is_ok());
        assert!(com_init_result(RPC_E_CHANGED_MODE).is_ok());
        assert!(com_init_result(E_OUTOFMEMORY)
            .unwrap_err()
            .starts_with("COM init failed"));
    }

    #[test]
    fn uia_is_usable_on_a_thread_already_in_an_sta() {
        use windows::Win32::System::Com::{CoUninitialize, COINIT_APARTMENTTHREADED};
        std::thread::spawn(|| unsafe {
            assert!(CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok());
            assert_eq!(
                CoInitializeEx(None, COINIT_MULTITHREADED),
                RPC_E_CHANGED_MODE
            );
            assert_eq!(ensure_com(), Ok(()));
            let automation: windows::core::Result<IUIAutomation> =
                CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER);
            assert!(automation.is_ok());
            drop(automation);
            CoUninitialize();
        })
        .join()
        .unwrap();
    }

    fn star(child_count: usize) -> Vec<Vec<usize>> {
        let mut children = vec![Vec::new(); child_count + 1];
        children[0] = (1..=child_count).collect();
        children
    }

    fn chain(len: usize) -> Vec<Vec<usize>> {
        let mut children = vec![Vec::new(); len];
        for (i, slot) in children.iter_mut().enumerate().take(len.saturating_sub(1)) {
            *slot = vec![i + 1];
        }
        children
    }

    fn walk_synthetic_tree(
        children: &[Vec<usize>],
        node: usize,
        depth: usize,
        state: &mut WalkState<'_>,
    ) {
        walk_synthetic_wrappers(children, &[], node, depth, depth, state);
    }

    /// Walk a synthetic tree whose `wrappers` are anonymous wrappers, with
    /// the walker's own depth rule. Returns the nodes visited, in order.
    fn walk_synthetic_wrappers(
        children: &[Vec<usize>],
        wrappers: &[usize],
        node: usize,
        depth: usize,
        logical_depth: usize,
        state: &mut WalkState<'_>,
    ) -> Vec<usize> {
        if !state.enter(depth, logical_depth) {
            return Vec::new();
        }
        let (child_depth, child_logical) =
            child_depths(depth, logical_depth, wrappers.contains(&node));
        let mut seen = vec![node];
        for child in &children[node] {
            seen.extend(walk_synthetic_wrappers(
                children,
                wrappers,
                *child,
                child_depth,
                child_logical,
                state,
            ));
        }
        seen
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
    #[test]
    fn anonymous_wrappers_spend_no_max_depth() {
        // window(0) > wrapper(1) > wrapper(2) > wrapper(3) > pane(4) > button(5)
        let tree = chain(6);
        let mut budget = WalkBudget::nodes_only(100);
        let mut state = WalkState::new(&mut budget, 2);
        let seen = walk_synthetic_wrappers(&tree, &[1, 2, 3], 0, 0, 0, &mut state);
        assert_eq!(seen, vec![0, 1, 2, 3, 4, 5]);
        assert!(state.complete);

        // The same chain without wrappers stops at max_depth.
        let mut budget = WalkBudget::nodes_only(100);
        let mut state = WalkState::new(&mut budget, 2);
        let seen = walk_synthetic_wrappers(&tree, &[], 0, 0, 0, &mut state);
        assert_eq!(seen, vec![0, 1, 2]);
        assert!(!state.complete);

        // A chain of wrappers deeper than the platform cap stops there.
        let deep = chain(DEFAULT_MAX_DEPTH + 3);
        let wrappers: Vec<usize> = (0..deep.len()).collect();
        let mut budget = WalkBudget::nodes_only(100);
        let mut state = WalkState::new(&mut budget, 2);
        let seen = walk_synthetic_wrappers(&deep, &wrappers, 0, 0, 0, &mut state);
        assert_eq!(seen.len(), DEFAULT_MAX_DEPTH + 1);
        assert!(!state.complete);
    }

    #[test]
    fn walk_state_is_complete_only_when_no_bound_skips_a_node() {
        struct Case {
            name: &'static str,
            children: Vec<Vec<usize>>,
            max_elements: usize,
            max_depth: usize,
            expected_visited: usize,
            expected_complete: bool,
        }

        let cases = [
            Case {
                name: "default bounds admit a 55-node tree",
                children: star(54),
                max_elements: DEFAULT_MAX_TOTAL_ELEMENTS,
                max_depth: DEFAULT_MAX_DEPTH,
                expected_visited: 55,
                expected_complete: true,
            },
            Case {
                name: "visiting exactly max_elements is still complete",
                children: star(54),
                max_elements: 55,
                max_depth: DEFAULT_MAX_DEPTH,
                expected_visited: 55,
                expected_complete: true,
            },
            Case {
                name: "skipping a node past max_elements is incomplete",
                children: star(54),
                max_elements: 54,
                max_depth: DEFAULT_MAX_DEPTH,
                expected_visited: 54,
                expected_complete: false,
            },
            Case {
                name: "a leaf at exactly max_depth is still complete",
                children: chain(3),
                max_elements: 10,
                max_depth: 2,
                expected_visited: 3,
                expected_complete: true,
            },
            Case {
                name: "skipping a descendant past max_depth is incomplete",
                children: chain(3),
                max_elements: 10,
                max_depth: 1,
                expected_visited: 2,
                expected_complete: false,
            },
        ];

        for case in cases {
            let mut budget = WalkBudget::nodes_only(case.max_elements);
            let mut state = WalkState::new(&mut budget, case.max_depth);
            walk_synthetic_tree(&case.children, 0, 0, &mut state);
            assert_eq!(
                state.budget.outcome().nodes_visited,
                case.expected_visited,
                "{}: visited",
                case.name
            );
            assert_eq!(
                state.complete, case.expected_complete,
                "{}: complete",
                case.name
            );
        }
    }

    /// Paint's "Edit colours" dialog has a list whose UIA children never
    /// end. The walk asks the target for one sibling at a time and stops at
    /// the first sibling the budget refuses, so the target is asked for one
    /// sibling past the budget and no more.
    #[test]
    fn siblings_that_never_end_stop_at_the_budget() {
        let mut budget = WalkBudget::nodes_only(5);
        let mut state = WalkState::new(&mut budget, DEFAULT_MAX_DEPTH);
        let mut fetched = 1;
        let mut visited = Vec::new();

        let walked = visit_siblings(
            Ok::<_, ()>(Some(0usize)),
            |&sibling| {
                fetched += 1;
                Ok(Some(sibling + 1))
            },
            |&sibling| {
                let admitted = state.enter(1, 1);
                if admitted {
                    visited.push(sibling);
                }
                admitted
            },
        );

        assert_eq!(walked, Ok(()));
        assert_eq!(visited, vec![0, 1, 2, 3, 4]);
        assert_eq!(fetched, 6);
        assert!(!state.complete);
        assert_eq!(state.budget.outcome().reason(), Some("node_budget"));
    }

    /// Once the budget runs out deep in the tree, no ancestor asks the target
    /// for another sibling. A depth refusal ends only its own level.
    #[test]
    fn a_spent_budget_stops_every_level_and_a_depth_refusal_only_its_own() {
        fn walk(depth: usize, state: &mut WalkState<'_>, fetched: &mut usize) -> bool {
            if !state.enter(depth, depth) {
                return false;
            }
            let fetches = std::cell::Cell::new(0);
            let walked = visit_siblings(
                Ok::<_, ()>(Some(0usize)),
                |&sibling| {
                    fetches.set(fetches.get() + 1);
                    Ok((sibling < 2).then_some(sibling + 1))
                },
                |_| walk(depth + 1, state, fetched),
            );
            *fetched += fetches.get();
            assert_eq!(walked, Ok(()));
            !state.exhausted()
        }

        // Depths 0 to 3 use up the budget, and the node at depth 4 is refused.
        let mut budget = WalkBudget::nodes_only(4);
        let mut state = WalkState::new(&mut budget, DEFAULT_MAX_DEPTH);
        let mut fetched = 0;
        assert!(!walk(0, &mut state, &mut fetched));
        assert_eq!(fetched, 0);
        assert_eq!(budget.outcome().nodes_pending, 1);

        // Nodes at depth 2 are refused, and all three at depth 1 are walked.
        let mut budget = WalkBudget::nodes_only(100);
        let mut state = WalkState::new(&mut budget, 1);
        let mut fetched = 0;
        assert!(walk(0, &mut state, &mut fetched));
        assert_eq!(fetched, 3);
        assert_eq!(budget.outcome().nodes_visited, 4);
        assert!(!budget.outcome().truncated());
    }

    #[test]
    fn siblings_end_where_the_target_says_or_at_a_failed_fetch() {
        let mut visited = Vec::new();
        let walked = visit_siblings(
            Ok::<_, &str>(Some(0usize)),
            |&sibling| Ok((sibling < 2).then_some(sibling + 1)),
            |&sibling| {
                visited.push(sibling);
                true
            },
        );
        assert_eq!((walked, visited), (Ok(()), vec![0, 1, 2]));

        let mut visited = Vec::new();
        let walked = visit_siblings(
            Ok(Some(0usize)),
            |&sibling| {
                if sibling == 1 {
                    Err("E_FAIL")
                } else {
                    Ok(Some(sibling + 1))
                }
            },
            |&sibling| {
                visited.push(sibling);
                true
            },
        );
        assert_eq!((walked, visited), (Err("E_FAIL"), vec![0, 1]));

        let walked = visit_siblings(
            Ok::<Option<usize>, &str>(None),
            |_| unreachable!(),
            |_| true,
        );
        assert_eq!(walked, Ok(()));
    }

    #[test]
    fn walk_state_keeps_the_callers_budget_across_walks() {
        let mut budget = WalkBudget::nodes_only(2);
        assert!(budget.admit());
        let mut state = WalkState::new(&mut budget, DEFAULT_MAX_DEPTH);

        walk_synthetic_tree(&star(1), 0, 0, &mut state);

        assert!(!state.complete);
        let outcome = state.budget.outcome();
        assert_eq!((outcome.nodes_visited, outcome.nodes_pending), (2, 1));
        assert_eq!(outcome.reason(), Some("node_budget"));
    }

    #[test]
    fn timed_out_walk_cannot_report_complete() {
        let mut budget = WalkBudget::new(100, 10);
        budget.stop_for_timeout();
        let mut state = WalkState::new(&mut budget, DEFAULT_MAX_DEPTH);

        walk_synthetic_tree(&star(0), 0, 0, &mut state);

        assert!(!state.complete);
        assert_eq!(state.budget.outcome().reason(), Some("timeout"));
        assert_eq!(state.budget.outcome().nodes_visited, 0);
    }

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
