// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! set_value tool. The element's AXRole picks the route:
//!
//! * **AXPopUpButton**: choose the option whose title or value matches
//!   ([`super::popup`]).
//!
//! * **Native single-line text roles**: Replace the text through the keystroke
//!   rung. An `AXValue` write neither starts nor ends an editing session, so a
//!   control whose value is a binding target keeps its own value while every
//!   read-back the driver can perform returns the written string.
//!
//! * **Everything else**: Write `AXValue` directly (sliders, steppers, search
//!   fields whose `AXConfirm` is the commit, web inputs).

use std::cell::RefCell;

use cua_driver_contract::ActionCommit;
use cua_driver_core::action_record::{
    ActionEffect, ActionEvidence, ActionExecutionRecord, ActionTransport, ActualDelivery,
    EvidenceKind, RequestedDelivery,
};
use cua_driver_core::desktop_state::DesktopMode;
use cua_driver_core::protocol::ToolResult;
use cua_driver_core::typed_text::{probe_and_burst, ProbeBurstError, DELIVERY_DRAIN_TIMEOUT};

use crate::ax::bindings::{
    copy_action_names, copy_bool_attr, copy_number_attr, copy_string_attr, copy_url_attr,
    kAXErrorSuccess, perform_action, set_number_attr, set_range_attr, set_string_attr,
    AXUIElementRef, Ax,
};
use crate::events::{AxSignal, AxWait};
use crate::key_focus_guard::KEY_FOCUS;
use cua_driver_core::desktop_state::spawn_blocking;

use super::action_common::run_guarded;
use super::popup::{select_popup_option, PopupMenuWouldRaise};
use super::type_text::post_unicode_keys;

impl super::backend::Native {
    pub(super) async fn deliver_set_value(
        &self,
        input: cua_driver_core::os_backend::Input<Self, String>,
    ) -> ToolResult {
        let cua_driver_core::os_backend::Input {
            call,
            action: value,
            pid,
            element: resolved,
            ..
        } = input;
        let pid = pid as i32;
        let cua_driver_core::element_token::ResolvedElement::Element {
            window_id,
            element_index,
            element: element_guard,
            ..
        } = resolved
        else {
            unreachable!("set_value validates element_token")
        };
        let Ok(window_id) = u32::try_from(window_id) else {
            return ToolResult::error("window_id is out of range for macOS.");
        };
        let element_ptr = element_guard.as_ptr();

        // set_value is an always-background semantic AX mutation. Re-prove
        // that the retained element still belongs to the requested exact
        // window immediately before any cursor or AX work; a cache hit alone
        // is not delivery proof after a window lifecycle or Space change.
        let direct = DesktopMode::foreground();
        if !direct {
            let action = cua_driver_core::background_input::BackgroundAction::AxSemantic;
            let gate =
                super::gate_background_window_action(pid, window_id, Some(element_ptr), action);
            if let Err(refusal) = gate.await {
                return refusal;
            }
        }
        if let Some(refusal) =
            super::refuse_if_disabled(pid, window_id, &element_guard, "set_value", direct).await
        {
            return refusal;
        }

        // A file's name as Finder lists it takes an AXValue write and reads it
        // back, but the file is never renamed. Refuse before anything moves.
        // Finder's Get Info Name field does the same.
        // In Finder, the file is renamed through Finder's scripting interface
        // instead, with Finder left in the background, and read back from
        // disk.
        let name_guard = element_guard.clone();
        let name_target = spawn_blocking(move || unsafe {
            let element = name_guard.as_ptr() as AXUIElementRef;
            if file_name_cell(element) {
                let finder =
                    crate::apps::bundle_id_for_pid(pid).as_deref() == Some("com.apple.finder");
                match copy_url_attr(element)
                    .as_deref()
                    .and_then(crate::apple_events::file_url_to_path)
                {
                    Some(path) if finder => Some(NameTarget::FinderItem(path)),
                    _ => Some(NameTarget::Refuse(LIST_RENAME_ROUTE)),
                }
            } else if get_info_name_field(pid, element) {
                Some(NameTarget::Refuse(GET_INFO_RENAME_ROUTE))
            } else {
                None
            }
        })
        .await
        .ok()
        .flatten();
        match name_target {
            Some(NameTarget::Refuse(reason)) => {
                return file_name_needs_rename(pid, window_id, reason)
            }
            Some(NameTarget::FinderItem(path)) => {
                let new_name = value.clone();
                let rename_path = path.clone();
                let renamed = spawn_blocking(move || {
                    crate::apple_events::finder_rename(&rename_path, &new_name)
                })
                .await;
                return finder_rename_result(pid, window_id, &path, &value, renamed);
            }
            None => {}
        }

        // A LibreOffice Calc cell ignores the AX write: go to it through the
        // Name Box with keys posted to its window and type the value.
        let calc_guard = element_guard.clone();
        let calc_target = spawn_blocking(move || unsafe {
            super::calc_cell::target_of(pid, calc_guard.as_ptr() as AXUIElementRef)
        })
        .await
        .ok()
        .flatten();
        if let Some(target) = calc_target {
            return calc_set_value(pid, window_id, element_index, element_guard, target, value)
                .await;
        }

        super::cursor_tools::position_element_cursor(&self.state, &call, window_id, &element_guard)
            .await;

        // An AXValue read-back is not ground truth for web content. Chromium,
        // WebKit, and Electron can echo the write through accessibility while
        // the renderer never observes it. Reuse type_text's bounded ancestor
        // check so native browser chrome stays trusted but rendered content is
        // always reported as unverified.
        let web_area =
            super::type_text::classify_target_web_area(pid, Some(element_ptr), Some(window_id));
        let ax_echo_surface = super::type_text::web_readback_is_untrusted(web_area);
        let host = text_field_host(super::type_text::is_browser_pid(pid), web_area);
        // WebKit (not Chromium or Electron) web content: a field that ignores
        // the write may take it once focused.
        let webkit_field = ax_echo_surface && !super::type_text::is_chromium_embedder(pid);

        let plan = match resolve_write_plan(
            pid,
            window_id,
            element_guard.clone(),
            &value,
            ax_echo_surface,
            host,
        )
        .await
        {
            Ok(planned) => planned,
            Err(refusal) => return refusal,
        };

        // Writes on popups and sliders can cause reflex activations in
        // Chromium-based apps, so they run guarded.
        let undone_before = KEY_FOCUS.undone();
        let requested = value.clone();
        let mut windows = crate::windows::OnScreenWindows::default();
        let (result, changes) = run_guarded(
            Some(pid),
            KEY_FOCUS.prior(),
            "set_value.AXValue",
            &mut windows,
            move || {
                let _key_scope = match take_key_window(pid, window_id, &plan) {
                    Ok(scope) => scope,
                    Err(refusal) => return Ok(Err(refusal)),
                };
                set_value_blocking(
                    element_guard.as_ptr(),
                    element_index,
                    pid,
                    window_id,
                    &value,
                    plan,
                    webkit_field,
                )
                .map(Ok)
            },
        )
        .await;
        let disturbance = disturbance_note(undone_before, KEY_FOCUS.undone());

        match result {
            Ok(Err(refusal)) => refusal,
            Ok(Ok(outcome)) if outcome.not_applied && !ax_echo_surface => {
                let vcl = crate::input::pointer_toolkit::detect(pid)
                    == Some(crate::input::pointer_toolkit::PointerReadingToolkit::Vcl);
                not_applied_result(element_index, vcl)
            }
            Ok(Ok(mut outcome)) => {
                apply_surface_trust(&mut outcome, ax_echo_surface);
                apply_verification_label(&mut outcome);
                let committed = outcome.committed;
                let mut msg = outcome.detail;
                let verified = outcome.verified.unwrap_or(false);
                let mut structured = serde_json::json!({
                    "path": outcome.path,
                    "verified": verified,
                    "effect": if verified { "confirmed" } else { "unverifiable" },
                });
                if let Some(edited) = outcome.document_edited {
                    structured["document_key_edit_sent"] = serde_json::json!(edited);
                }
                if let Some(committed) = committed {
                    structured["committed"] = serde_json::json!(committed.as_wire());
                }
                if let Some(delivered) = outcome.delivered {
                    structured["delivered_chars"] = serde_json::json!(delivered);
                }
                if outcome.type_select {
                    structured["popup_route"] = serde_json::json!("type_select");
                }
                if let Some((note, report)) = disturbance {
                    msg.push_str(note);
                    structured["user_disturbance"] = report;
                }
                if ax_echo_surface {
                    structured["escalation"] = serde_json::json!({
                        "recommended": "px",
                        "reason": "AXValue read-back is not trusted for web content. Verify \
                                   through the renderer; use browser tools for a tab or \
                                   manipulate the control through its pixel action."
                    });
                }
                changes.result(msg, structured)
            }
            Err(e) => match e.downcast_ref::<PopupMenuWouldRaise>() {
                Some(refused) => refused.refusal(pid, window_id, &requested),
                None => ToolResult::error(format!("set_value failed: {e}")),
            },
        }
    }
}

// ── LibreOffice Calc cells ───────────────────────────────────────────────────

const CALC_MULTI_ENTRY: &str = "A cell takes one entry: the value has a Tab or Return in it. \
     set_value one cell at a time, or type rows with type_text (Tab and Return move between \
     cells) after going to the first cell.";

