// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Insert text at the caret. In the background this writes `AXSelectedText` and reads it back; text
//! that did not land (Chromium, Electron) goes out as keys. A terminal's pty never sees the write,
//! so it gets keys at once, except kitty, which commits an `AXValue` write.

use super::{
    clicked_field::ClickedField,
    cursor::{position_desktop_keyboard_cursor, position_element_cursor, position_keyboard_cursor},
    event_transport,
    foreground::{Front, Guard},
    gate::Asked,
    guarded::{run_guarded, run_input},
    key_scope::{
        key_scope_or_refusal, locked_keys_may_send, locked_pixel_refusal, window_keyboard_action,
        LOCKED_KEYS_STOPPED,
    },
    pixel_focus::focus_by_pixel,
    refuse::{input_failed, needs_window, refuse_if_disabled},
    value::{is_binding_target_role, is_secure_field},
    Native,
};
use crate::{
    apps,
    ax::{
        bindings::{
            ancestry, copy_range_attr, copy_string_attr, kAXErrorSuccess, set_string_attr,
            AXUIElementRef, Ax,
        },
        exact_target::{
            addressed_or_focused, focused_element_in_window, read_parent_within, read_role_within,
        },
        responsiveness::AxIpcStop,
        snapshot::RetainedElement,
    },
    events::{AxSignal, AxWait},
    input::{
        ax_actions, keyboard,
        skylight::{self, ForegroundTarget, WindowKeyScope},
    },
    key_focus_guard::KEY_FOCUS,
    security_prompt::read_string,
    windows::OnScreenWindows,
};
use cua_driver_contract::ActionCommit;
use cua_driver_core::os::Sent;
use cua_driver_core::{
    action_record::{ActionTransport, EscalationKind, EvidenceKind},
    background_input::BackgroundAction,
    os::{notes, Aimed, Attempt, DeliveryOutcome, ElementName, Input, Refusal, RefusalCode, Text},
    typed_text::{
        appends_prefix, await_typed_delivery, ax_insert_progress, may_be_rewritten,
        normalize_newlines, reported_delivery, retype_from, Delivery, Kept, TypedProgress,
        DELIVERY_DRAIN_TIMEOUT,
    },
};
use std::{
    borrow::Cow,
    sync::Arc,
    time::{Duration, Instant},
};

/// Where the text goes, proven, and what may carry it there.
pub(crate) struct TextAim {
    window: Option<u32>,
    element: Option<(RetainedElement, usize)>,
    chars: usize,
    terminal: bool,
    /// Screen Sharing and the iOS Simulator forward physical key codes to
    /// the guest, so they take HID keys only.
    forwards_keys: bool,
    /// Why keys sent to the process may not reach the window, while a write to
    /// the exact element still may.
    no_keys: Option<Refusal>,
    under_lock: bool,
    /// A Chromium address bar takes an AX insert as display text only, and no background keys.
    browser_field: bool,
    /// What the text is meant for when no element is named: the x,y, or else the last click.
    clicked: Option<Arc<ClickedField>>,
    /// The exact window as its app's key window.
    scope: Option<WindowKeyScope>,
}

type Act = Aimed<Native, Text, TextAim>;

impl Native {
    pub(super) async fn send_text(&self, mut input: Input<Self, Text>) -> Sent {
        // A field keeps a line break as one character. Inserting and looking
        // for "\r\n" would miss text that landed and type it a second time.
        input.action.text = normalize_newlines(&input.action.text);
        if input.desktop {
            return self.text_screen(input).await;
        }
        let (_, window, element) = self.target(&input)?;
        let (session, pid) = (input.call.session().map(str::to_owned), input.pid as i32);
        let addressed = input.point.is_some() || element.is_some();
        // Return and Tab can move the focus on.
        let leaves = input.action.text.contains(['\n', '\t']);
        let sent = self.send_window_text(input).await?;
        let (clicked, session) = (&self.state.clicked, session.as_deref());
        if leaves {
            clicked.clicked(session, pid, window, None);
        } else if addressed {
            clicked.addressed(session, pid, window, element.as_ref());
        }
        Ok(sent)
    }

    async fn send_window_text(&self, input: Input<Self, Text>) -> Sent {
        let mut act = Aimed::prepare(self, input, Self::text_aim, Self::text_show).await?;
        // Renderers may need a click to establish keyboard focus.
        if let Some(click) = act.input.focus_click(act.aim.window.map(u64::from)) {
            let foreground = act.input.call.delivery.is_foreground();
            let (_, meant) = focus_by_pixel(self, click, foreground, None).await?;
            act.aim.clicked = Some(meant);
        }
        if let Attempt::Done(sent) = self.control_insert_text(&mut act).await? {
            return Ok(sent);
        }
        act.deliver(self, Self::text_front, Self::bg_text, Self::fg_text)
            .await
    }

    async fn text_screen(&self, input: Input<Self, Text>) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let Text { text, delay_ms, .. } = input.action;
        let delay_ms = delay_ms.unwrap_or(DEFAULT_DELAY_MS).min(200);
        synthesis_budget(false, text.chars().count(), delay_ms)?;
        position_desktop_keyboard_cursor(&self.state, &input.call).await;
        let prompt = input.call.prompt;
        run_input(move || keyboard::type_text_global(prompt, &text, delay_ms)).await?;
        Ok(DeliveryOutcome::untargeted(
            ActionTransport::MacosCgEventHid,
        ))
    }

    /// A background insert into a window proves its delivery before any input, a focus click
    /// included.
    async fn text_aim(&self, input: &Input<Self, Text>) -> Result<TextAim, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let pid = input.pid as i32;
        let foreground = input.call.delivery.is_foreground();
        let (index, window, element) = self.target(input)?;
        let forwarder = keyboard::key_forwarder_for_pid(pid);
        if let Some(app) = forwarder.filter(|_| !foreground) {
            return Err(app.refusal());
        }
        if window.is_none() && forwarder.is_some() {
            return Err(needs_window());
        }
        let mut aim = TextAim {
            window,
            element: element.zip(index),
            chars: input.action.text.chars().count(),
            terminal: crate::terminal::is_terminal_pid(pid),
            forwards_keys: forwarder.is_some(),
            no_keys: None,
            under_lock: false,
            browser_field: false,
            clicked: None,
            scope: None,
        };
        if aim.element.is_none() && input.point.is_none() {
            let session = input.call.session();
            aim.clicked = self.state.clicked.get(session, pid, window);
        }
        let element = aim.element_ptr();
        if let Some(wid) = window.filter(|_| !foreground) {
            let locked = input.action.locked;
            (aim.no_keys, aim.under_lock) = keys_allowed(pid, wid, element, locked).await?;
        }
        if let (Some((element, _)), Some(wid)) = (aim.element.as_ref(), window) {
            refuse_if_disabled((pid, wid), element, "type_text", foreground).await?;
        }
        if input.point.is_some() {
            if let Some(wid) = window.filter(|_| aim.under_lock) {
                return Err(locked_pixel_refusal(pid, wid));
            }
            // A pixel has no exact element for a semantic-only write.
            if let Some(refusal) = aim.no_keys.take() {
                return Err(refusal);
            }
        }
        if foreground {
            aim.budget(input)?;
        }
        if foreground || input.point.is_some() {
            return Ok(aim);
        }
        let clicked = aim.clicked.as_ref().and_then(|clicked| clicked.field());
        let meant = element.or(clicked.map(RetainedElement::as_ptr));
        let native_surface =
            || classify_target_web_area(pid, meant, window) == WebAreaClassification::NonWebContent;
        let electron = window.is_some() && element.is_some() && crate::browser::is_electron(pid);
        if electron && !native_surface() {
            return Err(Refusal::new(
                RefusalCode::BackgroundUnavailable,
                "an accessibility insert into Electron web content is not proven to arrive",
            )
            .escalate(EscalationKind::RetryWithPixelTarget)
            .target(input.pid, input.window_id));
        }
        aim.browser_field = is_chromium_identity(&bundle_id_of(pid)) && native_surface();
        if browser_field_submits(aim.browser_field, &input.action.text) {
            return Err(Refusal::background(
                "the browser's own field does not submit text inserted in the background",
            )
            .reason("browser_field_needs_keystrokes")
            .target(input.pid, input.window_id));
        }
        Ok(aim)
    }

    async fn text_show(&self, Aimed { input, aim }: &Act) {
        match (&aim.element, aim.window) {
            (Some((element, _)), Some(wid)) => {
                position_element_cursor(&self.state, &input.call, wid, element).await;
            }
            (None, window) if input.point.is_none() => {
                position_keyboard_cursor(&self.state, &input.call, window, None).await;
            }
            // The focus click shows it.
            _ => {}
        }
    }

    fn text_front(&self, Aimed { input, aim }: &Act) -> Option<Front> {
        let (pid, window) = (input.pid as i32, aim.window?);
        Some(Front::Typing {
            target: if aim.forwards_keys {
                ForegroundTarget::hid(pid, window)
            } else {
                ForegroundTarget::assist(pid, window)
            },
            keep_field: aim.element.is_none(),
        })
    }
}

