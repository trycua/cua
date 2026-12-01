// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AX tree walker: produces the treeMarkdown string and element cache.
//!
//! Format (matching libs/cua-driver exactly):
//!   `INDENT- [N] AXRole "Title" [value="..." actions=[...]]`
//!   `INDENT- AXStaticText = "value"`  (non-indexed)
//!
//! Rules (from cua-driver reference):
//! - An element is addressable (gets an index) when it has ≥1 action name or
//!   exposes a writable AXValue control surface.
//! - Non-actionable leaf nodes with a value are rendered as `AXRole = "value"`.
//! - AXStaticText with no title/value is omitted.
//! - Tree is walked depth-first; element_index is assigned in DFS order.

use super::batch::{copy_string_attrs, NodeAttr, NodeAttributes};
use super::bindings::*;
use super::launch::{is_still_launching, LaunchStep, LaunchWait};
use super::window_scope::{decide_window_scope, ScopeDecision, TopLevelCandidate, WindowScope};
use core_foundation::base::{CFEqual, CFRelease, CFRetain, CFTypeRef};
use cua_driver_core::walk_budget::{WalkBudget, WalkOutcome};
use std::time::Instant;

/// Default maximum depth for AX tree walks. Deep menus and complex web views
/// can nest deeply; 25 covers realistic app chrome without exploding on
/// pathological trees (mirrors Swift reference implementation).
///
/// Callers can override per-call via `walk_tree`'s `max_depth` parameter to
/// trade fidelity for context-window budget on AX-heavy apps (Electron,
/// Obsidian and other large web apps).
pub const DEFAULT_MAX_DEPTH: usize = 25;

/// Default maximum total nodes visited during a single AX walk. Chromium-family
/// apps (Arc, VS Code, Chrome) can expose thousands of nodes; capping at 2 000
/// keeps the walk bounded while still covering realistic app chrome.
/// When the cap is hit the walk stops early and the partial tree is returned
/// with a warning line appended (mirrors Swift reference implementation).
///
/// Callers can override per-call via `walk_tree`'s `max_elements` parameter
/// for large accessibility trees.
pub const DEFAULT_MAX_ELEMENTS: usize = 2_000;

/// Bound each native AX request. Tokio cannot cancel a blocked
/// `AXUIElementCopyAttributeValue` after `spawn_blocking` starts, so the native
/// messaging timeout is what keeps an unresponsive app from retaining a worker
/// indefinitely.
pub(crate) const AX_MESSAGING_TIMEOUT_SECONDS: f32 = 2.0;

/// Most windows of one app a walk brings up to date (see
/// [`super::enablement::flush_pending_web_updates`]).
const MAX_WEB_FLUSH_WINDOWS: usize = 4;

unsafe fn set_messaging_timeout(element: AXUIElementRef) {
    let _ = AXUIElementSetMessagingTimeout(element, AX_MESSAGING_TIMEOUT_SECONDS);
}

/// A single node in the AX tree.
#[derive(Debug, Clone)]
pub struct AXNode {
    /// 0-based index (Some = actionable, None = non-actionable display-only node)
    pub element_index: Option<usize>,
    pub role: String,
    /// AXTitle — shown as `"title"` in the tree line.
    pub title: Option<String>,
    /// AXValue — shown as `= "value"` in the tree line.
    pub value: Option<String>,
    /// AXDescription — shown as `(description)` in the tree line.
    /// Kept separate from `title` so `_find_calc_button("2")` can find
    /// Calculator buttons where AXTitle="" but AXDescription="2".
    pub description: Option<String>,
    /// Raw AXPlaceholderValue, kept separate from the value it may also label.
    pub placeholder: Option<String>,
    /// Raw AXSubrole, kept separate from the element's role.
    pub subrole: Option<String>,
    pub identifier: Option<String>,
    pub help: Option<String>,
    pub actions: Vec<String>,
    pub custom_actions: Vec<super::actions::CustomAction>,
    /// The raw AXUIElementRef pointer value, for caching.
    pub element_ptr: usize,
    /// Depth in the rendered markdown tree (matches the indent level used in
    /// `tree_markdown`). Unnamed AXScrollArea/AXGroup layout wrappers collapse
    /// so children share the parent's depth; named ones keep their own row.
    pub depth: usize,
    /// `element_index` of the nearest actionable ancestor, if any. Walks the
    /// rendered tree (so it skips collapsed layout containers).
    pub parent_element_index: Option<usize>,
    /// Screen-coordinate bounding rect `[x, y, width, height]` captured at
    /// walk time. `None` when AX didn't report a usable position+size.
    pub frame: Option<[f64; 4]>,
    /// AXValue coerced to a string for ALL CF types (CFNumber → "8",
    /// CFBoolean → "1"/"0", CFString as-is). Kept separate from `value`
    /// (string-only) so tree_markdown and the has_content gate — both of
    /// which read `value` — stay byte-identical; only the structured
    /// `elements` array consumes this.
    pub value_state: Option<String>,
    /// AXValueDescription — human-readable value form (e.g. "8 dB").
    pub value_description: Option<String>,
    /// AXMinValue / AXMaxValue for range controls (sliders, steppers).
    pub min_value: Option<f64>,
    pub max_value: Option<f64>,
    /// AXEnabled. `None` when the app doesn't report the attribute.
    pub enabled: Option<bool>,
    /// AXSelected. `None` when the app doesn't report the attribute.
    pub selected: Option<bool>,
    /// AXURL of a link — the target a press would navigate to. Read only for
    /// actionable `AXLink` nodes; `None` everywhere else.
    pub url: Option<String>,
    /// True when this node is an AX web-document root or descends from one.
    /// This trust marker is independent of actionable ancestry because
    /// AXWebArea is commonly non-actionable and therefore has no element index.
    pub in_web_content: bool,
}

#[derive(Default)]
struct ControlState {
    value_state: Option<String>,
    value_description: Option<String>,
    min_value: Option<f64>,
    max_value: Option<f64>,
    enabled: Option<bool>,
    selected: Option<bool>,
    url: Option<String>,
}

/// Roles whose `AXURL` names a navigation target worth surfacing. `AXWebArea`
/// also carries `AXURL` (the document URL) but is not actionable, so it never
/// reaches the structured `elements` array.
fn role_exposes_link_url(role: &str) -> bool {
    role == "AXLink"
}

fn read_control_state_if_actionable<F>(is_actionable: bool, read: F) -> ControlState
where
    F: FnOnce() -> ControlState,
{
    if is_actionable {
        read()
    } else {
        ControlState::default()
    }
}

/// Raw AXPlaceholderValue and AXSubrole kept beside the display label.
#[derive(Debug, Default, PartialEq)]
struct IdentityAttrs {
    placeholder: Option<String>,
    subrole: Option<String>,
}

/// When an app refuses the batched read, each attribute is a synchronous AX
/// request against the walk's time budget. Display-only rows never reach the
/// public `elements` array, so they read AXPlaceholderValue only as the
/// empty-AXValue fallback and skip AXSubrole.
fn read_identity_attrs(
    is_actionable: bool,
    value_is_empty: bool,
    mut read: impl FnMut(NodeAttr) -> Option<String>,
) -> IdentityAttrs {
    IdentityAttrs {
        placeholder: if is_actionable || value_is_empty {
            read(NodeAttr::PlaceholderValue)
        } else {
            None
        },
        subrole: if is_actionable {
            read(NodeAttr::Subrole)
        } else {
            None
        },
    }
}

/// AXTitle, or, for a control with neither AXTitle nor AXDescription, the
/// text of its AXTitleUIElement. A SwiftUI grouped `Form` names its toggles
/// only through that separate label (#6697), and VoiceOver reads it the same
/// way. Following it costs round trips only for unnamed controls.
pub(crate) fn title_or_title_element(
    title: Option<&str>,
    description: Option<&str>,
    title_element_text: impl FnOnce() -> Option<String>,
) -> Option<String> {
    let named = |text: Option<&str>| text.is_some_and(|t| !t.trim().is_empty());
    if named(title) || named(description) {
        return title.map(str::to_owned);
    }
    title_element_text()
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty())
}

/// The text of `element`'s AXTitleUIElement: its AXValue (a static text
/// label), else its AXTitle.
///
/// # Safety
///
/// `element` must be a valid `AXUIElementRef`.
pub(crate) unsafe fn copy_title_element_text(
    element: AXUIElementRef,
    timeout_seconds: f32,
) -> Option<String> {
    let label = copy_element_attr(element, "AXTitleUIElement")?;
    AXUIElementSetMessagingTimeout(label, timeout_seconds);
    let [value, title] = copy_string_attrs(label, ["AXValue", "AXTitle"]);
    CFRelease(label as CFTypeRef);
    value.filter(|v| !v.trim().is_empty()).or(title)
}

fn role_supports_value_addressing(role: &str) -> bool {
    matches!(
        role,
        "AXTextField"
            | "AXTextArea"
            | "AXComboBox"
            | "AXSlider"
            | "AXStepper"
            | "AXCheckBox"
            | "AXRadioButton"
    )
}

fn is_addressable(actions_present: bool, value_settable: bool) -> bool {
    actions_present || value_settable
}

