// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use async_trait::async_trait;
use cua_driver_contract::InvokeMenuInput;
use cua_driver_core::{
    protocol::ToolResult,
    tool::{Tool, ToolDef},
    tool_args::parse_typed_input,
};
use serde_json::{json, Value};

use super::impl_::{atspi_outcome_unknown, attach_focus_guard, note_action_still_running};

// ── invoke_menu (Linux) ──────────────────────────────────────────────────────

pub struct InvokeMenuTool;

impl InvokeMenuTool {
    fn parse_args(args: Value) -> Result<(u32, u64, Vec<String>), ToolResult> {
        let input: InvokeMenuInput = parse_typed_input("invoke_menu", args)?;
        let path = normalized_menu_path(input.path).map_err(menu_refusal)?;
        Ok((input.pid, input.window_id, path))
    }

    pub(super) fn validate_args(&self, args: &Value) -> Result<(), ToolResult> {
        Self::parse_args(args.clone()).map(|_| ())
    }
}

static INVOKE_MENU_DEF: std::sync::OnceLock<ToolDef> = std::sync::OnceLock::new();

fn normalized_menu_path(path: Vec<String>) -> Result<Vec<String>, String> {
    if path.is_empty() || path.len() > 16 {
        return Err("invoke_menu: path must contain between 1 and 16 segments".into());
    }
    path.into_iter()
        .enumerate()
        .map(|(index, segment)| {
            let segment = segment.trim();
            if segment.is_empty() {
                Err(format!("invoke_menu: path segment {index} is empty"))
            } else {
                Ok(segment.to_owned())
            }
        })
        .collect()
}

fn menu_refusal(message: String) -> ToolResult {
    ToolResult::error(message.clone()).with_structured(json!({
        "status": "refused",
        "refusal": { "code": "menu_path_unavailable", "message": message }
    }))
}

/// A modal GTK dialog can keep DoAction and subsequent AT-SPI reads
/// blocked (#7931). A missing reply proves neither acceptance nor refusal.
fn require_menu_reply(answered: bool) -> anyhow::Result<()> {
    if !answered {
        return Err(crate::atspi::InputMayHaveLanded(
            "AT-SPI DoAction timed out. A modal dialog may be open and the app may be \
             unresponsive to accessibility requests"
                .into(),
        )
        .into());
    }
    Ok(())
}

fn menu_command_evidence() -> cua_driver_core::action_record::ActionEvidence {
    cua_driver_core::action_record::ActionEvidence {
        kind: cua_driver_core::action_record::EvidenceKind::NativeApiResult,
        detail: "Every menu hop resolved uniquely and AT-SPI accepted the final action".into(),
    }
}

