// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Write an element's value. Its AXRole picks the route:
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
use std::time::{Duration, Instant};

use cua_driver_contract::ActionCommit;
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EscalationKind, EvidenceKind},
    background_input::BackgroundAction,
    desktop_state::{spawn_blocking, DesktopMode, Undone},
    os_backend::{
        DeliveryOutcome, ElementName, FileName, Input, InputFault, Note, Refusal, WriteRoute,
    },
    typed_text::{probe_and_burst, ProbeBurstError, DELIVERY_DRAIN_TIMEOUT},
};

use super::{
    calc_cell::{self, CalcTarget},
    cursor::position_element_cursor,
    gate::admit_background,
    guarded::run_guarded,
    key_scope::{acquire_key_scope, key_scope_or_refusal, window_keyboard_action},
    menu::raise,
    native::{event_transport, Native},
    popup::select_popup_option,
    refuse::refuse_if_disabled,
    text::{self, post_unicode_keys, WebAreaClassification},
};
use crate::{
    ax::{
        bindings::{
            copy_action_names, copy_bool_attr, copy_number_attr, copy_string_attr, copy_url_attr,
            focused_element_of_pid, kAXErrorSuccess, perform_action, set_bool_attr_true,
            set_number_attr, set_range_attr, set_string_attr, AXUIElementRef, Ax,
        },
        snapshot::RetainedElement,
    },
    document_edit::{self, DocumentEdited},
    events::{AxSignal, AxWait},
    input::{
        ax_actions, keyboard,
        pointer_toolkit::{self, PointerReadingToolkit},
        skylight,
    },
    key_focus_guard::KEY_FOCUS,
    windows::OnScreenWindows,
};

/// What a write did, and what it could prove.
///
/// `verified` is `None` for a route that reads nothing back, and
/// `Some(false)` when a read-back ran but could not confirm the write. A
/// successful `AXUIElementSetAttributeValue` return code is not by itself
/// evidence that the value landed: web content behind an AXWebArea accepts the
/// write and echoes it back through AXValue while the renderer never observes
/// it, the same trap `type_text` documents.
#[derive(Default)]
pub(super) struct Set {
    /// How the value was set, when no key events typed it.
    pub(super) by: Option<&'static str>,
    pub(super) element: Option<ElementName>,
    pub(super) verified: Option<bool>,
    /// What confirmed the value.
    pub(super) seen: &'static str,
    /// The read-back still showed the old value after a short settle: the app
    /// took the accessibility write but did not apply it.
    pub(super) not_applied: bool,
    pub(super) committed: Option<ActionCommit>,
    /// How many characters went out as key events, when the value was typed.
    pub(super) typed: Option<u32>,
    pub(super) notes: Vec<Note>,
}