/// Typing can open autocomplete popovers or a "Save Password?" prompt, so it
/// runs guarded and the result names the windows it opened.
impl Native {
    async fn control_insert_text(
        &self,
        Aimed { input, aim }: &mut Act,
    ) -> Result<Attempt, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let pid = input.pid as i32;
        let kitty = aim.terminal
            && crate::terminal::takes_ax_value_input(&bundle_id_of(pid), &input.action.text);
        if input.call.delivery.is_foreground() || aim.under_lock || (aim.terminal && !kitty) {
            return Ok(Attempt::Fallback);
        }
        let explicit_target = aim.element.is_some() || input.point.is_some();
        let keys = aim.no_keys.is_none();
        let (insert, text) = (aim.insert(input), input.action.text.clone());
        // Kept to the end: the checks read the element again.
        let retained = aim.element.clone();
        let (written, changes) = run_guarded(
            Some(pid),
            KEY_FOCUS.prior(),
            "type_text.AXSelectedText",
            &mut OnScreenWindows::default(),
            move || {
                let _retained = retained;
                if kitty {
                    // kitty takes plain text without a key window. Only a write
                    // AX refused outright continues to the keys.
                    return Ok((unsafe { insert.into_kitty(&text) }, None));
                }
                // The window is key before the focused element is read: with Find & Replace open
                // the keys went into its Find field (CUA-1767).
                let scope = match insert.window_id.filter(|_| keys) {
                    Some(wid) => key_scope_or_refusal(pid, wid)?,
                    None => None,
                };
                insert.settle_clicked()?;
                let before = insert.read_value();
                let target = ax_insert_target(&insert, explicit_target, scope.is_some())?;
                let typed = match target {
                    // Return is a pid-routed key, which a semantic-only call
                    // may not send.
                    Some(element) => ax_insert(&insert, &text, *element, before.as_deref(), keys)?,
                    None => None,
                };
                // Handed back while the user's app is still protected.
                let scope = scope.filter(|_| typed.is_none());
                Ok((typed, scope))
            },
        )
        .await;
        let (typed, scope) = written.map_err(|error| aim.failed(input, error))?;
        aim.scope = scope;
        match typed {
            Some(typed) => {
                let sent = aim.outcome(input, typed)?;
                Ok(Attempt::Done(changes.after(sent)))
            }
            None => Ok(Attempt::Fallback),
        }
    }

    /// Pid-routed keys. Under a lock nothing is read back, and each chunk needs
    /// [`locked_keys_may_send`].
    async fn bg_text(&self, Aimed { input, mut aim }: Act) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        // The process-scoped keys could reach a sibling window.
        if let Some(refusal) = aim.no_keys.take() {
            return Err(refusal);
        }
        aim.budget(&input)?;
        let (pid, foreground) = (input.pid as i32, input.call.delivery.is_foreground());
        let (insert, text) = (aim.insert(&input), input.action.text.clone());
        let (entered, under_lock) = (aim.scope.take(), aim.under_lock);
        let retained = aim.element.clone();
        let (typed, changes) = run_guarded(
            (!foreground).then_some(pid),
            KEY_FOCUS.prior(),
            "type_text.CGEvent",
            &mut OnScreenWindows::default(),
            move || {
                let _retained = retained;
                let text = &text;
                if let Some(wid) = insert.window_id.filter(|_| under_lock) {
                    let may_send = || locked_keys_may_send(pid, wid);
                    let sent = keyboard::type_text_while(pid, text, insert.delay_ms, may_send)?;
                    if sent < insert.chars {
                        let stopped =
                            format!("{sent} characters were typed: {LOCKED_KEYS_STOPPED}");
                        return Err(Refusal::uncertain(stopped).into());
                    }
                    return Ok(Typed::new(Via::Keys, (false, None)));
                }
                let _scope = match (entered, insert.window_id.filter(|_| !foreground)) {
                    (None, Some(wid)) => key_scope_or_refusal(pid, wid)?,
                    (entered, _) => entered,
                };
                let _activation = if foreground {
                    None
                } else {
                    insert.activate_chromium_page(text)?
                };
                // Never clear here: that would violate insert-at-cursor
                // semantics.
                let before = insert.read_value();
                let read = type_keys_verified(&insert, text, before.as_deref(), None)?;
                Ok(Typed::read_back(Via::Keys, read, |shown| {
                    insert.may_quote(shown)
                }))
            },
        )
        .await;
        let typed = typed.map_err(|error| aim.failed(&input, error))?;
        aim.outcome(&input, typed).map(|sent| changes.after(sent))
    }

    fn fg_text(
        &self,
        front: &Guard,
        Aimed { input, aim }: &Act,
    ) -> Result<DeliveryOutcome, Refusal> {
        let _invalidate = crate::windows::InvalidateWindowCacheGuard::new();
        let typed = type_in_front(front, aim, input).map_err(|error| aim.failed(input, error))?;
        aim.outcome(input, typed)
    }
}

impl TextAim {
    fn element_ptr(&self) -> Option<usize> {
        self.element.as_ref().map(|(element, _)| element.as_ptr())
    }

    fn insert(&self, input: &Input<Native, Text>) -> Insert {
        Insert {
            pid: input.pid as i32,
            chars: self.chars,
            delay_ms: input.action.delay_ms.unwrap_or(DEFAULT_DELAY_MS),
            element: self.element_ptr(),
            window_id: self.window,
            terminal: self.terminal,
            clicked: self.clicked.clone(),
        }
    }

    /// Refuse text that would outlast the transport when typed as keys.
    fn budget(&self, input: &Input<Native, Text>) -> Result<(), Refusal> {
        let delay = input.action.delay_ms.unwrap_or(DEFAULT_DELAY_MS);
        synthesis_budget(self.forwards_keys, self.chars, delay)
    }

    fn failed(&self, input: &Input<Native, Text>, error: anyhow::Error) -> Refusal {
        let foreground = input.call.delivery.is_foreground();
        input_failed((input.pid as i32, self.window), foreground, error)
    }

    fn outcome(
        &self,
        input: &Input<Native, Text>,
        typed: Typed,
    ) -> Result<DeliveryOutcome, Refusal> {
        let (pid, mode, chars) = (input.pid as i32, input.call.delivery, self.chars);
        if typed.delivered_chars.is_some_and(|sent| sent < chars) {
            return Err(Refusal::uncertain(
                "the field does not show the full text. Check for missing characters before editing it again",
            )
            .reason("type_text_incomplete")
            .target(input.pid, input.window_id));
        }
        // On web content AXValue can show a value the page never saw.
        let insert = self.insert(input);
        let web_echo = typed.verified && insert.in_web_area();
        // What another field shows does not prove that the clicked one got the text.
        let elsewhere = typed.verified && insert.is_elsewhere();
        let mut sent = match typed.via {
            Via::Ax(attribute) => {
                DeliveryOutcome::sent(ActionTransport::MacosAxValue, mode).by(attribute)
            }
            Via::Keys | Via::KeysInFront => DeliveryOutcome::sent(event_transport(mode), mode),
        };
        sent.element = typed.element;
        sent.notes = typed.notes;
        if typed.verified && !web_echo && !elsewhere {
            let shown = "the field shows the text";
            sent = sent.verified(EvidenceKind::AccessibilityReadback, shown);
        } else {
            let doubt = if typed.rewritten {
                Unconfirmed::Rewritten
            } else if self.under_lock {
                Unconfirmed::UnderLock
            } else if self.terminal {
                Unconfirmed::Terminal
            } else if elsewhere {
                Unconfirmed::Elsewhere
            } else if web_echo {
                Unconfirmed::WebEcho {
                    electron: crate::browser::is_electron(pid),
                    pixel_focused: input.point.is_some(),
                }
            } else if typed.via == Via::KeysInFront {
                Unconfirmed::Foreground
            } else {
                Unconfirmed::Background
            };
            sent = doubt.told(sent);
        }
        if self.browser_field && !self.under_lock && matches!(typed.via, Via::Ax(_)) {
            sent = sent
                .note("This is the browser's own field, not one of the page.")
                .escalate(
                    EscalationKind::RetryWithForegroundDelivery,
                    "a line break submits it only in the foreground",
                );
        }
        if !web_echo && self.element_ptr().is_some_and(is_binding_target) {
            sent = sent.note(notes::not_committed(
                "it takes this field's value when the edit ends, with Tab or Return",
            ));
            sent.record.committed = Some(ActionCommit::Unproven);
        }
        if let Some(delivered) = typed.delivered_chars {
            sent = sent.counted(delivered as u32);
        }
        Ok(sent)
    }
}

/// Types while the window is in front.
fn type_in_front(
    front: &Guard,
    aim: &TextAim,
    input: &Input<Native, Text>,
) -> anyhow::Result<Typed> {
    let (insert, text) = (aim.insert(input), &input.action.text);
    let Insert { pid, element, .. } = insert;
    if !aim.forwards_keys && !front.refocus_field() {
        if let Some(wid) = insert
            .window_id
            .filter(|wid| skylight::sibling_window_focused(pid, *wid))
        {
            // Making the window key alone can leave a sibling document focused.
            skylight::focus_exact_window(pid, wid);
        }
    }
    // The first responder may still be changing after activation.
    if let Some(ptr) = element {
        ax_actions::ensure_ax_action_enabled_after_activation(pid, ptr, "type_text")?;
    }
    insert.focus()?;
    if let Some(window) = insert.window_id {
        front.settle(
            pid,
            window,
            aim.element.as_ref().and_then(|(field, _)| field.ax()),
        );
    }
    insert.focus()?;
    if aim.forwards_keys {
        let (prompt, delay) = (input.call.prompt, insert.delay_ms);
        front.send(|| {
            insert.focus()?;
            keyboard::type_text_physical_global(prompt, text, delay)
        })?;
        return Ok(Typed::new(Via::KeysInFront, (false, None)));
    }
    let before = insert.read_value();
    let read =
        front.send(|| type_keys_verified(&insert, text, before.as_deref(), insert.window_id))?;
    // Typed in front only if the window was.
    let via = if front.assisted() {
        Via::KeysInFront
    } else {
        Via::Keys
    };
    Ok(Typed::read_back(via, read, |shown| insert.may_quote(shown)))
}

