// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The element under a point, and the action a click there means.

use super::*;

/// One node of a `GetAccessibleAtPoint` descent.
pub(super) struct HitNode<'a> {
    pub(super) acc: AccessibleProxy<'a>,
    pub(super) oref: RawObjectRef,
}

/// Descend from `start` through `Component.GetAccessibleAtPoint(Window)` until
/// the toolkit stops returning a deeper child. O(depth) round-trips instead of
/// a full tree walk — this is how AT-SPI clients are meant to hit-test.
///
/// `stacking` says how far the toolkit's answer can be trusted where siblings
/// overlap (see [`SiblingStacking`]).
pub(super) async fn descend_at_point<'a>(
    conn: &'a AccessibilityConnection,
    start: RawObjectRef,
    x: i32,
    y: i32,
    stacking: SiblingStacking,
) -> Vec<HitNode<'a>> {
    let mut chain: Vec<HitNode<'a>> = Vec::new();
    let mut current = start;
    for _ in 0..64 {
        let Some(Ok(acc)) = call(accessible_for(conn, &current)).await else {
            break;
        };
        let next = match call(acc.proxies()).await {
            Some(Ok(proxies)) => match call(proxies.component()).await {
                Some(Ok(component)) => {
                    call(component.get_accessible_at_point(x, y, CoordType::Window)).await
                }
                _ => None,
            },
            _ => None,
        };
        chain.push(HitNode {
            acc,
            oref: current.clone(),
        });
        let Some(Ok(next)) = next else { break };
        let Some(next) = RawObjectRef::from_atspi(&next) else {
            break;
        };
        if next.path.ends_with("/null") || next == current {
            break;
        }
        let next = match stacking {
            SiblingStacking::FirstMatch => later_sibling_on_top(conn, &current, &next, x, y)
                .await
                .unwrap_or(next),
            SiblingStacking::Topmost => next,
        };
        current = next;
    }
    chain
}

/// How a toolkit's `GetAccessibleAtPoint` picks among overlapping children.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum SiblingStacking {
    /// The answer is the child drawn on top.
    Topmost,
    /// ATK's container default (GTK 2 and 3): the *first* child, in child
    /// order, whose extents contain the point. A `GtkOverlay` lists its main
    /// child first and draws its overlays above it, so a banner shown over a
    /// button answers with the button underneath.
    FirstMatch,
}

impl SiblingStacking {
    pub(super) fn of_toolkit(name: &str, version: &str) -> Self {
        let name = name.trim();
        let gtk3_or_older = version
            .trim()
            .split('.')
            .next()
            .and_then(|major| major.parse::<u32>().ok())
            .is_some_and(|major| major < 4);
        if name.eq_ignore_ascii_case("gail") || (name.eq_ignore_ascii_case("gtk") && gtk3_or_older)
        {
            Self::FirstMatch
        } else {
            Self::Topmost
        }
    }

    pub(super) async fn of_app(app: &AccessibleProxy<'_>) -> Self {
        let inner = app.inner();
        let Some(application) = async {
            atspi::proxy::application::ApplicationProxy::builder(inner.connection())
                .cache_properties(zbus::proxy::CacheProperties::No)
                .destination(inner.destination().to_owned())
                .ok()?
                .build()
                .await
                .ok()
        }
        .await
        else {
            return Self::Topmost;
        };
        let name = call(application.toolkit_name()).await.and_then(Result::ok);
        let version = call(application.version()).await.and_then(Result::ok);
        match (name, version) {
            (Some(name), Some(version)) => Self::of_toolkit(&name, &version),
            _ => Self::Topmost,
        }
    }
}

/// Overlapping siblings of one parent the stacking check reads at most; a
/// container with more children (a list, a sheet) is not a stack.
pub(super) const STACKED_SIBLINGS_CAP: i32 = 32;

