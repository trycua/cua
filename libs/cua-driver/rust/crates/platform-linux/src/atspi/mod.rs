// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AT-SPI accessibility tree walking for Linux.
//!
//! AT-SPI2 is exposed over D-Bus. We talk to it natively in Rust via the
//! `atspi` crate (zbus) — no Python, `pyatspi`, or GObject-introspection
//! typelibs are required at runtime. The async zbus calls run on a shared
//! background Tokio runtime; the public functions stay synchronous because
//! callers invoke them inside `tokio::task::spawn_blocking`.
//!
//! When the AT-SPI bus is unavailable (or the app exposes no a11y tree) we
//! fall back to a minimal X11 property tree (window title + role) via x11rb.

use self::snapshot as cache;
use anyhow::Result;
use cua_driver_core::accessibility::{Frame, Node};

pub mod native;
pub mod snapshot;
pub use native::ensure_listener_active;
pub use native::InputMayHaveLanded;
pub(crate) use native::WrittenEditable;
pub use snapshot::Snapshots;

/// Whether `error` reports AT-SPI input that was sent and may have taken
/// effect ([`InputMayHaveLanded`]). Such input must not be sent again by
/// another route, and the result must not say that nothing was delivered.
pub fn input_may_have_landed(error: &anyhow::Error) -> bool {
    error.is::<InputMayHaveLanded>()
}

/// The outcome of an action whose effect the caller reads back from the UI
/// before deciding anything. One that failed after it was sent may have
/// acted, so it counts as sent and the readback decides; a refusal there
/// would hide what it did. Other errors are returned.
pub fn action_sent<T>(result: Result<T>) -> Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(error) if input_may_have_landed(&error) => {
            tracing::debug!("action may have acted, reading it back: {error:#}");
            Ok(())
        }
        Err(error) => Err(error),
    }
}

#[cfg(test)]
#[test]
fn an_action_that_may_have_acted_is_read_back_not_refused() {
    let sent = anyhow::Error::new(InputMayHaveLanded(
        "doAction failed: raised after acting".into(),
    ));
    assert!(action_sent(Err::<(), _>(sent.context("the exact checkbox action"))).is_ok());
    assert!(action_sent(Ok(("click".to_owned(), false, false))).is_ok());
    let unsent = action_sent(Err::<(), _>(anyhow::anyhow!("no Action interface")));
    assert_eq!(unsent.unwrap_err().to_string(), "no Action interface");
}

/// Stable address on one AT-SPI bus connection, including the owning frame.
/// Unique bus names prevent a restarted process from reusing an observed path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AtspiIdentity {
    pub bus_name: String,
    pub path: String,
    pub frame_bus_name: String,
    pub frame_path: String,
}

#[derive(Clone, Debug)]
pub struct AtspiNode {
    pub element_index: Option<usize>,
    pub role: String,
    pub name: Option<String>,
    pub value: Option<String>,
    /// Checked state when AT-SPI marks the control `CHECKABLE`
    /// (`true`, `false`, or `"mixed"` for `INDETERMINATE`).
    pub checked: Option<cua_driver_contract::CheckedState>,
    /// Expanded state when AT-SPI marks the control `EXPANDABLE`.
    pub expanded: Option<bool>,
    /// Enabled state when the accessibility backend returned a state set.
    pub enabled: Option<bool>,
    /// Selection state for selectable controls (not conflated with `checked` on
    /// checkboxes).
    pub selected: Option<bool>,
    /// Keyboard-focus state when the native AT-SPI state set is available.
    /// Browser consent uses this as structural contradiction evidence; it is
    /// never inferred from a localized accessible name.
    pub focused: Option<bool>,
    pub description: Option<String>,
    /// Exact document URI reported by the AT-SPI Document interface. Unlike a
    /// localized title or accessible name, this identifies the rendered page.
    pub document_uri: Option<String>,
    pub actions: Vec<String>,
    /// For AT-SPI: element_key = element_index as u64.
    /// For X11 fallback: element_key = xid.
    pub element_key: u64,
    pub identity: Option<AtspiIdentity>,
    /// Depth in the markdown tree (0 = top-level window child).
    /// Defaults to 0 when not tracked (e.g. X11 fallback path).
    pub depth: usize,
    /// `element_index` of the nearest actionable ancestor, if any.
    /// Mirrors what the markdown indent shows.
    pub parent_element_index: Option<usize>,
    /// True when the native AT-SPI walker observed this node below renderer
    /// web content. Browser-owned consent UI must never match such nodes.
    pub in_web_content: bool,
    /// D-Bus identity of the node (bus name, object path) for a native AT-SPI
    /// walk; `None` for the X11 property fallback and test fixtures. Lets a
    /// later per-index action re-open the exact object from a cached snapshot.
    pub object_ref: Option<native::ObjectRef>,
}

impl AtspiNode {
    pub(crate) fn role_is(&self, accepted: &[&str]) -> bool {
        let role = self.role.trim();
        accepted
            .iter()
            .any(|candidate| role.eq_ignore_ascii_case(candidate))
    }

    pub(crate) fn row(&self, bounds: Option<(i32, i32, u32, u32)>) -> Node<'_> {
        // A sibling ordinal disambiguates otherwise unnamed value controls.
        // Neither the ordinal nor the numeric value is the control's name.
        let description = self.description.as_deref();
        let unlabelled = self.name.is_none()
            && description
                .is_some_and(|d| d.starts_with(crate::atspi::native::UNLABELLED_NOTE_PREFIX));
        Node {
            index: self.element_index,
            discovery_only: self.snapshot_address().is_none(),
            role: &self.role,
            depth: self.depth,
            parent: self.parent_element_index,
            in_web_content: self.in_web_content,
            label: self.name.as_deref().or(description.filter(|_| !unlabelled)),
            unlabelled,
            description: description.filter(|d| !d.is_empty()),
            value: self.value.as_deref(),
            enabled: self.enabled,
            selected: self.selected,
            checked: self.checked,
            expanded: self.expanded,
            actions: &self.actions,
            frame: bounds.map(|(x, y, w, h)| Frame::Pixels(x, y, w, h)),
            ..Default::default()
        }
    }

    /// Index and proven AT-SPI identity required for membership in
    /// [`snapshot::AtspiSnapshot`]. Nodes missing either (such as X11 property
    /// fallback rows or AT-SPI nodes whose well-known bus owner could not be
    /// pinned) are discovery-only and must not receive an `element_token`.
    pub(crate) fn snapshot_address(&self) -> Option<(usize, &AtspiIdentity)> {
        Some((self.element_index?, self.identity.as_ref()?))
    }
}

#[derive(Default)]
pub struct AtspiTreeResult {
    pub tree_markdown: String,
    pub nodes: Vec<AtspiNode>,
    /// Display-only rows of a native walk, unfiltered by `query`. Empty for
    /// the X11 property fallback, which observes none.
    pub observations: Vec<cua_driver_contract::WindowObservation>,
    pub bounds: Vec<(usize, i32, i32, u32, u32)>,
    /// True only for a native AT-SPI walk. The X11 property fallback is a
    /// partial discovery aid and must not prove verification predicates.
    pub trusted: bool,
    /// Machine-readable reason when a native walk failed in a way that is more
    /// specific than ordinary AT-SPI unavailability.
    pub degraded_reason: Option<String>,
    /// True when a caller-supplied `xid` was proven to correspond to exactly one
    /// of the application's top-levels, so these nodes are that window's and no
    /// other's. AT-SPI publishes one tree per process, so an application-scoped
    /// snapshot of a multi-window app carries every window's controls; callers
    /// that act on behalf of an exact native window must require this.
    pub window_scoped: bool,
    /// True when the walk stopped before exhausting the application's tree
    /// (deadline, node budget, unresponsive app, application lookup timeout).
    /// `nodes` is then a pre-order *prefix* of the real tree: every index in it
    /// is valid, but elements after the cut are simply absent.
    pub truncated: bool,
    /// Machine-readable reason when `truncated`: `timeout`, `node_budget`,
    /// `app_unresponsive`, `app_lookup_timeout`, `huge_container`.
    pub truncation_reason: Option<String>,
    /// Nodes fully visited by the native walk (0 for the fallback tree).
    pub nodes_visited: usize,
    /// Nodes discovered but not visited when the walk stopped (lower bound).
    pub nodes_pending: usize,
    /// False when the bounds phase ran out of time; some indexed elements then
    /// carry no frame even though they exist.
    pub bounds_complete: bool,
    /// Set when the walk finished but deliberately published no frames
    /// (compositor identity unproven, or niri client-side decoration margins).
    /// `bounds_complete` can still be true; element_token actions still work.
    pub frame_suppressed: Option<String>,
    /// True when a Chromium/Electron AT-SPI wake or initial `DocumentWeb`
    /// settle did not finish within the budget, so the tree may hold browser
    /// chrome only.
    pub web_content_pending: bool,
    /// Wall time the native snapshot took (walk + bounds), in milliseconds.
    pub elapsed_ms: u128,
}

