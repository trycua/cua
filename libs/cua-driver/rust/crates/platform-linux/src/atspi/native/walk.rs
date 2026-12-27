// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The bounded walk over one application or window.

use super::*;

/// Depth-first, pre-order walk of an application's windows. Mirrors the old
/// pyatspi `walk`/`collect` traversal so element indices stay stable.
#[allow(dead_code)]
pub(super) async fn collect_visited<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
) -> Result<Option<Vec<Visited<'a>>>> {
    collect_visited_bounded(conn, pid, 0, None, None)
        .await
        .map(|walked| walked.map(|collected| collected.visited))
}

/// A node the walk has discovered but not visited yet.
pub(super) struct Unvisited {
    /// Unique within the walk; names this node's read in [`ReadAhead`].
    pub(super) key: u64,
    pub(super) oref: RawObjectRef,
    pub(super) depth: usize,
    /// What `max_depth` bounds: an anonymous wrapper passes its own to its
    /// children (see `is_anonymous_wrapper`).
    pub(super) logical_depth: usize,
    /// Inherited from ancestors, so editables in page content can be told
    /// from browser chrome.
    pub(super) in_web_doc: bool,
    /// See [`Visited::web_view`].
    pub(super) web_view: Option<u64>,
    /// A direct child of a `menu bar`: a top-level menu whose popup is not
    /// open keeps its child count but is not descended into.
    pub(super) under_menubar: bool,
    /// The top-level window this node belongs to: its position in the
    /// application's `get_children()` order.
    pub(super) frame_ordinal: usize,
}

/// The web view of the node `key` on `bus`, given its parent's view and unique
/// bus name. WebKitGTK embeds a view by its process's well-known name, and
/// then names the nodes below by the unique one.
pub(super) fn web_view_of(bus: &str, parent: Option<(u64, Option<&str>)>, key: u64) -> Option<u64> {
    let well_known = is_web_process_bus(bus);
    match parent {
        Some((view, owner)) if well_known || owner == Some(bus) => Some(view),
        _ => well_known.then_some(key),
    }
}

/// How to read one node in the fewest calls its provider answers correctly.
#[derive(Clone, Copy)]
pub(super) struct ReadPlan {
    /// See [`node_properties`].
    pub(super) batch_properties: bool,
    /// WebKitGTK's web process answers for this node.
    pub(super) web_process: bool,
    pub(super) child_cap: usize,
}

impl ReadPlan {
    /// `batched_bus` is the bus of an application that [`batches_properties`].
    /// What another process plugged into it may come from any toolkit.
    pub(super) fn new(
        bus: &str,
        web_process: bool,
        batched_bus: Option<&str>,
        child_cap: usize,
    ) -> Self {
        Self {
            batch_properties: web_process || batched_bus == Some(bus),
            web_process,
            child_cap,
        }
    }
}

/// How long a walk waits to learn the toolkit it is about to read.
pub(super) const TOOLKIT_WAIT: Duration = Duration::from_millis(250);

/// What the application answered about one node.
pub(super) struct NodeFacts<'a> {
    pub(super) acc: AccessibleProxy<'a>,
    pub(super) ifaces: atspi::InterfaceSet,
    pub(super) role: String,
    /// The accessible name, or the Text content or label standing in for it.
    pub(super) name: String,
    pub(super) state: Option<atspi::StateSet>,
    /// Empty for a leaf and for a container past the enumeration cap; `None`
    /// when the application did not answer in time.
    pub(super) children: Option<Result<Vec<RawObjectRef>>>,
    pub(super) child_count: usize,
    pub(super) actions: Vec<String>,
    pub(super) value: Option<String>,
    pub(super) description: String,
}

pub(super) enum NodeRead<'a> {
    Facts(Box<NodeFacts<'a>>),
    /// A top-level of role `tool tip`, which is never read or entered.
    Tooltip,
    /// The node itself refused: it is gone, or its reference is unusable.
    Unreadable,
    TimedOut,
}

/// How many of one node's action names are asked for at once.
pub(super) const ACTION_NAME_CONCURRENCY: usize = 4;

