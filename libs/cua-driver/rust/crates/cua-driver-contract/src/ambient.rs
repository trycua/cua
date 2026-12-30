// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Read-only session metadata. Missing native attributes are represented as null.

use crate::{ToolInput, ToolOutput};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(
    Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record,
)]
#[serde(deny_unknown_fields)]
pub struct ActiveContextInput {}

impl ToolInput for ActiveContextInput {
    const TOOL_NAME: &'static str = "active_context";
}

#[derive(
    Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record,
)]
pub struct ActiveContext {
    pub frontmost_pid: Option<u32>,
    pub frontmost_window_id: Option<u64>,
    pub app_name: Option<String>,
    pub bundle_id: Option<String>,
    pub window_title: Option<String>,
    pub url_or_document: Option<String>,
    pub display_id: Option<String>,
    pub excluded: bool,
    pub screen_locked: bool,
}

impl ToolOutput for ActiveContext {
    fn validate(&self) -> Result<(), String> {
        if (self.excluded || self.screen_locked)
            && (self.window_title.is_some() || self.url_or_document.is_some())
        {
            return Err("protected context contains private metadata".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Enum)]
#[serde(rename_all = "snake_case")]
pub enum ScreenLockState {
    Locked,
    Unlocked,
    // No applicable source, for example an isolated Xvfb server.
    Unavailable,
    // A source exists, but the probe failed or timed out.
    Unknown,
}

#[derive(
    Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record,
)]
#[serde(deny_unknown_fields)]
pub struct ScreenLockInput {
    /// Wait for a state different from this one. Omit for an immediate read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(with = "ScreenLockState")]
    #[uniffi(default = None)]
    pub after: Option<ScreenLockState>,
    /// Maximum wait in milliseconds, up to 30000. A timeout returns the current state.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[schemars(range(max = 30000))]
    #[uniffi(default = None)]
    pub timeout_ms: Option<u32>,
}

impl ToolInput for ScreenLockInput {
    const TOOL_NAME: &'static str = "screen_lock";
    fn validate(&self) -> Result<(), String> {
        if self.timeout_ms.is_some_and(|ms| ms > 30_000) {
            return Err("screen_lock.timeout_ms must be at most 30000".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, JsonSchema, PartialEq, Eq, uniffi::Record)]
pub struct ScreenLockStatus {
    pub state: ScreenLockState,
    pub screen_locked: bool,
}

impl ToolOutput for ScreenLockStatus {
    fn validate(&self) -> Result<(), String> {
        if self.screen_locked != (self.state == ScreenLockState::Locked) {
            return Err("inconsistent screen lock status".into());
        }
        Ok(())
    }
}
