// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! AT-SPI browser chrome. Stop at each document boundary so a page's ARIA
//! tabs, edit fields and buttons cannot be mistaken for browser controls.

use super::*;
use cua_driver_core::{
    browser::tabs::{
        address_field, BrowserQuery, BrowserReport, TabDecision, TabStrip, MAX_DEPTH, MAX_ELEMENTS,
    },
    os::Refusal,
};

pub(crate) fn inspect(query: &BrowserQuery<'_>) -> Result<BrowserReport, Refusal> {
    runtime().block_on(async {
        let deadline = query.deadline.into();
        let work = OP_DEADLINE.scope(deadline, async {
            let Ok(conn) = shared_connection().await else {
                return query.unknown();
            };
            let Some(strip) = read(conn, query).await else {
                return query.unknown();
            };
            match query.resolve(strip)? {
                TabDecision::Report(report) => Ok(report),
                TabDecision::Select((tab, frame)) => select(conn, query, &tab, &frame).await,
            }
        });
        tokio::time::timeout_at(deadline, work)
            .await
            .unwrap_or_else(|_| query.unknown())
    })
}

type Tab<'a> = (AccessibleProxy<'a>, RawObjectRef);

async fn read<'a>(
    conn: &'a AccessibilityConnection,
    query: &BrowserQuery<'_>,
) -> Option<TabStrip<Tab<'a>>> {
    let (pid, xid) = (query.pid, query.window_id);
    // Two browser profiles can share the same executable name. Only the
    // D-Bus owner checked under this window's PID policy may supply tabs.
    let app = resolve_application(conn, pid, xid, PidMatch::Exact)
        .await
        .ok()??;
    // Chromium enables its bridge lazily. Do not toggle any desktop setting.
    let _ = call(app.app.get_attributes()).await?;
    let seeds = match app.children {
        Some(seeds) => seeds,
        None => application_frames(&app.app).await?,
    };
    if seeds.len() > MAX_ELEMENTS {
        return None;
    }
    let ordinal = match app.scoped_frame {
        Some(ordinal) => ordinal,
        None => resolve_window_frame(conn, pid, xid, &seeds).await?,
    };
    let frame = seeds.get(ordinal)?;
    if frame.name != app.app.inner().destination().as_str() {
        return None;
    }
    let root = accessible_for(conn, frame).await.ok()?;
    if !is_window_role(&accessible_role_name(&root).await?.ok()?) {
        return None;
    }
    let title = call(root.name()).await?.ok()?;
    let mut strip = TabStrip::new(&title)?;
    if !crate::wayland::is_wayland() {
        let windows = bounded_blocking(move || crate::x11::list_windows_checked(Some(pid)))
            .await?
            .ok()?;
        let native = windows.iter().find(|w| w.xid == xid)?;
        strip.note(&native.title);
        // AT-SPI can publish one frame before it publishes another. Never
        // use the one-frame shortcut to read a different native window.
        if windows.len() > 1
            && seeds.len() == 1
            && (native.title != title || windows.iter().filter(|w| w.title == title).count() != 1)
        {
            return None;
        }
    }
    let mut budget = query.budget();
    let mut stack = vec![(frame.clone(), 0, false)];
    let mut seen = HashSet::new();
    while let Some((node, depth, in_strip)) = stack.pop() {
        if strip.is_private() {
            break;
        }
        if depth > MAX_DEPTH || !budget.admit() || !seen.insert(node.path.clone()) {
            return None;
        }
        // A foreign connection can contribute embedded content, never a
        // browser-owned tab or an address field.
        if node.name != frame.name {
            continue;
        }
        let acc = accessible_for(conn, &node).await.ok()?;
        let role = accessible_role_name(&acc).await?.ok()?.to_ascii_lowercase();
        if is_document_role(&role) {
            if matches!(role.as_str(), "document web" | "document frame") {
                if let Some(uri) = showing_document_url(&acc).await {
                    strip.document(uri);
                }
            }
            continue;
        }
        if matches!(
            role.as_str(),
            "menu" | "menu bar" | "menu item" | "popup menu" | "tool tip" | "notification"
        ) {
            continue;
        }
        let (name, description, count) = tokio::join!(
            call(acc.name()),
            call(acc.description()),
            call(raw_child_count(conn.connection(), &node))
        );
        let name = name?.ok()?;
        strip.note(&name);
        let description = description?.ok()?;
        strip.note(&description);
        if role == "page tab" && in_strip {
            let state = call(acc.get_state()).await?.ok()?;
            if state.contains(State::Defunct) {
                return None;
            }
            let identity = (&frame.name, &frame.path, &node.path);
            strip.tab(
                query,
                &identity,
                Some(&name),
                Some(state.contains(State::Selected)),
                (acc, frame.clone()),
            );
            continue;
        }
        if matches!(role.as_str(), "entry" | "text" | "combo box" | "search box")
            && (address_field(&name) || address_field(&description))
        {
            let state = call(acc.get_state()).await?.ok()?;
            if !state.contains(State::Focused) && !state.contains(State::Defunct) {
                if let Some(text) = interface_of::<TextProxy<'_>>(&acc).await {
                    if let Some(Ok(size @ 1..=8192)) = call(text.character_count()).await {
                        if let Some(Ok(value)) = call(text.get_text(0, size)).await {
                            strip.address(value);
                        }
                    }
                }
            }
        }
        let count = usize::try_from(count?.ok()?).ok()?;
        if count == 0 {
            continue;
        }
        if count > MAX_ELEMENTS.saturating_sub(seen.len() + stack.len()) {
            return None;
        }
        let children = call(raw_children(conn.connection(), &node)).await?.ok()?;
        if children.len() != count {
            return None;
        }
        let in_strip = in_strip || role == "page tab list";
        stack.extend(
            children
                .into_iter()
                .rev()
                .map(|child| (child, depth + 1, in_strip)),
        );
    }
    Some(strip)
}

