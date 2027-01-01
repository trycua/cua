//! Sharing a Space with people in your team, to watch or to edit.
//!
//! Sharing is for teams (CUA-1883): only members of your own team, one at a
//! time or the whole team, and only from an account in a team on a plan with
//! sharing. The Spaces API decides (team membership comes from Keycloak
//! organisations); the relay enforces, when a share is made and each time one
//! is used. This crate asks first only to give a clear message, and turns the
//! refusals into plain words ([`NO_TEAM`], [`outside_team`]).
//!
//! Every shared Space is a machine of the owner's account on the relay
//! (`relay:<machine-id>` to the people it is shared with):
//!
//! - a host (`relay:<id>`, from `cua host setup`) already is one;
//! - any other Space whose cua-spacesd supports `relay_attach` (local,
//!   cloud, or added by address) becomes one on its first share: the owner's
//!   account registers a machine for it and the Space's own driver joins
//!   the relay (`SystemService.AttachRelay`), with no restart and no inbound
//!   port.
//!
//! The relay's two lists decide who gets in: `allow` (editors: full use,
//! input as a human) and `viewers` (presence with their own cursor and a
//! view-only stream). Entries are account ids or verified emails, the same
//! allowlist `cua host share` uses, and every invitee's client device must
//! be enrolled for their account. The Space's driver enforces the role
//! itself: a viewer's input, shell, files and MCP are refused there.
//! Removing someone takes effect at once (the relay cuts their open
//! streams). Every share, removal, attach and detach is a line in the
//! hash-chained `<cua home>/shares-audit.jsonl`; joins and refusals are in
//! the relay's audit log and the Space's access log.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::{Error, Result, SpaceId, Spaces};

/// Why an account without a team cannot share, as the apps say it.
pub const NO_TEAM: &str = "Sharing is for teams. Start a team to share this Space.";

/// Where Teams starts, at one seat.
pub const TEAMS_URL: &str = "https://app.cua.ai/buy/teams?from=app_share";

/// Why `who` cannot be shared with.
pub fn outside_team(who: &str) -> String {
    format!("{who} isn't in your team. Invite them to your team first.")
}

/// The user's confirmation before a Space is shared: sharing hands a
/// desktop to another account, so an agent calling `share_space` must not
/// be able to do it on its own. `cua daemon` answers with user presence
/// (Touch ID or the login password, as the Keyvault does); the `cua` CLI
/// running without a daemon asks on the terminal.
pub trait ShareConsent: Send + Sync {
    /// `Ok` only when the user confirmed `reason` just now.
    fn confirm(&self, reason: &str) -> std::result::Result<(), String>;
}

pub use crate::relay::RELAY_ATTACH_FEATURE;

/// Relay machine meta: the OS of the Space a machine is (`linux`, `macos`,
/// `windows`).
pub const META_SPACE_OS: &str = "cua.space.os";

/// What a person may do in a shared Space.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ShareRole {
    /// Presence with their own named cursor and a view-only stream.
    Viewer,
    /// Full use of the Space; their input is a human-origin session.
    Editor,
}

impl ShareRole {
    /// Parses `viewer` / `editor`.
    pub fn parse(s: &str) -> Result<ShareRole> {
        match s.trim().to_ascii_lowercase().as_str() {
            "viewer" | "view" | "watch" => Ok(ShareRole::Viewer),
            "editor" | "edit" => Ok(ShareRole::Editor),
            other => Err(Error::invalid(format!(
                "role {other:?}: use viewer or editor"
            ))),
        }
    }

    /// `viewer` / `editor`.
    pub fn as_str(self) -> &'static str {
        match self {
            ShareRole::Viewer => "viewer",
            ShareRole::Editor => "editor",
        }
    }
}

/// One person a Space is shared with.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareEntry {
    /// An account id or a (verified) email, as shared.
    pub who: String,
    pub role: ShareRole,
    /// Connected through the relay right now.
    #[serde(default)]
    pub connected: bool,
}

/// A Space's shares.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceShares {
    /// The Space, as the owner names it.
    pub space: String,
    /// The relay machine it is shared as (empty when never shared).
    pub machine: String,
    /// What the people it is shared with open: `relay:<machine>`.
    pub invitee_space: String,
    /// The relay URL of the machine.
    pub url: String,
    /// The machine is connected to the relay now.
    pub online: bool,
    pub shares: Vec<ShareEntry>,
}

/// A Space published on the relay.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayRegistration {
    /// The Space, as the owner names it.
    pub space: String,
    /// How the account's other devices (and anyone it is shared with)
    /// reach it: `relay:<machine>`.
    pub relay_space: String,
    /// The relay machine id.
    pub machine: String,
    /// The relay URL of the machine.
    pub url: String,
    /// Connected to the relay now.
    pub online: bool,
}

/// One owner-side audit line (newest first in listings).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShareAudit {
    pub ts_ms: u64,
    /// `share`, `unshare`, `attach`, `detach`.
    pub action: String,
    pub space: String,
    pub detail: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
struct Attached {
    /// The relay machine id of an attached (non-host) Space.
    machine: String,
    /// Listed on the relay by Cua itself ([`publish`]), not by hand: Cua
    /// also takes it off again.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    auto: bool,
    /// The account (its id) that listed it, for an automatic one.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    account: String,
    /// The Space it was attached for ([`crate::instance`]): another one
    /// under the same name gets a machine of its own. Empty in a record
    /// from before instance ids, which may be of an earlier Space.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    instance: String,
}

mod publish;

/// Spaces with a background re-attach running (one each).
static REATTACHING: std::sync::LazyLock<std::sync::Mutex<std::collections::BTreeSet<String>>> =
    std::sync::LazyLock::new(Default::default);

static REATTACH_STEP_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(2000);

fn reattach_step() -> std::time::Duration {
    std::time::Duration::from_millis(REATTACH_STEP_MS.load(std::sync::atomic::Ordering::Relaxed))
}

/// Shortens the pauses between background re-attach and publish retries
/// for a Space whose cua-spacesd is still waking (tests only).
#[doc(hidden)]
pub fn set_waking_retry_ms(ms: u64) {
    REATTACH_STEP_MS.store(ms, std::sync::atomic::Ordering::Relaxed);
    publish::set_waking_retry(std::time::Duration::from_millis(ms.saturating_mul(5)));
}

/// Whether the relay row names `host` as its host (always true without a
/// host to name).
pub(crate) fn host_matches(m: &cua_host::Machine, host: Option<&str>) -> bool {
    host.is_none_or(|h| m.host.as_deref() == Some(h))
}

