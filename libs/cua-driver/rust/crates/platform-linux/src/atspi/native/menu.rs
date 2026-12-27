// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Menu paths, invoked without opening a menu where the toolkit allows it.

use super::*;

/// Whether the entries of a menubar menu that is not marked open are on
/// screen after all.
///
/// LibreOffice VCL never sets EXPANDED on an open menubar menu; its items are
/// simply SHOWING. gail (GTK2, e.g. GIMP 2.10) never sets EXPANDED either and
/// never marks a menu entry SHOWING, open or not (its entries are VISIBLE
/// only, closed or open, and the leading tearoff item carries no state at
/// all); what it does publish is FOCUSED on the menubar menu that is popped
/// up, which the caller checks first. With the focus elsewhere (the caller's
/// window is not active) the open menu is a mapped override-redirect window of
/// this pid, and its entries' screen extents lie inside it.
pub(super) async fn menu_entries_on_screen(
    conn: &AccessibilityConnection,
    pid: u32,
    entries: &[RawObjectRef],
    pid_popups: &mut Option<Vec<crate::input::PopupWindow>>,
) -> bool {
    let mut leading: Vec<AccessibleProxy<'_>> = Vec::new();
    for entry in entries.iter().take(MENU_PEEK_CHILDREN) {
        if let Some(Ok(entry)) = call(accessible_for(conn, entry)).await {
            if let Some(Ok(state)) = call(entry.get_state()).await {
                if is_showing_state(&state) {
                    return true;
                }
            }
            leading.push(entry);
        }
    }
    if pid_popups.is_none() {
        let popups = tokio::task::spawn_blocking(crate::input::mapped_popup_windows)
            .await
            .unwrap_or_default()
            .into_iter()
            .filter(|popup| popup.pid.is_none_or(|popup_pid| popup_pid == pid))
            .collect::<Vec<_>>();
        *pid_popups = Some(popups);
    }
    let Some(popups) = pid_popups.as_ref().filter(|popups| !popups.is_empty()) else {
        return false;
    };
    for entry in &leading {
        let Some((ex, ey, ew, eh)) = extents_in(entry, CoordType::Screen).await else {
            continue;
        };
        if ew <= 0 || eh <= 0 || ex < -100_000 || ey < -100_000 {
            continue;
        }
        let (cx, cy) = (ex + ew / 2, ey + eh / 2);
        if popups.iter().any(|popup| {
            cx >= popup.x
                && cy >= popup.y
                && cx < popup.x + popup.width as i32
                && cy < popup.y + popup.height as i32
        }) {
            return true;
        }
    }
    false
}

pub(super) fn is_menu_role(role: &str) -> bool {
    role.trim().to_ascii_lowercase().contains("menu")
}

pub(super) fn exact_menu_path_matches(visited: &[Visited<'_>], path: &[String]) -> Vec<usize> {
    let mut parents = ParentChain::default();
    cua_driver_core::accessibility::menu_matches(
        path,
        visited.iter().enumerate().map(|(i, n)| {
            let parent = parents.next(i, n.depth, n.frame_ordinal);
            (
                parent,
                is_menu_role(&n.role).then_some(n.name.as_str()),
                n.enabled,
            )
        }),
    )
}

/// Whether [`invoke_menu_path_in`] may open intermediate menus.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuOpening {
    /// Open each menu along the path when the final item cannot be reached
    /// directly (the window was activated for a foreground delivery).
    Allowed,
    /// Background delivery: never open a menu. An open GTK, Qt or VCL menu
    /// grabs the core keyboard and pointer, so the user's keystrokes land in
    /// the menu instead of their own window for as long as it stays open
    /// (trycua/cua#7371).
    Forbidden,
}

/// The final menu item cannot be reached without opening a menu, and the
/// delivery forbids opening one ([`MenuOpening::Forbidden`]). Nothing was
/// actuated.
#[derive(Debug, thiserror::Error)]
#[error("the menu item is only reachable by opening a menu ({detail})")]
pub(crate) struct MenuMustOpen {
    pub detail: String,
}

