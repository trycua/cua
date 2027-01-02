// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The identity every core call of one connection carries.

use crate::sdk_adapter::SdkAdapter;
use std::sync::Arc;

/// One connection's transport session. Dropping it ends the core sessions the
/// connection created.
pub(crate) struct Transport {
    pub sdk: Arc<SdkAdapter>,
    session: String,
}

impl Transport {
    pub fn attach(sdk: Arc<SdkAdapter>) -> Self {
        let session = format!("mcp-{}", uuid::Uuid::new_v4());
        Self { sdk, session }
    }

    pub fn id(&self) -> &str {
        &self.session
    }
}

impl Drop for Transport {
    fn drop(&mut self) {
        self.sdk.end_transport_sessions(&self.session);
    }
}