#[derive(Debug, Clone)]
pub struct AXRegion {
    pub label: String,
    pub role: String,
    pub depth: usize,
    pub element_index: Option<usize>,
    pub element: super::snapshot::RetainedElement,
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AXSurface {
    pub kind: String,
    pub role: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subrole: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub element_index: Option<usize>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtreeWalkError {
    StaleRootElement,
    /// The budget ran out before the root itself was read: while checking
    /// that it is still in the window, or before the walk admitted it.
    RootCheckTimedOut,
}

const MAX_REGIONS_PER_WALK: usize = 32;
const MAX_REGION_CAPTURE_DEPTH: usize = 6;

fn is_semantic_region_role(role: &str) -> bool {
    matches!(
        role,
        "AXGroup"
            | "AXSplitGroup"
            | "AXToolbar"
            | "AXTabGroup"
            | "AXOutline"
            | "AXTable"
            | "AXScrollArea"
            | "AXSheet"
            | "AXPopover"
            | "AXDrawer"
    )
}

pub(crate) fn classify_overlay_surface(
    role: &str,
    subrole: Option<&str>,
    identifier: Option<&str>,
) -> Option<&'static str> {
    if role == "AXSheet" || subrole == Some("AXSheet") {
        Some("sheet")
    } else if role == "AXPopover" {
        Some("popover")
    } else if role == "AXMenu" {
        Some("menu")
    } else if identifier.is_some_and(|id| matches!(id, "open-panel" | "save-panel")) {
        Some("file_panel")
    } else if subrole.is_some_and(|sr| matches!(sr, "AXDialog" | "AXSystemDialog")) {
        Some("dialog")
    } else {
        None
    }
}

unsafe fn push_region(
    regions: &mut Vec<AXRegion>,
    element: AXUIElementRef,
    label: String,
    role: String,
    depth: usize,
    element_index: Option<usize>,
) {
    let trimmed = label.trim();
    if trimmed.is_empty() || element.is_null() {
        return;
    }
    if let Some(existing) = regions.iter_mut().find(|r| {
        r.element.as_ptr() != 0
            && CFEqual(r.element.as_ptr() as CFTypeRef, element as CFTypeRef) != 0
    }) {
        if existing.element_index.is_none() && element_index.is_some() {
            existing.element_index = element_index;
        }
        return;
    }
    if regions.len() >= MAX_REGIONS_PER_WALK {
        return;
    }
    regions.push(AXRegion {
        label: trimmed.to_owned(),
        role,
        depth,
        element_index,
        element: super::snapshot::RetainedElement::retain(element as usize),
    });
}

pub struct TreeWalkResult {
    pub tree_markdown: String,
    pub nodes: Vec<AXNode>,
    pub regions: Vec<AXRegion>,
    pub surfaces: Vec<AXSurface>,
    /// True when the walk was cut short by its node or time budget.
    pub truncated: bool,
    /// True when nodes past `max_depth` were omitted, independently of budget `truncated`.
    pub depth_truncated: bool,
    /// Why and where the walk stopped (see [`cua_driver_core::walk_budget`]).
    pub walk: WalkOutcome,
    /// Whether the requested `window_id` actually resolved to an AX surface,
    /// and if not, why. `None` when no `window_id` was requested.
    ///
    /// Issue #2237: without this, an unresolvable id was indistinguishable
    /// from a clean snapshot — callers had no way to tell that the tree they
    /// were handed belonged to a different surface. Any variant other than
    /// [`WindowScope::Matched`] comes with an EMPTY walk, so `nodes` never
    /// describes a window other than the requested one.
    pub window_scope: Option<WindowScope>,
    /// What the application AX element enumerated, set only when
    /// `window_scope` is [`WindowScope::AxUnresolved`] after a read of the
    /// application's top level (issue #4039). Diagnostic only: the walk
    /// stays empty.
    pub ax_enumeration: Option<AXEnumerationSummary>,
}

/// Counts read at the application AX element by a window-scoped walk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AXEnumerationSummary {
    /// Elements in the application's `AXChildren`.
    pub children_count: usize,
    /// Elements in its `AXWindows`, plus a requested window recovered from
    /// another Space.
    pub windows_count: usize,
    /// Top-level elements after the two lists are merged by AX identity.
    pub union_count: usize,
    /// Top-level elements whose role is `AXWindow`.
    pub ax_window_count: usize,
    /// `AXWindow` elements that `_AXUIElementGetWindow` mapped to any
    /// CGWindowID.
    pub mapped_window_count: usize,
}

impl AXEnumerationSummary {
    fn count_windows(&mut self, candidates: &[TopLevelCandidate]) {
        let windows = candidates.iter().filter(|c| c.role == "AXWindow");
        self.ax_window_count = windows.clone().count();
        self.mapped_window_count = windows.filter(|c| c.ax_window_id.is_some()).count();
    }
}

/// Walk the AX tree of `pid`, optionally filtered to a specific window.
///
/// `window_id` — when Some, only the AXWindow matching that CGWindowID is
/// walked (plus non-window children like the menu bar). When None, all
/// top-level children are walked.
///
/// Key background-app fix: at the application root we union `AXChildren`
/// and `AXWindows`. macOS only puts windows in `AXChildren` when the app
/// is frontmost; `AXWindows` returns the window list regardless of focus
/// state. Without this union, Safari / any backgrounded app returns an
/// empty tree.
///
/// # Safety
/// Calls macOS AX API. Must be called on a thread that has a CF run loop.
pub fn walk_tree(pid: i32, window_id: Option<u32>, query: Option<&str>) -> TreeWalkResult {
    walk_tree_bounded(
        pid,
        window_id,
        query,
        DEFAULT_MAX_ELEMENTS,
        DEFAULT_MAX_DEPTH,
    )
}

/// Walk the AX tree with caller-supplied caps. See [`walk_tree`] for the
/// common case (defaults apply). `max_elements`/`max_depth` clamp the
/// rendered tree breadth-wise (DFS truncated when the element counter hits
/// the cap) and depth-wise (nodes whose markdown indent would exceed the cap
/// are omitted). Markdown and the `nodes` vec are truncated identically.
///
/// These caps protect against Electron / Obsidian / large web apps
/// that produce 10k+ element trees and blow context windows.
pub fn walk_tree_bounded(
    pid: i32,
    window_id: Option<u32>,
    query: Option<&str>,
    max_elements: usize,
    max_depth: usize,
) -> TreeWalkResult {
    walk_tree_budgeted(
        pid,
        window_id,
        query,
        max_depth,
        WalkBudget::nodes_only(max_elements),
    )
}

pub(crate) fn walk_native_chrome_bounded(
    pid: i32,
    window_id: u32,
    max_elements: usize,
) -> TreeWalkResult {
    walk_tree_with_web_content(
        pid,
        Some(window_id),
        None,
        DEFAULT_MAX_DEPTH,
        WalkBudget::nodes_only(max_elements),
        false,
    )
}

/// [`walk_tree_bounded`] under a caller's [`WalkBudget`]: the walk also stops
/// when the budget's `timeout_ms` runs out, returning the partial tree. Each
/// AX call is bounded by the per-element messaging timeout, so the walk
/// overruns the deadline by at most one attribute read.
pub fn walk_tree_budgeted(
    pid: i32,
    window_id: Option<u32>,
    query: Option<&str>,
    max_depth: usize,
    budget: WalkBudget,
) -> TreeWalkResult {
    walk_tree_with_web_content(pid, window_id, query, max_depth, budget, true)
}

