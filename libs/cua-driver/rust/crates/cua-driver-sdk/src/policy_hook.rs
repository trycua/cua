// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! [`HostPolicyHook`] for hosts in other languages. The callback is fixed when
//! the runtime is created and is never exposed as a tool.

use std::sync::Arc;

use async_trait::async_trait;
use cua_driver_core::{HostAction, HostDecision, HostPolicyHook};
use thiserror::Error;

/// A native point the input lands on.
#[derive(Debug, Clone, Copy, PartialEq, uniffi::Record)]
pub struct DriverPolicyPoint {
    pub x: f64,
    pub y: f64,
}

/// One action before the OS sees it. Every step of a batch is its own action.
///
/// It can hold typed text and control labels. Hosts must not log it or hand it
/// to a model.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct DriverPolicyAction {
    pub verb: String,
    pub session: Option<String>,
    pub pid: Option<u32>,
    pub window_id: Option<u64>,
    /// The control the caller named. Absent for a point or the focused control.
    pub element_role: Option<String>,
    pub element_label: Option<String>,
    /// Every point, in order. Both ends of a drag.
    pub points: Vec<DriverPolicyPoint>,
    pub text: Option<String>,
    pub key: Option<String>,
    pub modifiers: Vec<String>,
    /// Addressed to a display, not a window.
    pub desktop: bool,
    /// Activates the target or moves the real pointer.
    pub foreground: bool,
    pub read_only: bool,
    /// The target is a driver-launched isolated browser owned by this session.
    pub isolated_browser: bool,
    /// The normalized arguments as JSON.
    pub arguments_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum)]
pub enum DriverPolicyDecision {
    Allow,
    Deny {
        reason: String,
    },
    /// The driver calls [`DriverPolicyHook::confirm`] before it acts.
    RequireConfirmation {
        reason: String,
    },
}

#[derive(Debug, Error, uniffi::Error)]
pub enum DriverPolicyHookError {
    #[error("policy hook failed: {reason}")]
    Failed { reason: String },
}

/// A trusted application's rules for its driver. An error refuses the action.
#[uniffi::export(with_foreign)]
#[async_trait]
pub trait DriverPolicyHook: Send + Sync {
    async fn decide(
        &self,
        action: DriverPolicyAction,
    ) -> Result<DriverPolicyDecision, DriverPolicyHookError>;

    /// Ask a person about a held action. Return false when nobody can answer.
    async fn confirm(
        &self,
        action: DriverPolicyAction,
        reason: String,
    ) -> Result<bool, DriverPolicyHookError>;
}

struct ForeignHook(Arc<dyn DriverPolicyHook>);

pub(crate) fn adapt(hook: Arc<dyn DriverPolicyHook>) -> Arc<dyn HostPolicyHook> {
    Arc::new(ForeignHook(hook))
}

#[async_trait]
impl HostPolicyHook for ForeignHook {
    async fn decide(&self, action: &HostAction) -> HostDecision {
        match self.0.decide(export(action)).await {
            Ok(DriverPolicyDecision::Allow) => HostDecision::Allow,
            Ok(DriverPolicyDecision::Deny { reason }) => HostDecision::Deny { reason },
            Ok(DriverPolicyDecision::RequireConfirmation { reason }) => {
                HostDecision::RequireConfirmation { reason }
            }
            Err(error) => HostDecision::Deny {
                reason: error.to_string(),
            },
        }
    }

    async fn confirm(&self, action: &HostAction, reason: &str) -> bool {
        let answer = self.0.confirm(export(action), reason.to_owned()).await;
        answer.unwrap_or(false)
    }
}

fn export(action: &HostAction) -> DriverPolicyAction {
    let element = action.element.clone().unwrap_or_default();
    DriverPolicyAction {
        verb: action.verb.clone(),
        session: action.session.clone(),
        pid: action.pid,
        window_id: action.window_id,
        element_role: element.role,
        element_label: element.label,
        points: action
            .points
            .iter()
            .map(|&(x, y)| DriverPolicyPoint { x, y })
            .collect(),
        text: action.text.clone(),
        key: action.key.clone(),
        modifiers: action.modifiers.clone(),
        desktop: action.desktop,
        foreground: action.foreground,
        read_only: action.read_only,
        isolated_browser: action.isolated_browser,
        arguments_json: action.arguments.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_core::wire::{ToolDef, Wire};

    struct Host(fn() -> Result<DriverPolicyDecision, DriverPolicyHookError>);

    #[async_trait]
    impl DriverPolicyHook for Host {
        async fn decide(
            &self,
            action: DriverPolicyAction,
        ) -> Result<DriverPolicyDecision, DriverPolicyHookError> {
            assert_eq!(action.verb, "probe");
            assert_eq!(action.arguments_json, r#"{"text":"hi"}"#);
            (self.0)()
        }

        async fn confirm(
            &self,
            _: DriverPolicyAction,
            reason: String,
        ) -> Result<bool, DriverPolicyHookError> {
            Ok(reason == "agreed")
        }
    }

    #[test]
    fn isolated_browser_maps_through_export() {
        let action = cua_driver_core::HostAction {
            isolated_browser: true,
            ..Default::default()
        };
        let exported = export(&action);
        assert!(
            exported.isolated_browser,
            "isolated_browser must round-trip through export"
        );
        let action = cua_driver_core::HostAction {
            isolated_browser: false,
            ..Default::default()
        };
        let exported = export(&action);
        assert!(
            !exported.isolated_browser,
            "isolated_browser=false must also map"
        );
    }

    #[tokio::test]
    async fn a_foreign_hook_decides_and_its_failure_refuses() {
        type Answer = fn() -> Result<DriverPolicyDecision, DriverPolicyHookError>;
        let answers: [(Answer, bool); 5] = [
            (|| Ok(DriverPolicyDecision::Allow), true),
            (
                || {
                    Ok(DriverPolicyDecision::Deny {
                        reason: "no".into(),
                    })
                },
                false,
            ),
            (
                || {
                    Ok(DriverPolicyDecision::RequireConfirmation {
                        reason: "agreed".into(),
                    })
                },
                true,
            ),
            (
                || {
                    Ok(DriverPolicyDecision::RequireConfirmation {
                        reason: "nobody".into(),
                    })
                },
                false,
            ),
            (
                || {
                    Err(DriverPolicyHookError::Failed {
                        reason: "crashed".into(),
                    })
                },
                false,
            ),
        ];
        for (index, (answer, allowed)) in answers.into_iter().enumerate() {
            let mut wire = Wire::new();
            wire.register_handler(
                ToolDef {
                    name: "probe".into(),
                    description: String::new(),
                    input_schema: serde_json::json!({"type":"object"}),
                    read_only: true,
                    destructive: false,
                    idempotent: true,
                    open_world: false,
                },
                |_| async { cua_driver_core::protocol::ToolResult::text("ran") },
            );
            wire.set_policy_hook(adapt(Arc::new(Host(answer)))).unwrap();
            let result = wire.invoke("probe", serde_json::json!({"text":"hi"})).await;
            assert_eq!(result.is_error != Some(true), allowed, "case {index}");
        }
    }
}
