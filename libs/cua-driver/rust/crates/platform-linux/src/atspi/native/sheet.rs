// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native spreadsheet tables expose billions of logical children, including
//! cells outside the viewport. Observe through the grid's own hit test.
//! A named input separately resolves one cell and checks the address field.

use super::{
    accessible_for, bounded_for, call, is_enabled_state, live_accessible, shared_connection,
    toolkit_of, AccessibilityConnection, AccessibleProxy, CoordType, ObjectRef, RawObjectRef,
    REF_ACTION_BUDGET,
};
use crate::atspi::AtspiTreeResult;
use anyhow::{anyhow, bail, ensure, Context, Result};
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::State;
use std::time::Duration;

async fn spreadsheet<'a>(
    conn: &'a AccessibilityConnection,
    grid: &ObjectRef,
) -> Result<AccessibleProxy<'a>> {
    let (sheet, role) = live_accessible(conn, grid).await?;
    ensure!(
        role == "table"
            && toolkit_of(&sheet)
                .await
                .is_some_and(|s| s.eq_ignore_ascii_case("gtk")),
        "spreadsheet target changed"
    );
    let parent = call(sheet.parent())
        .await
        .context("missing sheet parent")??;
    let parent = RawObjectRef::from_atspi(&parent)
        .filter(|p| p.name == grid.bus)
        .context("missing sheet owner")?;
    let doc = accessible_for(conn, &parent).await?;
    ensure!(
        call(doc.get_role_name())
            .await
            .context("missing document role")??
            == "document spreadsheet",
        "not a native spreadsheet"
    );
    Ok(sheet)
}

/// The actor can distinguish a verified sheet with a partial/empty text
/// sample from an arbitrary table. Never infer a document from its title.
pub(crate) fn visible(tree: &AtspiTreeResult) -> Option<Vec<(String, String)>> {
    if !tree.trusted
        || !tree.window_scoped
        || !tree
            .observations
            .iter()
            .any(|v| v.role == "document spreadsheet")
    {
        return None;
    }
    let mut tables = tree.nodes.iter().filter(|v| v.role == "table");
    let grid = tables.next()?.object_ref.as_ref()?;
    if tables.next().is_some() {
        return None;
    }
    bounded_for(
        Duration::from_millis(450),
        async {
            let conn = shared_connection().await?;
            let sheet = spreadsheet(conn, grid).await?;
            let mut cells = Vec::new();
            // On a slow bus keep the completed prefix. This is context,
            // never a source of new element tokens or a write predicate.
            let _ = tokio::time::timeout(
                Duration::from_millis(360),
                sample(conn, grid, &sheet, &mut cells),
            )
            .await;
            Ok(cells)
        },
        || bail!("spreadsheet sample expired"),
    )
    .ok()
}

async fn sample(
    conn: &AccessibilityConnection,
    grid: &ObjectRef,
    sheet: &AccessibleProxy<'_>,
    cells: &mut Vec<(String, String)>,
) -> Result<()> {
    let parts = sheet.proxies().await?;
    let surface = parts.component().await?;
    let coords = CoordType::Window;
    let (left, top, width, height) = surface.get_extents(coords).await?;
    let right = left.saturating_add(width);
    let bottom = top.saturating_add(height);
    let (mut x, mut y) = (left, top);
    let mut next_row = bottom;
    // Walk by actual edges. Neither hidden rows nor hidden columns have
    // hit points. Every iteration consumes a probe, even on malformed data.
    for _ in 0..160 {
        if y >= bottom || x >= right {
            break;
        }
        let target = surface.get_accessible_at_point(x, y, coords).await?;
        let Some(child) = RawObjectRef::from_atspi(&target).filter(|p| p.name == grid.bus) else {
            break;
        };
        let cell = accessible_for(conn, &child).await?;
        let parent = cell.parent().await?;
        if parent.name_as_str() != Some(&grid.bus)
            || parent.path_as_str() != grid.path
            || cell.get_role_name().await? != "table cell"
        {
            break;
        }
        let proxies = cell.proxies().await?;
        let (cx, cy, w, h) = proxies.component().await?.get_extents(coords).await?;
        let (end, below) = (cx.saturating_add(w), cy.saturating_add(h));
        if !(cx..end).contains(&x) || !(cy..below).contains(&y) {
            break;
        }
        let state = cell.get_state().await?;
        if state.contains(State::Showing)
            && state.contains(State::Visible)
            && !state.contains(State::Defunct)
        {
            let text = proxies.text().await?;
            let len = text.character_count().await?;
            if len > 0 {
                let name = cell.name().await?;
                let mut value = text.get_text(0, len.min(160)).await?;
                if len > 160 {
                    value.push('…');
                }
                if name.len() <= 10 && !value.is_empty() {
                    cells.push((name, value));
                }
            }
        }
        next_row = next_row.min(below);
        x = end;
        if x >= right {
            y = next_row;
            next_row = bottom;
            x = left;
        }
    }
    Ok(())
}