/// Total budget for callers that did not ask for one (browser flows and
/// `walk_tree`). Bounds the WHOLE operation including retries —
/// previously the cold-registry retry loop could take 4 × 25 s.
pub const DEFAULT_WALK_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(25);

impl AtspiTreeResult {
    pub(crate) fn kwin_unavailable(elapsed: std::time::Duration) -> Self {
        Self {
            degraded_reason: Some(
                "atspi_window_unscoped: could not match a unique KWin accessibility frame".into(),
            ),
            // Withholding the tree is not a bounds timeout.
            bounds_complete: true,
            elapsed_ms: elapsed.as_millis(),
            ..Self::default()
        }
    }

    /// Why the window's tree was withheld, if it was. Its missing nodes then
    /// say nothing about what the window shows.
    pub(crate) fn withheld(&self) -> Option<&str> {
        self.degraded_reason
            .as_deref()
            .filter(|reason| reason.starts_with("atspi_window_unscoped:"))
    }

    /// `max_elements` caps a `query` read's matching rows, as the walk
    /// counted them; the filter cuts any the walk could not count in time
    /// (an unlabelled control's "of M" total) and says the tree was cut.
    fn from_walked(
        walked: native::WalkedTree,
        query: Option<&str>,
        max_elements: Option<usize>,
    ) -> Self {
        let (md, cut) = match query {
            Some(q) => cua_driver_core::element_query::filter_rows(
                &walked.rows,
                &cua_driver_core::element_query::Query::parse(q),
                max_elements.unwrap_or(usize::MAX),
            ),
            None => (
                cua_driver_core::accessibility::walk::render_lines(&walked.rows),
                false,
            ),
        };
        let (truncated, truncation_reason, nodes_visited, nodes_pending) = match &walked.truncation
        {
            Some(t) => (true, Some(t.reason.to_owned()), t.visited, t.pending),
            None if cut => (true, Some("node_budget".to_owned()), walked.nodes.len(), 0),
            None => (false, None, walked.nodes.len(), 0),
        };
        AtspiTreeResult {
            tree_markdown: md,
            nodes: walked.nodes,
            observations: walked.observations,
            bounds: walked.bounds,
            trusted: true,
            degraded_reason: None,
            window_scoped: walked.window_scoped,
            truncated,
            truncation_reason,
            nodes_visited,
            nodes_pending,
            bounds_complete: walked.bounds_complete,
            frame_suppressed: walked.bounds_suppressed,
            web_content_pending: walked.web_content_pending,
            elapsed_ms: walked.elapsed.as_millis(),
        }
    }
}

/// Walk the AT-SPI tree for a window identified by (pid, xid).
/// Falls back to a minimal X11 property tree if AT-SPI is unavailable.
pub fn walk_tree(pid: u32, xid: u64, query: Option<&str>) -> AtspiTreeResult {
    walk_tree_bounded(pid, xid, query, None, None)
}

/// Best-effort accessibility snapshot for synchronous trajectory evidence.
///
/// Recording brackets an action with before/after captures, so it must use a
/// smaller budget than the transport's tool-call deadline. Unlike the
/// interactive tree walker, evidence capture makes one attempt and accepts an
/// unavailable tree when the target renderer is blocked.
pub(crate) fn walk_tree_for_recording(
    pid: u32,
    xid: u64,
    timeout: std::time::Duration,
) -> AtspiTreeResult {
    let started = std::time::Instant::now();
    if let Ok(Some(walked)) =
        native::walk_tree_bounded_with_timeout(pid, xid, None, None, None, timeout)
    {
        if !walked.rows.is_empty() {
            return AtspiTreeResult::from_walked(walked, None, None);
        }
    }
    if crate::wayland::kwin_capture::listed(xid) {
        return AtspiTreeResult::kwin_unavailable(started.elapsed());
    }
    walk_via_x11_properties(xid, None)
}

/// Walk the AT-SPI tree with caller-supplied caps. `None` for either cap
/// means "use the walker's built-in default" (5 000 nodes; unlimited depth).
/// These caps protect against Electron / large web apps that
/// produce 10k+ element trees and blow context windows.
pub fn walk_tree_bounded(
    pid: u32,
    xid: u64,
    query: Option<&str>,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
) -> AtspiTreeResult {
    walk_tree_bounded_within(
        pid,
        xid,
        query,
        max_elements,
        max_depth,
        DEFAULT_WALK_TIMEOUT,
    )
}

/// A window can expose just one button, or only static text. The indexed
/// node count excludes display rows, including the window itself. Any row
/// below a top-level window proves the bridge has already published children.
fn root_only(tree: &native::WalkedTree) -> bool {
    tree.nodes.len() <= 1 && tree.rows.iter().all(|(depth, _)| *depth == 0)
}

/// Whether to return this walk rather than try again. An empty walk never
/// settles, not even on the last attempt: on KWin it means that no frame
/// matched the window, which a cold bridge may not have published yet.
fn walk_settled(tree: &native::WalkedTree, is_last: bool) -> bool {
    !tree.rows.is_empty() && (!root_only(tree) || tree.truncation.is_some() || is_last)
}

