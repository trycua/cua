// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_value`: write the value through accessibility, and type it over the
//! old one where the control takes keys alone.

use super::{aimed, front, held, with_front, Sent};
use crate::{
    action_record::{ActionEffect, ActualDelivery, EvidenceKind},
    os_backend::{
        notes, wait_for_effect, Aimed, DeliveryOutcome, Effect, Held, Input, Refusal, RefusalCode,
        SignalToken, Values, Written,
    },
    typed_text::{probe_and_burst, values_agree, ProbeBurstError, DELIVERY_DRAIN_TIMEOUT},
};
use cua_driver_contract::ActionCommit;
use std::{cell::RefCell, time::Duration};

/// How long an accepted write may take to show in the control.
const WRITE_SETTLE: Duration = Duration::from_millis(150);
/// How long one key may take to show in the field.
const KEY_SETTLE: Duration = Duration::from_millis(500);

pub(crate) async fn set_value<B: Values>(os: &B, input: Input<B, String>) -> Sent {
    let mut act = aimed(os, input).await?;
    let sent = match os.control_set_value(&mut act).await? {
        Written::Done(sent) => sent,
        Written::Accepted(sent) => {
            let os = os.clone();
            let read = move || {
                let field = Field { os: &os, act: &act };
                field.shows(&mut os.watch_value(&act), &act.input.action, WRITE_SETTLE);
                let sent = judged(sent, &act.input.action, field.read());
                (sent, act)
            };
            let read = crate::desktop_state::spawn_blocking(read).await;
            let (sent, returned) = read.map_err(Refusal::task)?;
            act = returned;
            sent
        }
        Written::NeedsTyping => {
            if let Some(front) = front(os, &act) {
                let send =
                    move |os: &B, guard: &_| Field { os, act: &act }.retype(&Held::Front(guard));
                return held(os, front, send).await;
            }
            let native = os.clone();
            let send =
                move |hold: &_, act: &_| Field { os: &native, act }.retype(&Held::Behind(hold));
            return os.hold_keys(act, send).await;
        }
    };
    Ok(focus_after_write(os, act, sent).await)
}

/// After a direct foreground write on an OS where that leaves the keyboard
/// behind, move keyboard focus to the written control while holding the
/// foreground. Because the write has already succeeded, an unconfirmed focus
/// preserves the delivery outcome and marks `committed` as `unproven` so a
/// caller or batch stops before sending a follow-up key elsewhere.
async fn focus_after_write<B: Values>(
    os: &B,
    act: Aimed<B, String>,
    sent: DeliveryOutcome,
) -> DeliveryOutcome {
    if sent.record.effect == ActionEffect::SuspectedNoop || !os.focus_written(&act) {
        return sent;
    }
    let Some(front) = front(os, &act) else {
        return sent;
    };
    let focused = with_front(os, front, move |os, guard| {
        Ok(os.control_focus(&Held::Front(guard), &act))
    })
    .await;
    match focused {
        Ok((Ok(()), after)) => after(sent),
        Ok((Err(refusal), after)) => after(focus_unconfirmed(sent, refusal)),
        Err(refusal) => focus_unconfirmed(sent, refusal),
    }
}

fn focus_unconfirmed(mut sent: DeliveryOutcome, refusal: Refusal) -> DeliveryOutcome {
    if sent.record.committed != Some(ActionCommit::NotCommitted) {
        sent.record.committed = Some(ActionCommit::Unproven);
    }
    let detail = refusal
        .fault()
        .map(|fault| fault.detail.trim_end_matches('.'))
        .filter(|detail| !detail.is_empty());
    let note = match detail {
        Some(detail) => format!(
            "The value was written, but keyboard focus could not be confirmed ({detail}); \
             a following key may go elsewhere."
        ),
        None => "The value was written, but keyboard focus could not be confirmed; \
                 a following key may go elsewhere."
            .to_owned(),
    };
    sent.note(note)
}

/// What the control shows after the write settles it.
fn judged(sent: DeliveryOutcome, wanted: &str, shown: Option<String>) -> DeliveryOutcome {
    match shown {
        Some(shown) if values_agree(wanted, &shown) => {
            sent.verified(EvidenceKind::AccessibilityReadback, "it shows the value")
        }
        Some(shown) => sent
            .effect(ActionEffect::SuspectedNoop)
            .note(notes::reads_back(&shown)),
        None => sent,
    }
}

/// Whether the old text must be deleted before `value` is typed over it: when
/// the new value is empty, or when the field already reads as the first
/// character to be typed, so that seeing it would not show that key landing.
pub(super) fn needs_clear_first(current: &str, value: &str) -> bool {
    let first = value.chars().next();
    !current.is_empty() && first.is_none_or(|first| current.chars().eq([first]))
}

/// Keys that were not sent.
fn no_route(why: &'static str) -> Refusal {
    Refusal::new(RefusalCode::SetValueUnavailable, why)
}

/// Keys that went out, and did not all show.
fn interrupted(why: impl std::fmt::Display) -> Refusal {
    Refusal::uncertain(format!("{why}. Read the field before setting it again"))
}

struct Field<'a, B: Values> {
    os: &'a B,
    act: &'a Aimed<B, String>,
}

