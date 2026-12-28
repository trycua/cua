// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Write an element's value, always in the background. A popup's option is chosen by its title; a
//! native single-line field is typed over, since an `AXValue` write starts no editing session and a
//! bound control keeps its own value; everything else gets `AXValue`.

use super::{
    calc_cell::{self, CalcTarget},
    cursor::position_element_cursor,
    gate::admit_background,
    guarded::run_guarded,
    key_scope::{key_scope_or_refusal, window_keyboard_action},
    menu::raise,
    native::Native,
    popup::select_popup_option,
    refuse::{bad_argument, refuse_if_disabled, script_refused},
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
    events::{AxNotices, AxSignal, AxWait},
    input::{
        ax_actions, keyboard,
        pointer_toolkit::{self, PointerReadingToolkit},
        skylight::{self, WindowKeyScope},
    },
    key_focus_guard::KEY_FOCUS,
    windows::OnScreenWindows,
};
use cua_driver_contract::ActionCommit;
use cua_driver_core::os::{act, Sent};
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EscalationKind, EvidenceKind},
    background_input::BackgroundAction,
    desktop_state::{spawn_blocking, DesktopMode, Undone},
    os::{
        notes, Aimed, Committed, DeliveryOutcome, Held, Input, Refusal, RefusalCode, Signal,
        Written,
    },
};
use std::{
    path::{Path, PathBuf},
    time::{Duration, Instant},
};

/// The element, and how its value gets there.
pub(crate) struct ValueAim {
    field: Field,
    route: Route,
}

enum Route {
    /// The element names a file: the path when Finder lists it.
    FileName(Option<PathBuf>),
    Calc(CalcTarget),
    Popup,
    Write(WritePlan),
}

type Act = Aimed<Native, String, ValueAim>;

impl Native {
    pub(super) async fn send_value(&self, input: Input<Self, String>) -> Sent {
        if input.desktop {
            return self.value_screen(input).await;
        }
        let mut act = Aimed::prepare(self, input, Self::value_aim, Self::value_show).await?;
        let written = self.control_set_value(&mut act).await?;
        let sent = match written {
            Written::Done(sent) => sent,
            Written::Accepted(sent) => {
                let os = self.clone();
                let read = cua_driver_core::desktop_state::spawn_blocking(move || {
                    act::confirm_write(
                        sent,
                        &act.input.action,
                        || os.control_read_value(&act),
                        os.watch_value(&act),
                    )
                });
                read.await.map_err(Refusal::task)?
            }
            Written::NeedsTyping => {
                if let Some(front) = act.front(self, Self::value_front) {
                    return act::held(self, front, move |os, guard| {
                        os.retype(&Held::Front(guard), &act)
                    })
                    .await;
                }
                let os = self.clone();
                return self
                    .hold_keys(act, move |keys, act| os.retype(&Held::Behind(keys), act))
                    .await;
            }
        };
        Ok(sent)
    }
    fn retype(
        &self,
        held: &Held<'_, super::foreground::Guard, Option<WindowKeyScope>>,
        act: &Act,
    ) -> Sent {
        self.control_focus(held, act)?;
        let mode = match held {
            Held::Front(_) => ActualDelivery::Foreground,
            Held::Behind(_) => ActualDelivery::Background,
        };
        act::Edit {
            read: &|| self.control_read_value(act),
            watch: &|| self.watch_value(act),
            ready: &|| self.keys_reach(act),
            select: &|| self.select_value(held, act),
            send: &|text| self.send_text_chunk(held, act, text),
            delete: &|| self.delete_selection(held, act),
            commit: &|| self.commit_value(held, act),
        }
        .retype(&act.input.action, self.typed_by(held), mode, || {
            self.without_keys(act)
        })
    }

    async fn value_screen(&self, _input: Input<Self, String>) -> Result<DeliveryOutcome, Refusal> {
        Err(needs_element())
    }