/// Always a background accessibility write, whatever the call's delivery.
pub(super) async fn write(
    os: &Native,
    input: Input<Native, String>,
) -> Result<DeliveryOutcome, Refusal> {
    let (index, window, element) = os.target(&input)?;
    let (Some(index), Some(window_id), Some(element)) = (index, window, element) else {
        return Err(Refusal::failed("set_value needs an element of a window."));
    };
    let (pid, mode) = (input.pid as i32, input.call.delivery);
    let value = input.action;
    let element_ptr = element.as_ptr();

    // Re-prove that the retained element still belongs to this exact window
    // right before any cursor or AX work: finding it in the snapshot is not
    // proof after a window lifecycle or Space change.
    let direct = DesktopMode::foreground();
    if !direct {
        let action = BackgroundAction::AxSemantic;
        admit_background(pid, window_id, Some(element_ptr), action).await?;
    }
    refuse_if_disabled("set_value", (pid, window_id), &element, "set_value", direct).await?;

    // A file's name as Finder lists it takes an AXValue write and reads it
    // back, but the file is never renamed; Finder's Get Info Name field does
    // the same. A Finder item is renamed through Finder's scripting interface
    // instead, with Finder left in the background, and read back from disk.
    // A LibreOffice Calc cell ignores the write: go to it through the Name Box
    // with keys posted to its window and type the value.
    let probed = element.clone();
    let special = spawn_blocking(move || unsafe {
        let element = probed.as_ptr() as AXUIElementRef;
        name_target(pid, element)
            .map(Special::Name)
            .or_else(|| calc_cell::target_of(pid, element).map(Special::Calc))
    });
    match special.await.ok().flatten() {
        Some(Special::Name(NameTarget::Refuse(why))) => {
            return Err(file_name_fault(pid, window_id, why))
        }
        Some(Special::Name(NameTarget::FinderItem(path))) => {
            let (from, to) = (path.clone(), value.clone());
            let renamed = spawn_blocking(move || crate::apple_events::finder_rename(&from, &to));
            let renamed = renamed.await.map_err(Refusal::task)?;
            return finder_rename_result(pid, window_id, &path, &value, renamed);
        }
        Some(Special::Calc(target)) => {
            return calc_set_value(pid, window_id, element, target, value).await
        }
        None => {}
    }

    position_element_cursor(&os.state, &input.call, window_id, &element).await;

    // An AXValue read-back is not ground truth for web content. Chromium,
    // WebKit, and Electron can echo the write through accessibility while the
    // renderer never observes it. type_text's bounded ancestor check keeps
    // native browser chrome trusted.
    let web_area = text::classify_target_web_area(pid, Some(element_ptr), Some(window_id));
    let ax_echo_surface = text::web_readback_is_untrusted(web_area);
    let host = text_field_host(text::is_browser_pid(pid), web_area);
    // WebKit (not Chromium or Electron) web content: a field that ignores the
    // write may take it once focused.
    let webkit_field = ax_echo_surface && !text::is_chromium_embedder(pid);
    let target = (pid, window_id);
    let plan = resolve_write_plan(target, element.clone(), &value, ax_echo_surface, host).await?;

    // Writes on popups and sliders can cause reflex activations in
    // Chromium-based apps, so they run guarded.
    let undone_before = KEY_FOCUS.undone();
    let (written, changes) = run_guarded(
        Some(pid),
        KEY_FOCUS.prior(),
        "set_value.AXValue",
        &mut OnScreenWindows::default(),
        move || {
            let field = Field {
                element: element.as_ptr() as AXUIElementRef,
                index,
                pid,
                window_id,
                value: &value,
                webkit: webkit_field,
            };
            let _key_scope = match take_key_window(pid, window_id, &plan) {
                Ok(scope) => scope,
                Err(refusal) => return Ok(Err(refusal)),
            };
            Ok(field.write(plan))
        },
    )
    .await;
    let written = written.map_err(|error| Refusal::failed(format!("set_value failed: {error}")))?;
    let mut set = written?;
    if set.not_applied && !ax_echo_surface {
        let vcl = pointer_toolkit::detect(pid) == Some(PointerReadingToolkit::Vcl);
        return Err(not_applied(index, vcl));
    }
    distrust_web_echo(&mut set, ax_echo_surface);
    set.notes
        .extend(put_back(undone_before, KEY_FOCUS.undone()));
    let transport = match set.typed {
        Some(_) => event_transport(mode),
        None => ActionTransport::MacosAxValue,
    };
    let mut sent = DeliveryOutcome::sent(transport, mode);
    if set.verified == Some(true) {
        sent = sent.verified(EvidenceKind::AccessibilityReadback, set.seen);
    }
    sent.action = set.by.map(str::to_owned);
    sent.element = set.element;
    sent.notes = set.notes;
    sent.record.committed = set.committed;
    sent.record.delivered_count = set.typed;
    if ax_echo_surface {
        sent = sent.escalate(
            EscalationKind::RetryWithPixelTarget,
            "use the browser tools for a tab, or work the control through its pixels",
        );
    }
    Ok(changes.after(sent))
}

