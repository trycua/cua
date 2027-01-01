// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::*;
use crate::{
    driver::{Command, Grant, Session},
    os::Os,
    restrictions::{now_unix_ms, PermissionMode},
};
use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConsentAction {
    Accept,
    AllowOnce,
    AllowFor { ttl_ms: u64 },
    Decline,
    Cancel,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDecision {
    pub action: ConsentAction,
    pub request_digest: String,
}

/// Exact, bounded request rendered by a protected provider. `resource` is
/// typed by the caller and never copied into telemetry or refusal strings.
#[derive(Debug, Clone, Serialize)]
pub struct ConsentRequest {
    pub schema: &'static str,
    pub nonce: String,
    pub generation: u64,
    pub daemon_instance: String,
    pub permission_mode: PermissionMode,
    pub managed_policy_sha256: Option<String>,
    pub user_policy_sha256: Option<String>,
    pub operation: String,
    pub risk_class: String,
    pub public_session: String,
    pub transport_session: String,
    pub resource: Value,
    pub human_summary: String,
    pub expires_unix_ms: u128,
    pub request_digest: String,

    #[serde(skip)]
    pub delivery: Option<crate::Delivery>,
    #[serde(skip)]
    pub(crate) trusted_only: bool,
    #[serde(skip)]
    pub(crate) key: String,
    #[serde(skip)]
    expires: Instant,
    #[serde(skip)]
    session: String,
}
/// Trusted integration contract. The embedding host decides how to obtain
/// authorization. Cua never requires the host to render a particular UI.
#[async_trait]
pub trait ProtectedConsentProvider: Send + Sync + 'static {
    fn provider_id(&self) -> &'static str;

    async fn request_consent(&self, request: &ConsentRequest) -> Result<ProviderDecision, String>;
}

impl ConsentRequest {
    /// Maximum wait for a host on either side of a daemon connection.
    pub const TIMEOUT: Duration = Duration::from_secs(2 * 60);

    pub fn deadline(&self) -> Instant {
        self.expires
    }

    pub(crate) fn new<B: Os>(
        s: &Session<B>,
        cmd: &Command<B>,
        process: Option<&crate::browser::ProcessFingerprint>,
        generation: u64,
        trusted_only: bool,
        origin: Option<&str>,
    ) -> Self {
        let name = cmd.name.as_str();
        let mut args = cmd.arguments().json();
        if let crate::driver::Body::Native(crate::engine::NativeCommand::Launch(_, Some(app))) =
            &cmd.body
        {
            // The host reviews exactly the URLs and native recipient this
            // generation can dispatch. A changed default requires a new grant.
            args.to_mut()["resolved_browser"] = json!(app);
        }
        let operation = if cmd.existing_profile() {
            "browser_prepare.existing_profile"
        } else {
            name
        };
        let nonce = uuid::Uuid::new_v4().to_string();
        let session = s.life.generation.clone();
        // A selector may resolve to an element's target even if the caller
        // omitted those fields in the original argument document.
        let target = (
            cmd.resolved_pid(),
            cmd.window(),
            cmd.arguments().delivery(name),
        );
        let key = format!(
            "{:x}",
            Sha256::digest(format!(
                "{session}/{generation}/{name}/{args}/{target:?}/{process:?}/{origin:?}/{trusted_only}"
            ))
        );
        let request_digest = format!("{:x}", Sha256::digest(format!("{key}/{nonce}")));
        Self {
            schema: "cua-driver-authorization-request-v1",
            nonce,
            generation,
            trusted_only,
            delivery: cmd.arguments().delivery(name),
            daemon_instance: s.driver.services.instance.clone(),
            permission_mode: s.mode,
            managed_policy_sha256: None,
            user_policy_sha256: None,
            operation: operation.to_owned(),
            risk_class: risk_metadata_json(name)["class"].as_str().unwrap().into(),
            public_session: s.life.label.clone().unwrap_or_default(),
            transport_session: crate::session::public_session_label(&s.life.owner).into(),
            resource: if cmd.existing_profile() {
                json!({"pid":args["pid"],"window_id":args["window_id"]})
            } else {
                args.into_owned()
            },
            human_summary: format!("Allow {operation} in this session?"),
            expires_unix_ms: now_unix_ms() + Self::TIMEOUT.as_millis(),
            request_digest,
            key,
            expires: Instant::now() + Self::TIMEOUT,
            session,
        }
    }
    pub fn approve(&self) -> Grant {
        Grant {
            session: self.session.clone(),
            key: self.key.clone(),
            generation: self.generation,
            cache: true,
            expires: self.expires,
        }
    }
    pub(crate) async fn ask(
        &self,
        host: &dyn ProtectedConsentProvider,
    ) -> Result<Grant, ToolResult> {
        let decision =
            tokio::time::timeout_at(self.expires.into(), host.request_consent(self)).await;
        match decision {
            Ok(Ok(ProviderDecision {
                action,
                request_digest,
            })) if request_digest == self.request_digest && Instant::now() < self.expires => {
                let mut grant = self.approve();
                match action {
                    ConsentAction::Accept => {}
                    ConsentAction::AllowOnce => grant.cache = false,
                    ConsentAction::AllowFor { ttl_ms } if (1..=86_400_000).contains(&ttl_ms) => {
                        grant.expires = Instant::now() + Duration::from_millis(ttl_ms);
                    }
                    _ => {
                        return Err(protected_refusal(
                            "authorization_required",
                            "the host did not approve this operation",
                        ))
                    }
                }
                Ok(grant)
            }
            _ => Err(protected_refusal(
                "authorization_required",
                "the host did not approve this operation",
            )),
        }
    }
}