/// Ask the application everything the walk needs to know about one node, in
/// as few round-trip times as its answers allow. Decides nothing about the
/// tree, so the walk can run several of these at once.
pub(super) async fn read_node<'a>(
    conn: &'a AccessibilityConnection,
    oref: RawObjectRef,
    identity: Option<RawObjectRef>,
    depth: usize,
    plan: ReadPlan,
) -> NodeRead<'a> {
    let zconn = conn.connection();
    // The first use of this proxy round-trips to the target app. On a
    // modal-grabbed (AT-SPI-unresponsive) app that is the await that actually
    // hangs, so every step here MUST carry the per-call timeout (#1936).
    let acc = match call(accessible_for(conn, identity.as_ref().unwrap_or(&oref))).await {
        Some(Ok(acc)) => acc,
        Some(Err(error)) => {
            tracing::debug!("  accessible_for failed: {error:#}");
            return NodeRead::Unreadable;
        }
        None => return NodeRead::TimedOut,
    };
    let state = || async { call(acc.get_state()).await.and_then(Result::ok) };
    let properties = || async {
        if plan.batch_properties {
            match call(node_properties(&acc)).await {
                Some(Ok(properties)) => return properties,
                Some(Err(error)) => tracing::debug!("  GetAll failed: {error:#}"),
                None => return NodeProperties::default(),
            }
        }
        let (name, child_count) =
            tokio::join!(call(acc.name()), call(raw_child_count(zconn, &oref)));
        NodeProperties {
            name: name.and_then(Result::ok),
            child_count,
            description: None,
        }
    };
    let role = || async {
        let role = if plan.web_process {
            web_process_role_name(&acc).await
        } else {
            accessible_role_name(&acc).await
        };
        role.and_then(Result::ok)
    };
    // A toplevel transient of role `tool tip` is never read or entered: gail
    // (GTK2, e.g. GIMP 2.10) answers `name` on a tooltip-role popup whose
    // child is not a plain label with a `g_message` ("ATK_ROLE_TOOLTIP object
    // found, but doesn't look like a tooltip"), which GIMP shows as a "GIMP
    // Message" dialog. Such a popup exists only after the real pointer hovered
    // a widget (foreground delivery); it carries no actionable element, so
    // skipping it changes nothing else. One extra round-trip per toplevel, not
    // per node.
    let (ifaces, role, state, properties) = if depth == 0 {
        let (ifaces, role) = tokio::join!(call(acc.get_interfaces()), role());
        if matches!(ifaces, Some(Ok(_))) && role.as_deref().is_some_and(is_tooltip_role) {
            return NodeRead::Tooltip;
        }
        let (state, properties) = tokio::join!(state(), properties());
        (ifaces, role, state, properties)
    } else {
        tokio::join!(call(acc.get_interfaces()), role(), state(), properties())
    };
    // Interfaces gate every other query; a node that cannot even answer that
    // is unreachable.
    let ifaces = match ifaces {
        Some(Ok(ifaces)) => ifaces,
        Some(Err(error)) => {
            tracing::debug!("  get_interfaces failed: {error:#}");
            return NodeRead::Unreadable;
        }
        None => return NodeRead::TimedOut,
    };
    let NodeProperties {
        name,
        child_count: count,
        description: known_description,
    } = properties;
    let (role, name) = (role.unwrap_or_default(), name.unwrap_or_default());
    let role_lower = role.to_ascii_lowercase();
    let has_editable = ifaces.contains(Interface::EditableText);
    let editable_state = state.as_ref().is_some_and(|s| s.contains(State::Editable));
    let has_value = ifaces.contains(Interface::Value);
    let child_count = match &count {
        Some(Ok(count)) => usize::try_from(*count).unwrap_or(0),
        _ => 0,
    };

    // Fetch the child list only for real containers within the cap: leaves
    // (the majority of nodes) save a round-trip, and a huge container is
    // never enumerated (see CHILD_ENUMERATION_CAP).
    let children = async {
        match count {
            Some(Ok(_)) if child_count == 0 || child_count > plan.child_cap => Some(Ok(Vec::new())),
            // Count unavailable (older bridges, error): fall back to the
            // historical unconditional fetch.
            Some(_) => call(raw_children(zconn, &oref)).await,
            None => None,
        }
    };
    let actions = async {
        if !ifaces.contains(Interface::Action) {
            return Vec::new();
        }
        let Some(action) = interface_of::<ActionProxy<'_>>(&acc).await else {
            return Vec::new();
        };
        // WebKit has exactly one action on every node, named or not.
        let count = if plan.web_process {
            1
        } else {
            call(action.n_actions())
                .await
                .and_then(Result::ok)
                .unwrap_or(0)
        };
        let action = &action;
        // Preserve the AT-SPI action index even when an individual name
        // lookup fails. `do_action` takes this original index, so compacting
        // the vector could otherwise actuate a different action than the name
        // we selected.
        futures_util::stream::iter(0..count)
            .map(|index| async move {
                call(action.get_name(index))
                    .await
                    .and_then(Result::ok)
                    .unwrap_or_default()
            })
            .buffered(ACTION_NAME_CONCURRENCY)
            .collect::<Vec<_>>()
            .await
    };
    let value = async {
        if has_value {
            let value = interface_of::<ValueProxy<'_>>(&acc).await?;
            let current = call(value.current_value()).await?.ok()?;
            Some(format_value(current))
        } else if role_lower == "combo box"
            && !has_editable
            && ifaces.contains(Interface::Selection)
        {
            // A closed, non-editable combo often has no Value or Text. Read
            // the current selection, just as set_value does for its readback.
            selected_child_name(conn, &interface_of(&acc).await?).await
        } else {
            None
        }
    };
    // Text content is where editable/entry text (the typed string) lives;
    // `name` is usually empty for such widgets.
    let text_content = async {
        if !ifaces.contains(Interface::Text)
            || !text_content_matters(&role_lower, has_editable, editable_state, has_value, &name)
        {
            return None;
        }
        let text = interface_of::<TextProxy<'_>>(&acc).await?;
        let count = call(text.character_count()).await?.ok()?;
        if count <= 0 {
            return None;
        }
        let (start, end) = text_read_range(count, is_terminal_role(&role_lower));
        call(text.get_text(start, end)).await?.ok()
    };
    // AT-SPI `Description` for controls (one `Get` per actionable node, never
    // for passive containers/labels): Qt reports tooltips there.
    let is_control = ifaces.contains(Interface::Action)
        || has_value
        || has_editable
        || (ifaces.contains(Interface::Component) && is_control_role(&role_lower));
    let description = async {
        if !is_control || known_description.is_some() {
            return known_description.filter(|_| is_control);
        }
        call(acc.description()).await?.ok()
    };
    let (children, actions, value, text_content, description) =
        tokio::join!(children, actions, value, text_content, description);

    // Text content becomes the value of an editable widget or terminal, and
    // the display name of an unnamed text widget (see `promote_text_content`).
    let (value, mut name) = promote_text_content(
        &role_lower,
        has_editable,
        editable_state,
        has_value,
        value,
        text_content.unwrap_or_default(),
        name,
    );
    // An unnamed value/editable control: its `LABELLED_BY` relation names it
    // (GTK grids, Qt forms with buddies). One relation read plus one name
    // read, only for the controls that need it.
    if name.trim().is_empty() && (has_value || has_editable || is_control_role(&role_lower)) {
        if let Some(label) = labelled_by_name(conn, &acc).await {
            name = label;
        }
    }
    let description = description.unwrap_or_default().trim().to_owned();
    NodeRead::Facts(Box::new(NodeFacts {
        acc,
        ifaces,
        role,
        name,
        state,
        children,
        child_count,
        actions,
        value,
        description,
    }))
}

/// `collect_visited` with caller-supplied caps.
/// - `max_elements = None` keeps the historical 5 000-node budget.
/// - `max_depth = None` keeps depth uncapped (the historical behaviour);
///   `Some(d)` skips enqueueing children whose depth would exceed `d`.
///
/// These caps protect against Electron / large web apps that produce
/// 10k+ element trees and blow context windows.
pub(super) async fn collect_visited_bounded<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
) -> Result<Option<Collected<'a>>> {
    collect_visited_bounded_opts(conn, pid, xid, max_elements, max_depth, false, None).await
}

