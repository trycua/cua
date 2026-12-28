// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `invoke_menu` through UI Automation, with the window in front for as long as
//! its menu is open.

use super::{backend::Native, observe};
use crate::focus::{Front, Fronted, Purpose};
use cua_driver_core::os::{act, Sent};
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EvidenceKind},
    os::{Attempt, DeliveryOutcome, Menu, Refusal, RefusalCode},
};
use windows::Win32::{Foundation::HWND, UI::WindowsAndMessaging::IsWindow};

impl Native {
    pub(super) async fn send_menu(&self, menu: Menu) -> Sent {
        let attempt = self.control_menu(&menu).await?;
        act::menu(self, menu, attempt, Self::menu_front, Self::fg_menu).await
    }

    async fn control_menu(&self, _menu: &Menu) -> Result<Attempt, Refusal> {
        Ok(Attempt::Fallback)
    }

    fn menu_front(&self, menu: &Menu) -> Result<Front, Refusal> {
        let window = menu.window_id;
        let alive = unsafe { IsWindow(Some(HWND(window as *mut _))) }.as_bool();
        let owner = crate::win32::window_owner_pid(window).filter(|_| alive);
        if owner != Some(menu.pid) {
            return Err(observe::not_of(menu.pid, window, owner));
        }
        Ok(Front {
            window,
            purpose: Purpose::Menu,
        })
    }

    fn fg_menu(&self, front: &Fronted, menu: &Menu) -> Result<DeliveryOutcome, Refusal> {
        crate::uia::invoke_menu_path(menu.window_id, &menu.path, front.settled_by)
            .map_err(|why| Refusal::new(RefusalCode::MenuPathUnavailable, why))?;
        Ok(DeliveryOutcome::sent(
            ActionTransport::WindowsUiaInvoke,
            ActualDelivery::Foreground,
        )
        .evidence(
            EvidenceKind::NativeApiResult,
            "Every menu hop resolved uniquely and UI Automation accepted the final action",
        ))
    }
}
