// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AX tree walker: produces the treeMarkdown string and element cache.
//!
//! Format (matching libs/cua-driver exactly):
//!   `INDENT- [N] AXRole "Title" [value="..." actions=[...]]`
//!   `INDENT- AXStaticText = "value"`  (non-indexed)
//!
//! Rules (from cua-driver reference):
//! - An element is addressable (gets an index) when it has ≥1 action name,
//!   exposes a writable AXValue control surface, or is a native (non-web)
//!   `AXLink` with a usable on-screen frame.
//! - Non-actionable leaf nodes with a value are rendered as `AXRole = "value"`.
//! - AXStaticText with no title/value is omitted.
//! - Tree is walked depth-first; element_index is assigned in DFS order.

use super::batch::{copy_string_attrs, NodeAttr, NodeAttributes};
use super::bindings::*;
use super::launch::{is_still_launching, LaunchStep, LaunchWait};
use super::list_rows::{merge_rows, DeferredRow, DeferredRows};
use super::menu_reads::{children_read_for, is_native_menu_subtree_root, may_read_children};
pub(crate) use super::responsiveness::AX_MESSAGING_TIMEOUT_SECONDS;
use super::snapshot::RetainedElement;
use super::window_scope::{decide_window_scope, ScopeDecision, TopLevelCandidate, WindowScope};
use core_foundation::base::{CFEqual, CFRelease, CFRetain, CFTypeRef};
use cua_driver_core::accessibility::walk::{anonymous_wrapper, child_depths, SiblingShares, Walk};
use cua_driver_core::accessibility::{Frame, Node};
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
    /// Raw AXPlaceholderValue, the hint an empty field shows. Never the
    /// value; shown as `placeholder="..."` in the bracketed metadata while
    /// the field is empty.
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
    /// so children share the parent's depth; named ones, and unnamed ones
    /// with a custom action, keep their own row.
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
    /// AXURL: a link's navigation target, or a web area's document URL. Read
    /// only for actionable `AXLink` and `AXWebArea` nodes; `None` everywhere
    /// else.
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

/// Roles whose `AXURL` is worth surfacing: a link's navigation target, and a
/// web area's document URL. A window's AX tree shows only its selected tab, so
/// the document URL lets a caller holding a tab binding check that the tree it
/// read is that tab's page.
fn role_exposes_link_url(role: &str) -> bool {
    role == "AXLink" || role == "AXWebArea"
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
/// public `elements` array, so they read AXPlaceholderValue only as the hint
/// of an empty field and skip AXSubrole.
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

/// Read a label's AXValue (static text) or AXTitle and release it.
///
/// # Safety
/// `label` must be a retained AXTitleUIElement.
pub(crate) unsafe fn title_element_text(
    label: AXUIElementRef,
    timeout_seconds: f32,
) -> Option<String> {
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

/// Whether `AXEnabled` should be read and published for an addressable node.
///
/// Native (non-web) inline SwiftUI `AXLink` nodes without advertised actions
/// report `AXEnabled=false` even though clicking them opens the link, so
/// enablement is skipped for them. Inside web content (`AXWebArea`), the
/// exemption does not apply so disabled ARIA links never lose `AXEnabled`.
fn should_read_enabled(actions_present: bool, value_settable: bool, in_web_content: bool) -> bool {
    actions_present || value_settable || in_web_content
}

/// Whether a screen rect is at least 1×1 pt with finite coordinates and a
/// finite center point suitable for coordinate-click dispatch.
fn has_clickable_frame(frame: Option<[f64; 4]>) -> bool {
    frame
        .and_then(|[x, y, w, h]| finite_screen_rect(x, y, w, h))
        .and_then(finite_screen_center)
        .is_some()
}

fn is_addressable(
    role: &str,
    actions_present: bool,
    actions_confirmed_empty: bool,
    value_settable: bool,
    in_web_content: bool,
    read_frame: impl FnOnce() -> Option<[f64; 4]>,
) -> bool {
    if actions_present || value_settable {
        return true;
    }
    !in_web_content
        && super::actions::is_actionless_link(role, actions_confirmed_empty)
        && has_clickable_frame(read_frame())
}

/// The hint an empty field shows: AXPlaceholderValue, trimmed, only while
/// the field has no value. It is never the value itself, so an empty field
/// reads as empty, not as its placeholder (#3786).
pub(crate) fn shown_placeholder(node: &AXNode) -> Option<&str> {
    if node.value.as_deref().is_some_and(|v| !v.trim().is_empty()) {
        return None;
    }
    node.placeholder
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
}

impl AXNode {
    fn text_row(&self) -> Node<'_> {
        Node {
            index: self.element_index,
            role: &self.role,
            depth: self.depth,
            parent: self.parent_element_index,
            in_web_content: self.in_web_content,
            automation_id: self.identifier.as_deref(),
            enabled: self.enabled,
            value: self.value.as_deref(),
            description: self.description.as_deref(),
            placeholder: shown_placeholder(self),
            actions: &self.actions,
            custom_actions: &self.custom_actions,
            ..Default::default()
        }
    }

    pub(crate) fn row(&self) -> Node<'_> {
        fn text(value: &Option<String>) -> Option<&str> {
            value.as_deref().map(str::trim).filter(|s| !s.is_empty())
        }
        // Keep a string label separate from numeric/boolean AXValue state.
        let value = self.value.as_deref();
        let label = self
            .title
            .as_deref()
            .or(self.description.as_deref())
            .or(value)
            .or_else(|| self.element_index.and_then(|_| shown_placeholder(self)))
            .or(self.identifier.as_deref());
        let selected = self.selected.or_else(|| {
            let state = self.value_state.as_deref()?;
            let role = self.role.to_ascii_lowercase();
            if !role.contains("checkbox") && !role.contains("radiobutton") {
                return None;
            }
            match state {
                "1" | "true" | "on" => Some(true),
                "0" | "false" | "off" => Some(false),
                _ => None,
            }
        });
        Node {
            label,
            title: text(&self.title),
            description: text(&self.description),
            placeholder: text(&self.placeholder),
            subrole: text(&self.subrole),
            value: self.value_state.as_deref().or(value),
            value_description: self.value_description.as_deref(),
            range: self.min_value.zip(self.max_value),
            selected,
            url: self.url.as_deref(),
            frame: self.frame.map(Frame::Points),
            ..self.text_row()
        }
    }
}

