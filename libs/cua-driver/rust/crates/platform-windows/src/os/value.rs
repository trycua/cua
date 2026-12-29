// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_value`: give a control a whole new value, through its native messages
//! or UI Automation, or typed over the old one in front.

use super::{blocking, posted, target::Target, Native};
use crate::{
    focus::{foreground_refused, Front, Fronted, Purpose},
    input::{delivery, keyboard, NoActivateGuard},
    uia::text::{self, ValueRefused, ValueSet},
    win32::{combo, edit},
};
use cua_driver_contract::ActionCommit;
use cua_driver_core::os::{act, Sent};
use cua_driver_core::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, EvidenceKind},
    desktop_state::Dispatch,
    os::{
        notes, Aimed, Committed, DeliveryOutcome, FeedSignal, Input, Refusal, RefusalCode, Signal,
        Written,
    },
    pacing,
    typed_text::normalize_newlines,
};
use std::{sync::Arc, time::Duration};
use windows::Win32::{
    Foundation::HWND,
    UI::WindowsAndMessaging::{GetAncestor, GetForegroundWindow, GA_ROOT},
};

pub(crate) struct Aim {
    target: Target,
    /// Where a click gives the field the focus, if UI Automation can't.
    at: Option<(i32, i32)>,
    /// Present for a watched File Explorer XAML address-bar write, carrying the
    /// `GetLastInputInfo` timestamp sampled right before the initial write.
    watch: Option<Option<u32>>,
}

type Act = Aimed<Native, String, Aim>;

impl Native {
    pub(super) async fn send_value(&self, input: Input<Self, String>) -> Sent {
        let mut act = Aimed::prepare(self, input, Self::value_aim, Self::value_show).await?;
        let written = self.control_set_value(&mut act).await?;
        let (read, watch_fn) = (Self::control_read_value, Self::watch_value);
        let (act, sent) = act.confirm(self, written, read, watch_fn).await?;
        let Some(sent) = sent else {
            return act
                .deliver(self, Self::value_front, Self::type_behind, Self::retype)
                .await;
        };
        let exact = act.aim.watch.is_some();
        let front = act.front(self, Self::value_front);
        let replaced = sent.record.effect == ActionEffect::SuspectedNoop
            && exact
            && Self::took_focus(&act).await;
        let act = Arc::new(act);
        let aimed = act.clone();
        let sent = act::focus_after_write(self, front, sent, replaced, move |os, guard, sent| {
            let target = &aimed.aim.target;
            let refuse = |why| Err(foreground_refused(guard.hwnd, why));
            if sent.record.effect == ActionEffect::SuspectedNoop {
                if !Self::has_focus(target) {
                    return Ok(());
                }
            } else {
                target.focus_without_click(guard)?;
            }
            if let Some(input_before) = aimed.aim.watch {
                let el = target.element().expect("set_value names an element");
                aimed.keep(os, sent, read, watch_fn, || {
                    text::rewrite_value_pattern(el, &aimed.input.action, || {
                        guard.confirm(guard.hwnd, true)?;
                        if !Self::has_focus(target) {
                            return refuse("the control lost the keyboard focus");
                        }
                        if crate::value_focus::user_input_changed(
                            input_before,
                            crate::focus::last_input(),
                        ) {
                            return refuse("user input occurred while watching the value");
                        }
                        Ok(Dispatch::current().admit()?)
                    })?;
                    let mode = ActualDelivery::Foreground;
                    let out = DeliveryOutcome::sent(ActionTransport::WindowsUiaValue, mode);
                    Ok(Written::Accepted(out.by("UIA ValuePattern")))
                });
                if sent.record.effect != ActionEffect::SuspectedNoop && !Self::has_focus(target) {
                    return refuse("the control lost the keyboard focus while verifying the value");
                }
            }
            Ok(())
        })
        .await;
        if exact
            && sent.record.committed == Some(ActionCommit::Unproven)
            && sent.record.effect == ActionEffect::Confirmed
        {
            let (os, mut reread) = (self.clone(), sent.clone());
            return Ok(blocking(move || {
                act.lost(&os, &mut reread, read, watch_fn, Duration::ZERO);
                reread
            })
            .await
            .unwrap_or(sent));
        }
        Ok(sent)
    }

