// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Process-only CDP capability reporting and attachment policy. This layer
//! never opens a connection, changes the foreground, or asks for approval.

use super::types::{BrowserClassification, BrowserProcessRole};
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
    class.supports_cdp()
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

    /// Whether policy and any active capability manifest permit launching a
    /// driver-owned isolated browser and using it via packed `browser`.
    pub fn can_launch_isolated(&self) -> bool {
        self.prepare
            && self.context.capability_manifest().is_none_or(|m| {
                m.decision("browser_cdp") == ManifestDecision::Allow
                    && m.decision("get_browser_state") == ManifestDecision::Allow
            })
            && authorize_tool_call_with_context(
                "browser_prepare",
                &json!({"allow_launch": true, "profile": {"mode": "isolated_new"}}),
                &self.context,
            )
            .is_ok()
    }

    /// Whether an active capability manifest denies touching `path`.
    pub fn path_denied(&self, path: &std::path::Path) -> bool {
        self.context
            .capability_manifest()
            .is_some_and(|m| m.path_touches_denied(path))
    }

    pub fn instructions(&self) -> &'static str {
        if self.prepare && self.needs_grant() {
            "Select a PID with apps, then use computer. For browser.cdp=grant_required, the host must start the driver with --grant existing-profile to enable browser attachment, or pass profile:\"isolated\" to browser to launch a fresh isolated browser."
        } else {
            "Check apps first. Use browser for browser.cdp=attached or endpoint_required, or pass profile:\"isolated\" for a fresh isolated browser. If browser reports that remote debugging is off, select a PID with apps, then use computer."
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
        // Listing apps never reads a profile or opens a connection, so it
        // cannot tell whether an endpoint is open.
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
        } else {
            "endpoint_required"
        }
    }
}

// The full registry can suggest launching an isolated copy of an Electron
// app. The packed tool only attaches to the window the actor selected, and
// skips a redundant `browser_prepare` call when the runtime already reported
// that existing-profile attachment is gated off.
pub fn needs_profile_setup(data: &Value) -> bool {
    let refusal = &data["refusal"];
    matches!(
        refusal["code"].as_str(),
        Some("browser_requires_setup" | "browser_consent_required")
    ) && !matches!(
        refusal["detail"]["reason"].as_str(),
        Some(
            "embedded_application_endpoint_closed"
                | "launch_grant_required"
                | "existing_profile_not_authorized"
        )
    )
}

// Full-registry refusals may recommend tools and arguments that the packed
// surface doesn't expose. Preserve all other messages and refusal codes.
pub fn packed_advice(refusal: &Value) -> Option<String> {
    let detail = &refusal["detail"];
    let advice = match detail["reason"].as_str() {
        Some("embedded_application_endpoint_closed") => {
            "This Electron app has no DevTools endpoint. Use computer, or ask the user \
             to restart the app with --remote-debugging-port=0 before retrying."
        }
        Some("launch_grant_required") if detail["launch_grant"] == "existing-profile" => {
            return Some(match detail["settings_page"].as_str() {
                Some(page) => format!(
                    "Use apps to select this browser and control it with computer. To allow \
                     profile attachment, the host must restart the driver with \
                     --grant existing-profile and the user must turn remote debugging on at {page}."
                ),
                None => "Use apps to select this browser and control it with computer. To allow \
                         profile attachment, the host must restart the driver with \
                         --grant existing-profile."
                    .to_owned(),
            });
        }
        Some("existing_profile_not_authorized") => {
            "This browser profile is not authorized by the current host policy or capability \
             manifest. Use apps to select this browser and control it with computer."
        }
        Some("remote_debugging_off") => {
            let page = detail["settings_page"].as_str()?;
            return Some(format!(
                "Remote debugging is off in this browser. Use computer, or ask the user to turn \
                 it on at {page} before retrying."
            ));
        }
        Some("prompt_needs_foreground") => {
            "Connecting may bring the browser forward for a consent prompt. Use computer, \
             or ask the user to bring the browser to the front before retrying."
        }
        _ => return None,
    };
    Some(advice.to_owned())
}