/// Walk ONLY the subtree rooted at a retained element/region handle belonging
/// to `(pid, window_id)`, plus direct `AXStaticText` status children of the
/// owning `AXWindow` so window-level banners remain observable without walking
/// sibling containers.
pub fn walk_subtree_budgeted(
    pid: i32,
    window_id: u32,
    root_element: &super::snapshot::RetainedElement,
    query: Option<&str>,
    max_depth: usize,
    mut budget: WalkBudget,
) -> Result<TreeWalkResult, SubtreeWalkError> {
    let mut nodes: Vec<AXNode> = Vec::new();
    let mut lines: Vec<(usize, String)> = Vec::new();
    let mut regions: Vec<AXRegion> = Vec::new();
    let mut surfaces: Vec<AXSurface> = Vec::new();
    let mut index_counter = 0usize;
    let mut depth_truncated = false;

    unsafe {
        let app_elem = AXUIElementCreateApplication(pid);
        if app_elem.is_null() {
            return Ok(TreeWalkResult {
                tree_markdown: String::new(),
                nodes,
                regions,
                surfaces,
                truncated: false,
                depth_truncated: false,
                walk: budget.outcome(),
                window_scope: Some(WindowScope::AxUnresolved {
                    ax_window_count: 0,
                    ax_windows_error: None,
                }),
                ax_enumeration: None,
            });
        }
        set_messaging_timeout(app_elem);

        let mut launch_wait = LaunchWait::new(budget.time_limit());
        let (top_level, decision) = loop {
            let attempt_started = Instant::now();
            super::enablement::ensure_chromium_ax_enabled(pid, app_elem);
            let (mut top_level, ax_windows_error, mut enumeration) =
                copy_top_level(app_elem, pid, Some(window_id));
            let (decision, top_surfaces) = scope_top_level(
                &mut top_level,
                pid,
                window_id,
                ax_windows_error,
                &mut enumeration,
            );
            if matches!(decision.scope, WindowScope::AxUnresolved { .. }) {
                match launch_wait.step(attempt_started, Instant::now(), || is_still_launching(pid))
                {
                    LaunchStep::Retry(pause) => {
                        release_all(top_level);
                        std::thread::sleep(pause);
                        continue;
                    }
                    LaunchStep::TimedOut => budget.stop_for_app_lookup_timeout(),
                    LaunchStep::Proceed => {}
                }
            }
            surfaces = top_surfaces;
            break (top_level, decision);
        };

        let window_scope = Some(decision.scope.clone());
        if !decision.scope.is_matched() {
            release_all(top_level);
            CFRelease(app_elem as CFTypeRef);
            return Ok(TreeWalkResult {
                tree_markdown: String::new(),
                nodes,
                regions,
                surfaces,
                truncated: false,
                depth_truncated: false,
                walk: budget.outcome(),
                window_scope,
                ax_enumeration: None,
            });
        }

        let root_ptr = root_element.as_ptr() as AXUIElementRef;
        if root_ptr.is_null() {
            release_all(top_level);
            CFRelease(app_elem as CFTypeRef);
            return Err(SubtreeWalkError::StaleRootElement);
        }
        set_messaging_timeout(root_ptr);
        let Some(root_role) = copy_string_attr(root_ptr, "AXRole") else {
            release_all(top_level);
            CFRelease(app_elem as CFTypeRef);
            return Err(SubtreeWalkError::StaleRootElement);
        };

        // Locate the matched AXWindow in top_level so we can preserve window
        // header context, direct status text, and top-level sibling region handles.
        let matched_win = decision.walk.iter().copied().find_map(|idx| {
            let candidate = top_level[idx];
            let role = copy_string_attr(candidate, "AXRole").unwrap_or_default();
            (matches!(role.as_str(), "AXWindow" | "AXSheet")
                && ax_get_window_id(candidate) == Some(window_id))
            .then_some(candidate)
        });

        // A retained element that still answers AXRole may have moved to
        // another window since the snapshot that named it; walk it only while
        // it is still inside this one. The check runs on the walk's clock.
        budget.start_clock();
        let placement = match matched_win {
            // A check that used up the budget leaves nothing to read the
            // subtree with, so it counts as timed out as well.
            Some(win) => match root_placement(root_ptr, win, &budget) {
                RootPlacement::Within if budget.expired() => RootPlacement::TimedOut,
                placement => placement,
            },
            None => RootPlacement::Outside,
        };
        if placement != RootPlacement::Within {
            release_all(top_level);
            CFRelease(app_elem as CFTypeRef);
            return Err(match placement {
                RootPlacement::TimedOut => SubtreeWalkError::RootCheckTimedOut,
                _ => SubtreeWalkError::StaleRootElement,
            });
        }

        let root_is_window =
            matched_win.is_some_and(|w| CFEqual(w as CFTypeRef, root_ptr as CFTypeRef) != 0);

        if root_is_window {
            with_menubar_included(false, || {
                walk_element(
                    root_ptr,
                    0,
                    0,
                    None,
                    false,
                    &mut nodes,
                    &mut lines,
                    &mut regions,
                    &mut surfaces,
                    &mut index_counter,
                    &mut budget,
                    &mut depth_truncated,
                    max_depth,
                    true,
                );
            });
            // The root itself was never admitted: publishing would replace the
            // caller's snapshot with one that holds none of the subtree.
            if budget.outcome().nodes_visited == 0 {
                release_all(top_level);
                CFRelease(app_elem as CFTypeRef);
                return Err(SubtreeWalkError::RootCheckTimedOut);
            }
        } else {
            with_menubar_included(false, || {
                walk_element(
                    root_ptr,
                    1,
                    1,
                    None,
                    is_web_content_role(&root_role),
                    &mut nodes,
                    &mut lines,
                    &mut regions,
                    &mut surfaces,
                    &mut index_counter,
                    &mut budget,
                    &mut depth_truncated,
                    max_depth.saturating_add(1),
                    true,
                );
            });
            // The root itself was never admitted: publishing would replace the
            // caller's snapshot with one that holds none of the subtree.
            if budget.outcome().nodes_visited == 0 {
                release_all(top_level);
                CFRelease(app_elem as CFTypeRef);
                return Err(SubtreeWalkError::RootCheckTimedOut);
            }

            // The window row goes above the subtree, read after it so the
            // root gets the budget first.
            // Its title and identifier are optional, each read only while the
            // budget lasts; the window's frame is in the response already.
            if let Some(win_elem) = matched_win {
                let win_title = within(&mut budget, || copy_string_attr(win_elem, "AXTitle"))
                    .map(|t| t.trim().to_owned())
                    .filter(|t| !t.is_empty());
                let win_node = AXNode {
                    element_index: None,
                    role: "AXWindow".into(),
                    title: win_title,
                    value: None,
                    description: None,
                    placeholder: None,
                    subrole: None,
                    identifier: within(&mut budget, || copy_string_attr(win_elem, "AXIdentifier")),
                    help: None,
                    actions: vec![],
                    custom_actions: vec![],
                    element_ptr: win_elem as usize,
                    depth: 0,
                    parent_element_index: None,
                    frame: None,
                    value_state: None,
                    value_description: None,
                    min_value: None,
                    max_value: None,
                    enabled: None,
                    selected: None,
                    url: None,
                    in_web_content: false,
                };
                lines.insert(0, (0, format_node_line(&win_node)));
                nodes.insert(0, win_node);
            }

            if let Some(win_elem) = matched_win {
                // With what is left of the budget, read the window's direct
                // children (non-recursively) for its AXStaticText banners and the
                // sibling region tokens, and show the banners under the window row.
                let mut status_lines = Vec::new();
                let mut status_nodes = Vec::new();
                for win_child in children_within_budget(win_elem, &mut budget) {
                    if budget.expired() {
                        budget.stop_for_timeout();
                        CFRelease(win_child as CFTypeRef);
                        continue;
                    }
                    set_messaging_timeout(win_child);
                    let child_role = within(&mut budget, || copy_string_attr(win_child, "AXRole"))
                        .unwrap_or_else(|| "AXUnknown".into());
                    let is_root = CFEqual(win_child as CFTypeRef, root_ptr as CFTypeRef) != 0;
                    if child_role == "AXStaticText" && !is_root {
                        let st_title =
                            within(&mut budget, || copy_string_attr(win_child, "AXTitle"))
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty());
                        let st_val =
                            within(&mut budget, || copy_stringish_attr(win_child, "AXValue"))
                                .and_then(|v| v.string_value)
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty());
                        let st_desc =
                            within(&mut budget, || copy_string_attr(win_child, "AXDescription"))
                                .map(|s| s.trim().to_owned())
                                .filter(|s| !s.is_empty());
                        if st_title.is_some() || st_val.is_some() || st_desc.is_some() {
                            let st_node = AXNode {
                                element_index: None,
                                role: "AXStaticText".into(),
                                title: st_title,
                                value: st_val,
                                description: st_desc,
                                placeholder: None,
                                subrole: None,
                                identifier: within(&mut budget, || {
                                    copy_string_attr(win_child, "AXIdentifier")
                                }),
                                help: None,
                                actions: vec![],
                                custom_actions: vec![],
                                element_ptr: win_child as usize,
                                depth: 1,
                                parent_element_index: None,
                                frame: None,
                                value_state: None,
                                value_description: None,
                                min_value: None,
                                max_value: None,
                                enabled: None,
                                selected: None,
                                url: None,
                                in_web_content: false,
                            };
                            status_lines.push((1, format_node_line(&st_node)));
                            status_nodes.push(st_node);
                        }
                    } else if is_semantic_region_role(&child_role) {
                        if let Some(lbl) =
                            within(&mut budget, || copy_string_attr(win_child, "AXTitle"))
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| {
                                    within(&mut budget, || {
                                        copy_string_attr(win_child, "AXDescription")
                                    })
                                    .filter(|s| !s.trim().is_empty())
                                })
                        {
                            push_region(&mut regions, win_child, lbl, child_role.clone(), 1, None);
                        } else if child_role == "AXSplitGroup" || child_role == "AXGroup" {
                            for split_child in children_within_budget(win_child, &mut budget) {
                                if budget.expired() {
                                    budget.stop_for_timeout();
                                    CFRelease(split_child as CFTypeRef);
                                    continue;
                                }
                                set_messaging_timeout(split_child);
                                let split_role =
                                    within(&mut budget, || copy_string_attr(split_child, "AXRole"))
                                        .unwrap_or_else(|| "AXUnknown".into());
                                if is_semantic_region_role(&split_role)
                                    && regions.len() < MAX_REGIONS_PER_WALK
                                {
                                    if let Some(lbl) = within(&mut budget, || {
                                        copy_string_attr(split_child, "AXTitle")
                                    })
                                    .filter(|s| !s.trim().is_empty())
                                    .or_else(|| {
                                        within(&mut budget, || {
                                            copy_string_attr(split_child, "AXDescription")
                                        })
                                        .filter(|s| !s.trim().is_empty())
                                    }) {
                                        push_region(
                                            &mut regions,
                                            split_child,
                                            lbl,
                                            split_role,
                                            2,
                                            None,
                                        );
                                    }
                                }
                                CFRelease(split_child as CFTypeRef);
                            }
                        }
                    }
                    if let Some(kind) = classify_overlay_surface(
                        &child_role,
                        within(&mut budget, || copy_string_attr(win_child, "AXSubrole")).as_deref(),
                        within(&mut budget, || copy_string_attr(win_child, "AXIdentifier"))
                            .as_deref(),
                    ) {
                        surfaces.push(AXSurface {
                            kind: kind.to_owned(),
                            role: child_role,
                            subrole: within(&mut budget, || {
                                copy_string_attr(win_child, "AXSubrole")
                            }),
                            title: within(&mut budget, || copy_string_attr(win_child, "AXTitle"))
                                .filter(|s| !s.trim().is_empty()),
                            element_index: None,
                            window_id: Some(window_id),
                        });
                    }
                    CFRelease(win_child as CFTypeRef);
                }
                lines.splice(1..1, status_lines);
                nodes.splice(1..1, status_nodes);
            }
        }

        release_all(top_level);
        CFRelease(app_elem as CFTypeRef);

        // A context read that ran past the deadline may have come back empty.
        if budget.expired() {
            budget.stop_for_timeout();
        }
        let walk = budget.outcome();
        prune_echo_text_rows(&mut lines);
        let raw_markdown = render_lines(&lines);
        let mut tree_markdown = if let Some(q) = query {
            cua_driver_core::element_query::filter_tree(&raw_markdown, q)
        } else {
            raw_markdown
        };
        if let Some(note) = walk.note() {
            tree_markdown.push('\n');
            tree_markdown.push_str(&note);
        }

        Ok(TreeWalkResult {
            tree_markdown,
            nodes,
            regions,
            surfaces,
            truncated: walk.truncated(),
            depth_truncated,
            walk,
            window_scope,
            ax_enumeration: None,
        })
    }
}

