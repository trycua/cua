// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `invoke_menu` through UI Automation, with the window in front for as long as
//! its menu is open.

use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EvidenceKind},
    desktop_state::spawn_blocking,
    os_backend::{with_foreground, DeliveryOutcome, Menu, Refusal, Withheld},
};
use std::time::Instant;
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{GetForegroundWindow, GetWindowThreadProcessId, IsWindow},
};

/// The longest a window that just came forward may take to update its menu.
const ACTIVATION_SETTLE: std::time::Duration = std::time::Duration::from_millis(100);

/// The menu's window in front. Dropping it gives the user's window back.
struct Fronted {
    /// The window that was in front, unless it was this one.
    prior: Option<HWND>,
    /// Windows took the reserved key before it let the window forward.
    retried: bool,
    settled_by: Instant,
}

impl Fronted {
    /// Windows may reject the first foreground request after the test/user
    /// session has been idle even when we attach to the current foreground
    /// thread. A reserved no-name key has no application meaning but makes this
    /// process the owner of the most recent input, allowing a bounded retry
    /// without sending a real shortcut or text to whichever application
    /// currently has focus.
    fn acquire(window: HWND) -> Result<Self, Refusal> {
        let prior = unsafe { GetForegroundWindow() };
        if prior == window {
            return Ok(Self {
                prior: None,
                retried: false,
                settled_by: Instant::now(),
            });
        }
        let (activated, retried) = unsafe { crate::input::force_foreground_assisted(window) };
        if !activated {
            return Err(refused("invoke_menu: target window could not be activated"));
        }
        let settled_by = Instant::now() + ACTIVATION_SETTLE;
        crate::input::settle_activation(window, ACTIVATION_SETTLE);
        Ok(Self {
            prior: (!prior.0.is_null()).then_some(prior),
            retried,
            settled_by,
        })
    }
}

impl Drop for Fronted {
    fn drop(&mut self) {
        if let Some(prior) = self.prior {
            let _ = unsafe { crate::input::force_foreground_attached(prior) };
        }
    }
}

fn refused(message: impl Into<String>) -> Refusal {
    Withheld::MenuPath(message.into()).into()
}

pub(super) async fn invoke(menu: Menu) -> Result<DeliveryOutcome, Refusal> {
    // `HWND` wraps a raw pointer and is intentionally not `Send`. The integer
    // handle crosses to the worker, which rebuilds the wrapper.
    let window = menu.window_id;
    let hwnd = move || HWND(window as usize as *mut _);
    if !unsafe { IsWindow(Some(hwnd())) }.as_bool() {
        return Err(refused(
            "invoke_menu: window_id is closed, stale, or invalid; call list_windows for a \
             current one",
        ));
    }
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(hwnd(), Some(&mut owner)) };
    if owner != menu.pid {
        return Err(refused(
            "invoke_menu: window_id does not belong to pid; call list_windows for a current pair",
        ));
    }
    let invoked = spawn_blocking(move || {
        with_foreground(
            || Fronted::acquire(hwnd()),
            |front| {
                crate::uia::invoke_menu_path(window, &menu.path, front.settled_by)
                    .map(|()| front.retried)
                    .map_err(refused)
            },
        )
    });
    let retried = invoked
        .await
        .map_err(|error| refused(format!("invoke_menu: blocking task failed: {error}")))??;
    let sent = DeliveryOutcome::sent(
        ActionTransport::WindowsUiaInvoke,
        ActualDelivery::Foreground,
    )
    .evidence(
        EvidenceKind::NativeApiResult,
        "Every menu hop resolved uniquely and UI Automation accepted the final action",
    );
    Ok(sent.detail(if retried {
        "target activation required a bounded reserved-key foreground-lock retry"
    } else {
        "target was already foreground or activated without a foreground-lock retry"
    }))
}