pub struct TreeWalkResult {
    pub tree_markdown: String,
    pub nodes: Vec<AXNode>,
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
    /// Elapsed milliseconds spent waiting for a launching application to
    /// answer accessibility (`0` when resolved without waiting on launch).
    pub launch_wait_ms: u64,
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
        true,
    )
}

pub(crate) fn walk_native_chrome_bounded(
    pid: i32,
    window_id: u32,
    max_elements: usize,
) -> TreeWalkResult {
    walk_tree_with_web_content(
        pid,
        Some((
            window_id,
            crate::windows::resolve_window_owner(pid, window_id),
        )),
        None,
        DEFAULT_MAX_DEPTH,
        WalkBudget::nodes_only(max_elements),
        false,
        true,
    )
}

/// [`walk_tree_bounded`] under a caller's [`WalkBudget`]: the walk also stops
/// when the budget's `timeout_ms` runs out, returning the partial tree. Each
/// AX call is bounded by the per-element messaging timeout, so the walk
/// overruns the deadline by at most one attribute read.
///
/// Rows a native list has scrolled out of view are read last, or, without
/// `read_hidden_rows`, not at all: the walk then counts them in
/// [`WalkOutcome::rows_not_read`] (see [`super::list_rows`]).
pub fn walk_tree_budgeted(
    pid: i32,
    window_id: Option<u32>,
    query: Option<&str>,
    max_depth: usize,
    budget: WalkBudget,
    read_hidden_rows: bool,
) -> TreeWalkResult {
    let window = window_id.map(|id| (id, crate::windows::resolve_window_owner(pid, id)));
    walk_tree_with_web_content(
        pid,
        window,
        query,
        max_depth,
        budget,
        true,
        read_hidden_rows,
    )
}