/// A Space whose image runs cua-spacesd, which is not answering yet.
pub(crate) fn waking_error(space: &str) -> Error {
    Error::SpacesdNotAvailable {
        space: space.into(),
        reason: "its cua-spacesd is not answering yet (the Space is still starting)".into(),
    }
}

pub(crate) fn is_waking(e: &Error) -> bool {
    matches!(e, Error::SpacesdNotAvailable { .. })
}
pub use publish::{
    CHANGED as PUBLISH_CHANGED, Off, PublishReport, PublishStatus, breaker_wait, jitter,
};

/// Normalizes an invitee: an email (lowercased) or an account id. Teams and
/// organizations are not relay principals, so `team:` / `org:` entries are
/// refused with the reason.
pub fn normalize_who(who: &str) -> Result<String> {
    let w = who.trim();
    if w.is_empty() || w.len() > 254 || w.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(Error::invalid(format!(
            "{who:?} is not an email or account id"
        )));
    }
    if w.starts_with("team:") || w.starts_with("org:") || w.starts_with("group:") {
        return Err(Error::invalid(if cua_home::experimental::teams_enabled() {
            "share with an account (email or account id), or with a team as team:<id> (`cua team ls`)"
        } else {
            "share with an account (email or account id)"
        }));
    }
    if w.contains('@') {
        let (local, domain) = w.split_once('@').unwrap_or_default();
        if local.is_empty()
            || !domain.contains('.')
            || domain.starts_with('.')
            || domain.ends_with('.')
        {
            return Err(Error::invalid(format!("{who:?} is not an email address")));
        }
        return Ok(w.to_ascii_lowercase());
    }
    if !w
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ':'))
    {
        return Err(Error::invalid(format!(
            "{who:?} is not an email or account id"
        )));
    }
    Ok(w.to_string())
}

/// A Teams error as the user reads it: a team that is not theirs, a plan
/// that lacks team machines, a server without Teams.
fn team_err(e: cua_host::Error) -> Error {
    use cua_host::spaces_api::is_feature_required;
    match e {
        cua_host::Error::NotFound(m) if m.contains("org_not_found") => Error::NotFound(
            "that team (you are not in it, or it does not exist; a team joined a moment ago shows up after you sign in again)".into(),
        ),
        e if is_feature_required(&e) => Error::Relay(cua_host::Error::PermissionDenied(
            "this team's plan does not include team computers (yet): finish the Teams checkout at app.cua.ai, then try again".into(),
        )),
        cua_host::Error::PermissionDenied(m) if m.contains("machine_limit") => {
            Error::Relay(cua_host::Error::PermissionDenied(
                "the team has as many computers as its seats allow: add seats at app.cua.ai".into(),
            ))
        }
        other => Error::Relay(other),
    }
}

/// The team a `team:<id>` invitee names (`None` for anything else).
/// Sharing with a team makes the Space a team machine: every member (and
/// their agents) sees it and opens it as an editor from a device a team
/// admin approved.
/// With Teams turned off ([`cua_home::experimental`]) a
/// `team:<id>` invitee is refused.
pub fn team_of(who: &str) -> Option<Result<String>> {
    team_of_with(who, cua_home::experimental::teams_enabled())
}

fn team_of_with(who: &str, teams: bool) -> Option<Result<String>> {
    let id = who.trim().strip_prefix("team:")?;
    if !teams {
        return Some(Err(Error::invalid(format!(
            "{} Share with people (email or account id).",
            cua_home::experimental::TEAMS_UNAVAILABLE
        ))));
    }
    // A team is an organization: its id (a UUID) or alias. The relay's
    // old `team-…` ids are refused, never sent anywhere.
    Some(if cua_host::spaces_api::is_legacy_team_id(id) {
        Err(Error::invalid(format!(
            "{who:?} is a team of the old Teams, which this version no longer uses: use team:<id> as `cua team ls` shows it"
        )))
    } else if cua_host::spaces_api::is_org_ref(id) {
        Ok(id.to_string())
    } else {
        Err(Error::invalid(format!(
            "{who:?} is not a team: use team:<id> as `cua team ls` shows it"
        )))
    })
}

/// Moves `who` onto the list for `role` (or off both with `None`).
pub fn apply_share(
    allow: &mut Vec<String>,
    viewers: &mut Vec<String>,
    who: &str,
    role: Option<ShareRole>,
) {
    let same = |a: &String| a.eq_ignore_ascii_case(who);
    allow.retain(|a| !same(a));
    viewers.retain(|a| !same(a));
    match role {
        Some(ShareRole::Editor) => allow.push(who.to_string()),
        Some(ShareRole::Viewer) => viewers.push(who.to_string()),
        None => {}
    }
}

/// The teams (organization ids) `machine` is a machine of, with the role
/// their members have, and the first error that kept a team from being
/// looked at. A server without Teams, or Teams turned off, has none.
async fn teams_of_machine(
    relay: &crate::relay::RelayAccount,
    token: &str,
    machine: &str,
) -> (Vec<(String, ShareRole)>, Option<cua_host::Error>) {
    let mut teams = Vec::new();
    if !cua_home::experimental::teams_enabled() {
        return (teams, None);
    }
    let api = match relay.spaces_api() {
        Ok(api) => api,
        Err(e) => return (teams, Some(e)),
    };
    let me = match api.me(token).await {
        Ok(me) => me,
        Err(e) if cua_host::spaces_api::server_has_no_teams(&e) => return (teams, None),
        Err(e) => return (teams, Some(e)),
    };
    let mut failed = None;
    for org in me.orgs.iter().filter(|o| o.has("team_machines")) {
        match api.org_machines(token, &org.id).await {
            Ok(ms) => teams.extend(ms.iter().find(|m| m.machine_id == machine).map(|m| {
                let role = match m.role.as_str() {
                    "viewer" => ShareRole::Viewer,
                    _ => ShareRole::Editor,
                };
                (org.id.clone(), role)
            })),
            Err(e) if cua_host::spaces_api::server_has_no_teams(&e) => {}
            Err(e) => failed = failed.or(Some(e)),
        }
    }
    (teams, failed)
}

fn entries(m: &crate::relay::RelayMachine) -> Vec<ShareEntry> {
    let connected = |who: &str| {
        m.clients.iter().any(|c| {
            c.id.eq_ignore_ascii_case(who)
                || c.email
                    .as_deref()
                    .is_some_and(|e| e.eq_ignore_ascii_case(who))
        })
    };
    m.allow
        .iter()
        .map(|w| ShareEntry {
            who: w.clone(),
            role: ShareRole::Editor,
            connected: connected(w),
        })
        .chain(m.viewers.iter().map(|w| ShareEntry {
            who: w.clone(),
            role: ShareRole::Viewer,
            connected: connected(w),
        }))
        .collect()
}