    async fn value_aim(&self, input: &Input<Self, String>) -> Result<ValueAim, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (index, window, element) = self.target(input)?;
        let (Some(index), Some(window), Some(element)) = (index, window, element) else {
            return Err(needs_element());
        };
        let pid = input.pid as i32;
        // The snapshot lists the element, which is no proof that it still
        // belongs to this exact window.
        let foreground = DesktopMode::foreground();
        if !foreground {
            let action = BackgroundAction::AxSemantic;
            admit_background(pid, window, Some(element.as_ptr()), action).await?;
        }
        refuse_if_disabled((pid, window), &element, "set_value", foreground).await?;
        let value = input.action.clone();
        let read = move || unsafe {
            let ax = element.as_ptr() as AXUIElementRef;
            let role = copy_string_attr(ax, "AXRole").unwrap_or_default();
            let area = text::classify_target_web_area(pid, Some(element.as_ptr()), Some(window));
            let web = text::web_readback_is_untrusted(area);
            let route = if let Some(path) = file_name(pid, ax) {
                Route::FileName(path)
            } else if let Some(target) = calc_cell::target_of(pid, ax) {
                Route::Calc(target)
            } else if role == "AXPopUpButton" {
                Route::Popup
            } else {
                let subrole = copy_string_attr(ax, "AXSubrole").unwrap_or_default();
                let plan = write_plan(&role, &subrole, &copy_action_names(ax), &value);
                Route::Write(without_stray_keys(plan, text::is_browser_pid(pid), area))
            };
            ValueAim {
                field: Field {
                    index,
                    pid,
                    window,
                    label: raise::label(ax),
                    role,
                    web,
                    webkit: web && !text::is_chromium_embedder(pid),
                    element,
                },
                route,
            }
        };
        spawn_blocking(read).await.map_err(Refusal::task)
    }

    async fn value_show(&self, Aimed { input, aim }: &Act) {
        let Field {
            window, element, ..
        } = &aim.field;
        position_element_cursor(&self.state, &input.call, *window, element).await;
    }

    /// A value never needs the front.
    fn value_front(&self, _act: &Act) -> Option<super::foreground::Front> {
        None
    }
}

fn needs_element() -> Refusal {
    bad_argument("set_value needs an element of a window")
}

impl Native {
    async fn control_set_value(&self, Aimed { input, aim }: &mut Act) -> Result<Written, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let (field, value) = (aim.field.clone(), input.action.clone());
        let pid = field.pid;
        let sent = match &aim.route {
            Route::FileName(Some(path)) => {
                let path = path.clone();
                let rename = spawn_blocking(move || {
                    let renamed = crate::apple_events::finder_rename(&path, &value);
                    finder_rename_result(&path, &value, renamed)
                });
                rename.await.map_err(Refusal::task)?
            }
            Route::FileName(None) => Err(names_a_file("writing it does not rename the file")),
            Route::Calc(target) => {
                if !DesktopMode::foreground() {
                    let action = window_keyboard_action(BackgroundAction::GenericKey);
                    admit_background(pid, field.window, None, action).await?;
                }
                let target = target.clone();
                guarded_write(pid, move || {
                    let _scope = key_scope_or_refusal(pid, field.window)?;
                    calc_cell::set(pid, field.ax(), target, &value)
                })
                .await
            }
            Route::Popup => guarded_write(pid, move || select_popup_option(&field, &value)).await,
            Route::Write(plan) => {
                let plan = field.admitted(plan).await?;
                if matches!(plan, WritePlan::Retype { .. }) {
                    return Ok(Written::NeedsTyping);
                }
                guarded_write(pid, move || {
                    let _scope = match plan {
                        WritePlan::ValueThenKey(_) => key_scope_or_refusal(pid, field.window)?,
                        _ => None,
                    };
                    field.write(&value, plan)
                })
                .await
            }
        };
        let named = |sent: DeliveryOutcome| sent.on(&*aim.field.role, &*aim.field.label);
        sent.map(named).map(Written::Done)
    }

    /// The exact window as its app's key window.

    async fn hold_keys<J>(&self, act: Act, job: J) -> Result<DeliveryOutcome, Refusal>
    where
        J: FnOnce(&Option<WindowKeyScope>, &Act) -> Result<DeliveryOutcome, Refusal>
            + Send
            + 'static,
    {
        guarded_write(act.aim.field.pid, move || {
            let field = &act.aim.field;
            let scope = key_scope_or_refusal(field.pid, field.window)?;
            Ok(job(&scope, &act)?.on(&*field.role, &*field.label))
        })
        .await
    }

    fn typed_by(
        &self,
        _held: &Held<'_, super::foreground::Guard, Option<WindowKeyScope>>,
    ) -> ActionTransport {
        ActionTransport::MacosCgEventPid
    }

    fn control_focus(
        &self,
        _held: &Held<'_, super::foreground::Guard, Option<WindowKeyScope>>,
        act: &Act,
    ) -> Result<(), Refusal> {
        if act.aim.field.take_keyboard_focus() {
            Ok(())
        } else {
            Err(no_route("the field did not take the keyboard focus"))
        }
    }

    fn control_read_value(&self, act: &Act) -> Option<String> {
        act.aim.field.read()
    }

    fn watch_value(&self, act: &Act) -> Signal {
        let mut signal = AxNotices::arm(act.aim.field.pid, &[AxSignal::ValueChanged]);
        Box::new(move |limit| signal.wait(limit))
    }

    fn select_value(
        &self,
        _held: &Held<'_, super::foreground::Guard, Option<WindowKeyScope>>,
        act: &Act,
    ) -> Result<(), Refusal> {
        let field = &act.aim.field;
        let Some(old) = field.read() else {
            return Err(no_route(
                "its text could not be read, so typing could add to it",
            ));
        };
        let utf16_length = old.encode_utf16().count() as isize;
        let element = field.ax();
        let selected = unsafe {
            set_range_attr(element, "AXSelectedTextRange", 0, utf16_length) == kAXErrorSuccess
                || (set_string_attr(element, "AXValue", "") == kAXErrorSuccess
                    && field.read().as_deref() == Some(""))
        };
        if selected {
            Ok(())
        } else {
            Err(no_route(
                "its old text could be neither selected nor cleared",
            ))
        }
    }

    fn keys_reach(&self, act: &Act) -> bool {
        act.aim.field.keys_reach()
    }

    fn send_text_chunk(
        &self,
        _held: &Held<'_, super::foreground::Guard, Option<WindowKeyScope>>,
        act: &Act,
        text: &str,
    ) -> Result<(), Refusal> {
        let &Field { pid, window, .. } = &act.aim.field;
        let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
        post_unicode_keys(pid, Some(window), &bundle_id, false, text, 0, || true)?;
        Ok(())
    }

    fn delete_selection(
        &self,
        _held: &Held<'_, super::foreground::Guard, Option<WindowKeyScope>>,
        act: &Act,
    ) -> Result<(), Refusal> {
        Ok(keyboard::press_key(act.aim.field.pid, "delete", &[])?)
    }

    /// A field that moved the focus on while typing would pass the end key to
    /// another control, so the key goes only to this field.
    fn commit_value(
        &self,
        _held: &Held<'_, super::foreground::Guard, Option<WindowKeyScope>>,
        Aimed { input, aim }: &Act,
    ) -> Result<Committed, Refusal> {
        let field = &aim.field;
        Ok(field.end_edit("tab", field.keys_reach(), &input.action, false, true))
    }

    /// A field hosted out of the app's process (a save panel's name field)
    /// never sees keys posted to the app.
    fn without_keys(&self, act: &Act) -> Option<Result<DeliveryOutcome, Refusal>> {
        let why = "typed keys did not reach the field, so its value was written without them";
        let plan = WritePlan::Alone(ActionCommit::Unproven, why);
        Some(act.aim.field.write(&act.input.action, plan))
    }
}

