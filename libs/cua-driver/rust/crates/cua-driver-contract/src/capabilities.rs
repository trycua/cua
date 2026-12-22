// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Passive observations. Open names allow newer platforms and providers to
//! add operations without requiring a client release.

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, uniffi::Record)]
pub struct CapabilityReport {
    pub session: SessionSummary,
    pub operations: Vec<OperationStatus>,
    pub build_features: Vec<String>,
    pub helpers: Vec<HelperStatus>,
}

/// Describes a desktop without exposing process IDs, paths or window titles.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, uniffi::Record)]
pub struct SessionSummary {
    pub backend: String,
    pub attestation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub compositor: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, uniffi::Record)]
pub struct OperationStatus {
    pub operation: String,
    /// available, limited, consent_required, unavailable or untested.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub remedy: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, JsonSchema, uniffi::Record)]
pub struct HelperStatus {
    pub name: String,
    /// Unknown facts are omitted. Only a verified helper can report running.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub installed: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub running: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub protocol: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[uniffi(default = None)]
    pub required: Option<String>,
}