fn walk_tree_with_web_content(
    pid: i32,
    window_id: Option<u32>,
    query: Option<&str>,
    max_depth: usize,
    mut budget: WalkBudget,
    include_web_content: bool,
) -> TreeWalkResult {
    let mut nodes: Vec<AXNode> = Vec::new();
    let mut lines: Vec<(usize, String)> = Vec::new(); // (depth, line)
    let mut regions: Vec<AXRegion> = Vec::new();
    let mut surfaces: Vec<AXSurface> = Vec::new();
    let mut index_counter = 0usize;
    let mut depth_truncated = false;
    let mut window_scope: Option<WindowScope> = None;
    let skip_menubar = SKIP_MENUBAR.with(std::cell::Cell::get);
    let mut ax_enumeration: Option<AXEnumerationSummary> = None;

    unsafe {
        let app_elem = AXUIElementCreateApplication(pid);
        if app_elem.is_null() {
            return TreeWalkResult {
                tree_markdown: String::new(),
                nodes,
                regions,
                surfaces,
                truncated: false,
                depth_truncated: false,
                walk: budget.outcome(),
                // No application AX element at all, so a requested window
                // certainly did not resolve.
                window_scope: window_id.map(|_| WindowScope::AxUnresolved {
                    ax_window_count: 0,
                    ax_windows_error: None,
                }),
                ax_enumeration: None,
            };
        }
        set_messaging_timeout(app_elem);

        // A window-scoped walk of an app that is still launching waits, within
        // the caller's budget, for the app to answer AX (see `super::launch`).
        let mut launch_wait = LaunchWait::new(budget.time_limit());
        let (top_level, walk_these) = loop {
            let attempt_started = Instant::now();
            super::enablement::ensure_chromium_ax_enabled(pid, app_elem);

            let (mut top_level, ax_windows_error, mut enumeration) =
                copy_top_level(app_elem, pid, window_id);

            let Some(wid) = window_id else {
                let walk = top_level.clone();
                break (top_level, walk);
            };
            let (decision, top_surfaces) =
                scope_top_level(&mut top_level, pid, wid, ax_windows_error, &mut enumeration);
            if matches!(decision.scope, WindowScope::AxUnresolved { .. }) {
                match launch_wait.step(attempt_started, Instant::now(), || is_still_launching(pid))
                {
                    LaunchStep::Retry(pause) => {
                        release_all(top_level);
                        std::thread::sleep(pause);
                        continue;
                    }
                    // Still unresolved because the app never finished
                    // launching: say so instead of blaming the window scope.
                    LaunchStep::TimedOut => budget.stop_for_app_lookup_timeout(),
                    LaunchStep::Proceed => {}
                }
            }
            surfaces = top_surfaces;
            let walk = decision
                .walk
                .iter()
                .filter_map(|&index| {
                    let elem = top_level[index];
                    if skip_menubar
                        && copy_string_attr(elem, "AXRole").as_deref() == Some("AXMenuBar")
                    {
                        None
                    } else {
                        Some(elem)
                    }
                })
                .collect();
            ax_enumeration =
                matches!(decision.scope, WindowScope::AxUnresolved { .. }).then_some(enumeration);
            window_scope = Some(decision.scope);
            break (top_level, walk);
        };

        // A hidden or covered Chromium window holds back the page changes of
        // the last action until it is asked something; ask first so the walk
        // reads the page as it is now.
        if include_web_content {
            for &child in walk_these.iter().take(MAX_WEB_FLUSH_WINDOWS) {
                if copy_string_attr(child, "AXRole").as_deref() == Some("AXWindow") {
                    super::enablement::flush_pending_web_updates(pid, child);
                }
            }
        }

        // Walk each top-level child at depth 0.
        // The region pre-seed below reads AX before the first node is
        // admitted, so it runs on the walk's clock too.
        budget.start_clock();
        let shares = SiblingShares::reserve(&mut budget, false, walk_these.len());
        for (position, child) in walk_these.into_iter().enumerate() {
            budget.release(shares.of(position));
            // Pre-seed top-level window child regions before DFS so a dense middle
            // container exhausting `max_elements` never hides downstream sibling
            // containers (e.g. Inspector / Footer panes).
            if window_id.is_some()
                && !budget.expired()
                && copy_string_attr(child, "AXRole").as_deref() == Some("AXWindow")
            {
                for win_child in children_within_budget(child, &mut budget) {
                    if budget.expired() {
                        budget.stop_for_timeout();
                        CFRelease(win_child as CFTypeRef);
                        continue;
                    }
                    set_messaging_timeout(win_child);
                    let child_role = within(&mut budget, || copy_string_attr(win_child, "AXRole"))
                        .unwrap_or_else(|| "AXUnknown".into());
                    if is_semantic_region_role(&child_role) && regions.len() < MAX_REGIONS_PER_WALK
                    {
                        if let Some(lbl) =
                            within(&mut budget, || copy_string_attr(win_child, "AXTitle"))
                                .filter(|s| !s.trim().is_empty())
                                .or_else(|| {
                                    within(&mut budget, || {
                                        copy_string_attr(win_child, "AXDescription")
                                    })
                                    .filter(|s| !s.trim().is_empty())
                                })
                        {
                            push_region(&mut regions, win_child, lbl, child_role, 1, None);
                        } else if child_role == "AXSplitGroup" || child_role == "AXGroup" {
                            for split_child in children_within_budget(win_child, &mut budget) {
                                if budget.expired() {
                                    budget.stop_for_timeout();
                                    CFRelease(split_child as CFTypeRef);
                                    continue;
                                }
                                set_messaging_timeout(split_child);
                                let split_role =
                                    within(&mut budget, || copy_string_attr(split_child, "AXRole"))
                                        .unwrap_or_else(|| "AXUnknown".into());
                                if is_semantic_region_role(&split_role)
                                    && regions.len() < MAX_REGIONS_PER_WALK
                                {
                                    if let Some(lbl) = within(&mut budget, || {
                                        copy_string_attr(split_child, "AXTitle")
                                    })
                                    .filter(|s| !s.trim().is_empty())
                                    .or_else(|| {
                                        within(&mut budget, || {
                                            copy_string_attr(split_child, "AXDescription")
                                        })
                                        .filter(|s| !s.trim().is_empty())
                                    }) {
                                        push_region(
                                            &mut regions,
                                            split_child,
                                            lbl,
                                            split_role,
                                            2,
                                            None,
                                        );
                                    }
                                }
                                CFRelease(split_child as CFTypeRef);
                            }
                        }
                    }
                    CFRelease(win_child as CFTypeRef);
                }
            }
            walk_element(
                child,
                0,
                0,
                None,
                false,
                &mut nodes,
                &mut lines,
                &mut regions,
                &mut surfaces,
                &mut index_counter,
                &mut budget,
                &mut depth_truncated,
                max_depth,
                include_web_content,
            );
        }

        // Release all top-level elements (copy_children / copy_ax_windows both retain).
        release_all(top_level);

        CFRelease(app_elem as CFTypeRef);
    }

    let walk = budget.outcome();
    prune_echo_text_rows(&mut lines);
    let raw_markdown = render_lines(&lines);
    let mut tree_markdown = if let Some(q) = query {
        cua_driver_core::element_query::filter_tree(&raw_markdown, q)
    } else {
        raw_markdown
    };

    if let Some(note) = walk.note() {
        tree_markdown.push('\n');
        tree_markdown.push_str(&note);
    }

    TreeWalkResult {
        tree_markdown,
        nodes,
        regions,
        surfaces,
        truncated: walk.truncated(),
        depth_truncated,
        walk,
        window_scope,
        ax_enumeration,
    }
}

/// The application's top-level AX children: `AXChildren` ∪ `AXWindows`.
///
/// `AXChildren` omits windows when the app isn't frontmost (AppKit
/// limitation); `AXWindows` returns the window list regardless of activation
/// state, so the union is the only way to see background windows. Every
/// returned element is retained; release them with [`release_all`]. The
/// summary holds the list sizes; [`scope_top_level`] adds the window counts.
unsafe fn copy_top_level(
    app_elem: AXUIElementRef,
    pid: i32,
    window_id: Option<u32>,
) -> (Vec<AXUIElementRef>, Option<AXError>, AXEnumerationSummary) {
    let mut top_level = copy_children(app_elem);
    let children_count = top_level.len();
    // A requested window on another Space is absent from AXWindows; the
    // `_including` variant recovers it by exact CGWindowID.
    let (from_windows, ax_windows_error) = match window_id {
        Some(wid) => copy_ax_windows_including_or_error(app_elem, pid, wid),
        None => (copy_ax_windows(app_elem), None),
    };
    let windows_count = from_windows.len();
    for w in from_windows {
        // AXChildren and AXWindows can return different proxy pointers for
        // the same native window. CFEqual compares their AX identity;
        // pointer equality alone duplicates the whole subtree and can turn
        // one exact dialog action into a false ambiguity.
        if !top_level
            .iter()
            .any(|&e| CFEqual(e as CFTypeRef, w as CFTypeRef) != 0)
        {
            top_level.push(w);
        } else {
            // Already present — release the extra retain from copy_ax_windows.
            CFRelease(w as CFTypeRef);
        }
    }
    let enumeration = AXEnumerationSummary {
        children_count,
        windows_count,
        union_count: top_level.len(),
        ..AXEnumerationSummary::default()
    };
    (top_level, ax_windows_error, enumeration)
}

/// Decide which of `top_level` a walk scoped to `wid` covers.
///
/// A sheet's own id is never a top-level window: the sheet hangs off the
/// window it is attached to. When no window claims `wid`, the matching
/// attached sheet is appended to `top_level`, so the walk covers that sheet
/// and not the parent window's own controls.
///
/// Overlay surfaces (sheets, popovers, menus, dialogs, file panels) on this
/// window are recorded alongside the scope decision. An unmatched scope
/// returns no surfaces.
unsafe fn scope_top_level(
    top_level: &mut Vec<AXUIElementRef>,
    pid: i32,
    wid: u32,
    ax_windows_error: Option<AXError>,
    enumeration: &mut AXEnumerationSummary,
) -> (ScopeDecision, Vec<AXSurface>) {
    let mut candidates: Vec<TopLevelCandidate> = top_level
        .iter()
        .map(|&child| top_level_candidate(child))
        .collect();
    enumeration.count_windows(&candidates);
    if !candidates
        .iter()
        .any(|candidate| candidate.ax_window_id == Some(wid))
    {
        let windows: Vec<AXUIElementRef> = top_level
            .iter()
            .zip(&candidates)
            .filter(|(_, candidate)| candidate.role == "AXWindow")
            .map(|(&window, _)| window)
            .collect();
        for sheet in windows
            .into_iter()
            .flat_map(|window| super::exact_target::attached_sheets(window))
        {
            let candidate = top_level_candidate(sheet);
            if candidate.ax_window_id == Some(wid)
                && !candidates.iter().any(|c| c.ax_window_id == Some(wid))
            {
                top_level.push(sheet);
                candidates.push(candidate);
            } else {
                CFRelease(sheet as CFTypeRef);
            }
        }
    }
    let mut surfaces = Vec::new();
    for (&child, candidate) in top_level.iter().zip(&candidates) {
        if candidate.ax_window_id.is_none_or(|id| id == wid) {
            if let Some(kind) = classify_overlay_surface(
                &candidate.role,
                candidate.subrole.as_deref(),
                candidate.identifier.as_deref(),
            ) {
                surfaces.push(AXSurface {
                    kind: kind.to_owned(),
                    role: candidate.role.clone(),
                    subrole: candidate.subrole.clone(),
                    title: copy_string_attr(child, "AXTitle")
                        .map(|s| s.trim().to_owned())
                        .filter(|s| !s.is_empty()),
                    element_index: None,
                    window_id: candidate.ax_window_id,
                });
            }
        }
    }
    let decision = decide_window_scope(&candidates, wid, ax_windows_error, || {
        crate::windows::resolve_window_owner(pid, wid)
    });
    if !decision.scope.is_matched() {
        surfaces.clear();
    }
    (decision, surfaces)
}

unsafe fn top_level_candidate(child: AXUIElementRef) -> TopLevelCandidate {
    set_messaging_timeout(child);
    let [role, subrole, identifier] =
        copy_string_attrs(child, ["AXRole", "AXSubrole", "AXIdentifier"]);
    let role = role.unwrap_or_default();
    // Match AX window element → CGWindowID via private SPI. Only windows and
    // sheets carry one, so skip the round-trip elsewhere.
    let ax_window_id = if matches!(role.as_str(), "AXWindow" | "AXSheet") {
        ax_get_window_id(child)
    } else {
        None
    };
    TopLevelCandidate {
        role,
        subrole,
        identifier,
        ax_window_id,
    }
}

