// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! What each primitive decides from the facts an adapter reports. Every
//! decision states what an unknown fact means for each scope.

use anyhow::{bail, Result};

use super::facts::{Fact, Facts};
use crate::input::FocusAfter;
pub use crate::screen_lock::LockScope as Scope;

/// Whether the session lock admits the operation. A known lock refuses
/// everything. An unknown lock (an owned lock source failed or a live probe
/// timed out) refuses every input scope even when `focused` is `Known(true)`.
/// When no lock source applies (headless `Xvfb`, containers without a
/// screensaver or `logind`, or compositors that expose no lock state),
/// `WindowInput` still requires `focused == Known(true)`, while
/// `TargetBoundInput`, `DesktopInput`, and `Capture` are admitted.
pub fn lock(scope: Scope, facts: &Facts) -> Result<()> {
    let focused = match facts.focused {
        Fact::Known(value) => Some(value),
        Fact::Unknown(_) => None,
    };
    crate::screen_lock::admit(scope, &facts.locked, focused)
}

/// Require an exact observed identity. Missing, mismatched and unknown
/// identities refuse; focus or geometry cannot substitute for ownership.
pub fn identity<T: PartialEq>(expected: &T, observed: &Fact<Option<T>>) -> Result<()> {
    match observed {
        Fact::Known(Some(actual)) if actual == expected => Ok(()),
        Fact::Known(_) => {
            bail!("foreground_unavailable: the exact target identity was not observed")
        }
        Fact::Unknown(why) => bail!("foreground_unavailable: target identity is unknown ({why})"),
    }
}

/// Whether the adapter's input transport can bind delivery to the confirmed
/// target. A transport that only reaches whatever surface is focused when
/// the compositor processes the event refuses, as does an unknown one;
/// more focus checks before dispatch do not bind the input.
pub fn delivery(target_bound: &Fact<bool>) -> Result<()> {
    match target_bound {
        Fact::Known(true) => Ok(()),
        Fact::Known(false) => bail!(
            "foreground_unavailable: the target window is verified, but this compositor offers only focus-bound input; refusing raw input until a target-bound input path exists"
        ),
        Fact::Unknown(why) => {
            bail!("foreground_unavailable: the input binding is unknown ({why}); refusing raw input")
        }
    }
}

/// An exact focus read-back permits delivery. A known different or absent
/// focus needs activation and another read-back; unknown focus cannot
/// confirm delivery. Command acceptance alone is not a focus fact.
pub fn focused<T: PartialEq>(expected: &T, observed: &Fact<Option<T>>) -> bool {
    identity(expected, observed).is_ok()
}

/// Whether an admitted observation still holds. No adapter counts layout
/// events yet, so this is the weaker snapshot check: the current geometry
/// equals the admitted one, which cannot see a move away and back between
/// the two reads. A changed or unknown current geometry is stale.
pub fn fresh<G: PartialEq>(admitted: &G, current: &Fact<G>) -> bool {
    matches!(current, Fact::Known(current) if current == admitted)
}

/// What an adapter observed about one point of window-coordinate input
/// against the target window's current geometry.
pub struct Point {
    /// The window still has the geometry the point was computed on.
    pub fresh: bool,
    /// The point lies on the window.
    pub on_window: bool,
    /// The output shows the window at the point.
    pub shown: bool,
    /// No other window may be above the window at the point.
    pub unobscured: bool,
}

/// Why a point of window-coordinate input is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Miss {
    Stale,
    OffWindow,
    Hidden,
    Obscured,
}

/// Whether a point reaches the target window: it must have been computed on
/// the window's current geometry, lie on the window, be shown, and not be
/// possibly covered by another window. The first fact that fails, in that
/// order, is the refusal.
pub fn reach(point: &Point) -> Result<(), Miss> {
    match point {
        Point { fresh: false, .. } => Err(Miss::Stale),
        Point {
            on_window: false, ..
        } => Err(Miss::OffWindow),
        Point { shown: false, .. } => Err(Miss::Hidden),
        Point {
            unobscured: false, ..
        } => Err(Miss::Obscured),
        _ => Ok(()),
    }
}

/// Whether observable geometry stopped moving: two consecutive reads agree.
/// A read that differs, or one that could not be taken, is still moving;
/// agreeing reads do not prove a rendered animation finished.
pub fn settled<K: PartialEq>(last: &K, next: &Fact<K>) -> bool {
    matches!(next, Fact::Known(next) if next == last)
}

/// The saved focus a `RestorePrevious` transaction gives back. Without a
/// valid saved recipe, or with an unknown one, the transaction does not
/// begin, so nothing is focused that could not be restored.
pub fn restore<R>(saved: Fact<Option<R>>) -> Result<R> {
    match saved {
        Fact::Known(Some(recipe)) => Ok(recipe),
        Fact::Known(None) => bail!(
            "foreground_unavailable: the compositor exposes no restorable prior focus, so nothing was focused"
        ),
        Fact::Unknown(why) => {
            bail!("foreground_unavailable: {why}")
        }
    }
}