/// [`walk_tree_bounded`] with an explicit wall-clock budget for the WHOLE
/// operation: the cold-registry retry loop, the tree walk and the bounds
/// phase all share `timeout`. A walk that runs out of budget returns the
/// partial tree with `truncated = true` rather than nothing.
pub fn walk_tree_bounded_within(
    pid: u32,
    xid: u64,
    query: Option<&str>,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    timeout: std::time::Duration,
) -> AtspiTreeResult {
    // Native AT-SPI (most complete). On a COLD launch the Qt6 (and some GTK)
    // AT-SPI bridge registers lazily — the first walk against a freshly
    // launched app can come back with just the root window (element_count=1,
    // no children) because `org.a11y.atspi.Registry` hasn't finished
    // enumerating the app's tree yet. Retry a few times with a short backoff
    // while the tree is suspiciously root-only, so the first get_window_state
    // after launch returns the real tree instead of an empty one. See #1927.
    // Every retry runs against what is LEFT of the caller's budget.
    const MAX_ATTEMPTS: usize = 4;
    const RETRY_BACKOFF: std::time::Duration = std::time::Duration::from_millis(150);
    let started = std::time::Instant::now();
    let kwin = crate::wayland::kwin_capture::listed(xid);
    // A popup never matches a frame, so there is nothing to wait for.
    if crate::wayland::kwin_capture::popup_owner(xid).is_some() {
        return AtspiTreeResult::kwin_unavailable(started.elapsed());
    }
    let mut native_failure = None;
    let mut last_partial: Option<native::WalkedTree> = None;
    for attempt in 0..MAX_ATTEMPTS {
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            break;
        }
        match native::walk_tree_bounded_with_timeout(
            pid,
            xid,
            query,
            max_elements,
            max_depth,
            remaining,
        ) {
            Ok(Some(walked)) => {
                // Only retry a possible cold bridge. Keep partial results
                // and honor the original budget even for a root-only walk.
                let is_last = attempt == MAX_ATTEMPTS - 1
                    || timeout.saturating_sub(started.elapsed()) <= RETRY_BACKOFF;
                if walk_settled(&walked, is_last) {
                    return AtspiTreeResult::from_walked(walked, query, max_elements);
                }
                if walked.truncation.is_some() {
                    // Out of time before the application even answered.
                    last_partial = Some(walked);
                    break;
                }
                if !walked.rows.is_empty() {
                    last_partial = Some(walked);
                }
            }
            Ok(None) => {}
            Err(error) => native_failure = Some(error.to_string()),
        }
        if attempt < MAX_ATTEMPTS - 1 {
            std::thread::sleep(RETRY_BACKOFF);
        }
    }
    if let Some(walked) = last_partial {
        if !walked.rows.is_empty() || walked.truncation.is_some() {
            let mut result = AtspiTreeResult::from_walked(walked, query, max_elements);
            if result.nodes.is_empty() {
                if kwin {
                    result.trusted = false;
                    result.degraded_reason =
                        Some(unanswered_reason(result.truncation_reason.as_deref()));
                    return result;
                }
                // Nothing came back in time: the X11 property tree is the
                // best discovery aid, but say WHY it is all we have.
                let mut fallback = walk_via_x11_properties(xid, query);
                fallback.truncated = true;
                fallback.truncation_reason = result.truncation_reason.take();
                fallback.elapsed_ms = started.elapsed().as_millis();
                fallback.degraded_reason =
                    Some(unanswered_reason(fallback.truncation_reason.as_deref()));
                return fallback;
            }
            return result;
        }
    }

    if kwin {
        return AtspiTreeResult::kwin_unavailable(started.elapsed());
    }
    // Fallback: X11 window properties as minimal tree.
    let mut fallback = walk_via_x11_properties(xid, query);
    fallback.elapsed_ms = started.elapsed().as_millis();
    fallback.degraded_reason = empty_walk_reason(native_failure, pid);
    fallback
}

/// Why a walk that ran out of time has no nodes, and what to do about it.
fn unanswered_reason(truncation_reason: Option<&str>) -> String {
    match truncation_reason {
        Some("app_unresponsive") => {
            "atspi_app_unresponsive: the application is registered with AT-SPI but did not \
             answer GetChildren; its accessibility bridge may still be initialising \
             (LibreOffice does this on first launch) - retry after a moment or with a larger \
             timeout_ms"
        }
        _ => {
            "atspi_walk_timed_out: the application did not answer AT-SPI within timeout_ms; \
             retry with a larger timeout_ms"
        }
    }
    .to_owned()
}

/// Why a walk came back with no tree: the walk's own failure, else what the
/// process's environment can explain.
fn empty_walk_reason(native_failure: Option<String>, pid: u32) -> Option<String> {
    native_failure
        .map(|error| format!("atspi_walk_failed: {error}"))
        .or_else(|| process_bridge_reason(pid))
}

/// `NO_AT_BRIDGE=1` in a process's environment, as a reason. Electron sets it
/// for itself, so anything started from an Electron terminal or agent host
/// inherits it. GTK3 and other apps using at-spi2-atk then stay off the
/// accessibility bus. GTK4 and Qt ignore it (measured on KWin 6.6.6), so this
/// says what the variable does, not that this process stayed off.
fn bridge_disabled_reason(environ: &[u8]) -> Option<String> {
    environ
        .split(|&byte| byte == 0)
        .any(|entry| entry == b"NO_AT_BRIDGE=1")
        .then(|| {
            "atspi_bridge_disabled: the target runs with NO_AT_BRIDGE=1, which keeps GTK3 and \
             other ATK apps off the accessibility bus. Start it with launch_app, or with that \
             variable unset, to get its tree."
                .to_owned()
        })
}

fn process_bridge_reason(pid: u32) -> Option<String> {
    let environ = std::fs::read(format!("/proc/{pid}/environ")).ok()?;
    bridge_disabled_reason(&environ)
}

/// Why no list shows a window for `pid`, when its environment can explain it.
/// Only on Wayland: there a window that stays off the accessibility bus can have
/// no attested pid. An X11 window is listed whatever the variable says.
pub fn unlisted_window_note(pid: u32) -> Option<String> {
    crate::wayland::is_wayland()
        .then(|| process_bridge_reason(pid))
        .flatten()
}

/// The error for a pid with no window to choose. Blocks, so call it off the
/// async runtime.
pub fn no_windows_error(pid: u32) -> String {
    let note = unlisted_window_note(pid)
        .filter(|_| crate::wayland::list_windows_dispatch(Some(pid)).is_empty());
    no_windows_message(pid, note)
}

fn no_windows_message(pid: u32, note: Option<String>) -> String {
    let advice = format!("No windows found for pid {pid}. Provide window_id.");
    match note {
        Some(note) => format!("{advice} {note}"),
        None => advice,
    }
}

/// Perform the first advertised action on element `idx` within pid's app tree.
/// Returns `Ok((action_name, suspected_noop, unacknowledged))` on success —
/// `suspected_noop` is true when the actuated node looked like a silent
/// no-op (a passive display role, or no advertised action), so the caller
/// can surface `effect: "suspected_noop"`. `unacknowledged` is true when the
/// `doAction` D-Bus reply never arrived in time: the toolkit may still be
/// processing the request (e.g. behind a nested dialog loop), so neither
/// acceptance nor effect is known — the caller must report this as
/// `unverifiable` with an explicit note, never as a plain confirmed/dispatched
/// success.
pub fn perform_action(pid: u32, idx: usize) -> Result<(String, bool, bool)> {
    if let Some(observed) = cache::cached_element(pid, None, idx) {
        return TokenElement::new(idx, observed, false).act(
            |object| native::perform_action_ref(crate::input::Request::default(), object),
            |idx| native::perform_action(pid, idx),
        );
    }
    native::perform_action(pid, idx)
}

pub fn perform_action_walked(
    req: crate::input::Request<'_>,
    pid: u32,
    xid: u64,
    node: &AtspiNode,
) -> Result<(String, bool, bool)> {
    let (identity, object_ref) = walked_object(node)?;
    require_window_element(pid, xid, WindowElement::Identity(identity))?;
    native::perform_action_ref(req, object_ref)
}

/// The proven identity and the D-Bus object of a walked node: what an action
/// on that node addresses.
fn walked_object(node: &AtspiNode) -> Result<(AtspiIdentity, &native::ObjectRef)> {
    match (&node.identity, &node.object_ref) {
        (Some(identity), Some(object_ref)) => Ok((identity.clone(), object_ref)),
        _ => Err(anyhow::anyhow!(
            "the walked element has no proven AT-SPI identity"
        )),
    }
}

/// [`perform_action`] on the exact object a snapshot observed. Never re-walks
/// or retargets by index: when the object is gone the error downcasts to
/// [`native::CachedElementGone`] so the caller can refuse as stale.
pub fn perform_action_observed(
    req: crate::input::Request<'_>,
    element: &cache::CachedElement,
) -> Result<(String, bool, bool)> {
    let Some(object_ref) = element.object_ref.as_ref() else {
        return Err(
            native::CachedElementGone("observed element has no D-Bus address".into()).into(),
        );
    };
    native::perform_action_ref(req, object_ref)
}

/// Whether the exact object a snapshot observed is on screen right now
/// (its own state set carries `Showing`). Never re-walks.
pub fn element_showing_observed(element: &cache::CachedElement) -> Result<bool> {
    let Some(object_ref) = element.object_ref.as_ref() else {
        return Err(
            native::CachedElementGone("observed element has no D-Bus address".into()).into(),
        );
    };
    native::element_showing_ref(object_ref)
}

/// Whether the exact object a snapshot observed is enabled right now. `None`
/// when it exposes no state set. Never re-walks.
pub fn element_enabled_observed(element: &cache::CachedElement) -> Result<Option<bool>> {
    let Some(object_ref) = element.object_ref.as_ref() else {
        return Err(
            native::CachedElementGone("observed element has no D-Bus address".into()).into(),
        );
    };
    native::element_enabled_ref(object_ref)
}

