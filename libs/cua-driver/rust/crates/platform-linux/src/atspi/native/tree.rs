// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! GTK exposes different row operations on the very same accessible.
//! Check the resulting state on that object, including for page selection.

use super::{
    accessible_for, action_names, bounded_for, call, do_action, is_enabled_state, live_accessible,
    shared_connection, toolkit_of, ObjectRef, RawObjectRef, REF_ACTION_BUDGET,
};
use anyhow::{anyhow, bail, ensure, Context, Result};
use atspi::proxy::proxy_ext::ProxyExt;
use atspi::State;
use std::time::Duration;

/// A GTK button can run a nested dialog while its AT-SPI action is
/// pending. In that case even a separate client cannot read the dialog.
/// Offer a pointer target only when GTK's own hit test from the observed
/// frame confirms this exact button at its freshly queried center.
pub(crate) fn button_point(
    button: &ObjectRef,
    id: &crate::atspi::AtspiIdentity,
) -> Result<Option<(i32, i32)>> {
    use super::{descend_at_point, CoordType, SiblingStacking};
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (acc, role) = live_accessible(conn, button).await?;
            // GTK bridges expose both names for this role.
            if !matches!(role.as_str(), "button" | "push button")
                || !toolkit_of(&acc)
                    .await
                    .is_some_and(|name| name.eq_ignore_ascii_case("gtk"))
                || id.frame_bus_name != button.bus
            {
                return Ok(None);
            }
            let Some(Ok(state)) = call(acc.get_state()).await else {
                return Ok(None);
            };
            if !state.contains(State::Showing) || !is_enabled_state(&state) {
                return Ok(None);
            }
            let proxies = acc.proxies().await?;
            let component = proxies.component().await?;
            let Some(Ok((x, y, w, h))) = call(component.get_extents(CoordType::Window)).await
            else {
                return Ok(None);
            };
            if x < 0 || y < 0 || w <= 0 || h <= 0 {
                return Ok(None);
            }
            let x = x.saturating_add(w / 2);
            let y = y.saturating_add(h / 2);
            let frame = RawObjectRef {
                name: id.frame_bus_name.clone(),
                path: id.frame_path.clone(),
            };
            let stacking = SiblingStacking::of_app(&acc).await;
            let path = descend_at_point(conn, frame, x, y, stacking).await;
            Ok(path
                .iter()
                .any(|node| node.oref.name == button.bus && node.oref.path == button.path)
                .then_some((x, y)))
        },
        || Ok(None),
    )
}

/// Selection.SelectChild can highlight a cell while leaving the text
/// cursor elsewhere. Focus the exact named cell and require independent
/// confirmation from the address field before permitting the next step.
pub(crate) fn select_cell(
    grid: &ObjectRef,
    field: &ObjectRef,
    [row, column]: [i32; 2],
    name: &str,
    pid: u32,
    xid: u64,
) -> Result<bool> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (sheet, role) = live_accessible(conn, grid).await?;
            ensure!(
                role == "table"
                    && grid.bus == field.bus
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

/// Some GTK page tabs have no Action interface. Their parent owns
/// Selection. Check the reverse link before using its transient index,
/// then check the original tab. Never clear or act on the old selection.
pub(crate) fn select_tab(object: &ObjectRef) -> Result<bool> {
    use super::{send_input, CachedElementGone, InputMayHaveLanded};
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (tab, role) = live_accessible(conn, object).await?;
            if role != "page tab" {
                return Err(CachedElementGone("page tab changed".into()).into());
            }
            if !toolkit_of(&tab)
                .await
                .is_some_and(|s| s.eq_ignore_ascii_case("gtk"))
            {
                return Ok(false);
            }
            let parent = call(tab.parent())
                .await
                .context("page parent unavailable")??;
            let parent = RawObjectRef::from_atspi(&parent)
                .filter(|p| p.name == object.bus)
                .context("missing tab owner")?;
            let list = accessible_for(conn, &parent).await?;
            ensure!(
                call(list.get_role_name())
                    .await
                    .context("missing list role")??
                    == "page tab list",
                "not a tab list"
            );
            let proxies = list.proxies().await?;
            let selection = proxies.selection().await?;
            let index = call(tab.get_index_in_parent())
                .await
                .context("tab index unavailable")??;
            if index < 0
                || !call(list.get_child_at_index(index))
                    .await
                    .and_then(Result::ok)
                    .and_then(|child| RawObjectRef::from_atspi(&child))
                    .is_some_and(|child| child.name == object.bus && child.path == object.path)
            {
                return Err(CachedElementGone("page tab moved".into()).into());
            }
            let state = call(tab.get_state()).await.context("tab unavailable")??;
            if state.contains(State::Defunct) || !is_enabled_state(&state) {
                return Err(CachedElementGone("tab unavailable".into()).into());
            }
            if !state.contains(State::Selected) {
                crate::input::action::admit(|| ())?;
                if !send_input("select tab", selection.select_child(index)).await?
                    || !matches!(call(tab.get_state()).await, Some(Ok(s)) if s.contains(State::Selected))
                {
                    return Err(InputMayHaveLanded("cannot confirm page selection".into()).into());
                }
            }
            Ok(true)
        },
        || Err(InputMayHaveLanded("tab selection timed out".into()).into()),
    )
}