/// A refusal from the relay or the Spaces API about who a Space is shared
/// with, in plain words; any other error as it is.
fn share_refused(e: cua_host::Error, who: &str) -> Error {
    let text = e.to_string();
    if text.contains("sharing_needs_team") {
        Error::Relay(cua_host::Error::PermissionDenied(NO_TEAM.into()))
    } else if text.contains("share_outside_team") {
        Error::Relay(cua_host::Error::PermissionDenied(outside_team(who)))
    } else {
        Error::Relay(e)
    }
}

impl Spaces {
    /// Refuses early, before asking the user to confirm, when this account
    /// is in no team that can share. Best effort: a server that predates
    /// team-only sharing, or one that cannot be reached, lets the share
    /// through to the relay, which decides.
    async fn require_team_to_share(&self) -> Result<()> {
        let relay = self.relay()?;
        let (Ok(api), Ok(token)) = (relay.spaces_api(), relay.tokens.access_token().await) else {
            return Ok(());
        };
        match api.sharing(&token).await {
            Ok(s) if !s.can_share => Err(Error::Relay(cua_host::Error::PermissionDenied(
                NO_TEAM.into(),
            ))),
            _ => Ok(()),
        }
    }

    /// People removed from this account's shared Spaces because they are not
    /// in its team, since the owner last acknowledged. For the one-line note
    /// in the apps; empty when there is nothing, or the server has nothing
    /// like it yet.
    pub async fn share_removals(&self) -> Result<Vec<cua_host::spaces_api::ApiShareRemoval>> {
        let relay = self.relay()?;
        let api = relay.spaces_api()?;
        let token = relay.tokens.access_token().await?;
        match api.share_removals(&token).await {
            Err(e) if cua_host::spaces_api::is_teams_unavailable(&e) => Ok(vec![]),
            other => Ok(other?),
        }
    }

    /// The owner has seen [`Self::share_removals`].
    pub async fn ack_share_removals(&self) -> Result<()> {
        let relay = self.relay()?;
        let api = relay.spaces_api()?;
        let token = relay.tokens.access_token().await?;
        match api.ack_share_removals(&token).await {
            Err(e) if cua_host::spaces_api::is_teams_unavailable(&e) => Ok(()),
            other => Ok(other?),
        }
    }

    fn shares_path(&self) -> PathBuf {
        self.home_dir().join("shared-spaces.json")
    }

    fn shares_audit(&self) -> crate::audit::AuditLog {
        crate::audit::AuditLog::new(self.home_dir().join("shares-audit.jsonl"))
    }

    fn attached(&self) -> BTreeMap<String, Attached> {
        self.try_attached().unwrap_or_else(|e| {
            tracing::warn!("shared spaces: {e}");
            BTreeMap::new()
        })
    }