async fn showing_document_url(acc: &AccessibleProxy<'_>) -> Option<String> {
    // Firefox keeps a document per tab in the frame. Even hidden documents
    // can have Visible set, but only the displayed one is Showing.
    let state = call(acc.get_state()).await?.ok()?;
    if !state.contains(State::Showing) || state.contains(State::Defunct) {
        return None;
    }
    let doc = interface_of::<DocumentProxy<'_>>(acc).await?;
    // Chromium and Gecko use different AT-SPI Document attribute names.
    for attr in ["URI", "DocURL"] {
        if let Some(Ok(uri)) = call(doc.get_attribute_value(attr)).await {
            if !uri.is_empty() {
                return Some(uri);
            }
        }
    }
    None
}

async fn select<'a>(
    conn: &'a AccessibilityConnection,
    query: &BrowserQuery<'_>,
    tab: &AccessibleProxy<'a>,
    frame: &RawObjectRef,
) -> Result<BrowserReport, Refusal> {
    let Some(action) = interface_of::<ActionProxy<'_>>(tab).await else {
        return query.unknown();
    };
    let Some(Ok(n @ 1..=16)) = call(action.n_actions()).await else {
        return query.unknown();
    };
    let mut index = None;
    for i in 0..n {
        let Some(Ok(name)) = call(action.get_name(i)).await else {
            return query.unknown();
        };
        if matches!(
            normalized_action_verb(&name).as_str(),
            "dodefault" | "activate" | "press" | "click" | "select" | "switch"
        ) {
            index = Some(i);
            break;
        }
    }
    let Some(index) = index else {
        return query.unknown();
    };
    let still_in_frame = || async {
        toplevel_of(conn, tab).await.is_some_and(|root| {
            root.inner().destination().as_str() == frame.name
                && root.inner().path().as_str() == frame.path
        })
    };
    if action_app_pid(&action).await != Some(query.pid) || !still_in_frame().await {
        return query.unknown();
    }
    query.admit_selection(crate::proc_fs::process_instance_id)?;
    if !matches!(
        do_action(Default::default(), &action, index).await,
        Ok(Some(true))
    ) {
        return query.confirmed(false);
    }
    loop {
        if matches!(call(tab.get_state()).await, Some(Ok(s)) if s.contains(State::Selected) && !s.contains(State::Defunct))
        {
            return query.confirmed(still_in_frame().await);
        }
        if remaining_budget() < Duration::from_millis(20) {
            return query.confirmed(false);
        }
        tokio::time::sleep(Duration::from_millis(15)).await;
    }
}