/// What carried the text.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Via {
    /// A write of this accessibility attribute.
    Ax(&'static str),
    Keys,
    /// Keys typed while the window was in front.
    KeysInFront,
}

// The daemon must answer within 150 s, and each character costs two waits of at least 8 ms, so
// keyed text is capped at 100 s. AX writes do not scale with length and are not.
const SYNTHESIS_BUDGET_MS: u64 = 100_000;
const KEY_DOWN_GAP_MS: u64 = keyboard::DEFAULT_KEY_GAP.as_millis() as u64;

/// `physical` keys may need Shift around each character.
fn synthesis_budget(physical: bool, chars: usize, delay_ms: u64) -> Result<(), Refusal> {
    let per_character = if physical {
        24u64.saturating_add(delay_ms.max(8))
    } else {
        KEY_DOWN_GAP_MS.saturating_add(delay_ms.max(KEY_DOWN_GAP_MS))
    };
    let typing = SYNTHESIS_BUDGET_MS.saturating_sub(DELIVERY_DRAIN_TIMEOUT.as_millis() as u64);
    let most = typing / per_character;
    if chars as u64 <= most {
        return Ok(());
    }
    Err(Refusal::new(
        RefusalCode::InvalidArguments,
        format!("{chars} characters take too long to type; send at most {most} at a time"),
    )
    .reason("type_text_synthesis_budget_exceeded"))
}

/// Whether the app applies a write before its `AXValue` shows it: only Gecko does (#5383).
fn applies_write_before_axvalue_updates(bundle_id: &str) -> bool {
    const GECKO_BUNDLE_IDS: &[&str] = &[
        "app.zen-browser.zen",
        "net.waterfox.waterfox",
        "one.ablaze.floorp",
        "io.gitlab.librewolf-community",
        "org.torproject.torbrowser",
    ];
    bundle_id.starts_with("org.mozilla.") || GECKO_BUNDLE_IDS.contains(&bundle_id)
}

/// Whether the addressed element takes its value at end-of-edit, which
/// `type_text` does not deliver.
fn is_binding_target(element: usize) -> bool {
    let read =
        |name| unsafe { copy_string_attr(element as AXUIElementRef, name) }.unwrap_or_default();
    is_binding_target_role(&read("AXRole"), &read("AXSubrole"))
}

/// Why an insert is reported unverified, which decides what to try next.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Unconfirmed {
    /// The field replaced typed quotes or dashes, and would again.
    Rewritten,
    /// Sent while the screen is locked.
    UnderLock,
    /// A terminal may not echo what it reads (a password prompt).
    Terminal,
    /// Web content echoes `AXValue` whether or not the renderer took the input.
    WebEcho { electron: bool, pixel_focused: bool },
    /// The focus is not known to be at the clicked field or point, so another field may have got
    /// the text.
    Elsewhere,
    /// Foreground keys that did not read back.
    Foreground,
    /// A background insert that did not read back.
    Background,
}

const REWRITTEN: &str = "The app replaced typed quotes or dashes with its own, so the field does \
     not show the text as it was sent.";

/// Accessibility shows a page's text whether or not the page took it.
pub(super) const PAGE_MAY_NOT_KNOW: &str =
    "The page shows the text, but its scripts may not have been told; read the page before \
     submitting.";

const FOCUS_UNPROVEN: &str = "The app does not show the focus where the text was meant to go, so \
     another field may have it; read the window before typing again.";

impl Unconfirmed {
    fn told(self, sent: DeliveryOutcome) -> DeliveryOutcome {
        let sent = match self {
            Self::UnderLock => sent.note(notes::SCREEN_LOCKED),
            Self::Terminal => sent.note(notes::TERMINAL),
            Self::WebEcho { .. } => sent.note(PAGE_MAY_NOT_KNOW),
            Self::Elsewhere => sent.note(FOCUS_UNPROVEN),
            Self::Rewritten | Self::Foreground | Self::Background => sent,
        };
        match self.next() {
            Some((way, why)) => sent.escalate(way, why),
            None => sent,
        }
    }

    /// The recommended next route and why. Web content never recommends the
    /// foreground: whether the renderer took the input does not depend on it.
    fn next(self) -> Option<(EscalationKind, &'static str)> {
        match self {
            Self::WebEcho {
                electron: true,
                pixel_focused: false,
            } => Some((
                EscalationKind::RetryWithPixelTarget,
                "the field takes the keyboard focus from a click only",
            )),
            Self::WebEcho {
                electron: false, ..
            } => Some((
                EscalationKind::RetryWithPageAction,
                "the page itself says what it took",
            )),
            Self::Background => Some((
                EscalationKind::RetryWithForegroundDelivery,
                "the text did not read back",
            )),
            Self::Rewritten
            | Self::UnderLock
            | Self::Terminal
            | Self::Elsewhere
            | Self::Foreground
            | Self::WebEcho { .. } => None,
        }
    }
}

/// Whether an insert is meant to submit a Chromium browser's own field, which a line break in
/// display text does not.
fn browser_field_submits(browser_field: bool, text: &str) -> bool {
    browser_field && text.contains(['\n', '\r'])
}

/// Default `delay_ms`. Zero selects batched key events (see
/// `keyboard::type_text_while`); a positive value keeps per-character pacing.
const DEFAULT_DELAY_MS: u64 = 0;

/// Pace used to retype the undelivered tail when a batched send did not land.
const RETYPE_TAIL_DELAY_MS: u64 = 30;

/// How long kitty's echo of an AXValue insert is awaited. Only a focused
/// kitty shows it, so the wait is short.
const AX_VALUE_ECHO_TIMEOUT: Duration = Duration::from_millis(300);

/// Whether keys may go to a background window, and whether under a lock. An exact element may still
/// take an AX write when they may not; the refusal is kept for when that does not land.
async fn keys_allowed(
    pid: i32,
    window_id: u32,
    element: Option<usize>,
    locked_input: bool,
) -> Result<(Option<Refusal>, bool), Refusal> {
    let asked = Asked {
        pid,
        window_id,
        // The exact window is made key for the key post, so a sibling window
        // is not ambiguous.
        action: window_keyboard_action(BackgroundAction::InsertText),
        locked_input,
        allow_cached_window: false,
    };
    match asked.admit_or_facts(element, None).await {
        Ok(admitted) => Ok((None, admitted.under_lock)),
        Err(refused)
            if element.is_some() && refused.allows(asked, BackgroundAction::AxSemantic) =>
        {
            Ok((Some(refused.refusal()), false))
        }
        Err(refused) => Err(refused.refusal()),
    }
}

#[derive(Debug)]
struct Typed {
    via: Via,
    verified: bool,
    /// The field shows the text with its own quotes or dashes.
    rewritten: bool,
    element: Option<ElementName>,
    notes: Vec<Cow<'static, str>>,
    /// Exact when AX exposed the target value. `None` means delivery could not
    /// be observed, so the existing unverifiable contract remains in force.
    delivered_chars: Option<usize>,
}

impl Typed {
    fn new(via: Via, (verified, delivered_chars): (bool, Option<usize>)) -> Self {
        Self {
            via,
            verified,
            rewritten: false,
            element: None,
            notes: Vec::new(),
            delivered_chars,
        }
    }

    /// `may_quote` decides whether the result may hold what the field shows. It is asked only
    /// about a rewritten text, so that other typing reads no more attributes.
    fn read_back(via: Via, delivery: Delivery, may_quote: impl FnOnce(&str) -> bool) -> Self {
        match delivery {
            Delivery::Counted(read) => Self::new(via, read),
            Delivery::Rewritten(shown) => {
                let quote = may_quote(&shown).then(|| notes::reads_back(&shown).into());
                Self {
                    rewritten: true,
                    notes: std::iter::once(REWRITTEN.into()).chain(quote).collect(),
                    ..Self::new(via, (false, None))
                }
            }
        }
    }
}

/// Whether a field with this role and subrole is known not to be secure. Each is as
/// [`read_string`] gives it: `None` when the read failed.
fn known_not_secure(role: Option<Option<String>>, subrole: Option<Option<String>>) -> bool {
    match (role.flatten(), subrole) {
        (Some(role), Some(subrole)) => !is_secure_field(&role, subrole.as_deref().unwrap_or("")),
        _ => false,
    }
}

/// Maximum `AXParent` hops scanned when checking for an `AXWebArea` ancestor.
/// Pages nest far deeper than native windows, whose walk ends at the window.
pub(super) const MAX_WEB_AREA_DEPTH: usize = 512;