pub(crate) fn walk_tree_with_web_content(
    pid: i32,
    window: Option<(u32, crate::windows::WindowOwner)>,
    query: Option<&str>,
    max_depth: usize,
    mut budget: WalkBudget,
    include_web_content: bool,
    read_hidden_rows: bool,
) -> TreeWalkResult {
    let (window_id, mut first_owner) = window.unzip();
    super::responsiveness::install_default_messaging_timeout();

    let mut tree;
    let mut deferred = DeferredRows::new(read_hidden_rows);
    let mut window_scope: Option<WindowScope> = None;
    let mut ax_enumeration: Option<AXEnumerationSummary> = None;
    let launch_wait_ms;

    unsafe {
        let app_elem = AXUIElementCreateApplication(pid);
        if app_elem.is_null() {
            return TreeWalkResult {
                tree_markdown: String::new(),
                nodes: Vec::new(),
                truncated: false,
                depth_truncated: false,
                walk: budget.outcome(),
                window_scope: window_id.map(|_| WindowScope::AxUnresolved {
                    ax_window_count: 0,
                    ax_windows_error: None,
                }),
                ax_enumeration: None,
                launch_wait_ms: 0,
            };
        }
        set_messaging_timeout(app_elem);

        // A window-scoped walk of an app that is still launching waits, within
        // the caller's budget, for the app to answer AX (see `super::launch`).
        let mut launch_wait = LaunchWait::new(budget.time_limit());
        let launch_wait_started = Instant::now();
        let mut waited_for_launch = false;
        let (top_level, walk_these) = loop {
            // When a specific window is requested, validate WindowServer
            // existence and PID ownership BEFORE any AX IPC. A stale or
            // foreign window_id fails fast here without waiting 2s on a
            // frozen app's Electron enablement or AXWindows fetch (#9253).
            if let Some(wid) = window_id {
                use super::window_scope::scope_from_owner;
                // The caller already checked this id before starting capture.
                // Only an actual launch retry needs fresh ownership evidence.
                let owner = first_owner
                    .take()
                    .unwrap_or_else(|| crate::windows::resolve_window_owner(pid, wid));
                if let Some(scope) = scope_from_owner(&owner) {
                    CFRelease(app_elem as CFTypeRef);
                    return TreeWalkResult {
                        tree_markdown: String::new(),
                        nodes: Vec::new(),
                        truncated: false,
                        depth_truncated: false,
                        walk: budget.outcome(),
                        window_scope: Some(scope),
                        ax_enumeration: None,
                        launch_wait_ms: if waited_for_launch {
                            launch_wait_started.elapsed().as_millis() as u64
                        } else {
                            0
                        },
                    };
                }
            }

            // Record attempt start before Chromium enablement for
            // launch_wait.step, so the attempt timestamp includes the
            // enablement settle time.
            let attempt_started = Instant::now();

            // Chromium/Electron apps (Arc, VS Code, Electron shells) ship their
            // web-content AX tree OFF and only build it once an assistive client
            // asks for it. Without this, the first walk of such an app returns an
            // empty/title-bar-only tree (#1616). Flip the enablement attribute,
            // then — only when the flip actually took and only the first time we
            // see this process lifetime — let the asynchronously-built tree settle
            // before we read it. Native Cocoa apps reject the attribute, so they
            // pay no settle cost. This relies on the MAX_ELEMENTS node cap to keep
            // the now-materialized (potentially large) tree bounded. An app that
            // has not started answering AX rejects the flip without caching the
            // refusal, so each launch-wait attempt asks again.
            super::enablement::ensure_chromium_ax_enabled(pid, app_elem);

            let (mut top_level, ax_windows_error, ax_windows_elapsed, mut enumeration) =
                copy_top_level(app_elem, pid, window_id);

            // Scope: keep non-window children (menu bar) + the target window —
            // but ONLY once the target window has actually been identified. When
            // nothing claims the requested id, `decide_window_scope` reports why
            // and walks nothing; it must never fall back to "everything that isn't
            // a window", which is how issue #2237 returned menu bars as panels.
            let Some(wid) = window_id else {
                // window_id == None: check whether the app is frozen. When
                // copy_top_level returned an AXWindows error that waited out
                // the messaging timeout, the app's main thread is blocked.
                if ax_windows_error.is_some_and(|e| {
                    super::responsiveness::waited_out_timeout(e, ax_windows_elapsed)
                }) && !is_still_launching(pid)
                {
                    release_all(top_level);
                    CFRelease(app_elem as CFTypeRef);
                    budget.stop_for_app_unresponsive();
                    let walk = budget.outcome();
                    return TreeWalkResult {
                        tree_markdown: walk.note().unwrap_or_default(),
                        nodes: Vec::new(),
                        truncated: walk.truncated(),
                        depth_truncated: false,
                        walk,
                        window_scope: None,
                        ax_enumeration: None,
                        launch_wait_ms: 0,
                    };
                }
                let walk = top_level.clone();
                break (top_level, walk);
            };
            let decision =
                scope_top_level(&mut top_level, pid, wid, ax_windows_error, &mut enumeration);
            if matches!(decision.scope, WindowScope::AxUnresolved { .. }) {
                match launch_wait.step(attempt_started, Instant::now(), || is_still_launching(pid))
                {
                    LaunchStep::Retry(pause) => {
                        waited_for_launch = true;
                        release_all(top_level);
                        std::thread::sleep(pause);
                        continue;
                    }
                    // Still unresolved because the app never finished
                    // launching: say so instead of blaming the window scope.
                    LaunchStep::TimedOut => {
                        waited_for_launch = true;
                        budget.stop_for_app_lookup_timeout();
                    }
                    LaunchStep::Proceed => {
                        // The app is past its launch. Classify app_unresponsive
                        // from the real AXWindows fetch: if the fetch returned
                        // kAXErrorCannotComplete after most of the messaging
                        // timeout, the app's main thread is blocked. This
                        // replaces the former upfront `app_unresponsive` probe,
                        // avoiding a redundant AX IPC round-trip on every
                        // healthy snapshot (#9253). WindowServer checks
                        // (window_id_not_found, owner_pid_mismatch) are handled
                        // by the upfront pre-check and take precedence.
                        if ax_windows_error.is_some_and(|e| {
                            super::responsiveness::waited_out_timeout(e, ax_windows_elapsed)
                        }) {
                            release_all(top_level);
                            CFRelease(app_elem as CFTypeRef);
                            budget.stop_for_app_unresponsive();
                            let walk = budget.outcome();
                            return TreeWalkResult {
                                tree_markdown: walk.note().unwrap_or_default(),
                                nodes: Vec::new(),
                                truncated: walk.truncated(),
                                depth_truncated: false,
                                walk,
                                window_scope: Some(WindowScope::AxUnresolved {
                                    ax_window_count: 0,
                                    ax_windows_error: Some(kAXErrorCannotComplete),
                                }),
                                ax_enumeration: None,
                                launch_wait_ms: if waited_for_launch {
                                    launch_wait_started.elapsed().as_millis() as u64
                                } else {
                                    0
                                },
                            };
                        }
                    }
                }
            }
            let walk = decision
                .walk
                .iter()
                .map(|&index| top_level[index])
                .collect();
            ax_enumeration =
                matches!(decision.scope, WindowScope::AxUnresolved { .. }).then_some(enumeration);
            window_scope = Some(decision.scope);
            break (top_level, walk);
        };
        launch_wait_ms = if waited_for_launch {
            launch_wait_started.elapsed().as_millis() as u64
        } else {
            0
        };

        // A hidden or covered Chromium window holds back the page changes of
        // the last action until it is asked something; ask first so the walk
        // reads the page as it is now.
        if include_web_content && super::enablement::chromium_web_process(pid) {
            for &child in walk_these.iter().take(MAX_WEB_FLUSH_WINDOWS) {
                if copy_string_attr(child, "AXRole").as_deref() == Some("AXWindow") {
                    super::enablement::flush_pending_web_updates(pid, child);
                }
            }
        }

        // A query read spends `max_elements` on matching rows only, so a
        // match past a long run of other rows is still reached within
        // `timeout_ms` (#6270).
        if let Some(q) = query {
            budget.count_matches(q);
        }

        tree = Walk::new(&mut budget, max_depth).prune_echoes();
        let shares = SiblingShares::reserve(tree.budget, false, walk_these.len());
        for (position, child) in walk_these.into_iter().enumerate() {
            tree.budget.release(shares.of(position));
            walk_element(
                child,
                0,
                0,
                None,
                false,
                false,
                &mut tree,
                include_web_content,
                &mut deferred,
            );
        }

        // The rest of the window is read; now the list rows left for later.
        let main = tree.place(0);
        let mut late = Vec::new();
        for row in deferred.take() {
            let at = (row.place.nodes, row.place.lines);
            tree.resume(row.place);
            walk_element(
                row.element.as_ptr() as AXUIElementRef,
                row.depth,
                row.walk_depth,
                row.parent_index,
                false,
                false,
                &mut tree,
                include_web_content,
                &mut deferred,
            );
            let end = tree.place(0);
            late.push((at, (end.nodes, end.lines)));
        }
        merge_rows(
            &mut tree.lines,
            &mut tree.nodes,
            (main.nodes, main.lines),
            &late,
        );
        tree.budget.rows_not_read(deferred.not_read);

        // Release all top-level elements (copy_children / copy_ax_windows both retain).
        release_all(top_level);

        CFRelease(app_elem as CFTypeRef);
    }

    let mut tree_markdown = tree.render(query);
    let walk = tree.budget.outcome();

    if let Some(note) = walk.note() {
        tree_markdown.push('\n');
        tree_markdown.push_str(&note);
    }

    TreeWalkResult {
        tree_markdown,
        nodes: tree.nodes,
        truncated: walk.truncated(),
        depth_truncated: tree.depth_truncated,
        walk,
        window_scope,
        ax_enumeration,
        launch_wait_ms,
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
) -> (
    Vec<AXUIElementRef>,
    Option<AXError>,
    std::time::Duration,
    AXEnumerationSummary,
) {
    // Time copy_children separately: if it already waited out the timeout
    // the app is frozen, and calling copy_ax_windows would just block for
    // another 2s.
    let children_started = Instant::now();
    let (mut top_level, children_error) = match copy_children_checked(app_elem) {
        Ok(children) => (children, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let children_elapsed = children_started.elapsed();
    let children_count = top_level.len();

    if children_error
        .is_some_and(|e| super::responsiveness::waited_out_timeout(e, children_elapsed))
    {
        let enumeration = AXEnumerationSummary {
            children_count,
            ..AXEnumerationSummary::default()
        };
        return (top_level, children_error, children_elapsed, enumeration);
    }

    // Time ax_windows strictly around the AXWindows copy so
    // copy_children time does not inflate the unresponsive check.
    let ax_windows_started = Instant::now();
    // A requested window on another Space is absent from AXWindows; the
    // `_including` variant recovers it by exact CGWindowID. Both branches
    // preserve the AX error so the caller can detect app_unresponsive.
    let (from_windows, ax_windows_error) = match window_id {
        Some(wid) => copy_ax_windows_including_or_error(app_elem, pid, wid),
        None => match copy_ax_windows_or_error(app_elem) {
            Ok(windows) => (windows, None),
            Err(error) => (Vec::new(), Some(error)),
        },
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
    let ax_windows_elapsed = ax_windows_started.elapsed();
    (top_level, ax_windows_error, ax_windows_elapsed, enumeration)
}

/// Decide which of `top_level` a walk scoped to `wid` covers.
///
/// A sheet's own id is never a top-level window: the sheet hangs off the
/// window it is attached to. When no window claims `wid`, the matching
/// attached sheet is appended to `top_level`, so the walk covers that sheet
/// and not the parent window's own controls.
unsafe fn scope_top_level(
    top_level: &mut Vec<AXUIElementRef>,
    pid: i32,
    wid: u32,
    ax_windows_error: Option<AXError>,
    enumeration: &mut AXEnumerationSummary,
) -> ScopeDecision {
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
    decide_window_scope(&candidates, wid, ax_windows_error, || {
        crate::windows::resolve_window_owner(pid, wid)
    })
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
/// actions (a SwiftUI row's press or custom actions) stay addressable. An
/// unnamed one keeps its row too when it advertises an app's custom action,
/// so that action stays reachable by name or envelope (#7714).
/// Standard actions (press, show menu, scroll) still collapse (#6270).
fn collapse_layout_container(
    role: &str,
    title: Option<&str>,
    description: Option<&str>,
    has_value_or_help: bool,
    has_custom_action: impl FnOnce() -> bool,
) -> bool {
    anonymous_wrapper(
        is_layout_container(role) && !has_value_or_help,
        [title, description],
        has_custom_action,
    )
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
    child_depths(0, walk_depth, is_layout_container(role)).1
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_element(
    element: AXUIElementRef,
    depth: usize,
    walk_depth: usize,
    parent_index: Option<usize>,
    in_native_menu: bool,
    in_web_content: bool,
    tree: &mut Walk<'_, AXNode>,
    include_web_content: bool,
    deferred: &mut DeferredRows,
) {
    if !tree.enter(depth, walk_depth) {
        return;
    }

    set_messaging_timeout(element);

    // Under a native menu subtree the children are deferred until
    // `may_read_children` decides the menu is open.
    let started = Instant::now();
    let attrs = NodeAttributes::read(element, children_read_for(in_native_menu));
    if let Some(error) = attrs.unanswered_error() {
        if super::responsiveness::waited_out_timeout(error, started.elapsed()) {
            tree.budget.stop_for_app_unresponsive();
            return;
        }
    }
    let role = attrs
        .string(NodeAttr::Role)
        .unwrap_or_else(|| "AXUnknown".into());

    // A Single fallback whose circuit breaker tripped means the app stopped
    // answering individual attribute reads. Stop the walk for the same reason
    // as an Unanswered batch, so WalkBudget reports AppUnresponsive instead
    // of letting siblings pay 2s each until plain Timeout.
    if attrs.timed_out() {
        tree.budget.stop_for_app_unresponsive();
        return;
    }

    // Compute in_web_content BEFORE the menu-read decision: ARIA
    // `role="menuitem"` maps to AXMenuItem but is NOT a native AppKit menu,
    // so its children must always be read inside web content.
    let in_web_content = in_web_content || is_web_content_role(&role);
    if in_web_content && !include_web_content {
        return;
    }

    // Sticky: once inside a native menu subtree (outside web content),
    // all descendants use Deferred so intermediate wrappers (AXGroup,
    // AXScrollArea) cannot trigger batched AXChildren reads.
    let in_native_menu = !in_web_content && (in_native_menu || is_native_menu_subtree_root(&role));

    let node = read_row(
        element,
        &attrs,
        &role,
        depth,
        parent_index,
        in_web_content,
        tree.indexed,
    );

    // Use the row's own selection and frame for menu gating. Even a
    // collapsed menu must be known open before we ask for its children.
    let reads_children = !in_native_menu
        || may_read_children(
            &role,
            if matches!(role.as_str(), "AXMenuBarItem" | "AXMenuItem") {
                node.as_ref()
                    .filter(|n| n.element_index.is_some())
                    .map_or_else(|| attrs.bool(NodeAttr::Selected), |n| n.selected)
            } else {
                None
            },
            role == "AXMenu"
                && node
                    .as_ref()
                    .map_or_else(|| attrs.screen_rect().is_some(), |n| n.frame.is_some()),
        );
    let mut next_parent = parent_index;
    let mut child_depth = depth;
    if let Some(node) = node {
        next_parent = node.element_index.or(parent_index);
        child_depth += 1;
        let mut line = format_node_line(&node);
        if role == "AXMenuBar" {
            line.push(' ');
            line.push_str(COLLAPSED_MENU_NOTE);
        }
        let index = node.element_index;
        tree.push(node, depth, index, Some(line));
    } else if !is_layout_container(&role) {
        child_depth += 1;
    }

    if attrs.timed_out() {
        tree.budget.stop_for_app_unresponsive();
        return;
    }
    let (children, children_timed_out) = if reads_children {
        attrs.children_of(element)
    } else {
        (Vec::new(), false)
    };
    if children_timed_out {
        tree.budget.stop_for_app_unresponsive();
    }
    drop(attrs);
    let walk_depth = child_walk_depth(&role, walk_depth);
    // Web engines build every row up front, so only native lists defer. A row
    // past `max_depth` is omitted for its depth, not for being hidden.
    let plan = if in_web_content || in_native_menu || walk_depth > tree.max_depth {
        None
    } else {
        deferred.plan(element, &role, &children)
    };
    let shares = SiblingShares::reserve(tree.budget, in_web_content, children.len());
    for (position, child) in children.into_iter().enumerate() {
        tree.budget.release(shares.of(position));
        let read_now = plan.as_ref().is_none_or(|plan| {
            deferred.read_now(plan[position], || DeferredRow {
                element: RetainedElement::retain(child as usize),
                depth: child_depth,
                walk_depth,
                place: tree.place(child_depth),
                parent_index: next_parent,
            })
        });
        if read_now {
            walk_element(
                child,
                child_depth,
                walk_depth,
                next_parent,
                in_native_menu,
                in_web_content,
                tree,
                include_web_content,
                deferred,
            );
        }
        CFRelease(child as CFTypeRef);
    }
}

/// Decide whether this element has its own row. Child admission and
/// sibling budgets are the same for kept rows and collapsed wrappers.
unsafe fn read_row(
    element: AXUIElementRef,
    attrs: &NodeAttributes,
    role: &str,
    depth: usize,
    parent_index: Option<usize>,
    in_web_content: bool,
    next_index: usize,
) -> Option<AXNode> {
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
    let help = attrs
        .string(NodeAttr::Help)
        .filter(|h| !h.trim().is_empty());

    if attrs.timed_out() {
        return None;
    }

    // AX action names have a separate API. Even an unnamed group can
    // advertise a custom action. Share this one result with the kept row.
    let raw_actions = copy_action_names_checked(element);
    let actions_confirmed_empty =
        super::actions::confirmed_empty(raw_actions.as_deref().map_err(|&error| error));
    let advertised = super::actions::split(raw_actions.unwrap_or_default());
    if collapse_layout_container(
        role,
        title.as_deref(),
        description.as_deref(),
        value.is_some() || help.is_some(),
        || !advertised.custom.is_empty(),
    ) {
        return None;
    }
    let named = !title.as_deref().unwrap_or("").trim().is_empty()
        || !description.as_deref().unwrap_or("").trim().is_empty();
    let advertised = layout_group_actions(role, named, advertised);
    // Some native controls expose no AX action names but do expose a writable
    // AXValue. Finder's transient inline-rename field is the important case:
    // rendering it without an element_index leaves an agent able to see the
    // field but unable to call set_value on it. Probe writability only for the
    // small family of value controls so arbitrary display nodes do not pay an
    // extra AX round trip.
    let value_settable = advertised.is_empty()
        && role_supports_value_addressing(role)
        && is_attribute_settable(element, "AXValue");
    let actions_present = !advertised.is_empty();
    let mut frame_cache: Option<Option<[f64; 4]>> = None;
    let is_actionable = is_addressable(
        role,
        actions_present,
        actions_confirmed_empty,
        value_settable,
        in_web_content,
        || *frame_cache.get_or_insert_with(|| attrs.screen_rect()),
    );
    // A disabled control is still indexed and published with `enabled: false`:
    // enablement is state the caller needs to read (a form's Save button, a
    // toolbar item in a window that is not key), not a reason to hide the row.
    // click, set_value and type_text re-read
    // AXEnabled before dispatch and refuse a disabled token target with
    // `element_disabled` (`tools::refuse_if_disabled`). Native (non-web)
    // actionless `AXLink` nodes skip this read so SwiftUI's `AXEnabled=false`
    // on clickable inline links is not published as disabled (#9254).
    let enabled =
        if is_actionable && should_read_enabled(actions_present, value_settable, in_web_content) {
            attrs.bool(NodeAttr::Enabled)
        } else {
            None
        };
    let title = if is_actionable {
        title_or_title_element(title.as_deref(), description.as_deref(), || {
            title_element_text(attrs.title_element()?, AX_MESSAGING_TIMEOUT_SECONDS)
        })
    } else {
        title
    };
    let identity = read_identity_attrs(is_actionable, value.is_none(), |attr| attrs.string(attr));
    // An empty field with a hint is still worth a row; the hint stays out of
    // `value` (#3786).
    let has_hint = value.is_none()
        && identity
            .placeholder
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty());

    let visible_title = title.as_deref().unwrap_or("").trim().to_owned();
    let visible_description = description.as_deref().unwrap_or("").trim().to_owned();
    let visible_value = value.as_deref().unwrap_or("").trim().to_owned();

    let has_content = !visible_title.is_empty()
        || !visible_description.is_empty()
        || !visible_value.is_empty()
        || has_hint;

    if !keeps_row(role, is_actionable, has_content, help.is_some()) {
        return None;
    }

    let element_ptr = element as usize;
    let frame = frame_cache.unwrap_or_else(|| attrs.screen_rect());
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
        url: if role_exposes_link_url(role) {
            attrs
                .url(NodeAttr::Url)
                .map(|v| v.trim().to_owned())
                .filter(|v| !v.is_empty())
        } else {
            None
        },
    });
    let element_index = is_actionable.then(|| {
        // Keep indexed elements alive after the walk releases its child refs.
        CFRetain(element as CFTypeRef);
        next_index
    });
    Some(AXNode {
        element_index,
        role: role.to_owned(),
        title: (!visible_title.is_empty()).then_some(visible_title),
        value: (!visible_value.is_empty()).then_some(visible_value),
        description: (!visible_description.is_empty()).then_some(visible_description),
        placeholder: identity.placeholder,
        subrole: identity.subrole,
        identifier: attrs.string(NodeAttr::Identifier),
        help,
        actions: advertised.standard,
        custom_actions: advertised.custom,
        element_ptr,
        depth,
        parent_element_index: parent_index,
        frame,
        value_state: control_state.value_state,
        value_description: control_state.value_description,
        min_value: control_state.min_value,
        max_value: control_state.max_value,
        enabled: control_state.enabled,
        selected: control_state.selected,
        url: control_state.url,
        in_web_content,
    })
}

pub(crate) fn is_web_content_role(role: &str) -> bool {
    let normalized = role
        .chars()
        .filter(|character| character.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect::<String>();
    normalized.contains("webarea") || normalized.contains("documentweb") || normalized == "document"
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
    node.text_row().markdown(
        cua_driver_contract::Platform::Macos,
        node.title.as_deref(),
        node.help.as_deref(),
    )
}

/// Shown on the menu bar row. A read lists the menu titles and the items of
/// an open menu only; the items of a closed menu are never read (see
/// `super::menu_reads`).
pub(crate) const COLLAPSED_MENU_NOTE: &str =
    "(menus collapsed: closed menus are not read; run an item with invoke_menu path, \
     which lists a level's items when a segment is not found)";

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
        // A container with content keeps its row without reading actions.
        let unread = || -> bool { panic!("read the actions of a container with content") };
        for role in ["AXGroup", "AXScrollArea"] {
            assert!(!collapse_layout_container(
                role,
                Some("Billing"),
                None,
                false,
                unread
            ));
            assert!(!collapse_layout_container(
                role,
                None,
                Some("Profile"),
                false,
                unread
            ));
            assert!(!collapse_layout_container(
                role,
                Some("  "),
                Some("Billing"),
                false,
                unread
            ));
            // An unnamed group with its own value or help is content, not a
            // wrapper.
            assert!(!collapse_layout_container(role, None, None, true, unread));
            assert!(collapse_layout_container(role, None, None, false, || false));
            assert!(collapse_layout_container(
                role,
                Some(" "),
                Some("\n\t"),
                false,
                || false
            ));
        }
        assert!(!collapse_layout_container(
            "AXButton", None, None, false, unread
        ));
        assert!(!collapse_layout_container(
            "AXWebArea",
            None,
            None,
            false,
            unread
        ));
        assert!(is_layout_container("AXGroup") && is_layout_container("AXScrollArea"));
        assert!(!is_layout_container("AXButton"));
    }

    #[test]
    fn an_unnamed_wrapper_with_a_custom_action_keeps_an_indexed_row() {
        let advertised = |names: &[&str]| {
            super::super::actions::split(names.iter().map(|n| (*n).to_owned()).collect())
        };
        let has_custom = |names: &[&str]| !advertised(names).custom.is_empty();
        let archive = "Name:Archive Row\nTarget:0x0\nSelector:(null)";
        for role in ["AXGroup", "AXScrollArea"] {
            // Standard actions alone leave a pure layout wrapper (#6270).
            for standard in [
                &[][..],
                &["AXPress", "AXShowMenu"][..],
                &["AXScrollToVisible", "AXScrollDownByPage"][..],
            ] {
                assert!(collapse_layout_container(role, None, None, false, || {
                    has_custom(standard)
                }));
            }
            // An app's custom action keeps the container (#7714).
            assert!(!collapse_layout_container(role, None, None, false, || {
                has_custom(&[archive])
            }));
            let kept = layout_group_actions(role, false, advertised(&["AXShowMenu", archive]));
            assert_eq!(kept.standard, ["AXShowMenu"]);
            assert_eq!(kept.custom.len(), 1);
            assert_eq!(kept.custom[0].name, "Archive Row");
            assert_eq!(kept.custom[0].raw, archive);
            assert!(keeps_row(
                role,
                is_addressable(
                    role,
                    !kept.is_empty(),
                    kept.is_empty(),
                    false,
                    false,
                    || { panic!("frame must not be probed when actions are present") }
                ),
                false,
                false
            ));
        }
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
        let unread = || -> Option<[f64; 4]> { panic!("frame must not be probed") };
        assert!(is_addressable(
            "AXTextField",
            false,
            true,
            true,
            false,
            unread
        ));
        assert!(is_addressable(
            "AXButton", true, false, false, false, unread
        ));
        assert!(!is_addressable(
            "AXButton", false, true, false, false, unread
        ));
        assert!(!is_addressable(
            "AXStaticText",
            false,
            true,
            false,
            false,
            unread
        ));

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
        for role in ["AXStaticText", "AXImage", "AXWindow", "AXGroup", "AXLink"] {
            assert!(!role_supports_value_addressing(role), "{role}");
        }
    }

    #[test]
    fn actionless_axlink_with_usable_frame_is_addressable_without_reading_enabled() {
        let valid_frame = Some([120.0, 240.0, 160.0, 16.0]);
        let secondary_display = Some([-1200.0, 80.0, 140.0, 16.0]);
        let unread = || -> Option<[f64; 4]> { panic!("frame must not be probed") };

        // Native inline SwiftUI AXLink: no actions, valid frame -> addressable, enabled skipped.
        assert!(is_addressable("AXLink", false, true, false, false, || {
            valid_frame
        }));
        assert!(is_addressable("AXLink", false, true, false, false, || {
            secondary_display
        }));
        assert!(!should_read_enabled(false, false, false));

        // Inside web content (AXWebArea), actionless AXLink stays unindexed (e.g.
        // aria-disabled="true" links) and never skips AXEnabled reads.
        assert!(!is_addressable("AXLink", false, true, false, true, unread));
        assert!(should_read_enabled(false, false, true));

        // AXLink with advertised actions stays addressable without reading frame,
        // and still reads AXEnabled so genuinely disabled links report enabled=false.
        assert!(is_addressable("AXLink", true, false, false, false, unread));
        assert!(is_addressable("AXLink", true, false, false, true, unread));
        assert!(should_read_enabled(true, false, false));
        assert!(should_read_enabled(true, false, true));
        assert!(should_read_enabled(false, true, false));

        // Unconfirmed action read (IPC timeout/failure) fails closed.
        assert!(!is_addressable(
            "AXLink", false, false, false, false, unread
        ));

        // Missing, zero-size, sub-point, non-finite, or overflowing frames stay unindexed.
        for bad in [
            None,
            Some([10.0, 20.0, 0.0, 16.0]),
            Some([10.0, 20.0, 100.0, 0.0]),
            Some([10.0, 20.0, 0.5, 16.0]),
            Some([10.0, 20.0, 100.0, 0.9]),
            Some([10.0, 20.0, -10.0, 16.0]),
            Some([f64::NAN, 20.0, 100.0, 16.0]),
            Some([f64::INFINITY, 20.0, 100.0, 16.0]),
            Some([f64::MAX, 0.0, f64::MAX, 10.0]),
        ] {
            assert!(!has_clickable_frame(bad), "expected unusable frame {bad:?}");
            assert!(!is_addressable("AXLink", false, true, false, false, || bad));
        }

        // Zero-size actionless link stays an unindexed display row when it has
        // visible text, and is dropped when it has no content.
        assert!(keeps_row("AXLink", false, true, false));
        assert!(!keeps_row("AXLink", false, false, false));

        // Indexed actionless AXLink omits enabled=false from tree markdown while
        // a disabled link with AXPress still renders it.
        let inline_link = AXNode {
            element_index: Some(2),
            role: "AXLink".into(),
            title: Some("Manage Hide My Email...".into()),
            value: None,
            description: Some("Opens Hide My Email".into()),
            placeholder: None,
            subrole: None,
            identifier: None,
            help: None,
            actions: vec![],
            custom_actions: vec![],
            element_ptr: 0,
            depth: 2,
            parent_element_index: None,
            frame: valid_frame,
            value_state: None,
            value_description: None,
            min_value: None,
            max_value: None,
            enabled: None,
            selected: None,
            url: Some("x-apple.systempreferences:com.apple.preferences.AppleIDPrefPane".into()),
            in_web_content: false,
        };
        assert_eq!(
            format_node_line(&inline_link),
            "- [2] AXLink \"Manage Hide My Email...\" (Opens Hide My Email)"
        );
        let disabled_link = AXNode {
            element_index: Some(3),
            actions: vec!["AXPress".into()],
            enabled: Some(false),
            description: None,
            title: Some("Unavailable".into()),
            ..inline_link
        };
        assert_eq!(
            format_node_line(&disabled_link),
            "- [3] AXLink \"Unavailable\" [enabled=false actions=[press]]"
        );
    }

    fn text_field(value: Option<&str>, placeholder: Option<&str>) -> AXNode {
        AXNode {
            element_index: Some(3),
            role: "AXTextField".into(),
            title: None,
            value: value.map(str::to_owned),
            description: None,
            placeholder: placeholder.map(str::to_owned),
            subrole: None,
            identifier: Some("txt-input".into()),
            help: None,
            actions: vec!["AXConfirm".into()],
            custom_actions: vec![],
            element_ptr: 0,
            depth: 1,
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
        }
    }

    #[test]
    fn an_empty_field_shows_its_placeholder_apart_from_the_value() {
        // #3786: the hint never stands in for the value, so an empty field
        // reads as empty instead of as its placeholder.
        for empty in [None, Some(""), Some(" "), Some("\n")] {
            let field = text_field(empty, Some(" Type here…\n"));
            assert_eq!(shown_placeholder(&field), Some("Type here…"), "{empty:?}");
        }
        assert_eq!(shown_placeholder(&text_field(None, Some("  "))), None);
        assert_eq!(
            shown_placeholder(&text_field(Some("hello"), Some("Type here…"))),
            None,
            "a filled field shows its value, not its hint"
        );
    }

    #[test]
    fn placeholder_renders_as_metadata_not_as_the_value() {
        assert_eq!(
            format_node_line(&text_field(None, Some("Type here…"))),
            "- [3] AXTextField [id=txt-input placeholder=\"Type here…\" actions=[confirm]]"
        );
        assert_eq!(
            format_node_line(&text_field(Some("hello"), Some("Type here…"))),
            "- [3] AXTextField = \"hello\" [id=txt-input actions=[confirm]]"
        );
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
    fn display_only_nodes_skip_identity_reads_unless_the_value_is_empty() {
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
    fn url_is_read_only_for_links_and_web_areas() {
        assert!(role_exposes_link_url("AXLink"));
        assert!(role_exposes_link_url("AXWebArea"));
        for role in ["AXButton", "AXStaticText", "AXImage", "AXTextField"] {
            assert!(!role_exposes_link_url(role), "{role}");
        }
    }
}
