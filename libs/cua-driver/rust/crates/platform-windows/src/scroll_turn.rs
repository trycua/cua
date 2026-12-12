// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! When a foreground scroll gives the user's window back (#6337).
//!
//! `delivery_mode:"foreground"` is a brief swap: front the target, send the
//! wheel, restore the window that was in front before. The wheel is routed
//! to a thread queue when it is inserted, so once it has settled a restore
//! cannot redirect it. A restore can still fail (the foreground lock, or the
//! previous window closed), and a window that took the foreground during the
//! call is left alone. Either way the scroll was sent: the result must say
//! so, and say that focus was not restored, so a caller neither replays the
//! scroll nor assumes its own window is back in front.
//!
//! Pure, so the table test runs on every host.

/// What the driver does about the previous foreground window once the wheel
/// has settled. Handles are top-level (`GA_ROOT`) window values; `0` is none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RestorePlan {
    /// The target was already in front before the call: nothing was swapped.
    NothingSwapped,
    /// The previous window is already back in front.
    AlreadyBack,
    /// Give the previous window back.
    Restore,
    /// No previous window to give back (none was in front, or it closed).
    NoPrevious,
    /// Another window took the foreground during the call; the driver does
    /// not take it back.
    TakenByOther,
}

pub(crate) fn plan(
    previous_root: usize,
    previous_alive: bool,
    target_root: usize,
    current_root: usize,
) -> RestorePlan {
    if previous_root != 0 && previous_root == target_root {
        return RestorePlan::NothingSwapped;
    }
    if previous_root != 0 && current_root == previous_root {
        return RestorePlan::AlreadyBack;
    }
    if current_root != target_root {
        return RestorePlan::TakenByOther;
    }
    if previous_root == 0 || !previous_alive {
        return RestorePlan::NoPrevious;
    }
    RestorePlan::Restore
}

/// How the swap ended, reported in the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForegroundOutcome {
    NothingSwapped,
    Restored,
    RestoreDenied,
    NoPrevious,
    TakenByOther,
}

impl ForegroundOutcome {
    pub(crate) fn from_plan(plan: RestorePlan, restored: bool) -> Self {
        match plan {
            RestorePlan::NothingSwapped => Self::NothingSwapped,
            RestorePlan::AlreadyBack => Self::Restored,
            RestorePlan::Restore if restored => Self::Restored,
            RestorePlan::Restore => Self::RestoreDenied,
            RestorePlan::NoPrevious => Self::NoPrevious,
            RestorePlan::TakenByOther => Self::TakenByOther,
        }
    }

    /// Whether the window that was in front before the call is in front now.
    pub(crate) fn foreground_restored(self) -> bool {
        matches!(self, Self::NothingSwapped | Self::Restored)
    }

    /// The sentence appended to the result text. A client that reads only
    /// the text still learns that focus was not given back.
    pub(crate) fn sentence(self) -> &'static str {
        match self {
            Self::NothingSwapped => "The target was already in front.",
            Self::Restored => "The previous foreground window was restored.",
            Self::RestoreDenied => {
                "Focus was not restored: Windows refused to give the previous foreground \
                 window back, so the target stays in front. The scroll was sent; do not \
                 repeat it. Bring the previous window back yourself."
            }
            Self::NoPrevious => {
                "Focus was not restored: the previous foreground window no longer exists, \
                 so the target stays in front. The scroll was sent; do not repeat it."
            }
            Self::TakenByOther => {
                "Focus was not restored: another window took the foreground during the \
                 call, and the driver does not take it back. The scroll was sent; do not \
                 repeat it."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use RestorePlan::*;

    const USER: usize = 0x10;
    const TARGET: usize = 0x20;
    const OTHER: usize = 0x30;

    /// One row per state the swap can end in: previous root, whether it is
    /// still a window, the target root, the root in front after the wheel.
    #[test]
    fn each_end_state_restores_or_leaves_the_foreground() {
        #[rustfmt::skip]
        let rows: &[(&str, usize, bool, usize, RestorePlan)] = &[
            ("target was already in front",      TARGET, true,  TARGET, NothingSwapped),
            ("target in front, user's window open", USER, true, TARGET, Restore),
            ("user's window closed meanwhile",   USER,   false, TARGET, NoPrevious),
            ("nothing was in front before",      0,      false, TARGET, NoPrevious),
            ("another window took the front",    USER,   true,  OTHER,  TakenByOther),
            ("previous window already back",     USER,   true,  USER,   AlreadyBack),
        ];
        for &(case, previous, alive, current, expected) in rows {
            assert_eq!(plan(previous, alive, TARGET, current), expected, "{case}");
        }
    }

    #[test]
    fn only_a_restored_or_unswapped_turn_reports_focus_restored() {
        let cases = [
            (
                NothingSwapped,
                true,
                ForegroundOutcome::NothingSwapped,
                true,
            ),
            (AlreadyBack, false, ForegroundOutcome::Restored, true),
            (Restore, true, ForegroundOutcome::Restored, true),
            (Restore, false, ForegroundOutcome::RestoreDenied, false),
            (NoPrevious, false, ForegroundOutcome::NoPrevious, false),
            (TakenByOther, false, ForegroundOutcome::TakenByOther, false),
        ];
        for (plan, restored, outcome, foreground_restored) in cases {
            let actual = ForegroundOutcome::from_plan(plan, restored);
            assert_eq!(actual, outcome, "{plan:?}");
            assert_eq!(
                actual.foreground_restored(),
                foreground_restored,
                "{plan:?}"
            );
            let sentence = actual.sentence();
            assert_eq!(
                sentence.starts_with("Focus was not restored:"),
                !foreground_restored,
                "{sentence}"
            );
            if !foreground_restored {
                assert!(sentence.contains("The scroll was sent; do not repeat it."));
            }
        }
    }
}