/// Whether the addressed or focused element sits in web content, where an AX read-back echoes the
/// write and proves nothing. A browser's own chrome has no `AXWebArea` ancestor.
pub(crate) fn target_in_web_area(pid: i32, element: Option<usize>, window_id: Option<u32>) -> bool {
    web_readback_is_untrusted(classify_target_web_area(pid, element, window_id))
}

fn walk_web_area_within<E, R, P>(
    start: E,
    max_depth: usize,
    mut read_role: R,
    mut read_parent: P,
) -> Result<bool, AxIpcStop>
where
    R: FnMut(&E) -> Result<Option<String>, AxIpcStop>,
    P: FnMut(&E) -> Result<Option<E>, AxIpcStop>,
{
    let mut current = Some(start);
    for depth in 0..max_depth {
        let Some(node) = current else {
            break;
        };
        match read_role(&node)?.as_deref() {
            Some("AXWebArea") => return Ok(true),
            Some("AXWindow" | "AXApplication") | None => return Ok(false),
            Some(_) => {}
        }
        current = if depth + 1 < max_depth {
            read_parent(&node)?
        } else {
            None
        };
    }
    Ok(false)
}

/// Like [`target_in_web_area`], for an explicit `element`, clamping every hop's
/// `AXRole` and `AXParent` IPC to `deadline` and checking `cancel` before each
/// read (restoring per-element timeouts on drop). Returns `false` on stop,
/// cancellation, deadline expiry, or null elements so callers never block past
/// `deadline` or treat an unproven control as a page-drawn dropdown.
///
/// # Safety
///
/// `element` must be a valid, live `AXUIElementRef` (or null) for the duration
/// of the call.
pub(super) unsafe fn target_in_web_area_within(
    element: AXUIElementRef,
    deadline: Option<Instant>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> bool {
    use std::sync::atomic::Ordering;

    if cancel.is_some_and(|c| c.load(Ordering::Acquire))
        || deadline.is_some_and(|d| Instant::now() >= d)
    {
        return false;
    }
    let Some(start) = Ax::retain(element) else {
        return false;
    };
    walk_web_area_within(
        start,
        MAX_WEB_AREA_DEPTH,
        |node| read_role_within(**node, deadline, cancel),
        |node| read_parent_within(**node, deadline, cancel),
    )
    .unwrap_or(false)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WebAreaClassification {
    WebContent,
    NonWebContent,
    Incomplete,
    WindowFocusUnavailable,
}

pub(crate) fn web_readback_is_untrusted(classification: WebAreaClassification) -> bool {
    matches!(
        classification,
        WebAreaClassification::WebContent | WebAreaClassification::WindowFocusUnavailable
    )
}

pub(crate) fn classify_target_web_area(
    pid: i32,
    element: Option<usize>,
    window_id: Option<u32>,
) -> WebAreaClassification {
    // A focus that is not the window's own can be a sibling's, so the surface counts as web
    // content.
    let Some(start) = addressed_or_focused(pid, window_id, element) else {
        return match window_id {
            Some(_) => WebAreaClassification::WindowFocusUnavailable,
            None => WebAreaClassification::NonWebContent,
        };
    };
    for node in unsafe { ancestry(*start, MAX_WEB_AREA_DEPTH) } {
        match unsafe { copy_string_attr(*node, "AXRole") }.as_deref() {
            Some("AXWebArea") => return WebAreaClassification::WebContent,
            // No web area lives above the window/app root — stop.
            Some("AXWindow" | "AXApplication") => return WebAreaClassification::NonWebContent,
            None => break,
            _ => {}
        }
    }
    WebAreaClassification::Incomplete
}

/// Whether the window's focus is in the browser's own chrome (omnibox, find bar), where keys meant
/// for the page would land. Unknown focus is `false`.
pub(crate) fn window_focus_is_browser_chrome_field(pid: i32, window_id: u32) -> bool {
    let role = focused_element_in_window(pid, window_id)
        .and_then(|element| unsafe { copy_string_attr(*element, "AXRole") });
    matches!(
        role.as_deref(),
        Some("AXTextField" | "AXComboBox" | "AXSearchField")
    ) && classify_target_web_area(pid, None, Some(window_id))
        == WebAreaClassification::NonWebContent
}

/// Whether `pid` is a web browser whose omnibox and pages the foreground
/// typing rung must activate fully (see the browser branch of the rung).
pub(crate) fn is_browser_pid(pid: i32) -> bool {
    let bundle_id = apps::bundle_id_for_pid(pid).unwrap_or_default();
    cua_driver_core::browser::BrowserProduct::identify(&bundle_id).is_some()
        || is_chromium_identity(&bundle_id)
}

/// Whether `pid` runs a Chromium renderer: a Chrome-family browser or an
/// Electron app.
pub(crate) fn is_chromium_embedder(pid: i32) -> bool {
    let bundle_id = apps::bundle_id_for_pid(pid).unwrap_or_default();
    crate::browser::platform::is_chromium("", &bundle_id) || crate::browser::is_electron(pid)
}

/// Whether an `AXIncrementor` is a day, hour or other segment that Chromium puts inside a date or
/// time field, rather than a number stepper.
pub(super) fn is_date_or_time_segment(incrementor: AXUIElementRef) -> bool {
    unsafe { ancestry(incrementor, 5) }.skip(1).any(|parent| {
        let role = unsafe { copy_string_attr(*parent, "AXRole") };
        matches!(role.as_deref(), Some("AXDateField" | "AXTimeField"))
    })
}

/// Whether each event may carry one character only: a Chromium browser that is not in front drops
/// batches. Characters travel as Unicode on key code 0, so an input method does not convert them.
fn needs_single_characters(
    bundle_id: &str,
    terminal: bool,
    frontmost: impl FnOnce() -> bool,
) -> bool {
    !terminal && is_chromium_identity(bundle_id) && !frontmost()
}

/// Post `text` to `pid`, batched without a delay when the app takes batches. Returns how many
/// characters went out and whether they were batched.
pub(crate) fn post_unicode_keys(
    pid: i32,
    window: Option<u32>,
    bundle_id: &str,
    terminal: bool,
    text: &str,
    delay_ms: u64,
    may_send: impl FnMut() -> bool,
) -> anyhow::Result<(usize, bool)> {
    // Read the front right before posting, after any foreground settle.
    let frontmost = || {
        window
            .and_then(|wid| skylight::front_process_matches(pid, wid))
            .unwrap_or_else(|| apps::frontmost_pid_fresh() == Some(pid))
    };
    if needs_single_characters(bundle_id, terminal, frontmost) {
        keyboard::type_text_while_chars(pid, text, delay_ms, may_send).map(|sent| (sent, false))
    } else {
        keyboard::type_text_while(pid, text, delay_ms, may_send).map(|sent| (sent, delay_ms == 0))
    }
}

pub(crate) fn is_chromium_identity(bundle_id: &str) -> bool {
    use cua_driver_core::browser::{BrowserClassification, BrowserProduct};
    // Keep the broader renderer guard for vendor-specific Chromium bundles
    // even when they aren't a recognized product for native tab inspection.
    let browser = BrowserClassification::of(bundle_id, false, &[]);
    browser.supports_cdp() && browser.product_kind != BrowserProduct::Electron
}

pub(super) const SELECTED_RANGE: &str = "AXSelectedTextRange";

/// Type the text at the caret, then read it back.
/// With `exact_keys_window` no key is sent while another window of the app has the focus.
fn type_keys_verified(
    insert: &Insert,
    text: &str,
    before: Option<&str>,
    exact_keys_window: Option<u32>,
) -> anyhow::Result<Delivery> {
    let &Insert {
        pid,
        window_id,
        terminal,
        ..
    } = insert;
    let bundle_id = bundle_id_of(pid);
    // Returns how many characters went out and whether they were batched.
    let send = |text: &str, delay_ms: u64| {
        let window = exact_keys_window.or(window_id);
        // A sheet the Open and Save Panel Service draws takes the keys in that
        // process, while AX focus and read-back stay with the host.
        let sheet_only = exact_keys_window.is_none();
        if let Some(route) = crate::windows::PanelRoute::find(pid, window, sheet_only) {
            let holds = || route.holds(pid, window);
            return keyboard::type_text_while(route.recipient, text, delay_ms, holds)
                .map(|sent| (sent, delay_ms == 0));
        }
        let may_send =
            || exact_keys_window.is_none_or(|wid| !skylight::sibling_window_focused(pid, wid));
        // Chromium date and time segments ignore Unicode batches even in front. Their value is a
        // number, so a field that reads as text needs no check.
        let segment = || {
            insert.target().is_some_and(|element| {
                unsafe { copy_string_attr(*element, "AXRole") }.as_deref() == Some("AXIncrementor")
                    && is_date_or_time_segment(*element)
            })
        };
        if before.is_none() && !terminal && delay_ms == 0 && insert.chars > 1 && segment() {
            return keyboard::type_text_while_chars(pid, text, delay_ms, may_send)
                .map(|sent| (sent, false));
        }
        post_unicode_keys(pid, window, &bundle_id, terminal, text, delay_ms, may_send)
    };
    let stopped = |sent: usize, total: usize, started: bool| {
        exact_keys_window
            .filter(|_| sent < total)
            .map(|wid| skylight::sibling_focus_refusal(pid, wid, started))
    };
    insert.focus()?;
    // Focusing can move the selection, so it is read now. A terminal's screen has its own rule.
    let kept = before
        .filter(|value| !terminal && (may_be_rewritten(text) || value.contains(text)))
        .and_then(|value| {
            let element = insert.target()?;
            kept_value(value, unsafe { selected_range(*element) }?, text)
        });
    // A long tail can still be queued after the posts, so poll until the whole text shows.
    let read_back = |web: &dyn Fn() -> bool| {
        await_typed_delivery(
            before,
            kept.as_ref(),
            text,
            terminal,
            Instant::now() + DELIVERY_DRAIN_TIMEOUT,
            || insert.read_value(),
            web,
        )
    };

    let (sent, batched) = send(text, insert.delay_ms)?;
    if let Some(error) = stopped(sent, insert.chars, sent > 0) {
        return Err(error.into());
    }
    let outcome = match read_back(&|| insert.in_web_area()) {
        Delivery::Counted(read) => read,
        rewritten => return Ok(rewritten),
    };
    // An app that reads one character per event took part of a batch: send the rest one by one.
    // Where the read-back proves nothing (web content, terminals) that could double the text.
    let retype = batched
        .then(|| retype_from(outcome, insert.chars, terminal, || insert.in_web_area()))
        .flatten();
    let Some(done) = retype else {
        return Ok(Delivery::Counted(reported_delivery(outcome, terminal)));
    };
    if !appends_prefix(before, insert.read_value().as_deref(), text, done) {
        return Ok(Delivery::Counted((false, None)));
    }
    // The first batch already went out, so lost focus reports the partial
    // delivery instead of a refusal.
    if insert.focus().is_err() {
        return Ok(Delivery::Counted(outcome));
    }
    let tail: String = text.chars().skip(done).collect();
    let (sent, _) = send(&tail, RETYPE_TAIL_DELAY_MS)?;
    if let Some(error) = stopped(sent, insert.chars - done, true) {
        return Err(error.into());
    }
    Ok(read_back(&|| false))
}

/// One text insert: what to type and where.
#[derive(Clone)]
struct Insert {
    pid: i32,
    chars: usize,
    delay_ms: u64,
    /// The addressed element, else the focused one is meant.
    element: Option<usize>,
    window_id: Option<u32>,
    /// `pid` is a terminal emulator, which drops AX inserts.
    terminal: bool,
    /// What the text is meant for, when no element is addressed.
    clicked: Option<Arc<ClickedField>>,
}

impl Insert {
    // Chromium commits a surrogate pair through its input method, which ignores an unfocused
    // renderer even when AX already reports the right key window. Keep the page active through
    // read-back, without bringing the browser to the front.
    fn activate_chromium_page(
        &self,
        text: &str,
    ) -> anyhow::Result<Option<skylight::InAppActivation>> {
        let pid = self.pid;
        let Some(wid) = self.window_id else {
            return Ok(None);
        };
        if self.terminal
            || !text.chars().any(|c| c.len_utf16() > 1)
            || !is_chromium_identity(&bundle_id_of(pid))
            || skylight::front_process_matches(pid, wid) != Some(false)
        {
            return Ok(None);
        }
        let Some(field) = self.target() else {
            return Ok(None);
        };
        if classify_target_web_area(pid, Some(*field as usize), Some(wid))
            != WebAreaClassification::WebContent
        {
            return Ok(None);
        }
        let activation = skylight::InAppActivation::enter(pid, wid).ok_or_else(|| {
            anyhow::anyhow!("could not focus the background browser window for typing")
        })?;
        if self.target().as_ref() != Some(&field) {
            return Err(Refusal::new(RefusalCode::OperationFailed,
                "the page field changed while preparing to type, so nothing was sent. Read the window again")
                .reason("target_focus_unconfirmed").target(pid as u32, Some(wid.into())).into());
        }
        Ok(Some(activation))
    }

    /// The element that gets the text, or `None` while the focus is not where the last click
    /// meant it to be.
    fn target(&self) -> Option<Ax> {
        match &self.clicked {
            Some(clicked) => clicked.receiver(self.pid, self.window_id),
            None => addressed_or_focused(self.pid, self.window_id, self.element),
        }
    }

    /// Prove that text that names no element goes where it was meant to.
    fn settle_clicked(&self) -> Result<(), Refusal> {
        let Some(clicked) = &self.clicked else {
            return Ok(());
        };
        clicked.settle(self.pid, self.window_id).map(drop)
    }

    /// Whether the focus is not known to be where the text was meant to go.
    fn is_elsewhere(&self) -> bool {
        self.clicked
            .as_ref()
            .is_some_and(|clicked| !clicked.is_met_by(clicked.focus(self.pid, self.window_id)))
    }

    /// The target field's `AXValue`; without an element the focused one's, when it is the window's.
    fn read_value(&self) -> Option<String> {
        let element = self.target()?;
        unsafe { copy_string_attr(*element, "AXValue") }
    }

    /// Whether a result may quote `shown`, read from the target field. The focus can have moved
    /// since, so the field that is checked must still show it.
    fn may_quote(&self, shown: &str) -> bool {
        let Some(element) = self.target() else {
            return false;
        };
        let read = |name| unsafe { read_string(*element, name) };
        known_not_secure(read("AXRole"), read("AXSubrole"))
            && read("AXValue")
                .flatten()
                .is_some_and(|value| value.contains(shown))
    }

    fn in_web_area(&self) -> bool {
        let clicked = self.clicked.as_ref().and_then(|_| self.target());
        let element = clicked.as_ref().map(|element| **element as usize);
        target_in_web_area(self.pid, element.or(self.element), self.window_id)
    }

    /// Focus the element and confirm it: keys go to whatever has the focus. The write is repeated
    /// for up to 200 ms, since AppKit can put the remembered first responder over it.
    fn focus(&self) -> anyhow::Result<()> {
        self.settle_clicked()?;
        ax_actions::with_confirmed_key_focus(
            self.pid,
            self.element,
            |ptr| {
                let _ = ax_actions::focus_element(ptr);
                Ok(())
            },
            |ptr| ax_actions::element_has_keyboard_focus(self.pid, ptr),
            || Ok(()),
        )
    }
}

/// The element an AX insert writes to, or `None` when only keys can deliver. Keys to a focus that
/// is no text input drive the view (Finder's type-to-select), so that is refused.
fn ax_insert_target(
    insert: &Insert,
    explicit_target: bool,
    key_window_confirmed: bool,
) -> Result<Option<Ax>, Refusal> {
    let &Insert { pid, window_id, .. } = insert;
    let target = insert.target();
    if let Some(wid) = window_id.filter(|_| !explicit_target) {
        let unfocused = |focused| no_text_input((pid, wid), focused);
        // A sheet the Open and Save Panel Service draws has its field in that
        // process, so the service's focus counts, not the app's.
        if crate::windows::PanelRoute::find(pid, window_id, true)
            .is_some_and(|route| panel_focus_may_take_text(route.recipient))
        {
            return Ok(None);
        }
        let browses_items = matches!(&*bundle_id_of(pid), "com.apple.finder" | "com.apple.dock");
        let window_takes_keys = key_window_confirmed && !browses_items;
        let Some(element) = &target else {
            // The window is the confirmed key window but reports no focus: post
            // the keys to it, as press_key does.
            return window_takes_keys
                .then_some(None)
                .ok_or_else(|| unfocused(false));
        };
        let role = unsafe { copy_string_attr(**element, "AXRole") }.unwrap_or_default();
        if !unsafe { focused_accepts_text(**element, &role) } {
            // A canvas window has no AX insertion target; keep its caret.
            if role == "AXWindow"
                && window_takes_keys
                && unsafe { shows_only_its_buttons(**element) }
            {
                return Ok(None);
            }
            if (browses_items || !is_editor_surface_role(&role))
                && !target_in_web_area(pid, Some(**element as usize), window_id)
            {
                return Err(unfocused(true));
            }
        }
    }
    // LibreOffice's VCL aborts on an `AXSelectedText` write (#7552) and takes keys instead.
    use crate::input::pointer_toolkit::{detect, PointerReadingToolkit};
    Ok(target.filter(|_| detect(pid) != Some(PointerReadingToolkit::Vcl)))
}

/// `Some`: report this outcome, since keys could insert the text a second time.
/// `None`: nothing landed.
fn ax_insert(
    insert: &Insert,
    text: &str,
    element: AXUIElementRef,
    before: Option<&str>,
    may_send_return: bool,
) -> anyhow::Result<Option<Typed>> {
    let pid = insert.pid;
    let read = |name| unsafe { copy_string_attr(element, name) };
    let role = read("AXRole").unwrap_or_default();
    let title = read("AXTitle").unwrap_or_default();
    let element_name = ElementName { role, label: title };
    let role = &element_name.role;
    let submit_line = may_send_return
        .then(|| single_line_submit_body(role, text))
        .flatten();
    let line = submit_line.unwrap_or(text);
    // What a full insert of the line must leave in the field, from the value
    // and selection read just before the write.
    let pre_write = submit_line.and_then(|_| read("AXValue"));
    let selection = unsafe { selected_range(element) };
    let expected = pre_write.as_deref().and_then(|value| {
        let (location, length) = selection?;
        replace_utf16_range(value, location, length, line)
    });

    let err = unsafe { set_string_attr(element, "AXSelectedText", line) };
    let after = read("AXValue");
    let changes_value = selection.is_some_and(|range| {
        range.1 == 0 || before.is_some_and(|value| kept_value(value, range, line).is_some())
    });
    let progress = (err == kAXErrorSuccess)
        .then(|| ax_insert_progress(before, after.as_deref(), line, changes_value));
    let done = |verified, delivered_chars, notes: Vec<Cow<'static, str>>| {
        Ok(Some(Typed {
            element: Some(element_name.clone()),
            notes,
            ..Typed::new(Via::Ax("AXSelectedText"), (verified, delivered_chars))
        }))
    };
    let withheld = |why: &str| format!("Return was not sent, because {why}.").into();

    if progress == Some(TypedProgress::Complete) {
        // An AX insert bypasses NSTextView's edit model, so a document is not
        // marked edited and would never save the new text (DS-07).
        let document =
            unsafe { crate::document_edit::ensure_marked_after_ax_write(pid, element, false) };
        let mut notes: Vec<Cow<'static, str>> =
            document.note().map(Cow::from).into_iter().collect();
        if submit_line.is_some() {
            // Return reaches whichever field has focus, so it goes out only when
            // the read-back proves the whole line landed and the field is focused.
            let landed = submit_read_back_matches(
                pre_write.as_deref(),
                expected.as_deref(),
                after.as_deref(),
            );
            let focused = landed && {
                let _ = ax_actions::focus_element(element as usize);
                ax_actions::element_has_keyboard_focus(pid, element as usize)
            };
            if !focused {
                let why = if landed {
                    "the field does not hold the keyboard focus"
                } else {
                    "the field did not read back the inserted line"
                };
                let delivered = landed.then(|| line.chars().count());
                return done(false, delivered, vec![withheld(why)]);
            }
            keyboard::type_text_with_delay(pid, "\n", 0)?;
            notes.push("Return was sent after the text.".into());
        }
        return done(true, Some(insert.chars), notes);
    }
    // Part of the line may have landed, so typing it again as keys (with its
    // Return) could submit a mangled value.
    if submit_line.is_some()
        && progress.is_some()
        && !write_left_field_untouched(pre_write.as_deref(), after.as_deref())
    {
        let why = "the field did not read back the inserted line";
        return done(false, None, vec![withheld(why)]);
    }
    let applies_late = || {
        target_in_web_area(pid, Some(element as usize), insert.window_id)
            && applies_write_before_axvalue_updates(&bundle_id_of(pid))
    };
    match progress {
        Some(TypedProgress::Partial(delivered)) => done(false, Some(delivered), Vec::new()),
        Some(TypedProgress::Changed | TypedProgress::Complete) => done(false, None, Vec::new()),
        // It may have landed where accessibility cannot see it yet: keys would insert it again.
        Some(_) if applies_late() => {
            let mut notes = vec![Cow::from(notes::SHOWS_LATER)];
            if submit_line.is_some() {
                notes.push(withheld("the page does not show the line yet"));
            }
            done(false, None, notes)
        }
        _ => {
            tracing::debug!(role, err, "AX write did not land; typing keys");
            Ok(None)
        }
    }
}

impl Insert {
    /// # Safety
    /// The insert's element must be live.
    unsafe fn into_kitty(self, text: &str) -> Option<Typed> {
        let view = kitty_text_view(&self)?;
        kitty_delivery(
            &AxWait::arm(self.pid, &[AxSignal::ValueChanged]),
            || copy_string_attr(*view, "AXValue"),
            || set_string_attr(*view, "AXValue", text),
            text,
        )
    }
}

/// Background text for kitty: an `AXValue` write, which it commits to the pty. `None` when AX
/// refused it outright; an error that could follow an applied write is reported as unverified.
fn kitty_delivery(
    wait: &AxWait,
    value: impl Fn() -> Option<String>,
    write: impl FnOnce() -> crate::ax::bindings::AXError,
    text: &str,
) -> Option<Typed> {
    let before = value();
    let err = write();
    if ax_value_write_refused(err) {
        return None;
    }
    // From a blank line, or after an indeterminate error, the focus alone can expose the text.
    let confirmable =
        err == kAXErrorSuccess && before.as_deref().is_some_and(|before| !before.is_empty());
    let landed = confirmable
        && wait
            .until(AX_VALUE_ECHO_TIMEOUT, |_| {
                ax_value_insert_landed(before.as_deref(), value().as_deref(), text).then_some(())
            })
            .is_some();
    let delivered = landed.then(|| text.chars().count());
    Some(Typed::new(Via::Ax("AXValue"), (landed, delivered)))
}

/// Whether AX refused an attribute write before the app could apply it.
fn ax_value_write_refused(err: crate::ax::bindings::AXError) -> bool {
    use crate::ax::bindings::{
        kAXErrorAPIDisabled, kAXErrorAttributeUnsupported, kAXErrorIllegalArgument,
        kAXErrorInvalidUIElement,
    };
    [
        kAXErrorAttributeUnsupported,
        kAXErrorIllegalArgument,
        kAXErrorInvalidUIElement,
        kAXErrorAPIDisabled,
    ]
    .contains(&err)
}

/// kitty's `AXValue` is the line at its cursor, only while focused: the insert landed when that
/// line, readable before, holds one more copy of the text.
fn ax_value_insert_landed(before: Option<&str>, after: Option<&str>, text: &str) -> bool {
    let (Some(before), Some(after)) = (before, after) else {
        return false;
    };
    !before.is_empty() && after.matches(text).count() > before.matches(text).count()
}

/// kitty's text view: the addressed element, the focused one, else the window's first text area.
unsafe fn kitty_text_view(insert: &Insert) -> Option<Ax> {
    use crate::ax::bindings::{copy_children, window_of_app};

    let pid = insert.pid;
    if insert.element.is_some() || insert.window_id.is_none() {
        if let Some(element) = addressed_or_focused(pid, None, insert.element) {
            return Some(element);
        }
    }
    let window_id = insert.window_id.or_else(|| app_window_id(pid))?;
    let is_text_area =
        |element: &Ax| copy_string_attr(**element, "AXRole").as_deref() == Some("AXTextArea");
    focused_element_in_window(pid, window_id)
        .filter(is_text_area)
        .or_else(|| {
            let window = window_of_app(*Ax::app(pid)?, pid, window_id)?;
            copy_children(*window).into_iter().find(is_text_area)
        })
}

/// `pid`'s focused window, else its main window: an app that is not active
/// reports no focused element but still names these windows.
unsafe fn app_window_id(pid: i32) -> Option<u32> {
    use crate::ax::bindings::{ax_get_window_id, copy_element_attr};

    let app = Ax::app(pid)?;
    let window = copy_element_attr(*app, "AXFocusedWindow")
        .or_else(|| copy_element_attr(*app, "AXMainWindow"))?;
    ax_get_window_id(*window)
}

/// Whether a focused element takes typed text: a text role, or any with a text selection.
unsafe fn focused_accepts_text(element: AXUIElementRef, role: &str) -> bool {
    is_text_input_role(role) || copy_range_attr(element, SELECTED_RANGE).is_some()
}

/// The line before a final Return in a single-line field. The field drops the newline, so the
/// insert can't be read back whole and typing it again would double it: the line is inserted alone,
/// and Return is its own key.
fn single_line_submit_body<'a>(role: &str, text: &'a str) -> Option<&'a str> {
    if !matches!(role, "AXTextField" | "AXSearchField" | "AXComboBox") {
        return None;
    }
    let body = text
        .strip_suffix("\r\n")
        .or_else(|| text.strip_suffix(['\n', '\r']))?;
    (!body.is_empty() && !body.contains(['\n', '\r', '\t'])).then_some(body)
}

