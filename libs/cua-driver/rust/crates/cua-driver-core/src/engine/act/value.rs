// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! `set_value`: write the value through accessibility, and type it over the
//! old one where the control takes keys alone.

use super::{held, Aimed, Committed, Sent, Written};
use crate::{
    action_record::{ActionEffect, ActionTransport, ActualDelivery, EvidenceKind},
    os::{notes, wait_for_effect, DeliveryOutcome, Effect, Os, Refusal, RefusalCode, Signal},
    typed_text::{
        normalize_newlines, probe_and_burst, values_agree, ProbeBurstError, DELIVERY_DRAIN_TIMEOUT,
    },
};
use cua_driver_contract::ActionCommit;
use std::{cell::RefCell, time::Duration};

/// How long an accepted write may take to show in the control.
const WRITE_SETTLE: Duration = Duration::from_millis(150);
/// How long one key may take to show in the field.
const KEY_SETTLE: Duration = Duration::from_millis(500);

impl<O: Os, A: Send + 'static> Aimed<O, String, A> {
    /// Read an accepted accessibility write back on a worker. Only a
    /// control that accepted nothing may fall back to typing.
    pub async fn confirm(
        self,
        os: &O,
        written: Written,
        read: fn(&O, &Self) -> Option<String>,
        watch: fn(&O, &Self) -> Signal,
    ) -> Result<(Self, Option<DeliveryOutcome>), Refusal> {
        let (sent, matches): (_, fn(&str, &str) -> bool) = match written {
            Written::Done(sent) => return Ok((self, Some(sent))),
            Written::NeedsTyping => return Ok((self, None)),
            Written::Accepted(sent) => (sent, values_agree),
            Written::AcceptedExact(sent) => (sent, exact_text),
        };
        let os = os.clone();
        crate::desktop_state::spawn_blocking(move || {
            let sent = self.settle(&os, sent, read, watch, matches);
            (self, Some(sent))
        })
        .await
        .map_err(Refusal::task)
    }

    fn settle(
        &self,
        os: &O,
        sent: DeliveryOutcome,
        read: fn(&O, &Self) -> Option<String>,
        watch: fn(&O, &Self) -> Signal,
        matches: fn(&str, &str) -> bool,
    ) -> DeliveryOutcome {
        let v = &self.input.action;
        shows(
            &|| read(os, self),
            watch(os, self),
            v,
            WRITE_SETTLE,
            matches,
        );
        judged(sent, v, read(os, self), matches)
    }

    /// Watch a focused control for a delayed app reload over the written text,
    /// and rewrite once if it happened.
    pub fn keep(
        &self,
        os: &O,
        sent: &mut DeliveryOutcome,
        read: fn(&O, &Self) -> Option<String>,
        watch: fn(&O, &Self) -> Signal,
        rewrite: impl FnOnce() -> Result<Written, Refusal>,
    ) {
        if (sent.record.effect == ActionEffect::Confirmed
            && !self.lost(os, sent, read, watch, WRITE_SETTLE))
            || sent.record.effect != ActionEffect::SuspectedNoop
            || crate::desktop_state::Dispatch::current().check().is_err()
        {
            return;
        }
        let Ok(Written::Accepted(again) | Written::AcceptedExact(again)) = rewrite() else {
            return;
        };
        *sent = self
            .settle(os, again, read, watch, exact_text)
            .note("The app replaced the value on focus, so it was written again.");
        match sent.record.effect {
            ActionEffect::Confirmed => {
                self.lost(os, sent, read, watch, WRITE_SETTLE);
            }
            ActionEffect::Unverifiable => mark_unverifiable(sent),
            _ => {}
        }
    }

    /// Whether the control shows another value within `cap`, retracting confirmation.
    pub fn lost(
        &self,
        os: &O,
        sent: &mut DeliveryOutcome,
        read: fn(&O, &Self) -> Option<String>,
        watch: fn(&O, &Self) -> Signal,
        cap: Duration,
    ) -> bool {
        let dispatch = crate::desktop_state::Dispatch::current();
        let mut last = None;
        let other = wait_for_effect(
            watch(os, self),
            |_| Ok::<_, Refusal>(()),
            |_| {
                if dispatch.check().is_err() {
                    return Some(None);
                }
                last = read(os, self);
                last.as_ref()
                    .filter(|now| !exact_text(&self.input.action, now))
                    .cloned()
                    .map(Some)
            },
            cap,
        );
        match other {
            Ok(Some(Some(shown))) => {
                sent.record.evidence.clear();
                sent.record.effect = ActionEffect::SuspectedNoop;
                sent.notes.push(notes::reads_back(&shown).into());
                true
            }
            Ok(None) if last.is_none() => {
                mark_unverifiable(sent);
                false
            }
            _ => false,
        }
    }
}

fn mark_unverifiable(sent: &mut DeliveryOutcome) {
    sent.record.evidence.clear();
    sent.record.effect = ActionEffect::Unverifiable;
    if sent.record.committed != Some(ActionCommit::NotCommitted) {
        sent.record.committed = Some(ActionCommit::Unproven);
    }
}