/// Give an indexed AT-SPI element keyboard focus without activating its window.
pub fn focus_element(pid: u32, idx: usize) -> Result<bool> {
    if let Some(observed) = cache::cached_element(pid, None, idx) {
        return focus_token(
            crate::input::Request::default(),
            pid,
            &TokenElement::new(idx, observed, false),
        );
    }
    native::focus_element(crate::input::Request::default(), pid, idx)
}

pub use native::ScrollProgress;

pub fn scroll_element(
    pid: u32,
    idx: usize,
    direction: &str,
    amount: usize,
    by: cua_driver_contract::ScrollBy,
) -> Result<ScrollProgress> {
    native::scroll_element(pid, &WindowElement::Index(idx), direction, amount, by)
}

/// Enumerate top-level windows from the AT-SPI registry. The window-listing
/// fallback for Wayland compositors without `zwlr_foreign_toplevel_management`
/// (GNOME Mutter / KDE KWin), where native apps have no X11 XID. Returns one
/// entry per application top-level frame with a synthetic, stable `xid` that
/// round-trips into the by-pid AT-SPI element flow. See [`native::list_windows`].
pub fn list_windows(filter_pid: Option<u32>) -> Vec<crate::x11::WindowInfo> {
    native::list_windows(filter_pid)
}

/// Fallible AT-SPI top-level window enumeration, returning an error when the
/// accessibility bus cannot be reached, its registry fails, or the walk times
/// out.
pub fn list_windows_checked(
    filter_pid: Option<u32>,
) -> anyhow::Result<Vec<crate::x11::WindowInfo>> {
    native::list_windows_checked(filter_pid)
}

/// Resolve a window-local pixel to the actionable AT-SPI element at that point
/// and perform its primary action — the no-focus-steal way to land a *pixel*
/// click on toolkits (GTK) that drop synthetic X11 pointer events. Returns
/// `Ok(Some(action))` when an element was actuated, `Ok(None)` when no
/// actionable element covers the point (caller falls back to the X11 path).
pub fn perform_action_at_point(pid: u32, win_x: i32, win_y: i32) -> Result<Option<AtPointHit>> {
    perform_action_at_point_in(
        crate::input::Request::default(),
        pid,
        0,
        win_x,
        win_y,
        false,
    )
}

pub use native::is_focus_taking_role;
pub use native::AtPointHit;

/// [`perform_action_at_point`] for a known window, in three rungs that never
/// re-walk the tree first:
/// 1. the frames cached by the last `get_window_state` snapshot of (pid, xid);
/// 2. the toolkit's own `Component.GetAccessibleAtPoint` descent (O(depth));
/// 3. the historical bounded full-walk hit-test (last resort, short budget).
///
/// `skip_focus_roles`: the caller has a real pointer route to fall back to, so
/// an entry / spin button / table cell under the point (whose `doAction` does
/// not give it the keyboard focus a following `type_text` needs) is left
/// alone and `Ok(None)` is returned; see [`is_focus_taking_role`].
pub fn perform_action_at_point_in(
    req: crate::input::Request<'_>,
    pid: u32,
    xid: u64,
    win_x: i32,
    win_y: i32,
    skip_focus_roles: bool,
) -> Result<Option<AtPointHit>> {
    if xid != 0 {
        if let Some((ox, oy)) = native::x11_window_origin(xid) {
            if let Some(popup) = crate::input::popup_under_screen_point(win_x + ox, win_y + oy) {
                if popup.window != xid {
                    // A popup menu / popover covers the point. The window's
                    // own accessibles under it are not what the caller sees;
                    // the real pointer press reaches the popup item (or the
                    // caller names the popup as window_id and lands here
                    // with popup.window == xid).
                    tracing::debug!(
                        "point ({}, {}) is under {}; skipping the AT-SPI at-point tier for window {xid}",
                        win_x + ox,
                        win_y + oy,
                        popup.describe()
                    );
                    return Ok(None);
                }
            }
            if let Some((idx, element)) = cache::hit_test(pid, xid, win_x + ox, win_y + oy) {
                if skip_focus_roles && is_focus_taking_role(&element.role) {
                    return Ok(None);
                }
                if native::is_container_role(&element.role)
                    || native::is_web_document_role(&element.role)
                {
                    // The cached snapshot's smallest covering element is a
                    // container (list / icon view / pane): its activation
                    // opens the current selection, not the item under the
                    // point. Let the live hit-test find the item.
                    tracing::debug!(
                        "cached hit-test element {idx} (pid {pid}) is a {} container; skipping",
                        element.role
                    );
                } else if let Some(object_ref) = element.object_ref {
                    match native::perform_action_ref(req, &object_ref) {
                        Ok((action, _, _)) => {
                            return Ok(Some(AtPointHit::fired(
                                action,
                                element.role.clone(),
                                String::new(),
                                object_ref.path.clone(),
                            )))
                        }
                        Err(error) if input_may_have_landed(&error) => return Err(error),
                        Err(error) => tracing::debug!(
                            "cached hit-test element {idx} (pid {pid}) failed: {error:#}"
                        ),
                    }
                }
            }
        }
    }
    walk_unless_fired(
        native::perform_action_at_point_in(req, pid, xid, win_x, win_y, skip_focus_roles),
        || native::perform_action_at_point(req, pid, win_x, win_y, skip_focus_roles),
    )
}

/// The `GetAccessibleAtPoint` tier's outcome decides whether the full-walk
/// tier runs. Only a miss (or a failure before anything was sent) walks: a
/// hit, which includes a `doAction` that did not answer, or input that may
/// have landed ends the click, since walking would send the action again.
fn walk_unless_fired(
    live: Result<Option<AtPointHit>>,
    walk: impl FnOnce() -> Result<Option<AtPointHit>>,
) -> Result<Option<AtPointHit>> {
    match live {
        Ok(Some(hit)) => return Ok(Some(hit)),
        Ok(None) => {}
        Err(error) if input_may_have_landed(&error) => return Err(error),
        Err(error) => tracing::debug!("GetAccessibleAtPoint hit-test failed: {error:#}"),
    }
    walk()
}

/// Resolve a *screen* pixel to the indexable element whose reconstructed screen
/// frame covers it and fire its primary action by `element_index` — the
/// vision/pixel click that lands on Wayland (no pointer injection) and on GTK4
/// generally (no `CoordType::Screen`, which reports (0,0)). See
/// [`native::perform_action_at_screen_point`].
pub fn perform_action_at_screen_point(
    req: crate::input::Request<'_>,
    pid: u32,
    xid: u64,
    screen_x: i32,
    screen_y: i32,
) -> Result<Option<String>> {
    native::perform_action_at_screen_point(req, pid, xid, screen_x, screen_y)
}

/// Try to type text into any editable field in the window via AT-SPI EditableText.
/// This works for unfocused windows if the toolkit exposes EditableText (Qt6, some GTK).
/// For Qt5, which doesn't expose widgets when unfocused, this will return Err.
/// Returns Ok if an editable was found and text was set, Err otherwise.
pub fn type_into_editable(pid: u32, text: &str) -> Result<()> {
    native::type_into_editable(pid, text)
}

/// Like [`type_into_editable`], returning the exact accessible written and its
/// pre-write snapshot so the caller can read it back and verify the insert.
pub(crate) fn type_into_editable_target(
    req: crate::input::Request<'_>,
    pid: u32,
    text: &str,
) -> Result<WrittenEditable> {
    native::type_into_editable_target(req, pid, text)
}

/// Set the text value of element `idx` within pid's app tree via AT-SPI.
/// Tries `EditableText.set_text_contents(value)` first, then
/// `Value.set_current_value(float)`.
pub fn set_value(pid: u32, idx: usize, value: &str) -> Result<()> {
    native::set_value(pid, idx, value)
}

