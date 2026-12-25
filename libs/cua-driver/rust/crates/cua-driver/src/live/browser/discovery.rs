// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Select from the same visible, ranked windows as apps. Classification
//! uses process metadata only; `endpoint` uses a strictly read-only
//! `DevToolsActivePort` probe only when authorized and never opens a socket or
//! exposes WebSocket path tokens.

use super::Live;
use crate::live::os;
use anyhow::{ensure, Context, Result};
use cua_driver_core::browser::{
    access::{supported, Access},
    probe_active_port, ActivePortStatus, BrowserClassification,
};
use serde_json::{json, Value};
use std::path::Path;

fn endpoint_status_from_probe(cdp: &str, probe: Option<ActivePortStatus>) -> &'static str {
    if cdp == "attached" {
        return "open";
    }
    if cdp != "endpoint_required" {
        return "unknown";
    }
    match probe {
        Some(ActivePortStatus::Readable(_)) => "open",
        Some(ActivePortStatus::NotFound | ActivePortStatus::Invalid) => "closed",
        Some(ActivePortStatus::PermissionDenied) => "unreadable",
        Some(ActivePortStatus::Error(_)) | None => "unknown",
    }
}

async fn probe_endpoint_status(access: &Access, cdp: &str, profile: Option<&Path>) -> &'static str {
    if cdp != "endpoint_required" {
        return endpoint_status_from_probe(cdp, None);
    }
    let Some(dir) = profile.filter(|dir| !access.path_denied(dir)) else {
        return "unknown";
    };
    let dir = dir.to_path_buf();
    let status = tokio::task::spawn_blocking(move || probe_active_port(&dir))
        .await
        .ok();
    endpoint_status_from_probe(cdp, status)
}

impl Live {
    pub(in crate::live) async fn browser_hint(
        &self,
        access: &Access,
        class: &BrowserClassification,
        profile: Option<&Path>,
        pid: u32,
        window: Option<u64>,
        title: &str,
    ) -> Value {
        let attached = self.browser.attached().filter(|b| {
            b.driver.target.pid == pid
                && Some(b.window_id) == window
                && b.driver.target.verify().is_ok()
        });
        let cdp = if attached.is_some() {
            "attached"
        } else {
            access.status(
                class,
                json!({"pid":pid,"window_id":window,"session":self.driver.transport.as_deref()}),
                self.driver.foreground,
            )
        };
        let endpoint = probe_endpoint_status(access, cdp, profile).await;
        let can_launch_isolated = access.can_launch_isolated();
        let mut hint = json!({
            "engine": class.engine,
            "product": class.product_kind,
            "cdp": cdp,
            "endpoint": endpoint,
            "can_launch_isolated": can_launch_isolated,
            "activeTabHint": title.chars().take(120).collect::<String>(),
        });
        if let Some(id) = attached.map(|b| &b.tab_id) {
            hint["tab"] = json!(id);
        }
        hint
    }

