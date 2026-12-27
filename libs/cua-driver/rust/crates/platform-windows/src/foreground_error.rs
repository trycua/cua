// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How a foreground input call failed, as a caller must act on it: input that
//! was never sent can be sent again, and input that was sent must not be
//! (#10297). Also when a turn of input may give the front back at all.

use cua_driver_core::os_backend::{InputFault, NoForeground, Refusal};

#[derive(Debug, thiserror::Error)]
pub(crate) enum ForegroundError {
    /// Nothing was sent.
    #[error("foreground_unavailable: {0}")]
    Refused(String),
    /// Input was sent, and a window the target did not open is in front now.
    #[error("foreground_changed: {0}")]
    Changed(String),
    /// The input was inserted, but the target was not seen to read it.
    #[error("input_delivery_stalled: {0}")]
    Stalled(String),
    /// [`Self::Stalled`] part of the way through a text.
    #[error("text_delivery_stalled: {0}")]
    TextStalled(String),
}

impl ForegroundError {
    fn fault(&self) -> (NoForeground, &str) {
        match self {
            Self::Refused(detail) => (NoForeground::Refused, detail),
            Self::Changed(detail) => (NoForeground::Changed, detail),
            Self::Stalled(detail) => (NoForeground::Stalled, detail),
            Self::TextStalled(detail) => (NoForeground::TextStalled, detail),
        }
    }
}

/// Return a [`ForegroundError::Refused`] from the calling function.
#[cfg(windows)]
macro_rules! refuse_foreground {
    ($($message:tt)*) => {
        return Err($crate::foreground_error::ForegroundError::Refused(format!($($message)*)).into())
    };
}
#[cfg(windows)]
pub(crate) use refuse_foreground;

/// The refusal of a failed foreground input call on `window`.
pub(crate) fn foreground_input_error(error: anyhow::Error, window: u64) -> Refusal {
    let kept = error.downcast_ref::<ForegroundNotRestored>();
    let failure = kept.map_or(&error, |kept| &kept.error);
    let Some(failure) = failure.downcast_ref::<ForegroundError>() else {
        return error.into();
    };
    let (why, detail) = failure.fault();
    let detail = match kept {
        Some(kept) => format!("{detail} Focus was not restored: {}", reason(kept.turn)),
        None => detail.to_owned(),
    };
    InputFault::Foreground {
        why,
        detail,
        window: Some(window),
        restored: kept.is_none(),
    }
    .into()
}

// ── When a turn of input gives the front back ────────────────────────────────
//
// Input the target thread has not read yet is read by whichever window is
// foreground at that moment (#4477), so restoring the previous window early
// hands it the unread tail. A late keystroke in the user's window cannot be
// undone; a target left in front costs one click. The rule is modelled in
// `.cursor/skills/formally-verify-cua-driver/models/windows_typing.tla`.

/// How a foreground input turn ended, by what is known about inserted input.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TypingTurn {
    /// Nothing was inserted.
    NotSent,
    /// The target thread read every inserted event.
    Drained,
    /// Inserted without a queue attachment, so the read cannot be observed;
    /// a short fixed settle stands in for the drain.
    Settled,
    /// Inserted events may still be unread: a stalled unit, a short
    /// `SendInput`, or a final drain that timed out.
    Undrained,
    /// Another window took the foreground between text units.
    Lost,
}

/// Whether to give the previous foreground back. Never while inserted input
/// may be unread, and never from a window that took the foreground itself.
pub(crate) fn restores_previous(turn: TypingTurn) -> bool {
    match turn {
        TypingTurn::NotSent | TypingTurn::Drained | TypingTurn::Settled => true,
        TypingTurn::Undrained | TypingTurn::Lost => false,
    }
}

/// A failed turn that did not give the previous foreground back. Callers
/// report `foreground_restored: false`.
#[derive(Debug, thiserror::Error)]
#[error("{error} Focus was not restored: {}", reason(*.turn))]
pub(crate) struct ForegroundNotRestored {
    pub(crate) error: anyhow::Error,
    pub(crate) turn: TypingTurn,
}

fn reason(turn: TypingTurn) -> &'static str {
    if turn == TypingTurn::Lost {
        "another window took the foreground during the call, and the driver does not take \
         it back."
    } else {
        "the target window stays in front so input it has not read yet cannot reach the \
         previously foreground window. Bring that window back once the target settles."
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_front_goes_back_only_when_no_unread_input_can_follow_it() {
        for (turn, restores) in [
            (TypingTurn::NotSent, true),
            (TypingTurn::Drained, true),
            (TypingTurn::Settled, true),
            (TypingTurn::Undrained, false),
            (TypingTurn::Lost, false),
        ] {
            assert_eq!(restores_previous(turn), restores, "{turn:?}");
        }
    }

    #[test]
    fn a_failure_keeps_whether_input_was_sent() {
        let detail = || "detail".to_owned();
        for (error, expected, code) in [
            (
                ForegroundError::Refused(detail()),
                NoForeground::Refused,
                "foreground_unavailable",
            ),
            (
                ForegroundError::Changed(detail()),
                NoForeground::Changed,
                "foreground_changed",
            ),
            (
                ForegroundError::Stalled(detail()),
                NoForeground::Stalled,
                "input_delivery_stalled",
            ),
            (
                ForegroundError::TextStalled(detail()),
                NoForeground::TextStalled,
                "text_delivery_stalled",
            ),
        ] {
            let refusal = foreground_input_error(error.into(), 7);
            assert_eq!(refusal.code().as_deref(), Some(code));
            let Some(InputFault::Foreground {
                why,
                detail,
                window,
                restored,
            }) = refusal.fault()
            else {
                panic!("{refusal:?}");
            };
            assert_eq!((*why, *window, *restored), (expected, Some(7), true));
            assert_eq!(detail, "detail");
        }
        let other = foreground_input_error(anyhow::anyhow!("invalid target hwnd"), 7);
        assert!(matches!(other, Refusal::Failed(_)));
    }

    #[test]
    fn an_unrestored_turn_keeps_its_code_and_says_so() {
        let stalled = ForegroundNotRestored {
            error: ForegroundError::TextStalled("unit 3 of 5 was not read.".into()).into(),
            turn: TypingTurn::Undrained,
        };
        let refusal = foreground_input_error(stalled.into(), 7);
        assert_eq!(refusal.code().as_deref(), Some("text_delivery_stalled"));
        let Some(InputFault::Foreground {
            detail, restored, ..
        }) = refusal.fault()
        else {
            panic!("{refusal:?}");
        };
        assert!(!restored);
        let kept = "unit 3 of 5 was not read. Focus was not restored: the target window stays";
        assert!(detail.starts_with(kept), "{detail}");
    }
}
