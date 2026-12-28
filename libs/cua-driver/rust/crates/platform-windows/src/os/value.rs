// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_value`: give a control a whole new value, through its native messages
//! or UI Automation, or typed over the old one in front.

use super::{backend::Native, blocking, posted, target::Target};
use crate::{
    focus::{Front, Fronted, Purpose},
    input::{delivery, keyboard, NoActivateGuard},
    uia::text::{self, ValueRefused, ValueSet},
    win32::{combo, edit},
};
use cua_driver_contract::ActionCommit;
use cua_driver_core::os::{act, Sent};
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EvidenceKind},
    os::{
        notes, Aimed, Committed, DeliveryOutcome, FeedSignal, Held, Input, Refusal, RefusalCode,
        Signal, Written,
    },
    pacing,
    typed_text::normalize_newlines,
};
use std::{convert::Infallible, time::Duration};
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GA_ROOT},
};

pub(crate) struct Aim {
    target: Target,
    /// Where a click gives the field the focus, if UI Automation can't.
    at: Option<(i32, i32)>,
    /// Whether `control_set_value` completed a direct write instead of typing.
    direct_write: bool,
}

type Act = Aimed<Native, String, Aim>;

impl Native {
    pub(super) async fn send_value(&self, input: Input<Self, String>) -> Sent {
        let mut act = Aimed::prepare(self, input, Self::value_aim, Self::value_show).await?;
        let written = self.control_set_value(&mut act).await?;
        let sent = match written {
            Written::Done(sent) => sent,
            Written::Accepted(sent) => {
                let os = self.clone();
                let read = cua_driver_core::desktop_state::spawn_blocking(move || {
                    let check = act::confirm_write(
                        sent,
                        &act.input.action,
                        || os.control_read_value(&act),
                        os.watch_value(&act),
                    );
                    (act, check)
                });
                let (returned, sent) = read.await.map_err(Refusal::task)?;
                act = returned;
                sent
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
        let front = self
            .focus_written(&act)
            .then(|| act.front(self, Self::value_front))
            .flatten();
        Ok(act::focus_after_write(self, front, sent, move |os, guard| {
            os.control_focus(&Held::Front(guard), &act)
        })
        .await)
    }
    fn retype(&self, held: &Held<'_, Fronted, Infallible>, act: &Act) -> Sent {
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
        .retype(&act.input.action, self.typed_by(held), mode, || None)
    }

    async fn value_aim(&self, input: &Input<Self, String>) -> Result<Aim, Refusal> {
        let target = Target::of(input).await?;
        let uia = target.element().is_some_and(|element| element.is_uia());
        if uia
            && input.call.delivery.is_background()
            && delivery::chromium_window_is_occluded(target.hwnd)
        {
            return Err(delivery::chromium_occluded(target.hwnd));
        }
        target.refuse_unready(true).await?;
        if !uia {
            return Err(no_route(&target, "an MSAA element takes no value"));
        }
        Ok(Aim {
            target,
            at: None,
            direct_write: false,
        })
    }

    /// The viewer can see *where* the agent is acting, as for a click.
    async fn value_show(&self, act: &Act) {
        let target = &act.aim.target;
        self.pin(&act.input.call, target.hwnd);
        self.glide(&act.input.call, center(target));
    }

    fn value_front(&self, act: &Act) -> Option<Front> {
        act.aim.target.front(Purpose::Keys)
    }
}

fn center(target: &Target) -> (i32, i32) {
    target.element().map_or((0, 0), |element| element.center)
}

fn no_route(target: &Target, why: impl Into<std::borrow::Cow<'static, str>>) -> Refusal {
    target.refusal(RefusalCode::SetValueUnavailable, why)
}

impl Native {
    async fn control_set_value(&self, act: &mut Act) -> Result<Written, Refusal> {
        let (target, mode) = (act.aim.target.clone(), act.input.call.delivery);
        // A WPF/XAML automation peer calls UIElement.Focus() →
        // SetForegroundWindow during ValuePattern.SetValue. WS_EX_NOACTIVATE on
        // the target makes that a no-op while the value is still set. Held
        // across the whole write.
        let still = if mode.is_background() {
            Some(target.hold_inactive().await?)
        } else {
            None
        };
        target.refuse_blocked()?;
        self.pulse(&act.input.call, center(&target));
        let value = act.input.action.clone();
        let front = mode.is_foreground();
        let (written, at) = blocking(move || write(&target, &value, front, still)).await??;
        act.aim.at = at;
        act.aim.direct_write = !matches!(written, Written::NeedsTyping);
        Ok(written)
    }

    /// Windows has no way to type into one field of a window behind another:
    /// only a call that may take the front types a value.
    async fn hold_keys<J>(&self, act: Act, _job: J) -> Result<DeliveryOutcome, Refusal>
    where
        J: FnOnce(&Infallible, &Act) -> Result<DeliveryOutcome, Refusal> + Send + 'static,
    {
        Err(no_route(
            &act.aim.target,
            "it takes its value from keys alone",
        ))
    }

    fn typed_by(&self, _held: &Held<'_, Fronted, Infallible>) -> ActionTransport {
        ActionTransport::WindowsSendInput
    }

    fn focus_written(&self, act: &Act) -> bool {
        act.aim.direct_write
    }

    fn control_focus(
        &self,
        held: &Held<'_, Fronted, Infallible>,
        act: &Act,
    ) -> Result<(), Refusal> {
        let front = front(held);
        if act.aim.direct_write {
            act.aim.target.focus_without_click(front)
        } else {
            act.aim.target.focus(front, act.aim.at)
        }
    }

    fn control_read_value(&self, act: &Act) -> Option<String> {
        let shown = text::read_element_value(act.aim.target.element()?)?;
        // Controls store a line break as CR, LF or both.
        Some(if act.input.action.contains('\r') {
            shown
        } else {
            normalize_newlines(&shown)
        })
    }

    /// The desktop feed does not report a value, so it is read each tick too.
    fn watch_value(&self, _act: &Act) -> Signal {
        let tick = Duration::from_millis(20);
        let mut signal = FeedSignal::arm(tick, tick);
        Box::new(move |limit| signal.wait(limit))
    }

    fn select_value(
        &self,
        held: &Held<'_, Fronted, Infallible>,
        _act: &Act,
    ) -> Result<(), Refusal> {
        keyboard::send_key(front(held), "a", &["ctrl".to_owned()], || Ok(()))
    }

    fn keys_reach(&self, act: &Act) -> bool {
        let element = act.aim.target.element();
        element.and_then(|element| element.element_has_keyboard_focus()) == Some(true)
    }

    fn send_text_chunk(
        &self,
        held: &Held<'_, Fronted, Infallible>,
        _act: &Act,
        text: &str,
    ) -> Result<(), Refusal> {
        keyboard::send_text(front(held), text, pacing::DEFAULT_DELAY_MS, || Ok(()))
    }

    fn delete_selection(
        &self,
        held: &Held<'_, Fronted, Infallible>,
        _act: &Act,
    ) -> Result<(), Refusal> {
        keyboard::send_key(front(held), "delete", &[], || Ok(()))
    }

    /// Enter or Tab could submit a form or move on, so the edit stays open.
    fn commit_value(
        &self,
        _held: &Held<'_, Fronted, Infallible>,
        _act: &Act,
    ) -> Result<Committed, Refusal> {
        Ok(Committed {
            state: Some(ActionCommit::Unproven),
            why: Some("the field still has the focus, and some apps wait until it loses it".into()),
        })
    }
}

fn front<'a>(held: &Held<'a, Fronted, Infallible>) -> &'a Fronted {
    match held {
        Held::Front(front) => front,
        Held::Behind(never) => match **never {},
    }
}