/// The selection of a text element as a UTF-16 `(location, length)`.
unsafe fn selected_range(element: AXUIElementRef) -> Option<(usize, usize)> {
    let (location, length) = copy_range_attr(element, SELECTED_RANGE)?;
    Some((
        usize::try_from(location).ok()?,
        usize::try_from(length).ok()?,
    ))
}

/// Whether the read-back proves the line landed: it is the expected value, and differs from before.
fn submit_read_back_matches(
    pre_write: Option<&str>,
    expected: Option<&str>,
    after: Option<&str>,
) -> bool {
    match (pre_write, expected, after) {
        (Some(pre), Some(expected), Some(after)) => after == expected && expected != pre,
        _ => false,
    }
}

/// Whether an accepted AX write provably left the field as it was: both values
/// readable and equal. Only then is typing the line as keys safe.
fn write_left_field_untouched(pre_write: Option<&str>, after: Option<&str>) -> bool {
    matches!((pre_write, after), (Some(p), Some(a)) if p == a)
}

/// `value` with the UTF-16 range `location..location + length` replaced by
/// `body`, or `None` when the range is outside `value` or splits a character.
fn replace_utf16_range(value: &str, location: usize, length: usize, body: &str) -> Option<String> {
    let units: Vec<u16> = value.encode_utf16().collect();
    let end = location.checked_add(length)?;
    if end > units.len() {
        return None;
    }
    let head = String::from_utf16(&units[..location]).ok()?;
    let tail = String::from_utf16(&units[end..]).ok()?;
    Some(format!("{head}{body}{tail}"))
}