impl<B: Values> Field<'_, B> {
    fn read(&self) -> Option<String> {
        self.os.control_read_value(self.act)
    }

    fn shows(&self, wait: &mut impl SignalToken, text: &str, cap: Duration) -> bool {
        let shown = |shown: String| values_agree(text, &shown).then_some(());
        let seen = wait_for_effect(
            wait,
            |_| Ok::<_, Refusal>(()),
            |_| self.read().and_then(shown),
            cap,
        );
        matches!(seen, Ok(Some(())))
    }

    /// Type the value over the old text, then end the edit.
    fn retype(&self, held: &Held<'_, B>) -> Sent {
        let &Self { os, act } = self;
        let value = act.input.action.as_str();
        os.control_focus(held, act)?;
        let before = self.read();
        if before.as_deref() != Some("") {
            os.select_value(held, act)?;
        }
        match (before, self.read()) {
            (Some(_), Some(current)) => {
                if !self.type_over(held, current, value)? {
                    let other = os.without_keys(act);
                    return other.unwrap_or_else(|| {
                        let why = "The typed keys never showed in the field";
                        Err(Refusal::failed(why).reason("keys_not_received"))
                    });
                }
            }
            (Some(_), None) => {
                return Err(no_route(
                    "The field stopped saying what it holds; nothing was typed",
                ))
            }
            // A field that never says what it holds takes the value unseen.
            (None, _) if !os.keys_reach(act) => return Err(no_route(LOST_BEFORE)),
            (None, _) if value.is_empty() => os.delete_selection(held, act)?,
            (None, _) => os.send_text_chunk(held, act, value)?,
        }
        let committed = os.commit_value(held, act)?;
        let mode = match held {
            Held::Front(_) => ActualDelivery::Foreground,
            Held::Behind(_) => ActualDelivery::Background,
        };
        let mut sent = DeliveryOutcome::sent(os.typed_by(held), mode)
            .counted(value.chars().count() as u32)
            .noted(committed.why.as_deref().map(notes::not_committed));
        sent.record.committed = committed.state;
        Ok(judged(sent, value, self.read()))
    }

    /// Type over the selected `current` text. `false` when the first key never
    /// showed and the field still reads as it did.
    fn type_over(
        &self,
        held: &Held<'_, B>,
        mut current: String,
        value: &str,
    ) -> Result<bool, Refusal> {
        let &Self { os, act } = self;
        if needs_clear_first(&current, value) {
            if !os.keys_reach(act) {
                return Err(no_route(LOST_BEFORE));
            }
            let mut wait = os.watch_value(act);
            os.delete_selection(held, act).map_err(interrupted)?;
            if !self.shows(&mut wait, "", KEY_SETTLE) {
                return Err(interrupted(
                    "Its old text did not clear after Delete, so nothing was typed",
                ));
            }
            current.clear();
        }
        let total = value.chars().count();
        let wait = RefCell::new(None);
        let typed = probe_and_burst(
            value,
            || os.keys_reach(act),
            |keys| {
                wait.replace(Some(os.watch_value(act)));
                os.send_text_chunk(held, act, keys)
            },
            |shown| {
                let first = shown.chars().nth(1).is_none();
                let cap = if first {
                    KEY_SETTLE
                } else {
                    DELIVERY_DRAIN_TIMEOUT
                };
                let mut wait = wait.borrow_mut();
                wait.as_mut()
                    .is_some_and(|wait| self.shows(wait, shown, cap))
            },
        );
        Err(match typed {
            Ok(()) => return Ok(true),
            Err(ProbeBurstError::NotReady) => no_route(LOST_BEFORE),
            Err(ProbeBurstError::Send(refusal)) => refusal.effect(Effect::Uncertain),
            Err(ProbeBurstError::FirstKeyUnlanded) => {
                // A late key would be added to whatever is written instead, so
                // only a field that stays as it was for another whole window
                // has seen none.
                let wait = wait.into_inner();
                if wait.is_some_and(|wait| self.stays(wait, &current)) {
                    return Ok(false);
                }
                interrupted(format!(
                    "The field did not show character 1 of {total} in time, so typing stopped"
                ))
            }
            Err(ProbeBurstError::LostAfterFirst) => interrupted(format!(
                "The field lost the keyboard focus after 1 of {total} characters, so typing stopped"
            )),
            Err(ProbeBurstError::BurstUnconfirmed) => interrupted(format!(
                "All {total} characters were sent, and the field did not show them all in time; \
                 another control may hold the rest"
            )),
        })
    }

    /// Whether the field still reads `current` when [`KEY_SETTLE`] is over.
    fn stays(&self, wait: impl SignalToken, current: &str) -> bool {
        let mut last = None;
        let changed = wait_for_effect(
            wait,
            |_| Ok::<_, Refusal>(()),
            |_| {
                last = self.read();
                last.as_deref()
                    .is_some_and(|now| now != current)
                    .then_some(())
            },
            KEY_SETTLE,
        );
        matches!(changed, Ok(None)) && last.as_deref() == Some(current)
    }
}

const LOST_BEFORE: &str = "The field lost the keyboard focus; nothing was typed";