/// `set_value` on a Calc cell (or its Name Box) through keys posted to its
/// window: Name Box, address, Return, then the value and Return.
async fn calc_set_value(
    pid: i32,
    window_id: u32,
    element_index: usize,
    element_guard: crate::ax::snapshot::RetainedElement,
    target: super::calc_cell::CalcTarget,
    value: String,
) -> ToolResult {
    use super::calc_cell::CalcTarget;
    let (address, text) = match &target {
        CalcTarget::NameBox => match super::calc_cell::cell_address(&value) {
            Some(address) => (address, None),
            None => {
                return ToolResult::error(format!(
                    "set_value on the Name Box takes one cell address such as H9; got {value:?}."
                ))
            }
        },
        CalcTarget::Cell { address } => {
            if !super::calc_cell::single_entry(&value) {
                return ToolResult::error(CALC_MULTI_ENTRY);
            }
            (address.clone(), Some(value.clone()))
        }
    };
    if !DesktopMode::foreground() {
        let gate = super::gate_background_window_action(pid, window_id, None, retype_action());
        if let Err(refusal) = gate.await {
            return refusal;
        }
    }
    let _key_scope = match super::acquire_key_scope(pid, Some(window_id), false).await {
        Ok(scope) => scope,
        Err(refusal) => return refusal,
    };
    let typed_address = address.clone();
    let mut windows = crate::windows::OnScreenWindows::default();
    let (result, changes) = run_guarded(
        Some(pid),
        KEY_FOCUS.prior(),
        "set_value.calc_cell",
        &mut windows,
        move || {
            super::calc_cell::go_to_and_type(pid, &typed_address, text.as_deref())?;
            Ok(text.map(|text| unsafe {
                super::calc_cell::read_back(pid, element_guard.as_ptr() as AXUIElementRef, &text)
            }))
        },
    )
    .await;
    let shown = match result {
        Ok(shown) => shown,
        Err(error) => {
            let message = format!(
                "set_value on Calc {address} did not complete: {error}. Read the window before \
                 retrying."
            );
            return ToolResult::error(&message).with_structured(serde_json::json!({
                "code": "delivery_failed",
                "message": message,
                "path": "keys",
                "cell": address,
                "effect": "unverifiable",
            }));
        }
    };
    let (verified, detail) = match (&target, &shown) {
        (CalcTarget::NameBox, _) => (true, format!("✅ Went to {address} through the Name Box.")),
        (CalcTarget::Cell { .. }, Some(Some(shown))) => {
            super::calc_cell::cell_outcome(&address, element_index, &value, shown)
        }
        (CalcTarget::Cell { .. }, _) => (
            false,
            format!(
                "📨 Typed {value:?} into {address} [{element_index}] through the Name Box and \
                 keys, but the cell could not be read back. Read the window before relying on it."
            ),
        ),
    };
    let mut structured = serde_json::json!({
        "path": "keys",
        "cell": address,
        "verified": verified,
        "effect": if verified { "confirmed" } else { "unverifiable" },
    });
    if let Some(Some(shown)) = shown {
        structured["cell_value"] = serde_json::json!(shown);
    }
    changes
        .result(detail, structured)
        .with_action_record(calc_cell_record(verified))
}

/// The record of a background write, confirmed by the read-back `detail` when
/// `verified`.
fn background_record(
    verified: bool,
    transport: ActionTransport,
    kind: EvidenceKind,
    detail: &str,
) -> ActionExecutionRecord {
    let effect = if verified {
        ActionEffect::Confirmed
    } else {
        ActionEffect::Unverifiable
    };
    let mut record =
        ActionExecutionRecord::builder(effect, transport, RequestedDelivery::Background)
            .actual_delivery(ActualDelivery::Background);
    if verified {
        record = record.evidence(ActionEvidence {
            kind,
            detail: detail.into(),
        });
    }
    record.build().expect("set_value record is valid")
}

fn calc_cell_record(verified: bool) -> ActionExecutionRecord {
    background_record(
        verified,
        ActionTransport::MacosCgEventPid,
        EvidenceKind::AccessibilityReadback,
        "the Name Box shows the address and the cell reads the value",
    )
}

/// What the caller is told when the app raised its window over the user's, or
/// activated itself, during the call and the driver put the user's window
/// back. The counters are daemon-wide, so another action finishing at the
/// same moment can be counted too; the report says "during this call".
fn disturbance_note(
    before: cua_driver_core::desktop_state::Undone,
    after: cua_driver_core::desktop_state::Undone,
) -> Option<(&'static str, serde_json::Value)> {
    let raised = after.raises > before.raises;
    let activated = after.activations > before.activations;
    if !raised && !activated {
        return None;
    }
    let note = match (raised, activated) {
        (true, false) => {
            " Note: the app brought its window above the user's window during this call; \
             Cua Driver put the user's window back on top."
        }
        (false, true) => {
            " Note: the app made itself the active app during this call; Cua Driver made the \
             user's app active again."
        }
        _ => {
            " Note: the app came to the front during this call; Cua Driver put the user's \
             window back on top and made their app active again."
        }
    };
    Some((
        note,
        serde_json::json!({
            "window_raised": raised,
            "app_activated": activated,
            "restored": true,
        }),
    ))
}

// ── File name cells ──────────────────────────────────────────────────────────

const FILE_NAME_NEEDS_RENAME: &str = "file_name_needs_rename";

/// Whether `element` is a file's name as a list shows it (Finder's list and
/// icon views): a text field that names a file and is not being edited.
/// Finder's inline rename editor is focused, so it stays writable.
unsafe fn file_name_cell(element: AXUIElementRef) -> bool {
    copy_string_attr(element, "AXRole").as_deref() == Some("AXTextField")
        && is_file_name_cell(
            copy_string_attr(element, "AXFilename").as_deref(),
            copy_url_attr(element).as_deref(),
            copy_bool_attr(element, "AXFocused"),
        )
}

fn is_file_name_cell(filename: Option<&str>, url: Option<&str>, focused: Option<bool>) -> bool {
    filename.is_some_and(|name| !name.is_empty())
        && url.is_some_and(|url| url.starts_with("file://"))
        && focused != Some(true)
}

/// Whether `element` is the Name & Extension field of Finder's Get Info
/// window. It names no file through AXFilename or AXURL, so `file_name_cell`
/// misses it, yet an AXValue write there renames nothing either.
unsafe fn get_info_name_field(pid: i32, element: AXUIElementRef) -> bool {
    is_get_info_name_field(
        crate::apps::bundle_id_for_pid(pid).as_deref(),
        copy_string_attr(element, "AXRole").as_deref(),
        copy_string_attr(element, "AXIdentifier").as_deref(),
        copy_bool_attr(element, "AXFocused"),
    )
}

fn is_get_info_name_field(
    bundle_id: Option<&str>,
    role: Option<&str>,
    identifier: Option<&str>,
    focused: Option<bool>,
) -> bool {
    bundle_id == Some("com.apple.finder")
        && role == Some("AXTextField")
        && identifier == Some("Name")
        && focused != Some(true)
}