/// An optional read, skipped (and recorded as a timeout) once `budget` has
/// run out.
fn within<T>(budget: &mut WalkBudget, read: impl FnOnce() -> Option<T>) -> Option<T> {
    if budget.expired() {
        budget.stop_for_timeout();
        return None;
    }
    read()
}

/// `element`'s children, or none once `budget` has run out (recorded as a
/// timeout), so optional context reads never start after the deadline.
unsafe fn children_within_budget(
    element: AXUIElementRef,
    budget: &mut WalkBudget,
) -> Vec<AXUIElementRef> {
    if budget.expired() {
        budget.stop_for_timeout();
        return Vec::new();
    }
    let children = copy_children(element);
    // A fetch that ran past the deadline may be cut short; drop it rather
    // than report partial context as complete.
    if budget.expired() {
        budget.stop_for_timeout();
        release_all(children);
        return Vec::new();
    }
    children
}

/// Longest `AXParent` chain [`root_placement`] follows before giving up.
const MAX_ANCESTRY_HOPS: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RootPlacement {
    Within,
    Outside,
    TimedOut,
}

/// Whether `element` is `ancestor` or lies under it by `AXParent`, giving up
/// with [`RootPlacement::TimedOut`] once `budget` has run out.
unsafe fn root_placement(
    element: AXUIElementRef,
    ancestor: AXUIElementRef,
    budget: &WalkBudget,
) -> RootPlacement {
    if CFEqual(element as CFTypeRef, ancestor as CFTypeRef) != 0 {
        return RootPlacement::Within;
    }
    let mut current = copy_element_attr(element, "AXParent");
    let mut placement = RootPlacement::Outside;
    for _ in 0..MAX_ANCESTRY_HOPS {
        let Some(parent) = current.take() else {
            break;
        };
        if budget.expired() {
            CFRelease(parent as CFTypeRef);
            placement = RootPlacement::TimedOut;
            break;
        }
        set_messaging_timeout(parent);
        if CFEqual(parent as CFTypeRef, ancestor as CFTypeRef) != 0 {
            CFRelease(parent as CFTypeRef);
            placement = RootPlacement::Within;
            break;
        }
        current = copy_element_attr(parent, "AXParent");
        CFRelease(parent as CFTypeRef);
    }
    if let Some(parent) = current {
        CFRelease(parent as CFTypeRef);
    }
    // A parent lookup that ran past the deadline may have come back empty
    // only because it timed out.
    if placement == RootPlacement::Outside && budget.expired() {
        RootPlacement::TimedOut
    } else {
        placement
    }
}

/// Release elements retained by [`copy_top_level`].
unsafe fn release_all(elements: Vec<AXUIElementRef>) {
    for element in elements {
        CFRelease(element as CFTypeRef);
    }
}

fn is_layout_container(role: &str) -> bool {
    matches!(role, "AXGroup" | "AXScrollArea")
}

/// Whether an AXGroup/AXScrollArea is only a layout wrapper to collapse. One
/// that carries content (AXTitle or AXDescription, such as a "Profile" or
/// "Billing" section, or a non-empty AXValue or AXHelp) keeps its row, so
/// identical controls in different sections can be told apart, and its own
/// actions (a SwiftUI row's press or custom actions) stay addressable.
fn collapse_layout_container(
    role: &str,
    title: Option<&str>,
    description: Option<&str>,
    has_value_or_help: bool,
) -> bool {
    is_layout_container(role)
        && title.is_none_or(|text| text.trim().is_empty())
        && description.is_none_or(|text| text.trim().is_empty())
        && !has_value_or_help
}

/// Whether a node gets a row of its own. A node with no action and nothing to
/// show collapses into its parent, except a window or sheet, and a group or
/// scroll area kept for its help: with no action it is an unindexed display
/// row, and its help is the content that row shows.
fn keeps_row(role: &str, is_actionable: bool, has_content: bool, has_help: bool) -> bool {
    is_actionable
        || has_content
        || role == "AXWindow"
        || role == "AXSheet"
        || (has_help && is_layout_container(role))
}

/// The actions a node is addressable by. A named group or scroll area whose
/// only actions are the generic menu and scroll ones every section carries
/// (SwiftUI, Catalyst and web content) is a section label, not a target, so
/// it stays an unindexed display row and indexes after it do not shift. One
/// with an action of its own (a press, an app's custom action) is a target,
/// and so is a group kept for its value or help, which only an indexed row
/// shows.
fn layout_group_actions(
    role: &str,
    named: bool,
    mut advertised: super::actions::ElementActions,
) -> super::actions::ElementActions {
    let generic = |action: &String| action == "AXShowMenu" || action.starts_with("AXScroll");
    if is_layout_container(role)
        && named
        && advertised.custom.is_empty()
        && advertised.standard.iter().all(generic)
    {
        advertised.standard.clear();
    }
    advertised
}