/// Writes on popups and sliders can make a Chromium app activate itself, so
/// they run guarded.
async fn guarded_write(
    pid: i32,
    write: impl FnOnce() -> Result<DeliveryOutcome, Refusal> + Send + 'static,
) -> Result<DeliveryOutcome, Refusal> {
    let before = KEY_FOCUS.undone();
    let mut windows = OnScreenWindows::default();
    let prior = KEY_FOCUS.prior();
    let job = move || Ok(write()?);
    let (sent, changes) = run_guarded(Some(pid), prior, "set_value", &mut windows, job).await;
    Ok(changes.after(sent?.noted(put_back(before, KEY_FOCUS.undone()))))
}

/// The counters are daemon-wide, so another action finishing at the same
/// moment can be counted too.
fn put_back(before: Undone, after: Undone) -> Option<&'static str> {
    (after.raises > before.raises || after.activations > before.activations).then_some(
        "The app came forward during the write, and the user's window was put back in front.",
    )
}

/// The value was not written, and no key was sent.
pub(super) fn no_route(why: impl Into<std::borrow::Cow<'static, str>>) -> Refusal {
    Refusal::new(RefusalCode::SetValueUnavailable, why)
}

// ── File names ───────────────────────────────────────────────────────────────

/// Whether `element` shows a file's name, and its path when Finder lists it. A write there reads
/// back but renames nothing, so Finder's scripting interface does it.
unsafe fn file_name(pid: i32, element: AXUIElementRef) -> Option<Option<PathBuf>> {
    let read = |name| unsafe { copy_string_attr(element, name) };
    let focused = copy_bool_attr(element, "AXFocused");
    let finder = || crate::apps::bundle_id_for_pid(pid).as_deref() == Some("com.apple.finder");
    if read("AXRole").as_deref() != Some("AXTextField") {
        return None;
    }
    let url = copy_url_attr(element);
    if is_file_name_cell(read("AXFilename").as_deref(), url.as_deref(), focused) {
        let path = url
            .as_deref()
            .and_then(crate::apple_events::file_url_to_path);
        return Some(path.filter(|_| finder()));
    }
    // The Get Info field names no file through AXFilename or AXURL.
    let get_info = read("AXIdentifier").as_deref() == Some("Name") && focused != Some(true);
    (get_info && finder()).then_some(None)
}

/// A file's name in a list. Finder's rename editor is focused, so it stays writable.
fn is_file_name_cell(filename: Option<&str>, url: Option<&str>, focused: Option<bool>) -> bool {
    filename.is_some_and(|name| !name.is_empty())
        && url.is_some_and(|url| url.starts_with("file://"))
        && focused != Some(true)
}

fn names_a_file(why: impl std::fmt::Display) -> Refusal {
    no_route(format!("it shows a file's name: {why}")).reason("file_name_needs_rename")
}

