// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! The follow-up presses of a background double or triple click.
//!
//! The first press can make the target activate itself (a web view hosted in
//! a native window does). The loan ends then, as it must for a new action,
//! but the rest of the same burst still lands on the window it was aimed at.

use super::focus::FOCUS_MOVED;
use super::{desktop, Dispatch};
use anyhow::Result;

impl Dispatch {
    /// Admit press `index` of one burst on `target`. `live` reads whether the
    /// target can still take the press and which window is in front.
    ///
    /// Any interruption other than the target's own activation (request
    /// cancellation, a closed target, an opened modal or menu, a switch to a
    /// third window) aborts the burst.
    pub fn admit_press(
        &self,
        index: usize,
        target: u64,
        prior: u64,
        live: impl FnOnce() -> (bool, u64),
    ) -> Result<()> {
        let Err(error) = self.admit() else {
            return Ok(());
        };
        if index == 0 {
            return Err(error);
        }
        let (alive, foreground) = live();
        let seen = desktop().snapshot();
        let focus = seen.focus.map(|w| w.id);
        let menu = seen.menu.is_some();
        let stopped = self.stopped();
        if self_activated(stopped, alive, foreground, focus, target, prior, menu) {
            return Ok(());
        }
        tracing::warn!(
            index,
            alive,
            foreground,
            ?focus,
            target,
            prior,
            menu,
            %error,
            "aborting the rest of a click burst"
        );
        Err(error)
    }
}

/// Whether the loan ended only because the target itself announced focus,
/// whether or not it also took the live foreground.
fn self_activated(
    stopped: Option<&str>,
    target_alive: bool,
    foreground: u64,
    focus: Option<u64>,
    target: u64,
    prior: u64,
    menu_open: bool,
) -> bool {
    let allowed = |id: u64| id != 0 && (id == target || (prior != 0 && id == prior));
    target_alive
        && !menu_open
        && allowed(foreground)
        && focus.is_some_and(allowed)
        && stopped == Some(FOCUS_MOVED)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_activated_followup_only_allows_guarded_target_focus_loss() {
        const TARGET: u64 = 100;
        const PRIOR: u64 = 200;
        const THIRD: u64 = 300;
        assert!(
            self_activated(
                Some(FOCUS_MOVED),
                true,
                TARGET,
                Some(TARGET),
                TARGET,
                PRIOR,
                false,
            ),
            "target self-activated to foreground"
        );
        assert!(
            self_activated(
                Some(FOCUS_MOVED),
                true,
                PRIOR,
                Some(TARGET),
                TARGET,
                PRIOR,
                false,
            ),
            "the prior kept the live front while the target announced itself"
        );
        assert!(
            !self_activated(
                Some(FOCUS_MOVED),
                true,
                THIRD,
                Some(TARGET),
                TARGET,
                PRIOR,
                false,
            ),
            "live foreground on a third window must abort"
        );
        assert!(
            !self_activated(
                Some(FOCUS_MOVED),
                true,
                PRIOR,
                Some(THIRD),
                TARGET,
                PRIOR,
                false,
            ),
            "DesktopState focus on a third window must abort"
        );
        assert!(
            !self_activated(
                Some(FOCUS_MOVED),
                true,
                0,
                Some(TARGET),
                TARGET,
                PRIOR,
                false,
            ),
            "missing live foreground window must abort"
        );
        assert!(
            !self_activated(Some(FOCUS_MOVED), true, TARGET, None, TARGET, PRIOR, false,),
            "missing DesktopState focus must abort"
        );
        assert!(
            !self_activated(
                Some(FOCUS_MOVED),
                false,
                TARGET,
                Some(TARGET),
                TARGET,
                PRIOR,
                false,
            ),
            "closed or covered target must abort"
        );
        assert!(
            !self_activated(
                Some(FOCUS_MOVED),
                true,
                TARGET,
                Some(TARGET),
                TARGET,
                PRIOR,
                true,
            ),
            "open menu must abort"
        );
        for other in [
            Some("request interrupted"),
            Some("target opened a modal window"),
            Some("target opened a menu"),
            Some("target closed"),
            Some("desktop event stream disconnected"),
            None,
        ] {
            assert!(
                !self_activated(other, true, TARGET, Some(TARGET), TARGET, PRIOR, false,),
                "non-focus interruption must abort: {other:?}"
            );
        }
    }
}
