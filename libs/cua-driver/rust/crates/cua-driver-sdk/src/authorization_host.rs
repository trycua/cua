// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Optional prompts belong to the trusted host. Only the driver can apply a reply.

use async_trait::async_trait;
pub use cua_driver_core::driver::{AskReply, AskRequest};
use std::sync::Arc;

#[uniffi::remote(Record)]
struct AskRequest {
    tool: String,
    summary: String,
    target: String,
    delivery: Option<String>,
}

#[uniffi::remote(Enum)]
enum AskReply {
    AllowOnce,
    AllowFor { ttl_ms: u64 },
    Deny,
}

#[uniffi::export(callback_interface)]
#[async_trait]
pub trait PermissionUi: Send + Sync {
    async fn show_prompt(&self, request: AskRequest) -> AskReply;
}

pub(crate) struct Prompt(pub Arc<dyn PermissionUi>);

#[async_trait]
impl cua_driver_core::driver::PermissionUI for Prompt {
    async fn show_prompt(&self, request: AskRequest) -> AskReply {
        self.0.show_prompt(request).await
    }
}
