// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Process-only CDP capability reporting and attachment policy. This layer
//! never opens a connection, changes the foreground, or asks for approval.

use super::{existing_profile_setup_descriptor, types::BrowserProcessRole, BrowserClassification};
use crate::{
    authorization::{authorize_tool_call_with_context, launch_grant_enabled, PermissionMode},
    session_authorization::{configured_registry, EffectiveAuthorizationContext},
    session_manifest::ManifestDecision,
};
use serde_json::{json, Value};
use std::sync::Arc;

// Keep the authorization preflight in apps identical to the attach request.
pub fn profile_args(mut anchor: Value, foreground: bool) -> Value {
    anchor["strategy"] = json!({"kind":"existing_profile"});
    anchor["delivery_mode"] = json!(if foreground {
        "foreground"
    } else {
        "background"
    });
    anchor
}

pub fn supported(class: &BrowserClassification) -> bool {
    class.supports_cdp
        && matches!(
            class.process_role,
            BrowserProcessRole::StandaloneConsumer | BrowserProcessRole::EmbeddedApplication
        )
}

/// Packed MCP uses the daemon's process authorization and has no embedding
/// approval callback. Discovery never requests consent or dispatches a tool.
pub struct Access {
    context: Arc<EffectiveAuthorizationContext>,
    prepare: bool,
    grant: bool,
}

impl Access {
    pub fn configured(prepare: bool) -> Option<Self> {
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

    pub fn instructions(&self) -> &'static str {
        if self.prepare && self.needs_grant() {
            "Select a PID with apps, then use computer. For browser.cdp=grant_required, the host must start the driver with --grant existing-profile to enable browser attachment."
        } else {
            "Check apps first. Use browser for browser.cdp=available or attached. For endpoint_required, use browser only if remote debugging is already enabled. Otherwise select a PID with apps, then use computer."
        }
    }

    pub fn status(
        &self,
        class: &BrowserClassification,
        args: Value,
        foreground: bool,
    ) -> &'static str {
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
        let args = profile_args(args, foreground);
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

// The full registry can suggest launching an isolated copy of an Electron
// app. The packed tool only attaches to the window the actor selected.
pub fn needs_profile_setup(data: &Value) -> bool {
    let refusal = &data["refusal"];
    matches!(
        refusal["code"].as_str(),
        Some("browser_requires_setup" | "browser_consent_required")
    ) && refusal["detail"]["reason"] != "embedded_application_endpoint_closed"
}

// Full-registry refusals may recommend tools and arguments that the packed
// surface doesn't expose. Preserve all other messages and refusal codes.
pub fn packed_advice(refusal: &Value) -> Option<&'static str> {
    let detail = &refusal["detail"];
    match detail["reason"].as_str() {
        Some("embedded_application_endpoint_closed") => Some(
            "This Electron app has no DevTools endpoint. Use computer, or ask the user \
             to restart the app with --remote-debugging-port=0 before retrying.",
        ),
        Some("launch_grant_required") if detail["launch_grant"] == "existing-profile" => Some(
            "Use apps to select this browser and control it with computer. To allow profile \
             attachment, the host must restart the driver with --grant existing-profile.",
        ),
        _ if refusal["code"] == "background_unavailable"
            && detail["background_attach_requires"] == "browser_window_on_another_space" =>
        {
            Some(
                "Connecting may bring the browser forward for a consent prompt. Use computer, \
                 or ask the user to bring the browser to the front before retrying.",
            )
        }
        _ => None,
    }
}

// Only this preflight refusal proves that setup did nothing and needs
// the same browser in front. Never retry a consent or input failure.
pub fn needs_prompt_focus(data: &Value, pid: u32) -> bool {
    let refusal = &data["refusal"];
    let detail = &refusal["detail"];
    refusal["code"] == "background_unavailable"
        && detail["background_attach_requires"] == "browser_window_on_another_space"
        && detail["browser_pid"] == pid
        && detail["alternative_delivery_mode"] == "foreground"
        && detail["visible_effects"] == false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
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
    fn only_a_matching_no_effects_preflight_can_trigger_automatic_focus() {
        let data = json!({"refusal":{
            "code":"background_unavailable",
            "detail":{"browser_pid":12,"visible_effects":false,"alternative_delivery_mode":"foreground",
                "background_attach_requires":"browser_window_on_another_space"}
        }});
        assert!(needs_prompt_focus(&data, 12));
        assert!(!needs_prompt_focus(&data, 13));
        for field in [
            "background_attach_requires",
            "browser_pid",
            "visible_effects",
            "alternative_delivery_mode",
        ] {
            let mut incomplete = data.clone();
            incomplete["refusal"]["detail"]
                .as_object_mut()
                .unwrap()
                .remove(field);
            assert!(!needs_prompt_focus(&incomplete, 12));
        }
        let mut effect = data.clone();
        effect["refusal"]["detail"]["visible_effects"] = json!(true);
        assert!(!needs_prompt_focus(&effect, 12));
        let mut denied = data;
        denied["refusal"]["code"] = json!("browser_consent_required");
        assert!(!needs_prompt_focus(&denied, 12));
    }

    #[test]
    fn a_missing_helium_endpoint_preserves_setup_guidance_without_requesting_focus() {
        let message = "Enable remote debugging at helium://inspect/#remote-debugging";
        let data = json!({"refusal":{"code":"browser_requires_setup","message":message}});
        assert!(!needs_prompt_focus(&data, 12));
        assert_eq!(packed_advice(&data["refusal"]), None);
    }

    #[test]
    fn an_embedded_app_without_an_endpoint_cannot_use_existing_profile_setup() {
        let mut data = json!({"refusal":{
            "code":"browser_requires_setup",
            "detail":{"reason":"embedded_application_endpoint_closed"}
        }});
        assert!(!needs_profile_setup(&data));
        assert!(packed_advice(&data["refusal"])
            .unwrap()
            .contains("--remote-debugging-port=0"));
        data["refusal"]["detail"] = json!({"attachment":"needs_setup"});
        assert!(needs_profile_setup(&data));
        data["refusal"]["code"] = json!("browser_consent_required");
        assert!(needs_profile_setup(&data));
    }

    #[test]
    fn only_an_attach_foreground_refusal_suggests_bringing_the_browser_forward() {
        let mut refusal = json!({"code":"background_unavailable"});
        assert_eq!(packed_advice(&refusal), None);
        refusal["detail"] = json!({"background_attach_requires":"browser_window_on_another_space"});
        assert!(packed_advice(&refusal).unwrap().contains("computer"));
        refusal["code"] = json!("browser_requires_setup");
        assert_eq!(packed_advice(&refusal), None);
    }
}