#[cfg(test)]
#[test]
fn unanswered_menu_action_reports_timeout_without_inviting_replay() {
    use crate::input::delivery::DeliveryMode;
    let error = require_menu_reply(false).unwrap_err();
    assert!(crate::atspi::input_may_have_landed(&error));
    for delivery in [DeliveryMode::BackgroundPreferred, DeliveryMode::Foreground] {
        let wire = serde_json::to_value(menu_command_outcome_unknown(delivery, &error)).unwrap();
        assert_eq!(wire["isError"], true);
        let text = wire["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("AT-SPI DoAction timed out"), "{text}");
        assert!(text.contains("modal dialog"), "{text}");
        let result = &wire["structuredContent"];
        assert_eq!(result["effect"], "unverifiable");
        assert_eq!(result["delivery"]["mode"], "unknown");
        assert!(result.get("refusal").is_none());
        assert!(result.get("escalation").is_none());
    }
}

/// [`atspi_outcome_unknown`] for a menu command whose final action failed
/// after it was sent ([`crate::atspi::InputMayHaveLanded`]): not a refusal,
/// which would invite invoking the command again.
pub(super) fn menu_command_outcome_unknown(
    delivery: crate::input::delivery::DeliveryMode,
    error: &anyhow::Error,
) -> ToolResult {
    atspi_outcome_unknown(
        format!(
            "invoke_menu: the final menu action was sent, but {error}. Whether the command \
             ran is unknown. Refresh state (get_window_state or a screenshot) before invoking \
             it again."
        ),
        cua_driver_core::action_record::ActionTransport::LinuxAtSpiAction,
        delivery,
        Some(error.to_string()),
    )
}

/// A background menu invocation that would have to open a menu is refused as
/// `background_unavailable`: an open menu grabs the user's keyboard
/// (trycua/cua#7371), and nothing was actuated.
fn background_menu_error(error: anyhow::Error) -> ToolResult {
    match error.downcast_ref::<crate::atspi::native::MenuMustOpen>() {
        Some(must_open) => {
            let mut refusal = crate::input::delivery::background_unavailable_error(
                crate::input::delivery::BackgroundUnavailable::MenuOpenGrabsKeyboard,
            );
            if let Some(structured) = refusal.structured_content.as_mut() {
                structured["menu_detail"] = json!(must_open.to_string());
            }
            refusal
        }
        None => menu_refusal(format!("invoke_menu: {error}")),
    }
}

#[cfg(test)]
#[test]
fn a_menu_that_must_open_is_a_background_refusal_not_a_path_error() {
    let refusal = background_menu_error(
        crate::atspi::native::MenuMustOpen {
            detail: "the app does not publish the item until its menu opens".into(),
        }
        .into(),
    );
    assert_eq!(refusal.is_error, Some(true));
    let structured = refusal.structured_content.as_ref().unwrap();
    assert_eq!(structured["code"], "background_unavailable");
    assert_eq!(structured["escalation"]["recommended"], "foreground");
    assert!(structured["detail"]
        .as_str()
        .unwrap()
        .contains("takes the keyboard and pointer from the user"));

    let other = background_menu_error(anyhow::anyhow!("menu path segment 1 is ambiguous"));
    assert_eq!(
        other.structured_content.as_ref().unwrap()["refusal"]["code"],
        "menu_path_unavailable"
    );
}

#[async_trait]
impl Tool for InvokeMenuTool {
    fn def(&self) -> &ToolDef {
        INVOKE_MENU_DEF.get_or_init(|| {
            let contract =
                cua_driver_contract::tool_contract("invoke_menu").expect("invoke_menu contract");
            ToolDef {
                name: contract.name,
                description: contract.description,
                input_schema: contract.input_schema,
                read_only: contract.annotations.read_only,
                destructive: contract.annotations.destructive,
                idempotent: contract.annotations.idempotent,
                open_world: contract.annotations.open_world,
            }
        })
    }

    async fn invoke(&self, args: Value) -> ToolResult {
        use cua_driver_core::action_record::{
            ActionEffect, ActionExecutionRecord, ActionTransport, ActualDelivery, RequestedDelivery,
        };

        // Menu paths are resolved and fired through AT-SPI, which needs no
        // window activation on X11: the default is background (focus-free,
        // under the focus guard). `delivery_mode:"foreground"` is the explicit
        // escalation that activates the window first, as every other tool.
        let delivery = crate::input::delivery::DeliveryMode::from_args(&args);
        let (pid, window_id, path) = match Self::parse_args(args) {
            Ok(parsed) => parsed,
            Err(result) => return result,
        };
        if !crate::wayland::list_windows_dispatch(Some(pid))
            .iter()
            .any(|window| window.xid == window_id && window.pid == Some(pid))
        {
            return menu_refusal("invoke_menu: window_id does not belong to pid".into());
        }

        if !delivery.is_foreground() {
            let outcome = cua_driver_core::desktop_state::spawn_blocking(move || {
                let invoke = || {
                    crate::atspi::native::invoke_menu_path_in(
                        pid,
                        window_id,
                        &path,
                        crate::atspi::native::MenuOpening::Forbidden,
                    )
                    .and_then(require_menu_reply)
                };
                if crate::wayland::is_wayland() {
                    invoke().map(|value| (value, None))
                } else {
                    crate::input::focus_guard::guarded(Some(pid), invoke)
                }
            })
            .await;
            return match outcome {
                Ok(Ok(((), guard))) => note_action_still_running(attach_focus_guard(
                    ToolResult::text(
                        "Resolved the live native menu path and dispatched its final accessibility action (delivery_mode=background, focus untouched); verify the command's semantic effect from fresh state.",
                    )
                    .with_structured(json!({
                        "path": "ax",
                        "verified": false,
                        "effect": "unverifiable",
                        "delivery_mode": "background",
                    }))
                    .with_action_record(
                        ActionExecutionRecord::builder(
                            ActionEffect::Unverifiable,
                            ActionTransport::LinuxAtSpiAction,
                            RequestedDelivery::Background,
                        )
                        .actual_delivery(ActualDelivery::Background)
                        .evidence(menu_command_evidence())
                        .build()
                        .expect("invoke_menu record is valid"),
                    ),
                    guard.as_ref(),
                ), pid)
                .await,
                Ok(Err(error)) if crate::atspi::input_may_have_landed(&error) => {
                    note_action_still_running(menu_command_outcome_unknown(delivery, &error), pid)
                        .await
                }
                Ok(Err(error)) => background_menu_error(error),
                Err(error) => menu_refusal(format!("invoke_menu: blocking task failed: {error}")),
            };
        }

        let activation = if crate::wayland::is_wayland() {
            let result = tokio::task::spawn_blocking(move || {
                crate::wayland::activate_window(window_id, Some(pid))
            })
            .await;
            match result {
                Ok(Ok(())) => None,
                Ok(Err(error)) => {
                    return menu_refusal(format!(
                        "invoke_menu: target window could not be activated: {error}"
                    ))
                }
                Err(error) => {
                    return menu_refusal(format!("invoke_menu: activation task failed: {error}"))
                }
            }
        } else {
            match tokio::task::spawn_blocking(move || {
                crate::input::x11_activate_window_persistent(window_id)
            })
            .await
            {
                Ok(Ok(prior)) => Some(prior),
                Ok(Err(error)) => {
                    return menu_refusal(format!(
                        "invoke_menu: target window could not be activated: {error}"
                    ))
                }
                Err(error) => {
                    return menu_refusal(format!("invoke_menu: activation task failed: {error}"))
                }
            }
        };

        let outcome = tokio::task::spawn_blocking(move || {
            let result = crate::atspi::native::invoke_menu_path_in(
                pid,
                window_id,
                &path,
                crate::atspi::native::MenuOpening::Allowed,
            )
            .and_then(require_menu_reply);
            if let Some(Some(prior_window)) = activation {
                let _ = crate::input::x11_activate_window_persistent(prior_window);
            }
            result
        })
        .await;

        match outcome {
            Ok(Ok(())) => note_action_still_running(ToolResult::text(
                "Resolved the live native menu path and dispatched its final accessibility action (delivery_mode=foreground); verify the command's semantic effect from fresh state.",
            )
            .with_structured(json!({
                "path": "ax",
                "verified": false,
                "effect": "unverifiable",
                "delivery_mode": "foreground",
            }))
            .with_action_record(
                ActionExecutionRecord::builder(
                    ActionEffect::Unverifiable,
                    ActionTransport::LinuxAtSpiAction,
                    RequestedDelivery::Foreground,
                )
                .actual_delivery(ActualDelivery::Foreground)
                .evidence(menu_command_evidence())
                .build()
                .expect("invoke_menu record is valid"),
            ), pid)
            .await,
            Ok(Err(error)) if crate::atspi::input_may_have_landed(&error) => {
                note_action_still_running(menu_command_outcome_unknown(delivery, &error), pid).await
            }
            Ok(Err(error)) => menu_refusal(format!("invoke_menu: {error}")),
            Err(error) => menu_refusal(format!("invoke_menu: blocking task failed: {error}")),
        }
    }
}