/// For a [`SiblingStacking::FirstMatch`] toolkit: the last showing child of
/// `parent` after `hit` whose extents contain the point, which the toolkit
/// draws over `hit`. `None` keeps the toolkit's answer.
pub(super) async fn later_sibling_on_top(
    conn: &AccessibilityConnection,
    parent: &RawObjectRef,
    hit: &RawObjectRef,
    x: i32,
    y: i32,
) -> Option<RawObjectRef> {
    let count = raw_child_count(conn.connection(), parent).await.ok()?;
    if !(2..=STACKED_SIBLINGS_CAP).contains(&count) {
        return None;
    }
    let index = call(accessible_for(conn, hit).await.ok()?.get_index_in_parent())
        .await?
        .ok()?;
    if index < 0 {
        return None;
    }
    let parent = accessible_for(conn, parent).await.ok()?;
    for sibling in (index + 1..count).rev() {
        let Some(Ok(child)) = call(parent.get_child_at_index(sibling)).await else {
            continue;
        };
        let Some(raw) = RawObjectRef::from_atspi(&child) else {
            continue;
        };
        let Ok(acc) = accessible_for(conn, &raw).await else {
            continue;
        };
        let Some(Ok(proxies)) = call(acc.proxies()).await else {
            continue;
        };
        let Some(Ok(component)) = call(proxies.component()).await else {
            continue;
        };
        if !matches!(
            call(component.contains(x, y, CoordType::Window)).await,
            Some(Ok(true))
        ) {
            continue;
        }
        if matches!(call(acc.get_state()).await, Some(Ok(state)) if is_showing_state(&state)) {
            return Some(raw);
        }
    }
    None
}

/// Hit-test `(win_x, win_y)` (window-local) inside `pid`'s application via
/// the toolkit's own `GetAccessibleAtPoint` and actuate the deepest node on
/// the chain that advertises a safe activation, preferring a real actuator
/// over a passive label. `xid` (when non-zero and resolvable) restricts the
/// descent to that window's frame. `Ok(None)` = nothing actionable there.
pub(crate) fn perform_action_at_point_in(
    req: crate::input::Request<'_>,
    pid: u32,
    xid: u64,
    win_x: i32,
    win_y: i32,
    skip_focus_roles: bool,
) -> Result<Option<AtPointHit>> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Some(ResolvedApp {
                app,
                children,
                scoped_frame,
            }) = resolve_app_for_pid(conn, pid, xid).await?
            else {
                return Ok(None);
            };
            let seeds = children.unwrap_or_default();
            let scoped = if scoped_frame.is_some() || xid == 0 {
                scoped_frame
            } else {
                resolve_window_frame(conn, pid, xid, &seeds).await
            };
            if scoped.is_none() && requires_frame_identity(xid) {
                return Ok(None);
            }
            // The toolkit's `Window` coordinate frame is not always the X11
            // client window the caller's pixels are relative to: VCL
            // (LibreOffice) measures from the WM frame, title bar included,
            // so a client-local point hit-tests one or two rows too high.
            // Re-base the point on the frame's own screen origin.
            let (hit_x, hit_y) = match scoped {
                Some(ordinal) => {
                    let frame_origin = decoration_frame_origin(conn, &app, &seeds[ordinal]).await;
                    let client_origin = (!crate::wayland::is_wayland())
                        .then(|| x11_window_origin(xid))
                        .flatten();
                    at_point_toolkit_coords((win_x, win_y), client_origin, frame_origin)
                }
                None => (win_x, win_y),
            };
            if (hit_x, hit_y) != (win_x, win_y) {
                tracing::debug!(
                    "at-point ({win_x},{win_y}) re-based to toolkit window coords ({hit_x},{hit_y})"
                );
            }
            let ordered: Vec<RawObjectRef> = match scoped {
                Some(ordinal) => seeds.get(ordinal).cloned().into_iter().collect(),
                None => seeds,
            };
            let stacking = SiblingStacking::of_app(&app).await;
            for seed in ordered {
                let chain = descend_at_point(conn, seed, hit_x, hit_y, stacking).await;
                if chain.len() <= 1 {
                    // The frame itself, or nothing: this top-level does not
                    // cover the point (or cannot hit-test). Try the next one.
                    continue;
                }
                return actuate_chain(req, &chain, hit_x, hit_y, skip_focus_roles).await;
            }
            Ok(None)
        },
        || Ok(None),
    )
}