/// What a write to a file-name element turns into.
enum NameTarget {
    /// A Finder item at this path: rename it through Finder.
    FinderItem(std::path::PathBuf),
    /// Refuse with this route.
    Refuse(&'static str),
}

/// A rename read back from disk: the new name is listed, the old one gone.
fn rename_record() -> ActionExecutionRecord {
    background_record(
        true,
        ActionTransport::MacosAppleEvent,
        EvidenceKind::ValueReadback,
        "The folder on disk lists the new name and not the old one",
    )
}

fn finder_rename_result(
    pid: i32,
    window_id: u32,
    path: &std::path::Path,
    new_name: &str,
    renamed: Result<
        Result<std::path::PathBuf, crate::apple_events::ScriptRefusal>,
        tokio::task::JoinError,
    >,
) -> ToolResult {
    let old_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match renamed {
        Ok(Ok(new_path)) => ToolResult::text(format!(
            "✅ Renamed \"{old_name}\" to \"{new_name}\" through Finder's scripting interface, \
             with Finder left in the background (not activated). Verified on disk: {} exists \
             and the old name is gone. Take a fresh get_window_state before addressing the \
             item again.",
            new_path.display()
        ))
        .with_structured(serde_json::json!({
            "path": "apple_events",
            "verified": true,
            "effect": "confirmed",
            "renamed_from": path.display().to_string(),
            "renamed_to": new_path.display().to_string(),
        }))
        .with_action_record(rename_record()),
        Ok(Err(refusal)) => {
            let code = if refusal.code == "automation_consent_required" {
                refusal.code
            } else {
                FILE_NAME_NEEDS_RENAME
            };
            let (effect, message) = match refusal.code {
                "automation_timeout" | "rename_unconfirmed" => (
                    "indeterminate",
                    format!(
                        "set_value could not confirm the rename of \"{old_name}\" ({code}, {}: {}). \
                         The rename may have reached Finder. Read the item's name in a fresh \
                         get_window_state before renaming again.",
                        refusal.code, refusal.reason
                    ),
                ),
                _ => (
                    "refused",
                    format!(
                        "set_value refused ({code}): renaming \"{old_name}\" through \
                         Finder did not complete ({}: {}). The file keeps its name; nothing else was sent.",
                        refusal.code, refusal.reason
                    ),
                ),
            };
            ToolResult::error(message).with_structured(serde_json::json!({
                "code": code,
                "effect": effect,
                "path": "apple_events",
                "pid": pid,
                "window_id": window_id,
                "reason": refusal.reason,
                "cause": refusal.code,
            }))
        }
        Err(error) => ToolResult::error(format!("set_value rename task failed: {error}")),
    }
}

const LIST_RENAME_ROUTE: &str = "This is a file's name as the list shows it. Writing its AXValue \
    changes only what the list shows, never the file, so nothing was written. To rename the \
    file: click this element to select the item, then with Finder frontmost send press_key \
    return, press_key cmd+a (Finder selects the name without its extension), type_text the full \
    new name, and press_key return, each with scope:\"desktop\". Then check the new name in a \
    fresh get_window_state.";

const GET_INFO_RENAME_ROUTE: &str = "This is the Name & Extension field of Finder's Get Info \
    window. Writing its AXValue changes only what the field shows, never the file, so nothing \
    was written. To rename the file in the background, call set_value with the new name on the \
    file's name cell in a Finder window that lists it. Otherwise take a fresh get_window_state \
    of this window and click the field's centre in its screenshot pixels (pass its capture_id), then press_key cmd+a, type_text \
    the full new name with its extension, and press_key return, each with \
    delivery_mode:\"foreground\" on this window. A changed extension makes Finder ask for \
    confirmation in a dialog first. Then check the new name in a fresh listing of the folder; \
    this window's title changes with it.";

fn file_name_needs_rename(pid: i32, window_id: u32, reason: &str) -> ToolResult {
    ToolResult::error(format!(
        "set_value refused ({FILE_NAME_NEEDS_RENAME}): {reason}"
    ))
    .with_structured(serde_json::json!({
        "code": FILE_NAME_NEEDS_RENAME,
        "effect": "refused",
        "path": "ax",
        "pid": pid,
        "window_id": window_id,
        "reason": reason,
    }))
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum WritePlan {
    ValueOnly,
    ValueThenConfirm,
    ValueThenKey(&'static str),
    Retype(&'static str),
    Blocked(String),
    Unprovable(String),
}

/// Where a field lives, for the keystroke commit plans. Only a native app's
/// own field (AppKit, including SwiftUI's AppKit-backed fields) is retyped or
/// sent an end-of-edit key; this is the one commit path for text fields.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TextFieldHost {
    /// Proven outside any web content: the ancestor walk reached the window
    /// without passing an `AXWebArea`.
    NativeApp,
    /// Any field of a web browser, its address bar included. The address bar
    /// sits outside the web area, so the walk alone would call it native, and
    /// typing there opens the suggestion list that Tab or Return can accept.
    Browser,
    /// Web content, or a field whose walk did not prove it is outside it.
    NotProvenNative,
}

fn text_field_host(
    browser: bool,
    web_area: super::type_text::WebAreaClassification,
) -> TextFieldHost {
    if browser {
        TextFieldHost::Browser
    } else if web_area == super::type_text::WebAreaClassification::NonWebContent {
        TextFieldHost::NativeApp
    } else {
        TextFieldHost::NotProvenNative
    }
}

/// Keep keystroke plans to a native app's own fields. Anywhere else the
/// value is written through `AXValue` alone, no key is sent, and the commit
/// is reported unproven.
fn keystrokes_for_host(plan: WritePlan, host: TextFieldHost) -> WritePlan {
    if !matches!(plan, WritePlan::ValueThenKey(_) | WritePlan::Retype(_)) {
        return plan;
    }
    match host {
        TextFieldHost::NativeApp => plan,
        TextFieldHost::Browser => WritePlan::Unprovable(
            "a browser's own field is written through AXValue alone, because typed keys or an \
             end-of-edit key there can open and accept a suggestion"
                .to_owned(),
        ),
        TextFieldHost::NotProvenNative => WritePlan::Unprovable(
            "the field was not proven to sit outside web content, so it is written through \
             AXValue alone"
                .to_owned(),
        ),
    }
}

const COMMIT_SETTLE: std::time::Duration = std::time::Duration::from_millis(120);

/// Longest wait for one `AXFocused` write to take effect.
const FOCUS_SETTLE: std::time::Duration = std::time::Duration::from_millis(60);
/// How long focus must hold to count before [`FOCUS_SETTLE`] is over. One read
/// can precede AppKit putting the remembered first responder back.
const FOCUS_HOLD: std::time::Duration = std::time::Duration::from_millis(15);
/// How long the written value must hold once the edit is known to have ended.
/// A binding can put the old value back a run loop turn or two later.
const COMMIT_HOLD: std::time::Duration = std::time::Duration::from_millis(30);

pub(super) fn is_binding_target_role(role: &str, subrole: &str) -> bool {
    role == "AXTextField" && !matches!(subrole, "AXSearchField" | "AXSecureTextField")
}

fn is_typeable(value: &str) -> bool {
    !value.chars().any(char::is_control)
}

fn write_plan(role: &str, subrole: &str, advertised: &[String], value: &str) -> WritePlan {
    if role == "AXSecureTextField" || subrole == "AXSecureTextField" {
        return WritePlan::ValueOnly;
    }
    match role {
        "AXTextArea" => WritePlan::Blocked(
            "a multi-line AXTextArea has no end-of-edit gesture, so the app may never \
             register the write"
                .to_owned(),
        ),
        _ if is_binding_target_role(role, subrole) && is_typeable(value) => {
            WritePlan::Retype("tab")
        }
        "AXTextField" | "AXSecureTextField" | "AXSearchField" | "AXComboBox" | "AXDateField"
        | "AXTimeField" => {
            if advertised.iter().any(|action| action == "AXConfirm") {
                WritePlan::ValueThenConfirm
            } else if role == "AXSearchField" || subrole == "AXSearchField" {
                WritePlan::ValueThenKey("return")
            } else {
                WritePlan::ValueThenKey("tab")
            }
        }
        _ => WritePlan::ValueOnly,
    }
}

fn retype_action() -> cua_driver_core::background_input::BackgroundAction {
    super::window_keyboard_action(cua_driver_core::background_input::BackgroundAction::GenericKey)
}

async fn resolve_write_plan(
    pid: i32,
    window_id: u32,
    element_guard: crate::ax::snapshot::RetainedElement,
    value: &str,
    ax_echo_surface: bool,
    host: TextFieldHost,
) -> Result<WritePlan, ToolResult> {
    let element_ptr = element_guard.as_ptr();
    if ax_echo_surface {
        return Ok(WritePlan::Unprovable(
            "web content echoes an AXValue write through accessibility whether or not the page \
             took it"
                .to_owned(),
        ));
    }
    let Ok((role, subrole, advertised)) = spawn_blocking(move || unsafe {
        let element = element_guard.as_ptr() as AXUIElementRef;
        (
            copy_string_attr(element, "AXRole").unwrap_or_default(),
            copy_string_attr(element, "AXSubrole").unwrap_or_default(),
            copy_action_names(element),
        )
    })
    .await
    else {
        return Ok(WritePlan::Blocked(
            "the element stopped answering AX reads before the write".to_owned(),
        ));
    };
    let plan = keystrokes_for_host(write_plan(&role, &subrole, &advertised, value), host);
    if !matches!(plan, WritePlan::ValueThenKey(_) | WritePlan::Retype(_)) {
        return Ok(plan);
    }
    if DesktopMode::foreground() {
        return Ok(plan);
    }
    let gate =
        |action| super::gate_background_window_action(pid, window_id, Some(element_ptr), action);
    let Err(refusal) = gate(retype_action()).await else {
        return Ok(plan);
    };
    let Some(fallback) = refused_keystroke_plan(&plan, &advertised) else {
        return Err(refusal);
    };
    // The fallback is an AX action, gated last as its own route: a refusal
    // that holds for both routes (target lost, screen locked) stands.
    gate(cua_driver_core::background_input::BackgroundAction::AxSemantic).await?;
    Ok(fallback)
}

/// Make `window_id` the app's key window for a keystroke plan, held until the
/// returned scope drops; a window that cannot be made key refuses the write.
fn take_key_window(
    pid: i32,
    window_id: u32,
    plan: &WritePlan,
) -> Result<Option<crate::input::skylight::WindowKeyScope>, ToolResult> {
    if !matches!(plan, WritePlan::ValueThenKey(_) | WritePlan::Retype(_)) {
        return Ok(None);
    }
    super::key_scope_or_refusal(pid, window_id)
}

/// The write to make when the keystroke gate refused `plan`, or `None` when
/// the refusal stands and nothing may be written.
fn refused_keystroke_plan(plan: &WritePlan, advertised: &[String]) -> Option<WritePlan> {
    let confirms = advertised.iter().any(|action| action == "AXConfirm");
    (matches!(plan, WritePlan::Retype(_)) && confirms).then_some(WritePlan::ValueThenConfirm)
}

/// Focus `element_ptr` and confirm it holds keyboard focus, re-applying once:
/// AppKit can clobber an accepted `AXFocused` write with the window's
/// remembered first responder.
fn take_keyboard_focus(pid: i32, element_ptr: usize) -> bool {
    let focused = || crate::input::ax_actions::is_element_focused(pid, element_ptr);
    focused()
        || (0..2).any(|_| {
            let wait = AxWait::arm(pid, &[AxSignal::FocusedElement]);
            let _ = crate::input::ax_actions::focus_element(element_ptr);
            focus_settled(&wait, FOCUS_SETTLE, focused)
        })
}

/// Whether the field has focus: as soon as the app announced a focus change
/// and it still held, once it held for [`FOCUS_HOLD`], or by one last read
/// when `timeout` is over.
fn focus_settled(
    wait: &AxWait,
    timeout: std::time::Duration,
    mut focused: impl FnMut() -> bool,
) -> bool {
    wait.until_held(timeout, FOCUS_HOLD, &mut focused) || focused()
}

/// True only when the app's focused element is readable and is another
/// element, so the edit session on `element_ptr` is known to have ended.
fn focus_moved_off(pid: i32, element_ptr: usize) -> bool {
    let element = unsafe { Ax::retain(element_ptr as AXUIElementRef) };
    let focused = crate::ax::bindings::focused_element_of_pid(pid);
    focused.is_some() && focused != element
}

/// How long one key press may take to show in the field.
const KEY_CONFIRM_TIMEOUT: std::time::Duration = std::time::Duration::from_millis(500);

/// Whether the old text must be deleted before `value` is typed over it:
/// when the new value is empty, or when the field already reads as the first
/// character to be typed, so its read-back could not show that key landing.
fn needs_clear_first(current: &str, value: &str) -> bool {
    if current.is_empty() {
        return false;
    }
    let mut chars = value.chars();
    match chars.next() {
        None => true,
        Some(first) => current.chars().eq(std::iter::once(first)),
    }
}

/// Whether the field shows `expected` within `cap`. `wait` was armed for its
/// value before the keys went out.
fn await_value(
    wait: &AxWait,
    element: AXUIElementRef,
    expected: &str,
    cap: std::time::Duration,
) -> bool {
    wait.until(cap, |_| {
        (unsafe { copy_string_attr(element, "AXValue") }.as_deref() == Some(expected)).then_some(())
    })
    .is_some()
}

/// The first typed key never showed in the field, which still reads as it
/// did before typing: nothing went in. A field hosted out of the app's process
/// (an NSSavePanel's name field) never sees keys posted to the app's pid.
#[derive(Debug)]
struct NoKeyLanded;

impl std::fmt::Display for NoKeyLanded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(
            "typed keys did not reach the field, so its value was written through AXValue alone",
        )
    }
}

impl std::error::Error for NoKeyLanded {}

/// Whether a first key that did not show left the field as it was before
/// typing, watched for one more confirmation window (`timeout`) so a late key
/// is not mistaken for none. A changed value ends the watch. An unchanged one
/// takes the whole window: nothing tells a slow app from a field that never
/// sees the key, and the late key would be added to the AXValue fallback.
fn first_key_never_landed(
    wait: &AxWait,
    timeout: std::time::Duration,
    baseline: &str,
    mut read: impl FnMut() -> Option<String>,
) -> bool {
    let mut last = None;
    let changed = wait.until(timeout, |_| {
        last = read();
        last.as_deref()
            .is_some_and(|value| value != baseline)
            .then_some(())
    });
    changed.is_none() && last.as_deref() == Some(baseline)
}

/// Type a non-empty `value` over the selected text of the focused field: one
/// key that proves the field takes them, then the rest at once (see
/// [`probe_and_burst`]). Focus is checked before each of the two, without
/// refocusing. Fails with [`NoKeyLanded`] when the field never saw the first
/// key, and otherwise with an error naming how much went out.
fn type_over_selection(
    pid: i32,
    element: AXUIElementRef,
    element_ptr: usize,
    window_id: u32,
    value: &str,
    baseline: &str,
) -> anyhow::Result<()> {
    let total = value.chars().count();
    let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
    let wait = RefCell::new(AxWait::arm(pid, &[AxSignal::Value]));
    let typed = probe_and_burst(
        value,
        || keys_reach(pid, element_ptr, window_id),
        |keys| {
            wait.replace(AxWait::arm(pid, &[AxSignal::Value]));
            post_unicode_keys(pid, Some(window_id), &bundle_id, false, keys, 0, || true).map(drop)
        },
        |shown| {
            let cap = if shown.chars().nth(1).is_none() {
                KEY_CONFIRM_TIMEOUT
            } else {
                DELIVERY_DRAIN_TIMEOUT
            };
            await_value(&wait.borrow(), element, shown, cap)
        },
    );
    let read = || unsafe { copy_string_attr(element, "AXValue") };
    match typed {
        Ok(()) => Ok(()),
        Err(ProbeBurstError::Send(error)) => Err(error),
        Err(ProbeBurstError::NotReady) => anyhow::bail!(
            "the field stopped holding keyboard focus before typing, so none of the {total} \
             character(s) was sent"
        ),
        Err(ProbeBurstError::FirstKeyUnlanded)
            if first_key_never_landed(&wait.borrow(), KEY_CONFIRM_TIMEOUT, baseline, read) =>
        {
            Err(NoKeyLanded.into())
        }
        Err(ProbeBurstError::FirstKeyUnlanded) => anyhow::bail!(
            "the field did not show character 1 of {total} in time, so typing stopped; it may \
             hold part of the text"
        ),
        Err(ProbeBurstError::LostAfterFirst) => anyhow::bail!(
            "the field stopped holding keyboard focus after 1 of {total} character(s), so typing \
             stopped; it may hold part of the text"
        ),
        Err(ProbeBurstError::BurstUnconfirmed) => anyhow::bail!(
            "all {total} character(s) were sent, but the field did not show the whole text in \
             time; it may hold part of the text, and if it moved the focus while typing another \
             control may hold the rest. Read the window again before typing more"
        ),
    }
}

/// Whether pid-routed keys would reach `element_ptr` now: it holds keyboard
/// focus and no sibling window of the app has taken it. Never refocuses.
fn keys_reach(pid: i32, element_ptr: usize, window_id: u32) -> bool {
    crate::input::ax_actions::element_has_keyboard_focus(pid, element_ptr)
        && !crate::input::skylight::sibling_window_focused(pid, window_id)
}

/// The end of an edit session, watched from before the gesture that ends it.
struct EditEnd {
    wait: AxWait<'static>,
    /// The field held keyboard focus, so focus leaving it ends the edit.
    held_focus: bool,
}

impl EditEnd {
    fn watch(pid: i32, held_focus: bool) -> Self {
        Self {
            wait: AxWait::arm(pid, &[AxSignal::FocusedElement, AxSignal::Value]),
            held_focus,
        }
    }

