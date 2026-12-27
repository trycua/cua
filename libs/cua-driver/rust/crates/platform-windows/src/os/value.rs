// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_value`: give a control a whole new value, without keys.

use super::{
    backend::Native,
    target::{
        background_guard, pin_overlay_above, refuse_blocked_window, refuse_if_disabled,
        resolve_cursor_key,
    },
};
use crate::uia::text::{ValueRefused, ValueSet};
use crate::win32::{combo, edit};
use cua_driver_core::{
    action_record::{ActionTransport, ActualDelivery, EvidenceKind},
    desktop_state::spawn_blocking,
    os_backend::{DeliveryOutcome, Input, InputFault, Note, Refusal, WriteRoute},
};

impl Native {
    pub(super) async fn write(
        &self,
        input: Input<Self, String>,
    ) -> Result<DeliveryOutcome, Refusal> {
        let Input {
            call,
            action: value,
            pid,
            element,
            ..
        } = input;
        let delivery = call.delivery;
        let (Some(index), Some(hwnd), Some(element)) = element.into_parts(None) else {
            return Err(Refusal::failed(
                "set_value requires an admitted element target.",
            ));
        };
        if element.is_uia()
            && delivery.is_background()
            && crate::input::delivery::chromium_window_is_occluded(hwnd)
        {
            return Err(crate::input::delivery::chromium_occluded(hwnd));
        }
        refuse_if_disabled(pid, Some(hwnd), Some(&element), "set_value").await?;
        if !element.is_uia() {
            let detail = "it is an MSAA element, whose value cannot be written".into();
            return Err(InputFault::NoWriteRoute { index, detail }.into());
        }

        // No-raise guard: a WPF/XAML automation peer calls UIElement.Focus() →
        // SetForegroundWindow during ValuePattern.SetValue. WS_EX_NOACTIVATE on
        // the target makes that a no-op while the value is still set, so a
        // background SetValue can't steal the user's foreground. Held across the
        // whole write. (No-op for delivery_mode:"foreground".)
        let guard = background_guard(Some(hwnd), delivery.is_background()).await?;

        // Glide the agent cursor onto the target element before writing its
        // value, so a value write gets the same visual feedback as a click —
        // the viewer can see *where* the agent is acting. No-op when the
        // overlay is disabled or the element has no cached center.
        let cursor = resolve_cursor_key(&call);
        let (x, y) = (f64::from(element.center.0), f64::from(element.center.1));
        pin_overlay_above(&cursor, hwnd);
        self.state.cursor_registry.aim(&cursor, x, y);
        refuse_blocked_window(pid, hwnd, Some(&element), "set_value")?;
        self.state.cursor_registry.click(&cursor, x, y);

        let write = spawn_blocking(move || {
            let _guard = guard;
            // A native Win32 combo box (or its edit field): select the
            // option and notify the app the way the control does. A UIA
            // value write would only change the displayed text.
            let native = crate::uia::text::native_handle(&element);
            if let Some(combo) = native.and_then(combo::combo_for_window) {
                let write = combo::set_value(combo, &value)?;
                return combo_outcome(index, value, combo, write);
            }
            // A native Win32 edit (classic Notepad, dialogs, WinForms text
            // boxes): replace its text the way typing does, so the app is
            // told and a multiline edit whose UIA proxy refuses the value
            // write still takes it (#7713).
            if let Some(edit) = native.and_then(edit::edit_for_window) {
                let write = edit::set_value(edit, &value).map_err(|error| {
                    Refusal::failed(format!(
                        "set_value: element [{index}] is a native edit control: {error}."
                    ))
                })?;
                return edit_outcome(index, &value, edit, write);
            }
            let written = |mode: ActualDelivery| {
                DeliveryOutcome::sent(ActionTransport::WindowsUiaValue, mode)
            };
            // Nothing shows that the provider kept its window back.
            let mode = if delivery.is_foreground() {
                ActualDelivery::Foreground
            } else {
                ActualDelivery::Unknown
            };
            match crate::uia::text::set(&element, hwnd, &value) {
                Ok(ValueSet::ValuePattern) => Ok(written(mode).by("UIA ValuePattern")),
                Ok(ValueSet::RangeValuePattern) => Ok(written(mode).by("UIA RangeValuePattern")),
                Ok(ValueSet::ComboBox) => Ok(written(delivery.into())
                    .by("UIA ValuePattern")
                    .note(Note::ShownOnly)),
                Err(ValueRefused::NoRoute(detail)) => {
                    Err(InputFault::NoWriteRoute { index, detail }.into())
                }
                Err(ValueRefused::Failed(error)) => Err(error.into()),
            }
        });
        write.await.map_err(Refusal::task)?
    }
}

/// Window messages reach a control without focusing or raising it.
fn messaged(messages: &str) -> DeliveryOutcome {
    DeliveryOutcome::sent(
        ActionTransport::WindowsPostMessage,
        ActualDelivery::Background,
    )
    .detail(messages)
}

fn edit_outcome(
    index: usize,
    value: &str,
    edit: edit::Edit,
    write: edit::EditWrite,
) -> Result<DeliveryOutcome, Refusal> {
    if !edit::write_verified(&write, value, edit.multiline) {
        // The edit took only part of the value (its text limit truncates
        // EM_REPLACESEL), or something else changed it. The old text is gone
        // either way, so this is a failure, not a success with a caveat.
        return Err(InputFault::NotApplied {
            index,
            seen: Some(write.readback.unwrap_or_default()),
            route: WriteRoute::Win32Edit,
        }
        .into());
    }
    let seen = write.readback.unwrap_or_default();
    let detail = if write.unchanged {
        format!("the edit control already read '{seen}'; nothing was sent")
    } else {
        format!("the edit control reads back '{seen}'")
    };
    Ok(messaged("EM_REPLACESEL, EN_CHANGE").verified(EvidenceKind::ValueReadback, detail))
}

fn combo_outcome(
    index: usize,
    value: String,
    combo: combo::Combo,
    write: combo::ComboWrite,
) -> Result<DeliveryOutcome, Refusal> {
    let verified = combo::write_verified(&write, &value);
    let (selected, unchanged, text, position) = match write {
        combo::ComboWrite::NoSuchOption { options } => {
            return Err(InputFault::OptionNotFound {
                index,
                value,
                options,
                detail: None,
            }
            .into());
        }
        combo::ComboWrite::Applied {
            selected,
            unchanged,
            readback_text,
            readback_index,
        } => (selected, unchanged, readback_text, readback_index),
    };
    let seen = text.unwrap_or_default();
    let sent = messaged(match (combo.editable, selected) {
        (false, _) => "CB_SETCURSEL, then CBN_SELENDOK and CBN_SELCHANGE to the app",
        (true, Some(_)) => {
            "typed into its edit field, then CB_SETCURSEL with CBN_SELENDOK and CBN_SELCHANGE \
             to the app"
        }
        (true, None) => "typed into its edit field (the app gets CBN_EDITCHANGE)",
    });
    Ok(if !verified {
        sent.note(Note::ReadsBack(seen))
    } else if unchanged {
        sent.verified(
            EvidenceKind::ValueReadback,
            format!("the combo box already read '{seen}'; nothing was sent"),
        )
    } else {
        sent.verified(
            EvidenceKind::ValueReadback,
            format!("the combo box reads back '{seen}' (index {position:?})"),
        )
    })
}