/// `max_depth` budget a node's children are walked at. A named layout group
/// kept as a row indents its children but spends no budget, so `max_depth`
/// admits the same elements as when every group collapsed.
fn child_walk_depth(role: &str, walk_depth: usize) -> usize {
    if is_layout_container(role) {
        walk_depth
    } else {
        walk_depth + 1
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_element(
    element: AXUIElementRef,
    depth: usize,
    walk_depth: usize,
    parent_index: Option<usize>,
    in_web_content: bool,
    nodes: &mut Vec<AXNode>,
    lines: &mut Vec<(usize, String)>,
    regions: &mut Vec<AXRegion>,
    surfaces: &mut Vec<AXSurface>,
    counter: &mut usize,
    budget: &mut WalkBudget,
    depth_truncated: &mut bool,
    max_depth: usize,
    include_web_content: bool,
) {
    if walk_depth > max_depth {
        *depth_truncated = true;
        return;
    }
    // Node and time budget: a refused node is counted as discovered but not
    // visited, and the walk unwinds with the partial tree it has.
    if !budget.admit() {
        return;
    }

    // Messaging timeouts are per AX object, not inherited from the application
    // element, so every descendant must be bounded before any attribute read.
    set_messaging_timeout(element);

    // One round trip for every attribute this node can need (see
    // `super::batch`); the reads below only convert the reply.
    let attrs = NodeAttributes::read(element);
    let role = attrs
        .string(NodeAttr::Role)
        .unwrap_or_else(|| "AXUnknown".into());
    // A subtree read drops the menu bar entirely. The full window read still
    // keeps it and only collapses closed menus.
    if role == "AXMenuBar" && SKIP_MENUBAR.with(std::cell::Cell::get) {
        return;
    }

    let in_web_content = in_web_content || is_web_content_role(&role);
    if in_web_content && !include_web_content {
        return;
    }

    // Keep AXTitle and AXDescription SEPARATE so that the tree format matches
    // the Swift reference: title → "title", description → (description).
    // This is critical for Calculator where AXTitle="" but AXDescription="2"
    // (digit buttons). Merging them would produce "2" (quoted) instead of (2)
    // (parens), breaking _find_calc_button which searches for "(2)".
    let title = attrs.string(NodeAttr::Title);
    // Read AXValue once with enough type information to preserve the existing
    // string-only markdown while also exposing numeric/boolean control state.
    let copied_value = attrs.stringish(NodeAttr::Value);
    let value = copied_value
        .as_ref()
        .and_then(|copied| copied.string_value.clone());
    let value = value.filter(|v| !v.trim().is_empty());
    let description = attrs.string(NodeAttr::Description);
    let identifier = attrs.string(NodeAttr::Identifier);
    let help = attrs
        .string(NodeAttr::Help)
        .filter(|h| !h.trim().is_empty());
    if collapse_layout_container(
        &role,
        title.as_deref(),
        description.as_deref(),
        value.is_some() || help.is_some(),
    ) {
        // Still recurse — children may be interesting. Layout containers
        // collapse, so children inherit the parent's depth AND the same
        // parent_index (no actionable node was emitted here).
        let children = attrs.children();
        drop(attrs);
        let shares = SiblingShares::reserve(budget, in_web_content, children.len());
        for (position, child) in children.into_iter().enumerate() {
            budget.release(shares.of(position));
            walk_element(
                child,
                depth,
                walk_depth,
                parent_index,
                in_web_content,
                nodes,
                lines,
                regions,
                surfaces,
                counter,
                budget,
                depth_truncated,
                max_depth,
                include_web_content,
            );
            CFRelease(child as CFTypeRef);
        }
        return;
    }
    let named = !title.as_deref().unwrap_or("").trim().is_empty()
        || !description.as_deref().unwrap_or("").trim().is_empty();
    let advertised = layout_group_actions(
        &role,
        named,
        super::actions::split(copy_action_names(element)),
    );

    // Some native controls expose no AX action names but do expose a writable
    // AXValue. Finder's transient inline-rename field is the important case:
    // rendering it without an element_index leaves an agent able to see the
    // field but unable to call set_value on it. Probe writability only for the
    // small family of value controls so arbitrary display nodes do not pay an
    // extra AX round trip.
    let value_settable = advertised.is_empty()
        && role_supports_value_addressing(&role)
        && is_attribute_settable(element, "AXValue");
    // A disabled control is still indexed and published with `enabled: false`:
    // enablement is state the caller needs to read (a form's Save button, a
    // toolbar item in a window that is not key), not a reason to hide the row.
    // click, right_click, double_click, set_value and type_text re-read
    // AXEnabled before dispatch and refuse a disabled token target with
    // `element_disabled` (`tools::refuse_if_disabled`).
    let enabled = if !advertised.is_empty() || value_settable {
        attrs.bool(NodeAttr::Enabled)
    } else {
        None
    };
    let is_actionable = is_addressable(!advertised.is_empty(), value_settable);
    let title = if is_actionable {
        title_or_title_element(title.as_deref(), description.as_deref(), || {
            copy_title_element_text(element, AX_MESSAGING_TIMEOUT_SECONDS)
        })
    } else {
        title
    };
    let identity = read_identity_attrs(is_actionable, value.is_none(), |attr| attrs.string(attr));
    let value = value.or_else(|| identity.placeholder.clone());

    let visible_title = title.as_deref().unwrap_or("").trim().to_owned();
    let visible_description = description.as_deref().unwrap_or("").trim().to_owned();
    let visible_value = value.as_deref().unwrap_or("").trim().to_owned();

    let has_content =
        !visible_title.is_empty() || !visible_description.is_empty() || !visible_value.is_empty();

    if !keeps_row(&role, is_actionable, has_content, help.is_some()) {
        let (child_depth, child_walk_depth) = if is_layout_container(&role) {
            (depth, walk_depth)
        } else {
            (depth + 1, walk_depth + 1)
        };
        let children = attrs.children();
        drop(attrs);
        let shares = SiblingShares::reserve(budget, in_web_content, children.len());
        for (position, child) in children.into_iter().enumerate() {
            budget.release(shares.of(position));
            walk_element(
                child,
                child_depth,
                child_walk_depth,
                parent_index,
                in_web_content,
                nodes,
                lines,
                regions,
                surfaces,
                counter,
                budget,
                depth_truncated,
                max_depth,
                include_web_content,
            );
            CFRelease(child as CFTypeRef);
        }
        return;
    }

    let element_ptr = element as usize;
    let frame = attrs.screen_rect();
    // Structured `elements` only contains actionable nodes. Keep all new AX
    // round-trips behind that same gate so display-only rows pay no cost.
    let control_state = read_control_state_if_actionable(is_actionable, || ControlState {
        value_state: copied_value
            .map(|copied| copied.state_value)
            .filter(|v| !v.trim().is_empty())
            .or_else(|| value.clone())
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty()),
        value_description: attrs
            .string(NodeAttr::ValueDescription)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty()),
        min_value: attrs.number(NodeAttr::MinValue),
        max_value: attrs.number(NodeAttr::MaxValue),
        enabled,
        selected: attrs.bool(NodeAttr::Selected),
        url: if role_exposes_link_url(&role) {
            attrs
                .url(NodeAttr::Url)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        } else {
            None
        },
    });
    let node = if is_actionable {
        let idx = *counter;
        *counter += 1;
        // Retain so the element stays alive in the cache after `copy_children`
        // releases the per-child ref at the end of the caller's loop.
        CFRetain(element as CFTypeRef);
        AXNode {
            element_index: Some(idx),
            role: role.clone(),
            title: if visible_title.is_empty() {
                None
            } else {
                Some(visible_title.clone())
            },
            value: if visible_value.is_empty() {
                None
            } else {
                Some(visible_value.clone())
            },
            description: if visible_description.is_empty() {
                None
            } else {
                Some(visible_description.clone())
            },
            placeholder: identity.placeholder,
            subrole: identity.subrole,
            identifier: identifier.clone(),
            help: help.clone(),
            actions: advertised.standard,
            custom_actions: advertised.custom,
            element_ptr,
            depth,
            parent_element_index: parent_index,
            frame,
            value_state: control_state.value_state.clone(),
            value_description: control_state.value_description.clone(),
            min_value: control_state.min_value,
            max_value: control_state.max_value,
            enabled: control_state.enabled,
            selected: control_state.selected,
            url: control_state.url.clone(),
            in_web_content,
        }
    } else {
        AXNode {
            element_index: None,
            role: role.clone(),
            title: if visible_title.is_empty() {
                None
            } else {
                Some(visible_title.clone())
            },
            value: if visible_value.is_empty() {
                None
            } else {
                Some(visible_value.clone())
            },
            description: if visible_description.is_empty() {
                None
            } else {
                Some(visible_description.clone())
            },
            placeholder: identity.placeholder,
            subrole: identity.subrole,
            identifier: identifier.clone(),
            help: help.clone(),
            actions: vec![],
            custom_actions: vec![],
            element_ptr,
            depth,
            parent_element_index: parent_index,
            frame,
            value_state: control_state.value_state.clone(),
            value_description: control_state.value_description.clone(),
            min_value: control_state.min_value,
            max_value: control_state.max_value,
            enabled: control_state.enabled,
            selected: control_state.selected,
            url: control_state.url.clone(),
            in_web_content,
        }
    };

    if is_semantic_region_role(&role) && depth <= MAX_REGION_CAPTURE_DEPTH {
        let region_label = if !visible_title.is_empty() {
            Some(visible_title.clone())
        } else if !visible_description.is_empty() {
            Some(visible_description.clone())
        } else {
            None
        };
        if let Some(lbl) = region_label {
            push_region(
                regions,
                element,
                lbl,
                role.clone(),
                depth,
                node.element_index,
            );
        }
    }
    if matches!(role.as_str(), "AXSheet" | "AXPopover") {
        // Read from this node's batched reply; only a node read attribute by
        // attribute makes a separate request, and only within the budget.
        let subrole = match node.subrole.clone() {
            Some(subrole) => Some(subrole),
            None => within(budget, || attrs.string(NodeAttr::Subrole)),
        };
        if let Some(kind) =
            classify_overlay_surface(&role, subrole.as_deref(), identifier.as_deref())
        {
            let already_listed = surfaces.iter().any(|s| {
                s.kind == kind && s.role == role && s.title.as_deref() == node.title.as_deref()
            });
            if !already_listed {
                surfaces.push(AXSurface {
                    kind: kind.to_owned(),
                    role: role.clone(),
                    subrole,
                    title: node.title.clone(),
                    element_index: node.element_index,
                    window_id: None,
                });
            }
        }
    } else if role == "AXMenuBarItem" && node.selected == Some(true) {
        surfaces.push(AXSurface {
            kind: "menu".into(),
            role: role.clone(),
            subrole: None,
            title: node.title.clone(),
            element_index: node.element_index,
            window_id: None,
        });
    }

    // Track this node as the parent for its descendants only when it was
    // assigned an element_index (mirrors what the markdown shows: only
    // indexed rows are addressable in click(element_index=N)).
    let next_parent = node.element_index.or(parent_index);

    // A closed menu of the menu bar stays collapsed when the caller asked for
    // it: its items are reachable through invoke_menu or a query, and walking
    // them cost most of a read (94% of a Chrome window read in a VM check)
    // and ate the node budget before the window content.
    let collapse_here = role == "AXMenuBarItem"
        && MENUS_COLLAPSED.with(std::cell::Cell::get)
        && attrs.bool(NodeAttr::Selected) != Some(true);
    let line = if role == "AXMenuBar" && MENUS_COLLAPSED.with(std::cell::Cell::get) {
        format!("{} {COLLAPSED_MENU_NOTE}", format_node_line(&node))
    } else {
        format_node_line(&node)
    };
    lines.push((depth, line));
    nodes.push(node);
    if collapse_here {
        return;
    }

    // A node read attribute by attribute fetches its children with a
    // request of its own; once the budget is spent (the sheet or popover
    // subrole read above may have spent it), that request is not started.
    let children = if matches!(attrs, NodeAttributes::Single(_)) && budget.expired() {
        budget.stop_for_timeout();
        Vec::new()
    } else {
        attrs.children()
    };
    drop(attrs);
    let shares = SiblingShares::reserve(budget, in_web_content, children.len());
    for (position, child) in children.into_iter().enumerate() {
        budget.release(shares.of(position));
        walk_element(
            child,
            depth + 1,
            child_walk_depth(&role, walk_depth),
            next_parent,
            in_web_content,
            nodes,
            lines,
            regions,
            surfaces,
            counter,
            budget,
            depth_truncated,
            max_depth,
            include_web_content,
        );
        CFRelease(child as CFTypeRef);
    }
}

/// Most children a node holds nodes for (see [`SiblingShares`]). A pane,
/// toolbar or button row is this small; a list or table is not.
const MAX_RESERVED_SIBLINGS: usize = 16;

/// Most nodes held for one sibling: enough for a later container's own row
/// and a few controls nested in it (a button bar inside an unnamed group).
const MAX_SHARE_PER_SIBLING: usize = 8;

/// Nodes of the budget held for a native node's children before the first is
/// walked, so a deep early child cannot use up `max_elements` before the
/// children after it get rows. An Open panel's file browser holds hundreds of
/// rows and took the whole default budget ahead of the panel's Cancel and Open
/// buttons, so a read of the panel showed no way to answer it (#3351).
///
/// Each child's share is at most [`MAX_SHARE_PER_SIBLING`], spread evenly
/// over what is free. Lists and tables (more than [`MAX_RESERVED_SIBLINGS`]
/// children) and web content keep their depth-first order, so their first
/// rows still show their cells.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct SiblingShares {
    held: usize,
    children: usize,
}

impl SiblingShares {
    fn reserve(budget: &mut WalkBudget, in_web_content: bool, children: usize) -> Self {
        let held = if in_web_content || children > MAX_RESERVED_SIBLINGS {
            0
        } else {
            budget.reserve(children * MAX_SHARE_PER_SIBLING)
        };
        Self { held, children }
    }

    /// The nodes held for the child at `position`; the walker releases them
    /// just before walking it. The shares add up to `held`.
    fn of(self, position: usize) -> usize {
        if self.children == 0 {
            return 0;
        }
        self.held / self.children + usize::from(position < self.held % self.children)
    }
}

fn is_web_content_role(role: &str) -> bool {
    let normalized = role
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    normalized.contains("webarea") || normalized.contains("documentweb") || normalized == "document"
}

#[cfg(test)]
mod sibling_reservation_tests {
    use super::{SiblingShares, MAX_RESERVED_SIBLINGS, MAX_SHARE_PER_SIBLING};
    use cua_driver_core::walk_budget::WalkBudget;

    #[test]
    fn a_pane_holds_nodes_for_each_child_but_a_list_does_not() {
        let mut budget = WalkBudget::nodes_only(250);
        let pane = SiblingShares::reserve(&mut budget, false, 5);
        assert_eq!(pane.of(0), MAX_SHARE_PER_SIBLING);
        let list = SiblingShares::reserve(&mut budget, false, MAX_RESERVED_SIBLINGS + 1);
        assert_eq!(list.of(0), 0);
        let web = SiblingShares::reserve(&mut budget, true, 5);
        assert_eq!(web.of(0), 0);
    }

    #[test]
    fn a_short_budget_is_spread_evenly_and_fully_released() {
        let mut budget = WalkBudget::nodes_only(8);
        assert!(budget.admit());
        // 7 free nodes over 3 children: 3, 2, 2.
        let shares = SiblingShares::reserve(&mut budget, false, 3);
        assert_eq!((0..3).map(|i| shares.of(i)).collect::<Vec<_>>(), [3, 2, 2]);
    }