    /// Whether the field still holds the requested value after the gesture
    /// (`matches`); `None` when its value could not be read. The answer comes
    /// once the value held for [`COMMIT_HOLD`] after focus moved off the field.
    /// An edit not seen to end, or a value that differs, is read last after
    /// [`COMMIT_SETTLE`].
    fn value_survived(
        &self,
        moved_off: impl Fn() -> bool,
        mut matches: impl FnMut() -> Option<bool>,
    ) -> Option<bool> {
        self.wait
            .until_unbroken(COMMIT_SETTLE, COMMIT_HOLD, || {
                (self.held_focus && matches() == Some(true) && moved_off()).then_some(true)
            })
            .or_else(matches)
    }
}

/// After a dispatched gesture and its settle, whether the field still holds
/// `requested`; `None` when its value could not be read.
fn settled_value_survived(
    end: &EditEnd,
    pid: i32,
    element: AXUIElementRef,
    requested: &str,
    numeric: bool,
    dispatched: bool,
) -> Option<bool> {
    if !dispatched {
        return Some(false);
    }
    end.value_survived(
        || focus_moved_off(pid, element as usize),
        || {
            let after = unsafe { copy_string_attr(element, "AXValue") }?;
            Some(value_equal(&after, requested, numeric))
        },
    )
}

fn commit_written_value(
    element: AXUIElementRef,
    pid: i32,
    window_id: u32,
    requested: &str,
    numeric: bool,
    plan: WritePlan,
) -> (Option<ActionCommit>, String) {
    match plan {
        WritePlan::ValueOnly => (None, String::new()),
        WritePlan::Blocked(reason) => (
            Some(ActionCommit::NotCommitted),
            format!(" Not committed: {reason}."),
        ),
        WritePlan::Unprovable(reason) => (
            Some(ActionCommit::Unproven),
            format!(" Commit unproven: {reason}."),
        ),
        WritePlan::Retype(_) => unreachable!("the retype route does not write AXValue"),
        WritePlan::ValueThenConfirm => {
            let focused = crate::input::ax_actions::is_element_focused(pid, element as usize);
            let end = EditEnd::watch(pid, focused);
            let dispatched = unsafe { perform_action(element, "AXConfirm") } == kAXErrorSuccess;
            let survived =
                settled_value_survived(&end, pid, element, requested, numeric, dispatched);
            judge_commit(dispatched, survived, false, "AXConfirm")
        }
        WritePlan::ValueThenKey(key) => {
            let focused = take_keyboard_focus(pid, element as usize)
                && keys_reach(pid, element as usize, window_id);
            let end = EditEnd::watch(pid, focused);
            let dispatched = focused && crate::input::keyboard::press_key(pid, key, &[]).is_ok();
            let survived =
                settled_value_survived(&end, pid, element, requested, numeric, dispatched);
            judge_commit(dispatched, survived, false, key)
        }
    }
}

fn judge_commit(
    dispatched: bool,
    survived: Option<bool>,
    typed_edit_ended: bool,
    gesture: &str,
) -> (Option<ActionCommit>, String) {
    if !dispatched {
        return (
            Some(ActionCommit::NotCommitted),
            format!(" Not committed. Could not send {gesture}."),
        );
    }
    let Some(survived) = survived else {
        return (
            Some(ActionCommit::Unproven),
            format!(" Commit unproven. No readback after {gesture}."),
        );
    };
    if !survived {
        return (
            Some(ActionCommit::NotCommitted),
            " Not committed. The value changed when editing ended.".to_owned(),
        );
    }
    if typed_edit_ended {
        return (
            Some(ActionCommit::Committed),
            format!(" Committed via {gesture}. Typed value retained."),
        );
    }
    (
        Some(ActionCommit::Unproven),
        format!(
            " Commit unproven. AX may echo the value after {gesture}. Check the app's own output."
        ),
    )
}

// ── Blocking implementation (runs on spawn_blocking thread) ─────────────────

/// Outcome of a `set_value` write.
///
/// `verified` is `None` for paths that do not perform a value read-back (the
/// AXPopUpButton path drives menu items rather than writing AXValue), and
/// `Some(false)` when a read-back ran but could not confirm the write. A
/// successful `AXUIElementSetAttributeValue` return code is not by itself
/// evidence that the value landed: web content behind an AXWebArea accepts the
/// write and echoes it back through AXValue while the renderer never observes
/// it — the same trap `type_text` already documents.
#[derive(Default)]
struct SetValueOutcome {
    detail: String,
    verified: Option<bool>,
    /// The read-back still showed the old value after a short settle: the app
    /// took the accessibility write but did not apply it.
    not_applied: bool,
    /// The document's edited mark after the write; `None` outside a
    /// document or when the value did not move.
    document_edited: Option<bool>,
    committed: Option<ActionCommit>,
    path: &'static str,
    delivered: Option<usize>,
    /// The popup item was typed into the closed popup.
    type_select: bool,
}

impl SetValueOutcome {
    /// A write through accessibility that reads nothing back.
    fn sent(detail: String) -> Self {
        Self {
            detail,
            path: "ax",
            ..Self::default()
        }
    }
}

fn apply_surface_trust(outcome: &mut SetValueOutcome, ax_echo_surface: bool) {
    if ax_echo_surface && outcome.verified == Some(true) {
        outcome.verified = Some(false);
        outcome.detail.push_str(
            " AXValue read-back is not trusted for web content; verify the \
             renderer via screenshot or use the browser tools.",
        );
    }
}

fn apply_verification_label(outcome: &mut SetValueOutcome) {
    if outcome.verified != Some(true) {
        for prefix in ["✅ Set", "✅ Typed", "✅ Cleared"] {
            if let Some(rest) = outcome.detail.strip_prefix(prefix) {
                outcome.detail = format!("📨 Sent (unverified){rest}");
                return;
            }
        }
    }
}

fn set_value_blocking(
    element_ptr: usize,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    plan: WritePlan,
    webkit_field: bool,
) -> anyhow::Result<SetValueOutcome> {
    let element = element_ptr as AXUIElementRef;

    let role = unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default();

    if role == "AXPopUpButton" {
        let choice = select_popup_option(element, element_index, pid, window_id, value)?;
        Ok(SetValueOutcome {
            verified: Some(choice.verified),
            type_select: choice.type_select,
            ..SetValueOutcome::sent(choice.detail)
        })
    } else if let WritePlan::Retype(end) = plan {
        match retype_blocking(
            element,
            element_ptr,
            element_index,
            pid,
            window_id,
            value,
            end,
            &role,
        ) {
            // Nothing was typed: write AXValue as for any other field.
            Err(error) if error.is::<NoKeyLanded>() => set_value_blocking(
                element_ptr,
                element_index,
                pid,
                window_id,
                value,
                WritePlan::Unprovable(error.to_string()),
                webkit_field,
            ),
            result => result,
        }
    } else {
        // Default path: write AXValue directly.
        // Read the value before writing so an unchanged field can be reported as
        // idempotent rather than silently indistinguishable from a fresh write.
        let read = || unsafe {
            crate::ax::enablement::flush_pending_web_updates_for_element(pid, element);
            copy_string_attr(element, "AXValue")
        };
        let before = read();
        let wait = AxWait::arm(pid, &[AxSignal::Value]);
        // Numeric controls (AXSlider / AXStepper) reject a CFString with
        // -25201 and need a CFNumber; a Chromium text input reports success
        // for a CFNumber write and empties itself. So the value goes as a
        // number only to an element that holds one, with a string write as
        // the fallback.
        // Numeric target carried through so we can step toward it if the
        // direct writes are rejected (SwiftUI AXSlider rejects every AXValue
        // write with -25200 yet exposes a readable AXValue + increment/decrement
        // actions).
        let numeric_target = value
            .trim()
            .parse::<f64>()
            .ok()
            .filter(|_| unsafe { holds_number(element) });
        let numeric = numeric_target.is_some();
        let read_back = || {
            let after = read();
            let (verified, changed) =
                classify_write(before.as_deref(), after.as_deref(), value, numeric);
            (after, verified, changed)
        };
        let written = numeric_target
            .is_some_and(|n| unsafe { set_number_attr(element, "AXValue", n) } == kAXErrorSuccess);
        let err = if written {
            kAXErrorSuccess
        } else {
            unsafe { set_string_attr(element, "AXValue", value) }
        };
        if err != kAXErrorSuccess {
            // Both direct writes failed for a numeric target — fall back to
            // stepping the control via AXIncrement / AXDecrement actions.
            if !numeric_target.is_some_and(|target| step_to_value(element, target)) {
                anyhow::bail!("AXUIElementSetAttributeValue(AXValue) failed with error {err}")
            }
            let (_, verified, _) = read_back();
            return Ok(SetValueOutcome {
                verified,
                ..SetValueOutcome::sent(format!(
                    "✅ Set AXValue on [{element_index}] {role} via AXIncrement/AXDecrement stepping."
                ))
            });
        }
        // A secure text field reads back empty or masked, so its read-back
        // proves nothing either way.
        let secure = unsafe { copy_string_attr(element, "AXSubrole") }.as_deref()
            == Some("AXSecureTextField");
        // Some apps apply the write a moment later; give it a short settle
        // before calling it not applied.
        let settle = |seen: (Option<String>, Option<bool>, Option<bool>)| {
            if secure || !write_not_applied(seen.1, seen.2) {
                return seen;
            }
            let started = std::time::Instant::now();
            wait.until(REREAD_SETTLE, |_| {
                let seen = read_back();
                reread_settled(seen.1, seen.2, started.elapsed()).then_some(seen)
            })
            .unwrap_or_else(read_back)
        };
        let mut seen = settle(read_back());
        // WebKit form fields ignore an AXValue write while they are not
        // the page's focused element and accept it once they are. Focus
        // moves inside the app only; the app is not activated or raised.
        let focused_retry = webkit_field
            && !secure
            && write_not_applied(seen.1, seen.2)
            && unsafe {
                crate::ax::bindings::set_bool_attr_true(element, "AXFocused") == kAXErrorSuccess
                    && set_string_attr(element, "AXValue", value) == kAXErrorSuccess
            };
        if focused_retry {
            seen = settle(seen);
        }
        let (after, verified, changed) = seen;
        // kitty exposes no text while it is not focused, yet commits the
        // write to its pty: a blank read-back there proves nothing.
        let blank_terminal = blank_ax_value_terminal(
            &crate::apps::bundle_id_for_pid(pid).unwrap_or_default(),
            before.as_deref(),
            after.as_deref(),
        );
        let (verified, changed) = honest_verdict(verified, changed, blank_terminal);
        let (committed, commit_detail) =
            commit_written_value(element, pid, window_id, value, numeric, plan);
        let suffix = match (verified, changed) {
            (Some(true), Some(false)) => " Value already matched; write was idempotent.",
            (Some(true), _) => "",
            (Some(false), _) => " Read-back did not confirm the value; verify via screenshot.",
            (None, _) if blank_terminal => {
                " The terminal shows no text through AX here; could not confirm."
            }
            (None, _) => " Value is not readable through AX; could not confirm.",
        };
        // An AX write bypasses NSTextView's edit model, so a document is
        // not marked edited and would never save the new text (DS-07).
        let document = if changed == Some(true) {
            unsafe { crate::document_edit::ensure_marked_after_ax_write(pid, element, true) }
        } else {
            crate::document_edit::DocumentEdited::NotADocument
        };
        let retried = if focused_retry {
            " after focusing it (the first write was not applied)"
        } else {
            ""
        };
        Ok(SetValueOutcome {
            verified,
            not_applied: !secure && write_not_applied(verified, changed),
            document_edited: document.structured(),
            committed,
            ..SetValueOutcome::sent(format!(
                "✅ Set AXValue on [{element_index}] {role}{retried}.{suffix}{commit_detail}{}",
                document.note()
            ))
        })
    }
}

/// Whether `element`'s AXValue is a CFNumber or CFBoolean (sliders, steppers,
/// checkboxes), so a write must be a CFNumber too.
unsafe fn holds_number(element: AXUIElementRef) -> bool {
    copy_bool_attr(element, "AXValue").is_some()
}

/// A terminal that commits `AXValue` writes to its pty (kitty) reads blank
/// while unfocused, so a blank read-back there proves nothing. Terminal.app
/// and iTerm2 drop such writes: their blank read-back stays not applied.
fn blank_ax_value_terminal(bundle_id: &str, before: Option<&str>, after: Option<&str>) -> bool {
    crate::terminal::commits_ax_value(bundle_id)
        && crate::terminal::read_back_is_blank(before, after)
}

/// A blank terminal read-back neither confirms nor denies the write.
fn honest_verdict(
    verified: Option<bool>,
    changed: Option<bool>,
    blank_terminal: bool,
) -> (Option<bool>, Option<bool>) {
    if blank_terminal {
        (None, None)
    } else {
        (verified, changed)
    }
}

/// How long an unchanged value may take to move before the write counts as not
/// applied.
const REREAD_SETTLE: std::time::Duration = std::time::Duration::from_millis(300);

/// Whether the read-back `waited` after a write that had not moved the value
/// is final. The requested value is at once. Any other change may be a step
/// on the way there, so it counts after 100 ms; an unchanged value counts as
/// not applied after [`REREAD_SETTLE`].
fn reread_settled(
    verified: Option<bool>,
    changed: Option<bool>,
    waited: std::time::Duration,
) -> bool {
    let limit = if write_not_applied(verified, changed) {
        REREAD_SETTLE
    } else {
        std::time::Duration::from_millis(100)
    };
    verified == Some(true) || waited >= limit
}

/// The read-back did not match and the value did not move: the app accepted
/// the accessibility write (LibreOffice Calc cells do) but did not apply it.
fn write_not_applied(verified: Option<bool>, changed: Option<bool>) -> bool {
    verified == Some(false) && changed == Some(false)
}

/// The refusal for a write the app did not apply. Nothing changed, so a
/// script must stop here instead of carrying on as if it had.
fn not_applied_result(element_index: usize, vcl: bool) -> ToolResult {
    let route = if vcl {
        "LibreOffice ignores accessibility value writes and background pointer input, \
         but takes keys posted to its window: pass window_id, go to the cell with the \
         Name Box (press_key cmd+shift+f5, then the address and return), then type_text the \
         value and return."
    } else {
        "Try the control's own input route instead: click it, then type_text, or use a \
         keyboard shortcut. If that needs the window in front, bring_to_front only if the \
         user allows it."
    };
    ToolResult::error(format!(
        "set_value did not take: element [{element_index}] still shows its old value after \
         the write. The app accepted the accessibility write but did not apply it, so nothing \
         changed. {route}"
    ))
    .with_structured(serde_json::json!({
        "code": "write_not_applied",
        "path": "ax",
        "verified": false,
        "effect": "not_applied",
    }))
}

#[allow(clippy::too_many_arguments)]
fn retype_blocking(
    element: AXUIElementRef,
    element_ptr: usize,
    element_index: usize,
    pid: i32,
    window_id: u32,
    value: &str,
    end: &'static str,
    role: &str,
) -> anyhow::Result<SetValueOutcome> {
    let Some(before) = (unsafe { copy_string_attr(element, "AXValue") }) else {
        anyhow::bail!(
            "[{element_index}] {role} does not expose a readable AXValue, so its current text \
             cannot be selected and typing could append to it"
        );
    };

    if !take_keyboard_focus(pid, element_ptr) {
        anyhow::bail!(
            "[{element_index}] {role} did not take keyboard focus, so typed keystrokes cannot \
             be proven to reach it; click the control, then type_text the value and press_key \
             tab with delivery_mode \"foreground\""
        );
    }

    let existing = before.encode_utf16().count();
    if existing > 0 && !select_all_text(element, existing) {
        anyhow::bail!(
            "[{element_index}] {role} refused both an AXSelectedTextRange selection and an \
             AXValue clear, so typing would append to its current value"
        );
    }
    // Typing over the selection, the first key's read-back differs from the state
    // before it except when the old text already reads as the first typed
    // character (old "a", new "ab"): then a key still queued in the app would
    // pass as handled. Only that case, and an empty new value, delete the old
    // text first; a formatter may reject an empty intermediate value.
    let Some(current) = (unsafe { copy_string_attr(element, "AXValue") }) else {
        anyhow::bail!(
            "[{element_index}] {role} stopped exposing a readable AXValue after its text was \
             selected, so no key could be confirmed; nothing was typed"
        );
    };
    let mut baseline = current.as_str();
    if needs_clear_first(&current, value) {
        if !keys_reach(pid, element_ptr, window_id) {
            anyhow::bail!(
                "[{element_index}] {role} lost keyboard focus before its text was deleted, so \
                 nothing was sent"
            );
        }
        let wait = AxWait::arm(pid, &[AxSignal::Value]);
        crate::input::keyboard::press_key(pid, "delete", &[])?;
        if !await_value(&wait, element, "", KEY_CONFIRM_TIMEOUT) {
            anyhow::bail!(
                "[{element_index}] {role} did not clear its old text after Delete, so nothing \
                 was typed"
            );
        }
        baseline = "";
    }

    if !value.is_empty() {
        type_over_selection(pid, element, element_ptr, window_id, value, baseline)?;
    }
    let delivered = value.chars().count();

    // A field that auto-advanced or lost focus while typing would pass the
    // end key to another control, so the key goes only to this field.
    let holds_focus = keys_reach(pid, element_ptr, window_id);
    let edit = EditEnd::watch(pid, holds_focus);
    let dispatched = holds_focus && crate::input::keyboard::press_key(pid, end, &[]).is_ok();
    let survived = settled_value_survived(&edit, pid, element, value, false, dispatched);
    let edit_ended = dispatched && focus_moved_off(pid, element_ptr);
    let (committed, commit_detail) = judge_commit(dispatched, survived, edit_ended, end);

    let after = unsafe { copy_string_attr(element, "AXValue") };
    let (verified, _) = classify_write(Some(&before), after.as_deref(), value, false);
    let gesture = if value.is_empty() {
        format!("✅ Cleared [{element_index}] {role}")
    } else {
        format!("✅ Typed {delivered} character(s) into [{element_index}] {role}")
    };
    Ok(SetValueOutcome {
        verified,
        committed,
        path: "key_events",
        delivered: Some(delivered),
        ..SetValueOutcome::sent(format!(
            "{gesture} through the app's own editing pipeline.{commit_detail}"
        ))
    })
}

fn select_all_text(element: AXUIElementRef, utf16_length: usize) -> bool {
    if unsafe { set_range_attr(element, "AXSelectedTextRange", 0, utf16_length as isize) }
        == kAXErrorSuccess
    {
        return true;
    }
    (unsafe { set_string_attr(element, "AXValue", "") }) == kAXErrorSuccess
        && unsafe { copy_string_attr(element, "AXValue") }.as_deref() == Some("")
}

fn value_equal(observed: &str, expected: &str, numeric: bool) -> bool {
    if observed == expected {
        return true;
    }
    if !numeric {
        return false;
    }
    match (
        observed.trim().parse::<f64>(),
        expected.trim().parse::<f64>(),
    ) {
        (Ok(a), Ok(b)) => {
            let scale = a.abs().max(b.abs()).max(1.0);
            (a - b).abs() <= 1e-9 * scale
        }
        _ => false,
    }
}

/// Decide what a post-write AXValue read proves.
///
/// Returns `(verified, changed)`:
/// - `verified = None` when AXValue is not readable at all, so the write can be
///   neither confirmed nor denied.
/// - `verified = Some(true)` when the read-back equals the requested value.
///   Numeric controls are compared numerically so `"25"` matches a slider that
///   reports `"25.0"`.
/// - `changed = Some(false)` when the read-back equals what was there before,
///   i.e. the element's value did not move. Combined with `verified` this
///   separates "already had the requested value" (verified + unchanged) from
///   "the write did not take" (unverified + unchanged).
fn classify_write(
    before: Option<&str>,
    after: Option<&str>,
    requested: &str,
    numeric: bool,
) -> (Option<bool>, Option<bool>) {
    let Some(after) = after else {
        return (None, None);
    };
    let verified = value_equal(after, requested, numeric);
    let changed = before.map(|before| !value_equal(after, before, numeric));
    (Some(verified), changed)
}

// ── AXIncrement / AXDecrement stepping fallback ──────────────────────────────

/// Step a numeric control toward `target` using its `AXIncrement` /
/// `AXDecrement` actions. Used only when direct `AXValue` writes are rejected
/// (notably SwiftUI's `AXSlider`, which exposes a readable-but-unsettable
/// `AXValue` plus increment/decrement actions).
///
/// Returns `true` once the control's value lands within half of the last
/// observed step of `target`, `false` if it can't be read or can't be moved.
fn step_to_value(element: AXUIElementRef, target: f64) -> bool {
    // Can't target precisely without feedback — bail if AXValue is unreadable.
    let mut current = match unsafe { copy_number_attr(element, "AXValue") } {
        Some(v) => v,
        None => return false,
    };

    // Half of the last observed step. Start near-zero so we never declare the
    // target "reached" before performing (and observing) a real
    // AXIncrement/AXDecrement — otherwise a slider at 0.0 targeting 0.5 would
    // report success without ever moving. The radius widens only after we learn
    // the control's actual step size from an observed value change.
    let mut step_radius = f64::EPSILON;

    // Hard cap to prevent runaway on a control that never quite converges.
    for _ in 0..500 {
        if (current - target).abs() <= step_radius {
            return true;
        }

        let action = if current < target {
            "AXIncrement"
        } else {
            "AXDecrement"
        };
        let _ = unsafe { perform_action(element, action) };

        let next = match unsafe { copy_number_attr(element, "AXValue") } {
            Some(v) => v,
            None => return false,
        };

        // The action didn't move the value — the control can't be stepped (or
        // has hit a min/max bound short of target). Stop to avoid looping.
        if next == current {
            return false;
        }

        // Refine the stop threshold to half of the actual step the control took.
        let step = (next - current).abs();
        if step > 0.0 {
            step_radius = step / 2.0;
        }
        current = next;
    }

    // Exhausted the iteration cap without converging.
    (current - target).abs() <= step_radius
}

#[cfg(test)]
mod tests {
    use super::{
        apply_surface_trust, apply_verification_label, blank_ax_value_terminal, calc_cell_record,
        classify_write, commit_written_value, file_name_needs_rename, first_key_never_landed,
        focus_settled, honest_verdict, is_file_name_cell, is_get_info_name_field, judge_commit,
        keystrokes_for_host, needs_clear_first, not_applied_result, refused_keystroke_plan,
        text_field_host, write_not_applied, write_plan, AxWait, EditEnd, SetValueOutcome,
        TextFieldHost, WritePlan, COMMIT_HOLD, COMMIT_SETTLE, GET_INFO_RENAME_ROUTE,
        LIST_RENAME_ROUTE,
    };
    use cua_driver_contract::ActionCommit;
    use std::time::Duration;