/// Write the value without keys. The point is where a click focuses a control
/// that takes keys alone.
fn write(
    target: &Target,
    value: &str,
    foreground: bool,
    _still: Option<NoActivateGuard>,
) -> Result<(Written, Option<(i32, i32)>), Refusal> {
    let element = target.element().expect("set_value names an element");
    // A native Win32 combo box (or its edit field): select the option and
    // notify the app the way the control does. A UIA value write would only
    // change the displayed text.
    let native = text::native_handle(element);
    if let Some(combo) = native.and_then(combo::combo_for_window) {
        let write = combo::set_value(combo, value)?;
        return Ok((Written::Done(combo_outcome(value, combo, write)?), None));
    }
    // A native Win32 edit (classic Notepad, dialogs, WinForms text boxes):
    // replace its text the way typing does, so the app is told and a multiline
    // edit whose UIA proxy refuses the value write still takes it (#7713).
    if let Some(edit) = native.and_then(edit::edit_for_window) {
        if edit.read_only {
            return Err(no_route(target, "the edit control is read-only"));
        }
        let write = edit::set_value(edit, value)?;
        return Ok((Written::Done(edit_outcome(value, edit, write)?), None));
    }
    // Nothing shows that the provider kept its window back.
    let mode = if foreground {
        ActualDelivery::Foreground
    } else {
        ActualDelivery::Unknown
    };
    let sent = |mode| DeliveryOutcome::sent(ActionTransport::WindowsUiaValue, mode);
    let in_front = foreground && target_is_foreground(target.hwnd);
    let shield = crate::value_focus::should_shield_value_write(foreground, in_front);
    let written = match text::set(element, target.hwnd, value, shield) {
        // Chromium echoes the write whether or not the page took it, so a
        // read-back proves nothing there.
        Ok(ValueSet::ValuePattern)
            if element.in_web_content || crate::input::is_chromium_target_window(target.hwnd) =>
        {
            Written::Done(sent(mode).by("UIA ValuePattern"))
        }
        Ok(ValueSet::ValuePattern) => Written::Accepted(sent(mode).by("UIA ValuePattern")),
        Ok(ValueSet::RangeValuePattern) => {
            Written::Accepted(sent(mode).by("UIA RangeValuePattern"))
        }
        Ok(ValueSet::ComboBox) => {
            let mode = if foreground {
                ActualDelivery::Foreground
            } else {
                ActualDelivery::Background
            };
            let shown = "The combo box shows the text, but no option was chosen: click it to \
                         choose one.";
            Written::Done(sent(mode).by("UIA ValuePattern").note(shown))
        }
        Err(ValueRefused::NoRoute(_)) if foreground && text::takes_typing(element) => {
            return Ok((Written::NeedsTyping, target.onscreen(element.center).ok()));
        }
        Err(ValueRefused::NoRoute(why)) => return Err(no_route(target, why)),
        Err(ValueRefused::Failed(refusal)) => return Err(refusal),
    };
    Ok((written, None))
}