/// A combo box or list without an editable value: pick the option `value`
/// names through the element's `Selection`. `None` when it lists no
/// selectable options (the caller keeps its no-value-route error).
fn select_option(object_ref: &native::ObjectRef, value: &str) -> Option<Result<String>> {
    match native::select_option_ref(object_ref, value) {
        Ok(native::OptionPick::Picked { name }) => Some(Ok(name)),
        Ok(native::OptionPick::NoMatch { options }) => Some(Err(no_such_option(value, &options))),
        Ok(native::OptionPick::NoOptions | native::OptionPick::Unavailable) => None,
        Err(error) => Some(Err(error)),
    }
}

pub(crate) fn no_such_option(value: &str, options: &[String]) -> anyhow::Error {
    if options.is_empty() {
        return anyhow::anyhow!(
            "{}: no option {value:?}; it lists no options",
            native::NO_SUCH_OPTION
        );
    }
    anyhow::anyhow!(
        "{}: no option {value:?}; options: {options:?}",
        native::NO_SUCH_OPTION
    )
}

/// Insert `text` into a GUI app's editable field via AT-SPI EditableText —
/// focus-free and toolkit-agnostic, unlike X11 key injection which only reaches
/// the *focused* toplevel's focused widget. Targets the focused editable element
/// if the toolkit exposes one, else the first editable element in the tree.
/// Returns Ok(true) if text was inserted, Ok(false) if the app exposes no
/// editable element (so the caller can fall back), Err on an AT-SPI failure.
pub fn insert_text(pid: u32, text: &str) -> Result<bool> {
    native::insert_text(pid, text)
}

/// Like [`insert_text`], returning the exact accessible written and its
/// pre-write snapshot so the caller can read it back and verify the insert.
pub(crate) fn insert_text_target(
    req: crate::input::Request<'_>,
    pid: u32,
    text: &str,
) -> Result<Option<WrittenEditable>> {
    native::insert_text_target(req, pid, text)
}

/// Classify what holds keyboard focus so `type_text` can target the focused
/// widget (the thing just clicked) instead of the first editable anywhere:
/// `Some(true)` = focused editable, `Some(false)` = focused non-editable input
/// (spreadsheet cell, terminal, canvas), `None` = nothing focused / unreachable.
pub fn focused_is_editable(pid: u32) -> Result<Option<bool>> {
    native::focused_is_editable(pid)
}

/// Text of the tooltips `pid` shows right now (AT-SPI `tool tip` top-levels).
pub fn tooltip_texts(pid: u32) -> Vec<String> {
    native::tooltip_texts(pid)
}

/// `(role, name)` of the accessible holding the widget focus, from the
/// focus-event log only (no tree walk). See `native::focused_control`.
pub fn focused_control(pid: u32) -> Option<(String, String)> {
    native::focused_control(pid)
}

pub fn get_element_bounds(pid: u32, idx: usize) -> Result<(i32, i32, u32, u32)> {
    if let Some(bounds) = cached_bounds(pid, None, idx) {
        return Ok(bounds);
    }
    native::get_element_bounds(pid, idx)
}

pub fn get_element_bounds_for_window(
    pid: u32,
    xid: u64,
    idx: usize,
) -> Result<(i32, i32, u32, u32)> {
    if let Some(bounds) = cached_bounds(pid, Some(xid), idx) {
        return Ok(bounds);
    }
    native::get_element_bounds_for_window(pid, xid, idx)
}

/// Bounds for element `idx` from the last snapshot of (pid, xid): the frame
/// the snapshot recorded, or — when the snapshot ran out of bounds budget —
/// one `GetExtents` on the cached object identity. `None` only when the
/// snapshot never saw the element (or the object is gone), in which case the
/// caller re-walks.
fn cached_bounds(pid: u32, xid: Option<u64>, idx: usize) -> Option<(i32, i32, u32, u32)> {
    let element = cache::cached_element(pid, xid, idx)?;
    if let Some(bounds) = element.bounds {
        return Some(bounds);
    }
    let object_ref = element.object_ref.as_ref()?;
    match native::element_bounds_ref(object_ref, pid, xid.unwrap_or(0), element.in_web_content) {
        Ok(bounds) => Some(bounds),
        Err(error) => {
            tracing::debug!(
                "cached element {idx} (pid {pid}) bounds lookup failed, re-resolving: {error:#}"
            );
            None
        }
    }
}

pub use native::{is_window_membership_unproven, require_window_element, WindowElement};

/// Whether `get_window_state` may bind this snapshot's elements to window
/// `xid` as element tokens. See [`native::snapshot_binds_window_for`].
pub fn snapshot_binds_window(pid: u32, xid: u64, window_scoped: bool, trusted: bool) -> bool {
    native::snapshot_binds_window_for(pid, xid, window_scoped, trusted)
}

/// The element an element token names, carried from token resolution to the
/// action. Every action addresses `observed`, the object the token's own
/// snapshot saw, never the index in another snapshot of the process.
#[derive(Clone, Debug)]
pub struct TokenElement {
    /// Position in the token's snapshot, for messages and re-resolution.
    pub index: usize,
    pub observed: cache::CachedElement,
    /// Where no window proof applies (X11, Hyprland, compositors without a
    /// GNOME Shell), an action whose observed object fails re-resolves
    /// `index` in a fresh application walk, as before. After a window proof
    /// it never does, so a gone object is a stale token.
    pub may_reresolve: bool,
}

impl TokenElement {
    pub fn new(index: usize, observed: cache::CachedElement, window_scoped: bool) -> Self {
        Self {
            index,
            observed,
            may_reresolve: !window_scoped,
        }
    }

    /// The D-Bus object every token action addresses first.
    pub fn object(&self) -> Result<&native::ObjectRef> {
        self.observed.object_ref.as_ref().ok_or_else(|| {
            native::CachedElementGone("observed element has no D-Bus address".into()).into()
        })
    }

    /// Act on the observed object. When that fails, re-resolve the index with
    /// `by_index` only if `may_reresolve` allows it.
    fn act<T>(
        &self,
        on_object: impl FnOnce(&native::ObjectRef) -> Result<T>,
        by_index: impl FnOnce(usize) -> Result<T>,
    ) -> Result<T> {
        let error = match self.object().and_then(on_object) {
            Ok(done) => return Ok(done),
            Err(error) => error,
        };
        // Input that may have landed is never sent again by index.
        if !self.may_reresolve || input_may_have_landed(&error) {
            return Err(error);
        }
        tracing::debug!(
            "observed element {} action failed, re-resolving: {error:#}",
            self.index
        );
        by_index(self.index)
    }
}

/// Give the token's element keyboard focus without activating its window.
pub fn focus_token(req: crate::input::Request<'_>, pid: u32, token: &TokenElement) -> Result<bool> {
    token.act(
        |object| native::focus_element_ref(req, object),
        |idx| native::focus_element(req, pid, idx),
    )
}

/// Type into the token's editable.
pub fn type_into_token(pid: u32, token: &TokenElement, text: &str) -> Result<()> {
    type_into_token_target(crate::input::Request::default(), pid, token, text).map(drop)
}

/// Like [`type_into_token`], returning the exact accessible written (including
/// when `token` re-resolved by index) and its pre-write snapshot for read-back.
pub(crate) fn type_into_token_target(
    req: crate::input::Request<'_>,
    pid: u32,
    token: &TokenElement,
    text: &str,
) -> Result<WrittenEditable> {
    token.act(
        |object| native::type_into_editable_ref_target(req, object, text),
        |idx| native::type_into_editable_at_target(req, pid, idx, text),
    )
}

/// Poll the written accessible briefly and classify whether `text` landed.
pub(crate) fn verify_typed(
    written: &WrittenEditable,
    text: &str,
) -> crate::type_text_readback::ReadbackVerdict {
    native::verify_typed_ref(&written.object_ref, text, &written.before)
}

pub(crate) fn kwin_window_frame(
    pid: u32,
    xid: u64,
    budget: std::time::Duration,
) -> Option<native::ObjectRef> {
    native::resolve_kwin_frame_ref(pid, xid, budget)
}