    #[test]
    fn a_listed_file_name_is_a_file_name_cell() {
        let url = Some("file:///Users/me/lab/charlie.bin");
        assert!(is_file_name_cell(Some("charlie.bin"), url, Some(false)));
        assert!(is_file_name_cell(Some("charlie.bin"), url, None));
    }

    #[test]
    fn a_finder_rename_publishes_a_confirmed_system_api_record() {
        let record = super::rename_record();
        assert!(record.validate().is_ok());
        let text = |result: &cua_driver_core::protocol::ToolResult| match &result.content[0] {
            cua_driver_core::protocol::Content::Text { text, .. } => text.clone(),
            _ => String::new(),
        };
        let path = std::path::Path::new("/tmp/a.txt");
        let ok = super::finder_rename_result(7, 42, path, "b.txt", Ok(Ok("/tmp/b.txt".into())));
        assert_eq!(ok.is_error, None);
        assert!(ok.action_record.is_some());
        let refused = super::finder_rename_result(
            7,
            42,
            path,
            "b.txt",
            Ok(Err(crate::apple_events::ScriptRefusal {
                code: "automation_denied",
                reason: "off".into(),
            })),
        );
        assert_eq!(refused.is_error, Some(true));
        assert!(text(&refused).contains("keeps its name"));
        let data = refused.structured_content.unwrap();
        assert_eq!(data["code"], "file_name_needs_rename");
        assert_eq!(data["effect"], "refused");
        assert_eq!(data["cause"], "automation_denied");
        let refused = super::finder_rename_result(
            7,
            42,
            path,
            "b.txt",
            Ok(Err(crate::apple_events::ScriptRefusal {
                code: "automation_consent_required",
                reason: "Grant Finder access in System Settings > Privacy & Security > Automation"
                    .into(),
            })),
        );
        assert_eq!(refused.is_error, Some(true));
        let data = refused.structured_content.unwrap();
        assert_eq!(data["code"], "automation_consent_required");
        assert_eq!(data["cause"], "automation_consent_required");
        assert_eq!(data["effect"], "refused");
        assert_eq!(
            data["reason"],
            "Grant Finder access in System Settings > Privacy & Security > Automation"
        );
        for (code, reason) in [
            ("automation_timeout", "the app did not answer within 30 s"),
            (
                "rename_unconfirmed",
                "Finder accepted the rename, but /tmp does not list \"b.txt\"",
            ),
        ] {
            let unsure = super::finder_rename_result(
                7,
                42,
                path,
                "b.txt",
                Ok(Err(crate::apple_events::ScriptRefusal {
                    code,
                    reason: reason.into(),
                })),
            );
            let unsure_text = text(&unsure);
            assert!(
                unsure_text.contains("may have reached Finder"),
                "{unsure_text}"
            );
            assert!(!unsure_text.contains("keeps its name"), "{unsure_text}");
            assert!(!unsure_text.contains("refused"), "{unsure_text}");
            assert!(!unsure_text.contains("did not complete"), "{unsure_text}");
            assert!(unsure_text.contains("get_window_state"), "{unsure_text}");
            assert_eq!(unsure.is_error, Some(true));
            let data = unsure.structured_content.unwrap();
            assert_eq!(data["effect"], "indeterminate");
            assert_eq!(data["code"], "file_name_needs_rename");
            assert_eq!(data["cause"], code);
            assert_eq!(data["reason"], reason);
            assert_eq!(data["path"], "apple_events");
        }
    }

