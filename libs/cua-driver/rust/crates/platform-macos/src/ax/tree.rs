// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AX tree walker: produces the rows and the element cache.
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

use super::batch::{copy_string_attrs_within, NodeAttr, NodeAttributes};
use super::bindings::*;
use super::enablement::ChromiumEnablement;
use super::launch::{is_still_launching, LaunchStep, LaunchWait};
use super::menu_reads::{children_read_for, is_native_menu_subtree_root, may_read_children};
pub(crate) use super::responsiveness::AX_MESSAGING_TIMEOUT_SECONDS;
use super::responsiveness::{
    apply_messaging_timeout, clamped_timeout_seconds, classify_ipc_error, AxIpcStop,
    ElementTimeoutReset, MIN_AX_MESSAGING_TIMEOUT_SECONDS,
};
use super::window_scope::{decide_window_scope, ScopeDecision, TopLevelCandidate, WindowScope};
use cua_driver_contract::Platform;
use cua_driver_core::accessibility::walk::{anonymous_wrapper, child_depths, SiblingShares, Walk};
use cua_driver_core::accessibility::{Frame, Node, RowNote, TreeText};
use cua_driver_core::walk_budget::{WalkBudget, WalkOutcome};
use std::collections::HashMap;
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

/// Maximum nested `AXSheet` depth checked when matching a sheet's window id,
/// matching `super::exact_target::MAX_SHEET_NESTING`.
const MAX_SHEET_NESTING: usize = 8;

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
    /// The control itself; `None` only in tests.
    pub element: Option<Ax>,
    /// Depth in the rendered tree (matches the indent level used in its text). Unnamed AXScrollArea/AXGroup layout wrappers collapse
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
    /// (string-only) so the tree text and the has_content gate — both of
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

/// Keep the string owned by the AX read when it already has its final form.
pub(super) fn normalized_label(value: Option<String>) -> Option<String> {
    let value = value?;
    let text = value.trim();
    if text.is_empty() {
        None
    } else if text.len() == value.len() {
        Some(value)
    } else {
        Some(text.to_owned())
    }
}