/// What stays of `value` when `text` replaces the UTF-16 selection `(location, length)`. `None`
/// when that leaves the value as it is, so a read-back can't tell, or the range is not in `value`.
fn kept_value(value: &str, (location, length): (usize, usize), text: &str) -> Option<Kept> {
    let units: Vec<u16> = value.encode_utf16().collect();
    let side = |range| String::from_utf16(units.get(range)?).ok();
    let head = side(0..location)?;
    let tail = side(location.checked_add(length)?..units.len())?;
    (format!("{head}{text}{tail}") != value).then_some(Kept { head, tail })
}

pub(crate) fn is_text_input_role(role: &str) -> bool {
    matches!(
        role,
        "AXTextField" | "AXTextArea" | "AXComboBox" | "AXSearchField"
    )
}

/// Roles of a focused editing surface that is no text field, such as a spreadsheet cell or a
/// document canvas. In lists and outlines typed keys move the selection.
fn is_editor_surface_role(role: &str) -> bool {
    matches!(
        role,
        "AXLayoutArea" | "AXLayoutItem" | "AXScrollArea" | "AXTable" | "AXCell" | "AXGroup"
    )
}

/// Whether a window has nothing but its title bar buttons for accessibility, as a custom editor's
/// can (#8690).
///
/// # Safety
/// `window` must be a live AX window.
unsafe fn shows_only_its_buttons(window: AXUIElementRef) -> bool {
    crate::ax::bindings::copy_children_checked(window).is_ok_and(|children| {
        children.iter().all(|child| {
            matches!(
                copy_string_attr(**child, "AXSubrole").as_deref(),
                Some("AXCloseButton" | "AXMinimizeButton" | "AXZoomButton" | "AXFullScreenButton")
            )
        })
    })
}

