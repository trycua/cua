// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! How a foreground input call failed, as a caller must act on it: input that
//! was never sent can be sent again, and input that was sent must not be
//! (#10297). Also when a turn of input may give the front back at all.

use cua_driver_core::protocol::ToolResult;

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
    fn code(&self) -> &'static str {
        match self {
            Self::Refused(_) => "foreground_unavailable",
            Self::Changed(_) => "foreground_changed",
            Self::Stalled(_) => "input_delivery_stalled",
            Self::TextStalled(_) => "text_delivery_stalled",
        }
    }

    fn effect(&self) -> &'static str {
        match self {
            Self::Refused(_) => "refused",
            Self::Changed(_) | Self::Stalled(_) | Self::TextStalled(_) => "unverifiable",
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

/// The tool result for a failed foreground input call on `window_id`.
pub(crate) fn foreground_input_error(error: anyhow::Error, window_id: u64) -> ToolResult {
    let text = error.to_string();
    let kept = error.downcast_ref::<ForegroundNotRestored>();
    let failure = kept
        .map_or(&error, |kept| &kept.error)
        .downcast_ref::<ForegroundError>();
    let mut structured = serde_json::Map::new();
    if let Some(failure) = failure {
        structured.insert("code".into(), failure.code().into());
        structured.insert("effect".into(), failure.effect().into());
        structured.insert("window_id".into(), window_id.into());
    }
    if kept.is_some() {
        structured.insert("foreground_restored".into(), false.into());
    }
    let result = ToolResult::error(text);
    if structured.is_empty() {
        result
    } else {
        result.with_structured(structured.into())
    }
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
    use serde_json::json;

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
    fn a_failure_says_in_its_code_whether_input_was_sent() {
        let detail = || "detail".to_owned();
        for (error, code, effect) in [
            (
                ForegroundError::Refused(detail()),
                "foreground_unavailable",
                "refused",
            ),
            (
                ForegroundError::Changed(detail()),
                "foreground_changed",
                "unverifiable",
            ),
            (
                ForegroundError::Stalled(detail()),
                "input_delivery_stalled",
                "unverifiable",
            ),
            (
                ForegroundError::TextStalled(detail()),
                "text_delivery_stalled",
                "unverifiable",
            ),
        ] {
            let result = foreground_input_error(error.into(), 7);
            assert_eq!(result.is_error, Some(true));
            assert_eq!(
                result.structured_content,
                Some(json!({"code": code, "effect": effect, "window_id": 7}))
            );
            let text = format!("{:?}", result.content);
            assert!(text.contains(&format!("{code}: detail")), "{text}");
        }
        let other = foreground_input_error(anyhow::anyhow!("invalid target hwnd"), 7);
        assert_eq!(other.structured_content, None);
    }

    #[test]
    fn an_unrestored_turn_keeps_its_code_and_says_so_in_text_and_structure() {
        let stalled = ForegroundNotRestored {
            error: ForegroundError::TextStalled("unit 3 of 5 was not read.".into()).into(),
            turn: TypingTurn::Undrained,
        };
        let result = foreground_input_error(stalled.into(), 7);
        let text = format!("{:?}", result.content);
        assert!(
            text.contains("text_delivery_stalled: unit 3 of 5"),
            "{text}"
        );
        assert!(
            text.contains("Focus was not restored: the target window stays in front"),
            "{text}"
        );
        let data = result.structured_content.unwrap();
        assert_eq!(data["code"], "text_delivery_stalled");
        assert_eq!(data["foreground_restored"], false);
    }
}
