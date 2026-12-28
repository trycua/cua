// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Menu paths are resolved and fired through AT-SPI, which needs no window in
//! front on X11. A foreground call takes it there first, as every other tool.

use super::{
    backend::Native,
    budget::foreground_budget,
    refuse::{input_refusal, may_have_landed, note_action_still_running},
};
use crate::{
    atspi::native::{invoke_menu_path_in, MenuMustOpen, MenuOpening},
    input::{
        delivery::BackgroundUnavailable,
        focus_guard::guarded,
        focus_report::{as_sent, with_focus_guard},
        ForegroundOptions, Request,
    },
    interaction::{session_policy, ForegroundGuard, Front, RestoreMode},
};
use cua_driver_core::os::{act, Sent};
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EvidenceKind},
    desktop_state::{spawn_blocking, Window},
    os::{Attempt, DeliveryOutcome, Menu, Refusal, RefusalCode},
};
use std::time::Duration;

/// How long the hops through the menus may take on top of the activation.
const HOPS: Duration = Duration::from_secs(48);

fn invoke(window: Window, path: &[String], opening: MenuOpening) -> anyhow::Result<()> {
    // A modal GTK dialog can keep DoAction and subsequent AT-SPI reads
    // blocked (#7931). A missing reply proves neither acceptance nor refusal.
    if invoke_menu_path_in(window.pid, window.id, path, opening)? {
        return Ok(());
    }
    let silent = "AT-SPI DoAction timed out: a modal dialog may be open and keep the app from \
                  answering accessibility requests";
    Err(crate::atspi::InputMayHaveLanded(silent.into()).into())
}

fn not_invoked(error: anyhow::Error) -> Refusal {
    if crate::atspi::input_may_have_landed(&error) {
        return may_have_landed(&error);
    }
    if crate::input::foreground::error_code(&error).is_some() {
        return input_refusal(error);
    }
    Refusal::new(RefusalCode::MenuPathUnavailable, error.to_string())
}

fn accepted(mode: ActualDelivery) -> DeliveryOutcome {
    let seen = "every menu hop resolved uniquely and AT-SPI accepted the final action";
    DeliveryOutcome::sent(ActionTransport::LinuxAtSpiAction, mode)
        .evidence(EvidenceKind::NativeApiResult, seen)
}

impl Native {
    pub(super) async fn send_menu(&self, menu: Menu) -> Sent {
        let attempt = self.control_menu(&menu).await?;
        act::menu(self, menu, attempt, Self::menu_front, Self::fg_menu).await
    }

    /// A background call that would have to open a menu is refused: an open
    /// menu grabs the user's keyboard (trycua/cua#7371).
    async fn control_menu(&self, menu: &Menu) -> Result<Attempt, Refusal> {
        let window = Window {
            pid: menu.pid,
            id: menu.window_id,
        };
        let owned = spawn_blocking(move || {
            let mut windows = crate::wayland::list_windows_dispatch(Some(window.pid)).into_iter();
            windows.any(|seen| seen.xid == window.id && seen.pid == Some(window.pid))
        });
        if !owned.await.map_err(Refusal::task)? {
            let detail = "window_id does not belong to pid";
            return Err(Refusal::new(RefusalCode::WindowPidMismatch, detail));
        }
        if menu.delivery.is_foreground() {
            return Ok(Attempt::Fallback);
        }
        let path = menu.path.clone();
        let invoked = spawn_blocking(move || {
            guarded(Request::default(), Some(window.pid), || {
                invoke(window, &path, MenuOpening::Forbidden)
            })
        });
        let sent = match invoked.await.map_err(Refusal::task)? {
            Ok(((), guard)) => Ok(with_focus_guard(
                accepted(ActualDelivery::Background),
                guard.as_ref(),
            )),
            Err(error) if error.is::<MenuMustOpen>() => {
                tracing::debug!("{error}");
                return Err(BackgroundUnavailable::MenuOpenGrabsKeyboard.refusal());
            }
            Err(error) => Err(not_invoked(error)),
        };
        let sent = note_action_still_running(sent, window.pid).await;
        sent.map(Attempt::Done)
    }

    fn menu_front(&self, menu: &Menu) -> Result<Front, Refusal> {
        let window = Window {
            pid: menu.pid,
            id: menu.window_id,
        };
        let (options, mode) = (ForegroundOptions::pointer(), session_policy().menu);
        Ok(Front::new(
            window,
            options,
            mode,
            foreground_budget(0) + HOPS,
        ))
    }

    fn fg_menu(&self, front: &ForegroundGuard, menu: &Menu) -> Result<DeliveryOutcome, Refusal> {
        let window = Window {
            pid: menu.pid,
            id: menu.window_id,
        };
        let invoked = front.run(|_| {
            // Native Wayland menus keep their focus. The action is addressed
            // to a verified AT-SPI object and sends no global key events.
            if session_policy().menu == RestoreMode::LeaveFocused {
                crate::wayland::activate_window(window.id, Some(window.pid))?;
            }
            invoke(window, &menu.path, MenuOpening::Allowed)
        });
        let sent = invoked.map(|()| accepted(ActualDelivery::Foreground));
        let noted = note_action_still_running(sent.map_err(not_invoked), window.pid);
        let sent = tokio::runtime::Handle::current().block_on(noted)?;
        front.later(as_sent(&sent));
        Ok(sent)
    }
}