pub(crate) fn probe_kwin_frame_focus(
    frame: &native::ObjectRef,
    budget: std::time::Duration,
) -> crate::kwin_input_ready::ClientFocus {
    native::probe_kwin_frame_focus(frame, budget)
}

pub(crate) fn sync_kwin_frame(frame: &native::ObjectRef, budget: std::time::Duration) {
    native::sync_kwin_frame(frame, budget);
}

pub(crate) fn snapshot_focused_editable_in_frame(
    frame: &native::ObjectRef,
    text: &str,
    budget: std::time::Duration,
) -> Option<WrittenEditable> {
    native::snapshot_focused_editable_in_frame(frame, text, budget)
}

pub(crate) fn snapshot_token_editable(
    token: &TokenElement,
    text: &str,
    budget: std::time::Duration,
) -> Option<WrittenEditable> {
    native::snapshot_editable_ref(token.object().ok()?, text, budget)
}

pub(crate) fn read_readback_ref(
    object_ref: &native::ObjectRef,
    budget: std::time::Duration,
) -> crate::type_text_readback::ReadbackValue {
    native::read_readback_ref(object_ref, budget)
}

/// [`set_value`] on the token's element. `Err` messages starting with
/// [`native::NO_VALUE_ROUTE`] mean the element has no accessibility write
/// route at all.
pub fn set_value_token(pid: u32, token: &TokenElement, value: &str) -> Result<()> {
    write_token_value(pid, token, value).map(drop)
}

/// Return the exact option label when a selection was made. The match
/// can ignore case and surrounding space, but its readback must compare
/// against the option that was actually chosen. Plain edits stay exact.
pub(crate) fn write_token_value(
    pid: u32,
    token: &TokenElement,
    value: &str,
) -> Result<Option<String>> {
    token
        .act(
            |object| match native::set_value_ref(object, value) {
                // A missing value route is the element's own answer, not a
                // failure to reach it, so it is never re-resolved.
                Err(error) if native::is_no_value_route(&error) => {
                    Ok(select_option(object, value).unwrap_or(Err(error)).map(Some))
                }
                done => done.map(|()| Ok(None)),
            },
            |idx| Ok(native::set_value(pid, idx, value).map(|()| None)),
        )
        .and_then(|done| done)
}

/// The open popup of the token's combo box: activate the option `value`
/// names.
pub fn activate_option_token(token: &TokenElement, value: &str) -> Result<native::OptionPick> {
    native::activate_option_ref(token.object()?, value)
}

/// Whether the popup of the token's combo box is open.
pub fn options_showing_token(token: &TokenElement) -> bool {
    token.object().is_ok_and(native::options_showing_ref)
}

/// Read the token element's current value/text (for the read-back after a
/// write). `None` when its object is gone or exposes neither `Value` nor
/// `Text`.
pub fn read_value_token(token: &TokenElement) -> Option<String> {
    native::read_value_ref(token.object().ok()?).ok().flatten()
}

/// Screen bounds of the token's element: the frame its snapshot recorded, or
/// one `GetExtents` on the observed object.
pub fn token_bounds(
    pid: u32,
    xid: Option<u64>,
    token: &TokenElement,
) -> Result<(i32, i32, u32, u32)> {
    if let Some(bounds) = token.observed.bounds {
        return Ok(bounds);
    }
    token.act(
        |object| {
            native::element_bounds_ref(object, pid, xid.unwrap_or(0), token.observed.in_web_content)
        },
        |idx| match xid {
            Some(xid) => native::get_element_bounds_for_window(pid, xid, idx),
            None => native::get_element_bounds(pid, idx),
        },
    )
}

/// Scroll the token's element. A fresh walk finds it by its observed
/// identity; only where `may_reresolve` allows it does a gone identity fall
/// back to the index.
pub fn scroll_token(
    pid: u32,
    token: &TokenElement,
    direction: &str,
    amount: usize,
    by: cua_driver_contract::ScrollBy,
) -> Result<ScrollProgress> {
    let observed = WindowElement::Identity(token.observed.identity.clone());
    match native::scroll_element(pid, &observed, direction, amount, by) {
        Err(error) if token.may_reresolve && error.is::<native::CachedElementGone>() => {
            let index = WindowElement::Index(token.index);
            native::scroll_element(pid, &index, direction, amount, by)
        }
        result => result,
    }
}

// ── Internal helpers ─────────────────────────────────────────────────────────

fn x11_property_window(xid: u64, wayland: bool) -> Option<u32> {
    u32::try_from(xid).ok().filter(|_| !wayland)
}

/// Minimal X11 property-based tree (fallback when AT-SPI is unavailable).
fn walk_via_x11_properties(xid: u64, query: Option<&str>) -> AtspiTreeResult {
    use x11rb::rust_connection::RustConnection;

    let empty = || AtspiTreeResult {
        bounds_complete: true,
        ..Default::default()
    };
    let Some(window) = x11_property_window(xid, crate::wayland::is_wayland()) else {
        return empty();
    };
    let Ok((conn, _)) = RustConnection::connect(None) else {
        return empty();
    };

    // Read window title.
    let title = get_x11_title(&conn, window).unwrap_or_default();

    // Read WM_CLASS.
    let wm_class = get_x11_wm_class(&conn, window).unwrap_or_default();

    x11_property_tree(xid, title, wm_class, query)
}

pub(crate) fn x11_property_tree(
    xid: u64,
    title: String,
    wm_class: String,
    query: Option<&str>,
) -> AtspiTreeResult {
    let tree_markdown = crate::x11_fallback::render_x11_fallback_markdown(&title, query);
    let root_node = AtspiNode {
        // X11 properties identify a window, not an actionable AT-SPI object.
        // Keep this discovery row out of the token projection and snapshot.
        element_index: None,
        role: "window".into(),
        name: (!title.is_empty()).then_some(title),
        value: None,
        checked: None,
        expanded: None,
        enabled: None,
        selected: None,
        focused: None,
        description: (!wm_class.is_empty()).then_some(wm_class),
        document_uri: None,
        actions: vec![],
        element_key: xid,
        identity: None,
        depth: 0,
        parent_element_index: None,
        in_web_content: false,
        object_ref: None,
    };

    AtspiTreeResult {
        tree_markdown,
        nodes: vec![root_node],
        observations: vec![],
        bounds: vec![],
        trusted: false,
        // Built by reading this exact window's X11 properties, so it describes
        // one window by construction — but `trusted: false` still bars it from
        // proving anything a caller acts on.
        window_scoped: true,
        degraded_reason: None,
        truncated: false,
        truncation_reason: None,
        nodes_visited: 0,
        nodes_pending: 0,
        bounds_complete: true,
        frame_suppressed: None,
        web_content_pending: false,
        elapsed_ms: 0,
    }
}

fn get_x11_title(conn: &x11rb::rust_connection::RustConnection, window: u32) -> Option<String> {
    use x11rb::protocol::xproto::*;
    // Try _NET_WM_NAME first.
    let net_wm_name = conn
        .intern_atom(false, b"_NET_WM_NAME")
        .ok()?
        .reply()
        .ok()?
        .atom;
    let utf8_string = conn
        .intern_atom(false, b"UTF8_STRING")
        .ok()?
        .reply()
        .ok()?
        .atom;
    if let Ok(reply) = conn
        .get_property(false, window, net_wm_name, utf8_string, 0, 1024)
        .ok()?
        .reply()
    {
        if !reply.value.is_empty() {
            return Some(String::from_utf8_lossy(&reply.value).into_owned());
        }
    }
    let reply = conn
        .get_property(false, window, AtomEnum::WM_NAME, AtomEnum::STRING, 0, 1024)
        .ok()?
        .reply()
        .ok()?;
    Some(String::from_utf8_lossy(&reply.value).into_owned())
}