/// [`collect_visited_bounded`] with `walk_closed_menus`: a targeted walk
/// (invoke_menu resolving a path segment by segment) descends into menus
/// the snapshot walk keeps collapsed, since a toolkit that never marks its
/// entries SHOWING (gail) cannot show the walk that a `doAction` opened one.
///
/// With a `query`, `max_elements` counts the rendered rows that match it
/// instead of indexed nodes, so a match past a long run of other rows is
/// still reached within the deadline (#6270).
pub(super) async fn collect_visited_bounded_opts<'a>(
    conn: &'a AccessibilityConnection,
    pid: u32,
    xid: u64,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    walk_closed_menus: bool,
    query: Option<&str>,
) -> Result<Option<Collected<'a>>> {
    if still_unresponsive(pid) {
        return Ok(Some(unresponsive_collected()));
    }
    let ResolvedApp {
        app,
        children: probed,
        scoped_frame: registered_frame,
    } = match resolve_app_for_pid(conn, pid, xid).await? {
        Some(a) => a,
        None => {
            if deadline_passed() {
                // The registry / application did not answer inside the caller's
                // budget. Distinguish that from "no such application" so the
                // caller can report a timeout instead of an absent tree.
                return Err(anyhow!("app_lookup_timeout"));
            }
            return Ok(None);
        }
    };
    let zconn = conn.connection();
    // Mapped popups of this pid, read once and only when a menubar menu's
    // open state cannot be told from AT-SPI states alone (gail, focus elsewhere).
    let mut pid_popups: Option<Vec<crate::input::PopupWindow>> = None;

    // Seed the stack with the app's windows; push children reversed so
    // siblings pop left-to-right and each subtree completes before the next
    // sibling (pre-order).
    let seeds = match probed {
        Some(seeds) => Some(seeds),
        None => application_frames(&app).await,
    };
    let Some(seeds) = seeds else {
        // The application registered with AT-SPI but never answered
        // `GetChildren`: LibreOffice with its bridge half-initialised, or a
        // modal-grabbed app. Report it as unresponsive rather than as an
        // application without windows — the caller can retry later.
        tracing::debug!("application for pid {pid} did not answer GetChildren");
        let bus = app.inner().destination().to_string();
        let path = app.inner().path().to_string();
        mark_unresponsive_until(pid, async move {
            if let Ok(conn) = shared_connection().await {
                let _ = tokio::time::timeout(
                    OP_TIMEOUT,
                    conn.connection().call_method(
                        Some(bus.as_str()),
                        path.as_str(),
                        Some("org.a11y.atspi.Accessible"),
                        "GetState",
                        &(),
                    ),
                )
                .await;
            }
        });
        return Ok(Some(unresponsive_collected()));
    };

    // Resolve which seed is the caller's window before walking, from the same
    // child list the walk is about to seed from. Re-reading `get_children()`
    // later could observe a different window set, and an ordinal resolved
    // against one list but applied to another names the wrong window.
    let scoped_frame = if registered_frame.is_some() || xid == 0 {
        registered_frame
    } else {
        resolve_window_frame(conn, pid, xid, &seeds).await
    };
    if scoped_frame.is_none() && crate::wayland::kwin_capture::listed(xid) {
        return Ok(Some(Collected {
            visited: Vec::new(),
            scoped_frame: None,
            truncation: None,
            web_content_pending: false,
        }));
    }
    // Wake the application once, then settle each window once. A concurrent
    // walk of the same pid or window waits for these, within half its own
    // budget, instead of walking a tree that is still empty.
    let app_ref = RawObjectRef {
        name: app.inner().destination().to_string(),
        path: app.inner().path().to_string(),
    };
    let mut woken = wake_once(pid, &app_ref.name, || {
        let (zconn, app_ref) = (zconn.clone(), app_ref.clone());
        async move {
            let _ = tokio::time::timeout(
                CALL_TIMEOUT,
                zconn.call_method(
                    Some(app_ref.name.as_str()),
                    app_ref.path.as_str(),
                    Some("org.a11y.atspi.Accessible"),
                    "GetAttributes",
                    &(),
                ),
            )
            .await;
        }
    });
    let root = scoped_frame.map(|i| &seeds[i]).unwrap_or(&app_ref);
    let settled = once_per(pid, root);
    // A walk that gave up waiting on the wake skips the settle: it would
    // poll a tree that is not on yet.
    let settle = async {
        if within_half_budget(woken.wait_for(|done| *done))
            .await
            .is_some()
        {
            match within_half_budget(settled.done.get_or_try_init(|| {
                let started = *settled.started.get_or_init(tokio::time::Instant::now);
                settle_woken_chromium_tree(conn, &app, root, started)
            }))
            .await
            {
                Some(Ok(_)) => false,
                Some(Err(SettlePending::Chromium)) => true,
                Some(Err(SettlePending::ToolkitUnknown)) | None => {
                    crate::chromium::is_chromium_process(pid, None)
                }
            }
        } else {
            crate::chromium::is_chromium_process(pid, None)
        }
    };
    // An application too busy to name its toolkit is read one property at a
    // time, which is right for every toolkit.
    let (web_content_pending, toolkit) =
        tokio::join!(settle, tokio::time::timeout(TOOLKIT_WAIT, toolkit_of(&app)));
    let batched_bus = toolkit
        .ok()
        .flatten()
        .filter(|toolkit| batches_properties(toolkit))
        .map(|_| app_ref.name.as_str());

    // Walk the caller's window FIRST when it was resolved: under a short
    // budget an application-wide pre-order (main window, then dialogs) could
    // exhaust the budget before ever reaching the dialog the caller asked
    // about. Ordinals stay the application's own, so `render` still scopes
    // by the same identity; only the visiting order (and thus the index
    // space of this snapshot) changes.
    let mut keys = 0u64..;
    let mut ordered: Vec<Unvisited> = seeds
        .iter()
        .cloned()
        .zip(&mut keys)
        .enumerate()
        .map(|(ordinal, (oref, key))| Unvisited {
            key,
            web_view: web_view_of(&oref.name, None, key),
            oref,
            depth: 0,
            logical_depth: 0,
            in_web_doc: false,
            under_menubar: false,
            frame_ordinal: ordinal,
        })
        .collect();
    if let Some(scope) = scoped_frame {
        if let Some(position) = ordered.iter().position(|node| node.frame_ordinal == scope) {
            let scoped = ordered.remove(position);
            ordered.insert(0, scoped);
        }
    }
    let mut stack: Vec<Unvisited> = ordered.into_iter().rev().collect();

    let mut visited: Vec<Visited<'a>> = Vec::new();
    // For a query walk: each visited node's parent and how many indexed
    // nodes precede it, so it can be rendered as `render` will.
    let mut parent_chain = ParentChain::default();
    let mut walk_parents: Vec<Option<usize>> = Vec::new();
    let mut indexed_so_far = 0usize;
    let mut identity_owners = std::collections::HashMap::new();
    // Guard against pathological/looping trees. Defaults to 5 000 (the
    // historical hard-coded budget); callers can override via max_elements.
    let mut budget = RowBudget::new(max_elements.unwrap_or(5000), query);
    // Time budget alongside the node budget: when an app is unresponsive to
    // AT-SPI (most commonly because it holds a modal grab and isn't servicing
    // D-Bus), every per-node `call()` burns the full CALL_TIMEOUT before being
    // skipped, so the walk would otherwise grind for minutes. Callers that lack
    // their own OP_TIMEOUT (snapshot bounds, insert_text) relied on this
    // never happening — bound it here so the walk returns partial within
    // OP_TIMEOUT for every caller, instead of hanging get_window_state/type_text
    // on modal dialogs (#1936).
    // The caller's operation deadline (when one is in scope) wins over the
    // historical OP_TIMEOUT so a 1 s tool budget bounds the whole walk.
    let deadline = {
        let legacy = tokio::time::Instant::now() + OP_TIMEOUT;
        OP_DEADLINE.try_with(|d| (*d).min(legacy)).unwrap_or(legacy)
    };
    // Fast bail for an app that has stopped answering AT-SPI entirely (modal
    // grab): if several consecutive nodes each burn the full CALL_TIMEOUT, the
    // app is unresponsive and the remaining ~OP_TIMEOUT of walking would all
    // time out too. Give up after a few so type_text falls back to XTEST in a
    // few seconds rather than ~25s.
    let mut consecutive_timeouts = 0u32;
    let mut truncation: Option<&'static str> = None;
    // Containers left unexpanded because their child count exceeded the cap:
    // (child count, position in `visited` of the container).
    let mut huge_containers: Vec<(usize, usize)> = Vec::new();
    let child_cap = max_elements
        .map(|cap| cap.max(CHILD_ENUMERATION_CAP))
        .unwrap_or(CHILD_ENUMERATION_CAP);
    let plan = |node: &Unvisited| {
        ReadPlan::new(
            &node.oref.name,
            node.web_view.is_some(),
            batched_bus,
            child_cap,
        )
    };

    // The nodes at the top of the stack are the ones the walk visits next, so
    // their reads overlap with the current one's. Only the reads do: nodes are
    // still visited, indexed and charged one at a time, in pre-order.
    let mut ahead = ReadAhead::new();

    while let Some(next) = stack.pop() {
        if budget.exhausted() {
            tracing::debug!("node budget exhausted; truncating walk");
            truncation = Some("node_budget");
            stack.push(next);
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::debug!("collect_visited time budget exhausted; returning partial walk");
            truncation = Some("timeout");
            stack.push(next);
            break;
        }

        let object_identity = ahead
            .alongside(identity_ref(conn, &next.oref, &mut identity_owners))
            .await;
        let frame_identity = ahead
            .alongside(identity_ref(
                conn,
                &seeds[next.frame_ordinal],
                &mut identity_owners,
            ))
            .await;
        ahead.start(
            next.key,
            read_node(
                conn,
                next.oref.clone(),
                object_identity.clone(),
                next.depth,
                plan(&next),
            ),
        );
        for upcoming in stack.iter().rev().take(ahead.lookahead()) {
            if !ahead.has_room() {
                break;
            }
            // An owner that still has to be looked up waits for its turn.
            if let Some(identity) = known_identity(&upcoming.oref, &identity_owners) {
                ahead.start(
                    upcoming.key,
                    read_node(
                        conn,
                        upcoming.oref.clone(),
                        identity,
                        upcoming.depth,
                        plan(upcoming),
                    ),
                );
            }
        }
        let NodeFacts {
            acc,
            ifaces,
            role,
            mut name,
            state,
            children,
            child_count,
            actions,
            value,
            description,
        } = match ahead.take(next.key).await {
            Some(NodeRead::Facts(facts)) => {
                consecutive_timeouts = 0;
                *facts
            }
            Some(NodeRead::Tooltip) => {
                consecutive_timeouts = 0;
                tracing::debug!("skipping tooltip toplevel {}", next.oref.path);
                continue;
            }
            // A completed-but-errored call is node-specific; keep walking.
            Some(NodeRead::Unreadable) | None => continue,
            // A timeout means the app didn't answer in CALL_TIMEOUT. A run of
            // these means the whole app is wedged — bail so callers fall back.
            Some(NodeRead::TimedOut) => {
                if tokio::time::Instant::now() >= deadline {
                    truncation = Some("timeout");
                    stack.push(next);
                    break;
                }
                consecutive_timeouts += 1;
                if consecutive_timeouts >= 3 {
                    tracing::debug!(
                        "{} consecutive AT-SPI timeouts; app unresponsive, bailing walk",
                        consecutive_timeouts
                    );
                    truncation = Some("app_unresponsive");
                    stack.push(next);
                    break;
                }
                continue;
            }
        };
        let Unvisited {
            oref,
            depth,
            logical_depth,
            in_web_doc: inherited_web_doc,
            web_view,
            under_menubar,
            frame_ordinal,
            ..
        } = next;
        if child_count > child_cap {
            huge_containers.push((child_count, visited.len()));
        }
        // WebKitGTK publishes its embedded page on a distinct WebProcess
        // D-Bus peer and can expose blank role names for the entire subtree.
        // The peer identity is therefore the reliable document boundary when
        // role-based AT-SPI discovery cannot identify one.
        let in_web_doc = inherited_web_doc || web_view.is_some();
        let has_editable = ifaces.contains(Interface::EditableText);
        let has_value = ifaces.contains(Interface::Value);
        let has_component = ifaces.contains(Interface::Component);
        let has_text = ifaces.contains(Interface::Text);
        let role_lower = role.to_ascii_lowercase();
        let state = state.as_ref();
        let focused = state.is_some_and(|state| state.contains(State::Focused));
        let state_flags = state.map(atspi_state_flags);
        let control_states = crate::atspi_state::resolve_control_states(&role_lower, state_flags);
        let checked = control_states.checked;
        let expanded = control_states.expanded;
        let selected = control_states.selected;
        let enabled = state.map(is_enabled_state);
        let selectable = state_flags.is_some_and(|flags| flags.selectable);
        let editable_state = state.is_some_and(|state| state.contains(State::Editable));
        let (showing, offscreen) =
            state.map_or((true, false), |state| listing_state(&role_lower, state));
        // Menu descent reads raw `State::Expanded` even if a toolkit omits
        // `State::Expandable`, while the exported `expanded` field requires it.
        let menu_expanded = state_flags.is_some_and(|flags| flags.expanded);

        // Children inherit web-document context, plus this node's own role.
        let child_in_web_doc = in_web_doc || is_document_role(&role);

        let indexable = showing
            && is_indexable_capabilities(
                &role,
                !actions.is_empty(),
                has_editable,
                has_value,
                selectable,
                editable_state,
                has_component,
                enabled,
            );

        name = terminal_display_name(
            is_terminal_role(&role_lower),
            indexable,
            name,
            value.as_deref(),
        );

        // Enqueue children (fetched above) before moving `acc` into `visited`.
        // Honor max_depth: skip enqueueing descendants whose logical depth
        // would exceed the cap. An anonymous wrapper spends none.
        let (descend, child_logical_depth) = descend_into_children(
            max_depth,
            logical_depth,
            is_anonymous_wrapper(
                &role_lower,
                &name,
                &description,
                value.as_deref(),
                !actions.is_empty() || has_editable,
                indexable,
            ),
        );
        // A menu that is not open (a menubar entry that is not expanded, or
        // any menu that is not showing) keeps its child count and is not
        // walked: its items are hidden, never indexed, and cost a round-trip
        // each. Open menus (expanded / showing popup contents) still descend.
        let mut closed_menu = !walk_closed_menus
            && role_lower == "menu"
            && (!showing || (under_menubar && !menu_expanded));
        if closed_menu && showing && under_menubar {
            // An open menu can also be one that is FOCUSED itself, or whose
            // entries are on screen: a few extra reads per menubar menu.
            closed_menu = !focused
                && !match &children {
                    Some(Ok(children)) => {
                        ahead
                            .alongside(menu_entries_on_screen(conn, pid, children, &mut pid_popups))
                            .await
                    }
                    _ => false,
                };
        }
        let mut collapsed_children = None;
        if descend && closed_menu {
            if let Some(Ok(children)) = &children {
                collapsed_children = Some(children.len());
            }
        }
        if descend && !closed_menu {
            match children {
                Some(Ok(children)) => {
                    let under_menubar = role_lower == "menu bar";
                    for (child, key) in children.into_iter().rev().zip(&mut keys) {
                        stack.push(Unvisited {
                            key,
                            web_view: web_view_of(
                                &child.name,
                                web_view.map(|view| {
                                    (view, object_identity.as_ref().map(|id| id.name.as_str()))
                                }),
                                key,
                            ),
                            oref: child,
                            depth: depth + 1,
                            logical_depth: child_logical_depth,
                            in_web_doc: child_in_web_doc,
                            under_menubar,
                            frame_ordinal,
                        });
                    }
                }
                Some(Err(error)) => tracing::debug!("  get_children failed: {error:#}"),
                None => tracing::debug!("  get_children timed out"),
            }
        }

        // Only nodes the caller can act on count against `max_elements`, so
        // a budget of N returns N elements rather than N visited containers.
        // A query read counts the rows of this window that match it instead,
        // once the node is in `visited` (below).
        visited.push(Visited {
            depth,
            role,
            name,
            description,
            value,
            checked,
            expanded,
            enabled,
            selected,
            selectable,
            editable_state,
            showing,
            offscreen,
            collapsed_children,
            actions,
            has_editable,
            has_value,
            has_text,
            has_component,
            focused,
            in_web_doc,
            web_view,
            frame_ordinal,
            object_ref: ObjectRef {
                bus: oref.name.clone(),
                path: oref.path.clone(),
            },
            identity: object_identity
                .zip(frame_identity)
                .map(|(object, frame)| AtspiIdentity {
                    bus_name: object.name,
                    path: object.path,
                    frame_bus_name: frame.name,
                    frame_path: frame.path,
                }),
            acc,
        });
        let pos = visited.len() - 1;
        let parent = parent_chain.next(pos, depth, frame_ordinal);
        if budget.counts_matches() {
            walk_parents.push(parent);
            let v = &visited[pos];
            let row = if indexable {
                Some(indexed_row(&visited, &walk_parents, pos, indexed_so_far, false).line)
            } else if v.showing && !v.name.is_empty() {
                Some(display_row(&v.role, &v.name))
            } else {
                None
            };
            if let Some(row) =
                row.filter(|_| scoped_frame.is_none_or(|frame| frame == frame_ordinal))
            {
                budget.observe_row(&row);
            }
        }
        if indexable {
            budget.charge();
            indexed_so_far += 1;
        }
    }

    // Some Chromium windows publish the page in the ordinary tree but
    // not via Collection.GetMatches. A short walk would spend half its
    // budget polling again on every call. Seeing a child of the document
    // is direct evidence of publication. A different frame cannot settle
    // this one, and a cut-short probe alone still leaves the cell empty.
    if !settled.done.initialized()
        && visited
            .iter()
            .any(|v| v.in_web_doc && scoped_frame.is_none_or(|frame| v.frame_ordinal == frame))
    {
        let _ = settled.done.set(());
    }
    if truncation.is_none() && !huge_containers.is_empty() {
        for (count, at) in &huge_containers {
            tracing::debug!(
                "container {:?} at node {at} has {count} children; not expanded",
                visited.get(*at).map(|v| v.role.as_str()).unwrap_or("?")
            );
        }
        truncation = Some("huge_container");
    }
    let truncation = truncation.map(|reason| Truncation {
        reason,
        visited: visited.len(),
        pending: stack.len(),
    });
    tracing::debug!(
        "walked pid {pid}: {} node(s), truncation={:?}",
        visited.len(),
        truncation
    );
    Ok(Some(Collected {
        visited,
        scoped_frame,
        truncation,
        web_content_pending,
    }))
}

