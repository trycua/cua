// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What the OS lets the driver do, as each OS can say it.

use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PermissionRequest {
    /// Show the OS prompt for what is missing.
    pub prompt: bool,
    /// Take a real frame to see whether capture works. It can prompt.
    pub probe_capture: bool,
}

/// What was found. Each OS has permissions of its own, so its adapter words
/// them, and publishes a record of its own.
#[derive(Debug)]
pub struct PermissionReport {
    pub(crate) text: String,
    pub(crate) facts: serde_json::Result<Value>,
}

impl PermissionReport {
    pub fn new(text: String, facts: impl Serialize) -> Self {
        let facts = serde_json::to_value(facts);
        Self { text, facts }
    }
}