    /// A deep first child, then a group whose two buttons sit one level down:
    /// the group's share leaves room for both buttons.
    #[test]
    fn a_later_group_keeps_rows_for_its_nested_controls() {
        let mut budget = WalkBudget::nodes_only(40);
        assert!(budget.admit(), "sheet");
        let sheet = SiblingShares::reserve(&mut budget, false, 2);
        budget.release(sheet.of(0));
        let mut deep = 0;
        while budget.admit() {
            deep += 1;
        }
        assert!(deep > 0, "the file list still gets the free nodes");
        budget.release(sheet.of(1));
        assert!(budget.admit(), "button group");
        let group = SiblingShares::reserve(&mut budget, false, 2);
        for button in 0..2 {
            budget.release(group.of(button));
            assert!(budget.admit(), "button {button}");
        }
    }
}

#[cfg(test)]
mod web_content_role_tests {
    use super::is_web_content_role;

    #[test]
    fn recognizes_native_web_document_roles_without_marking_app_chrome() {
        for role in ["AXWebArea", "AXDocumentWeb", "document"] {
            assert!(is_web_content_role(role), "{role} must start web trust");
        }
        for role in ["AXWindow", "AXButton", "AXToolbar"] {
            assert!(!is_web_content_role(role), "{role} stays native");
        }
    }
}

fn format_node_line(node: &AXNode) -> String {
    let mut parts = String::new();

    // Common prefix (with or without index).
    if let Some(idx) = node.element_index {
        parts.push_str(&format!("- [{}] {}", idx, node.role));
    } else {
        parts.push_str(&format!("- {}", node.role));
    }

    // AXTitle → "title"
    if let Some(t) = &node.title {
        parts.push_str(&format!(" \"{}\"", t));
    }
    // AXValue → = "value"
    if let Some(v) = &node.value {
        parts.push_str(&format!(" = \"{}\"", v));
    }
    // AXDescription → (description) — critical for Calculator digit buttons
    // where AXTitle="" but AXDescription="2". A description that only repeats
    // the title (Chrome's `"Back" (Back)`) is not shown twice.
    if let Some(d) = node
        .description
        .as_ref()
        .filter(|d| node.title.as_ref() != Some(*d))
    {
        parts.push_str(&format!(" ({})", d));
    }

    // Bracketed metadata block (identifier, help, actions). An unindexed row
    // shows only its help, which a group kept for its help has no other way
    // to show.
    if node.element_index.is_none() {
        if let Some(h) = &node.help {
            parts.push_str(&format!(" [help=\"{}\"]", h));
        }
    } else {
        let mut attrs: Vec<String> = Vec::new();
        if let Some(id) = node
            .identifier
            .as_deref()
            .filter(|id| !id.trim().is_empty())
        {
            attrs.push(format!("id={}", id));
        }
        if let Some(h) = &node.help {
            attrs.push(format!("help=\"{}\"", h));
        }
        if node.enabled == Some(false) {
            attrs.push("enabled=false".to_owned());
        }
        let shown: Vec<String> = node
            .actions
            .iter()
            .filter(|a| !UNLISTED_ACTIONS.contains(&a.as_str()))
            .map(|a| a.strip_prefix("AX").unwrap_or(a).to_lowercase())
            .collect();
        if !shown.is_empty() {
            attrs.push(format!("actions=[{}]", shown.join(",")));
        }
        if !node.custom_actions.is_empty() {
            let action_str = node
                .custom_actions
                .iter()
                .map(|action| serde_json::to_string(&action.name).expect("string serialization"))
                .collect::<Vec<_>>()
                .join(",");
            attrs.push(format!("custom_actions=[{}]", action_str));
        }
        if !attrs.is_empty() {
            parts.push_str(" [");
            parts.push_str(&attrs.join(" "));
            parts.push(']');
        }
    }

    parts
}

