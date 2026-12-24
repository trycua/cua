// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Select from the same visible, ranked windows as apps. Classification
//! uses process metadata only and never probes a debugging endpoint.

use super::Live;
use crate::live::os;
use anyhow::{ensure, Context, Result};
use cua_driver_core::{
    authorization::{authorize_tool_call_with_context, launch_grant_enabled, PermissionMode},
    browser::{
        existing_profile_setup_descriptor, types::BrowserProcessRole, BrowserClassification,
    },
    session_authorization::{configured_registry, EffectiveAuthorizationContext},
    session_manifest::ManifestDecision,
};
use serde_json::{json, Value};
use std::sync::Arc;

fn supported(class: &BrowserClassification) -> bool {
    class.supports_cdp
        && matches!(
            class.process_role,
            BrowserProcessRole::StandaloneConsumer | BrowserProcessRole::EmbeddedApplication
        )
}

/// Packed MCP uses the daemon's process authorization and has no embedding
/// approval callback. Discovery never requests consent or dispatches a tool.
pub(in crate::live) struct Access {
    context: Arc<EffectiveAuthorizationContext>,
    prepare: bool,
    grant: bool,
}

impl Access {
    pub(in crate::live) fn configured(prepare: bool) -> Option<Self> {
        let context = configured_registry()
            .and_then(|r| r.legacy_context())
            .ok()?;
        Some(Self {
            context,
            prepare,
            grant: launch_grant_enabled("existing_profile"),
        })
    }

    fn needs_grant(&self) -> bool {
        self.context.mode() == PermissionMode::Standard && !self.grant
    }

    pub(in crate::live) fn instructions(&self) -> &'static str {
        if self.prepare && self.needs_grant() {
            "Select a PID with apps, then use computer. For browser.cdp=grant_required, the host must start the driver with --grant existing-profile to enable browser attachment."
        } else {
            "Check apps first. Use browser for browser.cdp=available or attached. For endpoint_required, use browser only if remote debugging is already enabled. Otherwise select a PID with apps, then use computer."
        }
    }

    fn status(&self, class: &BrowserClassification, args: Value, foreground: bool) -> &'static str {
        if !supported(class)
            || args["window_id"].is_null()
            || authorize_tool_call_with_context("get_browser_state", &args, &self.context).is_err()
            || self
                .context
                .capability_manifest()
                .is_some_and(|m| m.decision("browser_cdp") != ManifestDecision::Allow)
        {
            return "unavailable";
        }
        // An embedded app can bind directly if it already exposes an owned
        // endpoint. A launch grant alone cannot open one in Electron.
        if class.process_role == BrowserProcessRole::EmbeddedApplication {
            return "endpoint_required";
        }
        let args = super::profile_args(args, foreground);
        if !self.prepare
            || authorize_tool_call_with_context("browser_prepare", &args, &self.context).is_err()
        {
            "unavailable"
        } else if self.needs_grant() {
            "grant_required"
        } else if existing_profile_setup_descriptor(class.product_kind).is_none() {
            // Listing apps never reads a profile or opens a CDP connection.
            "endpoint_required"
        } else {
            "available"
        }
    }
}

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
    use cua_driver_core::{
        browser::{BrowserEngineFamily, BrowserProduct},
        session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling},
        session_manifest::load_manifest,
    };
    use std::time::Duration;

    fn chromium() -> BrowserClassification {
        BrowserClassification {
            is_browser: true,
            engine: BrowserEngineFamily::Chromium,
            product_kind: BrowserProduct::GoogleChrome,
            product: None,
            channel: None,
            process_role: BrowserProcessRole::StandaloneConsumer,
            supports_cdp: true,
        }
    }

    #[test]
    fn hints_distinguish_profile_grants_from_embedded_endpoints() {
        let mut access = Access::configured(true).unwrap();
        let mut class = chromium();
        let status = |access: &Access, class: &BrowserClassification| {
            access.status(class, json!({"pid":42,"window_id":7}), false)
        };
        assert_eq!(status(&access, &class), "grant_required");
        class.product_kind = BrowserProduct::Helium;
        assert_eq!(status(&access, &class), "grant_required");
        access.grant = true;
        for product in [
            BrowserProduct::Helium,
            BrowserProduct::Arc,
            BrowserProduct::Opera,
            BrowserProduct::Vivaldi,
        ] {
            class.product_kind = product;
            assert_eq!(status(&access, &class), "endpoint_required");
        }
        class.product_kind = BrowserProduct::GoogleChrome;
        assert_eq!(status(&access, &class), "available");
        assert_eq!(
            access.status(&class, json!({"pid":42,"window_id":null}), false),
            "unavailable"
        );
        access.prepare = false;
        assert_eq!(status(&access, &class), "unavailable");
        access.grant = false;
        class.product_kind = BrowserProduct::Electron;
        class.process_role = BrowserProcessRole::EmbeddedApplication;
        assert_eq!(status(&access, &class), "endpoint_required");
        class.supports_cdp = false;
        assert_eq!(status(&access, &class), "unavailable");
    }

    #[test]
    fn a_manifest_must_match_the_listed_window_even_with_a_launch_grant() {
        use PermissionMode::{Bounded, Standard, Unrestricted};
        let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
        std::fs::write(
            file.path(),
            r#"
version: 3
expires_after: 1h
idle_timeout: 5m
allow:
  tools: [get_browser_state, browser_prepare, browser_cdp]
resources:
  browser:
    existing_profiles: [{pid: 42, window_id: 7}]
"#,
        )
        .unwrap();
        let manifest = Arc::new(load_manifest(file.path()).unwrap());
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [Standard, Bounded, Unrestricted],
            true,
            Duration::from_secs(3600),
            Duration::from_secs(300),
        )
        .unwrap();
        let registry = SessionAuthorizationRegistry::with_ceiling(ceiling);
        for mode in [Standard, Bounded, Unrestricted] {
            let access = Access {
                context: registry
                    .compatibility_context(mode, Some(manifest.clone()))
                    .unwrap(),
                prepare: true,
                grant: mode == Standard,
            };
            let status = |id| access.status(&chromium(), json!({"pid":42,"window_id":id}), false);
            assert_eq!(status(7), "available");
            assert_eq!(status(8), "unavailable");
        }
    }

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
