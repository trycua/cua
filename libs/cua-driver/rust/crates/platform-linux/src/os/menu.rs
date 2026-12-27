// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

use super::{
    refuse::{click_may_have_landed, note_action_still_running},
    sent::with_focus_guard,
};
use crate::{
    atspi::native::{invoke_menu_path_in, MenuMustOpen, MenuOpening},
    input::{delivery::BackgroundUnavailable, focus_guard::guarded, Request},
    interaction::{session_policy, with_target_foreground, RestoreMode},
};
use anyhow::Result;
use cua_driver_core::{
    action_record::{ActionTransport, EvidenceKind},
    desktop_state::spawn_blocking,
    os_backend::{DeliveryOutcome, Menu, Refusal, Withheld},
};

/// A modal GTK dialog can keep DoAction and subsequent AT-SPI reads
/// blocked (#7931). A missing reply proves neither acceptance nor refusal.
fn require_menu_reply(answered: bool) -> Result<()> {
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
    let text = click_may_have_landed(&error).to_string();
    assert!(text.contains("AT-SPI DoAction timed out"), "{text}");
    assert!(text.contains("modal dialog"), "{text}");
}

fn no_path(why: impl std::fmt::Display) -> Refusal {
    Withheld::MenuPath(format!("invoke_menu: {why}")).into()
}

/// A background menu invocation that would have to open a menu is refused as
/// `background_unavailable`: an open menu grabs the user's keyboard
/// (trycua/cua#7371), and nothing was actuated.
fn not_invoked(error: anyhow::Error, foreground: bool) -> Refusal {
    if !foreground && error.is::<MenuMustOpen>() {
        tracing::debug!("{error}");
        return BackgroundUnavailable::MenuOpenGrabsKeyboard.refusal();
    }
    no_path(error)
}

#[cfg(test)]
#[test]
fn a_menu_that_must_open_is_a_background_refusal_not_a_path_error() {
    let must_open = MenuMustOpen {
        detail: "the app does not publish the item until its menu opens".into(),
    };
    let refusal = not_invoked(must_open.into(), false);
    assert_eq!(refusal.code().as_deref(), Some("background_unavailable"));
    let text = refusal.to_string();
    assert!(
        text.contains("keyboard and pointer from the user"),
        "{text}"
    );

    let other = not_invoked(anyhow::anyhow!("menu path segment 1 is ambiguous"), false);
    assert!(matches!(other, Refusal::Withheld(Withheld::MenuPath(_))));
}

/// Menu paths are resolved and fired through AT-SPI, which needs no window
/// activation on X11: a background call runs under the focus guard, and a
/// foreground call activates the window first, as every other tool.
pub(super) async fn invoke(menu: Menu) -> Result<DeliveryOutcome, Refusal> {
    let Menu {
        pid,
        window_id,
        path,
        delivery,
        ..
    } = menu;
    let foreground = delivery.is_foreground();
    let sent = spawn_blocking(move || {
        let owned = crate::wayland::list_windows_dispatch(Some(pid))
            .iter()
            .any(|window| window.xid == window_id && window.pid == Some(pid));
        anyhow::ensure!(
            owned,
            "window_id does not belong to pid; call list_windows for a current pair"
        );
        let req = Request::default();
        let invoke = |opening| {
            invoke_menu_path_in(pid, window_id, &path, opening).and_then(require_menu_reply)
        };
        if !foreground {
            return guarded(req, Some(pid), || invoke(MenuOpening::Forbidden));
        }
        let mode = session_policy().menu;
        let invoked = with_target_foreground(req, pid, window_id, mode, |_| {
            // Native Wayland menus keep their focus. The action is addressed
            // to a verified AT-SPI object and sends no global key events.
            if mode == RestoreMode::LeaveFocused {
                crate::wayland::activate_window(window_id, Some(pid))?;
            }
            invoke(MenuOpening::Allowed)
        });
        invoked.map(|()| ((), None))
    })
    .await;
    let result = match sent.map_err(no_path)? {
        Ok(((), guard)) => {
            let sent = DeliveryOutcome::sent(ActionTransport::LinuxAtSpiAction, delivery).evidence(
                EvidenceKind::NativeApiResult,
                "Every menu hop resolved uniquely and AT-SPI accepted the final action",
            );
            Ok(with_focus_guard(sent, guard.as_ref()))
        }
        Err(error) if crate::atspi::input_may_have_landed(&error) => {
            Err(click_may_have_landed(&error))
        }
        Err(error) => return Err(not_invoked(error, foreground)),
    };
    note_action_still_running(result, pid).await
}
