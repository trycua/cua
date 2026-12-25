// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! When one foreground input turn may give the user's window back.
//!
//! Input the target thread has not read yet is read by whichever window is
//! foreground at that moment (#4477), so restoring the previous window early
//! hands it the unread tail. A late keystroke in the user's window cannot be
//! undone; a target left in front costs one click. The rule is modelled in
//! `.cursor/skills/formally-verify-cua-driver/models/windows_typing.tla`.
//! Pure, so the table test runs on every host.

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