fn target_is_foreground(hwnd: u64) -> bool {
    let front = unsafe { GetForegroundWindow() };
    !front.0.is_null() && root_hwnd(front) == root_hwnd(HWND(hwnd as *mut _))
}

fn root_hwnd(hwnd: HWND) -> HWND {
    let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
    if root.0.is_null() {
        hwnd
    } else {
        root
    }
}

fn reads_back(what: &str, seen: &str, unchanged: bool) -> String {
    if unchanged {
        format!("the {what} already read '{seen}'; nothing was sent")
    } else {
        format!("the {what} reads back '{seen}'")
    }
}

fn edit_outcome(
    value: &str,
    edit: edit::Edit,
    write: edit::EditWrite,
) -> Result<DeliveryOutcome, Refusal> {
    let verified = edit::write_verified(&write, value, edit.multiline);
    let seen = write.readback.unwrap_or_default();
    if !verified {
        // The edit took only part of the value (its text limit truncates
        // EM_REPLACESEL), or something else changed it. The old text is gone
        // either way, so this is a failure, not a success with a caveat.
        let detail = format!("the edit control reads {seen:?} after the write");
        return Err(Refusal::uncertain(detail).reason("write_not_applied"));
    }
    let detail = reads_back("edit control", &seen, write.unchanged);
    Ok(posted()
        .detail("EM_REPLACESEL, EN_CHANGE")
        .verified(EvidenceKind::ValueReadback, detail))
}

fn combo_outcome(
    value: &str,
    combo: combo::Combo,
    write: combo::ComboWrite,
) -> Result<DeliveryOutcome, Refusal> {
    let verified = combo::write_verified(&write, value);
    let (selected, unchanged, text) = match write {
        combo::ComboWrite::NoSuchOption { options } => {
            let detail = format!("no option is {value:?}; the options are {options:?}");
            let refusal = Refusal::new(RefusalCode::InvalidArguments, detail);
            return Err(refusal.reason("option_not_found"));
        }
        combo::ComboWrite::Applied {
            selected,
            unchanged,
            readback_text,
            ..
        } => (selected, unchanged, readback_text),
    };
    let seen = text.unwrap_or_default();
    let sent = posted().detail(match (combo.editable, selected) {
        (false, _) => "CB_SETCURSEL, then CBN_SELENDOK and CBN_SELCHANGE to the app",
        (true, Some(_)) => {
            "typed into its edit field, then CB_SETCURSEL with CBN_SELENDOK and CBN_SELCHANGE \
             to the app"
        }
        (true, None) => "typed into its edit field (the app gets CBN_EDITCHANGE)",
    });
    Ok(if verified {
        let detail = reads_back("combo box", &seen, unchanged);
        sent.verified(EvidenceKind::ValueReadback, detail)
    } else {
        sent.note(notes::reads_back(&seen))
    })
}