/// AXTitle, or, for a control with neither AXTitle nor AXDescription, the
/// text of its AXTitleUIElement. A SwiftUI grouped `Form` names its toggles
/// only through that separate label (#6697), and VoiceOver reads it the same
/// way. Following it costs round trips only for unnamed controls.
pub(super) fn title_or_title_element(
    title: Option<String>,
    description: Option<&str>,
    title_element_text: impl FnOnce() -> Option<String>,
) -> Option<String> {
    if title.as_ref().is_some_and(|s| !s.trim().is_empty())
        || description.is_some_and(|s| !s.trim().is_empty())
    {
        return title;
    }
    normalized_label(title_element_text())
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
    /// Whether this node is part of a web page. A web area by itself can be a
    /// stub whose page tree is not built yet.
    pub(crate) fn is_page_content(&self) -> bool {
        self.in_web_content && !is_web_content_role(&self.role)
    }

    fn text_row(&self) -> Node<'_> {
        Node {
            index: self.element_index,
            role: &self.role,
            depth: self.depth,
            parent: self.parent_element_index,
            in_web_content: self.in_web_content,
            automation_id: self.identifier.as_deref(),
            enabled: self.enabled,
            name: self.title.as_deref(),
            native_help: self.help.as_deref(),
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
            help: text(&self.help),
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
    pub text: TreeText,
    pub nodes: Vec<AXNode>,
    /// True when the walk was cut short by its node or time budget.
    pub truncated: bool,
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

impl TreeWalkResult {
    /// A walk that stopped before it read any row.
    pub(crate) fn empty(
        walk: WalkOutcome,
        window_scope: Option<WindowScope>,
        launch_wait_ms: u64,
    ) -> Self {
        Self {
            text: TreeText::default(),
            nodes: Vec::new(),
            truncated: walk.truncated(),
            walk,
            window_scope,
            ax_enumeration: None,
            launch_wait_ms,
        }
    }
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
/// the cap) and depth-wise (nodes whose indent would exceed the cap
/// are omitted). The text and the `nodes` vec are truncated identically.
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
    let window = window_id.map(|id| (id, crate::windows::resolve_window_owner(pid, id)));
    walk_tree_reaching(
        pid,
        window,
        query,
        max_depth,
        WalkBudget::nodes_only(max_elements),
        true,
        WalkPacing::Interactive,
    )
}

/// [`walk_tree_bounded`] under a caller's [`WalkBudget`], as a snapshot: the
/// whole call, setup included, stops when the budget's `timeout_ms` runs out
/// and returns the partial tree. It never waits for a cold Chromium page tree
/// and never grants itself a second budget (see [`WalkPacing::Snapshot`]).
/// Each AX call is bounded by the per-element messaging timeout, so the walk
/// overruns the deadline by at most one attribute read.
pub fn walk_tree_budgeted(
    pid: i32,
    window_id: Option<u32>,
    query: Option<&str>,
    max_depth: usize,
    budget: WalkBudget,
) -> TreeWalkResult {
    let window = window_id.map(|id| (id, crate::windows::resolve_window_owner(pid, id)));
    walk_tree_reaching(
        pid,
        window,
        query,
        max_depth,
        budget,
        true,
        WalkPacing::Snapshot,
    )
}

/// Whether a timed walk may run past its own `timeout_ms`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WalkPacing {
    /// An agent's read (`get_window_state`). A freshly opted-in Chromium
    /// process gets its full [`super::enablement::WEB_CONTENT_WAIT`] to build
    /// its page tree, and that wait or a launching app grants the walk a
    /// fresh `timeout_ms`. The caller's backstop allows for both.
    Interactive,
    /// A snapshot under a hard deadline: the application state a trajectory
    /// recorder captures around each turn, whose backstop is only
    /// `timeout_ms` plus a short grace. Everything, setup included, ends at
    /// `timeout_ms` after the walk starts. The Chromium opt-in is sent and
    /// the page tree probed once without waiting, so a cold browser's next
    /// interactive read still waits its full window for the page.
    Snapshot,
}

impl WalkPacing {
    fn web_content_wait(self) -> super::enablement::WebContentWaitBudget {
        match self {
            Self::Interactive => super::enablement::WebContentWaitBudget::FullWindow,
            Self::Snapshot => super::enablement::WebContentWaitBudget::Snapshot,
        }
    }

    /// The end no part of a walk starting with `setup_deadline` may pass:
    /// that first deadline for a snapshot, none for an interactive read.
    fn hard_deadline(self, setup_deadline: Option<Instant>) -> Option<Instant> {
        match self {
            Self::Interactive => None,
            Self::Snapshot => setup_deadline,
        }
    }
}

/// `deadline`, but never later than `hard`.
fn within_hard_deadline(deadline: Option<Instant>, hard: Option<Instant>) -> Option<Instant> {
    match (deadline, hard) {
        (Some(deadline), Some(hard)) => Some(deadline.min(hard)),
        (deadline, None) => deadline,
        (None, hard) => hard,
    }
}

/// [`walk_tree_budgeted`] for a resolved window. `every_row` lists every row
/// of a native table, list or outline. Without it only the rows in view are
/// walked: each of the others costs round trips of its own, and a long table
/// keeps thousands of them out of sight.
pub(crate) fn walk_tree_reaching(
    pid: i32,
    window: Option<(u32, crate::windows::WindowOwner)>,
    query: Option<&str>,
    max_depth: usize,
    mut budget: WalkBudget,
    every_row: bool,
    pacing: WalkPacing,
) -> TreeWalkResult {
    let (window_id, mut first_owner) = window.unzip();
    super::responsiveness::install_default_messaging_timeout();

    let mut tree;
    let mut window_scope: Option<WindowScope> = None;
    let mut ax_enumeration: Option<AXEnumerationSummary> = None;
    let launch_wait_ms;
    let mut rows_out_of_view = 0;

    unsafe {
        let time_limit = budget.time_limit();
        let Some(app) = Ax::app(pid) else {
            let scope = window_id.map(|_| WindowScope::AxUnresolved {
                ax_window_count: 0,
                ax_windows_error: None,
            });
            return TreeWalkResult::empty(budget.outcome(), scope, 0);
        };

        // Bound setup and the walk to a single wall-clock budget once the app
        // is past launch so sequential AX IPCs cannot stack past `timeout_ms`.
        // Launch-wait and a one-time Chromium web-content enablement wait each
        // grant a fresh `timeout_ms` for reading and walking, capped so total
        // elapsed time stays within `2 * timeout_ms` (plus `WEB_CONTENT_WAIT`
        // when the Chromium enablement waits for the page tree) plus at most
        // one clamped IPC slice. A snapshot grants nothing past its first
        // deadline: every refresh below is clamped to `hard_deadline`.
        let mut setup_deadline = time_limit.map(|limit| Instant::now() + limit);
        let hard_deadline = pacing.hard_deadline(setup_deadline);
        let mut launch_wait = LaunchWait::capped(time_limit, hard_deadline);
        let launch_wait_started = Instant::now();
        let mut waited_for_launch = false;
        let mut waited_for_enablement = false;
        let waited_ms = |waited: bool| {
            if waited {
                launch_wait_started.elapsed().as_millis() as u64
            } else {
                0
            }
        };
        let walk_these = loop {
            // When a specific window is requested, validate WindowServer
            // existence and PID ownership BEFORE any AX IPC. A stale or
            // foreign window_id fails fast here without waiting on a frozen
            // app's Chromium enablement or AXWindows fetch (#9253).
            let mut known_owner = None;
            if let Some(wid) = window_id {
                use super::window_scope::scope_from_owner;
                // Reuse the caller's preflight owner across this first attempt
                // (including inside `scope_top_level`); only an actual launch
                // retry needs fresh ownership evidence.
                let owner = match first_owner.take() {
                    Some(owner) => {
                        known_owner = Some(owner.clone());
                        owner
                    }
                    None => crate::windows::resolve_window_owner(pid, wid),
                };
                if let Some(scope) = scope_from_owner(&owner) {
                    return TreeWalkResult::empty(
                        budget.outcome(),
                        Some(scope),
                        waited_ms(waited_for_launch),
                    );
                }
            }

            if apply_messaging_timeout(*app, setup_deadline, AX_MESSAGING_TIMEOUT_SECONDS).is_none()
            {
                if window_id.is_some() && is_still_launching(pid) {
                    waited_for_launch = true;
                    budget.stop_for_app_lookup_timeout();
                } else {
                    budget.stop_for_timeout();
                }
                let scope = window_id.map(|_| WindowScope::AxUnresolved {
                    ax_window_count: 0,
                    ax_windows_error: None,
                });
                return TreeWalkResult::empty(
                    budget.outcome(),
                    scope,
                    waited_ms(waited_for_launch),
                );
            }

            // Record attempt start before Chromium enablement for
            // launch_wait.step, so the attempt timestamp includes the
            // enablement settle time.
            let attempt_started = Instant::now();

            // Chromium/Electron apps (Arc, VS Code, Electron shells) ship their
            // web-content AX tree OFF and only build it once an assistive client
            // asks for it (#1616). `ensure_chromium_ax_enabled_within` checks
            // `is_chromium_family` before sending `AXManualAccessibility`, so
            // native and WebKit apps pay zero AX IPCs. On a fail-closed
            // `AxIpcStop`, short-circuit instead of cascading into
            // `copy_top_level`. When the optional web-content wait ran
            // (including when it hit its deadline), refresh `setup_deadline`
            // once so `copy_top_level`, window scoping, and the tree walk still
            // get a full clamped `timeout_ms` budget. The opt-in and the
            // non-blocking check stay within `setup_deadline`; only the
            // page-tree wait keeps its full `WEB_CONTENT_WAIT` window, since
            // bounding it by a short `timeout_ms` left cold browsers with
            // browser chrome only. A snapshot does not wait at all.
            let enablement = super::enablement::ensure_chromium_ax_enabled_within(
                pid,
                *app,
                setup_deadline,
                pacing.web_content_wait(),
            );
            match deadline_after_enablement(
                enablement,
                setup_deadline,
                time_limit,
                &mut waited_for_enablement,
                Instant::now(),
            ) {
                Ok(next_deadline) => {
                    setup_deadline = within_hard_deadline(next_deadline, hard_deadline)
                }
                Err(stop) => match finish_setup_stop(
                    pid,
                    window_id,
                    stop,
                    attempt_started,
                    setup_deadline,
                    &mut launch_wait,
                    &mut waited_for_launch,
                    &mut budget,
                ) {
                    Some(pause) => {
                        std::thread::sleep(pause);
                        continue;
                    }
                    None => {
                        let scope = window_id.map(|_| WindowScope::AxUnresolved {
                            ax_window_count: 0,
                            ax_windows_error: (stop == AxIpcStop::AppUnresponsive)
                                .then_some(kAXErrorCannotComplete),
                        });
                        return TreeWalkResult::empty(
                            budget.outcome(),
                            scope,
                            waited_ms(waited_for_launch),
                        );
                    }
                },
            }

            let top_read = copy_top_level(*app, pid, window_id, setup_deadline);
            let mut top_level = top_read.elements;
            let known_window_ids = top_read.known_window_ids;
            let ax_windows_error = top_read.ax_windows_error;
            let mut enumeration = top_read.enumeration;
            if let Some(stop) = top_read.stop {
                match finish_setup_stop(
                    pid,
                    window_id,
                    stop,
                    attempt_started,
                    setup_deadline,
                    &mut launch_wait,
                    &mut waited_for_launch,
                    &mut budget,
                ) {
                    Some(pause) => {
                        std::thread::sleep(pause);
                        continue;
                    }
                    None => {
                        let scope = window_id.map(|_| WindowScope::AxUnresolved {
                            ax_window_count: 0,
                            ax_windows_error: ax_windows_error.or_else(|| {
                                (stop == AxIpcStop::AppUnresponsive)
                                    .then_some(kAXErrorCannotComplete)
                            }),
                        });
                        return TreeWalkResult::empty(
                            budget.outcome(),
                            scope,
                            waited_ms(waited_for_launch),
                        );
                    }
                }
            }

            // Scope: keep non-window children (menu bar) + the target window —
            // but ONLY once the target window has actually been identified. When
            // nothing claims the requested id, `decide_window_scope` reports why
            // and walks nothing; it must never fall back to "everything that isn't
            // a window", which is how issue #2237 returned menu bars as panels.
            let Some(wid) = window_id else {
                break top_level;
            };
            let decision = match scope_top_level(
                &mut top_level,
                &known_window_ids,
                pid,
                wid,
                ax_windows_error,
                known_owner,
                setup_deadline,
                &mut enumeration,
            ) {
                Ok(decision) => decision,
                Err(stop) => {
                    match finish_setup_stop(
                        pid,
                        window_id,
                        stop,
                        attempt_started,
                        setup_deadline,
                        &mut launch_wait,
                        &mut waited_for_launch,
                        &mut budget,
                    ) {
                        Some(pause) => {
                            std::thread::sleep(pause);
                            continue;
                        }
                        None => {
                            let scope = Some(WindowScope::AxUnresolved {
                                ax_window_count: enumeration.ax_window_count,
                                ax_windows_error: ax_windows_error.or_else(|| {
                                    (stop == AxIpcStop::AppUnresponsive)
                                        .then_some(kAXErrorCannotComplete)
                                }),
                            });
                            return TreeWalkResult::empty(
                                budget.outcome(),
                                scope,
                                waited_ms(waited_for_launch),
                            );
                        }
                    }
                }
            };
            if matches!(decision.scope, WindowScope::AxUnresolved { .. }) {
                match launch_wait.step(attempt_started, Instant::now(), || is_still_launching(pid))
                {
                    LaunchStep::Retry(pause) => {
                        waited_for_launch = true;
                        std::thread::sleep(pause);
                        continue;
                    }
                    // Still unresolved because the app never finished
                    // launching: say so instead of blaming the window scope.
                    LaunchStep::TimedOut => {
                        waited_for_launch = true;
                        budget.stop_for_app_lookup_timeout();
                    }
                    LaunchStep::Proceed => {}
                }
            }
            let walk = decision
                .walk
                .iter()
                .map(|&index| top_level[index].clone())
                .collect();
            ax_enumeration =
                matches!(decision.scope, WindowScope::AxUnresolved { .. }).then_some(enumeration);
            window_scope = Some(decision.scope);
            break walk;
        };
        launch_wait_ms = waited_ms(waited_for_launch);
        // If we actually waited for a launching app, grant the walk its own
        // `timeout_ms` (capped at `2 * timeout_ms` overall when Chromium
        // enablement also refreshed `setup_deadline`). Otherwise the walk
        // shares `setup_deadline` (already refreshed once if enablement waited).
        let walk_deadline = within_hard_deadline(
            walk_deadline_for(
                setup_deadline,
                time_limit,
                launch_wait_started,
                waited_for_launch,
                waited_for_enablement,
                Instant::now(),
            ),
            hard_deadline,
        );

        // A hidden or covered Chromium window holds back the page changes of
        // the last action until it is asked something; ask first so the walk
        // reads the page as it is now.
        if super::enablement::chromium_web_process(pid) {
            for child in walk_these.iter().take(MAX_WEB_FLUSH_WINDOWS) {
                let ([role], stop) = copy_string_attrs_within(**child, ["AXRole"], walk_deadline);
                if let Some(stop) = stop {
                    record_ipc_stop(&mut budget, stop);
                    break;
                }
                if role.as_deref() == Some("AXWindow") {
                    if let (_, Some(stop)) = super::enablement::flush_pending_web_updates_within(
                        pid,
                        **child,
                        walk_deadline,
                    ) {
                        record_ipc_stop(&mut budget, stop);
                        break;
                    }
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
        let mut labels = WalkLabels::default();
        let shares = SiblingShares::reserve(tree.budget, false, walk_these.len());
        for (position, child) in walk_these.into_iter().enumerate() {
            tree.budget.release(shares.of(position));
            walk_element(
                &child,
                0,
                0,
                None,
                false,
                false,
                &mut tree,
                &mut labels,
                every_row,
                walk_deadline,
                &mut rows_out_of_view,
            );
        }
    }

    let text = tree.text(query).out_of_view(rows_out_of_view);
    let walk = tree.budget.outcome();

    TreeWalkResult {
        text,
        nodes: tree.nodes,
        truncated: walk.truncated(),
        walk,
        window_scope,
        ax_enumeration,
        launch_wait_ms,
    }
}

/// Advance the setup deadline after
/// [`super::enablement::ensure_chromium_ax_enabled_within`] finishes.
///
/// When enablement actually waited for Chromium's optional web-content tree
/// (including when that wait hit its deadline), grant a fresh `time_limit`
/// once so `copy_top_level`, window scoping, and the tree walk still have a
/// full clamped budget to read native controls (matching `waited_for_launch`).
/// Immediate returns keep sharing `setup_deadline`; fail-closed stops return
/// `Err(stop)`.
fn deadline_after_enablement(
    outcome: ChromiumEnablement,
    setup_deadline: Option<Instant>,
    time_limit: Option<std::time::Duration>,
    waited_for_enablement: &mut bool,
    now: Instant,
) -> Result<Option<Instant>, AxIpcStop> {
    match outcome {
        ChromiumEnablement::Stopped(stop) => Err(stop),
        ChromiumEnablement::Immediate => Ok(setup_deadline),
        ChromiumEnablement::Waited | ChromiumEnablement::WebContentTimedOut => {
            if !*waited_for_enablement {
                *waited_for_enablement = true;
                Ok(time_limit.map(|limit| now + limit))
            } else {
                Ok(setup_deadline)
            }
        }
    }
}

/// Compute the tree-walk deadline once setup resolves the top-level roots.
fn walk_deadline_for(
    setup_deadline: Option<Instant>,
    time_limit: Option<std::time::Duration>,
    started: Instant,
    waited_for_launch: bool,
    waited_for_enablement: bool,
    now: Instant,
) -> Option<Instant> {
    if !waited_for_launch {
        return setup_deadline;
    }
    let limit = time_limit?;
    let fresh = now + limit;
    if !waited_for_enablement {
        return Some(fresh);
    }
    let capped = started
        .checked_add(limit.saturating_mul(2))
        .map_or(fresh, |cap| fresh.min(cap));
    Some(setup_deadline.map_or(capped, |sd| capped.max(sd)))
}

/// The application's top-level AX children: `AXChildren` ∪ `AXWindows`.
///
/// `AXChildren` omits windows when the app isn't frontmost (AppKit
/// limitation); `AXWindows` returns the window list regardless of activation
/// state, so the union is the only way to see background windows. The
/// summary holds the list sizes; [`scope_top_level`] adds the window counts.
fn record_ipc_stop(budget: &mut WalkBudget, stop: AxIpcStop) {
    match stop {
        AxIpcStop::AppUnresponsive => budget.stop_for_app_unresponsive(),
        AxIpcStop::Timeout => budget.stop_for_timeout(),
    }
}

/// Run one deadline-gated AX step. Returns `Err(AxIpcStop::Timeout)` without
/// invoking `op` once `now >= deadline`; otherwise passes the clamped timeout
/// (always strictly positive) to `op`.
fn run_deadline_step<T>(
    deadline: Option<Instant>,
    now: Instant,
    max_seconds: f32,
    op: impl FnOnce(f32) -> Result<T, AxIpcStop>,
) -> Result<T, AxIpcStop> {
    let applied = match deadline {
        Some(deadline) => {
            clamped_timeout_seconds(deadline, now, max_seconds).ok_or(AxIpcStop::Timeout)?
        }
        None => max_seconds.max(MIN_AX_MESSAGING_TIMEOUT_SECONDS),
    };
    op(applied)
}

fn collect_top_level_candidates<E, C>(
    items: &[E],
    deadline: Option<Instant>,
    mut now: impl FnMut() -> Instant,
    mut inspect: impl FnMut(&E, f32) -> Result<C, AxIpcStop>,
) -> Result<Vec<C>, AxIpcStop> {
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let candidate =
            run_deadline_step(deadline, now(), AX_MESSAGING_TIMEOUT_SECONDS, |applied| {
                inspect(item, applied)
            })?;
        out.push(candidate);
    }
    Ok(out)
}

fn resolve_cached_window_id<K: Eq + std::hash::Hash>(
    key: &K,
    known: &HashMap<K, Option<u32>>,
    lookup: impl FnOnce() -> Result<Option<u32>, AxIpcStop>,
) -> Result<Option<u32>, AxIpcStop> {
    if let Some(&cached) = known.get(key) {
        return Ok(cached);
    }
    lookup()
}

/// Decide whether a setup-phase [`AxIpcStop`] returns immediately or retries
/// while the app is still launching. Returns `Some(pause)` only when a launch
/// retry is permitted.
#[allow(clippy::too_many_arguments)]
fn finish_setup_stop(
    pid: i32,
    window_id: Option<u32>,
    stop: AxIpcStop,
    attempt_started: Instant,
    setup_deadline: Option<Instant>,
    launch_wait: &mut LaunchWait,
    waited_for_launch: &mut bool,
    budget: &mut WalkBudget,
) -> Option<std::time::Duration> {
    if window_id.is_none() {
        match stop {
            AxIpcStop::AppUnresponsive if !is_still_launching(pid) => {
                budget.stop_for_app_unresponsive();
            }
            _ => budget.stop_for_timeout(),
        }
        return None;
    }
    if stop == AxIpcStop::Timeout {
        if is_still_launching(pid) {
            *waited_for_launch = true;
            budget.stop_for_app_lookup_timeout();
        } else {
            budget.stop_for_timeout();
        }
        return None;
    }
    match launch_wait.step(attempt_started, Instant::now(), || is_still_launching(pid)) {
        LaunchStep::Retry(pause) if setup_deadline.is_none_or(|d| Instant::now() + pause < d) => {
            *waited_for_launch = true;
            Some(pause)
        }
        LaunchStep::Retry(_) | LaunchStep::TimedOut => {
            *waited_for_launch = true;
            budget.stop_for_app_lookup_timeout();
            None
        }
        LaunchStep::Proceed => {
            budget.stop_for_app_unresponsive();
            None
        }
    }
}

struct TopLevelRead {
    elements: Vec<Ax>,
    known_window_ids: HashMap<Ax, Option<u32>>,
    ax_windows_error: Option<AXError>,
    enumeration: AXEnumerationSummary,
    stop: Option<AxIpcStop>,
}

unsafe fn copy_top_level(
    app_elem: AXUIElementRef,
    pid: i32,
    window_id: Option<u32>,
    deadline: Option<Instant>,
) -> TopLevelRead {
    let mut known_window_ids = HashMap::new();
    let Some(children_applied) =
        apply_messaging_timeout(app_elem, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
    else {
        return TopLevelRead {
            elements: Vec::new(),
            known_window_ids,
            ax_windows_error: None,
            enumeration: AXEnumerationSummary::default(),
            stop: Some(AxIpcStop::Timeout),
        };
    };
    // Time copy_children separately: if it already waited out its timeout
    // the app is frozen, and calling copy_ax_windows would waste the budget.
    let children_started = Instant::now();
    let (mut top_level, children_error) = match copy_children_checked(app_elem) {
        Ok(children) => (children, None),
        Err(error) => (Vec::new(), Some(error)),
    };
    let children_elapsed = children_started.elapsed();
    let children_count = top_level.len();

    if let Some(error) = children_error {
        if let Some(stop) = classify_ipc_error(
            error,
            children_elapsed,
            children_applied,
            deadline,
            Instant::now(),
        ) {
            return TopLevelRead {
                elements: top_level,
                known_window_ids,
                ax_windows_error: Some(error),
                enumeration: AXEnumerationSummary {
                    children_count,
                    ..AXEnumerationSummary::default()
                },
                stop: Some(stop),
            };
        }
    } else if deadline.is_some_and(|d| Instant::now() >= d) {
        return TopLevelRead {
            elements: top_level,
            known_window_ids,
            ax_windows_error: None,
            enumeration: AXEnumerationSummary {
                children_count,
                union_count: children_count,
                ..AXEnumerationSummary::default()
            },
            stop: Some(AxIpcStop::Timeout),
        };
    }

    // A requested window on another Space is absent from AXWindows; the
    // `_including_within` variant recovers it by exact CGWindowID while
    // sharing `deadline` and recording queried window ids for deduplication.
    let (from_windows, ax_windows_error, stop) = match window_id {
        Some(wid) => {
            let read = copy_ax_windows_including_within(app_elem, pid, wid, deadline);
            (read.windows, read.error, read.stop)
        }
        None => {
            let Some(applied) =
                apply_messaging_timeout(app_elem, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                return TopLevelRead {
                    elements: top_level,
                    known_window_ids,
                    ax_windows_error: None,
                    enumeration: AXEnumerationSummary {
                        children_count,
                        union_count: children_count,
                        ..AXEnumerationSummary::default()
                    },
                    stop: Some(AxIpcStop::Timeout),
                };
            };
            let started = Instant::now();
            match copy_ax_windows_or_error(app_elem) {
                Ok(windows) => {
                    let stop = deadline
                        .is_some_and(|d| Instant::now() >= d)
                        .then_some(AxIpcStop::Timeout);
                    (windows.into_iter().map(|w| (w, None)).collect(), None, stop)
                }
                Err(error) => (
                    Vec::new(),
                    Some(error),
                    classify_ipc_error(error, started.elapsed(), applied, deadline, Instant::now()),
                ),
            }
        }
    };
    let windows_count = from_windows.len();
    for (window, known_id) in from_windows {
        // Record queried ids before deduplicating by AX identity so an equal
        // proxy already present from `AXChildren` reuses the cached lookup.
        if let Some(id) = known_id {
            known_window_ids.entry(window.clone()).or_insert(id);
        }
        // By identity: a second proxy for the same window would duplicate its
        // subtree and turn one exact dialog action into a false ambiguity.
        if !top_level.contains(&window) {
            top_level.push(window);
        }
    }
    let enumeration = AXEnumerationSummary {
        children_count,
        windows_count,
        union_count: top_level.len(),
        ..AXEnumerationSummary::default()
    };
    TopLevelRead {
        elements: top_level,
        known_window_ids,
        ax_windows_error,
        enumeration,
        stop,
    }
}

unsafe fn attached_sheets_within(
    window: AXUIElementRef,
    deadline: Option<Instant>,
) -> Result<Vec<Ax>, AxIpcStop> {
    let mut sheets = Vec::new();
    let mut parents: Vec<Ax> = Ax::retain(window).into_iter().collect();
    for _ in 0..MAX_SHEET_NESTING {
        let mut next_parents = Vec::new();
        for parent in &parents {
            let Some(applied) =
                apply_messaging_timeout(**parent, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                return Err(AxIpcStop::Timeout);
            };
            let _parent_reset = deadline.map(|_| ElementTimeoutReset::new(parent));
            let started = Instant::now();
            let children = match copy_children_checked(**parent) {
                Ok(children) => children,
                Err(error) => {
                    if let Some(stop) = classify_ipc_error(
                        error,
                        started.elapsed(),
                        applied,
                        deadline,
                        Instant::now(),
                    ) {
                        return Err(stop);
                    }
                    continue;
                }
            };
            for child in children {
                let Some(applied) =
                    apply_messaging_timeout(*child, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
                else {
                    return Err(AxIpcStop::Timeout);
                };
                let started = Instant::now();
                let role_read = {
                    let _child_reset = deadline.map(|_| ElementTimeoutReset::new(&child));
                    read_attr(*child, "AXRole")
                };
                match role_read {
                    Ok(value) => {
                        if value.as_ref().and_then(string_of).as_deref() == Some("AXSheet") {
                            next_parents.push(child);
                        }
                    }
                    Err(error) => {
                        if let Some(stop) = classify_ipc_error(
                            error,
                            started.elapsed(),
                            applied,
                            deadline,
                            Instant::now(),
                        ) {
                            return Err(stop);
                        }
                    }
                }
            }
        }
        if next_parents.is_empty() {
            break;
        }
        sheets.extend(next_parents.iter().cloned());
        parents = next_parents;
    }
    Ok(sheets)
}

/// Decide which of `top_level` a walk scoped to `wid` covers.
///
/// A sheet's own id is never a top-level window: the sheet hangs off the
/// window it is attached to. When no window claims `wid`, the matching
/// attached sheet is appended to `top_level`, so the walk covers that sheet
/// and not the parent window's own controls.
#[allow(clippy::too_many_arguments)]
unsafe fn scope_top_level(
    top_level: &mut Vec<Ax>,
    known_window_ids: &HashMap<Ax, Option<u32>>,
    pid: i32,
    wid: u32,
    ax_windows_error: Option<AXError>,
    known_owner: Option<crate::windows::WindowOwner>,
    deadline: Option<Instant>,
    enumeration: &mut AXEnumerationSummary,
) -> Result<ScopeDecision, AxIpcStop> {
    let mut candidates =
        collect_top_level_candidates(top_level, deadline, Instant::now, |child, _applied| {
            top_level_candidate_within(child, known_window_ids, deadline)
        })?;
    enumeration.count_windows(&candidates);
    let can_probe_sheets = !candidates
        .iter()
        .any(|candidate| candidate.ax_window_id == Some(wid))
        && ax_windows_error != Some(kAXErrorAPIDisabled);
    if can_probe_sheets {
        'windows: for (window, candidate) in top_level.iter().zip(&candidates) {
            if candidate.role != "AXWindow" {
                continue;
            }
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(AxIpcStop::Timeout);
            }
            let sheets = attached_sheets_within(**window, deadline)?;
            for sheet in sheets {
                let sheet_candidate =
                    top_level_candidate_within(&sheet, known_window_ids, deadline)?;
                if sheet_candidate.ax_window_id == Some(wid) {
                    top_level.push(sheet);
                    candidates.push(sheet_candidate);
                    break 'windows;
                }
            }
        }
    }
    Ok(decide_window_scope(
        &candidates,
        wid,
        ax_windows_error,
        || known_owner.unwrap_or_else(|| crate::windows::resolve_window_owner(pid, wid)),
    ))
}

unsafe fn top_level_candidate_within(
    child: &Ax,
    known_window_ids: &HashMap<Ax, Option<u32>>,
    deadline: Option<Instant>,
) -> Result<TopLevelCandidate, AxIpcStop> {
    let ([role, subrole, identifier], stop) =
        copy_string_attrs_within(**child, ["AXRole", "AXSubrole", "AXIdentifier"], deadline);
    if let Some(stop) = stop {
        return Err(stop);
    }
    let role = role.unwrap_or_default();
    // Match AX window element → CGWindowID via private SPI. Only windows and
    // sheets carry one, and any id already read during `AXWindows` collection
    // is reused without a second IPC.
    let ax_window_id = if matches!(role.as_str(), "AXWindow" | "AXSheet") {
        resolve_cached_window_id(child, known_window_ids, || {
            let Some(applied) =
                apply_messaging_timeout(**child, deadline, AX_MESSAGING_TIMEOUT_SECONDS)
            else {
                return Err(AxIpcStop::Timeout);
            };
            let _reset = deadline.map(|_| ElementTimeoutReset::new(child));
            let started = Instant::now();
            match ax_get_window_id_checked(**child) {
                Ok(id) => Ok(id),
                Err(error) => {
                    if let Some(stop) = classify_ipc_error(
                        error,
                        started.elapsed(),
                        applied,
                        deadline,
                        Instant::now(),
                    ) {
                        Err(stop)
                    } else {
                        Ok(None)
                    }
                }
            }
        })?
    } else {
        None
    };
    Ok(TopLevelCandidate {
        role,
        subrole,
        identifier,
        ax_window_id,
    })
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

/// The children of a table, list or outline without the rows that are out of
/// view, and how many those were. Headers, columns and anything else that is
/// not a row stay, in the order the application listed them. A container that
/// reports no row in view keeps them all: it may not track visibility.
fn children_in_view<T: Eq + std::hash::Hash>(
    mut children: Vec<T>,
    rows: Vec<T>,
    visible: &[T],
) -> (Vec<T>, usize) {
    if visible.is_empty() {
        return (children, 0);
    }
    let mut hidden: std::collections::HashSet<T> = rows.into_iter().collect();
    for row in visible {
        hidden.remove(row);
    }
    let listed = children.len();
    children.retain(|child| !hidden.contains(child));
    let left_out = listed - children.len();
    (children, left_out)
}

fn has_rows(role: &str) -> bool {
    matches!(role, "AXTable" | "AXList" | "AXOutline")
}

/// Sequence the three phases of one node visit under a single `deadline`.
/// If `deadline` expires after `read_attrs`, `read_and_emit_row` (secondary IPCs such
/// as `copy_action_names_checked`) and `read_children` are skipped. If it
/// expires after the row is emitted, the node stays in the partial tree and
/// `read_children` is skipped.
fn run_node_phases<A, C>(
    deadline: Option<Instant>,
    mut now: impl FnMut() -> Instant,
    read_attrs: impl FnOnce(f32) -> Result<A, AxIpcStop>,
    read_and_emit_row: impl FnOnce(&A) -> Result<bool, AxIpcStop>,
    read_children: impl FnOnce(A) -> Result<C, AxIpcStop>,
) -> Result<Option<C>, AxIpcStop> {
    let attrs = run_deadline_step(deadline, now(), AX_MESSAGING_TIMEOUT_SECONDS, read_attrs)?;
    if deadline.is_some_and(|d| now() >= d) {
        return Err(AxIpcStop::Timeout);
    }
    let reads_children = read_and_emit_row(&attrs)?;
    if !reads_children {
        return Ok(None);
    }
    if deadline.is_some_and(|d| now() >= d) {
        return Err(AxIpcStop::Timeout);
    }
    read_children(attrs).map(Some)
}

/// Admit a node only while `walk_deadline` has not expired.
///
/// Checking `walk_deadline` before `tree.enter` prevents a previously recorded
/// `WalkStop::NodeBudget` from masking timeout expiry when a sibling's reserved
/// share is released (`stop_for_timeout` keeps the earlier stop reason).
fn enter_walk_node<N>(
    tree: &mut Walk<'_, N>,
    depth: usize,
    walk_depth: usize,
    walk_deadline: Option<Instant>,
    now: Instant,
) -> bool {
    if walk_deadline.is_some_and(|d| now >= d) {
        tree.budget.stop_for_timeout();
        tree.mark_incomplete();
        return false;
    }
    tree.enter(depth, walk_depth)
}

/// An AXTitleUIElement often points back to static text already visited in
/// this snapshot. Its nonempty string AXValue wins over AXTitle. Index those
/// rows lazily, once, only if a control actually needs a separate label.
/// No derived titles, control state, or readings from previous walks qualify.
#[derive(Default)]
struct WalkLabels {
    scanned: usize,
    rows: HashMap<Ax, usize>,
}

impl WalkLabels {
    fn value(&mut self, nodes: &[AXNode], label: &Ax) -> Option<String> {
        for (index, node) in nodes.iter().enumerate().skip(self.scanned) {
            if node.role == "AXStaticText" {
                if let Some(element) = &node.element {
                    self.rows.insert(element.clone(), index);
                }
            }
        }
        self.scanned = nodes.len();
        nodes[*self.rows.get(label)?].value.clone()
    }
}

#[allow(clippy::too_many_arguments)]
unsafe fn walk_element(
    element: &Ax,
    depth: usize,
    walk_depth: usize,
    parent_index: Option<usize>,
    in_native_menu: bool,
    in_web_content: bool,
    tree: &mut Walk<'_, AXNode>,
    labels: &mut WalkLabels,
    every_row: bool,
    walk_deadline: Option<Instant>,
    rows_out_of_view: &mut usize,
) {
    if !enter_walk_node(tree, depth, walk_depth, walk_deadline, Instant::now()) {
        return;
    }

    let mut next_walk_depth = walk_depth;
    let mut next_in_web_content = in_web_content;
    let mut next_in_native_menu = in_native_menu;
    let mut next_parent = parent_index;
    let mut child_depth = depth;

    let timeout_reset = ElementTimeoutReset::new(element);
    let phase_result = run_node_phases(
        walk_deadline,
        Instant::now,
        |applied| {
            // A native menu's children stay deferred until it is known open.
            let attrs = NodeAttributes::read_within(
                element,
                children_read_for(in_native_menu),
                walk_deadline,
                applied,
            );
            let read_role = attrs
                .string(NodeAttr::Role)
                .unwrap_or_else(|| "AXUnknown".into());
            // A stalled batch or single-attribute fallback ends the walk.
            if let Some(stop) = attrs.ipc_stop() {
                return Err(stop);
            }
            Ok((attrs, read_role))
        },
        |(attrs, read_role)| {
            // An ARIA menu item also reports AXMenuItem. Only native menus
            // defer child reads until the menu is known to be open.
            let web = in_web_content || is_web_content_role(read_role);
            let node = read_row(
                attrs,
                read_role,
                depth,
                parent_index,
                web,
                tree.indexed,
                |label| labels.value(&tree.nodes, label),
            );
            if let Some(stop) = attrs.ipc_stop() {
                return Err(stop);
            }

            next_walk_depth = child_walk_depth(read_role, walk_depth);
            next_in_web_content = web;
            // Sticky: once inside a native menu subtree (outside web content),
            // all descendants use Deferred so intermediate wrappers (AXGroup,
            // AXScrollArea) cannot trigger batched AXChildren reads.
            next_in_native_menu =
                !web && (in_native_menu || is_native_menu_subtree_root(read_role));

            // Use the row's own selection and frame for menu gating. Even a
            // collapsed menu must be known open before we ask for its children.
            let reads_children = !next_in_native_menu
                || may_read_children(
                    read_role,
                    if matches!(read_role.as_str(), "AXMenuBarItem" | "AXMenuItem") {
                        node.as_ref()
                            .filter(|n| n.element_index.is_some())
                            .map_or_else(|| attrs.bool(NodeAttr::Selected), |n| n.selected)
                    } else {
                        None
                    },
                    read_role == "AXMenu"
                        && node
                            .as_ref()
                            .map_or_else(|| attrs.screen_rect().is_some(), |n| n.frame.is_some()),
                );
            if let Some(stop) = attrs.ipc_stop() {
                return Err(stop);
            }
            if let Some(node) = node {
                next_parent = node.element_index.or(parent_index);
                child_depth += 1;
                let menu_bar = [RowNote::ClosedMenus];
                let row = Node {
                    notes: if read_role == "AXMenuBar" {
                        &menu_bar
                    } else {
                        &[]
                    },
                    ..node.text_row()
                };
                let row = row.text(Platform::Macos);
                let index = node.element_index;
                tree.push(node, depth, index, Some(row));
            } else if !is_layout_container(read_role) {
                child_depth += 1;
            }
            Ok(reads_children)
        },
        |(attrs, role)| {
            let children = attrs.children_of()?;
            // Web rows are all laid out. Only a native container's visible
            // rows can leave anything out of the walk.
            if !every_row && !in_web_content && has_rows(&role) && !children.is_empty() {
                if let Some((rows, visible)) = attrs.rows()? {
                    let (children, left_out) = children_in_view(children, rows, &visible);
                    *rows_out_of_view += left_out;
                    return Ok(children);
                }
            }
            Ok(children)
        },
    );

    let children = match phase_result {
        Ok(Some(children)) => children,
        Ok(None) => return,
        Err(stop) => {
            record_ipc_stop(tree.budget, stop);
            tree.mark_incomplete();
            return;
        }
    };
    drop(timeout_reset);
    let shares = SiblingShares::reserve(tree.budget, next_in_web_content, children.len());
    for (position, child) in children.into_iter().enumerate() {
        tree.budget.release(shares.of(position));
        walk_element(
            &child,
            child_depth,
            next_walk_depth,
            next_parent,
            next_in_native_menu,
            next_in_web_content,
            tree,
            labels,
            every_row,
            walk_deadline,
            rows_out_of_view,
        );
    }
}

struct RowActions {
    advertised: super::actions::ElementActions,
    actions_confirmed_empty: bool,
    value_settable: bool,
}

/// The title and description have already been trimmed and empty strings removed.
fn read_row_actions(
    role: &str,
    title: Option<&str>,
    description: Option<&str>,
    has_value_or_help: bool,
    read_names: impl FnOnce() -> Option<Result<Vec<String>, AXError>>,
    read_settable: impl FnOnce() -> Option<bool>,
) -> Option<RowActions> {
    // Neither role nor the attribute batch proves an empty action list.
    // Even static text can have a custom action, and WebKit gives text and
    // images menu/scroll actions that spend an element index.
    let raw_actions = read_names()?;
    let actions_confirmed =
        super::actions::read_is_confirmed(raw_actions.as_deref().map_err(|&error| error));
    let advertised = super::actions::split(raw_actions.unwrap_or_default());
    let actions_confirmed_empty = actions_confirmed && advertised.is_empty();
    if collapse_layout_container(role, title, description, has_value_or_help, || {
        !advertised.custom.is_empty()
    }) {
        return None;
    }
    let named = title.is_some() || description.is_some();
    let advertised = layout_group_actions(role, named, advertised);
    // Some native controls expose no AX action names but do expose a writable
    // AXValue. Finder's transient inline-rename field is the important case:
    // rendering it without an element_index leaves an agent able to see the
    // field but unable to call set_value on it. Probe writability only for the
    // small family of value controls so arbitrary display nodes do not pay an
    // extra AX round trip.
    let value_settable = if advertised.is_empty() && role_supports_value_addressing(role) {
        read_settable()?
    } else {
        false
    };
    Some(RowActions {
        advertised,
        actions_confirmed_empty,
        value_settable,
    })
}

/// Decide whether this element has its own row. Child admission and
/// sibling budgets are the same for kept rows and collapsed wrappers.
unsafe fn read_row(
    attrs: &NodeAttributes,
    role: &str,
    depth: usize,
    parent_index: Option<usize>,
    in_web_content: bool,
    next_index: usize,
    known_label: impl FnOnce(&Ax) -> Option<String>,
) -> Option<AXNode> {
    // Keep AXTitle and AXDescription SEPARATE so that the tree format matches
    // the Swift reference: title → "title", description → (description).
    // This is critical for Calculator where AXTitle="" but AXDescription="2"
    // (digit buttons). Merging them would produce "2" (quoted) instead of (2)
    // (parens), breaking _find_calc_button which searches for "(2)".
    let title = normalized_label(attrs.string(NodeAttr::Title));
    // Read AXValue once with enough type information to preserve the existing
    // string-only text while also exposing numeric/boolean control state.
    let mut copied_value = attrs.stringish(NodeAttr::Value);
    let value = normalized_label(copied_value.as_mut().and_then(|v| v.string_value.take()));
    let description = normalized_label(attrs.string(NodeAttr::Description));
    let help = attrs
        .string(NodeAttr::Help)
        .filter(|h| !h.trim().is_empty());

    let RowActions {
        advertised,
        actions_confirmed_empty,
        value_settable,
    } = read_row_actions(
        role,
        title.as_deref(),
        description.as_deref(),
        value.is_some() || help.is_some(),
        || attrs.action_names(),
        || attrs.value_settable(),
    )?;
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
    // `element_disabled` (`os::refuse::refuse_if_disabled`). Native (non-web)
    // actionless `AXLink` nodes skip this read so SwiftUI's `AXEnabled=false`
    // on clickable inline links is not published as disabled (#9254).
    let enabled =
        if is_actionable && should_read_enabled(actions_present, value_settable, in_web_content) {
            attrs.bool(NodeAttr::Enabled)
        } else {
            None
        };
    let title = if is_actionable {
        title_or_title_element(title, description.as_deref(), || {
            attrs.title_text(known_label)
        })
    } else {
        title
    };
    if attrs.ipc_stop().is_some() {
        return None;
    }
    let identity = read_identity_attrs(is_actionable, value.is_none(), |attr| attrs.string(attr));
    // An empty field with a hint is still worth a row; the hint stays out of
    // `value` (#3786).
    let has_hint = value.is_none()
        && identity
            .placeholder
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty());

    let has_content = title.is_some() || description.is_some() || value.is_some() || has_hint;
    if !keeps_row(role, is_actionable, has_content, help.is_some()) {
        return None;
    }

    let frame = frame_cache.unwrap_or_else(|| attrs.screen_rect());
    // Structured `elements` only contains actionable nodes. Keep all new AX
    // round-trips behind that same gate so display-only rows pay no cost.
    let control_state = read_control_state_if_actionable(is_actionable, || ControlState {
        value_state: normalized_label(copied_value.map(|v| v.state_value)),
        value_description: normalized_label(attrs.string(NodeAttr::ValueDescription)),
        min_value: attrs.number(NodeAttr::MinValue),
        max_value: attrs.number(NodeAttr::MaxValue),
        enabled,
        selected: attrs.bool(NodeAttr::Selected),
        url: if role_exposes_link_url(role) {
            normalized_label(attrs.url(NodeAttr::Url))
        } else {
            None
        },
    });
    let identifier = attrs.string(NodeAttr::Identifier);
    Some(AXNode {
        element_index: is_actionable.then_some(next_index),
        role: role.to_owned(),
        title,
        value,
        description,
        placeholder: identity.placeholder,
        subrole: identity.subrole,
        identifier,
        help,
        actions: advertised.standard,
        custom_actions: advertised.custom,
        element: Some(attrs.element.clone()),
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
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|b| b.to_ascii_lowercase() as char)
        .collect::<String>();
    normalized.contains("webarea") || normalized.contains("documentweb") || normalized == "document"
}

#[cfg(test)]
mod web_content_role_tests {
    use super::is_web_content_role;

    #[test]
    fn recognizes_native_web_document_roles_without_marking_app_chrome() {
        for role in [
            "AXWebArea",
            "AXDocumentWeb",
            "document",
            "AXWeb-Area",
            "Document_Web",
        ] {
            assert!(is_web_content_role(role), "{role} must start web trust");
        }
        for role in ["AXWindow", "AXButton", "AXToolbar"] {
            assert!(!is_web_content_role(role), "{role} stays native");
        }
    }
}

#[cfg(test)]
fn format_node_line(node: &AXNode) -> String {
    node.text_row().text(Platform::Macos).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::accessibility::RowText;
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
    fn a_long_table_lists_its_header_columns_and_the_rows_in_view() {
        // An NSTableView's children: every row, then its columns and header.
        let rows: Vec<u32> = (0..5_000).collect();
        let children: Vec<u32> = rows.iter().copied().chain([9_001, 9_002, 9_100]).collect();
        let visible: Vec<u32> = (4_200..4_220).collect();
        let (listed, left_out) = children_in_view(children, rows, &visible);
        let expected: Vec<u32> = visible.into_iter().chain([9_001, 9_002, 9_100]).collect();
        assert_eq!(listed, expected);
        assert_eq!(left_out, 4_980);
    }

    #[test]
    fn a_container_that_tracks_no_visible_rows_keeps_every_child() {
        let children = vec![1, 2, 3, 90];
        assert_eq!(
            children_in_view(children.clone(), vec![1, 2, 3], &[]),
            (children.clone(), 0)
        );
        // Everything in view: nothing is left out and the order is unchanged.
        assert_eq!(
            children_in_view(children.clone(), vec![1, 2, 3], &[3, 1, 2]),
            (children.clone(), 0)
        );
        // Rows nested below the children (an outline's own hierarchy) are not
        // children, so they are neither listed here nor counted.
        assert_eq!(
            children_in_view(children, vec![1, 2, 3, 4, 5], &[1]),
            (vec![1, 90], 2)
        );
    }

    #[test]
    fn only_tables_lists_and_outlines_are_asked_for_their_rows() {
        for role in ["AXTable", "AXList", "AXOutline"] {
            assert!(has_rows(role), "{role}");
        }
        for role in [
            "AXRow",
            "AXCell",
            "AXGroup",
            "AXScrollArea",
            "AXWebArea",
            "AXBrowser",
        ] {
            assert!(!has_rows(role), "{role}");
        }
    }

    #[test]
    fn one_action_read_preserves_custom_wrappers_and_clickable_leaves() {
        let pin = "Name:Pin item\nTarget:0x0\nSelector:(null)";
        let read = |role: &str, title, names| {
            read_row_actions(
                role,
                title,
                None,
                false,
                || Some(Ok(names)),
                || panic!("unexpected writability probe for {role}"),
            )
            .expect("the row must survive action filtering")
        };
        for role in [
            "AXGroup",
            "AXScrollArea",
            "AXGenericElement",
            "AXStaticText",
            "AXImage",
            "AXSplitter",
        ] {
            let row = read(role, None, vec!["AXShowMenu".into(), pin.into()]);
            assert_eq!(row.advertised.standard, ["AXShowMenu"]);
            assert_eq!(row.advertised.custom[0].raw, pin);
            assert!(!row.actions_confirmed_empty);
        }
        for role in ["AXStaticText", "AXImage", "AXSplitter", "AXGenericElement"] {
            assert!(read(role, None, vec![]).actions_confirmed_empty);
            let menu = read(
                role,
                None,
                vec!["AXShowMenu".into(), "AXScrollToVisible".into()],
            );
            assert_eq!(
                menu.advertised.standard,
                ["AXShowMenu", "AXScrollToVisible"]
            );
        }
        let group = read("AXGroup", Some("Details"), vec!["AXPress".into()]);
        assert_eq!(group.advertised.standard, ["AXPress"]);
    }

    #[test]
    fn finder_rename_needs_writability_only_when_actions_are_absent() {
        let rename = read_row_actions(
            "AXTextField",
            None,
            None,
            true,
            || Some(Ok(vec![])),
            || Some(true),
        )
        .unwrap();
        assert!(rename.value_settable);
        assert!(is_addressable(
            "AXTextField",
            false,
            true,
            rename.value_settable,
            false,
            || unreachable!()
        ));
        let field = read_row_actions(
            "AXTextField",
            None,
            None,
            true,
            || Some(Ok(vec!["AXConfirm".into()])),
            || panic!("redundant writability read"),
        )
        .unwrap();
        assert!(!field.value_settable);
    }

    #[test]
    fn swiftui_link_click_fallback_requires_confirmed_empty_actions() {
        // #9254 requires positive evidence of no usable actions. A stale or
        // timed-out link must never acquire the coordinate-click fallback.
        for (reply, native, web, publishes_enabled) in [
            (Ok(Vec::new()), true, false, false),
            (Err(kAXErrorActionUnsupported), true, false, false),
            (Err(kAXErrorCannotComplete), false, false, false),
            (Err(kAXErrorFailure), false, false, false),
            (Err(kAXErrorInvalidUIElement), false, false, false),
            (Ok(vec!["AXShowMenu".to_owned()]), true, true, true),
        ] {
            let link = read_row_actions(
                "AXLink",
                None,
                None,
                false,
                || Some(reply),
                || unreachable!(),
            )
            .unwrap();
            let actions = !link.advertised.is_empty();
            let indexed = |in_web| {
                is_addressable(
                    "AXLink",
                    actions,
                    link.actions_confirmed_empty,
                    link.value_settable,
                    in_web,
                    || Some([1., 2., 30., 10.]),
                )
            };
            assert_eq!(indexed(false), native);
            assert_eq!(indexed(true), web);
            assert_eq!(
                should_read_enabled(actions, link.value_settable, false),
                publishes_enabled
            );
        }
    }

    #[test]
    fn labels_reuse_only_observed_static_string_values_within_one_walk() {
        let pid = std::process::id() as i32;
        let label = Ax::app(pid).unwrap();
        let proxy = Ax::app(pid).unwrap();
        let mut labels = WalkLabels::default();
        let mut nodes = vec![AXNode {
            role: "AXStaticText".into(),
            element: Some(label),
            title: Some("Derived title".into()),
            value_state: Some("1".into()),
            ..text_field(None, None)
        }];
        assert_eq!(labels.value(&nodes, &proxy), None);
        nodes.push(AXNode {
            value: Some("Volume".into()),
            ..nodes[0].clone()
        });
        assert_eq!(labels.value(&nodes, &proxy).as_deref(), Some("Volume"));
        assert_eq!(labels.scanned, nodes.len());
        nodes.push(nodes[0].clone());
        assert_eq!(
            labels.value(&nodes, &proxy),
            None,
            "empty value needs a fresh title read"
        );
        let mut next = WalkLabels::default();
        assert_eq!(next.value(&[], &proxy), None);
        nodes[1].role = "AXTextField".into();
        assert_eq!(next.value(&nodes[..2], &proxy), None);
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
            element: None,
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
            element: None,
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
            element: None,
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

        // Indexed actionless AXLink omits enabled=false from the tree text while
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
            element: None,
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
            element: None,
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
            title_or_title_element(Some(" ".into()), Some(""), label).as_deref(),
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
            title_or_title_element(Some("Save".into()), None, unread).as_deref(),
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

    #[test]
    fn scope_top_level_candidates_short_circuit_on_deadline_and_unresponsive() {
        use std::time::Duration;

        let start = Instant::now();
        let deadline = start + Duration::from_millis(200);
        let clock = Cell::new(start);
        let mut seen = Vec::new();
        let result: Result<Vec<&str>, AxIpcStop> = collect_top_level_candidates(
            &["w1", "w2", "w3"],
            Some(deadline),
            || clock.get(),
            |item, applied| {
                seen.push((*item, applied));
                clock.set(deadline + Duration::from_millis(1));
                Ok(*item)
            },
        );
        assert_eq!(result, Err(AxIpcStop::Timeout));
        assert_eq!(seen.len(), 1, "must stop inspecting once deadline expires");
        assert!(
            (seen[0].1 - 0.2).abs() < 1e-4,
            "applied timeout was {}",
            seen[0].1
        );

        let mut seen_unresponsive = Vec::new();
        let result: Result<Vec<&str>, AxIpcStop> = collect_top_level_candidates(
            &["w1", "w2"],
            Some(start + Duration::from_secs(5)),
            || start,
            |item, _| {
                seen_unresponsive.push(*item);
                Err(AxIpcStop::AppUnresponsive)
            },
        );
        assert_eq!(result, Err(AxIpcStop::AppUnresponsive));
        assert_eq!(seen_unresponsive, vec!["w1"]);
    }

    #[test]
    fn top_level_window_id_reuses_cached_lookup_once() {
        let mut known = HashMap::new();
        known.insert("win-a", Some(101));
        known.insert("win-unmapped", None);
        assert_eq!(
            resolve_cached_window_id(&"win-a", &known, || {
                panic!("cached window id must not issue a second _AXUIElementGetWindow IPC")
            }),
            Ok(Some(101))
        );
        assert_eq!(
            resolve_cached_window_id(&"win-unmapped", &known, || {
                panic!("cached None must not issue a second _AXUIElementGetWindow IPC")
            }),
            Ok(None)
        );
        let calls = Cell::new(0);
        assert_eq!(
            resolve_cached_window_id(&"win-b", &known, || {
                calls.set(calls.get() + 1);
                Ok(Some(202))
            }),
            Ok(Some(202))
        );
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn mid_node_deadline_stops_secondary_ax_ipcs_and_returns_partial_tree() {
        use cua_driver_core::walk_budget::WalkStop;
        use std::time::Duration;

        let start = Instant::now();
        let deadline = start + Duration::from_millis(50);
        let mut budget = WalkBudget::new(50, 100);
        let mut tree: Walk<'_, &str> = Walk::new(&mut budget, 10);

        // First node completes before the deadline and stays in the partial tree.
        assert!(tree.enter(0, 0));
        let first = run_node_phases(
            Some(deadline),
            || start,
            |_| Ok("AXWindow"),
            |_| {
                tree.push("window-row", 0, Some(0), Some(RowText::default()));
                Ok(true)
            },
            |_| Ok(vec!["child-1"]),
        );
        assert_eq!(first, Ok(Some(vec!["child-1"])));
        assert_eq!(tree.nodes, vec!["window-row"]);

        // Second node exhausts the deadline during NodeAttributes::read:
        // read_row (copy_action_names_checked) and read_children (children_of)
        // must both be skipped, and the walk records WalkStop::Timeout with
        // the earlier node intact.
        assert!(tree.enter(1, 1));
        let clock = Cell::new(start);
        let second: Result<Option<Vec<&str>>, AxIpcStop> = run_node_phases(
            Some(deadline),
            || clock.get(),
            |_| {
                clock.set(deadline + Duration::from_millis(5));
                Ok("AXWebArea")
            },
            |_| panic!("copy_action_names_checked must be skipped after deadline expiry"),
            |_| panic!("children_of must be skipped after deadline expiry"),
        );
        assert_eq!(second, Err(AxIpcStop::Timeout));
        record_ipc_stop(tree.budget, second.unwrap_err());
        tree.mark_incomplete();
        assert_eq!(tree.budget.outcome().stop, Some(WalkStop::Timeout));
        assert_eq!(tree.nodes, vec!["window-row"]);

        // When the deadline expires after read_row/emit_row, the emitted node
        // survives in the partial tree while read_children is skipped.
        let mut budget2 = WalkBudget::new(50, 100);
        let mut tree2: Walk<'_, &str> = Walk::new(&mut budget2, 10);
        assert!(tree2.enter(0, 0));
        let clock2 = Cell::new(start);
        let third: Result<Option<Vec<&str>>, AxIpcStop> = run_node_phases(
            Some(deadline),
            || clock2.get(),
            |_| Ok("AXButton"),
            |_| {
                clock2.set(deadline + Duration::from_millis(1));
                tree2.push("button-row", 0, Some(0), Some(RowText::default()));
                Ok(true)
            },
            |_| panic!("children_of must be skipped once read_row exhausts deadline"),
        );
        assert_eq!(third, Err(AxIpcStop::Timeout));
        assert_eq!(tree2.nodes, vec!["button-row"]);
    }

    #[test]
    fn element_timeout_reset_restores_default_on_normal_and_early_exit() {
        use super::super::responsiveness::MessagingTimeout;
        use std::rc::Rc;
        use std::time::Duration;

        #[derive(Default)]
        struct FakeAx {
            current: Cell<f32>,
        }

        impl MessagingTimeout for FakeAx {
            fn set_messaging_timeout(&self, seconds: f32) {
                self.current.set(seconds);
            }
        }

        enum Mode {
            Normal,
            StopAfterEmit,
            StopInCopyRows,
        }

        let run = |mode: Mode| -> (Rc<FakeAx>, Vec<Rc<FakeAx>>, f32) {
            let start = Instant::now();
            let deadline = start + Duration::from_millis(10);
            let element = Rc::new(FakeAx::default());
            let mut retained = Vec::new();
            let seen_in_scope = Cell::new(-1.0f32);

            let visit = |element: &Rc<FakeAx>, retained: &mut Vec<Rc<FakeAx>>| {
                let timeout_reset = ElementTimeoutReset::new(element.as_ref());
                let clock = Cell::new(start);
                let phase_result = run_node_phases(
                    Some(deadline),
                    || clock.get(),
                    |applied| {
                        element.set_messaging_timeout(applied);
                        seen_in_scope.set(element.current.get());
                        Ok("AXTable")
                    },
                    |_| {
                        retained.push(Rc::clone(element));
                        if matches!(mode, Mode::StopAfterEmit) {
                            clock.set(deadline + Duration::from_millis(1));
                        }
                        Ok(true)
                    },
                    |_| Ok(vec!["child"]),
                );
                let _children = match phase_result {
                    Ok(Some(children)) => children,
                    Ok(None) => Vec::new(),
                    Err(_) => return,
                };
                if matches!(mode, Mode::StopInCopyRows) {
                    element.set_messaging_timeout(MIN_AX_MESSAGING_TIMEOUT_SECONDS);
                    return;
                }
                drop(timeout_reset);
            };

            visit(&element, &mut retained);
            (element, retained, seen_in_scope.get())
        };

        for mode in [Mode::Normal, Mode::StopAfterEmit, Mode::StopInCopyRows] {
            let (element, retained, in_scope) = run(mode);
            assert_eq!(in_scope, MIN_AX_MESSAGING_TIMEOUT_SECONDS);
            assert_eq!(element.current.get(), 0.0);
            assert_eq!(retained.len(), 1);
            assert_eq!(retained[0].current.get(), 0.0);
        }

        let panicked = Rc::new(FakeAx::default());
        let handle = Rc::clone(&panicked);
        let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
            let _reset = ElementTimeoutReset::new(handle.as_ref());
            handle.set_messaging_timeout(MIN_AX_MESSAGING_TIMEOUT_SECONDS);
            panic!("simulated unwind");
        }));
        assert!(caught.is_err());
        assert_eq!(panicked.current.get(), 0.0);
    }

    #[test]
    fn expired_walk_deadline_refuses_node_even_after_node_budget_stop() {
        use cua_driver_core::walk_budget::WalkStop;
        use std::time::Duration;

        let mut budget = WalkBudget::new(60_000, 2);
        let mut tree: Walk<'_, &str> = Walk::new(&mut budget, 10);
        let held = tree.budget.reserve(1);
        assert_eq!(held, 1);
        assert!(tree.enter(0, 0));
        assert!(!tree.enter(1, 1));
        assert_eq!(tree.budget.outcome().stop, Some(WalkStop::NodeBudget));

        // Releasing the sibling's share makes `tree.enter` able to admit
        // again, yet an expired `walk_deadline` must refuse the node.
        tree.budget.release(held);
        let now = Instant::now();
        let expired = now - Duration::from_millis(1);
        assert!(!enter_walk_node(&mut tree, 0, 0, Some(expired), now));
        assert!(!tree.complete);
        assert_eq!(tree.budget.outcome().nodes_visited, 1);

        // When no prior stop was recorded, expiry records `WalkStop::Timeout`
        // and marks the walk incomplete without admitting the node.
        let mut fresh_budget = WalkBudget::new(60_000, 2);
        let mut fresh_tree: Walk<'_, &str> = Walk::new(&mut fresh_budget, 10);
        assert!(!enter_walk_node(&mut fresh_tree, 0, 0, Some(expired), now));
        assert!(!fresh_tree.complete);
        assert_eq!(fresh_tree.budget.outcome().nodes_visited, 0);
        assert_eq!(fresh_tree.budget.outcome().stop, Some(WalkStop::Timeout));
    }

    #[test]
    fn a_snapshot_walk_never_grants_itself_a_second_budget() {
        // The recorder stops waiting for a state walk at timeout_ms plus a
        // 1 s grace. An interactive read may take a fresh timeout_ms after
        // the Chromium page-tree wait or a launch wait; a snapshot may not.
        use std::time::Duration;

        assert_eq!(
            WalkPacing::Interactive.web_content_wait(),
            super::super::enablement::WebContentWaitBudget::FullWindow,
            "an agent's read keeps the full page-tree wait"
        );
        assert_eq!(
            WalkPacing::Snapshot.web_content_wait(),
            super::super::enablement::WebContentWaitBudget::Snapshot
        );

        let limit = Duration::from_secs(1);
        let t0 = Instant::now();
        let first = Some(t0 + limit);
        let after_setup = t0 + Duration::from_millis(600);
        for (pacing, expected_setup, expected_walk) in [
            (
                WalkPacing::Interactive,
                Some(after_setup + limit),
                Some(after_setup + limit),
            ),
            (WalkPacing::Snapshot, first, first),
        ] {
            let hard = pacing.hard_deadline(first);
            let mut waited_for_enablement = false;
            let refreshed = deadline_after_enablement(
                ChromiumEnablement::WebContentTimedOut,
                first,
                Some(limit),
                &mut waited_for_enablement,
                after_setup,
            )
            .expect("an enablement wait does not fail closed");
            let setup = within_hard_deadline(refreshed, hard);
            assert_eq!(setup, expected_setup, "{pacing:?} setup deadline");
            // A launch wait also ran: the interactive walk gets a fresh
            // timeout_ms, the snapshot still ends at its first deadline.
            let walk = within_hard_deadline(
                walk_deadline_for(setup, Some(limit), t0, true, true, after_setup),
                hard,
            );
            assert_eq!(walk, expected_walk, "{pacing:?} walk deadline");
        }

        assert_eq!(within_hard_deadline(None, None), None);
        assert_eq!(within_hard_deadline(None, first), first);
        assert_eq!(within_hard_deadline(first, None), first);
    }

    #[test]
    fn chromium_enablement_wait_grants_fresh_budget_to_top_level_and_walk() {
        use std::time::Duration;

        let limit = Duration::from_secs(1);
        let time_limit = Some(limit);

        for outcome in [
            ChromiumEnablement::WebContentTimedOut,
            ChromiumEnablement::Waited,
        ] {
            let t0 = Instant::now();
            let initial_deadline = Some(t0 + limit);
            let after_wait = t0 + limit;

            // Without refreshing the deadline, `copy_top_level` would time out
            // immediately with 0 nodes once the web-content wait spent 1000 ms.
            let starved: Result<(), AxIpcStop> = run_deadline_step(
                initial_deadline,
                after_wait,
                AX_MESSAGING_TIMEOUT_SECONDS,
                |_| panic!("expired initial deadline must refuse AX IPC"),
            );
            assert_eq!(starved, Err(AxIpcStop::Timeout));

            let mut waited_for_enablement = false;
            let refreshed = deadline_after_enablement(
                outcome,
                initial_deadline,
                time_limit,
                &mut waited_for_enablement,
                after_wait,
            )
            .expect("enablement wait must not fail closed");
            assert!(waited_for_enablement);
            assert_eq!(refreshed, Some(after_wait + limit));

            // `copy_top_level`, window scoping, and the walk all receive the
            // refreshed 1000 ms budget, still clamped to `limit`.
            let top_applied =
                run_deadline_step(refreshed, after_wait, AX_MESSAGING_TIMEOUT_SECONDS, Ok)
                    .expect("copy_top_level must receive fresh clamped budget");
            assert!((top_applied - 1.0).abs() < 1e-4, "got {top_applied}");

            let scoped = collect_top_level_candidates(
                &["browser-window"],
                refreshed,
                || after_wait,
                |item, applied| {
                    assert!((applied - 1.0).abs() < 1e-4, "got {applied}");
                    Ok(*item)
                },
            )
            .expect("window scoping must succeed under refreshed deadline");
            assert_eq!(scoped, vec!["browser-window"]);

            let walk_deadline = walk_deadline_for(
                refreshed,
                time_limit,
                t0,
                false,
                waited_for_enablement,
                after_wait,
            );
            assert_eq!(walk_deadline, refreshed);

            let mut budget = WalkBudget::new(1_000, 50);
            let mut tree: Walk<'_, &str> = Walk::new(&mut budget, 10);
            assert!(enter_walk_node(&mut tree, 0, 0, walk_deadline, after_wait));
            let visited = run_node_phases(
                walk_deadline,
                || after_wait,
                |applied| {
                    assert!((applied - 1.0).abs() < 1e-4, "got {applied}");
                    Ok("AXTextField")
                },
                |_| {
                    tree.push("omnibox", 0, Some(0), Some(RowText::default()));
                    Ok(false)
                },
                |_| Ok(Vec::<&str>::new()),
            );
            assert_eq!(visited, Ok(None));
            assert_eq!(tree.nodes, vec!["omnibox"]);
            assert_eq!(tree.budget.outcome().stop, None);
            assert_eq!(tree.budget.outcome().nodes_visited, 1);

            // A second waited outcome in the same walk never extends the
            // deadline a second time.
            let later = after_wait + Duration::from_millis(400);
            assert_eq!(
                deadline_after_enablement(
                    outcome,
                    refreshed,
                    time_limit,
                    &mut waited_for_enablement,
                    later,
                ),
                Ok(refreshed),
                "enablement budget refresh must apply at most once"
            );
        }

        // Immediate enablement keeps the original setup deadline untouched.
        let t0 = Instant::now();
        let initial_deadline = Some(t0 + limit);
        let mut waited_for_enablement = false;
        assert_eq!(
            deadline_after_enablement(
                ChromiumEnablement::Immediate,
                initial_deadline,
                time_limit,
                &mut waited_for_enablement,
                t0 + limit,
            ),
            Ok(initial_deadline)
        );
        assert!(!waited_for_enablement);

        // Node-only walks (`time_limit = None`) stay unbounded by wall clock.
        assert_eq!(
            deadline_after_enablement(
                ChromiumEnablement::WebContentTimedOut,
                None,
                None,
                &mut waited_for_enablement,
                t0,
            ),
            Ok(None)
        );

        // When both launch-wait and enablement wait ran, total wall-clock
        // budget stays capped at `2 * timeout_ms` instead of stacking to 3x,
        // while a brief enablement wait still lets the walk get its full
        // `timeout_ms` after launch-wait completes.
        let total_cap = t0 + limit * 2;
        let brief_refreshed = Some(t0 + Duration::from_millis(50) + limit);
        let after_launch = t0 + Duration::from_millis(900);
        assert_eq!(
            walk_deadline_for(brief_refreshed, time_limit, t0, true, true, after_launch),
            Some(after_launch + limit)
        );
        let late_refreshed = Some(t0 + limit * 2);
        let after_slow_top_level = t0 + Duration::from_millis(1_800);
        assert_eq!(
            walk_deadline_for(
                late_refreshed,
                time_limit,
                t0,
                true,
                true,
                after_slow_top_level
            ),
            Some(total_cap)
        );
    }

    #[test]
    fn chromium_enablement_ipc_stop_fails_closed_without_refreshing_deadline() {
        use cua_driver_core::walk_budget::WalkStop;
        use std::time::Duration;

        let limit = Duration::from_secs(1);
        for (stop, expected_walk_stop) in [
            (AxIpcStop::AppUnresponsive, WalkStop::AppUnresponsive),
            (AxIpcStop::Timeout, WalkStop::Timeout),
        ] {
            let t0 = Instant::now();
            let setup_deadline = Some(t0 + limit);
            let mut waited_for_enablement = false;
            let err = deadline_after_enablement(
                ChromiumEnablement::Stopped(stop),
                setup_deadline,
                Some(limit),
                &mut waited_for_enablement,
                t0 + limit,
            )
            .expect_err("real AxIpcStop must propagate fail-closed");
            assert_eq!(err, stop);
            assert!(!waited_for_enablement);

            let mut launch_wait = LaunchWait::new(Some(limit));
            let mut waited_for_launch = false;
            let mut budget = WalkBudget::new(1_000, 50);
            // Pid 0 is never a launching app (see `ax::launch::tests`).
            let pause = finish_setup_stop(
                0,
                Some(1),
                err,
                t0,
                setup_deadline,
                &mut launch_wait,
                &mut waited_for_launch,
                &mut budget,
            );
            assert_eq!(pause, None);
            assert!(!waited_for_launch);
            assert_eq!(budget.outcome().stop, Some(expected_walk_stop));
            assert_eq!(budget.outcome().nodes_visited, 0);
        }
    }
}
