// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The refusals that native errors stand for.

use crate::{
    apps,
    ax::snapshot::RetainedElement,
    input::{
        ax_actions::{ensure_ax_action_enabled, ElementDisabled, KeyFocusUnconfirmed},
        skylight,
    },
    security_prompt,
};
use cua_driver_core::os_backend::{Disabled, InputFault, NoBackground, Refusal};

/// The refusal an input error stands for, or `None` for a plain failure.
pub(crate) fn input_refusal(error: &anyhow::Error) -> Option<Refusal> {
    security_prompt::refusal(error)
        .or_else(|| skylight::foreground_target_refusal(error))
        .or_else(|| focus_unconfirmed(error))
}

fn focus_unconfirmed(error: &anyhow::Error) -> Option<Refusal> {
    let unconfirmed = error.downcast_ref::<KeyFocusUnconfirmed>()?;
    let detail = unconfirmed.to_string();
    Some(InputFault::FocusUnconfirmed { detail }.into())
}

/// The refusal for a control that reported `AXEnabled=false` right before the
/// dispatch, or `None` for any other error. Nothing was sent.
///
/// Some controls (menu and toolbar items) are disabled only while their app is
/// in the background, so a background call into an app that is not frontmost
/// is told about the foreground. Otherwise fronting cannot help.
pub(crate) fn element_disabled(
    tool: &'static str,
    (pid, window_id): (i32, u32),
    error: &anyhow::Error,
    foreground: bool,
) -> Option<Refusal> {
    error.downcast_ref::<ElementDisabled>()?;
    let behind = !foreground && apps::frontmost_pid() != Some(pid);
    let fault = InputFault::Disabled {
        tool,
        pid: pid as u32,
        window: Some(window_id.into()),
        why: if behind {
            Disabled::WhileInBackground
        } else {
            Disabled::Element
        },
    };
    Some(fault.into())
}

/// Read `AXEnabled` of a token's element again and refuse a disabled one before
/// any cursor or input work: the snapshot's value can be stale. A foreground
/// call into an app that is not frontmost skips the read, because activation
/// can enable the control. Such a caller must read it after the activation,
/// right before the input.
pub(crate) async fn refuse_if_disabled(
    tool: &'static str,
    target: (i32, u32),
    element: &RetainedElement,
    action: &'static str,
    foreground: bool,
) -> Result<(), Refusal> {
    if foreground && apps::frontmost_pid() != Some(target.0) {
        return Ok(());
    }
    let element = element.clone();
    let read = move || ensure_ax_action_enabled(element.as_ptr(), action);
    let refusal = match tokio::task::spawn_blocking(read).await {
        Ok(Err(error)) => element_disabled(tool, target, &error, foreground),
        _ => None,
    };
    refusal.map_or(Ok(()), Err)
}

/// A background step whose focus record got `SLPSPostEventRecordTo` status
/// 1002 (invalid connection). Nothing was sent to the target.
pub(crate) fn windowserver_connection_refusal(pid: i32, window_id: Option<u32>) -> Refusal {
    NoBackground::WindowServerConnection {
        pid: pid as u32,
        window: window_id.map(u64::from),
        status: skylight::WINDOWSERVER_INVALID_CONNECTION,
    }
    .into()
}
