// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Classify only processes with visible windows. The hint is the public
//! window title. Discovery never probes an endpoint or requests access.

use super::{only, Live};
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
        let attached = self.browser.page.as_ref().filter(|p| {
            p.driver.target.pid == pid
                && Some(p.window) == window
                && p.driver.target.verify().is_ok()
        });
        let cdp = if attached.is_some() {
            "attached"
        } else if supported(class) {
            "attach"
        } else {
            "unavailable"
        };
        let mut hint = json!({"engine":class.engine, "product":class.product_kind,"cdp":cdp,
            "activeTabHint":title.chars().take(120).collect::<String>()});
        if let Some((_, tab)) = attached.and_then(|p| p.selected.as_ref()) {
            hint["tab"] = json!(tab);
        }
        hint
    }

    pub(super) async fn browser_windows(&self) -> Result<Vec<Window>> {
        let mut windows = Vec::new();
        for (pid, app) in self.visible().await? {
            let Some(class) = os::browser(pid).await else {
                continue;
            };
            for (rank, id, title) in app.windows {
                let mut info = self.browser_hint(&class, pid, Some(id), &title);
                info["pid"] = json!(pid);
                info["window_id"] = json!(id);
                info["app"] = json!(app.name);
                windows.push(Window {
                    pid,
                    id,
                    rank,
                    info,
                });
            }
        }
        windows.sort_by_key(|w| std::cmp::Reverse(w.rank));
        Ok(windows)
    }
}

pub(super) struct Window {
    pub pid: u32,
    pub id: u64,
    rank: Option<i64>,
    pub info: Value,
}

fn name_key(name: &str) -> String {
    name.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect()
}

pub(super) fn choose(windows: Vec<Window>, reference: &Value) -> Result<Window> {
    let mut matching = windows
        .into_iter()
        .filter(|w| w.info["cdp"] != "unavailable")
        .collect::<Vec<_>>();
    match reference {
        Value::Null => {}
        Value::Number(_) => matching.retain(|w| *reference == w.pid),
        Value::Object(_) => {
            only(
                reference,
                &[
                    "pid",
                    "window_id",
                    "app",
                    "engine",
                    "product",
                    "cdp",
                    "activeTabHint",
                    "tab",
                ],
            )?;
            ensure!(
                reference["pid"].is_u64() && reference["window_id"].is_u64(),
                "expected {{pid,window_id}}"
            );
            matching.retain(|w| reference["pid"] == w.pid && reference["window_id"] == w.id);
        }
        Value::String(name) => {
            let key = name_key(name);
            ensure!(!key.is_empty(), "empty browser name");
            matching.retain(|w| {
                ["app", "product"].iter().any(|field| {
                    let candidate = name_key(w.info[field].as_str().unwrap_or_default());
                    candidate == key
                        || candidate.strip_prefix("google") == Some(&key)
                        || candidate.strip_prefix("microsoft") == Some(&key)
                })
            });
        }
        _ => anyhow::bail!("expected a browser name, pid or {{pid,window_id}}"),
    }
    // Never infer a front window from enumeration order, an incomplete
    // stack, or a tie. An explicit window id needs no stacking information.
    let mut iter = matching.into_iter();
    let first = iter
        .next()
        .context("No matching CDP browser window. Use browser.list()")?;
    ensure!(
        iter.all(|w| w.rank.is_some() && w.rank < first.rank),
        "Ambiguous browser windows. Attach with {{pid,window_id}}"
    );
    Ok(first)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn window(id: u64, rank: Option<i64>) -> Window {
        Window {
            pid: 42,
            id,
            rank,
            info: json!({"app":"chrome", "product":"google_chrome", "cdp":"attach"}),
        }
    }

    #[test]
    fn attachment_needs_an_exact_window_or_an_unambiguous_front() {
        for reference in [
            Value::Null,
            json!("Chrome"),
            json!("Google Chrome"),
            json!(42),
        ] {
            assert_eq!(
                choose(vec![window(1, Some(2)), window(2, Some(1))], &reference)
                    .unwrap()
                    .id,
                1
            );
            for rank in [None, Some(2)] {
                let pair = || vec![window(1, Some(2)), window(2, rank)];
                assert!(choose(pair(), &reference).is_err());
                assert_eq!(
                    choose(pair(), &json!({"pid":42,"window_id":2})).unwrap().id,
                    2
                );
                assert_eq!(
                    choose(
                        pair(),
                        &json!({
                            "pid": 42,
                            "window_id": 2,
                            "app": "chrome",
                            "engine": "chromium",
                            "product": "google_chrome",
                            "cdp": "attach",
                            "activeTabHint": "New Tab"
                        })
                    )
                    .unwrap()
                    .id,
                    2
                );
            }
        }
        for bad in [
            json!(""),
            json!("chrom"),
            json!({"pid":42}),
            json!({"pid":42,"window_id":1,"session":"s"}),
        ] {
            assert!(choose(vec![window(1, None)], &bad).is_err());
        }
        let mut unsupported = window(3, None);
        unsupported.info["cdp"] = json!("unavailable");
        assert!(choose(vec![unsupported], &Value::Null).is_err());
    }
}