/// The unique live node for `path` (all of it, or a prefix) in one walk;
/// `Ok(None)` when no node matches it.
pub(super) fn resolve_menu_segment(
    visited: &[Visited<'_>],
    scoped_frame: Option<usize>,
    path: &[String],
) -> Result<Option<usize>> {
    let depth = path.len() - 1;
    let mut matches = exact_menu_path_matches(visited, path);
    if let Some(scope) = scoped_frame {
        matches.retain(|&index| visited[index].frame_ordinal == scope);
    }
    if matches.len() > 1 {
        matches = dedupe_menu_matches(visited, matches);
    }
    match matches.as_slice() {
        [index] => Ok(Some(*index)),
        [] => Ok(None),
        _ => anyhow::bail!(
            "menu path segment {depth} is ambiguous; read the window with get_window_state for \
             the exact menu titles"
        ),
    }
}

pub(super) fn menu_segment_not_found(depth: usize) -> anyhow::Error {
    anyhow!(
        "menu path segment {depth} was not found; read the window with get_window_state for the \
         exact menu titles"
    )
}

/// A menu node that opens a submenu rather than running a command: GTK and
/// Qt give it the `menu` role, a command item is `menu item` / `check menu
/// item` / `radio menu item`.
pub(super) fn opens_submenu(role: &str) -> bool {
    role.trim().eq_ignore_ascii_case("menu")
}

/// The decision for one resolved final item, before any action is fired.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum LeafPlan {
    /// Fire the item's own action; no menu opens.
    Direct,
    /// The item is itself a submenu: firing it opens a menu.
    OpensMenu,
}

pub(super) fn leaf_plan(role: &str) -> LeafPlan {
    if opens_submenu(role) {
        LeafPlan::OpensMenu
    } else {
        LeafPlan::Direct
    }
}

/// The Action proxy and safe activation index of `target`.
pub(super) async fn menu_node_action<'a>(
    target: &Visited<'a>,
    depth: usize,
) -> Result<(atspi::proxy::action::ActionProxy<'a>, i32)> {
    if target.enabled == Some(false) {
        anyhow::bail!("menu path segment {depth} is disabled");
    }
    let chosen = activation_index(&target.role, &target.actions)
        .ok_or_else(|| anyhow!("menu path segment {depth} has no safe activation action"))?;
    let proxies = target
        .acc
        .proxies()
        .await
        .map_err(|error| anyhow!("interface proxies unavailable: {error}"))?;
    let action = proxies
        .action()
        .await
        .map_err(|error| anyhow!("Action unavailable: {error}"))?;
    Ok((action, chosen as i32))
}

/// Fire the safe activation action of a menu on the path, to open it.
/// `Ok(false)` is the toolkit declining it.
pub(super) async fn fire_menu_node(target: &Visited<'_>, depth: usize) -> Result<bool> {
    let (action, index) = menu_node_action(target, depth).await?;
    action
        .do_action(index)
        .await
        .map_err(|error| anyhow!("doAction failed: {error}"))
}

/// [`invoke_menu_path`] scoped to the caller's native window: when the same
/// menu path exists under several top-levels of the process (LibreOffice
/// publishes every document window's menubar in one AT-SPI application),
/// the hop under `xid`'s frame wins instead of the path being ambiguous.
///
/// GTK 3 and Qt publish closed menus, so the final item is usually in the
/// first walk: its action is fired directly and no menu ever opens (GTK runs
/// the item's `activate` and leaves its menus unposted). Only when the item
/// is missing or declines a closed-menu action does the path open each menu
/// in turn, and only when `opening` allows it; otherwise [`MenuMustOpen`] is
/// returned with nothing actuated.
pub(crate) fn invoke_menu_path_in(
    pid: u32,
    xid: u64,
    path: &[String],
    opening: MenuOpening,
) -> Result<bool> {
    bounded(
        async {
            let conn = shared_connection().await?;
            let walk = || async {
                let collected =
                    collect_visited_bounded_opts(conn, pid, xid, None, None, true, None)
                        .await?
                        .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
                let scoped = collected.scoped_frame;
                if !menu_scope_proven(
                    requires_frame_identity(xid),
                    scoped,
                    window_scope_proven_async(pid, xid, scoped).await,
                ) {
                    anyhow::bail!(
                        "window_scope_unproven: cannot associate the menu with window {xid}"
                    );
                }
                Ok::<_, anyhow::Error>(collected)
            };
            let collected = walk().await?;
            let last = path.len() - 1;
            match resolve_menu_segment(&collected.visited, collected.scoped_frame, path)? {
                Some(index) => {
                    let target = &collected.visited[index];
                    if opening == MenuOpening::Forbidden
                        && leaf_plan(&target.role) == LeafPlan::OpensMenu
                    {
                        return Err(MenuMustOpen {
                            detail: format!(
                                "segment {last} is a submenu, and invoking it opens that menu"
                            ),
                        }
                        .into());
                    }
                    // The final item runs the command. Sent and answered, or
                    // sent and unanswered, it ends the call; an error reply is
                    // InputMayHaveLanded. Only a decline may open the menus.
                    let (action, chosen) = menu_node_action(target, last).await?;
                    match do_action(crate::input::Request::default(), &action, chosen).await? {
                        Some(true) => return Ok(true),
                        None => return Ok(false),
                        Some(false) => {}
                    }
                    if last == 0 {
                        anyhow::bail!("menu path segment {last} rejected its native action");
                    }
                    if opening == MenuOpening::Forbidden {
                        // Declined with its menu closed; the hop walk would
                        // open the menu. Nothing ran.
                        return Err(MenuMustOpen {
                            detail: "the app declines the item's action while its menu is closed"
                                .into(),
                        }
                        .into());
                    }
                }
                None if last == 0 => return Err(menu_segment_not_found(0)),
                None if opening == MenuOpening::Forbidden => {
                    return Err(MenuMustOpen {
                        detail: "the app does not publish the item until its menu opens".into(),
                    }
                    .into())
                }
                None => {}
            }
            drop(collected);
            for depth in 0..path.len() {
                let collected = walk().await?;
                let index = resolve_menu_segment(
                    &collected.visited,
                    collected.scoped_frame,
                    &path[..=depth],
                )?
                .ok_or_else(|| menu_segment_not_found(depth))?;
                let target = &collected.visited[index];
                if depth + 1 == path.len() {
                    let (action, chosen) = menu_node_action(target, depth).await?;
                    return run_menu_command(&action, chosen, depth).await;
                }
                if !fire_menu_node(target, depth).await? {
                    anyhow::bail!("menu path segment {depth} rejected its native action");
                }
                tokio::time::sleep(Duration::from_millis(80)).await;
            }
            Ok(true)
        },
        || Err(anyhow!("invoke_menu timed out for pid {pid}")),
    )
}