    fn has_focus(target: &Target) -> bool {
        target
            .element()
            .is_some_and(|e| e.element_has_keyboard_focus() == Some(true))
    }

    async fn took_focus(act: &Act) -> bool {
        let target = act.aim.target.clone();
        blocking(move || target_is_foreground(target.hwnd) && Self::has_focus(&target))
            .await
            .unwrap_or(false)
    }

    fn retype(&self, front: &Fronted, act: &Act) -> Sent {
        act.aim.target.focus(front, act.aim.at)?;
        let key = |name: &str, modifiers: &[String]| {
            keyboard::send_key(front, name, modifiers, || Ok(()))
        };
        act::Edit {
            read: &|| self.control_read_value(act),
            watch: &|| self.watch_value(act),
            ready: &|| {
                act.aim
                    .target
                    .element()
                    .and_then(|e| e.element_has_keyboard_focus())
                    == Some(true)
            },
            select: &|| key("a", &["ctrl".into()]),
            send: &|text| keyboard::send_text(front, text, pacing::DEFAULT_DELAY_MS, || Ok(())),
            delete: &|| key("delete", &[]),
            // Enter or Tab could submit a form or move on. Leave the edit open.
            commit: &|| {
                Ok(Committed {
                    state: Some(ActionCommit::Unproven),
                    why: Some(
                        "the field still has the focus, and some apps wait until it loses it"
                            .into(),
                    ),
                })
            },
        }
        .retype(
            &act.input.action,
            ActionTransport::WindowsSendInput,
            ActualDelivery::Foreground,
            || None,
        )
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
            watch: None,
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
        let (written, at, watch) = blocking(move || {
            let el = target.element().expect("set_value names an element");
            let mut pre_walk_input = None;
            let watch_input = crate::value_focus::should_watch_value_reload(
                front,
                el.in_web_content || crate::input::is_chromium_target_window(target.hwnd),
                || {
                    if !crate::win32::is_explorer_window(target.hwnd) {
                        return false;
                    }
                    pre_walk_input = Some(crate::focus::last_input());
                    el.is_explorer_address_bar()
                },
                || el.element_has_keyboard_focus(),
            )
            .then(|| pre_walk_input.flatten());
            let (written, at) = write(&target, &value, front, still, || {
                let Some(before) = pre_walk_input else {
                    return Ok(());
                };
                if before.is_some() && crate::focus::last_input() != before {
                    return Err(foreground_refused(
                        HWND(target.hwnd as *mut _),
                        "user input occurred before writing the value",
                    ));
                }
                Ok(Dispatch::current().admit()?)
            })?;
            let watch = matches!(written, Written::Accepted(_))
                .then_some(watch_input)
                .flatten();
            let written = match (written, watch) {
                (Written::Accepted(sent), Some(_)) => Written::AcceptedExact(sent),
                (written, _) => written,
            };
            Ok::<_, Refusal>((written, at, watch))
        })
        .await??;
        (act.aim.at, act.aim.watch) = (at, watch);
        Ok(written)
    }

    /// Windows has no way to type into one field of a window behind another:
    /// only a call that may take the front types a value.
    async fn type_behind(&self, act: Act) -> Sent {
        Err(no_route(
            &act.aim.target,
            "it takes its value from keys alone",
        ))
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
}

/// Write the value without keys. The point is where a click focuses a control
/// that takes keys alone.
fn write(
    target: &Target,
    value: &str,
    foreground: bool,
    _still: Option<NoActivateGuard>,
    before_write: impl FnMut() -> Result<(), Refusal>,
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
    let written = match text::set(element, target.hwnd, value, shield, before_write) {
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