/// The focus a restore leaves alone: focus that moved during the operation
/// to something that is neither the target nor the saved prior is the
/// user's newer choice. Returns that choice; `None` means restore.
pub fn newer_choice<T: PartialEq>(
    current: Option<T>,
    target: Option<T>,
    prior: Option<T>,
) -> Option<T> {
    current.filter(|current| Some(current) != target.as_ref() && Some(current) != prior.as_ref())
}

/// What a background action's focus guard does with focus that changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GuardRestore {
    /// The action closed the window that held the focus: nothing to restore.
    PriorClosed,
    /// The action opened a dialog transient for the window that held the
    /// focus, and the dialog took the focus. A modal blocks its parent, so
    /// giving the focus back cannot hold; the dialog is the action's effect.
    ModalOfPrior,
    /// The target app owned the focus before and still does: it opened one
    /// of its own windows (a dialog). Not an intrusion; leave it.
    SameAppDialog,
    /// A popup the action opened holds a keyboard grab: restoring cannot
    /// take effect until it closes, and closing it would undo the action.
    GrabHeld,
    Restore,
}

/// Whether a background action's changed focus is restored. The same-app
/// rule applies only when the target pid owned the focus before the action
/// *and* owns it now: a move from a decoy (another pid) into the target's
/// dialog is a steal, as is a move from the target to anything else.
/// Unknown owners never qualify.
pub fn guard_restore(
    prior_closed: bool,
    modal_of_prior: bool,
    target_pid: Option<u32>,
    previous_owner: Option<u32>,
    new_owner: Option<u32>,
    grab_held: bool,
) -> GuardRestore {
    match (target_pid, previous_owner, new_owner) {
        _ if prior_closed => GuardRestore::PriorClosed,
        _ if modal_of_prior => GuardRestore::ModalOfPrior,
        (Some(target), Some(previous), Some(new)) if previous == target && new == target => {
            GuardRestore::SameAppDialog
        }
        _ if grab_held => GuardRestore::GrabHeld,
        _ => GuardRestore::Restore,
    }
}