    /// The attached Spaces; an error when the record is there but can't be
    /// read, which is not the same as nothing attached.
    fn try_attached(&self) -> Result<BTreeMap<String, Attached>> {
        let path = self.shares_path();
        let bad = |e: &dyn std::fmt::Display| {
            Error::Io(std::io::Error::other(format!("{}: {e}", path.display())))
        };
        match std::fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b).map_err(|e| bad(&e)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
            Err(e) => Err(bad(&e)),
        }
    }

    /// The Spaces this device attached to the relay to share them: Space
    /// id -> relay machine id.
    pub(crate) fn attached_machines(&self) -> BTreeMap<String, String> {
        self.attached()
            .into_iter()
            .map(|(space, a)| (space, a.machine))
            .collect()
    }

    /// This computer's own relay machine id when it is set up as a host
    /// that is sharing (the id its Spaces name as their host).
    pub(crate) fn own_host_id(&self) -> Option<String> {
        let c = cua_host::Host::new(self.home_dir()).config().ok()??;
        (c.sharing && !c.paused_signed_out)
            .then_some(c.machine_id)
            .flatten()
            .filter(|m| !m.is_empty())
    }

    /// Changes the attached Spaces under a lock, so Spaces attached and
    /// detached side by side (by the daemon and the CLI, too) do not
    /// overwrite each other. A record that
    /// can't be read is left as it is: its Spaces are still on the relay.
    fn update_attached(&self, f: impl FnOnce(&mut BTreeMap<String, Attached>)) -> Result<()> {
        let path = self.shares_path();
        cua_home::guard_write(&path)?;
        let _lock = crate::state_file::lock(&path)?;
        let before = self.try_attached()?;
        let mut all = before.clone();
        f(&mut all);
        if all == before {
            return Ok(());
        }
        cua_home::write_private(&path, &serde_json::to_vec_pretty(&all)?)?;
        Ok(())
    }

    fn audit_share(&self, action: &str, space: &str, detail: &str) {
        if let Err(e) = self.shares_audit().append("user", action, space, detail) {
            tracing::warn!("share audit: {e}");
        }
    }

    /// The owner-side share audit, newest first (for one Space or all).
    pub fn share_audit(&self, space: Option<&str>, limit: usize) -> Result<Vec<ShareAudit>> {
        let (events, verdict) = self
            .shares_audit()
            .tail(limit.max(1) * 8)
            .map_err(|e| Error::Io(std::io::Error::other(e.to_string())))?;
        verdict.map_err(|e| Error::invalid(format!("the share audit log does not verify: {e}")))?;
        Ok(events
            .into_iter()
            .filter(|e| space.is_none_or(|s| e.path == s))
            .take(limit)
            .map(|e| ShareAudit {
                ts_ms: e.ts_ms,
                action: e.action,
                space: e.path,
                detail: e.detail,
            })
            .collect())
    }

    /// The relay machine `space` is (or would be) shared as, when it is one
    /// of the account's machines or was attached before.
    ///
    /// An error when the record can't be read: "not shared" would tell someone
    /// taking access away that nobody has it.
    fn share_machine(&self, space: &str, id: &SpaceId) -> Result<Option<String>> {
        Ok(match id {
            SpaceId::Relay { machine_id } => Some(machine_id.clone()),
            _ => self.try_attached()?.remove(space).map(|a| a.machine),
        })
    }

    /// [`Spaces::rename`] on the relay: a `relay:` Space, a Space you
    /// shared (its attached machine) and a Space this computer provides to
    /// your other devices are machines there, renamed so everyone who
    /// lists them sees the new name. A `relay:` Space you do not own is
    /// refused; for the others nothing on the relay is a refusal (signed
    /// out, the machine gone, one a teammate created on this computer):
    /// they are renamed here only.
    pub(crate) async fn rename_on_relay(
        &self,
        info: &crate::SpaceInfo,
        id: &SpaceId,
        name: &str,
    ) -> Result<()> {
        let relay_space = matches!(id, SpaceId::Relay { .. });
        let machine = match id {
            SpaceId::Relay { machine_id } => Some(machine_id.clone()),
            _ => self
                .attached()
                .get(&info.id)
                .map(|a| a.machine.clone())
                .or_else(|| {
                    self.provided_now()
                        .unwrap_or_default()
                        .into_iter()
                        .find(|p| p.local_space == info.id)
                        .map(|p| p.relay_machine)
                }),
        };
        let Some(machine) = machine else {
            return Ok(());
        };
        let shown = info.shown_name().to_string();
        let refused = || {
            Error::Relay(cua_host::Error::PermissionDenied(format!(
                "{shown} is shared with you. Only its owner can rename it."
            )))
        };
        let relay = match self.relay_account() {
            Some(r) => r,
            // Not signed in: the relay's own "sign in" error.
            None if relay_space => self.relay()?,
            None => {
                tracing::info!(space = %info.id, "renamed here only: not signed in to the relay");
                return Ok(());
            }
        };
        let token = relay.tokens.access_token().await?;
        let client = relay.client().await?;
        let m = match client.machine(&token, &machine).await.map_err(Error::from) {
            Ok(m) => m,
            Err(e) if !relay_space && e.tag() == "not_found" => return Ok(()),
            Err(e) => return Err(e),
        };
        if m.role != "owner" {
            if relay_space {
                return Err(refused());
            }
            return Ok(());
        }
        client
            .patch(
                &token,
                &machine,
                &cua_host::MachinePatch {
                    name: Some(name.to_string()),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| match e {
                cua_host::Error::PermissionDenied(_) => refused(),
                e => e.into(),
            })?;
        // Every copy of the name on this device, found by the machine id.
        self.adopt_relay_machine_name(&machine, name);
        Ok(())
    }

    /// Makes sure `space` is a machine of the owner's account on the relay,
    /// online now, and returns its id: a host already is one; any other
    /// Space's driver is attached (registered on first share, re-attached
    /// after the Space restarted).
    async fn ensure_shared_machine(&self, space: &str) -> Result<String> {
        self.ensure_shared_machine_with(space, true).await
    }

    /// [`Self::ensure_shared_machine`]; with `wait` false it asks the relay
    /// for nothing it does not need: no read of the machine first (the caller
    /// has the directory) and no polling until the driver is online (the
    /// next pass sees it), so one Space costs the relay one registration.
    async fn ensure_shared_machine_with(&self, space: &str, wait: bool) -> Result<String> {
        let id = self.resolve(space)?;
        let canonical = id.to_string();
        let relay = self.relay()?;
        let token = relay.tokens.access_token().await?;
        let client = relay.client().await?;
        if let SpaceId::Relay { machine_id } = &id {
            let m = client.machine(&token, machine_id).await?;
            if m.role != "owner" {
                return Err(Error::Relay(cua_host::Error::PermissionDenied(format!(
                    "{canonical} is shared with you; only its owner can share it"
                ))));
            }
            return Ok(machine_id.clone());
        }
        let mut s = self.space(&canonical).await?;
        if !s.has_spacesd() && self.record_expects_spacesd(&id) {
            // Its image runs cua-spacesd (it answered before): the Space is
            // still waking, not unsupported. Dial once more now; if it still
            // does not answer, say so (a later pass tries again).
            self.drop_connection(&id).await;
            s = self.space(&canonical).await?;
            if !s.has_spacesd() {
                return Err(waking_error(&canonical));
            }
        }
        s.require(RELAY_ATTACH_FEATURE)?;
        let instance = self.instance_id(&id)?;
        // Before anything joins the relay: what can't be recorded here could
        // not be taken off it later.
        let known = self.try_attached()?.remove(&canonical);
        let mut attached = known.clone().unwrap_or_default();
        if attached.machine.is_empty() || attached.instance != instance {
            // Left by an earlier Space of this name, or by one nothing tells
            // apart from it: that machine goes, with whoever it was shared
            // with. Listed automatically or by hand carries over.
            if known.is_some() {
                let _ = self.release_attached(&canonical).await;
            }
            attached.machine = format!("space-{:016x}", rand::random::<u64>());
            attached.instance = instance;
        }
        let machine = attached.machine.clone();
        let host_id = self.own_host_id();
        if wait
            && let Ok(m) = client.machine(&token, &machine).await
            && m.online
            && m.role == "owner"
            && host_matches(&m, host_id.as_deref())
        {
            return Ok(machine);
        }
        let listed = self.list()?.into_iter().find(|i| i.id == canonical);
        let os = listed.as_ref().map(|i| i.os.clone()).unwrap_or_default();
        let name = listed
            .map(|i| i.shown_name().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| canonical.clone());
        // What the Space runs, so the relay can keep macOS Spaces out of
        // teams on its own.
        let meta = if os.is_empty() {
            Default::default()
        } else {
            std::collections::BTreeMap::from([(META_SPACE_OS.to_string(), os)])
        };
        // Registering again keeps the lists and rotates the machine token.
        let reg = client
            .register(
                &token,
                &cua_host::relay::RegisterRequest {
                    id: machine.clone(),
                    name,
                    allow: vec![],
                    // This computer provides the Space, so the phone and
                    // the owner's other devices read its thread through
                    // this computer's daemon.
                    host: host_id.clone(),
                    meta,
                },
            )
            .await
            .map_err(|e| match e {
                cua_host::Error::InvalidArgument(m) => Error::invalid(m),
                other => Error::Relay(other),
            })?;
        if let Err(e) = s
            .spacesd()?
            .system()
            .attach_relay(cua_proto::env::v1::AttachRelayRequest {
                relay_url: relay.url.clone(),
                machine_token: reg.machine_token,
                machine_id: machine.clone(),
                relay_jwks_json: reg.jwks.to_string(),
                owner: reg.machine.owner.id.clone(),
                owner_email: reg.machine.owner.email.clone().unwrap_or_default(),
            })
            .await
        {
            let err = cua_spacesd_client::Error::from(e);
            if matches!(err, cua_spacesd_client::Error::Transport(_)) {
                self.forget_stale_connection(&canonical).await;
            }
            return Err(Error::Env(err));
        }
        // Re-read under the lock: Spaces attach side by side.
        self.update_attached(|all| {
            all.insert(canonical.clone(), attached);
        })?;
        self.audit_share("attach", &canonical, &format!("machine={machine}"));
        // The driver dials out on its own: wait (bounded) until the relay
        // lists it online.
        for _ in 0..if wait { 100 } else { 0 } {
            if client
                .machine(&token, &machine)
                .await
                .is_ok_and(|m| m.online)
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        }
        Ok(machine)
    }

    async fn shares_of(&self, space: &str, machine: &str) -> Result<SpaceShares> {
        let relay = self.relay()?;
        let token = relay.tokens.access_token().await?;
        let client = relay.client().await?;
        let m = client.machine(&token, machine).await?;
        let mut shares = entries(&m);
        // Best effort: the people are known either way.
        let (teams, _) = teams_of_machine(&relay, &token, machine).await;
        shares.extend(teams.into_iter().map(|(org, role)| ShareEntry {
            who: format!("team:{org}"),
            role,
            connected: false,
        }));
        Ok(SpaceShares {
            space: space.to_string(),
            machine: machine.to_string(),
            invitee_space: format!("relay:{machine}"),
            url: m.url.clone(),
            online: m.online,
            shares,
        })
    }

    /// Shares `space` with `who` (an email or account id) as `role`,
    /// replacing any earlier role. The first share of a Space that is not a
    /// host attaches its driver to the relay. Returns the Space's shares.
    pub async fn share_space(
        &self,
        space: &str,
        who: &str,
        role: ShareRole,
    ) -> Result<SpaceShares> {
        if let Some(team) = team_of(who) {
            return self
                .share_with_team_as(space, &team?, role, &mut |_| {})
                .await;
        }
        let who = normalize_who(who)?;
        let canonical = self.resolve(space)?.to_string();
        self.require_team_to_share().await?;
        let consent = self
            .inner
            .share_consent
            .read()
            .expect("share consent")
            .clone()
            .ok_or_else(|| {
            Error::host(
                "share consent",
                "nothing here can ask you to confirm; share from the Cua app or run `cua spaces share` in a terminal",
            )
        })?;
        let label = self.space_label(&canonical);
        let reason = match role {
            ShareRole::Viewer => format!("let {who} watch \"{label}\""),
            ShareRole::Editor => format!("let {who} use \"{label}\" (see and control it)"),
        };
        tokio::task::spawn_blocking(move || consent.confirm(&reason))
            .await
            .map_err(|e| Error::invalid(format!("consent prompt: {e}")))?
            .map_err(|why| {
                Error::Relay(cua_host::Error::PermissionDenied(format!(
                    "not shared: {why}"
                )))
            })?;
        let machine = self.ensure_shared_machine(&canonical).await?;
        let relay = self.relay()?;
        let token = relay.tokens.access_token().await?;
        let client = relay.client().await?;
        let m = client.machine(&token, &machine).await?;
        let (mut allow, mut viewers) = (m.allow.clone(), m.viewers.clone());
        apply_share(&mut allow, &mut viewers, &who, Some(role));
        client
            .patch(
                &token,
                &machine,
                &cua_host::MachinePatch {
                    allow: Some(allow),
                    viewers: Some(viewers),
                    ..Default::default()
                },
            )
            .await
            .map_err(|e| share_refused(e, &who))?;
        self.audit_share("share", &canonical, &format!("{who} {}", role.as_str()));
        self.shares_of(&canonical, &machine).await
    }

    /// Stops sharing `space` with `who`, at once (their open streams are
    /// cut). With `who = None` the Space stops being shared with anyone,
    /// teams included, and a Space that is not a host leaves the relay.
    pub async fn unshare_space(&self, space: &str, who: Option<&str>) -> Result<SpaceShares> {
        if let Some(team) = who.and_then(team_of) {
            return self.unshare_from_team(space, &team?).await;
        }
        let id = self.resolve(space)?;
        let canonical = id.to_string();
        let Some(machine) = self.share_machine(&canonical, &id)? else {
            self.info(&id)?;
            return Ok(SpaceShares {
                space: canonical,
                ..Default::default()
            });
        };
        let relay = self.relay()?;
        let token = relay.tokens.access_token().await?;
        let client = relay.client().await?;
        let m = client.machine(&token, &machine).await?;
        let (mut allow, mut viewers) = (m.allow.clone(), m.viewers.clone());
        match who {
            Some(w) => apply_share(&mut allow, &mut viewers, &normalize_who(w)?, None),
            None => {
                allow.clear();
                viewers.clear();
            }
        }
        client
            .patch(
                &token,
                &machine,
                &cua_host::MachinePatch {
                    allow: Some(allow),
                    viewers: Some(viewers),
                    ..Default::default()
                },
            )
            .await?;
        self.audit_share("unshare", &canonical, who.unwrap_or("everyone"));
        if who.is_none() && !matches!(id, SpaceId::Relay { .. }) {
            self.detach(&canonical, &machine).await?;
            return Ok(SpaceShares {
                space: canonical,
                ..Default::default()
            });
        }
        if who.is_none() {
            self.unshare_from_every_team(&canonical, &machine, &token)
                .await?;
        }
        self.shares_of(&canonical, &machine).await
    }

    /// Takes a computer that stays on the relay off every team it is a
    /// machine of. An error when a team may still have it.
    async fn unshare_from_every_team(
        &self,
        canonical: &str,
        machine: &str,
        token: &str,
    ) -> Result<()> {
        let relay = self.relay()?;
        let (teams, mut failed) = teams_of_machine(&relay, token, machine).await;
        for (org, _) in teams {
            let api = relay.spaces_api()?;
            match api.remove_org_machine(token, &org, machine).await {
                Err(cua_host::Error::NotFound(m)) if m.contains("machine_not_found") => {}
                Err(e) => failed = failed.or(Some(e)),
                Ok(()) => self.audit_share("unshare", canonical, &format!("team:{org}")),
            }
        }
        match failed {
            None => Ok(()),
            Some(e) => Err(Error::Relay(cua_host::Error::Relay(format!(
                "nobody you shared {canonical} with by name has it any more, but a team may \
                 still: {e}. Try again, or take it off the team in the team's settings"
            )))),
        }
    }

    /// The name people gave a Space, for prompts; the id only when it has
    /// no name.
    fn space_label(&self, canonical: &str) -> String {
        self.list()
            .ok()
            .and_then(|l| l.into_iter().find(|i| i.id == canonical))
            .map(|i| i.shown_name().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| canonical.to_string())
    }

    /// Asks the user to confirm `reason` ([`ShareConsent`]), off the async
    /// runtime. Anything but a yes, nobody to ask included, is an error.
    pub async fn confirm_share(&self, reason: String) -> Result<()> {
        let consent = self
            .inner
            .share_consent
            .read()
            .expect("share consent")
            .clone()
            .ok_or_else(|| {
                Error::host(
                    "share consent",
                    "nothing here can ask you to confirm; share from the Cua app or run `cua spaces share` in a terminal",
                )
            })?;
        tokio::task::spawn_blocking(move || consent.confirm(&reason))
            .await
            .map_err(|e| Error::invalid(format!("consent prompt: {e}")))?
            .map_err(|why| {
                Error::Relay(cua_host::Error::PermissionDenied(format!(
                    "not shared: {why}"
                )))
            })
    }

    /// Makes `space` a machine of `team` (an organization of the Spaces
    /// API, by id or alias): every member (and their agents) lists it and
    /// opens it as an editor, from a device a team admin approved. Only a
    /// team owner or admin who owns the Space can. Macs, Linux and Windows
    /// machines can all be team machines. A Space of a host is its own
    /// relay record: sharing the host does not share its Spaces.
    ///
    /// Right after the team's plan was bought, the API may still answer
    /// `402 feature_required`: this retries for up to a minute
    /// ([`cua_host::spaces_api::SpacesApiClient::finishing_setup`]).
    pub async fn share_with_team(&self, space: &str, team: &str) -> Result<SpaceShares> {
        self.share_with_team_waiting(space, team, &mut |_| {}).await
    }

    /// [`Self::share_with_team`] with what the whole team may do: "Can view"
    /// (`Viewer`: watch only) or "Can edit" (`Editor`). Sharing again with
    /// the other role changes it.
    pub async fn share_with_team_as(
        &self,
        space: &str,
        team: &str,
        role: ShareRole,
        waiting: &mut (dyn FnMut(std::time::Duration) + Send),
    ) -> Result<SpaceShares> {
        self.share_with_team_role(space, team, role, waiting).await
    }

    /// [`Self::share_with_team`], calling `waiting` while a just-paid plan
    /// is on its way (show "Finishing setup…").
    pub async fn share_with_team_waiting(
        &self,
        space: &str,
        team: &str,
        waiting: &mut (dyn FnMut(std::time::Duration) + Send),
    ) -> Result<SpaceShares> {
        self.share_with_team_role(space, team, ShareRole::Editor, waiting)
            .await
    }

    async fn share_with_team_role(
        &self,
        space: &str,
        team: &str,
        role: ShareRole,
        waiting: &mut (dyn FnMut(std::time::Duration) + Send),
    ) -> Result<SpaceShares> {
        let id = self.resolve(space)?;
        let canonical = id.to_string();
        let relay = self.relay()?;
        let api = relay.spaces_api()?;
        let token = relay.tokens.access_token().await?;
        let org = api.resolve_org(&token, team).await.map_err(team_err)?;
        if !org.manages() {
            return Err(Error::Relay(cua_host::Error::PermissionDenied(format!(
                "only an owner or admin of {} can add computers to it",
                org.label()
            ))));
        }
        // What the Space runs, as this device knows it (a relay machine's
        // own record speaks for itself on the relay).
        let listed = self.list()?.into_iter().find(|i| i.id == canonical);
        let os = listed
            .as_ref()
            .map(|i| i.os.clone())
            .filter(|o| !o.is_empty())
            .unwrap_or_default();
        let label = listed.map(|i| i.name).unwrap_or_default();
        let space_label = self.space_label(&canonical);
        self.confirm_share(match role {
            ShareRole::Viewer => {
                format!(
                    "let every member of team {} watch \"{space_label}\"",
                    org.label()
                )
            }
            ShareRole::Editor => format!(
                "let every member of team {} use \"{space_label}\" (see and control it)",
                org.label()
            ),
        })
        .await?;
        let machine = self.ensure_shared_machine(&canonical).await?;
        let token = relay.tokens.access_token().await?;
        if let Err(e) = api
            .finishing_setup_org(
                &token,
                &org.id,
                cua_host::spaces_api::SETUP_RETRY_WINDOW,
                waiting,
                || api.add_org_machine_as(&token, &org.id, &machine, &os, &label, role.as_str()),
            )
            .await
        {
            let e = api.explain_plan_error(&token, &org.id, e).await;
            return Err(team_err(e));
        }
        self.audit_share(
            "share",
            &canonical,
            &format!("team:{} {}", org.id, role.as_str()),
        );
        let mut shares = self.shares_of(&canonical, &machine).await?;
        let who = format!("team:{}", org.id);
        if !shares.shares.iter().any(|s| s.who == who) {
            shares.shares.push(ShareEntry {
                who,
                role,
                connected: false,
            });
        }
        Ok(shares)
    }

    /// Takes `space` off `team`.
    pub async fn unshare_from_team(&self, space: &str, team: &str) -> Result<SpaceShares> {
        let id = self.resolve(space)?;
        let canonical = id.to_string();
        let Some(machine) = self.share_machine(&canonical, &id)? else {
            return Err(Error::NotFound(format!("{canonical} is not shared")));
        };
        let relay = self.relay()?;
        let api = relay.spaces_api()?;
        let token = relay.tokens.access_token().await?;
        let org = api.resolve_org(&token, team).await.map_err(team_err)?;
        match api.remove_org_machine(&token, &org.id, &machine).await {
            Ok(()) => {}
            Err(cua_host::Error::NotFound(m)) if m.contains("machine_not_found") => {}
            Err(e) => return Err(team_err(e)),
        }
        self.audit_share("unshare", &canonical, &format!("team:{}", org.id));
        let mut shares = self.shares_of(&canonical, &machine).await?;
        let who = format!("team:{}", org.id);
        shares.shares.retain(|s| s.who != who);
        Ok(shares)
    }

    /// Detaches `space`'s driver from the relay and removes its machine.
    async fn detach(&self, canonical: &str, machine: &str) -> Result<()> {
        if let Ok(s) = self.space(canonical).await
            && let Ok(d) = s.spacesd()
        {
            let _ = d
                .system()
                .detach_relay(cua_proto::env::v1::DetachRelayRequest {})
                .await;
        }
        let relay = self.relay()?;
        let token = relay.tokens.access_token().await?;
        match relay.client().await?.delete(&token, machine).await {
            Ok(()) | Err(cua_host::Error::NotFound(_)) => {}
            Err(e) => return Err(e.into()),
        }
        self.update_attached(|all| {
            all.remove(canonical);
        })?;
        self.audit_share("detach", canonical, &format!("machine={machine}"));
        Ok(())
    }

    /// Publishes `space` as a machine of the signed-in account on the relay
    /// (what `cua host setup` does for this computer): its own driver joins
    /// the relay over outbound WSS with a machine token the owner's account
    /// registered, so the account's other devices (a phone off this
    /// network, the Cua app elsewhere) reach it as `relay:<machine>`, and
    /// nobody else until it is shared. Idempotent; re-attaches after the
    /// Space restarted. Returns the relay Space id.
    /// After a local Space booted again (a start of a stopped VM, a
    /// resize), attaches it to the relay again when it was on it: its
    /// guest forgot the attachment when it shut down. Best effort; a Space
    /// that was never on the relay is left alone.
    pub(crate) async fn reattach_relay_after_boot(&self, id: &SpaceId) {
        let canonical = id.to_string();
        if !self.attached().contains_key(&canonical) {
            return;
        }
        let first = self.relay_register(&canonical).await;
        let Err(e) = first else { return };
        if !is_waking(&e) {
            tracing::warn!(space = %canonical, error = %e, "re-attaching to the relay after a boot failed");
            return;
        }
        // Its cua-spacesd is not answering yet (a boot takes a while): keep
        // trying in the background, one task per Space, with growing
        // pauses, for a bounded time. The publish pass picks it up after.
        if !REATTACHING
            .lock()
            .expect("reattaching")
            .insert(canonical.clone())
        {
            return;
        }
        tracing::info!(space = %canonical, "cua-spacesd is not answering yet; re-attaching to the relay when it does");
        let this = self.clone();
        tokio::spawn(async move {
            let step = reattach_step();
            let mut pause = step;
            let deadline = std::time::Instant::now() + step * 90;
            loop {
                tokio::time::sleep(pause).await;
                if !this.attached().contains_key(&canonical) {
                    break;
                }
                match this.relay_register(&canonical).await {
                    Ok(_) => break,
                    Err(e) if is_waking(&e) && std::time::Instant::now() < deadline => {
                        pause = (pause * 2).min(step * 15);
                    }
                    Err(e) => {
                        tracing::warn!(space = %canonical, error = %e, "re-attaching to the relay after a boot failed");
                        break;
                    }
                }
            }
            REATTACHING.lock().expect("reattaching").remove(&canonical);
        });
    }

    pub async fn relay_register(&self, space: &str) -> Result<RelayRegistration> {
        let canonical = self.resolve(space)?.to_string();
        let machine = self.ensure_shared_machine(&canonical).await?;
        let s = self.shares_of(&canonical, &machine).await?;
        Ok(RelayRegistration {
            space: canonical,
            relay_space: s.invitee_space,
            machine,
            url: s.url,
            online: s.online,
        })
    }

    /// Takes `space` off the relay: its driver leaves, its machine is
    /// removed (and with it every share). `relay:<machine>` removes that
    /// machine's record from the relay directory, which only its owner may
    /// do (the relay enforces it): a Space that registered itself (also
    /// after the Space is gone), or a machine that is no longer connected.
    /// A host that is connected now is taken off with `cua host remove` on
    /// it instead.
    pub async fn relay_unregister(&self, space: &str) -> Result<bool> {
        self.relay_unregister_computer(space, false).await
    }

    /// [`Spaces::relay_unregister`]. A computer's own Spaces stay on the
    /// account, detached (they come back when it registers again);
    /// `delete_spaces` deletes them instead, first through the computer
    /// while it answers (their files go), then their records on the relay.
    pub async fn relay_unregister_computer(
        &self,
        space: &str,
        delete_spaces: bool,
    ) -> Result<bool> {
        // A Space that is already gone here but was left on the relay (its
        // delete could not reach the relay, CUA-2841): its machine is still
        // remembered, so `relay-unregister local:<name>` removes it.
        if matches!(self.resolve(space), Err(Error::NotFound(_)))
            && let Some(machine) = self.try_attached()?.remove(space).map(|a| a.machine)
        {
            self.detach(space, &machine).await?;
            return Ok(true);
        }
        let id = match self.resolve(space) {
            // A bare relay machine id (`space-…`) is known once the
            // directory was listed.
            Err(Error::NotFound(_)) if self.relay_account().is_some() => {
                self.relay_directory(Some(space)).await?;
                self.resolve(space)?
            }
            other => other?,
        };
        let canonical = id.to_string();
        if let SpaceId::Relay { machine_id } = &id {
            let removed = self.forget_relay_machine(machine_id, delete_spaces).await?;
            if removed.is_some() {
                self.audit_share("forget", &canonical, &format!("machine={machine_id}"));
            }
            return Ok(removed.is_some());
        }
        let Some(machine) = self.share_machine(&canonical, &id)? else {
            return Ok(false);
        };
        self.detach(&canonical, &machine).await?;
        Ok(true)
    }

    /// The Space this device attached to the relay as `machine`.
    fn attached_space_of(&self, machine: &str) -> Option<String> {
        self.attached()
            .into_iter()
            .find(|(_, a)| a.machine == machine)
            .map(|(space, _)| space)
    }

    /// Asks the driver of the Space attached as `machine` (when it still
    /// answers, briefly) to leave the relay, so it does not keep dialing
    /// with a token the relay no longer knows.
    pub(crate) async fn detach_attached_driver(&self, machine: &str) {
        if let Some(space) = self.attached_space_of(machine) {
            self.detach_attached_space(&space).await;
        }
    }

    /// [`Self::detach_attached_driver`] by the Space's id (a Space that was
    /// never attached is left alone).
    pub(crate) async fn detach_attached_space(&self, space: &str) {
        if !self.attached().contains_key(space) {
            return;
        }
        let detach = async {
            if let Ok(s) = self.space(space).await
                && let Ok(d) = s.spacesd()
            {
                let _ = d
                    .system()
                    .detach_relay(cua_proto::env::v1::DetachRelayRequest {})
                    .await;
            }
        };
        let _ = tokio::time::timeout(std::time::Duration::from_secs(10), detach).await;
    }

    /// Forgets that a Space was attached as `machine`.
    pub(crate) fn forget_attached_machine(&self, machine: &str) {
        if let Err(e) = self.update_attached(|all| all.retain(|_, a| a.machine != machine)) {
            tracing::warn!("shared spaces: {e}");
        }
    }

    /// A Space being deleted that registered itself on the relay leaves it:
    /// its machine record is removed (as its owner), so no stale row stays
    /// behind. Best effort: a failure is logged and returned as a note for
    /// the delete's message.
    pub(crate) async fn release_attached(&self, canonical: &str) -> Option<String> {
        let machine = match self.try_attached() {
            Ok(mut all) => all.remove(canonical)?.machine,
            Err(e) => {
                tracing::warn!(space = canonical, "shared spaces: {e}");
                return Some(format!(
                    "it may still be on the relay: which relay computer it has could not be read \
                     ({e})"
                ));
            }
        };
        let removed = async {
            let relay = self.relay()?;
            let token = relay.tokens.access_token().await?;
            match relay.client().await?.delete(&token, &machine).await {
                Ok(()) | Err(cua_host::Error::NotFound(_)) => Ok(()),
                Err(e) => Err(Error::from(e)),
            }
        }
        .await;
        match removed {
            Ok(()) => {
                self.forget_attached_machine(&machine);
                self.relay_forget(&machine);
                self.audit_share("detach", canonical, &format!("machine={machine}"));
                None
            }
            Err(e) => {
                tracing::warn!(space = canonical, machine, "relay machine not removed: {e}");
                Some(format!(
                    "its relay computer relay:{machine} could not be removed ({e}); remove it with \
                     `cua spaces relay-unregister relay:{machine}`"
                ))
            }
        }
    }

    /// Who `space` is shared with, and who of them is connected now.
    pub async fn space_shares(&self, space: &str) -> Result<SpaceShares> {
        let id = self.resolve(space)?;
        let canonical = id.to_string();
        match self.share_machine(&canonical, &id)? {
            Some(machine) => self.shares_of(&canonical, &machine).await,
            None => {
                self.info(&id)?;
                Ok(SpaceShares {
                    space: canonical,
                    ..Default::default()
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn who_is_an_email_or_an_account_and_never_a_team() {
        assert_eq!(
            normalize_who(" Bob@Example.com ").unwrap(),
            "bob@example.com"
        );
        assert_eq!(normalize_who("acct-123").unwrap(), "acct-123");
        for bad in ["", "two words", "bob@", "@x.com", "bob@localhost", "a/b"] {
            assert_eq!(
                normalize_who(bad).unwrap_err().tag(),
                "invalid_argument",
                "{bad}"
            );
        }
        assert!(normalize_who("team:design").is_err());
        // A team is an organization, by id or alias.
        let org = "0f1e2d3c-0000-4000-8000-000000000001";
        assert_eq!(
            team_of_with(&format!("team:{org}"), true).unwrap().unwrap(),
            org
        );
        assert_eq!(
            team_of_with("team:design", true).unwrap().unwrap(),
            "design"
        );
        assert!(team_of_with("team:Design Team", true).unwrap().is_err());
        // The old relay team ids are refused.
        let e = team_of_with("team:team-0a1b2c3d4e5f6a7b", true)
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(e.contains("old Teams"), "{e}");
        assert!(team_of_with("bob@x.io", true).is_none());
        assert!(team_of_with("bob@x.io", false).is_none());
        // With Teams off, a team is refused whatever its id.
        let e = team_of_with("team:team-0a1b", false)
            .unwrap()
            .unwrap_err()
            .to_string();
        assert!(
            e.contains("Teams is turned off (CUA_EXPERIMENTAL_TEAMS=0)."),
            "{e}"
        );
    }

    #[test]
    fn a_share_moves_between_lists_and_a_removal_clears_both() {
        let (mut allow, mut viewers) = (vec!["ada@x.io".to_string()], vec![]);
        apply_share(
            &mut allow,
            &mut viewers,
            "bob@x.io",
            Some(ShareRole::Viewer),
        );
        assert_eq!(viewers, ["bob@x.io"]);
        apply_share(
            &mut allow,
            &mut viewers,
            "BOB@x.io",
            Some(ShareRole::Editor),
        );
        assert_eq!(allow, ["ada@x.io", "BOB@x.io"]);
        assert!(viewers.is_empty(), "never on both lists");
        apply_share(&mut allow, &mut viewers, "bob@x.io", None);
        assert_eq!(allow, ["ada@x.io"]);
        assert_eq!(ShareRole::parse("Editor").unwrap(), ShareRole::Editor);
        assert_eq!(ShareRole::parse("watch").unwrap(), ShareRole::Viewer);
        assert!(ShareRole::parse("admin").is_err());
    }

    fn spaces() -> (tempfile::TempDir, Spaces) {
        let home = tempfile::tempdir().unwrap();
        let spaces = Spaces::builder().home(home.path()).build();
        (home, spaces)
    }

    fn on(machine: &str) -> Attached {
        Attached {
            machine: machine.into(),
            ..Default::default()
        }
    }

    /// The publish pass takes Spaces off the relay and puts others on it at
    /// once: neither change may undo the other.
    #[test]
    fn spaces_attached_and_forgotten_side_by_side_are_all_recorded() {
        let (_home, spaces) = spaces();
        const N: usize = 24;
        spaces
            .update_attached(|all| {
                for i in 0..N {
                    all.insert(format!("local:old-{i}"), on(&format!("old-{i}")));
                }
            })
            .unwrap();
        std::thread::scope(|s| {
            for i in 0..N {
                let spaces = &spaces;
                s.spawn(move || spaces.forget_attached_machine(&format!("old-{i}")));
                s.spawn(move || {
                    spaces
                        .update_attached(|all| {
                            all.insert(format!("local:new-{i}"), on(&format!("new-{i}")));
                        })
                        .unwrap();
                });
            }
        });
        let mut want: Vec<String> = (0..N).map(|i| format!("local:new-{i}")).collect();
        want.sort();
        let got: Vec<String> = spaces.attached().into_keys().collect();
        assert_eq!(got, want);
    }

    /// The daemon and the CLI both share: a Space the other recorded
    /// meanwhile could no longer be taken off the relay.
    #[test]
    fn an_attached_space_waits_for_another_process_recording_one() {
        let (_home, spaces) = spaces();
        let theirs = serde_json::to_vec(&BTreeMap::from([("local:theirs", on("space-1"))]));
        crate::state_file::tests::changed_beside(&spaces.shares_path(), &theirs.unwrap(), || {
            spaces
                .update_attached(|all| {
                    all.insert("local:ours".into(), on("space-2"));
                })
                .unwrap();
        });
        let got: Vec<String> = spaces.attached().into_keys().collect();
        assert_eq!(got, ["local:ours", "local:theirs"]);
    }

    /// A record that can't be read is not an empty one: writing over it
    /// would leave its Spaces shared with nothing here knowing.
    #[test]
    fn an_unreadable_record_of_attached_spaces_is_not_written_over() {
        let (_home, spaces) = spaces();
        let damaged = br#"{"local:a": {"machine": "space-1""#;
        std::fs::write(spaces.shares_path(), damaged).unwrap();
        let e = spaces
            .update_attached(|all| {
                all.insert("local:b".into(), on("space-2"));
            })
            .unwrap_err();
        assert!(e.to_string().contains("shared-spaces.json"), "{e}");
        spaces.forget_attached_machine("space-1");
        assert_eq!(std::fs::read(spaces.shares_path()).unwrap(), damaged);
    }
}