fn finder_rename_result(
    path: &Path,
    new_name: &str,
    renamed: Result<PathBuf, crate::apple_events::ScriptRefusal>,
) -> Result<DeliveryOutcome, Refusal> {
    let refused = match renamed {
        Ok(_) => {
            let sent =
                DeliveryOutcome::sent(ActionTransport::MacosAppleEvent, ActualDelivery::Background);
            let detail = format!("the folder on disk lists \"{new_name}\" and not the old name");
            return Ok(sent
                .by("Finder's scripting interface")
                .verified(EvidenceKind::ValueReadback, detail));
        }
        Err(refused) => refused,
    };
    let old = path.file_name().unwrap_or_default().to_string_lossy();
    let detail = format!("renaming \"{old}\" through Finder: {}", refused.reason);
    Err(match refused.code {
        "automation_consent_required" | "automation_timeout" | "rename_unconfirmed" => {
            script_refused(refused.code, detail)
        }
        _ => names_a_file(detail),
    })
}

// ── The write ────────────────────────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WritePlan {
    ValueOnly,
    ValueThenConfirm,
    ValueThenKey(&'static str),
    /// Typed over the old text. `confirms`: the field also takes `AXConfirm`.
    Retype {
        confirms: bool,
    },
    /// `AXValue` alone, and why that ends no edit.
    Alone(ActionCommit, &'static str),
}

/// Only a native app's own field (AppKit, SwiftUI's AppKit-backed fields
/// included) is retyped or sent an end-of-edit key.
fn without_stray_keys(plan: WritePlan, browser: bool, area: WebAreaClassification) -> WritePlan {
    let unproven = |why| WritePlan::Alone(ActionCommit::Unproven, why);
    let keys = matches!(plan, WritePlan::ValueThenKey(_) | WritePlan::Retype { .. });
    if text::web_readback_is_untrusted(area) {
        unproven("a page can show a value that it did not take")
    } else if browser && keys {
        // The address bar sits outside the web area. Keys there open the
        // suggestion list, which Tab or Return can accept.
        unproven("a browser's own field gets no key, which could accept a suggestion")
    } else if keys && area != WebAreaClassification::NonWebContent {
        unproven("the field may be part of a page, so it got no key to end the edit")
    } else {
        plan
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

fn write_plan(role: &str, subrole: &str, advertised: &[String], value: &str) -> WritePlan {
    if role == "AXSecureTextField" || subrole == "AXSecureTextField" {
        return WritePlan::ValueOnly;
    }
    let confirms = advertised.iter().any(|action| action == "AXConfirm");
    let typeable = !value.chars().any(char::is_control);
    match role {
        "AXTextArea" => WritePlan::Alone(
            ActionCommit::NotCommitted,
            "nothing ends an edit in a multi-line field",
        ),
        _ if is_binding_target_role(role, subrole) && typeable => WritePlan::Retype { confirms },
        "AXTextField" | "AXSearchField" | "AXComboBox" | "AXDateField" | "AXTimeField" => {
            if confirms {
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

/// One element of a window whose value is set.
#[derive(Clone)]
pub(super) struct Field {
    element: RetainedElement,
    pub(super) index: usize,
    pub(super) pid: i32,
    pub(super) window: u32,
    role: String,
    pub(super) label: String,
    /// Accessibility shows a page's value whether or not the page took it.
    web: bool,
    /// A WebKit form field, which may take the write only once focused.
    webkit: bool,
}

/// The end of an edit session, watched from before the gesture that ends it.
struct EditEnd {
    wait: AxWait<'static>,
    /// The field held keyboard focus, so focus leaving it ends the edit.
    held_focus: bool,
}

impl EditEnd {
    fn watch(pid: i32, held_focus: bool) -> Self {
        let signals = &[AxSignal::FocusedElement, AxSignal::ValueChanged];
        Self {
            wait: AxWait::arm(pid, signals),
            held_focus,
        }
    }

    /// Whether the field still holds the value once focus moved off it; `None` when it can't be
    /// read. An edit not seen to end is read last, after [`COMMIT_SETTLE`].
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

/// What the end of the edit proves.
fn judge_commit(
    dispatched: bool,
    survived: Option<bool>,
    typed_edit_ended: bool,
    gesture: &str,
) -> Committed {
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
        Some(true) if typed_edit_ended => {
            return Committed {
                state: Some(ActionCommit::Committed),
                why: None,
            }
        }
        Some(true) => (
            ActionCommit::Unproven,
            format!("the field may only echo it after {gesture}"),
        ),
    };
    Committed {
        state: Some(state),
        why: Some(why),
    }
}

/// Whether the field has the focus, once that held.
fn focus_settled(wait: &AxWait, timeout: Duration, mut focused: impl FnMut() -> bool) -> bool {
    wait.until_held(timeout, FOCUS_HOLD, &mut focused) || focused()
}

impl Field {
    pub(super) fn ax(&self) -> AXUIElementRef {
        self.element.as_ptr() as AXUIElementRef
    }

    fn read(&self) -> Option<String> {
        unsafe { copy_string_attr(self.ax(), "AXValue") }
    }

    /// `sent`, confirmed by what the control shows. A page's value proves
    /// nothing.
    pub(super) fn shown(&self, sent: DeliveryOutcome, detail: &str) -> DeliveryOutcome {
        if self.web {
            sent.note(text::PAGE_MAY_NOT_KNOW)
        } else {
            sent.verified(EvidenceKind::AccessibilityReadback, detail)
        }
    }

    /// The write `plan` comes down to when the gate lets no key through.
    async fn admitted(&self, plan: &WritePlan) -> Result<WritePlan, Refusal> {
        let keys = matches!(plan, WritePlan::ValueThenKey(_) | WritePlan::Retype { .. });
        if !keys || DesktopMode::foreground() {
            return Ok(*plan);
        }
        let element = Some(self.element.as_ptr());
        let gate = |action| admit_background(self.pid, self.window, element, action);
        let keys = gate(window_keyboard_action(BackgroundAction::GenericKey)).await;
        match (keys, plan) {
            (Ok(()), _) => Ok(*plan),
            (Err(_), WritePlan::Retype { confirms: true }) => {
                // An AX action is gated as its own route: a refusal that holds
                // for both (target lost, screen locked) stands.
                gate(BackgroundAction::AxSemantic).await?;
                Ok(WritePlan::ValueThenConfirm)
            }
            (Err(refusal), _) => Err(refusal),
        }
    }

    /// Focus the field and confirm it, re-applying once over AppKit's remembered first responder.
    fn take_keyboard_focus(&self) -> bool {
        let element = self.element.as_ptr();
        let focused = || ax_actions::is_element_focused(self.pid, element);
        focused()
            || (0..2).any(|_| {
                let wait = AxWait::arm(self.pid, &[AxSignal::FocusedElement]);
                let _ = ax_actions::focus_element(element);
                focus_settled(&wait, FOCUS_SETTLE, focused)
            })
    }

    /// Whether pid-routed keys would reach the field now: it holds keyboard
    /// focus and no sibling window of the app has taken it. Never refocuses.
    fn keys_reach(&self) -> bool {
        ax_actions::element_has_keyboard_focus(self.pid, self.element.as_ptr())
            && !skylight::sibling_window_focused(self.pid, self.window)
    }

    /// True only when the app's focused element is readable and is another
    /// one, so the edit session here is known to have ended.
    fn focus_moved_off(&self) -> bool {
        let element = unsafe { Ax::retain(self.ax()) };
        let focused = focused_element_of_pid(self.pid);
        focused.is_some() && focused != element
    }

    /// End the edit with `gesture` and judge what the field shows afterwards. Only a `typed` edit
    /// is known to be the app's own.
    fn end_edit(
        &self,
        gesture: &str,
        held_focus: bool,
        requested: &str,
        numeric: bool,
        typed: bool,
    ) -> Committed {
        let end = EditEnd::watch(self.pid, held_focus);
        let dispatched = if gesture == "AXConfirm" {
            unsafe { perform_action(self.ax(), gesture) == kAXErrorSuccess }
        } else {
            held_focus && keyboard::press_key(self.pid, gesture, &[]).is_ok()
        };
        let survived = if dispatched {
            let holds = || Some(value_equal(&self.read()?, requested, numeric));
            end.value_survived(|| self.focus_moved_off(), holds)
        } else {
            Some(false)
        };
        let ended = typed && dispatched && self.focus_moved_off();
        judge_commit(dispatched, survived, ended, gesture)
    }

    fn commit(&self, requested: &str, numeric: bool, plan: WritePlan) -> Committed {
        let (gesture, held_focus) = match plan {
            WritePlan::ValueOnly | WritePlan::Retype { .. } => return Committed::default(),
            WritePlan::Alone(state, why) => {
                return Committed {
                    state: Some(state),
                    why: Some(why.to_owned()),
                }
            }
            WritePlan::ValueThenConfirm => {
                let focused = ax_actions::is_element_focused(self.pid, self.element.as_ptr());
                ("AXConfirm", focused)
            }
            WritePlan::ValueThenKey(key) => (key, self.take_keyboard_focus() && self.keys_reach()),
        };
        self.end_edit(gesture, held_focus, requested, numeric, false)
    }

    fn write(&self, value: &str, plan: WritePlan) -> Result<DeliveryOutcome, Refusal> {
        let (element, pid) = (self.ax(), self.pid);
        let sent = |by| {
            DeliveryOutcome::sent(ActionTransport::MacosAxValue, ActualDelivery::Background).by(by)
        };
        let read = || {
            unsafe {
                crate::ax::enablement::flush_pending_web_updates_for_element(pid, element);
            }
            self.read()
        };
        // Read first, so that an unchanged field is told apart from a write.
        let before = read();
        let wait = AxWait::arm(pid, &[AxSignal::ValueChanged]);
        // Numeric controls reject a string with -25201, and a Chromium input empties itself on a
        // number.
        let holds_number = || unsafe { copy_bool_attr(element, "AXValue") }.is_some();
        let number = value.trim().parse::<f64>().ok();
        let number = number.filter(|_| holds_number());
        let numeric = number.is_some();
        let read_back = || {
            let after = read();
            let (verified, changed) =
                classify_write(before.as_deref(), after.as_deref(), value, numeric);
            (after, verified, changed)
        };
        let written = number
            .is_some_and(|n| unsafe { set_number_attr(element, "AXValue", n) } == kAXErrorSuccess);
        let error = if written {
            kAXErrorSuccess
        } else {
            unsafe { set_string_attr(element, "AXValue", value) }
        };
        if error != kAXErrorSuccess {
            // SwiftUI's AXSlider rejects every AXValue write with -25200, yet
            // shows one and takes increment and decrement actions.
            if !number.is_some_and(|target| step_to_value(element, target)) {
                return Err(no_route(format!("the write failed with AX error {error}")));
            }
            let sent = sent("AXIncrement/AXDecrement");
            return Ok(match read_back().1 {
                Some(true) => self.shown(sent, SHOWS_VALUE),
                _ => sent,
            });
        }
        // A secure text field reads back empty or masked, so its read-back
        // proves nothing either way.
        let subrole = unsafe { copy_string_attr(element, "AXSubrole") };
        let secure = subrole.as_deref() == Some("AXSecureTextField");
        // Some apps apply the write a moment later.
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
        // WebKit fields ignore an AXValue write without the page's focus, which moves inside the
        // app only.
        let focused_retry = self.webkit
            && !secure
            && write_not_applied(seen.1, seen.2)
            && unsafe {
                set_bool_attr_true(element, "AXFocused") == kAXErrorSuccess
                    && set_string_attr(element, "AXValue", value) == kAXErrorSuccess
            };
        if focused_retry {
            seen = settle(seen);
        }
        let (after, mut verified, mut changed) = seen;
        // kitty exposes no text while it is not focused, yet commits the
        // write to its pty. Terminal.app and iTerm2 drop such writes.
        let bundle_id = crate::apps::bundle_id_for_pid(pid).unwrap_or_default();
        let blank_terminal =
            blank_ax_value_terminal(&bundle_id, before.as_deref(), after.as_deref());
        if blank_terminal {
            (verified, changed) = (None, None);
        }
        let Committed { state, why } = self.commit(value, numeric, plan);
        if !secure && !self.web && write_not_applied(verified, changed) {
            return Err(not_applied(
                pointer_toolkit::detect(pid) == Some(PointerReadingToolkit::Vcl),
            ));
        }
        // An AX write bypasses NSTextView's edit model, so a document is not
        // marked edited and would never save the new text (DS-07).
        let document = if changed == Some(true) {
            unsafe { document_edit::ensure_marked_after_ax_write(pid, element, true) }
        } else {
            DocumentEdited::NotADocument
        };
        let differs = after.filter(|_| verified == Some(false) && !secure);
        let mut sent = sent("AXValue")
            .noted(blank_terminal.then_some(notes::TERMINAL))
            .noted(differs.map(|after| notes::reads_back(&after)))
            .noted(why.as_deref().map(notes::not_committed))
            .noted(document.note());
        sent.record.committed = state;
        if self.web {
            sent = sent.escalate(
                EscalationKind::RetryWithPixelTarget,
                "use the browser tools for a tab, or work the control through its pixels",
            );
        } else if verified == Some(true) {
            let detail = match changed {
                Some(false) => "it already had this value",
                _ => SHOWS_VALUE,
            };
            sent = sent.verified(EvidenceKind::AccessibilityReadback, detail);
        }
        Ok(sent)
    }
}

const SHOWS_VALUE: &str = "it shows the value";

/// A terminal that commits `AXValue` writes to its pty (kitty) reads blank
/// while unfocused, so a blank read-back there proves nothing.
fn blank_ax_value_terminal(bundle_id: &str, before: Option<&str>, after: Option<&str>) -> bool {
    crate::terminal::commits_ax_value(bundle_id)
        && crate::terminal::read_back_is_blank(before, after)
}

/// How long an unchanged value may take to move before the write counts as not
/// applied.
const REREAD_SETTLE: Duration = Duration::from_millis(300);

/// Whether the read `waited` after a write is final: the requested value at once, another change
/// after 100 ms, no change after [`REREAD_SETTLE`].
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

fn not_applied(vcl: bool) -> Refusal {
    Refusal::failed(if vcl {
        "LibreOffice ignored the accessibility write; it takes keys sent to its window"
    } else {
        "the app accepted the write and still shows the old value"
    })
    .reason("write_not_applied")
}

fn value_equal(observed: &str, expected: &str, numeric: bool) -> bool {
    if observed == expected || !numeric {
        return observed == expected;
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

/// What a read after the write proves, as `(verified, changed)`. `verified` is `None` when the
/// value can't be read; numbers compare as numbers. `changed` is `Some(false)` when it did not
/// move.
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

/// Step a numeric control toward `target` when it takes no value (SwiftUI's `AXSlider`). `true`
/// once it is within half a step.
fn step_to_value(element: AXUIElementRef, target: f64) -> bool {
    let read = || unsafe { copy_number_attr(element, "AXValue") };
    let Some(mut current) = read() else {
        return false;
    };
    // Half of the last step: near zero before one was seen, so that no target counts as reached
    // without moving.
    let mut near = f64::EPSILON;
    // Capped for a control that never converges.
    for _ in 0..500 {
        if (current - target).abs() <= near {
            return true;
        }
        let action = if current < target {
            "AXIncrement"
        } else {
            "AXDecrement"
        };
        let _ = unsafe { perform_action(element, action) };
        // A value that did not move can't be stepped, or is at its bound.
        let Some(next) = read().filter(|next| *next != current) else {
            return false;
        };
        near = (next - current).abs() / 2.0;
        current = next;
    }
    (current - target).abs() <= near
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_driver_contract::ActionEffect;
    use WritePlan::{Retype, ValueOnly, ValueThenConfirm, ValueThenKey};

    #[test]
    fn only_a_listed_file_that_is_not_being_renamed_is_a_file_name() {
        let url = Some("file:///Users/me/lab/charlie.bin");
        let name = Some("charlie.bin");
        assert!(is_file_name_cell(name, url, Some(false)));
        assert!(is_file_name_cell(name, url, None));
        // Finder's inline rename editor is focused.
        assert!(!is_file_name_cell(name, url, Some(true)));
        assert!(!is_file_name_cell(Some(""), url, None));
        assert!(!is_file_name_cell(name, None, None));
        assert!(!is_file_name_cell(
            name,
            Some("https://example.com/a"),
            None
        ));
    }

    #[test]
    fn a_finder_rename_reports_what_the_disk_shows() {
        let rename = |renamed| finder_rename_result(Path::new("/tmp/a.txt"), "b.txt", renamed);
        let sent = rename(Ok("/tmp/b.txt".into())).unwrap();
        assert_eq!(sent.record.effect, ActionEffect::Confirmed);
        for (cause, code, uncertain) in [
            ("automation_denied", RefusalCode::SetValueUnavailable, false),
            (
                "automation_consent_required",
                RefusalCode::PermissionDenied,
                false,
            ),
            ("automation_timeout", RefusalCode::OperationFailed, true),
            ("rename_unconfirmed", RefusalCode::OperationFailed, true),
        ] {
            let reason = "why".into();
            let refused = rename(Err(crate::apple_events::ScriptRefusal {
                code: cause,
                reason,
            }));
            let refused = refused.unwrap_err();
            assert!(refused.is(code), "{cause}: {refused}");
            let effect = refused.fault().unwrap().effect;
            let expected = cua_driver_core::os::Effect::Uncertain;
            assert_eq!(effect == expected, uncertain, "{cause}");
        }
    }

    /// kitty applied the write but shows no text while unfocused. Terminal.app
    /// and iTerm2 drop the write, so theirs stays not applied.
    #[test]
    fn a_blank_read_back_is_unverifiable_only_in_kitty() {
        let blank = |bundle| blank_ax_value_terminal(bundle, Some(""), Some(""));
        assert!(blank("net.kovidgoyal.kitty"));
        assert!(!blank("com.apple.Terminal") && !blank("com.apple.TextEdit"));
    }

    #[test]
    fn a_read_back_verifies_or_denies_the_write() {
        for (before, after, wanted, numeric, verified, changed) in [
            (Some("old"), None, "new", false, None, None),
            (
                Some("old"),
                Some("new"),
                "new",
                false,
                Some(true),
                Some(true),
            ),
            (
                Some("old"),
                Some("old"),
                "new",
                false,
                Some(false),
                Some(false),
            ),
            (
                Some("same"),
                Some("same"),
                "same",
                false,
                Some(true),
                Some(false),
            ),
            (
                Some(""),
                Some("1,248.60"),
                "1248.6",
                false,
                Some(false),
                Some(true),
            ),
            (None, Some("x"), "y", false, Some(false), None),
            // AXSlider reports "25.0" for "25"; text is not normalised.
            (None, Some("25.0"), "25", true, Some(true), None),
            (
                Some("old"),
                Some("7"),
                "007",
                false,
                Some(false),
                Some(true),
            ),
        ] {
            let seen = classify_write(before, after, wanted, numeric);
            assert_eq!(seen, (verified, changed), "{after:?} for {wanted:?}");
            let unapplied = verified == Some(false) && changed == Some(false);
            assert_eq!(write_not_applied(verified, changed), unapplied);
        }
    }

    #[test]
    fn a_reread_ends_early_only_on_the_requested_value() {
        let settled = |after, waited| {
            let (verified, changed) = classify_write(Some("old"), Some(after), "new", false);
            reread_settled(verified, changed, Duration::from_millis(waited))
        };
        assert!(settled("new", 20));
        assert!(!settled("ne", 80) && settled("ne", 100));
        assert!(!settled("old", 280) && settled("old", 300));
    }

    #[test]
    fn a_role_picks_how_the_value_is_written_and_the_edit_ends() {
        let confirm = &["AXConfirm".to_owned()][..];
        for (role, subrole, actions, value, plan) in [
            ("AXTextField", "", confirm, "a", Retype { confirms: true }),
            ("AXTextField", "", &[], "", Retype { confirms: false }),
            // Keys can't carry a control character.
            ("AXTextField", "", confirm, "a\rb", ValueThenConfirm),
            ("AXTextField", "AXSecureTextField", &[], "a", ValueOnly),
            (
                "AXTextField",
                "AXSearchField",
                confirm,
                "a",
                ValueThenConfirm,
            ),
            ("AXSearchField", "", &[], "a", ValueThenKey("return")),
            ("AXComboBox", "", &[], "a", ValueThenKey("tab")),
            ("AXSlider", "", &[], "1", ValueOnly),
        ] {
            assert_eq!(write_plan(role, subrole, actions, value), plan, "{role}");
        }
        let area = write_plan("AXTextArea", "", &[], "a");
        assert!(matches!(
            area,
            WritePlan::Alone(ActionCommit::NotCommitted, _)
        ));
    }

    #[test]
    fn only_a_native_app_field_gets_keys() {
        use WebAreaClassification::{Incomplete, NonWebContent, WebContent};
        let retype = Retype { confirms: false };
        for plan in [retype, ValueThenKey("return")] {
            assert_eq!(without_stray_keys(plan, false, NonWebContent), plan);
            // A browser's address bar sits outside its web area.
            for (browser, area) in [
                (true, NonWebContent),
                (false, WebContent),
                (false, Incomplete),
            ] {
                let kept = without_stray_keys(plan, browser, area);
                assert!(matches!(kept, WritePlan::Alone(ActionCommit::Unproven, _)));
            }
        }
        for plan in [ValueThenConfirm, ValueOnly] {
            assert_eq!(without_stray_keys(plan, true, NonWebContent), plan);
        }
    }

    /// A wait for an app that never sends a notice.
    fn silent() -> AxWait<'static> {
        AxWait::arm(0, &[])
    }

    #[test]
    fn a_value_survives_once_it_held_after_focus_moved_off() {
        let took = |held_focus, moved: bool, value: Option<bool>| {
            let wait = silent();
            let start = Instant::now();
            let end = EditEnd { wait, held_focus };
            assert_eq!(end.value_survived(|| moved, || value), value);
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
        // A binding puts the old value back a moment later.
        let end = EditEnd {
            wait: silent(),
            held_focus: true,
        };
        let start = Instant::now();
        let holds = || Some(start.elapsed() < COMMIT_HOLD / 2);
        assert_eq!(end.value_survived(|| true, holds), Some(false));
    }

    #[test]
    fn focus_counts_once_it_holds() {
        // A wait that did not end early would run for an hour.
        let hour = Duration::from_secs(3600);
        // Focus reads true once, is clobbered, then lands for good.
        let mut reads = 0;
        assert!(focus_settled(&silent(), hour, || {
            reads += 1;
            reads == 1 || reads > 3
        }));
        assert!(reads > 4, "accepted a single read of focus");
        assert!(focus_settled(&silent(), Duration::ZERO, || true));
        assert!(!focus_settled(&silent(), Duration::ZERO, || false));
    }

    #[test]
    fn only_a_typed_ended_edit_is_a_commit() {
        use ActionCommit::{Committed, NotCommitted, Unproven};
        for (dispatched, survived, ended, state) in [
            (true, Some(true), true, Committed),
            (true, Some(true), false, Unproven),
            (true, None, true, Unproven),
            (true, Some(false), true, NotCommitted),
            (false, Some(false), false, NotCommitted),
        ] {
            let judged = judge_commit(dispatched, survived, ended, "tab");
            assert_eq!(judged.state, Some(state));
            assert_eq!(judged.why.is_none(), state == Committed);
        }
    }

    #[test]
    fn a_raise_put_back_during_the_call_is_reported() {
        let undone = |raises, activations| Undone {
            raises,
            activations,
        };
        let note = |after| put_back(undone(4, 2), after).is_some();
        assert!(!note(undone(4, 2)));
        assert!(note(undone(5, 2)) && note(undone(4, 3)));
    }
}
