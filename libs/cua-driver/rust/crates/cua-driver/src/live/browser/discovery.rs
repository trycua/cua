// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Select from the same visible, ranked windows as apps. Classification
//! uses process metadata only and never probes a debugging endpoint.

use super::Live;
use crate::live::os;
use anyhow::{ensure, Context, Result};
use cua_driver_core::browser::{
    access::{supported, Access},
    BrowserClassification,
};
use serde_json::{json, Value};

impl Live {
    pub(in crate::live) fn browser_hint(
        &self,
        access: &Access,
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
        } else {
            access.status(
                class,
                json!({"pid":pid,"window_id":window,"session":self.driver.transport.as_deref()}),
                self.driver.foreground,
            )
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
        // Use the exact same app list (including `other_space` windows) as
        // `apps`. Once a selected process exits, only a newly verified,
        // unambiguous browser may be used.
        let selected = self.selected();
        let apps = self.listed().await?;
        let mut windows = Vec::new();
        for (pid, app) in apps {
            // An explicit selector is a constraint. Never fall back to
            // another process, even when the requested one just exited.
            if selector.is_some_and(|s| !s.matches(pid, &app.name)) {
                continue;
            }
            if os::browser(pid).await.as_ref().is_some_and(supported) {
                push_app_windows(&mut windows, pid, app, selector.is_some())?;
            }
        }
        finish_selection(windows, selector.is_some(), selected)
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

fn finish_selection(
    windows: Vec<Window>,
    has_selector: bool,
    selected: Option<u32>,
) -> Result<Window> {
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
            finish_selection(collected, true, None).unwrap(),
            win(22, 42, None, true)
        );
    }
}