/// One accessibility snapshot, plus whether it was provably narrowed to the
/// caller's window.
pub(crate) struct WalkedTree {
    /// The visited rows, `(depth, row)`, before applying the query.
    pub rows: Vec<(usize, String)>,
    pub nodes: Vec<AtspiNode>,
    /// Display-only rows of the walk (shown in `markdown` without an index).
    pub observations: Vec<cua_driver_contract::WindowObservation>,
    pub bounds: Vec<(usize, i32, i32, u32, u32)>,
    /// True when a non-zero `xid` was resolved to exactly one application
    /// top-level and the snapshot contains only that window's nodes. False
    /// means the snapshot spans every window the application publishes.
    pub window_scoped: bool,
    /// Set when the walk stopped before exhausting the tree.
    pub truncation: Option<Truncation>,
    /// False when the bounds phase ran out of time; some indexed elements
    /// then carry no frame even though they exist.
    pub bounds_complete: bool,
    /// Why frames were deliberately omitted (compositor identity, or niri
    /// client-side decoration margins), when the walk finished but published
    /// no frames.
    pub bounds_suppressed: Option<String>,
    /// True when this walk's Chromium/Electron accessibility wake or initial
    /// `DocumentWeb` settle did not finish within the budget, so the tree may
    /// hold browser chrome only.
    pub web_content_pending: bool,
    /// Wall time of the walk + bounds phases.
    pub elapsed: Duration,
}

