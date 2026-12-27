// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Widget focus: who holds it, and giving it to an element.

use super::*;

/// Classify what holds keyboard focus in `pid`'s tree, so `type_text` can target
/// the thing the user just clicked rather than the first editable anywhere:
///   `Some(true)`  — a focused **editable** widget (a text entry/box). AT-SPI
///                   EditableText insertion targets it correctly.
///   `Some(false)` — a focused **non-editable** widget that still accepts typed
///                   input (a spreadsheet cell/grid, a terminal, a canvas). An
///                   AT-SPI editable search would grab the wrong field here (e.g.
///                   gnumeric's name box), so the caller should synth-type into
///                   the focused widget instead.
///   `None`        — nothing is focused (or the app is unreachable): fall back to
///                   the focus-free "first editable" path for background typing.
pub(crate) fn focused_is_editable(pid: u32) -> Result<Option<bool>> {
    bounded_for(
        INPUT_QUERY_BUDGET,
        async {
            let conn = shared_connection().await?;
            // O(1) answer from the focus-event log when available.
            if let Some((acc, _)) = focused_accessible_via_events(conn, pid).await {
                if let Some(Ok(ifaces)) = call(acc.get_interfaces()).await {
                    return Ok(Some(ifaces.contains(Interface::EditableText)));
                }
            }
            let visited = match collect_visited(conn, pid).await? {
                Some(v) => v,
                None => return Ok(None),
            };
            Ok(visited.iter().find(|v| v.focused).map(|v| v.has_editable))
        },
        || Ok(None),
    )
}

/// Role and name of the accessible holding the widget focus in `pid`, from
/// the focus-event log only (no walk): cheap enough to run after every
/// pointer press, so a grid click can name the cell it landed on
/// (LibreOffice reports "D2"). `None` when the log has nothing current.
pub(crate) fn focused_control(pid: u32) -> Option<(String, String)> {
    bounded_for(
        Duration::from_millis(400),
        async {
            let conn = shared_connection().await?;
            let Some((acc, focused_ref)) = focused_accessible_via_events(conn, pid).await else {
                return Ok(None);
            };
            let (role, name) = tokio::join!(accessible_role_name(&acc), call(acc.name()));
            let (Some(Ok(role)), Some(Ok(name))) = (role, name) else {
                return Ok(None);
            };
            // LibreOffice keeps the focus on the sheet's `table`; the current
            // cell is its active descendant (event log), else its selected
            // child.
            if role.eq_ignore_ascii_case("table") {
                let active = active_descendant_map()
                    .lock()
                    .unwrap()
                    .get(&focused_ref.bus)
                    .cloned();
                if let Some(path) = active {
                    let raw = RawObjectRef {
                        name: focused_ref.bus.clone(),
                        path,
                    };
                    if let Some(Ok(cell)) = call(accessible_for(conn, &raw)).await {
                        let (cell_role, cell_name) =
                            tokio::join!(accessible_role_name(&cell), call(cell.name()));
                        if let (Some(Ok(cell_role)), Some(Ok(cell_name))) = (cell_role, cell_name) {
                            if !cell_name.trim().is_empty() {
                                return Ok(Some((cell_role, cell_name)));
                            }
                        }
                    }
                }
                if let Some(Ok(proxies)) = call(acc.proxies()).await {
                    if let Some(Ok(selection)) = call(proxies.selection()).await {
                        if let Some(Ok(n)) = call(selection.n_selected_children()).await {
                            if n > 0 {
                                if let Some(Ok(child)) = call(selection.get_selected_child(0)).await
                                {
                                    if let Some(raw) = RawObjectRef::from_atspi(&child) {
                                        if let Some(Ok(cell)) =
                                            call(accessible_for(conn, &raw)).await
                                        {
                                            let (cell_role, cell_name) = tokio::join!(
                                                accessible_role_name(&cell),
                                                call(cell.name())
                                            );
                                            if let (Some(Ok(cell_role)), Some(Ok(cell_name))) =
                                                (cell_role, cell_name)
                                            {
                                                return Ok(Some((cell_role, cell_name)));
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Ok(Some((role, name)))
        },
        || Ok(None),
    )
    .ok()
    .flatten()
}

pub(super) async fn grab_focus(
    req: crate::input::Request<'_>,
    acc: &AccessibleProxy<'_>,
) -> Result<bool> {
    let proxies = acc
        .proxies()
        .await
        .map_err(|e| anyhow!("interface proxies unavailable: {e}"))?;
    let component = proxies
        .component()
        .await
        .map_err(|e| anyhow!("Component interface unavailable: {e}"))?;
    req.admit(|| ())?;
    let accepted = match call(component.grab_focus()).await {
        Some(Ok(focused)) => focused,
        Some(Err(e)) => return Err(anyhow!("Component.GrabFocus failed: {e}")),
        None => return Err(anyhow!("Component.GrabFocus timed out")),
    };
    if !accepted {
        return Ok(false);
    }
    let settle_deadline = tokio::time::Instant::now() + Duration::from_millis(500);
    while tokio::time::Instant::now() < settle_deadline {
        match tokio::time::timeout(Duration::from_millis(100), acc.get_state()).await {
            Ok(Ok(state)) if state.contains(State::Focused) => {
                note_focus_event(
                    acc.inner().destination().as_str(),
                    acc.inner().path().as_str(),
                    true,
                );
                return Ok(true);
            }
            _ => tokio::time::sleep(Duration::from_millis(20)).await,
        }
    }
    Ok(false)
}

/// [`focus_element`] on a snapshot-cached element identity.
pub(crate) fn focus_element_ref(
    req: crate::input::Request<'_>,
    object_ref: &ObjectRef,
) -> Result<bool> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, _) = live_accessible(conn, object_ref).await?;
            grab_focus(req, &acc).await
        },
        || Err(anyhow!("focus_element (cached element) timed out")),
    )
}

/// Give an indexed element keyboard focus through AT-SPI Component.GrabFocus
/// without activating or raising its toplevel window.
///
/// `GrabFocus` acknowledges the request before Chromium/Electron necessarily
/// updates its renderer-owned focused control. Sending key events immediately
/// after the acknowledgement can therefore split one string between the old
/// and new controls. Wait for the target's Focused state to become observable;
/// an acknowledgement without read-back is not sufficient for global input.
pub(crate) fn focus_element(req: crate::input::Request<'_>, pid: u32, idx: usize) -> Result<bool> {
    bounded_for(
        INDEX_RESOLVE_BUDGET,
        async {
            let conn = shared_connection().await?;
            let visited = collect_visited(conn, pid)
                .await?
                .ok_or_else(|| anyhow!("no AT-SPI application for pid {pid}"))?;
            let target = visited
                .iter()
                .filter(|v| is_indexable(v))
                .nth(idx)
                .ok_or_else(|| anyhow!("element {idx} not found (total: {})", visited.len()))?;
            grab_focus(req, &target.acc).await
        },
        || Err(anyhow!("focus_element timed out for pid {pid}")),
    )
}