/// After a direct foreground write on an OS where that leaves the keyboard
/// behind, move keyboard focus to the written control while holding the
/// foreground. Because the write has already succeeded, an unconfirmed focus
/// preserves the delivery outcome and marks `committed` as `unproven` so a
/// caller or batch stops before sending a follow-up key elsewhere.
///
/// A suspected no-op is left alone, unless `replaced` says that the write took
/// the focus by itself and the app may have put its own text back then.
pub async fn focus_after_write<B: Os>(
    os: &B,
    front: Option<B::Front>,
    mut sent: DeliveryOutcome,
    replaced: bool,
    focus: impl FnOnce(&B, &B::ForegroundGuard, &mut DeliveryOutcome) -> Result<(), Refusal>
        + Send
        + 'static,
) -> DeliveryOutcome {
    let noop = sent.record.effect == ActionEffect::SuspectedNoop;
    let Some(front) = front.filter(|_| replaced || !noop) else {
        return sent;
    };
    let fallback = sent.clone();
    let focused = held(os, front, move |os, guard| {
        Ok(match focus(os, guard, &mut sent) {
            Ok(()) => sent,
            Err(refusal) => focus_unconfirmed(sent, refusal),
        })
    })
    .await;
    focused.unwrap_or_else(|refusal| focus_unconfirmed(fallback, refusal))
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

fn exact_text(wanted: &str, observed: &str) -> bool {
    normalize_newlines(wanted) == normalize_newlines(observed)
}

/// What the control shows after the write settles it.
fn judged(
    sent: DeliveryOutcome,
    wanted: &str,
    shown: Option<String>,
    matches: impl FnOnce(&str, &str) -> bool,
) -> DeliveryOutcome {
    match shown {
        Some(shown) if matches(wanted, &shown) => {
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

/// Operations on one focused field. Borrowing the native guard prevents
/// selection and typing from escaping its lifetime.
pub struct Edit<'a> {
    pub read: &'a dyn Fn() -> Option<String>,
    pub watch: &'a dyn Fn() -> Signal,
    pub select: &'a dyn Fn() -> Result<(), Refusal>,
    pub ready: &'a dyn Fn() -> bool,
    pub send: &'a dyn Fn(&str) -> Result<(), Refusal>,
    pub delete: &'a dyn Fn() -> Result<(), Refusal>,
    pub commit: &'a dyn Fn() -> Result<Committed, Refusal>,
}

fn shows(
    read: &dyn Fn() -> Option<String>,
    wait: impl FnMut(Duration),
    text: &str,
    cap: Duration,
    matches: impl Fn(&str, &str) -> bool,
) -> bool {
    let seen = wait_for_effect(
        wait,
        |_| Ok::<_, Refusal>(()),
        |_| read().filter(|v| matches(text, v)),
        cap,
    );
    matches!(seen, Ok(Some(_)))
}

impl Edit<'_> {
    pub fn retype(
        &self,
        value: &str,
        transport: ActionTransport,
        mode: ActualDelivery,
        without_keys: impl FnOnce() -> Option<Sent>,
    ) -> Sent {
        let before = (self.read)();
        if before.as_deref() != Some("") {
            (self.select)()?;
        }
        match (before, (self.read)()) {
            (Some(_), Some(current)) => {
                if !self.type_over(current, value)? {
                    let other = without_keys();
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
            (None, _) if !(self.ready)() => return Err(no_route(LOST_BEFORE)),
            (None, _) if value.is_empty() => (self.delete)()?,
            (None, _) => (self.send)(value)?,
        }
        let committed = (self.commit)()?;
        let mut sent = DeliveryOutcome::sent(transport, mode)
            .counted(value.chars().count() as u32)
            .noted(committed.why.as_deref().map(notes::not_committed));
        sent.record.committed = committed.state;
        Ok(judged(sent, value, (self.read)(), values_agree))
    }

    /// Type over the selected `current` text. `false` when the first key never
    /// showed and the field still reads as it did.
    fn type_over(&self, mut current: String, value: &str) -> Result<bool, Refusal> {
        if needs_clear_first(&current, value) {
            if !(self.ready)() {
                return Err(no_route(LOST_BEFORE));
            }
            let mut wait = (self.watch)();
            (self.delete)().map_err(interrupted)?;
            if !shows(self.read, &mut wait, "", KEY_SETTLE, values_agree) {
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
            self.ready,
            |keys| {
                wait.replace(Some((self.watch)()));
                (self.send)(keys)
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
                    .is_some_and(|wait| shows(self.read, wait, shown, cap, values_agree))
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
    fn stays(&self, wait: Signal, current: &str) -> bool {
        let mut last = None;
        let changed = wait_for_effect(
            wait,
            |_| Ok::<_, Refusal>(()),
            |_| {
                last = (self.read)();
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