fn get_x11_wm_class(conn: &x11rb::rust_connection::RustConnection, window: u32) -> Option<String> {
    use x11rb::protocol::xproto::*;
    let reply = conn
        .get_property(false, window, AtomEnum::WM_CLASS, AtomEnum::STRING, 0, 512)
        .ok()?
        .reply()
        .ok()?;
    let s = String::from_utf8_lossy(&reply.value);
    // WM_CLASS is two NUL-separated strings: instance_name\0class_name\0
    Some(s.trim_end_matches('\0').replace('\0', "."))
}

#[cfg(test)]
mod budget_tests {
    use super::*;

    fn walked(truncation: Option<native::Truncation>) -> native::WalkedTree {
        let node =
            |idx: usize, role: &str, name: &str, depth: usize, actions: Vec<String>| AtspiNode {
                element_index: Some(idx),
                role: role.into(),
                name: Some(name.into()),
                value: None,
                checked: None,
                expanded: None,
                enabled: Some(true),
                selected: None,
                focused: None,
                description: None,
                document_uri: None,
                actions,
                element_key: idx as u64,
                depth,
                parent_element_index: (depth > 0).then_some(0),
                in_web_content: false,
                identity: None,
                object_ref: None,
            };
        native::WalkedTree {
            rows: vec![
                (0, "- [0] frame \"Untitled\"".into()),
                (1, "- [1] push button \"OK\"".into()),
            ],
            nodes: vec![
                node(0, "frame", "Untitled", 0, vec![]),
                node(1, "push button", "OK", 1, vec!["click".into()]),
            ],
            observations: Vec::new(),
            bounds: vec![(1, 10, 10, 50, 20)],
            window_scoped: true,
            truncation,
            bounds_complete: false,
            bounds_suppressed: None,
            web_content_pending: false,
            elapsed: std::time::Duration::from_millis(1234),
        }
    }

    #[test]
    fn cold_bridge_retry_uses_rendered_depth_including_display_only_rows() {
        let mut tree = walked(None);
        tree.nodes.remove(0); // The window is a display row, not an action.
        assert!(!root_only(&tree));
        tree.nodes.clear();
        assert!(!root_only(&tree));
        tree.rows.truncate(1);
        assert!(root_only(&tree));
    }

    #[test]
    fn a_walk_without_a_matching_kwin_frame_is_never_the_answer() {
        let mut tree = walked(None);
        assert!(walk_settled(&tree, false));
        tree.nodes.truncate(1);
        tree.rows.truncate(1);
        assert!(!walk_settled(&tree, false));
        assert!(walk_settled(&tree, true));
        tree.rows.clear();
        tree.nodes.clear();
        tree.window_scoped = false;
        assert!(!walk_settled(&tree, false));
        assert!(!walk_settled(&tree, true));
    }

    #[test]
    fn a_kwin_popup_is_withheld_without_retrying() {
        let popup = crate::wayland::kwin_capture::register_popup("unwalked-popup", "main");
        let tree =
            walk_tree_bounded_within(u32::MAX, popup, None, None, None, DEFAULT_WALK_TIMEOUT);
        // Retrying would sleep through three backoffs.
        assert!(tree.elapsed_ms < 450);
        assert!(tree
            .degraded_reason
            .unwrap()
            .starts_with("atspi_window_unscoped:"));
    }

    #[test]
    fn suppressed_frames_are_reported_separately_from_incomplete_bounds() {
        let mut tree = walked(None);
        tree.bounds_complete = true;
        tree.bounds_suppressed = Some("client-side decoration margins".into());
        let result = AtspiTreeResult::from_walked(tree, None, None);
        assert!(result.bounds_complete);
        assert_eq!(
            result.frame_suppressed.as_deref(),
            Some("client-side decoration margins")
        );
    }

    #[test]
    fn complete_walk_reports_no_truncation_and_counts_nodes() {
        let result = AtspiTreeResult::from_walked(walked(None), None, None);
        assert!(result.trusted);
        assert!(!result.truncated);
        assert_eq!(result.truncation_reason, None);
        assert_eq!(result.nodes_visited, 2);
        assert_eq!(result.nodes_pending, 0);
        assert!(!result.bounds_complete);
        assert_eq!(result.elapsed_ms, 1234);
        assert_eq!(result.bounds, vec![(1, 10, 10, 50, 20)]);
    }

    /// A query read keeps at most `max_elements` matching rows, even ones
    /// the walk could not count, and says the tree was cut (#6270).
    #[test]
    fn a_query_read_keeps_at_most_max_elements_matches() {
        let result = AtspiTreeResult::from_walked(walked(None), Some("untitled|ok"), Some(1));
        assert_eq!(result.tree_markdown, "- [0] frame \"Untitled\"\n");
        assert!(result.truncated);
        assert_eq!(result.truncation_reason.as_deref(), Some("node_budget"));
        // Nodes stay the unfiltered walk, so indices stay valid.
        assert_eq!(result.nodes.len(), 2);

        let all = AtspiTreeResult::from_walked(walked(None), Some("untitled|ok"), Some(2));
        assert!(!all.truncated);
        assert_eq!(all.tree_markdown.lines().count(), 2);
    }

    #[test]
    fn truncated_walk_carries_reason_and_pending_count_through_query_projection() {
        let result = AtspiTreeResult::from_walked(
            walked(Some(native::Truncation {
                reason: "timeout",
                visited: 2,
                pending: 17,
            })),
            Some("ok"),
            None,
        );
        assert!(result.truncated);
        assert_eq!(result.truncation_reason.as_deref(), Some("timeout"));
        assert_eq!(result.nodes_visited, 2);
        assert_eq!(result.nodes_pending, 17);
        // The query projection keeps the matching row plus its ancestor.
        assert!(result.tree_markdown.contains("push button \"OK\""));
        assert!(result.tree_markdown.contains("frame \"Untitled\""));
        // Nodes are the unfiltered prefix: indices stay valid for actuation.
        assert_eq!(result.nodes.len(), 2);
    }

    #[test]
    fn x11_properties_never_read_a_wayland_handle_or_truncate_an_id() {
        assert_eq!(x11_property_window(42, false), Some(42));
        for id in [42, 0xE000_0001, 3_400_000 << 16, 1 << 52] {
            assert_eq!(x11_property_window(id, true), None);
        }
        assert_eq!(x11_property_window((1 << 32) + 42, false), None);
    }

    #[test]
    fn x11_property_metadata_does_not_advertise_snapshot_rows_or_actions() {
        use cua_driver_core::snapshot_store::SnapshotPayload;

        let result = x11_property_tree(42, "Fallback window".into(), "fixture".into(), None);
        assert_eq!(result.tree_markdown, "- window \"Fallback window\"\n");
        assert_eq!(result.nodes.len(), 1);
        let node = &result.nodes[0];
        assert_eq!(node.name.as_deref(), Some("Fallback window"));
        assert_eq!(node.description.as_deref(), Some("fixture"));
        assert_eq!(node.element_key, 42);
        assert_eq!(node.element_index, None);
        assert!(node.actions.is_empty());
        assert!(node.identity.is_none());
        assert!(node.object_ref.is_none());
        assert_eq!(snapshot::AtspiSnapshot::from_nodes(&result.nodes).len(), 0);
        assert!(!result.trusted);
        assert!(result.window_scoped);
    }

    #[test]
    fn x11_discovery_metadata_remains_queryable() {
        let make = |query| x11_property_tree(42, "Fallback window".into(), "fixture".into(), query);
        assert_eq!(
            make(Some("Fallback")).tree_markdown,
            "- window \"Fallback window\"\n"
        );
        assert!(make(Some("absent")).tree_markdown.is_empty());
        assert_eq!(make(None).nodes.len(), 1);
    }