fn bundle_id_of(pid: i32) -> String {
    crate::apps::bundle_id_for_pid(pid).unwrap_or_default()
}

/// Whether a panel service may get typed keys: only a focus known not to take text refuses.
fn panel_focus_may_take_text(recipient: i32) -> bool {
    crate::ax::bindings::focused_element_of_pid(recipient).is_none_or(|element| unsafe {
        let role = copy_string_attr(*element, "AXRole").unwrap_or_default();
        focused_accepts_text(*element, &role)
    })
}

const NO_FOCUSED_TEXT_INPUT: &str = "no_focused_text_input";

/// Typed keys would act on the window instead (in Finder they move the
/// selection by type-to-select).
fn no_text_input((pid, wid): (i32, u32), something_focused: bool) -> Refusal {
    let what = if something_focused {
        "the focused element of the window is not a text input"
    } else {
        "no element of the window has the keyboard focus"
    };
    Refusal::new(RefusalCode::BackgroundUnavailable, what)
        .reason(NO_FOCUSED_TEXT_INPUT)
        .escalate(EscalationKind::RetryWithPixelTarget)
        .target(pid as u32, u64::from(wid))
}

/// A page's own field is out of reach here.
pub(super) const BROWSER_PAGE: &str =
    "This is a web browser page: use the browser tools, starting \
     with get_browser_state.";

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ax::bindings;
    use std::cell::Cell;

    /// A kitty view that reads `before`, then "$ git status", whose writes return `error`; and its
    /// reads.
    fn kitty(error: bindings::AXError, before: &str) -> (Option<Typed>, usize) {
        let (written, reads) = (Cell::new(false), Cell::new(0));
        let value = || {
            reads.set(reads.get() + 1);
            Some(
                if written.get() {
                    "$ git status"
                } else {
                    before
                }
                .to_owned(),
            )
        };
        let write = || {
            written.set(true);
            error
        };
        let typed = kitty_delivery(&AxWait::arm(0, &[]), value, write, "git status");
        (typed, reads.get())
    }

    /// A line that only became readable proves nothing, and keys follow only a write AX refused
    /// outright.
    #[test]
    fn a_kitty_write_is_verified_by_its_read_back_or_not_repeated() {
        const CANNOT_COMPLETE: bindings::AXError = -25204;
        let typed = kitty(kAXErrorSuccess, "$ ").0.expect("a completed write");
        assert!(typed.verified);
        assert_eq!(typed.delivered_chars, Some(10));
        for (error, before) in [
            (kAXErrorSuccess, ""),
            (CANNOT_COMPLETE, "$ "),
            (bindings::kAXErrorFailure, "$ "),
        ] {
            let (typed, reads) = kitty(error, before);
            let typed = typed.expect("no keys");
            assert_eq!((typed.verified, typed.delivered_chars), (false, None));
            assert_eq!(reads, 1, "error {error} awaits no read-back");
        }
        for error in [
            bindings::kAXErrorAttributeUnsupported,
            bindings::kAXErrorIllegalArgument,
            bindings::kAXErrorInvalidUIElement,
            bindings::kAXErrorAPIDisabled,
        ] {
            assert!(kitty(error, "").0.is_none(), "error {error}");
        }
    }

    #[test]
    fn a_kitty_insert_lands_only_when_its_line_changed_to_hold_the_text() {
        for (before, after, landed) in [
            (Some("$ "), Some("$ ls"), true),
            (Some("$ ls\n$ "), Some("$ ls\n$ ls"), true),
            (Some("$ ls"), Some("$ ls"), false),
            (Some(""), Some("$ ls"), false),
            (Some("$ ls\n$ "), Some("$ ls\n$ pwd"), false),
            (None, None, false),
        ] {
            assert_eq!(ax_value_insert_landed(before, after, "ls"), landed);
        }
    }

    #[test]
    fn editor_surfaces_take_keys_but_lists_do_not() {
        for role in ["AXLayoutArea", "AXScrollArea", "AXTable", "AXCell"] {
            assert!(is_editor_surface_role(role), "{role}");
        }
        for role in ["AXOutline", "AXList", "AXRow", "AXButton", ""] {
            assert!(!is_editor_surface_role(role) && !is_text_input_role(role));
        }
    }

    #[test]
    fn a_browser_field_refuses_only_background_submits() {
        assert!(browser_field_submits(true, "file:///tmp/report.log\n"));
        assert!(browser_field_submits(true, "a\rb"));
        assert!(!browser_field_submits(true, "example.com"));
        assert!(!browser_field_submits(false, "example.com\n"));
    }

    #[test]
    fn only_a_non_frontmost_chromium_browser_forces_per_character_unicode() {
        for id in [
            "com.google.Chrome.canary",
            "org.chromium.Chromium",
            "com.brave.Browser",
            "com.microsoft.edgemac",
            "com.vivaldi.Vivaldi",
            "com.operasoftware.Opera",
        ] {
            assert!(needs_single_characters(id, false, || false), "{id}");
            assert!(!needs_single_characters(id, false, || true), "{id}");
            assert!(!needs_single_characters(id, true, || false), "{id}");
        }
        for id in [
            "com.github.Electron",
            "com.apple.Safari",
            "org.mozilla.firefox",
            "",
        ] {
            assert!(!needs_single_characters(id, false, || panic!("{id}")));
        }
    }

    /// Finder's type-to-select once moved the selection, so that the next
    /// Return renamed the wrong file.
    #[test]
    fn untargeted_text_without_a_focused_text_input_is_refused() {
        let insert = Insert {
            pid: -1,
            chars: 1,
            delay_ms: 0,
            element: None,
            window_id: Some(7),
            terminal: false,
            clicked: None,
        };
        let refused = ax_insert_target(&insert, false, false).unwrap_err();
        let fault = refused.fault().unwrap();
        assert_eq!(fault.reason, Some(NO_FOCUSED_TEXT_INPUT));
        assert_eq!(fault.target, (Some(-1i32 as u32), Some(7)));
        assert!(ax_insert_target(&insert, true, false).unwrap().is_none());
    }

    #[test]
    fn synthesis_is_refused_just_past_the_transport_safe_boundary() {
        assert!(synthesis_budget(false, 6_125, 0).is_ok());
        let refused = synthesis_budget(false, 6_126, 0).unwrap_err();
        assert!(refused.is(RefusalCode::InvalidArguments));
        assert!(refused.to_string().contains("at most 6125"), "{refused}");
        assert!(synthesis_budget(true, 6_125, 0).is_err());
    }

    /// Firefox took a write and showed it a moment later; typing it as keys
    /// too left "plain-17plain-17" in the field (#5383, #6269).
    #[test]
    fn a_gecko_page_shows_an_accepted_write_late() {
        for gecko in ["org.mozilla.nightly", "app.zen-browser.zen"] {
            assert!(applies_write_before_axvalue_updates(gecko), "{gecko}");
        }
        for other in ["com.google.Chrome", "com.apple.Safari", ""] {
            assert!(!applies_write_before_axvalue_updates(other), "{other}");
        }
    }

    /// Partial writes that happen to read as "complete" differ from what a
    /// full insert leaves.
    #[test]
    fn submit_needs_the_read_back_to_equal_the_full_insert() {
        for (value, location, length, line, full) in [
            ("https://a.test/", 0, 15, "b.test", Some("b.test")),
            ("fo", 2, 0, "foo", Some("fofoo")),
            ("ab", 1, 0, "X", Some("aXb")),
            // UTF-16 ranges: an emoji is two units.
            ("\u{1F600}b", 2, 1, "c", Some("\u{1F600}c")),
            ("\u{1F600}", 1, 0, "c", None),
            ("ab", 1, 5, "c", None),
        ] {
            let expected = replace_utf16_range(value, location, length, line);
            assert_eq!(expected.as_deref(), full);
        }
        let landed = submit_read_back_matches;
        assert!(landed(Some(""), Some("a.test"), Some("a.test")));
        assert!(!landed(Some("foo"), Some("foo"), Some("foo")), "a no-op");
        assert!(!landed(Some("fo"), Some("fofoo"), Some("foo")));
        assert!(!landed(None, Some("x"), Some("x")));

        let untouched = write_left_field_untouched;
        assert!(untouched(Some("abc"), Some("abc")));
        assert!(!untouched(Some("abc"), Some("f")));
        // A partial write cannot be ruled out.
        assert!(!untouched(None, Some("abc")) && !untouched(Some("abc"), None));
    }

    /// Equal text typed over a selection leaves the value as it was, so only then may an unchanged
    /// value count as delivered.
    #[test]
    fn typing_keeps_the_value_around_the_selection() {
        for (value, selection, text, kept) in [
            ("say hello", (9, 0), "hello", Some(("say hello", ""))),
            ("say hello", (2, 0), "hello", Some(("sa", "y hello"))),
            ("say hello", (0, 3), "hello", Some(("", " hello"))),
            ("say hello", (0, 9), "hello", Some(("", ""))),
            ("say hello", (4, 5), "hello", None),
            ("hello", (0, 5), "hello", None),
            ("\u{1F600}hello", (0, 2), "hello", Some(("", "hello"))),
            ("\u{1F600}hello", (1, 0), "hello", None),
            ("hello", (9, 0), "hello", None),
        ] {
            assert_eq!(
                kept_value(value, selection, text),
                kept.map(|(head, tail)| Kept {
                    head: head.to_owned(),
                    tail: tail.to_owned(),
                }),
                "{text:?} over {selection:?} of {value:?}"
            );
        }
    }

    #[test]
    fn single_line_fields_split_off_one_trailing_return() {
        for (role, text, expected) in [
            ("AXTextField", "netflix.com\n", Some("netflix.com")),
            ("AXSearchField", "query\r", Some("query")),
            ("AXComboBox", "A1\r\n", Some("A1")),
            ("AXTextField", "netflix.com", None),
            ("AXTextField", "\n", None),
            ("AXTextField", "a\n\n", None),
            ("AXTextField", "a\tb\n", None),
            ("AXTextArea", "line\n", None),
        ] {
            assert_eq!(single_line_submit_body(role, text), expected, "{text:?}");
        }
    }

    #[test]
    fn rewritten_punctuation_is_reported_unverified_with_what_the_field_shows() {
        let shown = "git log \u{2014}oneline";
        let typed = Typed::read_back(Via::Keys, Delivery::Rewritten(shown.to_owned()), |_| true);
        assert!(typed.rewritten && !typed.verified);
        assert_eq!(typed.delivered_chars, None);
        assert_eq!(typed.notes, [REWRITTEN, &notes::reads_back(shown)]);

        let typed = Typed::read_back(Via::Keys, Delivery::Counted((true, Some(3))), |_| {
            unreachable!("only a rewritten text reads the field's role")
        });
        assert!(typed.verified && !typed.rewritten && typed.notes.is_empty());
    }

    #[test]
    fn rewritten_text_is_quoted_only_from_a_field_known_not_to_be_secure() {
        let is = |name: &str| Some(Some(name.to_owned()));
        let (none, failed) = (Some(None), None);
        for (role, subrole, quoted) in [
            (is("AXTextArea"), none.clone(), true),
            (is("AXTextField"), is("AXSearchField"), true),
            (is("AXTextField"), is("AXSecureTextField"), false),
            (is("AXSecureTextField"), none.clone(), false),
            (is("AXTextField"), failed.clone(), false),
            (none.clone(), none.clone(), false),
            (failed, none, false),
        ] {
            let field = format!("{role:?} {subrole:?}");
            let delivery = Delivery::Rewritten("it\u{2019}s".to_owned());
            let typed = Typed::read_back(Via::Keys, delivery, |_| known_not_secure(role, subrole));
            let mut notes = vec![Cow::from(REWRITTEN)];
            notes.extend(quoted.then(|| notes::reads_back("it\u{2019}s").into()));
            assert_eq!(typed.notes, notes, "{field}");
        }
    }

    /// Whether a page took the input does not depend on the front, and a
    /// pixel focus that was tried already is not recommended again.
    #[test]
    fn an_unconfirmed_insert_names_a_route_that_was_not_tried() {
        let echo = |electron, pixel_focused| Unconfirmed::WebEcho {
            electron,
            pixel_focused,
        };
        for (doubt, next) in [
            (
                echo(true, false),
                Some(EscalationKind::RetryWithPixelTarget),
            ),
            (echo(true, true), None),
            (echo(false, true), Some(EscalationKind::RetryWithPageAction)),
            (
                Unconfirmed::Background,
                Some(EscalationKind::RetryWithForegroundDelivery),
            ),
            (Unconfirmed::Foreground, None),
            (Unconfirmed::Terminal, None),
            (Unconfirmed::Elsewhere, None),
            // Typing it again would only double the text.
            (Unconfirmed::Rewritten, None),
        ] {
            assert_eq!(doubt.next().map(|(kind, _)| kind), next, "{doubt:?}");
        }
        assert!(!web_readback_is_untrusted(
            WebAreaClassification::Incomplete
        ));
        let no_focus = WebAreaClassification::WindowFocusUnavailable;
        assert!(web_readback_is_untrusted(no_focus));
    }

    #[test]
    fn target_in_web_area_within_short_circuits_on_cancel_deadline_and_stop() {
        use std::sync::atomic::{AtomicBool, Ordering};

        // Finds `AXWebArea` and stops without inspecting further ancestors.
        let mut parent_reads = 0usize;
        assert_eq!(
            walk_web_area_within(
                0usize,
                MAX_WEB_AREA_DEPTH,
                |&n| Ok(Some(if n == 2 { "AXWebArea" } else { "AXGroup" }.into())),
                |&n| {
                    parent_reads += 1;
                    Ok(Some(n + 1))
                },
            ),
            Ok(true)
        );
        assert_eq!(parent_reads, 2);

        // Stops at `AXWindow` and does not read past `max_depth`.
        assert_eq!(
            walk_web_area_within(
                0usize,
                MAX_WEB_AREA_DEPTH,
                |&n| Ok(Some(if n == 1 { "AXWindow" } else { "AXGroup" }.into())),
                |&n| Ok(Some(n + 1)),
            ),
            Ok(false)
        );
        let mut deep_parent_reads = 0usize;
        assert_eq!(
            walk_web_area_within(
                0usize,
                5,
                |_| Ok(Some("AXGroup".into())),
                |&n| {
                    deep_parent_reads += 1;
                    Ok(Some(n + 1))
                },
            ),
            Ok(false)
        );
        assert_eq!(deep_parent_reads, 4);

        // Cancellation / deadline / `AppUnresponsive` immediately stops the walk.
        let cancel = AtomicBool::new(false);
        let mut hops = 0usize;
        assert_eq!(
            walk_web_area_within(
                0usize,
                MAX_WEB_AREA_DEPTH,
                |&n| {
                    if cancel.load(Ordering::Acquire) {
                        return Err(AxIpcStop::Timeout);
                    }
                    hops += 1;
                    if n == 1 {
                        cancel.store(true, Ordering::Release);
                    }
                    Ok(Some("AXGroup".into()))
                },
                |&n| {
                    if cancel.load(Ordering::Acquire) {
                        return Err(AxIpcStop::Timeout);
                    }
                    Ok(Some(n + 1))
                },
            ),
            Err(AxIpcStop::Timeout)
        );
        assert_eq!(hops, 2);

        let mut unresponsive_hops = 0usize;
        assert_eq!(
            walk_web_area_within(
                0usize,
                MAX_WEB_AREA_DEPTH,
                |&n| {
                    unresponsive_hops += 1;
                    if n == 0 {
                        Err(AxIpcStop::AppUnresponsive)
                    } else {
                        Ok(Some("AXWebArea".into()))
                    }
                },
                |_| panic!("must not read parent after AppUnresponsive"),
            ),
            Err(AxIpcStop::AppUnresponsive)
        );
        assert_eq!(unresponsive_hops, 1);

        // Live wrapper returns `false` immediately on cancel, expired deadline, or null.
        let app = Ax::app(std::process::id() as i32).expect("self AXUIElement");
        let cancelled = AtomicBool::new(true);
        let active = AtomicBool::new(false);
        let expired = Instant::now() - Duration::from_millis(10);
        let future = Instant::now() + Duration::from_secs(5);
        assert!(unsafe { !target_in_web_area_within(*app, Some(future), Some(&cancelled)) });
        assert!(unsafe { !target_in_web_area_within(*app, Some(expired), Some(&active)) });
        assert!(unsafe {
            !target_in_web_area_within(std::ptr::null_mut(), Some(future), Some(&active))
        });
    }
}
