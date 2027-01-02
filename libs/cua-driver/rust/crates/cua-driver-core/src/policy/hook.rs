// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// One action, after its target is resolved and before the OS sees it. Each
/// step of a `run_steps` or `computer` batch is its own action.
///
/// It can hold typed text and control labels. Do not log it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct HostAction {
    /// The core verb, such as `click`, `type_text` or `browser_cdp`.
    pub verb: String,
    /// The caller's session label.
    pub session: Option<String>,
    pub pid: Option<u32>,
    pub window_id: Option<u64>,
    /// The control the caller named. `None` for a point or the focused
    /// control: the driver does not guess what is there.
    pub element: Option<HostElement>,
    /// Native points the input lands on, in order. Both ends of a drag.
    pub points: Vec<(f64, f64)>,
    pub text: Option<String>,
    pub key: Option<String>,
    pub modifiers: Vec<String>,
    /// Addressed to a display, not a window.
    pub desktop: bool,
    /// Delivery that activates the target or moves the real pointer.
    pub foreground: bool,
    /// Reads state and sends nothing.
    pub read_only: bool,
    /// The normalized arguments, for anything the fields above leave out.
    pub arguments: Value,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostElement {
    pub role: Option<String>,
    pub label: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum HostDecision {
    Allow,
    Deny {
        reason: String,
    },
    /// A person has to agree first. The driver calls
    /// [`HostPolicyHook::confirm`].
    RequireConfirmation {
        reason: String,
    },
}

/// A trusted host's rules. Nothing in MCP, the CLI or a tool argument can set,
/// replace or skip it.
#[async_trait]
pub trait HostPolicyHook: Send + Sync + 'static {
    /// Called once per action. Reads are included, with
    /// [`HostAction::read_only`] set, so a host can limit what is seen.
    async fn decide(&self, action: &HostAction) -> HostDecision;

    /// Ask a person about an action [`decide`](Self::decide) held. By default
    /// nobody is there, and the action is refused as `confirmation_required`.
    /// The action runs only after this returns `true`, and its target is
    /// checked again first.
    async fn confirm(&self, _action: &HostAction, _reason: &str) -> bool {
        false
    }
}