/// True only for a state change verified on the original object. An open
/// receipt is unverified. Never retry a toggle or an unacknowledged action.
pub(crate) fn perform(object: &ObjectRef, command: &str, pid: u32, xid: u64) -> Result<bool> {
    bounded_for(
        REF_ACTION_BUDGET,
        async {
            let conn = shared_connection().await?;
            let (cell, role) = live_accessible(conn, object).await?;
            ensure!(
                role == "table cell"
                    && toolkit_of(&cell)
                        .await
                        .is_some_and(|s| s.eq_ignore_ascii_case("gtk")),
                "tree requires a GTK tree table cell"
            );
            // A GTK column with multiple renderers has one shared cell
            // between the named renderer and the tree. Validate that path
            // without redirecting the action to the parent or a sibling.
            let mut node = cell.clone();
            for depth in 0..=1 {
                let parent = call(node.parent())
                    .await
                    .context("tree parent unavailable")??;
                let parent = RawObjectRef::from_atspi(&parent)
                    .filter(|p| p.name == object.bus)
                    .context("missing tree parent")?;
                let parent = accessible_for(conn, &parent).await?;
                match call(parent.get_role_name())
                    .await
                    .context("missing tree role")??
                    .as_str()
                {
                    "tree table" => break,
                    "table cell" if depth == 0 => node = parent,
                    _ => bail!("tree requires a GTK tree table cell"),
                }
            }
            let proxies = cell.proxies().await?;
            let ap = proxies.action().await?;
            let actions = action_names(&ap).await;
            let state = call(cell.get_state())
                .await
                .context("tree cell did not respond")??;
            ensure!(
                is_enabled_state(&state) && !state.contains(State::Defunct),
                "tree cell unavailable"
            );
            let group = state.contains(State::Expandable);
            let (verb, want) = match command {
                "expand" | "collapse" if group => ("expand or contract", Some(command == "expand")),
                "open" if !group => ("activate", None),
                "open" => bail!("expand this group first, then open a leaf"),
                _ => bail!("tree cell is not an expandable group"),
            };
            if want == Some(state.contains(State::Expanded)) {
                return Ok(true);
            }
            let index = actions
                .iter()
                .position(|name| name == verb)
                .context("tree action unavailable")?;
            ensure!(
                crate::input::focus_guard::live::active(pid, xid),
                "tree dispatch ended"
            );
            crate::input::action::admit(|| ())?;
            ensure!(
                do_action(&ap, index as i32).await? == Some(true),
                "tree action not acknowledged. Inspect the new view."
            );
            let Some(want) = want else {
                return Ok(false);
            };
            for _ in 0..10 {
                let state = call(cell.get_state())
                    .await
                    .context("tree cell no longer available")??;
                if state.contains(State::Expandable)
                    && !state.contains(State::Defunct)
                    && state.contains(State::Expanded) == want
                {
                    return Ok(true);
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
            bail!("tree state could not be confirmed. Inspect the new view.")
        },
        || Err(anyhow!("tree action timed out. Inspect the new view.")),
    )
}