/// The frame origin to re-base an at-point query on: the top-level's screen
/// origin for VCL (LibreOffice), whose `Window` coordinates start at the WM
/// frame, and `None` for every other toolkit. GTK and Chromium measure
/// `Window` coordinates from their client window but report the top-level's
/// screen extents including server-side decorations (Openbox, XFCE), so
/// adding that inset would hit-test a title bar too low; under client-side
/// decorations (GNOME) the inset is zero anyway.
pub(super) async fn decoration_frame_origin(
    conn: &AccessibilityConnection,
    app: &AccessibleProxy<'_>,
    frame: &RawObjectRef,
) -> Option<(i32, i32)> {
    if !toolkit_measures_from_frame(app).await {
        return None;
    }
    frame_screen_origin(conn, frame).await
}

pub(super) async fn toolkit_measures_from_frame(app: &AccessibleProxy<'_>) -> bool {
    toolkit_of(app)
        .await
        .is_some_and(|name| is_frame_coordinate_toolkit(&name))
}

/// VCL (LibreOffice) measures `Window` coordinates from the WM frame, title
/// bar included; the other toolkits measure from the client window.
pub(super) fn is_frame_coordinate_toolkit(toolkit_name: &str) -> bool {
    toolkit_name.trim().eq_ignore_ascii_case("vcl")
}

/// Screen origin of an application top-level as the toolkit reports it
/// (`Component.GetExtents(Screen)`), when that answer is trustworthy.
pub(super) async fn frame_screen_origin(
    conn: &AccessibilityConnection,
    seed: &RawObjectRef,
) -> Option<(i32, i32)> {
    let acc = call(accessible_for(conn, seed)).await?.ok()?;
    let raw = extents_in(&acc, CoordType::Screen).await?;
    let display = (!crate::wayland::is_wayland())
        .then(x11_display_size)
        .flatten();
    screen_extents_trusted(raw, display).then_some((raw.0, raw.1))
}

/// Largest offset between an X11 client origin and the toolkit's own frame
/// origin that still reads as decorations (a title bar, a border). Anything
/// larger is a mis-correlated frame, and the point is left alone.
pub(super) const FRAME_DELTA_MAX_PX: i32 = 128;

/// Translate a client-window-local point into the toolkit's `Window`
/// coordinate frame for `GetAccessibleAtPoint`. The toolkit frame origin is
/// where the top-level accessible says it is on screen; the client origin is
/// the X11 window the caller's pixels are relative to. Their difference is
/// the decoration inset the toolkit folds into its frame (0 for GTK, the
/// title bar height for VCL). Unknown origins or an implausible delta leave
/// the point untouched.
pub(crate) fn at_point_toolkit_coords(
    (x, y): (i32, i32),
    client_origin: Option<(i32, i32)>,
    frame_origin: Option<(i32, i32)>,
) -> (i32, i32) {
    let (Some((cx, cy)), Some((fx, fy))) = (client_origin, frame_origin) else {
        return (x, y);
    };
    let (dx, dy) = (cx - fx, cy - fy);
    if dx.abs() > FRAME_DELTA_MAX_PX || dy.abs() > FRAME_DELTA_MAX_PX {
        return (x, y);
    }
    (x + dx, y + dy)
}

