// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Transport-neutral semantic contract for the agent cursor.
//!
//! Tool implementations emit these semantics as best-effort visual telemetry.
//! They never affect authorization, dispatch, input delivery, or tool results.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    PartialEq,
    Eq,
    Hash,
    PartialOrd,
    Ord,
    uniffi::Enum,
)]
#[serde(rename_all = "snake_case")]
pub enum CursorAction {
    #[default]
    Idle,
    Observe,
    Click,
    Drag,
    Scroll,
    Text,
    Key,
    Navigate,
    App,
    Transfer,
    Record,
    System,
}

impl CursorAction {
    pub const ALL: [Self; 12] = [
        Self::Idle,
        Self::Observe,
        Self::Click,
        Self::Drag,
        Self::Scroll,
        Self::Text,
        Self::Key,
        Self::Navigate,
        Self::App,
        Self::Transfer,
        Self::Record,
        Self::System,
    ];

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Observe => "observe",
            Self::Click => "click",
            Self::Drag => "drag",
            Self::Scroll => "scroll",
            Self::Text => "text",
            Self::Key => "key",
            Self::Navigate => "navigate",
            Self::App => "app",
            Self::Transfer => "transfer",
            Self::Record => "record",
            Self::System => "system",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CursorDelivery {
    Background,
    Foreground,
}

impl CursorDelivery {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Background => "background",
            Self::Foreground => "foreground",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema, PartialEq, Eq, Hash)]
#[serde(rename_all = "snake_case")]
pub enum CursorTarget {
    Ax,
    Pixel,
    Browser,
    Desktop,
}

impl CursorTarget {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Ax => "ax",
            Self::Pixel => "pixel",
            Self::Browser => "browser",
            Self::Desktop => "desktop",
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, schemars::JsonSchema, PartialEq, Eq, Hash)]
pub struct CursorSemantics {
    pub action: CursorAction,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delivery: Option<CursorDelivery>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target: Option<CursorTarget>,
}

impl CursorSemantics {
    pub const fn new(action: CursorAction) -> Self {
        Self {
            action,
            delivery: None,
            target: None,
        }
    }
}

/// Resolve a public tool call into the small visual vocabulary.
///
/// The mapping deliberately uses the resolved route in `args` where the
/// runtime exposes it. Unknown and cursor-management tools return `None`
/// rather than inventing a misleading cue.
pub fn classify_cursor_semantics(name: &str, args: &Value) -> Option<CursorSemantics> {
    let action = match name {
        "get_desktop_state"
        | "get_window_state"
        | "get_ax_tree"
        | "screenshot"
        | "get_browser_state"
        | "browser_window_tabs" => CursorAction::Observe,
        "click" => CursorAction::Click,
        "hover" => CursorAction::Navigate,
        "drag" => CursorAction::Drag,
        "scroll" => CursorAction::Scroll,
        "type_text" | "set_value" => CursorAction::Text,
        "press_key" => CursorAction::Key,
        "browser_cdp" => match args["method"].as_str()? {
            "Page.navigate" | "Page.reload" | "Page.navigateToHistoryEntry" => {
                CursorAction::Navigate
            }
            "Input.insertText" => CursorAction::Text,
            "Input.dispatchKeyEvent" => CursorAction::Key,
            "Input.dispatchMouseEvent" => match args["params"]["type"].as_str()? {
                "mousePressed" | "mouseReleased" => CursorAction::Click,
                "mouseWheel" => CursorAction::Scroll,
                "mouseMoved" => CursorAction::Navigate,
                _ => return None,
            },
            "Page.captureScreenshot" => CursorAction::Observe,
            _ => return None,
        },

        "select_browser_tab" | "launch_app" | "activate_app" | "bring_to_front"
        | "set_window_frame" | "invoke_menu" | "list_apps" | "list_windows" | "kill_app"
        | "agent_display" => CursorAction::App,

        "upload_file" | "download_file" | "copy_file" | "move_file" => CursorAction::Transfer,

        "start_recording" | "stop_recording" | "get_recording_state" => CursorAction::Record,

        "start_session" | "end_session" | "check_permissions" | "get_config" | "set_config"
        | "health_report" | "browser_prepare" => CursorAction::System,

        "set_agent_cursor" | "get_agent_cursor_state" => return None,
        _ => return None,
    };

    let target = if matches!(
        name,
        "browser_prepare" | "browser_cdp" | "get_browser_state"
    ) {
        Some(CursorTarget::Browser)
    } else if matches!(name, "set_window_frame" | "invoke_menu") {
        Some(CursorTarget::Desktop)
    } else if args
        .get("element_token")
        .is_some_and(|value| !value.is_null())
    {
        Some(CursorTarget::Ax)
    } else if args.get("x").is_some() || args.get("y").is_some() {
        Some(CursorTarget::Pixel)
    } else {
        Some(CursorTarget::Desktop)
    };

    let delivery = args
        .get("delivery_mode")
        .or_else(|| args.get("delivery"))
        .and_then(Value::as_str)
        .and_then(|value| match value {
            "background" | "background_ax" | "background_pixel" => Some(CursorDelivery::Background),
            "foreground" => Some(CursorDelivery::Foreground),
            _ => None,
        })
        .or_else(|| {
            args.get("background")
                .and_then(Value::as_bool)
                .map(|background| {
                    if background {
                        CursorDelivery::Background
                    } else {
                        CursorDelivery::Foreground
                    }
                })
        });

    Some(CursorSemantics {
        action,
        delivery,
        target,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_vocabulary_is_unique() {
        let mut names = std::collections::BTreeSet::new();
        for action in CursorAction::ALL {
            assert!(names.insert(action.as_str()));
        }
    }

    #[test]
    fn classifier_uses_resolved_target_and_delivery() {
        assert_eq!(
            classify_cursor_semantics(
                "click",
                &json!({"element_token":"s00000001:1","delivery_mode":"background"})
            ),
            Some(CursorSemantics {
                action: CursorAction::Click,
                delivery: Some(CursorDelivery::Background),
                target: Some(CursorTarget::Ax),
            })
        );
        assert_eq!(
            classify_cursor_semantics(
                "browser_cdp",
                &json!({"method":"Input.dispatchMouseEvent","params":{"type":"mousePressed","x":12,"y":14}})
            ),
            Some(CursorSemantics {
                action: CursorAction::Click,
                delivery: None,
                target: Some(CursorTarget::Browser),
            })
        );
        assert_eq!(
            classify_cursor_semantics(
                "type_text",
                &json!({"element_token":"opaque", "delivery_mode":"foreground"})
            ),
            Some(CursorSemantics {
                action: CursorAction::Text,
                delivery: Some(CursorDelivery::Foreground),
                target: Some(CursorTarget::Ax),
            })
        );
        assert_eq!(
            classify_cursor_semantics(
                "set_window_frame",
                &json!({"pid": 7, "window_id": 9, "x": 0, "y": 0})
            ),
            Some(CursorSemantics {
                action: CursorAction::App,
                delivery: None,
                target: Some(CursorTarget::Desktop),
            })
        );
    }

    #[test]
    fn cursor_configuration_does_not_animate_itself() {
        assert_eq!(
            classify_cursor_semantics("set_agent_cursor", &json!({})),
            None
        );
    }
}
