// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Optional host presentation. The daemon owns the verdict, challenge,
//! expiry, target checks and session binding. A UI supplies only an answer.
use crate::{CuaDriver, DaemonClientKind, DriverBackend, DriverError, NativeAbiDriver};
pub(crate) mod connection;
use async_trait::async_trait;
use cua_driver_core::wire::{ConsentAction, ConsentRequest};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum Delivery {
    Background,
    Foreground,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct AskRequest {
    pub tool: String,
    pub summary: String,
    /// JSON describing the resolved resource. Keep this local to the UI.
    pub target: String,
    pub delivery: Option<Delivery>,
}

impl From<&ConsentRequest> for AskRequest {
    fn from(request: &ConsentRequest) -> Self {
        Self {
            tool: request.operation.clone(),
            summary: request.human_summary.clone(),
            target: request.resource.to_string(),
            delivery: request.delivery.map(|delivery| match delivery {
                cua_driver_core::Delivery::Background => Delivery::Background,
                cua_driver_core::Delivery::Foreground => Delivery::Foreground,
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
pub enum AskReply {
    AllowOnce,
    AllowFor { ttl_ms: u64 },
    Deny,
}

impl From<AskReply> for ConsentAction {
    fn from(value: AskReply) -> Self {
        match value {
            AskReply::AllowOnce => Self::AllowOnce,
            AskReply::AllowFor { ttl_ms } => Self::AllowFor { ttl_ms },
            AskReply::Deny => Self::Decline,
        }
    }
}

/// Applications choose how to display local prompts. A socket UI cannot
/// answer for a machine floor or grant access to an existing browser profile.
#[uniffi::export(with_foreign)]
#[async_trait]
pub trait PermissionUI: Send + Sync {
    async fn show_prompt(&self, request: AskRequest) -> AskReply;
}

/// Optional companion to PermissionUI. Keeping this a separate callback
/// lets foreign hosts implement prompts without implementing onboarding.
#[uniffi::export(with_foreign)]
#[async_trait]
pub trait PermissionOnboarding: Send + Sync {
    async fn show_onboarding(&self, status: DaemonStatus);
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum PolicyDecision {
    Allow,
    Ask,
    #[default]
    Deny,
}

/// The first matching rule wins. All specified predicates must match.
/// A wildcard tool is spelled '*'. Omit a predicate to leave it unbounded.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, uniffi::Record)]
pub struct PolicyRule {
    pub tool: String,
    pub decision: PolicyDecision,
    #[uniffi(default = None)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<Delivery>,
    #[uniffi(default = None)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    #[uniffi(default = None)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bundle_id: Option<String>,
    #[uniffi(default = None)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[uniffi(default = None)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_id: Option<u64>,
    #[uniffi(default = None)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub browser: Option<String>,
    #[uniffi(default = None)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<String>,
    #[uniffi(default = None)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub origin: Option<String>,
    /// An optional JSON object of argument constraints in policy-file syntax.
    #[uniffi(default = None)]
    #[serde(skip)]
    pub constraints_json: Option<String>,
}

/// A replaceable restriction on this client only. No rules means deny all.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, uniffi::Record)]
pub struct Policy {
    #[uniffi(default = [])]
    pub rules: Vec<PolicyRule>,
    #[uniffi(default = None)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ttl_ms: Option<u64>,
    #[uniffi(default = None)]
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_ms: Option<u64>,
}

impl Policy {
    pub(crate) fn document(&self) -> Result<Value, String> {
        let mut document = json!(self);
        for (index, rule) in self.rules.iter().enumerate() {
            if let Some(text) = &rule.constraints_json {
                document["rules"][index]["constraints"] = serde_json::from_str(text)
                    .map_err(|e| format!("invalid argument constraints: {e}"))?;
            }
        }
        Ok(document)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, uniffi::Enum)]
pub enum DaemonState {
    #[serde(rename = "permissions_pending")]
    NeedsTcc,
    #[serde(rename = "ready")]
    Ready,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, uniffi::Record)]
pub struct DaemonStatus {
    #[serde(rename = "status")]
    pub state: DaemonState,
    pub accessibility: bool,
    pub screen_recording: bool,
    pub permissions_pending: bool,
    #[serde(rename = "driver_version")]
    pub version: String,
    pub bundle_id: Option<String>,
    pub pid: u32,
}

impl CuaDriver {
    /// Rust adapter used by the authenticated daemon socket. A client never
    /// chooses the owner or installs a new machine floor.
    #[doc(hidden)]
    pub fn local_policy_client(
        &self,
        provider: Arc<dyn cua_driver_core::wire::ProtectedConsentProvider>,
    ) -> Result<cua_driver_core::wire::PolicyLease, DriverError> {
        Ok(self
            .local_runtime()
            .ok_or(DriverError::Shutdown)?
            .policy_client(Some(provider)))
    }

    /// Probe the process which actually performs the work. The interactive
    /// permission gate may still be settling after both grants have appeared.
    pub(crate) async fn local_status(&self) -> Result<DaemonStatus, DriverError> {
        let flags = tokio::task::spawn_blocking(crate::current_mac_os_permission_status)
            .await
            .map_err(|e| DriverError::Protocol {
                reason: e.to_string(),
            })?;
        let pending = self.permissions_pending_result().is_some()
            || !flags.accessibility
            || !flags.screen_recording;
        let identity = cua_driver_core::daemon::current_daemon_metadata();
        Ok(DaemonStatus {
            state: if pending {
                DaemonState::NeedsTcc
            } else {
                DaemonState::Ready
            },
            accessibility: flags.accessibility,
            screen_recording: flags.screen_recording,
            permissions_pending: pending,
            version: identity.driver_version,
            bundle_id: identity.host_bundle_id,
            pid: identity.pid,
        })
    }
}

#[uniffi::export]
impl CuaDriver {
    /// A trusted embedding application's optional UI. None leaves Ask closed.
    #[uniffi::constructor]
    pub fn create_with_permission_ui(
        ui: Option<Arc<dyn PermissionUI>>,
    ) -> Result<Arc<Self>, DriverError> {
        let Some(ui) = ui else {
            return Self::create(None);
        };
        let provider = crate::authorization_host::SdkDriverAuthorizationHost::ui(ui);
        Ok(Arc::new(Self {
            backend: DriverBackend::Embedded(Arc::new(
                NativeAbiDriver::create_configured_with_authorization_provider(
                    json!({}),
                    provider,
                    None,
                )?,
            )),
            client_kind: DaemonClientKind::Unknown,
        }))
    }
}

#[uniffi::export]
impl CuaDriver {
    /// Connect without changing the daemon's authorization. Only set_policy
    /// opts into socket-bound policy and prompts.
    #[uniffi::constructor]
    pub fn connect_with_permission_ui(
        socket_path: Option<String>,
        ui: Option<Arc<dyn PermissionUI>>,
    ) -> Result<Arc<Self>, DriverError> {
        crate::connect_for_client_with_ui(socket_path, DaemonClientKind::Unknown, ui)
    }
}

fn unsupported() -> DriverError {
    DriverError::Configuration {
        reason: "live policies and OS status require an embedded driver or a local daemon socket"
            .into(),
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl CuaDriver {
    /// Replace this client's policy and revoke all its prior authorizations.
    /// A malformed policy also revokes grants and leaves the client denied.
    pub async fn set_policy(&self, policy: Policy) -> Result<(), DriverError> {
        let document = policy.document();
        let parsed = document
            .as_ref()
            .map_err(Clone::clone)
            .and_then(|v| cua_driver_core::Policy::from_json(v.clone()));
        let error = parsed.as_ref().err().cloned();
        match &self.backend {
            DriverBackend::Embedded(_) => self
                .local_runtime()
                .ok_or(DriverError::Shutdown)?
                .set_policy(parsed.unwrap_or_default()),
            DriverBackend::Daemon(daemon) => {
                let input = if error.is_some() {
                    json!({"rules":[]})
                } else {
                    document.unwrap()
                };
                daemon.install(input).await?;
            }
            _ => return Err(unsupported()),
        }
        match error {
            Some(reason) => Err(DriverError::Configuration { reason }),
            None => Ok(()),
        }
    }

    /// Query the OS grants of the process doing the work, without requesting any.
    pub async fn daemon_status(&self) -> Result<DaemonStatus, DriverError> {
        match &self.backend {
            DriverBackend::Embedded(_) => self.local_status().await,
            DriverBackend::Daemon(daemon) => daemon.status().await,
            _ => Err(unsupported()),
        }
    }

    /// Let a host explicitly opt into onboarding. Status alone never prompts.
    pub async fn show_onboarding_if_needed(
        &self,
        hook: Option<Arc<dyn PermissionOnboarding>>,
    ) -> Result<(), DriverError> {
        if let Some(hook) = hook {
            let status = self.daemon_status().await?;
            if status.state == DaemonState::NeedsTcc {
                hook.show_onboarding(status).await;
            }
        }
        Ok(())
    }
}