    #[test]
    fn rename_editor_and_ordinary_fields_stay_writable() {
        let url = Some("file:///Users/me/lab/charlie.bin");
        // Finder's inline rename editor is focused while editing.
        assert!(!is_file_name_cell(Some("charlie.bin"), url, Some(true)));
        // A plain text field names no file.
        assert!(!is_file_name_cell(None, None, Some(false)));
        assert!(!is_file_name_cell(Some(""), url, Some(false)));
        assert!(!is_file_name_cell(Some("charlie.bin"), None, Some(false)));
        assert!(!is_file_name_cell(
            Some("page"),
            Some("https://example.com/page"),
            None
        ));
    }

    #[test]
    fn get_info_name_field_is_refused_and_its_neighbours_are_not() {
        const FINDER: Option<&str> = Some("com.apple.finder");
        // (bundle id, role, AXIdentifier, AXFocused, refused). Identifiers are
        // the ones Finder reported on macOS 26.4.
        let cases = [
            (FINDER, "AXTextField", Some("Name"), Some(false), true),
            (FINDER, "AXTextField", Some("Name"), None, true),
            // A real click starts an edit session; Return then commits an
            // AXValue write, so the focused field stays writable.
            (FINDER, "AXTextField", Some("Name"), Some(true), false),
            // The "Name & Extension" disclosure triangle shares the identifier.
            (FINDER, "AXDisclosureTriangle", Some("Name"), None, false),
            // Tags field, list inline rename editor, list name cell.
            (FINDER, "AXTextField", Some("_NS:34"), None, false),
            (
                FINDER,
                "AXTextField",
                Some("ShrinkToFit Text Field"),
                Some(true),
                false,
            ),
            (FINDER, "AXTextField", None, Some(false), false),
            (FINDER, "AXTextArea", Some("Comments"), None, false),
            // The same field shape in another app.
            (
                Some("com.example.notes"),
                "AXTextField",
                Some("Name"),
                None,
                false,
            ),
            (None, "AXTextField", Some("Name"), None, false),
        ];
        for (bundle, role, identifier, focused, refused) in cases {
            assert_eq!(
                is_get_info_name_field(bundle, Some(role), identifier, focused),
                refused,
                "{bundle:?} {role} {identifier:?} {focused:?}"
            );
        }
    }