/// Fire the right thing on a `GetAccessibleAtPoint` chain (frame first,
/// deepest hit last). The deepest node with a safe activation wins; a
/// container ancestor is never fired for a click on one of its items (see
/// [`at_point_activation_index`]). An item that advertises no Action is
/// selected through its container's `Selection` interface, the way a plain
/// click selects a file in a file manager; when that is not possible either,
/// `Ok(None)` leaves the point to the caller's real pointer press.
pub(super) async fn actuate_chain(
    req: crate::input::Request<'_>,
    chain: &[HitNode<'_>],
    win_x: i32,
    win_y: i32,
    skip_focus_roles: bool,
) -> Result<Option<AtPointHit>> {
    let deepest = chain.len() - 1;
    let mut deepest_role = String::new();
    let mut deepest_name = String::new();
    let mut deepest_has_action = false;
    let mut passive_fallback: Option<(usize, String, String, Vec<String>)> = None;
    for (depth, node) in chain.iter().enumerate().rev() {
        let Some(Ok(role)) = accessible_role_name(&node.acc).await else {
            continue;
        };
        let Some(Ok(ifaces)) = call(node.acc.get_interfaces()).await else {
            continue;
        };
        let has_action = ifaces.contains(Interface::Action);
        if depth == deepest {
            deepest_role = role.clone();
            deepest_name = call(node.acc.name())
                .await
                .and_then(|r| r.ok())
                .unwrap_or_default();
            deepest_has_action = has_action;
        }
        if depth != deepest && !deepest_has_action && is_selectable_item_role(&role) {
            // The point is on a label / icon inside a file or list item: a
            // plain click selects that item.
            if let Some(hit) =
                select_item_in_chain(chain, depth, &role, &deepest_name, skip_focus_roles).await
            {
                return Ok(Some(hit));
            }
            tracing::debug!(
                "hit-test ({win_x},{win_y}) -> depth {depth} {role:?} is a selectable item that cannot be selected through Selection; leaving it to a real click"
            );
            return Ok(None);
        }
        if !has_action {
            continue;
        }
        let Some(Ok(proxies)) = call(node.acc.proxies()).await else {
            continue;
        };
        let Some(Ok(ap)) = call(proxies.action()).await else {
            continue;
        };
        let actions = action_names(&ap).await;
        if depth == deepest && is_selectable_item_role(&role) {
            // A file / list item under a plain click is SELECTED; its own
            // `open` / `activate` is the double-click (Nautilus canvas items
            // advertise `open`, which launched the file). Select it through
            // the container; only fall back to the item's action when the
            // container cannot select.
            if let Some(hit) =
                select_item_in_chain(chain, deepest, &role, &deepest_name, skip_focus_roles).await
            {
                return Ok(Some(hit));
            }
            if actions.iter().any(|a| normalized_action_verb(a) == "open") {
                tracing::debug!(
                    "hit-test ({win_x},{win_y}) -> {role:?} {deepest_name:?} only offers `open`; leaving the selection to a real click"
                );
                return Ok(None);
            }
        }
        let Some(chosen) = at_point_activation_index(&role, &actions, depth == deepest) else {
            if depth != deepest
                && !deepest_has_action
                && activation_index(&role, &actions).is_some()
            {
                // The item under the point has no Action and this ancestor's
                // activation is a container's "open the selection": select
                // the item instead, else leave the point to a real pointer
                // press, which is what selects it.
                tracing::debug!(
                    "hit-test ({win_x},{win_y}) -> depth {depth} role={role:?} is a container over {deepest_role:?}: not firing {:?}",
                    activation_index(&role, &actions).and_then(|i| actions.get(i))
                );
                return Ok(select_item_in_chain(
                    chain,
                    deepest,
                    &deepest_role,
                    &deepest_name,
                    skip_focus_roles,
                )
                .await);
            }
            continue;
        };
        let name = call(node.acc.name())
            .await
            .and_then(|r| r.ok())
            .unwrap_or_default();
        if is_passive_role(&role) {
            if passive_fallback.is_none() {
                passive_fallback = Some((depth, role.clone(), name, actions.clone()));
            }
            continue;
        }
        if skip_focus_roles && is_focus_taking_role(&role) {
            // The caller has a real pointer: an entry / spin button /
            // cell gets the focus from a real press, not from
            // `doAction`. Fall through to that route.
            tracing::debug!(
                "hit-test ({win_x},{win_y}) -> depth {depth} role={role:?}: focus-taking, leaving it to a real click"
            );
            return Ok(None);
        }
        tracing::debug!(
            "hit-test ({win_x},{win_y}) -> depth {depth} role={role:?} name={name:?} path={} action={:?}",
            node.oref.path,
            actions.get(chosen)
        );
        let hit = AtPointHit::fired(
            actions.get(chosen).cloned().unwrap_or_default(),
            role.clone(),
            name,
            node.oref.path.clone(),
        );
        let before = before_action();
        match do_action(req, &ap, chosen as i32).await? {
            Some(true) => {
                after_action(before).await;
                return Ok(Some(hit));
            }
            // Declined (a closed VCL menu answers false): nothing fired, so
            // the caller falls through to the real pointer press.
            Some(false) => {
                tracing::debug!("hit-test doAction declined; falling through to the pointer route");
                return Ok(None);
            }
            // Dispatched; the reply waits on a nested main loop.
            None => return Ok(Some(hit)),
        }
    }
    if !deepest_has_action && is_selectable_item_role(&deepest_role) {
        if let Some(hit) = select_item_in_chain(
            chain,
            deepest,
            &deepest_role,
            &deepest_name,
            skip_focus_roles,
        )
        .await
        {
            return Ok(Some(hit));
        }
    }
    if let Some((depth, role, name, actions)) = passive_fallback {
        let node = &chain[depth];
        let Some(chosen) = activation_index(&role, &actions) else {
            return Ok(None);
        };
        let Some(Ok(proxies)) = call(node.acc.proxies()).await else {
            return Ok(None);
        };
        let Some(Ok(ap)) = call(proxies.action()).await else {
            return Ok(None);
        };
        // As above: only a declined action fired nothing. An unanswered one
        // was dispatched, and a later tier would send it again.
        if do_action(req, &ap, chosen as i32).await? != Some(false) {
            return Ok(Some(AtPointHit::fired(
                actions.get(chosen).cloned().unwrap_or_default(),
                role,
                name,
                node.oref.path.clone(),
            )));
        }
    }
    Ok(None)
}

/// Select the item under the point through its parent's `Selection`
/// interface: scanning the hit chain upward from the deepest node, the first
/// node with a selectable item role whose parent selects (Nautilus: `icon`
/// label -> `canvas` item -> `layered pane` with Selection) is cleared-and-
/// selected (`ClearSelection` + `SelectChild(index_in_parent)`) and read back
/// with `IsChildSelected`. `None` when nothing on the chain selects, the
/// toolkit refused, or the item is a grid cell and a real pointer is
/// available (`real_pointer_available`) — the caller then falls back to a
/// real pointer press.
pub(super) async fn select_item_in_chain(
    chain: &[HitNode<'_>],
    from_depth: usize,
    _role_hint: &str,
    _name_hint: &str,
    real_pointer_available: bool,
) -> Option<AtPointHit> {
    for item_depth in (1..=from_depth.min(chain.len() - 1)).rev() {
        let item = &chain[item_depth];
        let parent = &chain[item_depth - 1];
        let Some(Ok(item_role)) = accessible_role_name(&item.acc).await else {
            continue;
        };
        if !is_selectable_item_role(&item_role) {
            continue;
        }
        if real_pointer_available && is_cell_role(&item_role) {
            // `Selection.SelectChild` marks a Calc cell without moving the
            // cell cursor: a following type_text would land in the old
            // active cell. The caller's real press both selects and
            // focuses it.
            tracing::debug!(
                "{item_role:?} under the point is a grid cell; leaving it to the real pointer press instead of Selection.SelectChild"
            );
            return None;
        }
        let Some(Ok(ifaces)) = call(parent.acc.get_interfaces()).await else {
            continue;
        };
        if !ifaces.contains(Interface::Selection) {
            continue;
        }
        let item_name = call(item.acc.name())
            .await
            .and_then(|r| r.ok())
            .unwrap_or_default();
        let index = call(item.acc.get_index_in_parent()).await?.ok()?;
        if index < 0 {
            return None;
        }
        let proxies = call(parent.acc.proxies()).await?.ok()?;
        let selection = call(proxies.selection()).await?.ok()?;
        // Best effort: some containers refuse ClearSelection while still
        // honouring SelectChild (which then replaces a single selection).
        let _ = call(selection.clear_selection()).await;
        let accepted = call(selection.select_child(index)).await?.ok()?;
        if !accepted {
            tracing::debug!(
                "Selection.SelectChild({index}) refused by {}",
                parent.oref.path
            );
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let verified = matches!(
            call(selection.is_child_selected(index)).await,
            Some(Ok(true))
        );
        tracing::debug!(
            "selected child {index} ({item_role:?} {item_name:?}) of {} verified={verified}",
            parent.oref.path
        );
        return Some(AtPointHit {
            action: "select_child".to_owned(),
            role: item_role,
            name: item_name.clone(),
            path: item.oref.path.clone(),
            selected: Some(item_name),
            selection_verified: verified,
        });
    }
    None
}

/// Resolve a window-local pixel `(win_x, win_y)` to the deepest actionable
/// AT-SPI element covering it and perform its primary action.
///
/// This is the no-focus-steal way to land a *pixel* click on toolkits that drop
/// synthetic X11 pointer events. GTK3/4 take input via XInput2, so neither the
/// background `XSendEvent` path (synthetic, `send_event=True` — toolkits ignore
/// it) nor XTEST (its core events don't reach an XI2-only client; on a headless
/// Xvfb it also can't move a real device) actually clicks a GTK button. AT-SPI
/// `doAction` does, without activating or raising the window — the same path the
/// `element_index` click already uses, here driven by coordinates instead.
///
/// Hit-testing uses `Component.GetExtents(CoordType::Window)` so the caller's
/// window-local coordinates are compared directly against window-local widget
/// bounds — no screen-origin guessing. The smallest-area containing node wins so
/// a click lands on the button, not its enclosing panel. Returns `Ok(Some(action))`
/// when an element was actuated, `Ok(None)` when no actionable element covers the
/// point (the caller then falls back to the synthetic X11 path).
pub(crate) fn perform_action_at_point(
    req: crate::input::Request<'_>,
    pid: u32,
    win_x: i32,
    win_y: i32,
    skip_focus_roles: bool,
) -> Result<Option<AtPointHit>> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            let visited = match collect_visited(conn, pid).await? {
                Some(v) => v,
                None => return Ok(None),
            };
            let web_document_origin = web_document_origin_for_visited(&visited, pid, 0, None)
                .await
                .unwrap_or((0, 0));

            // Collect actionable nodes whose window-local bounds contain the point,
            // then let `select_click_target` pick the innermost *real actuator* —
            // preferring a button over its slightly-smaller inner label (GTK4 nests
            // one inside every button; an area-only pick lands on the inert label
            // and `do_action` silently no-ops). Pre-order keeps containers ahead of
            // children, but the area/role split is what actually disambiguates.
            let mut frames: Vec<(usize, i32, i32, u32, u32, bool)> = Vec::new();
            for (i, v) in visited.iter().enumerate() {
                if v.actions.is_empty()
                    || !v.has_component
                    || v.enabled == Some(false)
                    || is_container_role(&v.role)
                    || is_web_document_role(&v.role)
                    || crate::at_point_policy::is_top_level_shell_role(&v.role)
                {
                    continue;
                }
                let Some((x, y, w, h)) = window_extents(&v.acc).await else {
                    continue;
                };
                if w <= 0 || h <= 0 {
                    continue;
                }
                let (document_x, document_y) = if v.in_web_doc {
                    web_document_origin
                } else {
                    (0, 0)
                };
                frames.push((
                    i,
                    x + document_x,
                    y + document_y,
                    w as u32,
                    h as u32,
                    is_passive_role(&v.role),
                ));
            }

            let Some(idx) = select_click_target(&frames, win_x, win_y) else {
                return Ok(None);
            };
            let target = &visited[idx];
            if skip_focus_roles && is_focus_taking_role(&target.role) {
                return Ok(None);
            }
            if is_selectable_item_role(&target.role) {
                // A plain click on a file / list item selects it; its own
                // `open` / `activate` is the double-click. Leave it to the
                // caller's real pointer press.
                tracing::debug!(
                    "full-walk hit {:?} {:?} is a selectable item; not firing",
                    target.role,
                    target.name
                );
                return Ok(None);
            }
            let Some(action) = fire(req, target).await? else {
                return Ok(None);
            };
            Ok(Some(AtPointHit::fired(
                action,
                target.role.clone(),
                target.name.clone(),
                target.object_ref.path.clone(),
            )))
        },
        || Ok(None),
    )
}