/// An element whose value is not written through accessibility.
enum Special {
    Name(NameTarget),
    Calc(CalcTarget),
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
    element: RetainedElement,
    target: CalcTarget,
    value: String,
) -> Result<DeliveryOutcome, Refusal> {
    let (address, text) = match target {
        CalcTarget::NameBox => match calc_cell::cell_address(&value) {
            Some(address) => (address, None),
            None => {
                return Err(Refusal::failed(format!(
                    "set_value on the Name Box takes one cell address such as H9; got {value:?}."
                )))
            }
        },
        CalcTarget::Cell { address } => {
            if !calc_cell::single_entry(&value) {
                return Err(Refusal::failed(CALC_MULTI_ENTRY));
            }
            (address, Some(value))
        }
    };
    if !DesktopMode::foreground() {
        admit_background(pid, window_id, None, retype_action()).await?;
    }
    let _key_scope = acquire_key_scope(pid, Some(window_id), false).await?;
    let typed_address = address.clone();
    let (typed, changes) = run_guarded(
        Some(pid),
        KEY_FOCUS.prior(),
        "set_value.calc_cell",
        &mut OnScreenWindows::default(),
        move || {
            calc_cell::go_to_and_type(pid, &typed_address, text.as_deref())?;
            let Some(text) = text else {
                return Ok(CellRead::NameBox);
            };
            let element = element.as_ptr() as AXUIElementRef;
            Ok(match unsafe { calc_cell::read_back(pid, element, &text) } {
                Some(shown) if shown == text => CellRead::Holds,
                shown => CellRead::Differs(shown),
            })
        },
    )
    .await;
    let read = typed.map_err(|error| interrupted(error, Some(format!("Calc {address}"))))?;
    let sent = DeliveryOutcome::sent(ActionTransport::MacosCgEventPid, ActualDelivery::Background)
        .by("the Name Box and keys");
    let proof = EvidenceKind::AccessibilityReadback;
    Ok(changes.after(match read {
        CellRead::NameBox => sent.verified(proof, format!("the Name Box shows {address}")),
        CellRead::Holds => sent.verified(
            proof,
            format!("the Name Box shows {address} and the cell reads the value"),
        ),
        CellRead::Differs(shown) => sent.noted(shown.map(Note::ReadsBack)),
    }))
}

enum CellRead {
    /// Only the Name Box was to be set.
    NameBox,
    Holds,
    /// What the cell reads instead (AutoCorrect, a date format, a formula's
    /// result), when it could be read.
    Differs(Option<String>),
}

/// Keys went out and something failed on the way.
fn interrupted(detail: impl std::fmt::Display, cell: Option<String>) -> Refusal {
    InputFault::Interrupted {
        tool: "set_value",
        detail: detail.to_string(),
        cell,
    }
    .into()
}

/// What the driver put back during the call. The counters are daemon-wide, so
/// another action finishing at the same moment can be counted too.
fn put_back(before: Undone, after: Undone) -> Option<Note> {
    let raised = after.raises > before.raises;
    let activated = after.activations > before.activations;
    (raised || activated).then_some(Note::PutBack { raised, activated })
}

// ── File name cells ──────────────────────────────────────────────────────────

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
    Refuse(FileName),
}

unsafe fn name_target(pid: i32, element: AXUIElementRef) -> Option<NameTarget> {
    if !file_name_cell(element) {
        return get_info_name_field(pid, element).then_some(NameTarget::Refuse(FileName::GetInfo));
    }
    let finder = crate::apps::bundle_id_for_pid(pid).as_deref() == Some("com.apple.finder");
    let path = copy_url_attr(element)
        .as_deref()
        .and_then(crate::apple_events::file_url_to_path);
    Some(match path {
        Some(path) if finder => NameTarget::FinderItem(path),
        _ => NameTarget::Refuse(FileName::ListRow),
    })
}

fn file_name_fault(pid: i32, window_id: u32, why: FileName) -> Refusal {
    InputFault::FileName {
        pid: pid as u32,
        window: window_id.into(),
        why,
    }
    .into()
}

