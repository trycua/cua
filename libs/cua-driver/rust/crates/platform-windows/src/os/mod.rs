// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The native steps behind [`cua_driver_core::os_backend::OsBackend`]. Each
//! asks the desktop one thing and returns what it said; the order of the
//! steps, their state and the answer a client reads belong to core.

mod apps;
pub(crate) mod backend;
mod click;
mod dialog;
mod drag;
mod frame;
mod front;
mod hover;
mod key;
mod launch;
mod menu;
pub(crate) mod observe;
pub(crate) mod permissions;
mod process;
mod report;
mod screen;
mod scroll;
pub(crate) mod target;
mod text;
mod value;
mod windows;

use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery},
    os_backend::{DeliveryOutcome, Refusal},
};

/// Run `job` where it may block, in the order of the call.
async fn blocking<T: Send + 'static>(
    job: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Refusal> {
    let done = cua_driver_core::desktop_state::spawn_blocking(job).await;
    done.map_err(Refusal::task)
}

/// Messages in the queue of one window, which stays where it is.
fn posted() -> DeliveryOutcome {
    let route = ActionTransport::WindowsPostMessage;
    DeliveryOutcome::sent(route, ActualDelivery::Background)
}

/// System queue input to the window in front.
fn in_front() -> DeliveryOutcome {
    let route = ActionTransport::WindowsSendInput;
    DeliveryOutcome::sent(route, ActualDelivery::Foreground)
}

/// System queue input to whatever is there on the desktop.
fn on_desktop() -> DeliveryOutcome {
    DeliveryOutcome::untargeted(ActionTransport::WindowsSendInput)
}
