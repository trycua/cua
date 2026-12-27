// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use cua_driver_core::{
    action_record::{ActionTransport, EvidenceKind},
    os_backend::{menu_refusal, DeliveryOutcome, Refusal},
};

use super::impl_::{atspi_menu_outcome_unknown, note_action_still_running, with_focus_guard};
use crate::input::delivery::{background_unavailable_error, BackgroundUnavailable};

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

#[cfg(test)]
#[test]
fn unanswered_menu_action_reports_timeout_without_inviting_replay() {
    let error = require_menu_reply(false).unwrap_err();
    assert!(crate::atspi::input_may_have_landed(&error));
    let unknown = atspi_menu_outcome_unknown(&error);
    let text = unknown.to_string();
    assert!(text.contains("AT-SPI DoAction timed out"), "{text}");
    assert!(text.contains("modal dialog"), "{text}");
    let result = unknown.fields();
    assert_eq!(result["effect"], "unverifiable");
    assert_eq!(result["delivery"]["mode"], "unknown");
    assert!(result.get("refusal").is_none());
    assert!(result.get("escalation").is_none());
}

/// A background menu invocation that would have to open a menu is refused as
/// `background_unavailable`: an open menu grabs the user's keyboard
/// (trycua/cua#7371), and nothing was actuated.
fn background_menu_error(error: anyhow::Error) -> Refusal {
    match error.downcast_ref::<crate::atspi::native::MenuMustOpen>() {
        Some(must_open) => {
            background_unavailable_error(BackgroundUnavailable::MenuOpenGrabsKeyboard)
                .with("menu_detail", must_open.to_string())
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
    let structured = refusal.fields();
    assert_eq!(structured["code"], "background_unavailable");
    assert_eq!(structured["escalation"]["recommended"], "foreground");
    assert!(structured["detail"]
        .as_str()
        .unwrap()
        .contains("takes the keyboard and pointer from the user"));

    let other = background_menu_error(anyhow::anyhow!("menu path segment 1 is ambiguous"));
    assert_eq!(other.fields()["refusal"]["code"], "menu_path_unavailable");
}

pub(super) async fn menu(
    menu: cua_driver_core::os_backend::Menu,
) -> Result<DeliveryOutcome, Refusal> {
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
        return Err(menu_refusal(
            "invoke_menu: window_id does not belong to pid; call list_windows for a current pair",
        ));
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

    let outcome = outcome
        .map_err(|error| menu_refusal(format!("invoke_menu: blocking task failed: {error}")))?;
    let result = match outcome {
        Ok(((), guard)) => {
            let detail = if foreground {
                "foreground"
            } else {
                "background, focus untouched"
            };
            let sent = DeliveryOutcome::sent(
                ActionTransport::LinuxAtSpiAction,
                delivery,
                format!(
                    "Resolved the live native menu path and dispatched its final \
                    accessibility action (delivery_mode={detail}); verify the command's \
                    semantic effect from fresh state."
                ),
            )
            .evidence(
                EvidenceKind::NativeApiResult,
                "Every menu hop resolved uniquely and AT-SPI accepted the final action",
            );
            Ok(with_focus_guard(sent, guard.as_ref()))
        }
        Err(error) if crate::atspi::input_may_have_landed(&error) => {
            Err(atspi_menu_outcome_unknown(&error))
        }
        Err(error) if !foreground => return Err(background_menu_error(error)),
        Err(error) => return Err(menu_refusal(format!("invoke_menu: {error}"))),
    };
    note_action_still_running(result, pid).await
}