/// Run `target`'s primary action and name it. `None` when it has none or the
/// toolkit declined it (a closed VCL menu), so the caller falls through to the
/// real pointer press.
async fn fire(req: crate::input::Request<'_>, target: &Visited<'_>) -> Result<Option<String>> {
    let Some(chosen) = activation_index(&target.role, &target.actions) else {
        return Ok(None);
    };
    let action = target
        .acc
        .proxies()
        .await
        .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?
        .action()
        .await
        .map_err(|e| anyhow!("Action unavailable: {e}"))?;
    match do_action(req, &action, chosen as i32).await? {
        Some(true) => {}
        Some(false) => {
            tracing::debug!("doAction declined at point; falling through to the pointer route");
            return Ok(None);
        }
        None => tracing::debug!("doAction dispatched but not acknowledged in time"),
    }
    Ok(Some(target.actions[chosen].clone()))
}

/// Vision/pixel click that actually lands — the Wayland answer (and a robust
/// GTK4 path generally). Maps a *screen* pixel to the smallest `element_index`
/// whose reconstructed screen frame covers it, then fires that element's
/// primary action via [`perform_action`].
///
/// Why not [`perform_action_at_point`]: that one hit-tests raw
/// `CoordType::Window` extents over an ad-hoc node set and `do_action`s the node
/// it resolves directly. On GTK4 that can land on an inner, non-actuating node
/// (a label inside the button) → a silent no-op that still returns `Some`
/// ("false success"). And on native Wayland there is no virtual-pointer click to
/// fall back to (Mutter drops synthetic pointer events). This routine instead
/// uses the SAME screen-frame reconstruction that `get_window_state` exposes to
/// the agent, via the GNOME Shell helper on Wayland and `_GTK_FRAME_EXTENTS` on
/// X11, and actuates by `element_index`, the click path already verified
/// working. So "click at pixel (x,y)" becomes "click the element the agent sees
/// there", with no pointer injection and no reliance on `CoordType::Screen`
/// (which GTK4 reports as (0,0)).
///
/// `screen_x`/`screen_y` are full-display screen pixels (what the vision
/// screenshot and `get_window_state` frames are in). Returns `Ok(Some(action))`
/// when AT-SPI accepts the action, `Ok(None)` when there is no target or the
/// action is rejected so the caller can fall back to its native injection path.
/// A `doAction` that fails after it was sent is [`InputMayHaveLanded`]: the
/// caller must not click again by another route.
pub(crate) fn perform_action_at_screen_point(
    req: crate::input::Request<'_>,
    pid: u32,
    xid: u64,
    screen_x: i32,
    screen_y: i32,
) -> Result<Option<String>> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            let Collected {
                visited,
                scoped_frame,
                ..
            } = match collect_visited_bounded(conn, pid, xid, None, None).await? {
                Some(walked) => walked,
                None => return Ok(None),
            };
            if !window_scope_proven_async(pid, xid, scoped_frame).await {
                return Err(WindowMembershipUnproven(WINDOW_SCOPE_UNPROVEN).into());
            }

            // Share snapshot correlation and geometry, including renderer-frame
            // rebasing and embedded WebProcess insets. Bounds retain application-
            // wide indices even when only the target window's nodes are emitted.
            let action_nodes: Vec<&Visited> = visited.iter().filter(|v| is_indexable(v)).collect();
            let frames: Vec<_> = element_bounds_for_visited(&visited, pid, xid, scoped_frame)
                .await
                .0
                .into_iter()
                .filter(|&(idx, ..)| {
                    !crate::at_point_policy::is_top_level_shell_role(&action_nodes[idx].role)
                        && action_nodes[idx].enabled != Some(false)
                })
                .map(|(idx, x, y, w, h)| {
                    (idx, x, y, w, h, is_passive_role(&action_nodes[idx].role))
                })
                .collect();

            let Some(idx) = select_click_target(&frames, screen_x, screen_y) else {
                return Ok(None);
            };
            fire(req, action_nodes[idx]).await
        },
        || Ok(None),
    )
}

