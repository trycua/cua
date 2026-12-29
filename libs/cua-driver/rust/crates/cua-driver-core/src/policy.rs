// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Local policy preflight for the stdio proxy.
pub use crate::restrictions::{
    configured_managed_policy, configured_policy, validate_configured_policy,
};
pub fn authorize_tool_call(name: &str, args: &serde_json::Value) -> Result<(), String> {
    crate::restrictions::check_policy(name, args)
}