/// Where focus landed after an X11 foreground body, from where the focused
/// window sits: inside the target, inside another window of the target
/// process, or owned by the target's pid. The pid was read before the body,
/// so a body that closed the target (Escape on a dialog, alt+F4, a popup
/// item click) still compares. Unknown owners are elsewhere.
pub fn focus_after(
    in_target: bool,
    in_target_process_window: bool,
    target_pid: Option<u32>,
    focused_pid: Option<u32>,
) -> FocusAfter {
    match (target_pid, focused_pid) {
        _ if in_target => FocusAfter::Target,
        _ if in_target_process_window => FocusAfter::SamePid,
        (Some(target), Some(focused)) if target == focused => FocusAfter::SamePid,
        _ => FocusAfter::Elsewhere,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn focus_after_prefers_the_target_then_its_process_and_never_guesses_an_owner() {
        assert_eq!(focus_after(true, false, None, None), FocusAfter::Target);
        assert_eq!(focus_after(false, true, None, None), FocusAfter::SamePid);
        assert_eq!(
            focus_after(false, false, Some(7), Some(7)),
            FocusAfter::SamePid
        );
        for (target, focused) in [(Some(7), Some(8)), (Some(7), None), (None, Some(7))] {
            assert_eq!(
                focus_after(false, false, target, focused),
                FocusAfter::Elsewhere
            );
        }
    }

    #[test]
    fn a_restore_leaves_focus_only_on_a_third_choice() {
        assert_eq!(newer_choice(Some(3), Some(1), Some(2)), Some(3));
        assert_eq!(newer_choice(Some(1), Some(1), Some(2)), None);
        assert_eq!(newer_choice(Some(2), Some(1), Some(2)), None);
        assert_eq!(newer_choice(None, Some(1), Some(2)), None);
        assert_eq!(newer_choice(Some(3), None, None), Some(3));
    }

    #[test]
    fn same_app_rule_only_when_the_target_owned_the_focus_before_and_after() {
        assert_eq!(
            guard_restore(false, false, Some(7), Some(7), Some(7), true),
            GuardRestore::SameAppDialog
        );
        assert_eq!(
            guard_restore(true, false, Some(7), Some(7), Some(7), true),
            GuardRestore::PriorClosed
        );
        for (target, previous, new) in [
            (Some(7), Some(3), Some(7)),
            (Some(7), Some(7), Some(3)),
            (Some(7), None, Some(7)),
            (Some(7), Some(7), None),
            (None, Some(7), Some(7)),
        ] {
            assert_eq!(
                guard_restore(false, false, target, previous, new, false),
                GuardRestore::Restore
            );
            assert_eq!(
                guard_restore(false, false, target, previous, new, true),
                GuardRestore::GrabHeld
            );
        }
    }

    #[test]
    fn a_modal_of_the_prior_window_is_left_whoever_owns_it() {
        for (target, previous, new, grab) in [
            (Some(7), Some(7), Some(7), false),
            (Some(7), Some(3), Some(3), false),
            (None, None, None, false),
            (Some(7), Some(7), Some(7), true),
        ] {
            assert_eq!(
                guard_restore(false, true, target, previous, new, grab),
                GuardRestore::ModalOfPrior
            );
        }
        assert_eq!(
            guard_restore(true, true, None, None, None, false),
            GuardRestore::PriorClosed
        );
    }

    fn unknown<T>() -> Fact<T> {
        Fact::Unknown("no source".into())
    }

    fn facts(locked: crate::screen_lock::LockState, focused: Fact<bool>) -> Facts {
        Facts { locked, focused }
    }

    #[test]
    fn a_known_lock_refuses_every_scope_and_a_known_unlock_admits_every_scope() {
        use crate::screen_lock::LockState;
        for scope in [
            Scope::WindowInput,
            Scope::TargetBoundInput,
            Scope::DesktopInput,
            Scope::Capture,
        ] {
            let refused = lock(
                scope,
                &facts(
                    LockState::Locked("screensaver active".into()),
                    Fact::Known(true),
                ),
            )
            .unwrap_err();
            assert!(refused.to_string().starts_with("screen_locked:"));
            lock(scope, &facts(LockState::Unlocked, Fact::Known(false))).unwrap();
        }
    }

    #[test]
    fn an_unavailable_lock_admits_window_input_only_after_focus_read_back() {
        use crate::screen_lock::LockState;
        let unavailable = || LockState::Unavailable("no source".into());
        lock(Scope::WindowInput, &facts(unavailable(), Fact::Known(true))).unwrap();
        assert!(lock(Scope::WindowInput, &facts(unavailable(), unknown())).is_err());
        assert_eq!(
            lock(Scope::WindowInput, &facts(unavailable(), Fact::Known(false)))
                .unwrap_err()
                .to_string(),
            "foreground_unavailable: the lock state is unknown (no source) and the target's focus was not read back"
        );
    }

    #[test]
    fn an_unavailable_lock_admits_target_bound_input_desktop_input_and_capture() {
        use crate::screen_lock::LockState;
        let unavailable = || LockState::Unavailable("no source".into());
        lock(Scope::TargetBoundInput, &facts(unavailable(), unknown())).unwrap();
        lock(Scope::DesktopInput, &facts(unavailable(), unknown())).unwrap();
        lock(Scope::Capture, &facts(unavailable(), unknown())).unwrap();
    }

    #[test]
    fn an_unknown_lock_refuses_every_input_scope_even_when_focused() {
        use crate::screen_lock::LockState;
        let probe_failed = || LockState::Unknown("probe timed out".into());
        for scope in [
            Scope::WindowInput,
            Scope::TargetBoundInput,
            Scope::DesktopInput,
        ] {
            let refused = lock(scope, &facts(probe_failed(), Fact::Known(true)))
                .unwrap_err()
                .to_string();
            assert!(
                refused.starts_with("foreground_unavailable: the lock state is unknown"),
                "{scope:?}: {refused}"
            );
        }
        lock(Scope::Capture, &facts(probe_failed(), unknown())).unwrap();
    }

    #[test]
    fn delivery_requires_a_known_target_bound_transport() {
        delivery(&Fact::Known(true)).unwrap();
        for binding in [Fact::Known(false), unknown()] {
            assert!(delivery(&binding)
                .unwrap_err()
                .to_string()
                .starts_with("foreground_unavailable:"));
        }
    }

    #[test]
    fn a_point_reaches_the_window_only_when_every_fact_holds_and_the_first_failure_refuses() {
        let point = |fresh, on_window, shown, unobscured| Point {
            fresh,
            on_window,
            shown,
            unobscured,
        };
        assert_eq!(reach(&point(true, true, true, true)), Ok(()));
        assert_eq!(reach(&point(false, false, false, false)), Err(Miss::Stale));
        assert_eq!(
            reach(&point(true, false, false, false)),
            Err(Miss::OffWindow)
        );
        assert_eq!(reach(&point(true, true, false, false)), Err(Miss::Hidden));
        assert_eq!(reach(&point(true, true, true, false)), Err(Miss::Obscured));
    }

    #[test]
    fn restore_needs_a_known_saved_focus_before_focusing() {
        assert_eq!(restore(Fact::Known(Some(5))).unwrap(), 5);
        assert_eq!(
            restore::<u64>(Fact::Known(None)).unwrap_err().to_string(),
            "foreground_unavailable: the compositor exposes no restorable prior focus, so nothing was focused"
        );
        assert_eq!(
            restore::<u64>(unknown()).unwrap_err().to_string(),
            "foreground_unavailable: no source"
        );
    }

    #[test]
    fn identity_requires_both_the_process_and_window() {
        let target = (107, 7);
        identity(&target, &Fact::Known(Some(target))).unwrap();
        for observed in [
            Fact::Known(Some((108, 7))),
            Fact::Known(Some((107, 8))),
            Fact::Known(None),
            unknown(),
        ] {
            assert!(identity(&target, &observed)
                .unwrap_err()
                .to_string()
                .starts_with("foreground_unavailable:"));
            assert!(!focused(&target, &observed));
        }
        assert!(focused(&target, &Fact::Known(Some(target))));
    }
}