// Only this refusal proves that nothing happened yet and that the browser
// must come forward first. Never retry a declined prompt or failed input.
pub fn needs_prompt_focus(data: &Value) -> bool {
    data["refusal"]["detail"]["reason"] == "prompt_needs_foreground"
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        session_authorization::{SessionAuthorizationRegistry, SessionModeCeiling},
        session_manifest::load_manifest,
    };
    use std::time::Duration;

    fn class(identity: &str) -> BrowserClassification {
        BrowserClassification::of(identity, false, &[])
    }

    #[test]
    fn hints_distinguish_profile_grants_from_endpoints() {
        let mut access = Access::configured(true).unwrap();
        let status = |access: &Access, identity: &str| {
            access.status(&class(identity), json!({"pid":42,"window_id":7}), false)
        };
        assert_eq!(status(&access, "/opt/google/chrome"), "grant_required");
        assert!(access.can_launch_isolated());
        assert_eq!(status(&access, "/opt/electron"), "endpoint_required");
        access.grant = true;
        assert_eq!(status(&access, "/opt/google/chrome"), "endpoint_required");
        assert_eq!(status(&access, "/usr/bin/firefox"), "unavailable");
        assert_eq!(
            access.status(&class("chrome"), json!({"pid":42,"window_id":null}), false),
            "unavailable"
        );
        access.prepare = false;
        assert!(!access.can_launch_isolated());
        assert_eq!(status(&access, "/opt/google/chrome"), "unavailable");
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
            let status =
                |id| access.status(&class("chrome"), json!({"pid":42,"window_id":id}), false);
            assert_eq!(status(7), "endpoint_required");
            assert_eq!(status(8), "unavailable");
        }
    }

    #[test]
    fn an_embedded_app_without_an_endpoint_cannot_use_existing_profile_setup() {
        let refusal =
            |code: &str, reason: &str| json!({"refusal":{"code":code, "detail":{"reason":reason}}});
        let closed = refusal(
            "browser_requires_setup",
            "embedded_application_endpoint_closed",
        );
        assert!(!needs_profile_setup(&closed));
        assert!(packed_advice(&closed["refusal"])
            .unwrap()
            .contains("--remote-debugging-port=0"));
        assert!(needs_profile_setup(&refusal(
            "browser_consent_required",
            ""
        )));
        assert!(!needs_profile_setup(&refusal(
            "browser_consent_required",
            "launch_grant_required"
        )));
        assert!(!needs_profile_setup(&refusal(
            "browser_consent_required",
            "existing_profile_not_authorized"
        )));
        let missing_grant = json!({"detail":{
            "reason":"launch_grant_required",
            "launch_grant":"existing-profile",
            "settings_page":"chrome://inspect/#remote-debugging"
        }});
        let advice = packed_advice(&missing_grant).unwrap();
        assert!(advice.contains("--grant existing-profile"), "{advice}");
        assert!(
            advice.contains("chrome://inspect/#remote-debugging"),
            "{advice}"
        );
        assert!(advice.contains("computer"), "{advice}");
        assert!(!advice.contains("browser_prepare"), "{advice}");
        let denied = refusal(
            "browser_consent_required",
            "existing_profile_not_authorized",
        );
        assert!(packed_advice(&denied["refusal"])
            .unwrap()
            .contains("computer"));
    }

    #[test]
    fn can_launch_isolated_reflects_manifest_browser_profiles() {
        use PermissionMode::{Bounded, Standard, Unrestricted};
        let ceiling = SessionModeCeiling::for_trusted_sessions(
            [Standard, Bounded, Unrestricted],
            true,
            Duration::from_secs(3600),
            Duration::from_secs(300),
        )
        .unwrap();
        let registry = SessionAuthorizationRegistry::with_ceiling(ceiling);

        for (browser_yaml, expected) in [
            ("    existing_profiles: [{pid: 42, window_id: 7}]", false),
            ("    profiles:\n      - kind: existing_profile", false),
            ("    profiles:\n      - kind: isolated_named", false),
            ("    profiles:\n      - kind: isolated_new", true),
            ("    profiles:\n      - kind: isolated", true),
        ] {
            let file = tempfile::Builder::new().suffix(".yaml").tempfile().unwrap();
            std::fs::write(
                file.path(),
                format!(
                    r#"
version: 3
expires_after: 1h
idle_timeout: 5m
allow:
  tools: [get_browser_state, browser_prepare, browser_cdp]
resources:
  browser:
{browser_yaml}
"#
                ),
            )
            .unwrap();
            let manifest = Arc::new(load_manifest(file.path()).unwrap());
            for mode in [Standard, Bounded, Unrestricted] {
                let access = Access {
                    context: registry
                        .compatibility_context(mode, Some(manifest.clone()))
                        .unwrap(),
                    prepare: true,
                    grant: false,
                };
                assert_eq!(
                    access.can_launch_isolated(),
                    expected,
                    "mode={mode:?} browser={browser_yaml}"
                );
            }
        }
    }

    #[test]
    fn only_the_prompt_refusal_asks_for_focus() {
        let refusal = |reason: &str| json!({"refusal":{"code":"background_unavailable", "detail":{"reason":reason}}});
        assert!(needs_prompt_focus(&refusal("prompt_needs_foreground")));
        assert!(!needs_prompt_focus(&refusal("something_else")));
        let off = json!({"detail":{"reason":"remote_debugging_off",
            "settings_page":"edge://inspect/#remote-debugging"}});
        assert!(packed_advice(&off).unwrap().contains("at edge://inspect/"));
        assert_eq!(packed_advice(&refusal("something_else")["refusal"]), None);
    }
}