/// Pick the `element_index` to actuate for a click at `(px, py)`. `frames` are
/// `(element_index, x, y, w, h, is_passive_label)` in the same coordinate space
/// as the point. Prefers the smallest covering *real actuator*; only falls back
/// to a passive label if nothing else covers the point. Smallest-area within a
/// class wins so the click lands on the button, not its enclosing panel.
/// Right/bottom edges are exclusive (`px < x + w`). `None` if nothing covers it.
pub(crate) fn select_click_target(
    frames: &[(usize, i32, i32, u32, u32, bool)],
    px: i32,
    py: i32,
) -> Option<usize> {
    let mut best_active: Option<(i64, usize)> = None;
    let mut best_passive: Option<(i64, usize)> = None;
    for &(idx, x, y, w, h, passive) in frames {
        let (w, h) = (w as i32, h as i32);
        if px >= x && px < x + w && py >= y && py < y + h {
            let area = (w as i64) * (h as i64);
            let slot = if passive {
                &mut best_passive
            } else {
                &mut best_active
            };
            if slot.map(|(a, _)| area < a).unwrap_or(true) {
                *slot = Some((area, idx));
            }
        }
    }
    best_active.or(best_passive).map(|(_, idx)| idx)
}

#[cfg(test)]
mod at_point_coords_tests {
    use super::at_point_toolkit_coords;