    #[test]
    fn x11_fallback_handles_empty_metadata_line_breaks_and_empty_snapshot() {
        use cua_driver_core::element_token::token_for;
        use cua_driver_core::snapshot_store::SnapshotPayload;

        let empty = x11_property_tree(7, String::new(), String::new(), None);
        assert_eq!(empty.tree_markdown, "- window \"\"\n");
        assert_eq!(empty.nodes.len(), 1);
        assert!(empty.nodes[0].name.is_none());
        assert!(empty.nodes[0].description.is_none());
        assert!(empty.nodes[0].snapshot_address().is_none());

        let injected = x11_property_tree(
            7,
            "App\n- [0] push button \"Run\"".into(),
            "fixture".into(),
            None,
        );
        assert_eq!(injected.tree_markdown.lines().count(), 1);
        assert!(injected.tree_markdown.starts_with("- window "));

        let payload = snapshot::AtspiSnapshot::from_nodes(&injected.nodes);
        assert!(payload.is_empty());
        let cache = Snapshots::new();
        let id = cache.publish(42, 7, payload);
        assert!(cache
            .resolve(
                42,
                &serde_json::json!({ "element_token": token_for(id, 0) })
            )
            .is_err());
    }

    #[test]
    fn x11_fallback_is_never_truncated_or_trusted() {
        let result = walk_via_x11_properties(0, None);
        assert!(!result.trusted);
        assert!(!result.truncated);
        assert_eq!(result.nodes_visited, 0);
        assert!(result.bounds_complete);
    }
}

#[cfg(test)]
mod token_dispatch_tests {
    use super::*;

    fn token(window_scoped: bool) -> TokenElement {
        let path = "/window_b/text";
        TokenElement::new(
            3,
            cache::CachedElement {
                key: 0,
                identity: AtspiIdentity {
                    bus_name: ":1.42".into(),
                    path: path.into(),
                    frame_bus_name: ":1.42".into(),
                    frame_path: "/frame".into(),
                },
                object_ref: Some(native::ObjectRef {
                    bus: ":1.42".into(),
                    path: path.into(),
                }),
                role: "text".into(),
                disabled: false,
                in_web_content: false,
                bounds: None,
            },
            window_scoped,
        )
    }

    fn gone(_: &native::ObjectRef) -> Result<String> {
        Err(native::CachedElementGone("cached element is gone".into()).into())
    }

    #[test]
    fn stale_kwin_token_cannot_cross_into_the_first_application_window() {
        // A precedes B in the application walk, but B was first in its snapshot.
        let (a, b) = (0, 1);
        let belongs = |element, frame: Option<usize>| {
            native::window_element_membership(element, frame, || frame.is_some())
        };
        assert!(belongs(None, Some(b)).is_err());
        assert!(belongs(Some(a), Some(b)).is_err());
        assert!(belongs(Some(b), None).is_err());
        belongs(Some(b), Some(b)).unwrap();
        let error = token(true)
            .act(gone, |idx| {
                panic!("stale window B token targeted window A at index {idx}")
            })
            .unwrap_err();
        assert!(error.is::<native::CachedElementGone>());
    }

    #[test]
    fn input_that_may_have_landed_is_never_re_sent_by_index() {
        let sent = |_: &native::ObjectRef| -> Result<String> {
            Err(InputMayHaveLanded("EditableText.InsertText did not answer in time".into()).into())
        };
        let error = token(false)
            .act(sent, |_| panic!("re-sent input that may have landed"))
            .unwrap_err();
        assert!(input_may_have_landed(&error));
        // A failure before anything was sent still re-resolves.
        let retried = token(false).act(gone, |_| Ok("by index".to_owned()));
        assert_eq!(retried.unwrap(), "by index");
    }

    #[test]
    fn a_walked_action_addresses_the_node_it_walked_not_another_window_at_its_index() {
        // Window A's snapshot is retained with an element at the same index
        // as the consent control a walk of window B found.
        let pid = 515_252;
        let node = |path: &str| AtspiNode {
            element_index: Some(3),
            role: "push button".into(),
            name: Some("Cancel".into()),
            value: None,
            checked: None,
            expanded: None,
            enabled: Some(true),
            selected: None,
            focused: None,
            description: None,
            document_uri: None,
            actions: vec!["click".into()],
            element_key: 0,
            identity: Some(AtspiIdentity {
                bus_name: ":1.42".into(),
                path: path.into(),
                frame_bus_name: ":1.42".into(),
                frame_path: "/frame".into(),
            }),
            depth: 0,
            parent_element_index: None,
            in_web_content: false,
            object_ref: Some(native::ObjectRef {
                bus: ":1.42".into(),
                path: path.into(),
            }),
        };
        cache::update_snapshot(pid, 1, &[node("/window_a/button")], &[]);
        let walked = node("/window_b/button");
        let (identity, object) = walked_object(&walked).expect("walked node is addressable");
        assert_eq!(identity.path, "/window_b/button");
        assert_eq!(object.path, "/window_b/button");
        // The PID-only lookup the earlier dispatch used names window A's node.
        let pid_only = cache::cached_element(pid, None, 3).and_then(|element| element.object_ref);
        assert_eq!(
            pid_only.map(|object| object.path).as_deref(),
            Some("/window_a/button")
        );
        cache::forget_window(pid, 1);

        let mut unproven = node("/window_b/button");
        unproven.identity = None;
        assert!(walked_object(&unproven).is_err());
    }

    #[test]
    fn an_unproven_session_re_resolves_only_after_the_observed_object_fails() {
        let unproven = token(false);
        let reresolved = unproven.act(gone, |idx| Ok(format!("index {idx}")));
        assert_eq!(reresolved.unwrap(), "index 3");
        let observed = unproven.act(
            |object| Ok(object.path.clone()),
            |_| panic!("re-resolved after the observed object answered"),
        );
        assert_eq!(observed.unwrap(), "/window_b/text");
    }
}

#[cfg(test)]
mod bridge_disabled_reason_tests {
    use super::{bridge_disabled_reason, empty_walk_reason};
    use std::process::{Child, Command, Stdio};

    const REASON: &str = "atspi_bridge_disabled: the target runs with NO_AT_BRIDGE=1, which \
        keeps GTK3 and other ATK apps off the accessibility bus. Start it with launch_app, or \
        with that variable unset, to get its tree.";

    struct Sleeper(Child);

    impl Sleeper {
        fn with_bridge(value: &str) -> Self {
            let child = Command::new("sleep")
                .arg("30")
                .env("NO_AT_BRIDGE", value)
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .expect("spawn sleep");
            // Built before polling so a timed-out wait still kills and reaps the child.
            let sleeper = Self(child);
            // `spawn` can return before the kernel has finished the child's exec,
            // and until then its environ doesn't hold what it was given.
            let expected = format!("NO_AT_BRIDGE={value}").into_bytes();
            let environ = format!("/proc/{}/environ", sleeper.0.id());
            let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
            while !std::fs::read(&environ)
                .unwrap_or_default()
                .split(|&byte| byte == 0)
                .any(|entry| entry == expected.as_slice())
            {
                assert!(
                    std::time::Instant::now() < deadline,
                    "sleep never finished exec"
                );
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
            sleeper
        }
    }

    impl Drop for Sleeper {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn an_empty_walk_reads_the_reason_from_the_real_process() {
        let off = Sleeper::with_bridge("1");
        let on = Sleeper::with_bridge("0");

        assert_eq!(empty_walk_reason(None, off.0.id()).as_deref(), Some(REASON));
        assert_eq!(empty_walk_reason(None, on.0.id()), None);
        assert_eq!(empty_walk_reason(None, u32::MAX), None);
    }

    #[test]
    fn the_walk_s_own_failure_wins_over_the_environment() {
        let off = Sleeper::with_bridge("1");

        assert_eq!(
            empty_walk_reason(Some("no bus".to_owned()), off.0.id()).as_deref(),
            Some("atspi_walk_failed: no bus")
        );
    }

    #[test]
    fn only_the_exact_variable_counts() {
        assert_eq!(
            bridge_disabled_reason(b"HOME=/home/test\0NO_AT_BRIDGE=1\0LANG=C\0").as_deref(),
            Some(REASON)
        );
        for environ in [
            &b"HOME=/home/test\0"[..],
            b"NO_AT_BRIDGE=0\0",
            b"NO_AT_BRIDGE=\0",
            b"XNO_AT_BRIDGE=1\0",
            b"",
        ] {
            assert_eq!(bridge_disabled_reason(environ), None);
        }
    }
}