/// Selection.SelectChild can highlight a cell while leaving the text
/// cursor elsewhere. Focus the exact named cell and require independent
/// confirmation from the address field before permitting the next step.
pub(crate) fn select(
    grid: &ObjectRef,
    field: &ObjectRef,
    tab: Option<&ObjectRef>,
    [row, column]: [i32; 2],
    name: &str,
    pid: u32,
    xid: u64,
) -> Result<bool> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            ensure!(grid.bus == field.bus, "spreadsheet address field changed");
            let sheet = spreadsheet(conn, grid).await?;
            let proxies = sheet.proxies().await?;
            let table = proxies.table().await?;
            let target = call(table.get_accessible_at(row, column))
                .await
                .context("cell lookup timed out")??;
            let cell = RawObjectRef::from_atspi(&target)
                .filter(|p| p.name == grid.bus)
                .context("missing spreadsheet cell")?;
            let cell = accessible_for(conn, &cell).await?;
            ensure!(
                call(cell.get_role_name())
                    .await
                    .context("missing cell role")??
                    == "table cell"
                    && call(cell.name()).await.context("missing cell name")?? == name,
                "cell does not match address"
            );
            let state = call(cell.get_state())
                .await
                .context("missing cell state")??;
            ensure!(
                is_enabled_state(&state)
                    && state.contains(State::Focusable)
                    && !state.contains(State::Defunct),
                "cell unavailable"
            );
            // A change of sheet need not change the window title, the
            // grid object, or the string displayed in the address field.
            if let Some(tab) = tab {
                ensure!(grid.bus == tab.bus, "spreadsheet tab changed");
                let (page, role) = live_accessible(conn, tab).await?;
                let state = call(page.get_state())
                    .await
                    .context("missing tab state")??;
                if role != "page tab"
                    || !state.contains(State::Selected)
                    || state.contains(State::Defunct)
                {
                    return Err(super::CachedElementGone("spreadsheet tab changed".into()).into());
                }
            }
            let (readout, role) = live_accessible(conn, field).await?;
            ensure!(role == "text", "spreadsheet address field changed");
            let parts = readout.proxies().await?;
            let text = parts.text().await?;
            let proxies = cell.proxies().await?;
            let component = proxies.component().await?;
            ensure!(
                crate::input::focus_guard::live::active(pid, xid),
                "cell dispatch ended"
            );
            crate::input::action::admit(|| ())?;
            ensure!(
                super::send_input("focus cell", component.grab_focus()).await?,
                "cell focus was declined"
            );
            for _ in 0..10 {
                if matches!(call(text.get_text(0,-1)).await,Some(Ok(value)) if value==name) {
                    return Ok(true);
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            bail!("cell focus unconfirmed. Check the new view before editing.")
        },
        || Err(anyhow!("cell selection timed out. Check the new view.")),
    )
}