    #[test]
    fn only_gtk3_and_older_answer_at_point_with_the_first_matching_child() {
        use super::SiblingStacking::{FirstMatch, Topmost};
        let of = super::SiblingStacking::of_toolkit;
        assert_eq!(of("gtk", "3.24.49"), FirstMatch);
        assert_eq!(of("GAIL", "2.24.33"), FirstMatch);
        assert_eq!(of("GTK", "4.14.4"), Topmost);
        assert_eq!(of("gtk", ""), Topmost);
        assert_eq!(of("Qt", "5.15.13"), Topmost);
        assert_eq!(of("Chromium", "126.0"), Topmost);
        assert_eq!(of("VCL", "3.24"), Topmost);
    }

    #[test]
    fn vcl_title_bar_inset_is_added() {
        // Calc: X11 client at (70,64), VCL frame origin (70,27): +37 px.
        assert_eq!(
            at_point_toolkit_coords((315, 218), Some((70, 64)), Some((70, 27))),
            (315, 255)
        );
    }

    #[test]
    fn gtk_frame_equals_client_so_nothing_changes() {
        assert_eq!(
            at_point_toolkit_coords((315, 218), Some((70, 64)), Some((70, 64))),
            (315, 218)
        );
    }

    #[test]
    fn unknown_or_implausible_origins_leave_the_point() {
        assert_eq!(
            at_point_toolkit_coords((10, 20), None, Some((1, 2))),
            (10, 20)
        );
        assert_eq!(
            at_point_toolkit_coords((10, 20), Some((1, 2)), None),
            (10, 20)
        );
        assert_eq!(
            at_point_toolkit_coords((10, 20), Some((900, 64)), Some((70, 64))),
            (10, 20)
        );
    }
}