/// Fire the menu item at the end of the path, the one that runs the command.
/// `Ok(true)` when the toolkit accepted it, `Ok(false)` when it did not answer
/// in time: an item whose command opens a dialog answers only once the dialog
/// closes, so the command was sent and must not be refused (and invoked
/// again). An error reply is [`InputMayHaveLanded`].
pub(super) async fn run_menu_command(
    action: &atspi::proxy::action::ActionProxy<'_>,
    index: i32,
    depth: usize,
) -> Result<bool> {
    match do_action(crate::input::Request::default(), action, index).await? {
        Some(true) => Ok(true),
        Some(false) => Err(anyhow!(
            "menu path segment {depth} rejected its native action"
        )),
        None => Ok(false),
    }
}

/// Several nodes matched one menu path segment inside the scoped frame.
/// LibreOffice publishes its menubar twice per document frame (the VCL
/// menubar and its accessible mirror), so the same item shows up under two
/// parents: prefer the SHOWING instances, then collapse nodes that share one
/// D-Bus object path, and when what is left still carries one role and name
/// take the first (they are the same menu).
pub(super) fn dedupe_menu_matches(visited: &[Visited<'_>], matches: Vec<usize>) -> Vec<usize> {
    let showing: Vec<usize> = matches
        .iter()
        .copied()
        .filter(|index| visited[*index].showing && !visited[*index].offscreen)
        .collect();
    let mut candidates = if showing.is_empty() { matches } else { showing };
    let mut seen = std::collections::HashSet::new();
    candidates.retain(|index| {
        let node = &visited[*index];
        seen.insert((node.object_ref.bus.clone(), node.object_ref.path.clone()))
    });
    if candidates.len() > 1 {
        let first = &visited[candidates[0]];
        let same = candidates
            .iter()
            .all(|index| visited[*index].role == first.role && visited[*index].name == first.name);
        if same {
            candidates.truncate(1);
        }
    }
    candidates
}

#[cfg(test)]
mod menu_leaf_tests {
    use super::*;

    #[test]
    fn a_command_item_fires_directly_and_a_submenu_would_open_a_menu() {
        // trycua/cua#7371: background invoke_menu must never open a menu,
        // because an open menu grabs the user's keyboard. Command items run
        // through their own action; only a submenu node opens one.
        for role in [
            "menu item",
            "check menu item",
            "radio menu item",
            "Menu Item",
        ] {
            assert_eq!(leaf_plan(role), LeafPlan::Direct, "{role}");
        }
        for role in ["menu", "Menu", " menu "] {
            assert_eq!(leaf_plan(role), LeafPlan::OpensMenu, "{role}");
        }
    }
}
