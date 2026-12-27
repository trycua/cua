// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What a refusal of one window's input says beside its cause.

use crate::{
    apps, ax::snapshot::RetainedElement, input::ax_actions::ensure_ax_action_enabled,
    input::skylight,
};
use cua_driver_core::{
    action_record::EscalationKind,
    os_backend::{Refusal, RefusalCode},
};

/// A call whose own arguments can't be used.
pub(crate) fn bad_argument(detail: impl Into<std::borrow::Cow<'static, str>>) -> Refusal {
    Refusal::new(RefusalCode::InvalidArguments, detail)
}

pub(crate) fn needs_window() -> Refusal {
    bad_argument("this input is addressed to one exact window").reason("window_id_required")
}

/// A script another app did not run, or may have run.
pub(crate) fn script_refused(code: &'static str, detail: String) -> Refusal {
    match code {
        "automation_consent_required" => Refusal::new(RefusalCode::PermissionDenied, detail),
        "automation_timeout" | "save_unconfirmed" | "rename_unconfirmed" => {
            Refusal::uncertain(detail)
        }
        _ => Refusal::failed(detail),
    }
    .reason(code)
}

/// The refusal `error` stands for, with its target. Some controls are disabled only while their app
/// is behind, so only then the foreground is recommended.
pub(crate) fn input_failed(
    (pid, window): (i32, Option<u32>),
    foreground: bool,
    error: impl Into<Refusal>,
) -> Refusal {
    let refusal: Refusal = error.into();
    if refusal.is(RefusalCode::ElementDisabled) {
        let refusal = refusal.target(pid as u32, window.map(u64::from));
        return if !foreground && apps::frontmost_pid() != Some(pid) {
            refusal.escalate(EscalationKind::RetryWithForegroundDelivery)
        } else {
            refusal
        };
    }
    refusal
}

/// Refuse a disabled element before any input: the snapshot can be stale. Activation can enable the
/// control of an app that is behind, so a foreground call reads it after that.
pub(crate) async fn refuse_if_disabled(
    (pid, window): (i32, u32),
    element: &RetainedElement,
    action: &'static str,
    foreground: bool,
) -> Result<(), Refusal> {
    if foreground && apps::frontmost_pid() != Some(pid) {
        return Ok(());
    }
    let element = element.clone();
    let read = move || ensure_ax_action_enabled(element.as_ptr(), action);
    let Ok(Err(error)) = tokio::task::spawn_blocking(read).await else {
        return Ok(());
    };
    let refusal = input_failed((pid, Some(window)), foreground, error);
    // Any other failed read proves nothing about the control.
    if refusal.is(RefusalCode::ElementDisabled) {
        Err(refusal)
    } else {
        Ok(())
    }
}

/// A background step whose focus record got `SLPSPostEventRecordTo` status
/// 1002 (invalid connection). Nothing was sent to the target.
pub(crate) fn windowserver_connection_refusal(pid: i32, window: Option<u32>) -> Refusal {
    Refusal::background(format!(
        "WindowServer answered {} (invalid connection) to this process, which must be restarted",
        skylight::WINDOWSERVER_INVALID_CONNECTION
    ))
    .reason("windowserver_connection_invalid")
    .target(pid as u32, window.map(u64::from))
}