thread_local! {
    static MENUS_COLLAPSED: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static SKIP_MENUBAR: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Shown on the menu bar row of a read whose menus were not walked.
pub(crate) const COLLAPSED_MENU_NOTE: &str =
    "(menus collapsed: run an item with invoke_menu path, or pass query to search menu items)";

/// Run `walk` with the menu bar's closed menus collapsed (or not) on this
/// thread. Only `get_window_state` collapses; every other walker keeps the
/// full menu tree.
pub fn with_menus_collapsed<T>(collapse: bool, walk: impl FnOnce() -> T) -> T {
    let previous = MENUS_COLLAPSED.with(|flag| flag.replace(collapse));
    let result = walk();
    MENUS_COLLAPSED.with(|flag| flag.set(previous));
    result
}

/// Run `walk` with `AXMenuBar` included or skipped completely on this thread.
pub fn with_menubar_included<T>(include_menubar: bool, walk: impl FnOnce() -> T) -> T {
    struct Reset(bool);
    impl Drop for Reset {
        fn drop(&mut self) {
            SKIP_MENUBAR.with(|flag| flag.set(self.0));
        }
    }
    let _reset = Reset(SKIP_MENUBAR.with(|flag| flag.replace(!include_menubar)));
    walk()
}

/// Actions every web-content element advertises. Listing them on each row
/// cost about a third of a web tree's text and told the caller nothing; the
/// structured `elements` still carry the full list.
const UNLISTED_ACTIONS: &[&str] = &["AXShowMenu", "AXScrollToVisible"];

/// Drop static-text leaf rows that only repeat text already shown on their
/// parent row (a web button "Save case" with a child text "Save case"). The
/// rows keep their element indices; only the rendering omits them, and a
/// `query` for the text still matches the parent. Only an addressable parent
/// (one with its own `[N]` index) stands in for the child: a named group kept
/// as a display row has no index, so its echoing text row stays the target.
fn prune_echo_text_rows(lines: &mut Vec<(usize, String)>) {
    let mut keep = vec![true; lines.len()];
    for i in 0..lines.len() {
        let (depth, line) = &lines[i];
        let Some(text) = echo_text_of(line) else {
            continue;
        };
        let is_leaf = lines.get(i + 1).is_none_or(|(next, _)| next <= depth);
        if !is_leaf || *depth == 0 {
            continue;
        }
        let parent = lines[..i].iter().rev().find(|(d, _)| *d + 1 == *depth);
        if parent.is_some_and(|(_, parent_line)| {
            parent_line.starts_with("- [") && quoted_text_contains(parent_line, text)
        }) {
            keep[i] = false;
        }
    }
    let mut index = 0;
    lines.retain(|_| {
        let kept = keep[index];
        index += 1;
        kept
    });
}

/// The text of a bare static-text row: `- [N] AXStaticText = "text"` with
/// nothing else on the row.
fn echo_text_of(line: &str) -> Option<&str> {
    let rest = line.strip_prefix("- ")?;
    let rest = match rest.strip_prefix('[') {
        Some(after) => after.split_once("] ")?.1,
        None => rest,
    };
    let text = rest.strip_prefix("AXStaticText = \"")?.strip_suffix('"')?;
    (!text.is_empty() && !text.contains('"')).then_some(text)
}

/// Whether one of the double-quoted strings on `line` contains `text`.
fn quoted_text_contains(line: &str, text: &str) -> bool {
    line.split('"')
        .skip(1)
        .step_by(2)
        .any(|quoted| quoted.contains(text))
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
    use std::cell::Cell;

    /// Issue #4039: an unresolved scope reports how many top-level AXWindows
    /// the SPI mapped to any CGWindowID, apart from how many there were.
    #[test]
    fn enumeration_counts_windows_and_mapped_windows_only() {
        let mut enumeration = AXEnumerationSummary {
            children_count: 3,
            windows_count: 2,
            union_count: 4,
            ..AXEnumerationSummary::default()
        };
        enumeration.count_windows(&[
            TopLevelCandidate::new("AXMenuBar", None),
            TopLevelCandidate::new("AXWindow", Some(11)),
            TopLevelCandidate::new("AXWindow", None),
            TopLevelCandidate::new("AXSheet", Some(12)),
        ]);
        assert_eq!(
            enumeration,
            AXEnumerationSummary {
                children_count: 3,
                windows_count: 2,
                union_count: 4,
                ax_window_count: 2,
                mapped_window_count: 1,
            }
        );
    }

    #[test]
    fn named_layout_groups_keep_their_row_and_unnamed_wrappers_collapse() {
        for role in ["AXGroup", "AXScrollArea"] {
            assert!(!collapse_layout_container(
                role,
                Some("Billing"),
                None,
                false
            ));
            assert!(!collapse_layout_container(
                role,
                None,
                Some("Profile"),
                false
            ));
            assert!(!collapse_layout_container(
                role,
                Some("  "),
                Some("Billing"),
                false
            ));
            // An unnamed group with its own value or help is content, not a
            // wrapper.
            assert!(!collapse_layout_container(role, None, None, true));
            assert!(collapse_layout_container(role, None, None, false));
            assert!(collapse_layout_container(
                role,
                Some(" "),
                Some("\n\t"),
                false
            ));
        }
        assert!(!collapse_layout_container("AXButton", None, None, false));
        assert!(!collapse_layout_container("AXWebArea", None, None, false));
        assert!(is_layout_container("AXGroup") && is_layout_container("AXScrollArea"));
        assert!(!is_layout_container("AXButton"));
    }

    #[test]
    fn a_kept_group_is_addressable_only_by_an_action_of_its_own() {
        let actions = |names: &[&str]| {
            super::super::actions::split(names.iter().map(|n| (*n).to_owned()).collect())
        };
        // Web and SwiftUI sections advertise only menu and scroll actions:
        // the group stays a display row, so an echoing text child keeps
        // its own index (#7780).
        for generic in [
            &["AXShowMenu", "AXScrollToVisible"][..],
            &["AXScrollUpByPage", "AXScrollDownByPage"][..],
            &[][..],
        ] {
            assert!(layout_group_actions("AXGroup", true, actions(generic)).is_empty());
            assert!(layout_group_actions("AXScrollArea", true, actions(generic)).is_empty());
        }
        let pressable = layout_group_actions("AXGroup", true, actions(&["AXPress", "AXShowMenu"]));
        assert_eq!(pressable.standard, ["AXPress", "AXShowMenu"]);
        let custom = layout_group_actions(
            "AXGroup",
            true,
            actions(&["AXShowMenu", "Name:Pin List\nTarget:0x0\nSelector:(null)"]),
        );
        assert_eq!(custom.standard, ["AXShowMenu"]);
        assert_eq!(custom.custom.len(), 1);
        // A group kept for its help or value has no name to show as a
        // display row, so it keeps its actions and its index.
        let help_only = layout_group_actions("AXGroup", false, actions(&["AXShowMenu"]));
        assert_eq!(help_only.standard, ["AXShowMenu"]);
        // Other roles keep every action they advertise.
        let menu_only = layout_group_actions("AXImage", true, actions(&["AXShowMenu"]));
        assert_eq!(menu_only.standard, ["AXShowMenu"]);
    }

    #[test]
    fn a_help_only_group_with_no_action_keeps_an_unindexed_row() {
        for role in ["AXGroup", "AXScrollArea"] {
            assert!(keeps_row(role, false, false, true));
            assert!(!keeps_row(role, false, false, false));
        }
        // Help alone does not keep a row for another role's empty node.
        assert!(!keeps_row("AXImage", false, false, true));
        assert!(keeps_row("AXWindow", false, false, false));

        let node = AXNode {
            element_index: None,
            role: "AXGroup".into(),
            title: None,
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: Some("grp-help-only".into()),
            help: Some("Swipe left to archive.".into()),
            actions: vec![],
            custom_actions: vec![],
            element_ptr: 0,
            depth: 1,
            parent_element_index: None,
            frame: None,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: None,
            selected: None,
            url: None,
            in_web_content: false,
        };
        assert_eq!(
            format_node_line(&node),
            "- AXGroup [help=\"Swipe left to archive.\"]"
        );
    }

    #[test]
    fn a_kept_named_group_spends_no_max_depth_budget() {
        // A button at walk depth 3 under a named group stays within
        // max_depth=3, as it did when the group collapsed.
        assert_eq!(child_walk_depth("AXGroup", 3), 3);
        assert_eq!(child_walk_depth("AXScrollArea", 3), 3);
        assert_eq!(child_walk_depth("AXWindow", 2), 3);
        assert_eq!(child_walk_depth("AXButton", 2), 3);
    }

    #[test]
    fn a_disabled_control_row_says_so() {
        let node = AXNode {
            element_index: Some(7),
            role: "AXCheckBox".into(),
            title: Some("Reset".into()),
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions: vec!["AXPress".into()],
            custom_actions: vec![],
            element_ptr: 0,
            depth: 2,
            parent_element_index: None,
            frame: None,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: Some(false),
            selected: None,
            url: None,
            in_web_content: false,
        };
        assert_eq!(
            format_node_line(&node),
            "- [7] AXCheckBox \"Reset\" [enabled=false actions=[press]]"
        );
    }

    #[test]
    fn a_custom_action_name_cannot_add_tree_rows() {
        let node = AXNode {
            element_index: Some(4),
            role: "AXCell".into(),
            title: None,
            value: None,
            description: None,
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions: vec!["AXPress".into()],
            custom_actions: crate::ax::actions::split(vec![
                "Name:Pin List\nTarget:0x0\nSelector:(null)".into(),
                "Name:Move Down\nTarget:0x0\nSelector:(null)".into(),
            ])
            .custom,
            element_ptr: 0,
            depth: 0,
            parent_element_index: None,
            frame: None,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: Some(true),
            selected: None,
            url: None,
            in_web_content: false,
        };
        let rendered = format_node_line(&node);
        assert_eq!(rendered.lines().count(), 1, "{rendered}");
        assert!(rendered.contains("actions=[press]"), "{rendered}");
        assert!(
            rendered.contains("custom_actions=[\"Pin List\",\"Move Down\"]"),
            "{rendered}"
        );
        assert!(!rendered.contains("Selector"), "{rendered}");
    }

    #[test]
    fn writable_value_controls_are_addressable_without_actions() {
        assert!(is_addressable(false, true));
        assert!(is_addressable(true, false));
        assert!(!is_addressable(false, false));

        for role in [
            "AXTextField",
            "AXTextArea",
            "AXComboBox",
            "AXSlider",
            "AXStepper",
            "AXCheckBox",
            "AXRadioButton",
        ] {
            assert!(role_supports_value_addressing(role), "{role}");
        }
        for role in ["AXStaticText", "AXImage", "AXWindow", "AXGroup"] {
            assert!(!role_supports_value_addressing(role), "{role}");
        }
    }

    #[test]
    fn control_state_reads_are_gated_by_actionability() {
        let reads = Cell::new(0);
        let display_only = read_control_state_if_actionable(false, || {
            reads.set(reads.get() + 1);
            ControlState {
                enabled: Some(true),
                ..ControlState::default()
            }
        });
        assert_eq!(reads.get(), 0, "display-only nodes must not read state");
        assert_eq!(display_only.enabled, None);

        let actionable = read_control_state_if_actionable(true, || {
            reads.set(reads.get() + 1);
            ControlState {
                enabled: Some(true),
                ..ControlState::default()
            }
        });
        assert_eq!(reads.get(), 1, "actionable nodes must read state once");
        assert_eq!(actionable.enabled, Some(true));
    }

    fn identity_reads(is_actionable: bool, value_is_empty: bool) -> (Vec<NodeAttr>, IdentityAttrs) {
        let mut reads = Vec::new();
        let identity = read_identity_attrs(is_actionable, value_is_empty, |attr| {
            reads.push(attr);
            Some(format!("raw {}", attr.name()))
        });
        (reads, identity)
    }

    #[test]
    fn display_only_nodes_skip_identity_reads_unless_placeholder_is_the_value() {
        let (reads, identity) = identity_reads(false, false);
        assert!(reads.is_empty(), "display row with a value read {reads:?}");
        assert_eq!(identity, IdentityAttrs::default());

        let (reads, identity) = identity_reads(false, true);
        assert_eq!(reads, [NodeAttr::PlaceholderValue]);
        assert_eq!(
            identity.placeholder.as_deref(),
            Some("raw AXPlaceholderValue")
        );
        assert_eq!(identity.subrole, None);
    }

    #[test]
    fn an_unnamed_control_takes_its_title_element_text() {
        let label = || Some(" Launch at login ".to_owned());
        assert_eq!(
            title_or_title_element(None, None, label).as_deref(),
            Some("Launch at login")
        );
        assert_eq!(
            title_or_title_element(Some(" "), Some(""), label).as_deref(),
            Some("Launch at login")
        );
        assert_eq!(title_or_title_element(None, None, || None), None);
        assert_eq!(
            title_or_title_element(None, None, || Some("  ".into())),
            None
        );
    }

    #[test]
    fn a_named_control_never_reads_its_title_element() {
        let unread = || -> Option<String> { panic!("AXTitleUIElement read for a named control") };
        assert_eq!(
            title_or_title_element(Some("Save"), None, unread).as_deref(),
            Some("Save")
        );
        assert_eq!(title_or_title_element(None, Some("2"), unread), None);
    }

    #[test]
    fn actionable_nodes_read_placeholder_and_subrole_once() {
        for value_is_empty in [false, true] {
            let (reads, identity) = identity_reads(true, value_is_empty);
            assert_eq!(reads, [NodeAttr::PlaceholderValue, NodeAttr::Subrole]);
            assert_eq!(
                identity.placeholder.as_deref(),
                Some("raw AXPlaceholderValue")
            );
            assert_eq!(identity.subrole.as_deref(), Some("raw AXSubrole"));
        }
    }

    #[test]
    fn link_url_is_read_only_for_links() {
        assert!(role_exposes_link_url("AXLink"));
        for role in [
            "AXWebArea",
            "AXButton",
            "AXStaticText",
            "AXImage",
            "AXTextField",
        ] {
            assert!(!role_exposes_link_url(role), "{role}");
        }
    }
}

#[cfg(test)]
mod lean_row_tests {
    use super::{echo_text_of, prune_echo_text_rows};

    fn rows(lines: &[(usize, &str)]) -> Vec<(usize, String)> {
        lines.iter().map(|(d, l)| (*d, l.to_string())).collect()
    }

    #[test]
    fn echo_text_rows_under_a_labelled_parent_are_dropped() {
        let mut lines = rows(&[
            (0, "- [0] AXWindow \"Mail\" [actions=[raise]]"),
            (
                1,
                "- [8] AXButton \"Atrium plant service CM-199\" [actions=[press]]",
            ),
            (2, "- [9] AXStaticText = \"Atrium plant service\""),
            (2, "- [10] AXStaticText = \"CM-199\""),
            (1, "- [11] AXHeading \"Messages\""),
            (2, "- [12] AXStaticText = \"Inbox\""),
            (1, "- [13] AXStaticText = \"Mail\""),
        ]);
        prune_echo_text_rows(&mut lines);
        let kept: Vec<&str> = lines.iter().map(|(_, l)| l.as_str()).collect();
        assert_eq!(
            kept,
            [
                "- [0] AXWindow \"Mail\" [actions=[raise]]",
                "- [8] AXButton \"Atrium plant service CM-199\" [actions=[press]]",
                "- [11] AXHeading \"Messages\"",
                "- [12] AXStaticText = \"Inbox\"",
            ]
        );
    }

    #[test]
    fn echo_text_under_an_unindexed_group_is_kept_as_the_target() {
        // A named group is a display row with no element_index, so the text
        // row repeating its name is the only addressable carrier (a web
        // scroll region labelled by its own text).
        let mut lines = rows(&[
            (0, "- [0] AXWindow \"Harness\" [actions=[raise]]"),
            (1, "- AXGroup \"scroll-tall\""),
            (2, "- [33] AXStaticText = \"top marker\""),
            (2, "- [34] AXStaticText = \"scroll-tall\""),
            (2, "- [35] AXStaticText = \"line 02\""),
        ]);
        prune_echo_text_rows(&mut lines);
        assert_eq!(lines.len(), 5);
    }

    #[test]
    fn menu_collapsing_is_scoped_to_the_wrapped_walk() {
        use super::{with_menus_collapsed, MENUS_COLLAPSED};
        assert!(!MENUS_COLLAPSED.with(std::cell::Cell::get));
        let inside = with_menus_collapsed(true, || {
            let nested = with_menus_collapsed(false, || MENUS_COLLAPSED.with(std::cell::Cell::get));
            (MENUS_COLLAPSED.with(std::cell::Cell::get), nested)
        });
        assert_eq!(inside, (true, false));
        assert!(!MENUS_COLLAPSED.with(std::cell::Cell::get));
    }

    #[test]
    fn rows_with_children_or_other_fields_are_kept() {
        let mut lines = rows(&[
            (0, "- [1] AXLink \"Docs\""),
            (1, "- [2] AXStaticText = \"Docs\" [actions=[press]]"),
            (1, "- [3] AXStaticText = \"Docs\""),
            (2, "- [4] AXStaticText = \"child\""),
        ]);
        prune_echo_text_rows(&mut lines);
        assert_eq!(lines.len(), 4);
        assert_eq!(echo_text_of("- AXStaticText = \"x\""), Some("x"));
        assert_eq!(echo_text_of("- [2] AXStaticText = \"\""), None);
    }
}