fn finder_rename_result(
    pid: i32,
    window_id: u32,
    path: &std::path::Path,
    new_name: &str,
    renamed: Result<std::path::PathBuf, crate::apple_events::ScriptRefusal>,
) -> Result<DeliveryOutcome, Refusal> {
    let old = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    match renamed {
        Ok(_) => Ok(DeliveryOutcome::sent(
            ActionTransport::MacosAppleEvent,
            ActualDelivery::Background,
        )
        .by("Finder's scripting interface")
        .verified(
            EvidenceKind::ValueReadback,
            format!(
                "the folder on disk lists \"{new_name}\" and not \"{old}\"; read the window \
                 again before using the item"
            ),
        )),
        Err(refusal) => {
            let indeterminate = matches!(refusal.code, "automation_timeout" | "rename_unconfirmed");
            let why = FileName::Rename {
                old,
                cause: refusal.code,
                reason: refusal.reason,
                indeterminate,
            };
            Err(file_name_fault(pid, window_id, why))
        }
    }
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

fn text_field_host(browser: bool, web_area: WebAreaClassification) -> TextFieldHost {
    if browser {
        TextFieldHost::Browser
    } else if web_area == WebAreaClassification::NonWebContent {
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

const COMMIT_SETTLE: Duration = Duration::from_millis(120);

/// Longest wait for one `AXFocused` write to take effect.
const FOCUS_SETTLE: Duration = Duration::from_millis(60);
/// How long focus must hold to count before [`FOCUS_SETTLE`] is over. One read
/// can precede AppKit putting the remembered first responder back.
const FOCUS_HOLD: Duration = Duration::from_millis(15);
/// How long the written value must hold once the edit is known to have ended.
/// A binding can put the old value back a run loop turn or two later.
const COMMIT_HOLD: Duration = Duration::from_millis(30);

pub(crate) fn is_binding_target_role(role: &str, subrole: &str) -> bool {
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

fn retype_action() -> BackgroundAction {
    window_keyboard_action(BackgroundAction::GenericKey)
}

async fn resolve_write_plan(
    (pid, window_id): (i32, u32),
    element_guard: RetainedElement,
    value: &str,
    ax_echo_surface: bool,
    host: TextFieldHost,
) -> Result<WritePlan, Refusal> {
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
    let gate = |action| admit_background(pid, window_id, Some(element_ptr), action);
    let Err(refusal) = gate(retype_action()).await else {
        return Ok(plan);
    };
    let Some(fallback) = refused_keystroke_plan(&plan, &advertised) else {
        return Err(refusal);
    };
    // The fallback is an AX action, gated last as its own route: a refusal
    // that holds for both routes (target lost, screen locked) stands.
    gate(BackgroundAction::AxSemantic).await?;
    Ok(fallback)
}

/// Make `window_id` the app's key window for a keystroke plan, held until the
/// returned scope drops; a window that cannot be made key refuses the write.
fn take_key_window(
    pid: i32,
    window_id: u32,
    plan: &WritePlan,
) -> Result<Option<skylight::WindowKeyScope>, Refusal> {
    if !matches!(plan, WritePlan::ValueThenKey(_) | WritePlan::Retype(_)) {
        return Ok(None);
    }
    key_scope_or_refusal(pid, window_id)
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
    let focused = || ax_actions::is_element_focused(pid, element_ptr);
    focused()
        || (0..2).any(|_| {
            let wait = AxWait::arm(pid, &[AxSignal::FocusedElement]);
            let _ = ax_actions::focus_element(element_ptr);
            focus_settled(&wait, FOCUS_SETTLE, focused)
        })
}

/// Whether the field has focus: as soon as the app announced a focus change
/// and it still held, once it held for [`FOCUS_HOLD`], or by one last read
/// when `timeout` is over.
fn focus_settled(wait: &AxWait, timeout: Duration, mut focused: impl FnMut() -> bool) -> bool {
    wait.until_held(timeout, FOCUS_HOLD, &mut focused) || focused()
}

/// True only when the app's focused element is readable and is another
/// element, so the edit session on `element_ptr` is known to have ended.
fn focus_moved_off(pid: i32, element_ptr: usize) -> bool {
    let element = unsafe { Ax::retain(element_ptr as AXUIElementRef) };
    let focused = focused_element_of_pid(pid);
    focused.is_some() && focused != element
}

/// How long one key press may take to show in the field.
const KEY_CONFIRM_TIMEOUT: Duration = Duration::from_millis(500);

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
fn await_value(wait: &AxWait, element: AXUIElementRef, expected: &str, cap: Duration) -> bool {
    wait.until(cap, |_| {
        (unsafe { copy_string_attr(element, "AXValue") }.as_deref() == Some(expected)).then_some(())
    })
    .is_some()
}

/// Why a value was not typed.
#[derive(Debug)]
enum Untyped {
    /// The first key never showed in the field, which still reads as it did
    /// before typing: nothing went in. A field hosted out of the app's process
    /// (an NSSavePanel's name field) never sees keys posted to the app's pid.
    NoKeyLanded,
    Refused(Refusal),
}

impl From<Refusal> for Untyped {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

const NO_KEY_LANDED: &str =
    "typed keys did not reach the field, so its value was written through AXValue alone";

/// Whether a first key that did not show left the field as it was before
/// typing, watched for one more confirmation window (`timeout`) so a late key
/// is not mistaken for none. A changed value ends the watch. An unchanged one
/// takes the whole window: nothing tells a slow app from a field that never
/// sees the key, and the late key would be added to the AXValue fallback.
fn first_key_never_landed(
    wait: &AxWait,
    timeout: Duration,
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
/// refocusing. Fails with [`Untyped::NoKeyLanded`] when the field never saw the
/// first key, and otherwise says how much went out.
fn type_over_selection(field: &Field, baseline: &str) -> Result<(), Untyped> {
    let &Field {
        element,
        pid,
        window_id,
        value,
        ..
    } = field;
    let total = value.chars().count();
    let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
    let wait = RefCell::new(AxWait::arm(pid, &[AxSignal::ValueChanged]));
    let typed = probe_and_burst(
        value,
        || keys_reach(pid, element as usize, window_id),
        |keys| {
            wait.replace(AxWait::arm(pid, &[AxSignal::ValueChanged]));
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
    let detail = match typed {
        Ok(()) => return Ok(()),
        Err(ProbeBurstError::Send(error)) => error.to_string(),
        Err(ProbeBurstError::NotReady) => {
            let why = "the field stopped holding keyboard focus before typing, so nothing was sent";
            return Err(field.no_route(why).into());
        }
        Err(ProbeBurstError::FirstKeyUnlanded) => {
            if first_key_never_landed(&wait.borrow(), KEY_CONFIRM_TIMEOUT, baseline, read) {
                return Err(Untyped::NoKeyLanded);
            }
            format!(
                "the field did not show character 1 of {total} in time, so typing stopped; it may \
                 hold part of the text"
            )
        }
        Err(ProbeBurstError::LostAfterFirst) => format!(
            "the field stopped holding keyboard focus after 1 of {total} character(s), so typing \
             stopped; it may hold part of the text"
        ),
        Err(ProbeBurstError::BurstUnconfirmed) => format!(
            "all {total} character(s) were sent, but the field did not show the whole text in \
             time; it may hold part of the text, and if it moved the focus while typing another \
             control may hold the rest"
        ),
    };
    Err(interrupted(detail, None).into())
}

/// Whether pid-routed keys would reach `element_ptr` now: it holds keyboard
/// focus and no sibling window of the app has taken it. Never refocuses.
fn keys_reach(pid: i32, element_ptr: usize, window_id: u32) -> bool {
    ax_actions::element_has_keyboard_focus(pid, element_ptr)
        && !skylight::sibling_window_focused(pid, window_id)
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
            wait: AxWait::arm(pid, &[AxSignal::FocusedElement, AxSignal::ValueChanged]),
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

/// What the end of the edit proves: the published state, and why it is not
/// proven.
type Commit = (Option<ActionCommit>, Option<String>);

fn commit_written_value(
    element: AXUIElementRef,
    (pid, window_id): (i32, u32),
    requested: &str,
    numeric: bool,
    plan: WritePlan,
) -> Commit {
    match plan {
        WritePlan::ValueOnly => (None, None),
        WritePlan::Blocked(reason) => (Some(ActionCommit::NotCommitted), Some(reason)),
        WritePlan::Unprovable(reason) => (Some(ActionCommit::Unproven), Some(reason)),
        WritePlan::Retype(_) => unreachable!("the retype route does not write AXValue"),
        WritePlan::ValueThenConfirm => {
            let focused = ax_actions::is_element_focused(pid, element as usize);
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
            let dispatched = focused && keyboard::press_key(pid, key, &[]).is_ok();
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
) -> Commit {
    let (state, why) = match survived {
        _ if !dispatched => (
            ActionCommit::NotCommitted,
            format!("{gesture} could not be sent to end the edit"),
        ),
        None => (
            ActionCommit::Unproven,
            format!("the field could not be read after {gesture}"),
        ),
        Some(false) => (
            ActionCommit::NotCommitted,
            "the value changed when the edit ended".to_owned(),
        ),
        Some(true) if typed_edit_ended => return (Some(ActionCommit::Committed), None),
        Some(true) => (
            ActionCommit::Unproven,
            format!("the field may only echo it after {gesture}, so check the app's own output"),
        ),
    };
    (Some(state), Some(why))
}

// ── Blocking implementation (runs on spawn_blocking thread) ─────────────────

/// Accessibility shows a web page's value whether or not the page took it.
fn distrust_web_echo(set: &mut Set, ax_echo_surface: bool) {
    if ax_echo_surface && set.verified == Some(true) {
        set.verified = Some(false);
        // An unproven commit says the same already.
        if set.committed.is_none() {
            set.notes.push(Note::WebEcho);
        }
    }
}

const SHOWS_VALUE: &str = "it shows the value";
const HELD_VALUE: &str = "it already had this value";

/// One element and the value it is to get.
struct Field<'a> {
    element: AXUIElementRef,
    index: usize,
    pid: i32,
    window_id: u32,
    value: &'a str,
    /// A WebKit form field, which may take the write only once focused.
    webkit: bool,
}

impl Field<'_> {
    fn no_route(&self, detail: impl Into<String>) -> Refusal {
        InputFault::NoWriteRoute {
            index: self.index,
            detail: detail.into(),
        }
        .into()
    }

    fn write(&self, plan: WritePlan) -> Result<Set, Refusal> {
        let element = self.element;
        let name = ElementName {
            role: unsafe { copy_string_attr(element, "AXRole") }.unwrap_or_default(),
            label: raise::label(element),
        };
        let set = if name.role == "AXPopUpButton" {
            select_popup_option(element, self.index, self.pid, self.window_id, self.value)
        } else if let WritePlan::Retype(end) = plan {
            match self.retype(end) {
                // Nothing was typed: write AXValue as for any other field.
                Err(Untyped::NoKeyLanded) => {
                    self.write_ax_value(WritePlan::Unprovable(NO_KEY_LANDED.to_owned()))
                }
                Err(Untyped::Refused(refusal)) => Err(refusal),
                Ok(set) => Ok(set),
            }
        } else {
            self.write_ax_value(plan)
        }?;
        Ok(Set {
            element: Some(name),
            ..set
        })
    }

    fn write_ax_value(&self, plan: WritePlan) -> Result<Set, Refusal> {
        let &Field {
            element,
            pid,
            window_id,
            value,
            webkit,
            ..
        } = self;
        // Read the value before writing so an unchanged field can be reported as
        // idempotent rather than silently indistinguishable from a fresh write.
        let read = || unsafe {
            crate::ax::enablement::flush_pending_web_updates_for_element(pid, element);
            copy_string_attr(element, "AXValue")
        };
        let before = read();
        let wait = AxWait::arm(pid, &[AxSignal::ValueChanged]);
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
            // Both direct writes failed for a numeric target: fall back to
            // stepping the control via AXIncrement / AXDecrement actions.
            if !numeric_target.is_some_and(|target| step_to_value(element, target)) {
                return Err(self.no_route(format!("the AXValue write failed with error {err}")));
            }
            let (_, verified, _) = read_back();
            return Ok(Set {
                by: Some("AXIncrement/AXDecrement"),
                verified,
                seen: SHOWS_VALUE,
                ..Set::default()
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
            let started = Instant::now();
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
        let focused_retry = webkit
            && !secure
            && write_not_applied(seen.1, seen.2)
            && unsafe {
                set_bool_attr_true(element, "AXFocused") == kAXErrorSuccess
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
        let (committed, doubt) =
            commit_written_value(element, (pid, window_id), value, numeric, plan);
        let mut notes = Vec::new();
        if blank_terminal {
            notes.push(Note::Terminal);
        } else if verified == Some(false) && !secure {
            notes.extend(after.map(Note::ReadsBack));
        }
        notes.extend(doubt.map(|why| Note::NotCommitted { why }));
        // An AX write bypasses NSTextView's edit model, so a document is
        // not marked edited and would never save the new text (DS-07).
        let document = if changed == Some(true) {
            unsafe { document_edit::ensure_marked_after_ax_write(pid, element, true) }
        } else {
            DocumentEdited::NotADocument
        };
        notes.extend(document.note());
        Ok(Set {
            by: Some("AXValue"),
            verified,
            seen: if changed == Some(false) {
                HELD_VALUE
            } else {
                SHOWS_VALUE
            },
            not_applied: !secure && write_not_applied(verified, changed),
            committed,
            notes,
            ..Set::default()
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
const REREAD_SETTLE: Duration = Duration::from_millis(300);

/// Whether the read-back `waited` after a write that had not moved the value
/// is final. The requested value is at once. Any other change may be a step
/// on the way there, so it counts after 100 ms; an unchanged value counts as
/// not applied after [`REREAD_SETTLE`].
fn reread_settled(verified: Option<bool>, changed: Option<bool>, waited: Duration) -> bool {
    let limit = if write_not_applied(verified, changed) {
        REREAD_SETTLE
    } else {
        Duration::from_millis(100)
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
fn not_applied(index: usize, vcl: bool) -> Refusal {
    let route = if vcl {
        WriteRoute::LibreOffice
    } else {
        WriteRoute::Accessibility
    };
    InputFault::NotApplied {
        index,
        seen: None,
        route,
    }
    .into()
}

impl Field<'_> {
    /// Type the value over the old text, then end the edit with `end`.
    fn retype(&self, end: &'static str) -> Result<Set, Untyped> {
        let &Field {
            element,
            pid,
            window_id,
            value,
            ..
        } = self;
        let element_ptr = element as usize;
        let read = || unsafe { copy_string_attr(element, "AXValue") };
        let Some(before) = read() else {
            let why = "its text could not be read, so typing could add to it";
            return Err(self.no_route(why).into());
        };
        if !take_keyboard_focus(pid, element_ptr) {
            let why = "it did not take keyboard focus, so typed keys may not reach it";
            return Err(self.no_route(why).into());
        }
        let existing = before.encode_utf16().count();
        if existing > 0 && !select_all_text(element, existing) {
            let why =
                "its old text could be neither selected nor cleared, so typing would add to it";
            return Err(self.no_route(why).into());
        }
        // Typing over the selection, the first key's read-back differs from the
        // state before it except when the old text already reads as the first
        // typed character (old "a", new "ab"): then a key still queued in the
        // app would pass as handled. Only that case, and an empty new value,
        // delete the old text first; a formatter may reject an empty
        // intermediate value.
        let Some(current) = read() else {
            let why = "its text could not be read after it was selected; nothing was typed";
            return Err(self.no_route(why).into());
        };
        let mut baseline = current.as_str();
        if needs_clear_first(&current, value) {
            if !keys_reach(pid, element_ptr, window_id) {
                let why = "it lost keyboard focus before its text was deleted; nothing was sent";
                return Err(self.no_route(why).into());
            }
            let wait = AxWait::arm(pid, &[AxSignal::ValueChanged]);
            keyboard::press_key(pid, "delete", &[]).map_err(|error| interrupted(error, None))?;
            if !await_value(&wait, element, "", KEY_CONFIRM_TIMEOUT) {
                let why = "its old text did not clear after Delete, so nothing was typed";
                return Err(interrupted(why, None).into());
            }
            baseline = "";
        }
        if !value.is_empty() {
            type_over_selection(self, baseline)?;
        }

        // A field that auto-advanced or lost focus while typing would pass the
        // end key to another control, so the key goes only to this field.
        let holds_focus = keys_reach(pid, element_ptr, window_id);
        let edit = EditEnd::watch(pid, holds_focus);
        let dispatched = holds_focus && keyboard::press_key(pid, end, &[]).is_ok();
        let survived = settled_value_survived(&edit, pid, element, value, false, dispatched);
        let edit_ended = dispatched && focus_moved_off(pid, element_ptr);
        let (committed, doubt) = judge_commit(dispatched, survived, edit_ended, end);
        let after = read();
        let (verified, _) = classify_write(Some(&before), after.as_deref(), value, false);
        let mut notes = Vec::new();
        if verified == Some(false) {
            notes.extend(after.map(Note::ReadsBack));
        }
        notes.extend(doubt.map(|why| Note::NotCommitted { why }));
        Ok(Set {
            verified,
            seen: SHOWS_VALUE,
            committed,
            typed: Some(value.chars().count() as u32),
            notes,
            ..Set::default()
        })
    }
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
    use super::*;
    use crate::os::testing::Published;
    use cua_driver_contract::{ActionCommit, ActionEffect};

    #[test]
    fn a_listed_file_name_is_a_file_name_cell() {
        let url = Some("file:///Users/me/lab/charlie.bin");
        assert!(is_file_name_cell(Some("charlie.bin"), url, Some(false)));
        assert!(is_file_name_cell(Some("charlie.bin"), url, None));
    }

    #[test]
    fn a_finder_rename_reports_what_the_disk_shows() {
        let rename = |renamed| {
            let path = std::path::Path::new("/tmp/a.txt");
            finder_rename_result(7, 42, path, "b.txt", renamed)
        };
        let sent = rename(Ok("/tmp/b.txt".into())).unwrap();
        assert!(sent.record.validate().is_ok());
        assert_eq!(sent.record.effect, ActionEffect::Confirmed);

        for (cause, code, effect) in [
            ("automation_denied", "file_name_needs_rename", "refused"),
            (
                "automation_consent_required",
                "automation_consent_required",
                "refused",
            ),
            (
                "automation_timeout",
                "file_name_needs_rename",
                "indeterminate",
            ),
            (
                "rename_unconfirmed",
                "file_name_needs_rename",
                "indeterminate",
            ),
        ] {
            let refused = rename(Err(crate::apple_events::ScriptRefusal {
                code: cause,
                reason: "why".into(),
            }))
            .unwrap_err();
            let fields = refused.fields();
            assert_eq!(fields["code"], code);
            assert_eq!(fields["effect"], effect);
            assert_eq!(fields["reason"], "why");
            assert_eq!(fields["cause"], cause);
            assert_eq!(
                (&fields["pid"], &fields["window_id"]),
                (&7.into(), &42.into())
            );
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
        let refusal = not_applied(4, true);
        let data = refusal.fields();
        assert_eq!(data["code"], "write_not_applied");
        assert_eq!(data["effect"], "not_applied");
    }

    #[test]
    fn a_reread_ends_early_only_on_the_requested_value() {
        let ms = Duration::from_millis;
        let settled = |after: Option<&str>, waited| {
            let (verified, changed) = classify_write(Some("old"), after, "new", false);
            reread_settled(verified, changed, waited)
        };
        assert!(settled(Some("new"), ms(20)));
        assert!(!settled(Some("ne"), ms(80)));
        assert!(settled(Some("ne"), ms(100)));
        assert!(!settled(Some("old"), ms(280)));
        assert!(settled(Some("old"), ms(300)));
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
        let (committed, why) = commit_written_value(
            std::ptr::null_mut(),
            (0, 0),
            "value",
            false,
            WritePlan::ValueOnly,
        );
        assert_eq!(committed, None, "a slider write has nothing to commit");
        assert_eq!(why, None);
    }

    #[test]
    fn a_text_area_write_is_reported_as_uncommitted() {
        let plan = write_plan("AXTextArea", "", &[], "name.txt");
        assert!(matches!(plan, WritePlan::Blocked(_)), "{plan:?}");
        let (committed, why) =
            commit_written_value(std::ptr::null_mut(), (0, 0), "value", false, plan);
        assert_eq!(committed, Some(ActionCommit::NotCommitted));
        assert!(why.is_some_and(|why| why.contains("AXTextArea")));
    }

    #[test]
    fn only_a_native_app_field_gets_keystroke_plans() {
        use text::WebAreaClassification as Area;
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
        let (committed, why) = commit_written_value(
            std::ptr::null_mut(),
            (0, 0),
            "value",
            false,
            WritePlan::Unprovable("the page echoes the write".to_owned()),
        );
        assert_eq!(committed, Some(ActionCommit::Unproven));
        assert_eq!(why.as_deref(), Some("the page echoes the write"));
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
        let (committed, why) = judge_commit(true, Some(true), false, "AXConfirm");
        assert_eq!(committed, Some(ActionCommit::Unproven));
        assert!(why.is_some_and(|why| why.contains("after AXConfirm")));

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
    fn a_web_echo_is_never_verified_and_a_native_read_back_is() {
        for (web, verified, notes) in [(true, false, vec![Note::WebEcho]), (false, true, vec![])] {
            let mut set = Set {
                verified: Some(true),
                ..Set::default()
            };
            distrust_web_echo(&mut set, web);
            assert_eq!(set.verified, Some(verified));
            assert_eq!(set.notes, notes);
        }
    }

    #[test]
    fn a_raise_put_back_during_the_call_is_reported() {
        let note = |raises, activations| {
            let before = Undone {
                raises: 4,
                activations: 2,
            };
            let after = Undone {
                raises,
                activations,
            };
            match put_back(before, after) {
                Some(Note::PutBack { raised, activated }) => (raised, activated),
                _ => (false, false),
            }
        };
        assert_eq!(note(4, 2), (false, false));
        assert_eq!(note(5, 2), (true, false));
        assert_eq!(note(4, 3), (false, true));
        assert_eq!(note(5, 3), (true, true));
    }
}