    pub(super) async fn browser_window(
        &self,
        selector: Option<&super::request::Selector>,
        window_id: Option<u64>,
        exclude_pids: &[u32],
    ) -> Result<Window> {
        // Use the exact same app list (including `other_space` windows) as
        // `apps`. Once a selected process exits, only a newly verified,
        // unambiguous browser may be used.
        let selected = self.selected();
        let apps = self.listed().await?;
        let mut windows = Vec::new();
        for (pid, app) in apps {
            if exclude_pids.contains(&pid) {
                continue;
            }
            // An explicit selector is a constraint. Never fall back to
            // another process, even when the requested one just exited.
            if selector.is_some_and(|s| !s.matches(pid, &app.name)) {
                continue;
            }
            if os::browser(pid).await.as_ref().is_some_and(supported) {
                push_app_windows(&mut windows, pid, app, selector.is_some())?;
            }
        }
        finish_selection_for_window(windows, selector.is_some(), window_id, selected)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Window {
    pub pid: u32,
    pub id: u64,
    rank: Option<i64>,
    other_space: bool,
}

fn push_app_windows(
    windows: &mut Vec<Window>,
    pid: u32,
    app: crate::live::apps::App,
    has_selector: bool,
) -> Result<()> {
    ensure!(
        !has_selector || windows.is_empty(),
        "Multiple browser processes match app. Use a pid from apps instead."
    );
    let other_space = app.other_space;
    windows.extend(app.windows.into_iter().map(|(rank, id, _)| Window {
        pid,
        id,
        rank,
        other_space,
    }));
    Ok(())
}

fn finish_selection_for_window(
    mut windows: Vec<Window>,
    has_selector: bool,
    window_id: Option<u64>,
    selected: Option<u32>,
) -> Result<Window> {
    if let Some(id) = window_id {
        windows.retain(|w| w.id == id);
        ensure!(
            !windows.is_empty(),
            "No visible supported browser window matches pid/app and window_id {id}. Check apps."
        );
    }
    ensure!(
        !has_selector || !windows.is_empty(),
        "No visible supported browser window matches that pid or app. Check apps."
    );
    choose(windows, selected)
}

fn choose(mut windows: Vec<Window>, selected: Option<u32>) -> Result<Window> {
    if let Some(pid) = selected.filter(|&p| windows.iter().any(|w| w.pid == p)) {
        windows.retain(|w| w.pid == pid);
    }
    // Prefer on-screen browsers over apps open only on another Space unless an
    // explicit selector or `apps({"select": PID})` narrowed to the latter.
    if windows.iter().any(|w| !w.other_space) {
        windows.retain(|w| !w.other_space);
    }
    let front = windows
        .iter()
        .max_by_key(|w| w.rank)
        .context("No visible CDP browser. Open a supported browser or check apps.")?;
    ensure!(
        windows.len() == 1 || windows.iter().all(|w| w.rank.is_some()
            && (w.id == front.id && w.pid == front.pid || w.rank < front.rank)),
        "Ambiguous browser windows. Select a PID with apps and bring the intended window to the front."
    );
    Ok(*front)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::apps::App;

    fn win(pid: u32, id: u64, rank: Option<i64>, other_space: bool) -> Window {
        Window {
            pid,
            id,
            rank,
            other_space,
        }
    }

    #[test]
    fn prefer_selected_browser_then_unambiguous_front_never_enumeration_order() {
        let a = win(11, 1, Some(2), false);
        let b = win(22, 2, Some(3), false);
        assert_eq!(choose(vec![b, a], Some(11)).unwrap(), a);
        assert_eq!(choose(vec![a, b], None).unwrap(), b);
        assert_eq!(choose(vec![a, b], Some(77)).unwrap(), b);
        let alone = Window { rank: None, ..a };
        assert_eq!(choose(vec![alone], None).unwrap(), alone);
        assert!(choose(vec![alone, b], None).is_err());
        assert!(choose(vec![a, Window { rank: a.rank, ..b }], None).is_err());
        assert!(choose(vec![], None).is_err());
    }

    #[test]
    fn other_space_browser_windows_are_accepted_without_making_on_screen_ambiguous() {
        let on_screen = win(11, 1, Some(2), false);
        let other = win(22, 9, None, true);
        let second_other = win(33, 10, None, true);

        // Alone on another Space: usable even without a stacking rank.
        assert_eq!(choose(vec![other], None).unwrap(), other);
        // Explicitly selected on another Space: beats an on-screen browser.
        assert_eq!(choose(vec![on_screen, other], Some(22)).unwrap(), other);
        // Unselected with both on-screen and other-Space: prefers on-screen
        // instead of failing with an ambiguous-window error.
        assert_eq!(choose(vec![on_screen, other], None).unwrap(), on_screen);
        // Multiple unranked browsers on other Spaces stay ambiguous.
        assert!(choose(vec![other, second_other], None).is_err());

        // `push_app_windows` preserves `other_space` from `apps::App`.
        let app = App {
            name: "Google Chrome".into(),
            other_space: true,
            windows: vec![(None, 42, "Docs".into())],
            front: (i64::MIN, "Docs".into()),
        };
        let mut collected = Vec::new();
        push_app_windows(&mut collected, 22, app, true).unwrap();
        assert_eq!(collected, [win(22, 42, None, true)]);
        assert_eq!(
            finish_selection_for_window(collected, true, None, None).unwrap(),
            win(22, 42, None, true)
        );
    }

    #[test]
    fn explicit_window_id_selects_non_front_or_unranked_window() {
        let back = win(11, 101, Some(1), false);
        let front = win(11, 202, Some(5), false);
        let tied = win(11, 303, Some(5), false);
        assert_eq!(
            finish_selection_for_window(vec![back, front, tied], true, Some(101), None).unwrap(),
            back
        );
        assert_eq!(
            finish_selection_for_window(vec![front, tied], true, Some(303), None).unwrap(),
            tied
        );
        let err = finish_selection_for_window(vec![back, front], true, Some(999), None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("999"), "{err}");
    }

    #[test]
    fn endpoint_status_maps_read_only_probe_without_probing_unauthorized() {
        assert_eq!(endpoint_status_from_probe("attached", None), "open");
        assert_eq!(
            endpoint_status_from_probe("grant_required", Some(ActivePortStatus::Readable(9222))),
            "unknown"
        );
        assert_eq!(
            endpoint_status_from_probe("unavailable", Some(ActivePortStatus::Readable(9222))),
            "unknown"
        );
        assert_eq!(
            endpoint_status_from_probe("endpoint_required", Some(ActivePortStatus::Readable(9222))),
            "open"
        );
        assert_eq!(
            endpoint_status_from_probe("endpoint_required", Some(ActivePortStatus::NotFound)),
            "closed"
        );
        assert_eq!(
            endpoint_status_from_probe("endpoint_required", Some(ActivePortStatus::Invalid)),
            "closed"
        );
        assert_eq!(
            endpoint_status_from_probe(
                "endpoint_required",
                Some(ActivePortStatus::PermissionDenied)
            ),
            "unreadable"
        );
        assert_eq!(
            endpoint_status_from_probe(
                "endpoint_required",
                Some(ActivePortStatus::Error("io".into()))
            ),
            "unknown"
        );
        assert_eq!(
            endpoint_status_from_probe("endpoint_required", None),
            "unknown"
        );
    }
}