/// With a `query`, `max_elements` counts the rows that match it rather than
/// indexed nodes (see [`collect_visited_bounded_opts`]). The tree itself is
/// not filtered here.
pub(crate) fn walk_tree_bounded_with_timeout(
    pid: u32,
    xid: u64,
    query: Option<&str>,
    max_elements: Option<usize>,
    max_depth: Option<usize>,
    timeout: Duration,
) -> Result<Option<WalkedTree>> {
    runtime().block_on(async {
        // Tree traversal and bounds collection form one snapshot. Keep one
        // deadline for both phases so a dead AT-SPI peer cannot outlive the
        // operation timeout while resolving geometry. The deadline is installed
        // as the task-local operation deadline so every per-node call clamps
        // to it and the walk returns *partial* results instead of being
        // dropped wholesale by the outer timeout.
        let walk_started = std::time::Instant::now();
        let deadline = tokio::time::Instant::now() + timeout;
        // Backstop only: the walk observes `deadline` itself and returns its
        // partial result; this guards the few un-wrapped awaits.
        let backstop = deadline + Duration::from_millis(500);
        let walk = OP_DEADLINE.scope(deadline, async {
            let conn = shared_connection().await?;
            collect_visited_bounded_opts(conn, pid, xid, max_elements, max_depth, false, query)
                .await
        });
        let walked = match before_snapshot_deadline(backstop, walk).await {
            Ok(Ok(result)) => result,
            Ok(Err(error)) if error.to_string() == "app_lookup_timeout" => {
                tracing::debug!("walk_tree: application lookup timed out for pid {pid}");
                return Ok(Some(WalkedTree {
                    rows: Vec::new(),
                    nodes: Vec::new(),
                    observations: Vec::new(),
                    bounds: Vec::new(),
                    window_scoped: false,
                    truncation: Some(Truncation {
                        reason: "app_lookup_timeout",
                        visited: 0,
                        pending: 0,
                    }),
                    bounds_complete: false,
                    bounds_suppressed: None,
                    web_content_pending: false,
                    elapsed: walk_started.elapsed(),
                }));
            }
            Ok(Err(error)) => return Err(error),
            Err(_) => {
                tracing::debug!("walk_tree timed out for pid {pid}");
                return Ok(Some(WalkedTree {
                    rows: Vec::new(),
                    nodes: Vec::new(),
                    observations: Vec::new(),
                    bounds: Vec::new(),
                    window_scoped: false,
                    truncation: Some(Truncation {
                        reason: "timeout",
                        visited: 0,
                        pending: 0,
                    }),
                    bounds_complete: false,
                    bounds_suppressed: None,
                    web_content_pending: false,
                    elapsed: walk_started.elapsed(),
                }));
            }
        };
        let Some(Collected {
            visited,
            scoped_frame,
            truncation,
            web_content_pending,
        }) = walked
        else {
            return Ok(None);
        };
        let walk_elapsed = walk_started.elapsed();
        let Rendered {
            rows,
            nodes,
            observations,
        } = render(&visited, scoped_frame);
        let bounds_started = std::time::Instant::now();
        // Bounds resolution shares the deadline, but a walk that consumed the
        // whole budget must still yield *some* frames (element-index clicks
        // resolve against them without a re-walk), so grant the bounds phase a
        // small grace of up to half the budget. The tool documents this.
        let bounds_deadline = deadline
            .max(tokio::time::Instant::now() + (timeout / 2).min(Duration::from_millis(1500)));
        let bounds_backstop = bounds_deadline + Duration::from_millis(500);
        let (bounds, display_bounds, bounds_complete, bounds_suppressed) =
            match before_snapshot_deadline(
                bounds_backstop,
                OP_DEADLINE.scope(
                    bounds_deadline,
                    element_and_display_bounds(&visited, pid, xid, scoped_frame, true),
                ),
            )
            .await
            {
                Ok((bounds, display, complete, suppressed)) => {
                    (bounds, display, complete, suppressed)
                }
                Err(_) => {
                    tracing::debug!("element bounds timed out for pid {pid}");
                    (Vec::new(), Vec::new(), false, None)
                }
            };
        let mut observations = observations;
        for (ordinal, x, y, w, h) in display_bounds {
            if let Some(row) = observations.get_mut(ordinal) {
                row.frame = Some(cua_driver_contract::ElementFrame {
                    x: f64::from(x),
                    y: f64::from(y),
                    w: f64::from(w),
                    h: f64::from(h),
                });
            }
        }
        tracing::debug!(
            "snapshot phases pid {pid}: walk_ms={} bounds_ms={} visited={} bounds={} complete={}",
            walk_elapsed.as_millis(),
            bounds_started.elapsed().as_millis(),
            visited.len(),
            bounds.len(),
            bounds_complete
        );
        // Bounds are keyed by the application-wide element index, so drop the
        // entries for windows this snapshot no longer shows.
        let bounds = if scoped_frame.is_some() {
            let emitted: std::collections::HashSet<usize> =
                nodes.iter().filter_map(|node| node.element_index).collect();
            bounds
                .into_iter()
                .filter(|(index, ..)| emitted.contains(index))
                .collect()
        } else {
            bounds
        };
        Ok(Some(WalkedTree {
            rows,
            nodes,
            observations,
            bounds,
            window_scoped: scoped_frame.is_some(),
            truncation,
            bounds_complete,
            bounds_suppressed,
            web_content_pending,
            elapsed: walk_started.elapsed(),
        }))
    })
}