    #[test]
    fn get_info_refusal_names_the_foreground_route() {
        let result = file_name_needs_rename(7, 42, GET_INFO_RENAME_ROUTE);
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "file_name_needs_rename");
        let reason = data["reason"].as_str().unwrap();
        for needed in [
            "Get Info",
            "nothing was written",
            "screenshot pixels",
            "capture_id",
            "cmd+a",
            "type_text",
            "return",
            "delivery_mode:\"foreground\"",
        ] {
            assert!(reason.contains(needed), "missing {needed:?}: {reason}");
        }
    }

    /// kitty applied the write but shows no text while unfocused: the blank
    /// read-back is unverifiable, not a write the app refused.
    #[test]
    fn a_blank_terminal_read_back_is_unverifiable_not_unapplied() {
        let (verified, changed) = classify_write(Some(""), Some(""), "ax-test", false);
        assert!(write_not_applied(verified, changed));
        let (verified, changed) = honest_verdict(verified, changed, true);
        assert_eq!((verified, changed), (None, None));
        assert!(!write_not_applied(verified, changed));
        let (verified, changed) = classify_write(Some(""), Some(""), "x", false);
        assert_eq!(
            honest_verdict(verified, changed, false),
            (verified, changed)
        );
    }

    /// Only a terminal that commits AXValue writes gets the blank pass:
    /// Terminal.app and iTerm2 drop the write, so theirs stays not applied.
    #[test]
    fn a_blank_read_back_stays_not_applied_outside_kitty() {
        assert!(blank_ax_value_terminal(
            "net.kovidgoyal.kitty",
            Some(""),
            Some("")
        ));
        for bundle in [
            "com.apple.Terminal",
            "com.googlecode.iterm2",
            "com.apple.TextEdit",
        ] {
            let blank = blank_ax_value_terminal(bundle, Some(""), Some(""));
            assert!(!blank, "{bundle}");
            let (verified, changed) = classify_write(Some(""), Some(""), "ls", false);
            let (verified, changed) = honest_verdict(verified, changed, blank);
            assert!(write_not_applied(verified, changed), "{bundle}");
        }
    }

    #[test]
    fn an_unchanged_read_back_is_not_applied_but_an_idempotent_one_is_fine() {
        // Read-back still shows the old value: not applied.
        let (verified, changed) =
            classify_write(Some("pending"), Some("pending"), "matched", false);
        assert!(write_not_applied(verified, changed));
        // Already held the requested value: idempotent, applied.
        let (verified, changed) =
            classify_write(Some("matched"), Some("matched"), "matched", false);
        assert!(!write_not_applied(verified, changed));
        // The app reformatted the value: it moved, so it is not "not applied".
        let (verified, changed) = classify_write(Some(""), Some("1,248.60"), "1248.6", false);
        assert!(!write_not_applied(verified, changed));
        // Unreadable before or after: cannot tell.
        let (verified, changed) = classify_write(None, Some("x"), "y", false);
        assert!(!write_not_applied(verified, changed));
        let refusal = not_applied_result(4, true);
        assert_eq!(refusal.is_error, Some(true));
        let data = refusal.structured_content.unwrap();
        assert_eq!(data["code"], "write_not_applied");
        assert_eq!(data["effect"], "not_applied");
    }

    #[test]
    fn a_reread_ends_early_only_on_the_requested_value() {
        let ms = Duration::from_millis;
        let settled = |after: Option<&str>, waited| {
            let (verified, changed) = classify_write(Some("old"), after, "new", false);
            super::reread_settled(verified, changed, waited)
        };
        assert!(settled(Some("new"), ms(20)));
        assert!(!settled(Some("ne"), ms(80)));
        assert!(settled(Some("ne"), ms(100)));
        assert!(!settled(Some("old"), ms(280)));
        assert!(settled(Some("old"), ms(300)));
    }

