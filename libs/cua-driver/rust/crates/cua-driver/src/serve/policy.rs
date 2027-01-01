// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! One peer-authenticated socket, one client policy. Prompt continuations
//! stay on the socket and hold the original command, never a client-supplied
//! replay. Nothing here can install a floor or an operator browser grant.
use super::{DaemonRequest, DaemonResponse};
use async_trait::async_trait;
use cua_driver_core::{
    wire::{ConsentRequest, PolicyLease, ProtectedConsentProvider, ProviderDecision},
    Policy,
};
use cua_driver_live::SdkAdapter;
use cua_driver_sdk::{AskReply, AskRequest};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    future::Future,
    pin::Pin,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
};
use tokio::sync::{mpsc, oneshot};

struct Prompt {
    id: String,
    request: AskRequest,
    expires: tokio::time::Instant,
    reply: oneshot::Sender<AskReply>,
}

struct SocketUi {
    enabled: AtomicBool,
    prompts: mpsc::Sender<Prompt>,
}

#[async_trait]
impl ProtectedConsentProvider for SocketUi {
    fn provider_id(&self) -> &'static str {
        "connection_permission_ui"
    }

    async fn request_consent(&self, request: &ConsentRequest) -> Result<ProviderDecision, String> {
        if !self.enabled.load(Ordering::Acquire) {
            return Err("no permission UI on this connection".into());
        }
        let (reply, rx) = oneshot::channel();
        self.prompts
            .send(Prompt {
                id: request.nonce.clone(),
                request: request.into(),
                expires: request.deadline().into(),
                reply,
            })
            .await
            .map_err(|_| "permission UI disconnected")?;
        let answer = rx.await.map_err(|_| "permission UI dismissed")?;
        Ok(ProviderDecision {
            action: answer.into(),
            request_digest: request.request_digest.clone(),
        })
    }
}

type Call = Pin<Box<dyn Future<Output = DaemonResponse> + Send>>;

struct Pending {
    call: Call,
    id: String,
    reply: oneshot::Sender<AskReply>,
    expires: tokio::time::Instant,
}

pub(super) struct SocketPolicy {
    lease: PolicyLease,
    ui: Arc<SocketUi>,
    prompts: mpsc::Receiver<Prompt>,
    pending: Option<Pending>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Update {
    policy: Value,
    #[serde(default)]
    permission_ui: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Answer {
    request_id: String,
    reply: AskReply,
}

impl SocketPolicy {
    pub(super) fn new(sdk: &SdkAdapter) -> Result<Self, DaemonResponse> {
        let (tx, prompts) = mpsc::channel(1);
        let ui = Arc::new(SocketUi {
            enabled: AtomicBool::new(false),
            prompts: tx,
        });
        let lease = sdk
            .driver()
            .local_policy_client(ui.clone())
            .map_err(|e| DaemonResponse::err(e.to_string(), 77))?;
        Ok(Self {
            lease,
            ui,
            prompts,
            pending: None,
        })
    }

    pub(super) fn set(&mut self, args: Option<Value>) -> DaemonResponse {
        let raw = args.unwrap_or_default();
        let update = if raw.get("policy").is_some() {
            serde_json::from_value::<Update>(raw).map_err(|e| e.to_string())
        } else {
            Ok(Update {
                policy: raw,
                permission_ui: false,
            })
        };
        let compiled = update.and_then(|input| {
            Policy::from_json(input.policy).map(|policy| (policy, input.permission_ui))
        });
        let (next, enabled, response) = match compiled {
            Ok((policy, enabled)) => (
                policy,
                enabled,
                DaemonResponse::ok(json!({"set_policy":true})),
            ),
            Err(error) => (
                Policy::default(),
                false,
                DaemonResponse::err(
                    format!("invalid client policy, all calls denied: {error}"),
                    65,
                ),
            ),
        };
        self.lease.set_policy(next);
        self.pending = None;
        self.ui.enabled.store(enabled, Ordering::Release);
        response
    }

    pub(super) fn restrictions(&self) -> cua_driver_core::Restrictions {
        self.lease.restrictions()
    }

    pub(super) async fn call(
        &mut self,
        service: super::connection::Service,
        mut request: DaemonRequest,
    ) -> DaemonResponse {
        if self.pending.is_some() {
            return DaemonResponse::err("answer the outstanding permission prompt first", 77);
        }
        request.session_id = Some(self.lease.owner().to_owned());
        self.advance(Box::pin(async move { service.invoke(request).await }))
            .await
    }

    pub(super) async fn answer(&mut self, args: Option<Value>) -> DaemonResponse {
        let Some(pending) = self.pending.take() else {
            return DaemonResponse::err("no active permission prompt on this connection", 77);
        };
        let Ok(answer) = serde_json::from_value::<Answer>(args.unwrap_or_default()) else {
            return DaemonResponse::err("invalid permission answer", 65);
        };
        if answer.request_id != pending.id || pending.reply.send(answer.reply).is_err() {
            return DaemonResponse::err("stale permission answer", 77);
        }
        self.advance(pending.call).await
    }

    async fn advance(&mut self, mut call: Call) -> DaemonResponse {
        tokio::select! {
            biased;
            result = &mut call => result,
            Some(prompt) = self.prompts.recv() => {
                let response = DaemonResponse::ok(json!({
                    "permission_prompt": prompt.request,
                    "request_id": prompt.id,
                }));
                self.pending = Some(Pending {
                    call,
                    id: prompt.id,
                    reply: prompt.reply,
                    expires: prompt.expires,
                });
                response
            }
        }
    }

    pub(super) fn deadline(&self) -> Option<tokio::time::Instant> {
        self.pending.as_ref().map(|p| p.expires)
    }

    pub(super) async fn close(self) {
        // A suspended prompt itself owns an in-flight guard.
        drop(self.pending);
        self.lease.close().await;
    }
}

#[cfg(test)]
mod tests;