#[cfg(test)]
mod node_read_tests {
    use super::input_dispatch_tests::{private_bus, PrivateBus};
    use super::*;
    use std::sync::Arc;

    const WEB_PROCESS: &str = "org.cua.Fake.Sandboxed.WebProcess-1";

    /// An application that answers from a script and logs what it was asked.
    struct App {
        _bus: PrivateBus,
        conn: AccessibilityConnection,
        name: String,
        log: Arc<Mutex<Vec<String>>>,
    }

    type Reply = zbus::Result<()>;

    /// Paths name what is special about a node; everything else about it is
    /// the same: a showing, enabled button with one child and two actions.
    async fn answer(
        conn: &zbus::Connection,
        call: &zbus::Message,
        log: &Mutex<Vec<String>>,
    ) -> Reply {
        let header = call.header();
        let path = header.path().unwrap().as_str().to_owned();
        let is = |what: &str| path.contains(what);
        let member = header.member().unwrap().as_str().to_owned();
        let body = call.body();
        let asked = match member.as_str() {
            "Get" => format!("Get:{}", body.deserialize::<(String, String)>().unwrap().1),
            "GetName" => format!("GetName:{}", body.deserialize::<i32>().unwrap()),
            _ => member,
        };
        log.lock().unwrap().push(asked.clone());
        let value = |value: zbus::zvariant::Value<'static>| (value,);
        match asked.as_str() {
            "GetInterfaces" => {
                let interfaces = ["Accessible", "Component", "Action"]
                    .map(|interface| format!("org.a11y.atspi.{interface}"));
                conn.reply(&header, &interfaces.to_vec()).await
            }
            // WebKit's bridge names only its text nodes.
            "GetRoleName" if is("web") => {
                conn.reply(&header, &if is("static") { "text" } else { "" })
                    .await
            }
            "GetRoleName" => conn.reply(&header, &"push button").await,
            "GetRole" => {
                let role = if is("static") {
                    atspi::Role::Static
                } else {
                    atspi::Role::Button
                };
                conn.reply(&header, &(role as u32)).await
            }
            "GetState" => {
                let mut state = StateSet::new(State::Enabled);
                state.insert(State::Showing);
                let bits = state.bits();
                conn.reply(&header, &vec![bits as u32, (bits >> 32) as u32])
                    .await
            }
            "GetAll" if is("refuses") => {
                conn.reply_error(&header, "org.freedesktop.DBus.Error.Failed", &"no")
                    .await
            }
            "GetAll" => {
                let all: HashMap<&str, zbus::zvariant::Value<'_>> = HashMap::from([
                    ("Name", "Save".into()),
                    ("Description", " Writes the file ".into()),
                    ("ChildCount", 1i32.into()),
                    ("Locale", "C".into()),
                ]);
                conn.reply(&header, &all).await
            }
            "Get:Name" => conn.reply(&header, &value("Save".into())).await,
            "Get:Description" => {
                conn.reply(&header, &value(" Writes the file ".into()))
                    .await
            }
            "Get:ChildCount" => conn.reply(&header, &value(1i32.into())).await,
            "Get:NActions" => conn.reply(&header, &value(2i32.into())).await,
            "GetName:0" => conn.reply(&header, &"click").await,
            "GetName:1" => conn.reply(&header, &"").await,
            "GetChildren" => {
                let child = zbus::zvariant::ObjectPath::try_from("/child").unwrap();
                conn.reply(&header, &vec![(":1.99", child)]).await
            }
            other => {
                let error = format!("unexpected {other}");
                conn.reply_error(&header, "org.freedesktop.DBus.Error.UnknownMethod", &error)
                    .await
            }
        }
    }

    fn app() -> Option<App> {
        let (bus, address) = private_bus()?;
        let log = Arc::new(Mutex::new(Vec::new()));
        let (conn, name) = runtime().block_on(async {
            let service = zbus::connection::Builder::address(address.as_str())
                .unwrap()
                .name(WEB_PROCESS)
                .unwrap()
                .build()
                .await
                .unwrap();
            let name = service.unique_name().unwrap().to_string();
            let mut calls = zbus::MessageStream::from(&service);
            let log = log.clone();
            tokio::spawn(async move {
                while let Some(Ok(call)) = calls.next().await {
                    if call.message_type() == zbus::message::Type::MethodCall {
                        answer(&service, &call, &log).await.unwrap();
                    }
                }
            });
            let conn = AccessibilityConnection::from_address(address.parse().unwrap())
                .await
                .unwrap();
            (conn, name)
        });
        Some(App {
            _bus: bus,
            conn,
            name,
            log,
        })
    }

    const ONE_BY_ONE: ReadPlan = ReadPlan {
        batch_properties: false,
        web_process: false,
        child_cap: CHILD_ENUMERATION_CAP,
    };
    const GTK: ReadPlan = ReadPlan {
        batch_properties: true,
        ..ONE_BY_ONE
    };
    const WEBKIT: ReadPlan = ReadPlan {
        batch_properties: true,
        web_process: true,
        ..ONE_BY_ONE
    };

    impl App {
        /// One node's facts, and the calls they took, sorted.
        fn read(&self, bus: &str, path: &str, plan: ReadPlan) -> (NodeFacts<'_>, Vec<String>) {
            self.log.lock().unwrap().clear();
            let oref = RawObjectRef {
                name: bus.into(),
                path: path.into(),
            };
            let read = runtime().block_on(read_node(&self.conn, oref, None, 1, plan));
            let NodeRead::Facts(facts) = read else {
                panic!("{path} was not read");
            };
            let mut calls = std::mem::take(&mut *self.log.lock().unwrap());
            calls.sort();
            (*facts, calls)
        }
    }

    /// What a snapshot shows of a node, and so what no plan may change.
    fn shown(facts: &NodeFacts<'_>) -> impl PartialEq + std::fmt::Debug {
        let children = facts.children.as_ref().unwrap().as_ref().unwrap();
        (
            facts.role.clone(),
            facts.name.clone(),
            facts.description.clone(),
            facts.child_count,
            children.iter().map(|c| c.path.clone()).collect::<Vec<_>>(),
            facts.state,
        )
    }

    #[test]
    fn only_a_known_gtk_bridge_is_asked_for_all_properties_at_once() {
        for toolkit in ["gtk", "GTK"] {
            assert!(batches_properties(toolkit), "{toolkit}");
        }
        // `GetAll` crashes Qt5, which reports the same name as Qt6.
        for toolkit in ["Qt", "GAIL", "Chromium", "Gecko", "AccessKit", "VCL", ""] {
            assert!(!batches_properties(toolkit), "{toolkit}");
        }
        let batches = |bus, web, app| ReadPlan::new(bus, web, app, 1).batch_properties;
        assert!(batches(":1.4", false, Some(":1.4")));
        assert!(!batches(":1.5", false, Some(":1.4")));
        assert!(!batches(":1.4", false, None));
        assert!(batches(WEB_PROCESS, true, None));
    }

    #[test]
    fn a_batched_read_finds_the_same_facts_in_fewer_calls() {
        let Some(app) = app() else { return };
        let (slow, asked) = app.read(&app.name, "/button", ONE_BY_ONE);
        assert_eq!(
            asked,
            [
                "Get:ChildCount",
                "Get:Description",
                "Get:NActions",
                "Get:Name",
                "GetChildren",
                "GetInterfaces",
                "GetName:0",
                "GetName:1",
                "GetRoleName",
                "GetState",
            ]
        );
        assert_eq!(
            (slow.name.as_str(), slow.description.as_str()),
            ("Save", "Writes the file")
        );
        assert_eq!(
            slow.actions,
            ["click", ""],
            "a blank action keeps its index"
        );

        let (fast, asked) = app.read(&app.name, "/button", GTK);
        assert_eq!(
            asked,
            [
                "Get:NActions",
                "GetAll",
                "GetChildren",
                "GetInterfaces",
                "GetName:0",
                "GetName:1",
                "GetRoleName",
                "GetState",
            ]
        );
        assert_eq!(shown(&fast), shown(&slow));
        assert_eq!(fast.actions, slow.actions);
    }

    #[test]
    fn a_bridge_that_refuses_the_batch_is_read_one_property_at_a_time() {
        let Some(app) = app() else { return };
        let (expected, _) = app.read(&app.name, "/button", ONE_BY_ONE);
        let (facts, asked) = app.read(&app.name, "/refuses", GTK);
        assert_eq!(shown(&facts), shown(&expected));
        for property in ["Get:Name", "Get:ChildCount", "Get:Description"] {
            assert!(asked.iter().any(|call| call == property), "{asked:?}");
        }
    }

    #[test]
    fn a_web_process_node_is_named_by_its_role() {
        let Some(app) = app() else { return };
        let (facts, asked) = app.read(WEB_PROCESS, "/web/button", WEBKIT);
        assert_eq!(facts.role, "button");
        assert_eq!(facts.actions, ["click"]);
        assert_eq!(
            asked,
            [
                "GetAll",
                "GetChildren",
                "GetInterfaces",
                "GetName:0",
                "GetRole",
                "GetState",
            ]
        );
        // The one role whose own name is not the one `GetRole` maps to.
        let (facts, asked) = app.read(WEB_PROCESS, "/web/static", WEBKIT);
        assert_eq!(facts.role, "text");
        assert!(asked.contains(&"GetRoleName".to_owned()));
    }

    #[test]
    fn a_web_view_keeps_one_identity_and_its_extents_only_move() {
        assert_eq!(web_view_of(":1.7", None, 3), None);
        assert_eq!(web_view_of(WEB_PROCESS, None, 3), Some(3));
        let parent = Some((3, Some(":1.7")));
        assert_eq!(web_view_of(WEB_PROCESS, parent, 9), Some(3));
        assert_eq!(web_view_of(":1.7", parent, 9), Some(3));
        // Whatever a page embeds from elsewhere is not WebKit's.
        assert_eq!(web_view_of(":1.8", parent, 9), None);
        assert_eq!(web_view_of(":1.7", Some((3, None)), 9), None);

        assert_eq!(
            translation((5, 45, 80, 60), (105, 145, 80, 60)),
            Some((100, 100))
        );
        // A scaled or empty answer proves nothing about the rest of the view.
        assert_eq!(translation((5, 45, 80, 60), (105, 145, 160, 120)), None);
        assert_eq!(translation((0, 0, 0, 0), (0, 0, 0, 0)), None);
        assert_eq!(translation((-1, 0, 1, 1), (i32::MAX, 0, 1, 1)), None);

        let shifts = HashMap::from([(3, (100, 100))]);
        let shift = |role, view, wanted| window_shift(role, view, wanted, &shifts);
        let (screen, window) = (CoordType::Screen, CoordType::Window);
        assert_eq!(shift("button", Some(3), screen), Some((100, 100)));
        assert_eq!(shift("button", Some(3), window), None);
        assert_eq!(shift("scroll bar", Some(3), screen), None);
        assert_eq!(shift("button", Some(4), screen), None);
        assert_eq!(shift("button", None, screen), None);
    }
}
