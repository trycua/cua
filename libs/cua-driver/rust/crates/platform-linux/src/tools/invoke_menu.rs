// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::protocol::ToolResult;
use serde_json::json;

use super::impl_::{atspi_outcome_unknown, attach_focus_guard, note_action_still_running};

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

use cua_driver_core::os_backend::menu_refusal;
pub(super) async fn menu(menu: cua_driver_core::os_backend::Menu) -> ToolResult {
    use cua_driver_core::action_record::{
        ActionEffect, ActionExecutionRecord, ActionTransport, ActualDelivery, RequestedDelivery,
    };

    // Menu paths are resolved and fired through AT-SPI, which needs no
    // window activation on X11: the default is background (focus-free,
    // under the focus guard). `delivery_mode:"foreground"` is the explicit
    // escalation that activates the window first, as every other tool.
    let cua_driver_core::os_backend::Menu {
        pid,
        window_id,
        path,
        delivery,
        ..
    } = menu;
    if !crate::wayland::list_windows_dispatch(Some(pid))
        .iter()
        .any(|window| window.xid == window_id && window.pid == Some(pid))
    {
        return menu_refusal(
            "invoke_menu: window_id does not belong to pid; call list_windows for a current pair"
                .into(),
        );
    }

    use crate::atspi::native::{invoke_menu_path_in, MenuOpening};
    use crate::interaction::{session_policy, with_target_foreground, RestoreMode};

    let foreground = delivery.is_foreground();
    let outcome = cua_driver_core::desktop_state::spawn_blocking(move || {
        let req = crate::input::Request::default();
        let invoke = |opening| {
            invoke_menu_path_in(pid, window_id, &path, opening).and_then(require_menu_reply)
        };
        if !foreground {
            return crate::input::focus_guard::guarded(req, Some(pid), || {
                invoke(MenuOpening::Forbidden)
            });
        }
        let mode = session_policy().menu;
        with_target_foreground(req, pid, window_id, mode, |_| {
            // Native Wayland menus keep their focus. The action is addressed
            // to a verified AT-SPI object and sends no global key events.
            if mode == RestoreMode::LeaveFocused {
                crate::wayland::activate_window(window_id, Some(pid))?;
            }
            invoke(MenuOpening::Allowed)
        })
        .map(|()| ((), None))
    })
    .await;

    let result = match outcome {
        Ok(Ok(((), guard))) => {
            let (mode, requested, actual) = if foreground {
                (
                    "foreground",
                    RequestedDelivery::Foreground,
                    ActualDelivery::Foreground,
                )
            } else {
                (
                    "background",
                    RequestedDelivery::Background,
                    ActualDelivery::Background,
                )
            };
            let detail = if foreground {
                "foreground"
            } else {
                "background, focus untouched"
            };
            let result = ToolResult::text(format!(
                "Resolved the live native menu path and dispatched its final accessibility action (delivery_mode={detail}); verify the command's semantic effect from fresh state."
            ))
            .with_structured(json!({
                "path": "ax",
                "verified": false,
                "effect": "unverifiable",
                "delivery_mode": mode,
            }))
            .with_action_record(
                ActionExecutionRecord::builder(
                    ActionEffect::Unverifiable,
                    ActionTransport::LinuxAtSpiAction,
                    requested,
                )
                .actual_delivery(actual)
                .evidence(menu_command_evidence())
                .build()
                .expect("invoke_menu record is valid"),
            );
            attach_focus_guard(result, guard.as_ref())
        }
        Ok(Err(error)) if crate::atspi::input_may_have_landed(&error) => {
            menu_command_outcome_unknown(delivery, &error)
        }
        Ok(Err(error)) if !foreground => return background_menu_error(error),
        Ok(Err(error)) => return menu_refusal(format!("invoke_menu: {error}")),
        Err(error) => return menu_refusal(format!("invoke_menu: blocking task failed: {error}")),
    };
    note_action_still_running(result, pid).await
}