    #[test]
    fn file_name_refusal_names_the_rename_route() {
        let result = file_name_needs_rename(7, 42, LIST_RENAME_ROUTE);
        assert_eq!(result.is_error, Some(true));
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "file_name_needs_rename");
        assert_eq!(data["effect"], "refused");
        assert_eq!(
            (data["pid"].as_i64(), data["window_id"].as_u64()),
            (Some(7), Some(42))
        );
        let reason = data["reason"].as_str().unwrap();
        for needed in [
            "never the file",
            "nothing was written",
            "return",
            "cmd+a",
            "type_text",
            "desktop",
        ] {
            assert!(reason.contains(needed), "missing {needed:?}: {reason}");
        }
    }

    fn outcome(
        detail: &str,
        verified: Option<bool>,
        committed: Option<ActionCommit>,
    ) -> SetValueOutcome {
        SetValueOutcome {
            verified,
            committed,
            ..SetValueOutcome::sent(detail.to_owned())
        }
    }

    #[test]
    fn a_binding_target_field_is_written_by_typing() {
        assert_eq!(
            write_plan("AXTextField", "", &["AXConfirm".to_owned()], "name.txt"),
            WritePlan::Retype("tab")
        );
        assert_eq!(
            write_plan("AXTextField", "", &[], "name.txt"),
            WritePlan::Retype("tab")
        );
        assert_eq!(
            write_plan("AXSecureTextField", "", &[], "name.txt"),
            WritePlan::ValueOnly
        );
        assert_eq!(
            write_plan("AXTextField", "AXSecureTextField", &[], "secret"),
            WritePlan::ValueOnly
        );
    }

    #[test]
    fn a_value_keystrokes_cannot_carry_keeps_the_ax_value_route() {
        for value in ["\n", " \tΩ café\n", "a\rb"] {
            assert_eq!(
                write_plan("AXTextField", "", &["AXConfirm".to_owned()], value),
                WritePlan::ValueThenConfirm,
                "{value:?}"
            );
        }
        assert_eq!(
            write_plan("AXTextField", "", &[], ""),
            WritePlan::Retype("tab"),
            "an empty value is delivered as a deletion, which is typeable"
        );
    }

    #[test]
    fn a_search_field_keeps_the_ax_value_route() {
        assert_eq!(
            write_plan(
                "AXTextField",
                "AXSearchField",
                &["AXConfirm".to_owned()],
                "name.txt"
            ),
            WritePlan::ValueThenConfirm
        );
        assert_eq!(
            write_plan("AXSearchField", "", &[], "name.txt"),
            WritePlan::ValueThenKey("return")
        );
        assert_eq!(
            write_plan("AXComboBox", "", &[], "name.txt"),
            WritePlan::ValueThenKey("tab")
        );
    }

    #[test]
    fn controls_without_an_editing_pipeline_report_no_commit() {
        assert_eq!(
            write_plan("AXSlider", "", &[], "name.txt"),
            WritePlan::ValueOnly
        );
        assert_eq!(
            write_plan("AXCheckBox", "", &[], "name.txt"),
            WritePlan::ValueOnly
        );
        let (committed, detail) = commit_written_value(
            std::ptr::null_mut(),
            0,
            0,
            "value",
            false,
            WritePlan::ValueOnly,
        );
        assert_eq!(committed, None, "a slider write has nothing to commit");
        assert!(detail.is_empty());
    }

    #[test]
    fn a_text_area_write_is_reported_as_uncommitted() {
        let plan = write_plan("AXTextArea", "", &[], "name.txt");
        assert!(matches!(plan, WritePlan::Blocked(_)), "{plan:?}");
        let (committed, detail) =
            commit_written_value(std::ptr::null_mut(), 0, 0, "value", false, plan);
        assert_eq!(committed, Some(ActionCommit::NotCommitted));
        assert!(detail.contains("Not committed"), "{detail}");
    }

    #[test]
    fn only_a_native_app_field_gets_keystroke_plans() {
        use super::super::type_text::WebAreaClassification as Area;
        assert_eq!(
            text_field_host(false, Area::NonWebContent),
            TextFieldHost::NativeApp
        );
        assert_eq!(
            text_field_host(true, Area::NonWebContent),
            TextFieldHost::Browser,
            "a browser's address bar sits outside its web area"
        );
        for area in [
            Area::WebContent,
            Area::Incomplete,
            Area::WindowFocusUnavailable,
        ] {
            assert_eq!(
                text_field_host(false, area),
                TextFieldHost::NotProvenNative,
                "{area:?}"
            );
        }

        for plan in [WritePlan::Retype("tab"), WritePlan::ValueThenKey("return")] {
            assert_eq!(
                keystrokes_for_host(plan.clone(), TextFieldHost::NativeApp),
                plan
            );
            for host in [TextFieldHost::Browser, TextFieldHost::NotProvenNative] {
                let kept = keystrokes_for_host(plan.clone(), host);
                assert!(
                    matches!(kept, WritePlan::Unprovable(_)),
                    "{host:?} must not be sent keys: {kept:?}"
                );
            }
        }
        for host in [TextFieldHost::Browser, TextFieldHost::NotProvenNative] {
            assert_eq!(
                keystrokes_for_host(WritePlan::ValueThenConfirm, host),
                WritePlan::ValueThenConfirm
            );
            assert_eq!(
                keystrokes_for_host(WritePlan::ValueOnly, host),
                WritePlan::ValueOnly
            );
        }
    }

    #[test]
    fn a_web_content_write_is_unproven_not_uncommitted() {
        let (committed, detail) = commit_written_value(
            std::ptr::null_mut(),
            0,
            0,
            "value",
            false,
            WritePlan::Unprovable("the page echoes the write".to_owned()),
        );
        assert_eq!(committed, Some(ActionCommit::Unproven));
        assert!(detail.contains("Commit unproven"), "{detail}");
    }

    #[test]
    fn the_old_text_is_deleted_first_only_when_a_key_could_not_be_seen() {
        assert!(
            needs_clear_first("a", "ab"),
            "old text reads as the first key"
        );
        assert!(needs_clear_first("old", ""), "an empty value is a deletion");
        assert!(!needs_clear_first("a", "b"), "a formatter may reject empty");
        assert!(!needs_clear_first("ab", "a"));
        assert!(!needs_clear_first("", "a"));
        assert!(!needs_clear_first("", ""));
    }

    /// A wait for an app that never sends a notice.
    fn silent() -> AxWait<'static> {
        AxWait::arm(0, &[])
    }

    #[test]
    fn a_value_that_holds_after_focus_moved_off_ends_the_commit_wait() {
        let end = |held_focus| EditEnd {
            wait: silent(),
            held_focus,
        };
        let took = |held, moved: bool, value: Option<bool>| {
            let start = std::time::Instant::now();
            assert_eq!(end(held).value_survived(|| moved, || value), value);
            start.elapsed()
        };
        assert!(took(true, true, Some(true)) >= COMMIT_HOLD);
        // Nothing shows that the edit ended, or the value differs: the whole
        // settle, then the last read.
        for (held, moved, value) in [
            (true, false, Some(true)),
            (false, true, Some(true)),
            (true, true, Some(false)),
            (true, true, None),
        ] {
            assert!(took(held, moved, value) >= COMMIT_SETTLE);
        }
    }

    #[test]
    fn a_value_put_back_after_focus_moved_off_did_not_survive() {
        let start = std::time::Instant::now();
        let end = EditEnd {
            wait: silent(),
            held_focus: true,
        };
        let reverts = COMMIT_HOLD / 2;
        assert_eq!(
            end.value_survived(|| true, || Some(start.elapsed() < reverts)),
            Some(false)
        );
    }

    #[test]
    fn focus_that_holds_ends_the_wait_and_a_clobbered_read_does_not() {
        // A wait that did not end early would run for an hour.
        let hour = Duration::from_secs(3600);
        assert!(focus_settled(&silent(), hour, || true));

        // Focus reads true once, is clobbered, then lands for good.
        let mut reads = 0;
        assert!(focus_settled(&silent(), hour, || {
            reads += 1;
            reads == 1 || reads > 3
        }));
        assert!(reads > 4, "accepted a single read of focus");
    }

    #[test]
    fn focus_at_the_deadline_counts_and_no_focus_fails() {
        assert!(focus_settled(&silent(), Duration::ZERO, || true));
        assert!(!focus_settled(&silent(), Duration::ZERO, || false));
    }

    #[test]
    fn a_late_first_key_ends_the_watch_and_an_unchanged_field_waits_it_out() {
        let text = |value: &str| Some(value.to_owned());
        let hour = Duration::from_secs(3600);
        // An unreadable value is not a change.
        let mut reads = [text("old"), None, text("a")].into_iter();
        assert!(!first_key_never_landed(&silent(), hour, "old", || reads
            .next()
            .unwrap()));

        let window = Duration::from_millis(20);
        let start = std::time::Instant::now();
        assert!(first_key_never_landed(&silent(), window, "old", || text(
            "old"
        )));
        assert!(start.elapsed() >= window);
        assert!(!first_key_never_landed(&silent(), window, "old", || None));
    }

    #[test]
    fn only_a_typed_ended_edit_is_a_commit() {
        let (committed, detail) = judge_commit(true, Some(true), false, "AXConfirm");
        assert_eq!(committed, Some(ActionCommit::Unproven));
        assert!(detail.contains("Commit unproven"), "{detail}");

        assert_eq!(
            judge_commit(true, Some(true), false, "tab").0,
            Some(ActionCommit::Unproven)
        );
        assert_eq!(
            judge_commit(true, Some(true), true, "tab").0,
            Some(ActionCommit::Committed)
        );
        assert_eq!(
            judge_commit(true, Some(false), true, "tab").0,
            Some(ActionCommit::NotCommitted)
        );
        assert_eq!(
            judge_commit(false, Some(false), false, "tab").0,
            Some(ActionCommit::NotCommitted)
        );
        assert_eq!(
            judge_commit(true, None, true, "tab").0,
            Some(ActionCommit::Unproven),
            "an unreadable value after the gesture is not a failed commit"
        );
    }

    #[test]
    fn a_refused_retype_falls_back_to_an_advertised_confirm() {
        assert_eq!(
            refused_keystroke_plan(
                &WritePlan::Retype("tab"),
                &["AXShowMenu".to_owned(), "AXConfirm".to_owned()],
            ),
            Some(WritePlan::ValueThenConfirm)
        );
        assert_eq!(refused_keystroke_plan(&WritePlan::Retype("tab"), &[]), None);
        assert_eq!(
            refused_keystroke_plan(&WritePlan::ValueThenKey("tab"), &["AXConfirm".to_owned()]),
            None
        );
    }

    #[test]
    fn a_calc_cell_write_publishes_a_background_key_record() {
        use cua_driver_core::action_record::ActionEffect;
        assert_eq!(calc_cell_record(true).effect, ActionEffect::Confirmed);
        assert_eq!(calc_cell_record(false).effect, ActionEffect::Unverifiable);
    }

    #[test]
    fn unreadable_value_reports_neither_verified_nor_changed() {
        // AXValue is not exposed: the write can be neither confirmed nor denied,
        // so the tool must not claim success on the return code alone.
        assert_eq!(
            classify_write(Some("old"), None, "new", false),
            (None, None)
        );
    }

    #[test]
    fn matching_read_back_verifies_the_write() {
        assert_eq!(
            classify_write(Some("old"), Some("new"), "new", false),
            (Some(true), Some(true))
        );
    }

    #[test]
    fn echoed_but_wrong_value_fails_verification() {
        // Web content behind an AXWebArea accepts the write and echoes a value
        // the renderer never took. A success return code must not be reported
        // as a verified write.
        assert_eq!(
            classify_write(Some("old"), Some("old"), "new", false),
            (Some(false), Some(false))
        );
    }

    #[test]
    fn idempotent_write_is_verified_but_unchanged() {
        assert_eq!(
            classify_write(Some("same"), Some("same"), "same", false),
            (Some(true), Some(false))
        );
    }

    #[test]
    fn numeric_controls_compare_numerically() {
        // AXSlider reports "25.0" for a requested "25".
        assert_eq!(
            classify_write(Some("10"), Some("25.000000001"), "25", true),
            (Some(true), Some(true))
        );
    }

    #[test]
    fn numeric_text_is_not_normalised_on_a_text_target() {
        assert_eq!(
            classify_write(Some("old"), Some("7"), "007", false),
            (Some(false), Some(true))
        );
    }

    #[test]
    fn missing_before_still_verifies_numeric_after() {
        assert_eq!(
            classify_write(None, Some("25.0"), "25", true),
            (Some(true), None)
        );
    }

    #[test]
    fn web_content_ax_echo_is_never_reported_as_verified() {
        let mut result = outcome("Set value.", Some(true), Some(ActionCommit::Committed));
        apply_surface_trust(&mut result, true);
        assert_eq!(result.verified, Some(false));
        assert!(result.detail.contains("not trusted for web content"));
    }

    #[test]
    fn native_read_back_remains_trusted() {
        let mut result = outcome("Set value.", Some(true), Some(ActionCommit::Committed));
        apply_surface_trust(&mut result, false);
        assert_eq!(result.verified, Some(true));
        assert_eq!(result.detail, "Set value.");
    }

    #[test]
    fn unverified_result_does_not_keep_a_success_checkmark() {
        let mut result = outcome(
            "✅ Set AXValue on [4] AXTextField.",
            Some(false),
            Some(ActionCommit::NotCommitted),
        );
        apply_verification_label(&mut result);
        assert_eq!(
            result.detail,
            "📨 Sent (unverified) AXValue on [4] AXTextField."
        );

        let mut typed = outcome(
            "✅ Typed 4 character(s) into [4] AXTextField.",
            Some(false),
            Some(ActionCommit::Unproven),
        );
        apply_verification_label(&mut typed);
        assert_eq!(
            typed.detail,
            "📨 Sent (unverified) 4 character(s) into [4] AXTextField."
        );
    }

    #[test]
    fn a_raise_put_back_during_the_call_is_reported() {
        use cua_driver_core::desktop_state::Undone;
        let before = Undone {
            raises: 4,
            activations: 2,
        };
        assert!(super::disturbance_note(before, before).is_none());
        let (note, report) = super::disturbance_note(
            before,
            Undone {
                raises: 5,
                activations: 2,
            },
        )
        .expect("raise reported");
        assert!(note.contains("above the user's window"), "{note}");
        assert_eq!(report["window_raised"], true);
        assert_eq!(report["app_activated"], false);
        assert_eq!(report["restored"], true);
        let (_, report) = super::disturbance_note(
            before,
            Undone {
                raises: 4,
                activations: 3,
            },
        )
        .expect("activation reported");
        assert_eq!(report["app_activated"], true);
    }
}
