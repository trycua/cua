// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Select from the same visible, ranked windows as apps. Classification
//! uses process metadata only and never probes a debugging endpoint.

use super::Live;
use crate::live::os;
use anyhow::{ensure, Context, Result};
use cua_driver_core::browser::{types::BrowserProcessRole, BrowserClassification};
use serde_json::{json, Value};

fn supported(class: &BrowserClassification) -> bool {
    class.supports_cdp
        && matches!(
            class.process_role,
            BrowserProcessRole::StandaloneConsumer | BrowserProcessRole::EmbeddedApplication
        )
}

impl Live {
    pub(in crate::live) fn browser_hint(
        &self,
        class: &BrowserClassification,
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
        } else if supported(class) {
            "available"
        } else {
            "unavailable"
        };
        let mut hint = json!({"engine":class.engine,"product":class.product_kind,"cdp":cdp,
            "activeTabHint":title.chars().take(120).collect::<String>()});
        if let Some(id) = attached.map(|b| &b.tab_id) {
            hint["tab"] = json!(id);
        }
        hint
    }

    pub(super) async fn browser_window(
        &self,
        selector: Option<&super::request::Selector>,
    ) -> Result<Window> {
        // Use exactly the selection apps reports. Once a selected process
        // exits, only a newly verified, unambiguous browser may be used.
        let selected = self.selected();
        let mut windows = Vec::new();
        for (pid, app) in self.visible().await? {
            // An explicit selector is a constraint. Never fall back to
            // another process, even when the requested one just exited.
            if selector.is_some_and(|s| !s.matches(pid, &app.name)) {
                continue;
            }
            if os::browser(pid).await.as_ref().is_some_and(supported) {
                ensure!(
                    selector.is_none() || windows.is_empty(),
                    "Multiple browser processes match app. Use a pid from apps instead."
                );
                windows.extend(app.windows.into_iter().map(|(rank, id, _)| Window {
                    pid,
                    id,
                    rank,
                }));
            }
        }
        ensure!(
            selector.is_none() || !windows.is_empty(),
            "No visible supported browser window matches that pid or app. Check apps."
        );
        choose(windows, selected)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) struct Window {
    pub pid: u32,
    pub id: u64,
    rank: Option<i64>,
}

fn choose(mut windows: Vec<Window>, selected: Option<u32>) -> Result<Window> {
    if let Some(pid) = selected.filter(|&p| windows.iter().any(|w| w.pid == p)) {
        windows.retain(|w| w.pid == pid);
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

    #[test]
    fn prefer_selected_browser_then_unambiguous_front_never_enumeration_order() {
        let a = Window {
            pid: 11,
            id: 1,
            rank: Some(2),
        };
        let b = Window {
            pid: 22,
            id: 2,
            rank: Some(3),
        };
        assert_eq!(choose(vec![b, a], Some(11)).unwrap(), a);
        assert_eq!(choose(vec![a, b], None).unwrap(), b);
        assert_eq!(choose(vec![a, b], Some(77)).unwrap(), b);
        let alone = Window { rank: None, ..a };
        assert_eq!(choose(vec![alone], None).unwrap(), alone);
        assert!(choose(vec![alone, b], None).is_err());
        assert!(choose(vec![a, Window { rank: a.rank, ..b }], None).is_err());
        assert!(choose(vec![], None).is_err());
    }
}
