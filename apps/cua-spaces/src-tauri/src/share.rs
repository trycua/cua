// SPDX-License-Identifier: FSL-1.1-MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Sharing a Space with other cua.ai accounts (the Share sheet). The sheet
//! is the app core's (`share.*`, shared with the SwiftUI app); these
//! commands run its requests through the app's Spaces runtime and the
//! account's relay.
//!
//! Sharing hands the Space to someone else, so [`AppShareConsent`] asks the
//! system to confirm it is the user: Touch ID or the login password on
//! macOS, Windows Hello or the account password on Windows, polkit on Linux
//! (the action the daemon's shares ask for). Where the system has no prompt
//! to show, nothing is shared.

use cua_spaces::share::{ShareConsent, ShareRole, SpaceShares};

use crate::core::{AppCore, CmdResult};

/// Confirms a share for the app's own Spaces runtime.
pub struct AppShareConsent;

impl ShareConsent for AppShareConsent {
    fn confirm(&self, reason: &str) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            crate::biometric::authorize(reason)
        }
        #[cfg(not(target_os = "macos"))]
        {
            use cua_teleport::biometric::{confirm_user, POLKIT_ACTION};
            answer(confirm_user(POLKIT_ACTION, reason))
        }
    }
}

/// The system prompt's answer. Only a yes shares: a refusal, a cancelled or
/// broken prompt and a system with none are all errors.
#[cfg(any(test, not(target_os = "macos")))]
fn answer(asked: Result<(), cua_teleport::AuthError>) -> Result<(), String> {
    asked.map_err(msg)
}

/// Someone who lost access to a computer because sharing is for teams now
/// (the Share note's input; `share.removalNote` words it).
#[derive(Debug, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ShareRemovalView {
    pub who: String,
    pub machine_name: String,
}

fn msg(e: impl std::fmt::Display) -> String {
    e.to_string()
}

impl AppCore {
    /// Who `space` is shared with.
    pub async fn space_shares(&self, space: &str) -> CmdResult<SpaceShares> {
        self.spaces().space_shares(space).await.map_err(msg)
    }

    /// Shares `space` with `who` as `role` (`viewer` or `editor`).
    pub async fn share_space(&self, space: &str, who: &str, role: &str) -> CmdResult<SpaceShares> {
        let role = ShareRole::parse(role).map_err(msg)?;
        self.spaces()
            .share_space(space, who, role)
            .await
            .map_err(msg)
    }

    /// Who lost access to the account's shared computers since the owner
    /// last acknowledged (none on a server that predates team-only sharing).
    pub async fn share_removals(&self) -> CmdResult<Vec<ShareRemovalView>> {
        Ok(self
            .spaces()
            .share_removals()
            .await
            .map_err(msg)?
            .into_iter()
            .map(|r| ShareRemovalView {
                who: r.who,
                machine_name: r.machine_name,
            })
            .collect())
    }

    /// The owner has seen the note.
    pub async fn ack_share_removals(&self) -> CmdResult<()> {
        self.spaces().ack_share_removals().await.map_err(msg)
    }

    /// Stops sharing `space` with `who`.
    pub async fn unshare_space(&self, space: &str, who: &str) -> CmdResult<SpaceShares> {
        self.spaces()
            .unshare_space(space, Some(who))
            .await
            .map_err(msg)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use cua_teleport::AuthError;

    #[test]
    fn only_a_yes_from_the_system_shares() {
        assert_eq!(answer(Ok(())), Ok(()));
        for no in [
            AuthError::Unavailable,
            AuthError::Denied,
            AuthError::Cancelled,
            AuthError::Failed("no agent".into()),
        ] {
            assert_eq!(answer(Err(no.clone())), Err(no.to_string()));
        }
    }

    // No prompt is raised: the teleport crate's test sandbox refuses to run
    // pkcheck, as on a machine that has none.
    #[cfg(target_os = "linux")]
    #[test]
    fn without_a_system_prompt_nothing_is_shared() {
        std::env::set_var(cua_teleport::host::TEST_SANDBOX_ENV, "1");
        let e = AppShareConsent.confirm("share a Space").unwrap_err();
        assert!(e.contains("confirmation is unavailable"), "{e}");
    }
}
